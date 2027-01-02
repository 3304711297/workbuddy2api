//! Account selection policy, header overrides, candidate tiering, and config synchronization.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use http::HeaderMap;
use parking_lot::Mutex;
use serde_json::Value;

use crate::auth::{credential_readiness, session_has_encrypted_envelope, CredentialManager};
use crate::classifier::REQUEST_RATE_CODES;
use crate::models::{ModelRegionScope, ModelRegistry};
use crate::storage::{LogLevel, StorageService};
use wb2a_types::accounts::is_account_session_eligible;

use super::cooldown::{format_local_day, parse_expiry_timestamp, prefix8, RateLimitStore};
use super::restriction::account_realm;

#[derive(Debug)]
pub enum SelectOutcome {
    Selected {
        uid: String,
        headers: HeaderMap,
        probe_acquired: bool,
    },
    AllCooldownBusy,
    PinnedUnavailable {
        realm: String,
        uid: String,
    },
    RestrictionHold {
        remain_secs: f64,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum RotatorError {
    #[error("未找到登录凭据，请先在桌面端登录 CodeBuddy/WorkBuddy")]
    NoCredentials(String),
}


pub(super) struct RotatorInner {
    pub(super) mode: String,
    pub(super) rotate_count: usize,
    pub(super) req_counter: usize,
    pub(super) failover_counter: usize,
}

pub(super) enum SelectPlan {
    Override(String),
    Active,
    Target(String),
    Probe(String),
    Busy,
    RestrictionHold(f64),
}

/// Multi-account scheduling and failover engine.
pub struct AccountRotator {
    pub(super) cred: Option<Arc<CredentialManager>>,
    pub(super) storage: Option<Arc<StorageService>>,
    pub(super) store: Arc<RateLimitStore>,
    pub(super) models: OnceLock<Arc<ModelRegistry>>,
    pub(super) inner: Mutex<RotatorInner>,
}

impl AccountRotator {
    pub fn new(
        cred: Option<Arc<CredentialManager>>,
        storage: Option<Arc<StorageService>>,
        store: Arc<RateLimitStore>,
        mode: &str,
        rotate_count: usize,
    ) -> Self {
        Self {
            cred,
            storage,
            store,
            models: OnceLock::new(),
            inner: Mutex::new(RotatorInner {
                mode: normalize_rotator_mode(mode),
                rotate_count: rotate_count.max(1),
                req_counter: 0,
                failover_counter: 0,
            }),
        }
    }

    pub fn with_model_registry(self, models: Arc<ModelRegistry>) -> Self {
        let _ = self.models.set(models);
        self
    }

    pub fn attach_model_registry(&self, models: Arc<ModelRegistry>) {
        let _ = self.models.set(models);
    }

    pub(super) fn model_region_scope(&self, model: &str) -> ModelRegionScope {
        self.models
            .get()
            .map(|m| m.model_region_scope(model))
            .unwrap_or(ModelRegionScope::Any)
    }

    pub fn has_mixed_regions(&self) -> bool {
        let mut has_cn = false;
        let mut has_intl = false;
        for (uid, sess) in self.get_all_accounts() {
            if !is_account_session_eligible(&sess) || self.is_account_decrypt_failed(&uid, &sess) {
                continue;
            }
            if account_realm(&sess) == "global" {
                has_intl = true;
            } else {
                has_cn = true;
            }
            if has_cn && has_intl {
                return true;
            }
        }
        false
    }

    pub fn store(&self) -> &Arc<RateLimitStore> {
        &self.store
    }

    /// Hot-reload `rotate_mode` and `rotate_count` from `settings.json`, matching Python `_get_rotator`.
    pub fn sync_config(&self, default_mode: &str, default_count: usize) -> (String, usize, bool) {
        let disk = self
            .storage
            .as_ref()
            .map(|s| s.load_app_settings(false))
            .unwrap_or_default();
        let disk_mode = disk
            .get("rotate_mode")
            .and_then(Value::as_str)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let raw_mode = disk_mode.unwrap_or(default_mode).to_ascii_lowercase();
        let mode = match raw_mode.as_str() {
            "off" | "failover" | "roundrobin" => raw_mode,
            _ => "off".to_owned(),
        };
        let count = disk
            .get("rotate_count")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            })
            .filter(|&n| n >= 1)
            .map(|n| n as usize)
            .unwrap_or_else(|| default_count.max(1));

        let mut inner = self.inner.lock();
        inner.mode = mode.clone();
        inner.rotate_count = count;
        (mode, count, disk_mode.is_some())
    }

    pub fn mode(&self) -> String {
        self.inner.lock().mode.clone()
    }

    pub fn rotate_count(&self) -> usize {
        self.inner.lock().rotate_count
    }

    pub fn set_mode_and_count(&self, mode: &str, rotate_count: usize) {
        let mut inner = self.inner.lock();
        inner.mode = normalize_rotator_mode(mode);
        inner.rotate_count = rotate_count.max(1);
    }

    pub fn get_all_accounts(&self) -> Vec<(String, Value)> {
        let Some(cred) = self.cred.as_ref() else {
            return Vec::new();
        };
        let mut accs = cred.list_all_accounts();
        // Deterministic ordering so HashMap random seeds never skew round-robin or tie-breaks.
        accs.sort_by(|a, b| a.0.cmp(&b.0));
        accs
    }

    pub fn nickname_for(&self, uid: &str) -> String {
        if uid.is_empty() {
            return String::new();
        }
        for (u, s) in self.get_all_accounts() {
            if u == uid {
                return s
                    .get("account")
                    .and_then(|a| a.get("nickname"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
            }
        }
        String::new()
    }

    pub(super) fn is_account_decrypt_failed(&self, uid: &str, session: &Value) -> bool {
        session_has_encrypted_envelope(session)
            || self
                .cred
                .as_ref()
                .is_some_and(|c| c.is_account_decrypt_failed(uid))
    }

    pub(super) fn pinned_uid_for_scope(
        &self,
        scope: ModelRegionScope,
        all_accs: &[(String, Value)],
    ) -> Option<(String, String)> {
        let storage = self.storage.as_ref()?;
        let settings = storage.load_app_settings(false);
        let pinned_map = settings.get("pinned_accounts")?.as_object()?;
        let realm_key = match scope {
            ModelRegionScope::CnOnly => Some("cn"),
            ModelRegionScope::IntlOnly => Some("global"),
            ModelRegionScope::Any => {
                let has_cn = all_accs.iter().any(|(_, s)| account_realm(s) != "global");
                let has_intl = all_accs.iter().any(|(_, s)| account_realm(s) == "global");
                if has_cn && !has_intl {
                    Some("cn")
                } else if has_intl && !has_cn {
                    Some("global")
                } else {
                    None
                }
            }
        }?;
        let uid = pinned_map
            .get(realm_key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        Some((realm_key.to_owned(), uid.to_owned()))
    }

    pub(super) fn is_uid_pinned(&self, uid: &str, realm: &str) -> bool {
        let Some(ref storage) = self.storage else {
            return false;
        };
        let settings = storage.load_app_settings(false);
        settings
            .get("pinned_accounts")
            .and_then(Value::as_object)
            .and_then(|m| m.get(realm))
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|p| !p.is_empty() && p == uid)
    }

    pub(super) fn reserve_credits(&self) -> f64 {
        self.storage
            .as_ref()
            .and_then(|s| s.load_app_settings(false).get("reserve_credits").and_then(Value::as_f64))
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0)
    }

    pub(super) fn is_account_available_for_scope(
        &self,
        uid: &str,
        session: &Value,
        model: &str,
        scope: ModelRegionScope,
    ) -> bool {
        let reserve = self.reserve_credits();
        let above_reserve = if reserve > 0.0 {
            self.store
                .get_cached_balance(uid)
                .is_none_or(|bal| bal > reserve)
        } else {
            true
        };
        is_account_session_eligible(session)
            && scope.allows_realm(account_realm(session))
            && !self.is_account_decrypt_failed(uid, session)
            && !self.store.is_account_cooldown(uid, model)
            && !self.store.is_account_degraded(uid)
            && !self.store.is_session_realm_paused(session)
            && above_reserve
    }

    pub fn get_candidate_uids(&self, model: &str) -> Vec<String> {
        self.get_candidate_uids_for_scope(model, self.model_region_scope(model))
    }

    pub fn get_candidate_uids_for_scope(&self, model: &str, scope: ModelRegionScope) -> Vec<String> {
        self.get_all_accounts()
            .into_iter()
            .filter(|(uid, session)| self.is_account_available_for_scope(uid, session, model, scope))
            .map(|(uid, _)| uid)
            .collect()
    }

    pub fn get_account_expire_at(&self, uid: &str) -> i64 {
        for (u, session) in self.get_all_accounts() {
            if u == uid {
                return session_expire_at(&session);
            }
        }
        0
    }

    pub fn get_candidate_uids_tiered(&self, model: &str) -> Vec<String> {
        self.get_candidate_uids_tiered_for_scope(model, self.model_region_scope(model))
    }

    pub fn get_candidate_uids_tiered_for_scope(
        &self,
        model: &str,
        scope: ModelRegionScope,
    ) -> Vec<String> {
        let all_accs = self.get_all_accounts();
        if all_accs.is_empty() {
            return Vec::new();
        }
        let ready: Vec<String> = all_accs
            .iter()
            .filter(|(uid, session)| self.is_account_available_for_scope(uid, session, model, scope))
            .map(|(uid, _)| uid.clone())
            .collect();
        if ready.len() <= 1 {
            return ready;
        }

        let acc_map: HashMap<&str, &Value> =
            all_accs.iter().map(|(u, s)| (u.as_str(), s)).collect();
        let now = chrono::Utc::now().timestamp();

        let mut items: Vec<(String, i64, String, u8)> = Vec::with_capacity(ready.len());
        for uid in ready {
            let session = acc_map.get(uid.as_str()).copied();
            let readiness = session.map(credential_readiness).unwrap_or(2);
            let exp = session.map(session_expire_at).unwrap_or(0);
            if exp > now {
                let day_key = format_local_day(exp);
                items.push((uid, exp, day_key, readiness));
            } else {
                items.push((uid, 0, "9999-99-99".to_owned(), readiness));
            }
        }

        items.sort_by(|a, b| a.3.cmp(&b.3).then_with(|| a.2.cmp(&b.2)).then_with(|| a.1.cmp(&b.1)));
        items.into_iter().map(|(uid, _, _, _)| uid).collect()
    }

    pub(super) fn get_top_tier_uids(&self, uids: &[String]) -> Vec<String> {
        if uids.len() <= 1 {
            return uids.to_vec();
        }
        let all_accs: HashMap<String, Value> = self.get_all_accounts().into_iter().collect();
        let now = chrono::Utc::now().timestamp();
        let mut top_key: Option<(u8, String)> = None;
        let mut top_tier = Vec::new();
        for uid in uids {
            let session = all_accs.get(uid);
            let readiness = session.map(credential_readiness).unwrap_or(2);
            let exp = session.map(session_expire_at).unwrap_or(0);
            let day_key = if exp > now {
                format_local_day(exp)
            } else {
                "9999-99-99".to_owned()
            };
            let composite = (readiness, day_key);
            if let Some(ref tk) = top_key {
                if &composite == tk {
                    top_tier.push(uid.clone());
                } else {
                    break;
                }
            } else {
                top_key = Some(composite);
                top_tier.push(uid.clone());
            }
        }
        top_tier
    }

    pub fn get_retry_budget(&self, _model: &str, error_code: Option<&str>) -> usize {
        let mode = self.inner.lock().mode.clone();
        if mode != "failover" && mode != "roundrobin" {
            return 1;
        }
        if let Some(code) = error_code {
            if REQUEST_RATE_CODES.contains(&code) {
                return 1;
            }
        }
        let n = self.get_all_accounts().len();
        n.clamp(1, 5)
    }

    pub fn resolve_header_overrides(
        &self,
        model: &str,
        req_account: Option<&str>,
        req_strategy: Option<&str>,
    ) -> (Option<String>, Option<String>) {
        self.resolve_header_overrides_with_scope(
            model,
            req_account,
            req_strategy,
            self.model_region_scope(model),
        )
    }

    pub fn resolve_header_overrides_with_scope(
        &self,
        model: &str,
        req_account: Option<&str>,
        req_strategy: Option<&str>,
        scope: ModelRegionScope,
    ) -> (Option<String>, Option<String>) {
        let mut target_uid = None;
        if let Some(raw_acc) = req_account {
            let cleaned = raw_acc.trim();
            if !cleaned.is_empty() {
                let all_accs = self.get_all_accounts();
                if let Some((uid, session)) = all_accs.iter().find(|(u, _)| u == cleaned) {
                    if self.is_account_available_for_scope(uid, session, model, scope) {
                        target_uid = Some(uid.clone());
                    } else {
                        self.log(
                            LogLevel::Debug,
                            &format!(
                                "⚠️ [Header 门禁] X-WorkBuddy-Account 指定账号 {}... 不可用或与模型区域（{}）不匹配，放弃指定并回退策略",
                                prefix8(uid),
                                scope.label()
                            ),
                        );
                    }
                } else {
                    let matched: Vec<(&str, &Value)> = all_accs
                        .iter()
                        .filter_map(|(u, s)| {
                            let nick = s
                                .get("account")
                                .and_then(|a| a.get("nickname"))
                                .and_then(Value::as_str)?
                                .trim();
                            (nick == cleaned).then_some((u.as_str(), s))
                        })
                        .collect();
                    if matched.len() == 1 {
                        let (cand, session) = matched[0];
                        if self.is_account_available_for_scope(cand, session, model, scope) {
                            target_uid = Some(cand.to_owned());
                        } else {
                            self.log(
                                LogLevel::Debug,
                                &format!(
                                    "⚠️ [Header 门禁] X-WorkBuddy-Account 指定别名账号 {}... 不可用或与模型区域（{}）不匹配，放弃指定并回退策略",
                                    prefix8(cand),
                                    scope.label()
                                ),
                            );
                        }
                    } else if matched.len() > 1 {
                        self.log(
                            LogLevel::Debug,
                            &format!(
                                "⚠️ [Header 门禁] X-WorkBuddy-Account 别名 '{cleaned}' 存在多个重名账号，视为输入歧义并 Fail-Open"
                            ),
                        );
                    }
                }
            }
        }

        let mut target_strategy = None;
        if let Some(raw_strat) = req_strategy {
            let cleaned = raw_strat.trim().to_ascii_lowercase();
            match cleaned.as_str() {
                "round_robin" | "roundrobin" => target_strategy = Some("roundrobin".to_owned()),
                "direct" | "off" => target_strategy = Some("off".to_owned()),
                "failover" | "expire_priority" => target_strategy = Some(cleaned),
                _ => {
                    self.log(
                        LogLevel::Debug,
                        &format!(
                            "⚠️ [Header 门禁] X-WorkBuddy-Strategy 未知取值 '{raw_strat}'，Fail-Open 回退全局配置"
                        ),
                    );
                }
            }
        }

        (target_uid, target_strategy)
    }

    pub(super) fn probe_or_busy_plan(
        &self,
        unpaused_accs: &[(&str, &Value)],
        active_uid: &str,
        active_realm_paused: bool,
        model: &str,
    ) -> SelectPlan {
        let cooldown_uids: Vec<&str> = unpaused_accs
            .iter()
            .map(|(u, _)| *u)
            .filter(|u| self.store.is_account_cooldown(u, model))
            .collect();
        if let Some(&best_uid) = cooldown_uids.iter().min_by(|&&a, &&b| {
            self.store
                .get_cooldown_order_key(a, model)
                .total_cmp(&self.store.get_cooldown_order_key(b, model))
        }) {
            if self.store.acquire_probe(best_uid, model) {
                return SelectPlan::Probe(best_uid.to_owned());
            }
            if active_realm_paused
                || (!active_uid.is_empty() && self.store.is_account_cooldown(active_uid, model))
            {
                return SelectPlan::Busy;
            }
        } else if active_realm_paused
            || (!active_uid.is_empty() && self.store.is_account_cooldown(active_uid, model))
        {
            return SelectPlan::Busy;
        }
        SelectPlan::Active
    }
}

pub(super) fn normalize_rotator_mode(mode: &str) -> String {
    match mode.trim().to_ascii_lowercase().as_str() {
        "failover" => "failover".to_owned(),
        "roundrobin" | "round_robin" => "roundrobin".to_owned(),
        "expire_priority" => "expire_priority".to_owned(),
        _ => "off".to_owned(),
    }
}

pub(super) fn session_expire_at(session: &Value) -> i64 {
    if let Some(credit) = session.get("credit").and_then(Value::as_object) {
        for k in [
            "soonest_expire_at",
            "expire_at",
            "soonestExpireAt",
            "expireAt",
        ] {
            if let Some(v) = credit.get(k) {
                let ts = parse_expiry_timestamp(v);
                if ts > 0 {
                    return ts;
                }
            }
        }
    }
    for k in ["soonest_expire_at", "expire_at"] {
        if let Some(v) = session.get(k) {
            let ts = parse_expiry_timestamp(v);
            if ts > 0 {
                return ts;
            }
        }
    }
    0
}

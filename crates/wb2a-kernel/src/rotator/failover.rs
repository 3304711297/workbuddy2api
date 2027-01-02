//! Request-level account acquisition (`select_account`) and failover transition logic.

use std::collections::HashMap;

use http::HeaderMap;
use serde_json::Value;

use crate::auth::credential_readiness;
use crate::classifier::{
    classify_11140, is_account_fault_signal, is_account_restriction, is_content_policy_violation,
    is_credit_exhausted_signal, is_rate_limit_signal,
};
use crate::models::ModelRegionScope;
use crate::storage::LogLevel;
use wb2a_types::accounts::is_account_session_eligible;

use super::cooldown::{extract_err_code_str, prefix8};
use super::restriction::{account_realm, restriction_scope_for_accounts};
use super::selector::{AccountRotator, RotatorError, SelectOutcome, SelectPlan};

impl AccountRotator {
    pub async fn select_account(
        &self,
        model: &str,
        override_uid: Option<&str>,
        override_mode: Option<&str>,
    ) -> Result<SelectOutcome, RotatorError> {
        self.select_account_with_scope(
            model,
            override_uid,
            override_mode,
            self.model_region_scope(model),
        )
        .await
    }

    pub async fn select_account_with_scope(
        &self,
        model: &str,
        override_uid: Option<&str>,
        override_mode: Option<&str>,
        scope: ModelRegionScope,
    ) -> Result<SelectOutcome, RotatorError> {
        let Some(cred) = self.cred.as_ref() else {
            return Err(RotatorError::NoCredentials(
                "未找到登录凭据，请先在桌面端登录 CodeBuddy/WorkBuddy".into(),
            ));
        };

        let all_accs = self.get_all_accounts();
        let active_uid = cred.get_active_uid();
        let scoped_accs: Vec<(&str, &Value)> = all_accs
            .iter()
            .filter(|(_, session)| scope.allows_realm(account_realm(session)))
            .map(|(u, s)| (u.as_str(), s))
            .collect();
        if !all_accs.is_empty() && scoped_accs.is_empty() {
            return Err(RotatorError::NoCredentials(format!(
                "当前没有支持模型 {model} 所属区域（{}）的可用账号",
                scope.label()
            )));
        }
        let eligible_accs: Vec<(&str, &Value)> = scoped_accs
            .iter()
            .copied()
            .filter(|(_, session)| is_account_session_eligible(session))
            .collect();
        if !scoped_accs.is_empty() && eligible_accs.is_empty() {
            return Err(RotatorError::NoCredentials(format!(
                "当前没有可用的合格账号（模型 {model} 所属区域 {} 的账号均已禁用或授权失效）",
                scope.label()
            )));
        }
        let unpaused_accs: Vec<(&str, &Value)> = eligible_accs
            .iter()
            .copied()
            .filter(|(_, session)| !self.store.is_session_realm_paused(session))
            .collect();
        let schedulable_accs: Vec<(&str, &Value)> = unpaused_accs
            .iter()
            .copied()
            .filter(|(u, s)| !self.is_account_decrypt_failed(u, s))
            .collect();
        if !unpaused_accs.is_empty() && schedulable_accs.is_empty() {
            return Err(RotatorError::NoCredentials(
                "所有可用账号的凭据均解密失败，请确认 WorkBuddy 客户端已安装或设置 WORKBUDDY_AT_REST_KEY"
                    .into(),
            ));
        }

        // Strict per-realm pin lock: never silently switch to another account when a realm is pinned.
        if let Some((pin_realm, pin_uid)) = self.pinned_uid_for_scope(scope, &all_accs) {
            let avail = all_accs
                .iter()
                .find(|(u, _)| u == &pin_uid)
                .is_some_and(|(u, s)| self.is_account_available_for_scope(u, s, model, scope));
            if !avail {
                return Ok(SelectOutcome::PinnedUnavailable {
                    realm: pin_realm,
                    uid: pin_uid,
                });
            }
            let headers = cred
                .get_headers_for_uid_strict(&pin_uid)
                .await
                .map_err(|_| {
                    RotatorError::NoCredentials(format!(
                        "严格锁定账号 {pin_uid}（{pin_realm}）鉴权头构建失败"
                    ))
                })?;
            return Ok(SelectOutcome::Selected {
                uid: pin_uid,
                headers,
                probe_acquired: false,
            });
        }

        let active_entry = all_accs.iter().find(|(u, _)| u == &active_uid);
        let active_eligible =
            active_entry.is_some_and(|(_, s)| is_account_session_eligible(s));
        let active_region_allowed = active_entry
            .is_some_and(|(_, s)| scope.allows_realm(account_realm(s)));
        let active_realm_paused = active_entry
            .is_some_and(|(_, s)| self.store.is_session_realm_paused(s));
        let active_decrypt_failed = active_entry
            .is_some_and(|(u, s)| self.is_account_decrypt_failed(u, s));
        let active_unusable = active_realm_paused
            || active_decrypt_failed
            || (!active_uid.is_empty() && (!active_eligible || !active_region_allowed));
        let candidates = self.get_candidate_uids_tiered_for_scope(model, scope);
        let top_tier = if candidates.is_empty() {
            Vec::new()
        } else {
            self.get_top_tier_uids(&candidates)
        };

        let (plan, switch_to) = {
            let mut inner = self.inner.lock();
            let mut plan = SelectPlan::Active;
            let mut switch_to: Option<String> = None;

            if !eligible_accs.is_empty() && unpaused_accs.is_empty() {
                let min_remain = eligible_accs
                    .iter()
                    .map(|(_, s)| self.store.restriction_pause_remaining(account_realm(s)))
                    .filter(|&r| r > 0.0)
                    .fold(f64::INFINITY, f64::min);
                plan = SelectPlan::RestrictionHold(if min_remain.is_finite() {
                    min_remain
                } else {
                    1.0
                });
            }

            if matches!(plan, SelectPlan::Active) {
                if let Some(ov_uid) = override_uid.filter(|u| !u.is_empty()) {
                    if schedulable_accs.iter().any(|(u, _)| *u == ov_uid) {
                        plan = SelectPlan::Override(ov_uid.to_owned());
                    }
                }
            }

            if matches!(plan, SelectPlan::Active) {
                let effective_mode = override_mode
                    .filter(|m| !m.is_empty())
                    .map(|m| m.to_ascii_lowercase())
                    .unwrap_or_else(|| inner.mode.clone());
                let rotate_count = inner.rotate_count.max(1);

                if effective_mode == "off" || schedulable_accs.len() <= 1 {
                    if active_unusable {
                        if let Some(first) = candidates.first() {
                            plan = SelectPlan::Target(first.clone());
                        } else {
                            plan = self.probe_or_busy_plan(
                                &schedulable_accs,
                                &active_uid,
                                active_unusable,
                                model,
                            );
                        }
                    } else {
                        plan = SelectPlan::Active;
                    }
                } else if candidates.is_empty() {
                    plan = self.probe_or_busy_plan(
                        &schedulable_accs,
                        &active_uid,
                        active_unusable,
                        model,
                    );
                } else if effective_mode == "roundrobin" {
                    inner.req_counter += 1;
                    let mut chosen = active_uid.clone();
                    if !candidates.contains(&active_uid) || inner.req_counter.is_multiple_of(rotate_count) {
                        let target = if let Some(pos) =
                            candidates.iter().position(|u| u == &active_uid)
                        {
                            candidates[(pos + 1) % candidates.len()].clone()
                        } else {
                            candidates[0].clone()
                        };
                        if target != active_uid {
                            switch_to = Some(target.clone());
                            chosen = target;
                        }
                    }
                    plan = SelectPlan::Target(chosen);
                } else if effective_mode == "failover" || effective_mode == "expire_priority" {
                    let all_map: HashMap<&str, &Value> =
                        all_accs.iter().map(|(u, s)| (u.as_str(), s)).collect();
                    let active_unready = !active_uid.is_empty()
                        && all_map
                            .get(active_uid.as_str())
                            .is_some_and(|s| credential_readiness(s) >= 2);
                    let healthy_cands: Vec<String> = candidates
                        .iter()
                        .filter(|u| {
                            all_map
                                .get(u.as_str())
                                .is_none_or(|s| credential_readiness(s) < 2)
                        })
                        .cloned()
                        .collect();

                    let mut chosen = active_uid.clone();
                    if active_unusable
                        || self.store.is_account_cooldown(&active_uid, model)
                        || (active_unready && !healthy_cands.is_empty())
                        || effective_mode == "expire_priority"
                    {
                        let pick_pool = if !healthy_cands.is_empty() {
                            &healthy_cands
                        } else {
                            &candidates
                        };
                        let tier = if !healthy_cands.is_empty() {
                            self.get_top_tier_uids(pick_pool)
                        } else {
                            top_tier.clone()
                        };
                        if !pick_pool.is_empty() {
                            let target = if tier.len() > 1 {
                                inner.req_counter += 1;
                                tier[inner.req_counter % tier.len()].clone()
                            } else {
                                pick_pool[0].clone()
                            };
                            if target != active_uid {
                                switch_to = Some(target.clone());
                                chosen = target;
                            }
                        }
                    }
                    plan = SelectPlan::Target(chosen);
                }
            }
            (plan, switch_to)
        };

        if let Some(ref target) = switch_to {
            if cred.switch_active_account(target) {
                self.log(
                    LogLevel::Info,
                    &format!("🔄 [调度选择] 切换至账号 UID: {}...", prefix8(target)),
                );
            }
        }

        match plan {
            SelectPlan::RestrictionHold(remain_secs) => {
                Ok(SelectOutcome::RestrictionHold { remain_secs })
            }
            SelectPlan::Busy => Ok(SelectOutcome::AllCooldownBusy),
            SelectPlan::Override(uid) => {
                self.log(
                    LogLevel::Info,
                    &format!(
                        "🎯 [请求级路由] 依 Header 强制指定账号 UID: {}... (零全局副作用)",
                        prefix8(&uid)
                    ),
                );
                let headers = cred
                    .get_headers_for_uid_strict(&uid)
                    .await
                    .map_err(RotatorError::NoCredentials)?;
                Ok(SelectOutcome::Selected {
                    uid,
                    headers,
                    probe_acquired: false,
                })
            }
            SelectPlan::Probe(uid) => {
                self.log(
                    LogLevel::Info,
                    &format!(
                        "⚡ [Half-Open 探针] 模型 {model} 全池冷却，放行单飞探针 UID: {}...",
                        prefix8(&uid)
                    ),
                );
                match cred.get_headers_for_uid_strict(&uid).await {
                    Ok(headers) => Ok(SelectOutcome::Selected {
                        uid,
                        headers,
                        probe_acquired: true,
                    }),
                    Err(e) => {
                        self.store.release_probe(&uid, model);
                        Err(RotatorError::NoCredentials(e))
                    }
                }
            }
            SelectPlan::Target(uid) if !uid.is_empty() => {
                let headers = cred
                    .get_headers_for_uid_strict(&uid)
                    .await
                    .map_err(RotatorError::NoCredentials)?;
                Ok(SelectOutcome::Selected {
                    uid,
                    headers,
                    probe_acquired: false,
                })
            }
            SelectPlan::Target(_) | SelectPlan::Active => {
                if !active_uid.is_empty() {
                    let headers = cred
                        .get_headers_for_uid_strict(&active_uid)
                        .await
                        .map_err(RotatorError::NoCredentials)?;
                    Ok(SelectOutcome::Selected {
                        uid: active_uid,
                        headers,
                        probe_acquired: false,
                    })
                } else {
                    let sess = cred
                        .get_active_session()
                        .await
                        .map_err(RotatorError::NoCredentials)?;
                    let auth = sess.get("auth").cloned().unwrap_or(Value::Null);
                    let acct = sess.get("account").cloned().unwrap_or(Value::Null);
                    let actual_uid = acct
                        .get("uid")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let headers = cred.build_headers_for(&auth, &acct).await;
                    Ok(SelectOutcome::Selected {
                        uid: actual_uid,
                        headers,
                        probe_acquired: false,
                    })
                }
            }
        }
    }

    pub async fn record_failure_and_failover(
        &self,
        current_uid: &str,
        model: &str,
        status_code: u16,
        err_text: &str,
        attempt: Option<usize>,
    ) -> Option<(String, HeaderMap)> {
        self.record_failure_and_failover_with_scope(
            current_uid,
            model,
            self.model_region_scope(model),
            status_code,
            err_text,
            attempt,
        )
        .await
    }

    pub async fn record_failure_and_failover_with_scope(
        &self,
        current_uid: &str,
        model: &str,
        scope: ModelRegionScope,
        status_code: u16,
        err_text: &str,
        attempt: Option<usize>,
    ) -> Option<(String, HeaderMap)> {
        if is_account_restriction(status_code, err_text) {
            let nick = self.nickname_for(current_uid);
            self.store
                .record_account_restriction(current_uid, model, err_text, None, &nick);
            let all_accs = self.get_all_accounts();
            let (realm, healthy, known_realms) =
                restriction_scope_for_accounts(&self.store, &all_accs, current_uid, model);
            let pause = self.store.note_account_restriction(
                current_uid,
                &realm,
                Some(healthy),
                Some(&known_realms),
            );
            if pause > 0.0 {
                self.log(
                    LogLevel::Info,
                    &format!("⚠️ [风控连坐] {realm} 域暂停派发 {pause:.0}s"),
                );
            }
            return None;
        }
        if is_content_policy_violation(status_code, err_text) {
            let _ = classify_11140(status_code, err_text);
            return None;
        }

        let is_rate_limited = is_rate_limit_signal(Some(status_code), err_text)
            || is_credit_exhausted_signal(Some(status_code), err_text)
            || is_account_fault_signal(Some(status_code), err_text);
        let is_auth_401 = status_code == 401;
        if !is_rate_limited && !is_auth_401 {
            return None;
        }

        let err_code = extract_err_code_str(err_text);
        let budget = self.get_retry_budget(model, err_code.as_deref());
        let nick = self.nickname_for(current_uid);

        let all_accs = self.get_all_accounts();
        if let Some((_, sess)) = all_accs.iter().find(|(u, _)| u == current_uid) {
            if self.is_uid_pinned(current_uid, account_realm(sess)) {
                return None;
            }
        }
        let next_uid = {
            let mut inner = self.inner.lock();
            if inner.mode != "failover" && inner.mode != "roundrobin" {
                return None;
            }
            let current_attempt = attempt.unwrap_or(inner.failover_counter);
            if current_attempt >= budget {
                if !is_auth_401 || is_rate_limited {
                    self.store.record_rate_limit(
                        model,
                        err_text,
                        Some(current_uid),
                        Some(status_code),
                        &nick,
                    );
                }
                return None;
            }

            if !is_auth_401 || is_rate_limited {
                self.store.record_rate_limit(
                    model,
                    err_text,
                    Some(current_uid),
                    Some(status_code),
                    &nick,
                );
            }

            if self.cred.is_none() || all_accs.len() <= 1 {
                return None;
            }

            let mut candidates: Vec<String> = self
                .get_candidate_uids_tiered_for_scope(model, scope)
                .into_iter()
                .filter(|u| u != current_uid)
                .collect();
            if is_auth_401 {
                let acc_map: HashMap<&str, &Value> =
                    all_accs.iter().map(|(u, s)| (u.as_str(), s)).collect();
                candidates.retain(|u| {
                    acc_map
                        .get(u.as_str())
                        .is_some_and(|s| credential_readiness(s) < 2)
                });
            }
            if candidates.is_empty() {
                self.log(
                    LogLevel::Info,
                    &format!(
                        "⚠️ [多账号调度] 账号 {}... 失败 (HTTP {status_code})，但无其他可用就绪账号",
                        prefix8(current_uid)
                    ),
                );
                return None;
            }

            let top_tier = self.get_top_tier_uids(&candidates);
            inner.failover_counter += 1;
            if top_tier.len() > 1 {
                top_tier[inner.failover_counter % top_tier.len()].clone()
            } else {
                candidates[0].clone()
            }
        };

        let cred = self.cred.as_ref()?;
        let new_headers = cred.get_headers_for_uid_strict(&next_uid).await.ok()?;
        cred.switch_active_account(&next_uid);
        self.log(
            LogLevel::Info,
            &format!(
                "🔄 [故障自动切换] 账号 {}... 触发限流，切换至备用账号 {}... 并重试",
                prefix8(current_uid),
                prefix8(&next_uid)
            ),
        );
        Some((next_uid, new_headers))
    }

    pub(super) fn log(&self, level: LogLevel, msg: &str) {
        if let Some(ref storage) = self.storage {
            storage.write_log(level, msg);
        }
    }
}

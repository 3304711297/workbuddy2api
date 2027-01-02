//! Remote model discovery, context window merging, and `/v1/models` list rendering.

use crate::auth::{session_has_encrypted_envelope, user_agent_for, CredentialManager};
use crate::storage::StorageService;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wb2a_types::accounts::{
    is_account_session_eligible, upstream_base_for, UPSTREAM_BASE_INTL,
};
use wb2a_types::models::{DEFAULT_MODELS, MODEL_MAP};

const MODELS_CACHE_TTL: Duration = Duration::from_secs(60);
const EMPTY_REGION_WARM_BACKOFF: Duration = Duration::from_secs(30);
const CATALOG_PROBE_MAX_ACCOUNTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModelRegionScope {
    #[default]
    Any,
    CnOnly,
    IntlOnly,
}

impl ModelRegionScope {
    pub fn allows_realm(self, realm: &str) -> bool {
        match self {
            Self::Any => true,
            Self::CnOnly => realm != "global",
            Self::IntlOnly => realm == "global",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Any => "双端/未限制",
            Self::CnOnly => "国内版",
            Self::IntlOnly => "国际版",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ModelRegionFlags {
    in_cn: bool,
    in_intl: bool,
}

impl ModelRegionFlags {
    fn owned_by(self) -> &'static str {
        match (self.in_cn, self.in_intl) {
            (true, true) => "workbuddy",
            (true, false) => "workbuddy-cn",
            (false, true) => "workbuddy-intl",
            (false, false) => "codebuddy",
        }
    }

    fn scope(self) -> ModelRegionScope {
        match (self.in_cn, self.in_intl) {
            (true, false) => ModelRegionScope::CnOnly,
            (false, true) => ModelRegionScope::IntlOnly,
            _ => ModelRegionScope::Any,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct CatalogSnapshot {
    models: Vec<String>,
    windows: HashMap<String, u64>,
    regions: HashMap<String, ModelRegionFlags>,
    region_uids: (Option<String>, Option<String>),
}

#[derive(Debug, Clone, Default)]
struct CachedModelsEntry {
    snapshot: CatalogSnapshot,
    token_fp: String,
    expires_at: Option<Instant>,
}

#[derive(Debug, Clone, Default)]
struct PoolSignature {
    key: String,
    fp: String,
}

#[derive(Debug, Default)]
struct RegistryState {
    by_uid: HashMap<String, CachedModelsEntry>,
    active: CatalogSnapshot,
    active_pool_key: Option<String>,
    active_pool_fp: Option<String>,
    last_empty_fetch_at: Option<Instant>,
    last_empty_pool_fp: Option<String>,
}

fn token_digest(token: &str) -> String {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    for &b in token.as_bytes() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 = h2.wrapping_mul(0x9e3779b97f4a7c15) ^ u64::from(b);
    }
    format!("{h1:016x}{h2:016x}")
}

fn pool_signature_from_candidates(candidates: &[(String, Value, String, bool)]) -> PoolSignature {
    if candidates.is_empty() {
        return PoolSignature {
            key: "default".to_owned(),
            fp: "default".to_owned(),
        };
    }
    let mut entries: Vec<(String, &'static str, String)> = candidates
        .iter()
        .map(|(uid, _, token, is_intl)| {
            let key_uid = if uid.trim().is_empty() {
                "default".to_owned()
            } else {
                uid.trim().to_owned()
            };
            let r = if *is_intl { "i" } else { "c" };
            (key_uid, r, token_digest(token))
        })
        .collect();
    // Canonical sorted order keeps PoolSignature invariant across roundrobin/failover
    // active_uid rotations inside the same account pool, while still invalidating on
    // add/remove, region change, eligibility change, or token re-authorization.
    entries.sort();
    let mut key_parts = Vec::with_capacity(entries.len());
    let mut fp_parts = Vec::with_capacity(entries.len());
    for (uid, r, digest) in entries {
        key_parts.push(format!("{uid}:{r}"));
        fp_parts.push(format!("{uid}:{r}:{digest}"));
    }
    PoolSignature {
        key: key_parts.join("|"),
        fp: fp_parts.join("|"),
    }
}

fn merge_region_windows(
    cn_windows: HashMap<String, u64>,
    intl_windows: HashMap<String, u64>,
) -> HashMap<String, u64> {
    let mut merged = HashMap::new();
    for (mid, w) in cn_windows.into_iter().chain(intl_windows) {
        if w == 0 {
            continue;
        }
        // Dual-region models advertise the conservative minimum positive window so clients
        // are not misled into exceeding the tighter region when requests route across realms.
        merged
            .entry(mid)
            .and_modify(|cur: &mut u64| *cur = (*cur).min(w))
            .or_insert(w);
    }
    merged
}

pub struct ModelRegistry {
    storage: Arc<StorageService>,
    cred: Arc<CredentialManager>,
    client: reqwest::Client,
    state: Mutex<RegistryState>,
    endpoint_overrides: Option<(String, String)>,
    #[cfg(test)]
    region_base_overrides: Option<(String, String)>,
}

impl ModelRegistry {
    pub fn new(storage: Arc<StorageService>, cred: Arc<CredentialManager>) -> Self {
        let client = crate::upstream_prep::build_direct_http_client(Duration::from_secs(10));
        Self {
            storage,
            cred,
            client,
            state: Mutex::new(RegistryState::default()),
            endpoint_overrides: None,
            #[cfg(test)]
            region_base_overrides: None,
        }
    }

    pub fn with_endpoint_overrides(mut self, primary_url: String, secondary_url: String) -> Self {
        self.endpoint_overrides = Some((primary_url, secondary_url));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_region_base_overrides(mut self, cn_base: String, intl_base: String) -> Self {
        self.region_base_overrides = Some((cn_base, intl_base));
        self
    }

    pub fn normalize_list_mode(val: Option<&str>) -> &'static str {
        match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("available") => "available",
            _ => "all",
        }
    }

    pub fn merge_model_ids(
        static_models: &[&str],
        dynamic_models: &[String],
        custom_models: &[String],
    ) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for &m in static_models {
            if !m.is_empty() && seen.insert(m.to_owned()) {
                out.push(m.to_owned());
            }
        }
        for m in dynamic_models {
            if !m.is_empty() && seen.insert(m.clone()) {
                out.push(m.clone());
            }
        }
        for m in custom_models {
            if !m.is_empty() && seen.insert(m.clone()) {
                out.push(m.clone());
            }
        }
        out
    }

    fn extract_max_window(model_obj: &serde_json::Map<String, Value>) -> Option<u64> {
        let mut best: Option<u64> = None;
        let mut record = |v: Option<&Value>| {
            if let Some(n) = v.and_then(Value::as_u64).filter(|&n| n > 0) {
                best = Some(best.map_or(n, |cur| cur.max(n)));
            }
        };
        if let Some(cw) = model_obj.get("contextWindow").and_then(Value::as_object) {
            if let Some(sl) = cw.get("supportedLengths").and_then(Value::as_array) {
                for item in sl {
                    record(Some(item));
                }
            }
            record(cw.get("maxLength"));
            record(cw.get("defaultLength"));
        }
        record(model_obj.get("maxInputTokens"));
        record(model_obj.get("maxAllowedSize"));
        best
    }

    async fn fetch_source(&self, label: &str, url: &str, token: &str, uid: &str, ua: &str) -> (Vec<String>, HashMap<String, u64>) {
        let effective_ua = if url.contains("codebuddy.ai")
            || url.contains("workbuddy.ai")
            || label.eq_ignore_ascii_case("WorkBuddy")
            || label.eq_ignore_ascii_case("intl")
        {
            "WorkBuddy/2.0.0"
        } else {
            ua
        };
        let mut req = self
            .client
            .get(url)
            .header("X-User-Id", uid)
            .header("User-Agent", effective_ua);
        if !token.is_empty() {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        let Ok(resp) = req.send().await else {
            return (Vec::new(), HashMap::new());
        };
        if resp.status().as_u16() != 200 {
            return (Vec::new(), HashMap::new());
        }
        let Ok(body) = resp.json::<Value>().await else {
            return (Vec::new(), HashMap::new());
        };
        if body.get("code").and_then(Value::as_i64) != Some(0) {
            return (Vec::new(), HashMap::new());
        }
        let Some(raw_models) = body
            .get("data")
            .and_then(|d| d.get("models"))
            .and_then(Value::as_array)
        else {
            return (Vec::new(), HashMap::new());
        };
        let mut models = Vec::new();
        let mut windows = HashMap::new();
        for item in raw_models {
            let Some(obj) = item.as_object() else { continue };
            let Some(mid) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            if mid == "hunyuan-image-v3.0" {
                continue;
            }
            models.push(mid.to_owned());
            if let Some(w) = Self::extract_max_window(obj) {
                windows.insert(mid.to_owned(), w);
            }
        }
        (models, windows)
    }

    fn region_models_url(auth: &Value, is_intl: bool) -> String {
        if is_intl {
            format!("{}/v3/config", upstream_base_for(auth))
        } else {
            format!("{}/v2/enterprises/personal/models", upstream_base_for(auth))
        }
    }

    fn effective_region_models_url(&self, auth: &Value, is_intl: bool) -> String {
        #[cfg(test)]
        if let Some((ref cn_base, ref intl_base)) = self.region_base_overrides {
            let base = if is_intl { intl_base } else { cn_base };
            return if is_intl {
                format!("{base}/v3/config")
            } else {
                format!("{base}/v2/enterprises/personal/models")
            };
        }
        Self::region_models_url(auth, is_intl)
    }

    fn is_catalog_candidate_eligible(&self, uid: &str, sess: &Value) -> bool {
        is_account_session_eligible(sess)
            && !session_has_encrypted_envelope(sess)
            && (uid.is_empty() || !self.cred.is_account_decrypt_failed(uid))
    }

    async fn probe_region_candidates(
        &self,
        label: &str,
        candidates: Vec<(String, Value, String)>,
        is_intl: bool,
    ) -> (Option<String>, Vec<String>, HashMap<String, u64>) {
        for (uid, auth, token) in candidates {
            let ua = user_agent_for(auth.get("domain").and_then(Value::as_str), None);
            let url = self.effective_region_models_url(&auth, is_intl);
            let (models, windows) = self.fetch_source(label, &url, &token, &uid, &ua).await;
            if !models.is_empty() {
                return (Some(uid), models, windows);
            }
        }
        (None, Vec::new(), HashMap::new())
    }

    fn current_pool_signature(&self) -> PoolSignature {
        let mut active_map_uid = String::new();
        let mut active_pushed_uid: Option<String> = None;
        let mut candidates: Vec<(String, Value, String, bool)> = Vec::new();

        if let Ok(peek) = self.cred.peek_active_session() {
            active_map_uid = self.cred.read_all_accounts(false).0;
            let peek_uid = peek
                .get("account")
                .and_then(|a| a.get("uid"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&active_map_uid)
                .to_owned();
            let elig_key = if !active_map_uid.is_empty() {
                active_map_uid.as_str()
            } else {
                peek_uid.as_str()
            };
            let auth = peek.get("auth").cloned().unwrap_or(Value::Null);
            let token = auth
                .get("accessToken")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if self.is_catalog_candidate_eligible(elig_key, &peek)
                && (!token.is_empty() || self.endpoint_overrides.is_some())
            {
                let is_intl = upstream_base_for(&auth) == UPSTREAM_BASE_INTL;
                active_pushed_uid = Some(peek_uid.clone());
                candidates.push((peek_uid, auth, token, is_intl));
            }
        }

        let mut others: Vec<(String, Value)> = self.cred.list_all_accounts();
        others.sort_by(|a, b| a.0.cmp(&b.0));
        for (uid, sess) in others {
            if !active_map_uid.is_empty() && uid == active_map_uid && active_pushed_uid.is_some() {
                continue;
            }
            if !self.is_catalog_candidate_eligible(&uid, &sess) {
                continue;
            }
            let auth = sess.get("auth").cloned().unwrap_or(Value::Null);
            let token = auth
                .get("accessToken")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if token.is_empty() && self.endpoint_overrides.is_none() {
                continue;
            }
            let eff_uid = sess
                .get("account")
                .and_then(|a| a.get("uid"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&uid)
                .to_owned();
            if active_pushed_uid.as_deref() == Some(eff_uid.as_str()) {
                continue;
            }
            let is_intl = upstream_base_for(&auth) == UPSTREAM_BASE_INTL;
            candidates.push((eff_uid, auth, token, is_intl));
        }
        pool_signature_from_candidates(&candidates)
    }

    fn sync_active_snapshot_for_pool(&self) -> (PoolSignature, bool) {
        let sig = self.current_pool_signature();
        let mut guard = self.state.lock();
        if guard.active_pool_fp.as_deref() == Some(sig.fp.as_str()) {
            return (sig, !guard.active.regions.is_empty());
        }
        if let Some(entry) = guard.by_uid.get(&sig.key) {
            if entry.token_fp == sig.fp
                && !entry.snapshot.models.is_empty()
                && entry.expires_at.is_some_and(|exp| Instant::now() < exp)
            {
                let snap = entry.snapshot.clone();
                let has_regions = !snap.regions.is_empty();
                guard.active = snap;
                guard.active_pool_key = Some(sig.key.clone());
                guard.active_pool_fp = Some(sig.fp.clone());
                return (sig, has_regions);
            }
        }
        guard.active = CatalogSnapshot::default();
        guard.active_pool_key = None;
        guard.active_pool_fp = None;
        (sig, false)
    }

    pub fn model_region_scope(&self, model_id: &str) -> ModelRegionScope {
        let _ = self.sync_active_snapshot_for_pool();
        let guard = self.state.lock();
        if let Some(flags) = guard.active.regions.get(model_id) {
            return flags.scope();
        }
        let mapped = crate::upstream_prep::map_model(model_id);
        if mapped != model_id {
            if let Some(flags) = guard.active.regions.get(&mapped) {
                return flags.scope();
            }
        }
        ModelRegionScope::Any
    }

    pub fn has_cached_regions(&self) -> bool {
        self.sync_active_snapshot_for_pool().1
    }

    pub async fn warm_regions_if_needed(&self) {
        if self.endpoint_overrides.is_some() {
            return;
        }
        let (sig, has_regions) = self.sync_active_snapshot_for_pool();
        if has_regions {
            return;
        }
        let should_fetch = {
            let guard = self.state.lock();
            if guard.last_empty_pool_fp.as_deref() == Some(sig.fp.as_str()) {
                guard
                    .last_empty_fetch_at
                    .is_none_or(|t| t.elapsed() >= EMPTY_REGION_WARM_BACKOFF)
            } else {
                true
            }
        };
        if should_fetch {
            let _ = self.fetch_remote_models_snapshot().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_regions_for_test(
        &self,
        cn_only: Vec<&str>,
        intl_only: Vec<&str>,
        dual: Vec<&str>,
    ) {
        let sig = self.current_pool_signature();
        let mut guard = self.state.lock();
        for m in cn_only {
            guard
                .active
                .regions
                .insert(m.to_owned(), ModelRegionFlags { in_cn: true, in_intl: false });
        }
        for m in intl_only {
            guard
                .active
                .regions
                .insert(m.to_owned(), ModelRegionFlags { in_cn: false, in_intl: true });
        }
        for m in dual {
            guard
                .active
                .regions
                .insert(m.to_owned(), ModelRegionFlags { in_cn: true, in_intl: true });
        }
        guard.active_pool_key = Some(sig.key);
        guard.active_pool_fp = Some(sig.fp);
    }

    pub async fn fetch_remote_models(&self) -> Vec<String> {
        self.fetch_remote_models_snapshot().await.models
    }

    async fn fetch_remote_models_snapshot(&self) -> CatalogSnapshot {
        let mut active_map_uid = String::new();
        let mut active_is_intl = false;
        let mut active_pushed_uid: Option<String> = None;
        let mut enabled_candidates: Vec<(String, Value, String, bool)> = Vec::new();

        // Check eligibility on peeked session BEFORE get_active_session() so disabled or
        // invalidReason active accounts are never refreshed or probed.
        if let Ok(peek) = self.cred.peek_active_session() {
            active_map_uid = self.cred.read_all_accounts(false).0;
            let peek_uid = peek
                .get("account")
                .and_then(|a| a.get("uid"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&active_map_uid)
                .to_owned();
            let active_auth_peek = peek.get("auth").unwrap_or(&Value::Null);
            active_is_intl = upstream_base_for(active_auth_peek) == UPSTREAM_BASE_INTL;
            let elig_key = if !active_map_uid.is_empty() {
                active_map_uid.as_str()
            } else {
                peek_uid.as_str()
            };
            if self.is_catalog_candidate_eligible(elig_key, &peek) {
                if let Ok(sess) = self.cred.get_active_session().await {
                    let eff_uid = sess
                        .get("account")
                        .and_then(|a| a.get("uid"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(elig_key)
                        .to_owned();
                    let auth = sess.get("auth").cloned().unwrap_or(Value::Null);
                    let token = auth
                        .get("accessToken")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    active_is_intl = upstream_base_for(&auth) == UPSTREAM_BASE_INTL;
                    if self.is_catalog_candidate_eligible(elig_key, &sess)
                        && (!token.is_empty() || self.endpoint_overrides.is_some())
                    {
                        active_pushed_uid = Some(eff_uid.clone());
                        enabled_candidates.push((eff_uid, auth, token, active_is_intl));
                    }
                }
            }
        }

        let mut others: Vec<(String, Value)> = self.cred.list_all_accounts();
        others.sort_by(|a, b| a.0.cmp(&b.0));

        for (uid, sess) in others {
            if !active_map_uid.is_empty() && uid == active_map_uid && active_pushed_uid.is_some() {
                continue;
            }
            if !self.is_catalog_candidate_eligible(&uid, &sess) {
                continue;
            }
            let auth = sess.get("auth").cloned().unwrap_or(Value::Null);
            let token = auth
                .get("accessToken")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if token.is_empty() && self.endpoint_overrides.is_none() {
                continue;
            }
            let eff_uid = sess
                .get("account")
                .and_then(|a| a.get("uid"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&uid)
                .to_owned();
            if active_pushed_uid.as_deref() == Some(eff_uid.as_str()) {
                continue;
            }
            let is_intl = upstream_base_for(&auth) == UPSTREAM_BASE_INTL;
            enabled_candidates.push((eff_uid, auth, token, is_intl));
        }

        let sig = pool_signature_from_candidates(&enabled_candidates);
        let cached_snapshot = {
            let mut guard = self.state.lock();
            if let Some(entry) = guard.by_uid.get(&sig.key) {
                let snap = entry.snapshot.clone();
                if entry.token_fp == sig.fp
                    && !snap.models.is_empty()
                    && entry.expires_at.is_some_and(|exp| Instant::now() < exp)
                {
                    guard.active = snap.clone();
                    guard.active_pool_key = Some(sig.key.clone());
                    guard.active_pool_fp = Some(sig.fp.clone());
                    return snap;
                }
                if entry.token_fp == sig.fp {
                    snap
                } else {
                    CatalogSnapshot::default()
                }
            } else {
                CatalogSnapshot::default()
            }
        };

        if enabled_candidates.is_empty() {
            let mut guard = self.state.lock();
            guard.active = cached_snapshot.clone();
            guard.active_pool_key = Some(sig.key);
            guard.active_pool_fp = Some(sig.fp.clone());
            guard.last_empty_fetch_at = Some(Instant::now());
            guard.last_empty_pool_fp = Some(sig.fp);
            return cached_snapshot;
        }

        if let Some((ep1, ep2)) = &self.endpoint_overrides {
            for (uid, auth, token, _) in enabled_candidates.into_iter().take(CATALOG_PROBE_MAX_ACCOUNTS) {
                let ua = user_agent_for(auth.get("domain").and_then(Value::as_str), None);
                let (r1, r2) = tokio::join!(
                    self.fetch_source("CodeBuddy", ep1, &token, &uid, &ua),
                    self.fetch_source("WorkBuddy", ep2, &token, &uid, &ua),
                );
                let mut combined = Vec::new();
                let mut seen = HashSet::new();
                for mid in r1.0.into_iter().chain(r2.0) {
                    if seen.insert(mid.clone()) {
                        combined.push(mid);
                    }
                }
                if !combined.is_empty() {
                    let snapshot = CatalogSnapshot {
                        models: combined,
                        windows: merge_region_windows(r1.1, r2.1),
                        regions: HashMap::new(),
                        region_uids: (None, None),
                    };
                    let mut guard = self.state.lock();
                    guard.active = snapshot.clone();
                    guard.active_pool_key = Some(sig.key.clone());
                    guard.active_pool_fp = Some(sig.fp.clone());
                    guard.last_empty_fetch_at = None;
                    guard.last_empty_pool_fp = None;
                    guard.by_uid.insert(
                        sig.key,
                        CachedModelsEntry {
                            snapshot: snapshot.clone(),
                            token_fp: sig.fp,
                            expires_at: Some(Instant::now() + MODELS_CACHE_TTL),
                        },
                    );
                    return snapshot;
                }
            }
            let mut guard = self.state.lock();
            guard.active = cached_snapshot.clone();
            guard.active_pool_key = Some(sig.key);
            guard.active_pool_fp = Some(sig.fp.clone());
            guard.last_empty_fetch_at = Some(Instant::now());
            guard.last_empty_pool_fp = Some(sig.fp);
            return cached_snapshot;
        }

        let mut cn_candidates = Vec::new();
        let mut intl_candidates = Vec::new();
        for (uid, auth, token, is_intl) in enabled_candidates {
            if is_intl {
                if intl_candidates.len() < CATALOG_PROBE_MAX_ACCOUNTS {
                    intl_candidates.push((uid, auth, token));
                }
            } else if cn_candidates.len() < CATALOG_PROBE_MAX_ACCOUNTS {
                cn_candidates.push((uid, auth, token));
            }
        }

        let ((cn_uid, cn_models, cn_windows), (intl_uid, intl_models, intl_windows)) = tokio::join!(
            self.probe_region_candidates("cn", cn_candidates, false),
            self.probe_region_candidates("intl", intl_candidates, true),
        );

        let mut regions: HashMap<String, ModelRegionFlags> = HashMap::new();
        for mid in &cn_models {
            regions.entry(mid.clone()).or_default().in_cn = true;
        }
        for mid in &intl_models {
            regions.entry(mid.clone()).or_default().in_intl = true;
        }

        let mut combined = Vec::new();
        let mut seen = HashSet::new();
        let ordered = if active_is_intl {
            intl_models.into_iter().chain(cn_models)
        } else {
            cn_models.into_iter().chain(intl_models)
        };
        for mid in ordered {
            if seen.insert(mid.clone()) {
                combined.push(mid);
            }
        }

        if !combined.is_empty() {
            let snapshot = CatalogSnapshot {
                models: combined,
                windows: merge_region_windows(cn_windows, intl_windows),
                regions,
                region_uids: (cn_uid, intl_uid),
            };
            self.save_catalog_disk_cache(&sig.key, &snapshot);
            let mut guard = self.state.lock();
            guard.active = snapshot.clone();
            guard.active_pool_key = Some(sig.key.clone());
            guard.active_pool_fp = Some(sig.fp.clone());
            guard.last_empty_fetch_at = None;
            guard.last_empty_pool_fp = None;
            guard.by_uid.insert(
                sig.key,
                CachedModelsEntry {
                    snapshot: snapshot.clone(),
                    token_fp: sig.fp,
                    expires_at: Some(Instant::now() + MODELS_CACHE_TTL),
                },
            );
            return snapshot;
        }
        let fallback = if !cached_snapshot.models.is_empty() {
            cached_snapshot
        } else {
            self.load_catalog_disk_cache(&sig.key).unwrap_or_default()
        };
        let mut guard = self.state.lock();
        guard.active = fallback.clone();
        guard.active_pool_key = Some(sig.key);
        guard.active_pool_fp = Some(sig.fp.clone());
        guard.last_empty_fetch_at = Some(Instant::now());
        guard.last_empty_pool_fp = Some(sig.fp);
        fallback
    }

    fn catalog_disk_cache_path(&self, pool_key: &str) -> std::path::PathBuf {
        let hash = wb2a_atrest::sha256_hex8(pool_key.as_bytes());
        self.storage
            .paths()
            .app_dir
            .join("cache")
            .join("model-catalog")
            .join(format!("{hash}.json"))
    }

    fn save_catalog_disk_cache(&self, pool_key: &str, snap: &CatalogSnapshot) {
        if snap.models.is_empty() {
            return;
        }
        let path = self.catalog_disk_cache_path(pool_key);
        let regions_json: serde_json::Map<String, Value> = snap
            .regions
            .iter()
            .map(|(k, f)| (k.clone(), json!({ "in_cn": f.in_cn, "in_intl": f.in_intl })))
            .collect();
        let payload = json!({
            "models": snap.models,
            "windows": snap.windows,
            "regions": regions_json,
            "region_uids": [snap.region_uids.0, snap.region_uids.1],
        });
        if let Ok(text) = serde_json::to_string(&payload) {
            let _ = wb2a_types::fs_util::atomic_write_file(&path, &text);
        }
    }

    fn load_catalog_disk_cache(&self, pool_key: &str) -> Option<CatalogSnapshot> {
        let path = self.catalog_disk_cache_path(pool_key);
        if !path.is_file() {
            return None;
        }
        let text = wb2a_types::fs_util::read_text_strip_bom(&path).ok()?;
        let val: Value = serde_json::from_str(&text).ok()?;
        let models: Vec<String> = val
            .get("models")?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect();
        if models.is_empty() {
            return None;
        }
        let windows: HashMap<String, u64> = val
            .get("windows")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_u64()?)))
                    .collect()
            })
            .unwrap_or_default();
        let regions: HashMap<String, ModelRegionFlags> = val
            .get("regions")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            ModelRegionFlags {
                                in_cn: v.get("in_cn").and_then(Value::as_bool).unwrap_or(false),
                                in_intl: v.get("in_intl").and_then(Value::as_bool).unwrap_or(false),
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let r_uids = val.get("region_uids").and_then(Value::as_array);
        let cn_uid = r_uids.and_then(|a| a.first()).and_then(Value::as_str).map(ToOwned::to_owned);
        let intl_uid = r_uids.and_then(|a| a.get(1)).and_then(Value::as_str).map(ToOwned::to_owned);
        Some(CatalogSnapshot {
            models,
            windows,
            regions,
            region_uids: (cn_uid, intl_uid),
        })
    }

    pub fn reported_context_length(&self, model_id: &str) -> Option<u64> {
        let _ = self.sync_active_snapshot_for_pool();
        self.state
            .lock()
            .active
            .windows
            .get(model_id)
            .copied()
            .filter(|&w| w > 0)
    }

    pub async fn build_list_response(&self, default_list_mode: &str, anthropic_mode: bool) -> Value {
        let snapshot = self.fetch_remote_models_snapshot().await;
        let model_settings = self.storage.load_model_settings(false);
        let custom: Vec<String> = model_settings.keys().cloned().collect();
        let all_models: Vec<String> = Self::merge_model_ids(DEFAULT_MODELS, &snapshot.models, &custom)
            .into_iter()
            .filter(|m| {
                let mapped = MODEL_MAP
                    .iter()
                    .find(|(k, _)| *k == m.as_str())
                    .map(|(_, v)| *v)
                    .unwrap_or(m.as_str());
                mapped == m.as_str()
            })
            .collect();

        let app_settings = self.storage.load_app_settings(false);
        let mode_raw = app_settings
            .get("model_list_mode")
            .and_then(Value::as_str)
            .unwrap_or(default_list_mode);
        let list_mode = Self::normalize_list_mode(Some(mode_raw));
        let active_uid = self.cred.get_active_uid();
        let active_unavailable = self.storage.effective_unavailable(&active_uid);
        let (region_map, cn_uid, intl_uid, windows) = (
            snapshot.regions,
            snapshot.region_uids.0,
            snapshot.region_uids.1,
            snapshot.windows,
        );
        let cn_unavailable = cn_uid.as_deref().map(|u| self.storage.effective_unavailable(u));
        let intl_unavailable = intl_uid.as_deref().map(|u| self.storage.effective_unavailable(u));

        let mut data = Vec::new();
        for m in all_models {
            let flags = region_map.get(&m).copied().unwrap_or_default();
            let unavail_set = if flags.in_cn && !flags.in_intl {
                cn_unavailable.as_ref().unwrap_or(&active_unavailable)
            } else if flags.in_intl && !flags.in_cn {
                intl_unavailable.as_ref().unwrap_or(&active_unavailable)
            } else {
                &active_unavailable
            };
            let is_unavail = unavail_set.contains(&m);
            if list_mode == "available" && is_unavail {
                continue;
            }
            let mut item = json!({
                "id": m,
                "object": "model",
                "created": 1_700_000_000i64,
                "owned_by": flags.owned_by(),
                "availability": if is_unavail { "unavailable" } else { "available" },
            });
            if let Some(ctx) = windows.get(&m).copied().filter(|&w| w > 0) {
                if let Some(map) = item.as_object_mut() {
                    map.insert("context_length".into(), Value::from(ctx));
                }
            }
            data.push(item);
        }

        if anthropic_mode {
            let anth_data: Vec<Value> = data
                .iter()
                .map(|item| {
                    let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                    json!({
                        "type": "model",
                        "id": id,
                        "display_name": id,
                        "created_at": "2025-01-01T00:00:00Z",
                    })
                })
                .collect();
            let first_id = anth_data.first().and_then(|v| v.get("id")).cloned().unwrap_or(Value::Null);
            let last_id = anth_data.last().and_then(|v| v.get("id")).cloned().unwrap_or(Value::Null);
            json!({
                "data": anth_data,
                "has_more": false,
                "first_id": first_id,
                "last_id": last_id,
            })
        } else {
            json!({ "object": "list", "data": data })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::KernelPaths;
    use crate::turing::TuringTokenProvider;
    use axum::{routing::get, Json, Router};
    use uuid::Uuid;

    #[tokio::test]
    async fn fetches_models_merges_context_windows_and_respects_available_mode() {
        let dir = std::env::temp_dir().join(format!("wb2a_mod_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("accounts.json"),
            json!({
                "active_uid": "u1",
                "accounts": {
                    "u1": {
                        "auth": {"accessToken": "tok", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "u1"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let app = Router::new()
            .route(
                "/models",
                get(|| async {
                    Json(json!({
                        "code": 0,
                        "data": {
                            "models": [
                                {"id": "hunyuan-image-v3.0", "maxInputTokens": 128000},
                                {"id": "deepseek-v4-pro", "contextWindow": {"supportedLengths": [128000, 1000000]}}
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/v3/config",
                get(|| async {
                    Json(json!({
                        "code": 0,
                        "data": {
                            "models": [
                                {"id": "cloud-only-x", "maxAllowedSize": 256000}
                            ]
                        }
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = Arc::new(CredentialManager::new(Arc::clone(&stor), turing, None));
        let reg = ModelRegistry::new(stor, cred)
            .with_endpoint_overrides(format!("http://{addr}/models"), format!("http://{addr}/v3/config"));

        let list = reg.build_list_response("available", false).await;
        let data = list["data"].as_array().expect("data list");
        assert!(!data.iter().any(|m| m["id"] == "hunyuan-image-v3.0"));
        assert!(!data.iter().any(|m| m["id"] == "gpt-5.4"));
        let ds = data.iter().find(|m| m["id"] == "deepseek-v4-pro").unwrap();
        assert_eq!(ds["context_length"], 1_000_000);
        let anth = reg.build_list_response("available", true).await;
        assert_eq!(anth["has_more"], false);
        assert!(anth["data"].as_array().unwrap().iter().any(|m| m["id"] == "cloud-only-x"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn catalog_probe_fails_over_to_next_healthy_account_when_active_returns_401() {
        let dir = std::env::temp_dir().join(format!("wb2a_mod_fo_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("accounts.json"),
            json!({
                "active_uid": "u1",
                "accounts": {
                    "u1": {
                        "auth": {"accessToken": "dead-tok", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "u1"}
                    },
                    "u1_disabled": {
                        "disabled": true,
                        "auth": {"accessToken": "disabled-tok", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "u1_disabled"}
                    },
                    "u2": {
                        "auth": {"accessToken": "good-tok", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "u2"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let hit_disabled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hit_disabled_srv = Arc::clone(&hit_disabled);
        let app = Router::new().route(
            "/models",
            get(move |headers: axum::http::HeaderMap| {
                let hit_disabled_srv = Arc::clone(&hit_disabled_srv);
                async move {
                    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
                    if auth == "Bearer disabled-tok" {
                        hit_disabled_srv.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    if auth != "Bearer good-tok" {
                        return (
                            axum::http::StatusCode::UNAUTHORIZED,
                            Json(json!({"code": 40001, "message": "unauthorized"})),
                        );
                    }
                    (
                        axum::http::StatusCode::OK,
                        Json(json!({"code": 0, "data": {"models": [{"id": "failover-model-ok"}]}})),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = Arc::new(CredentialManager::new(Arc::clone(&stor), turing, None));
        let reg = ModelRegistry::new(stor, cred).with_endpoint_overrides(
            format!("http://{addr}/models"),
            format!("http://{addr}/models"),
        );

        let models = reg.fetch_remote_models().await;
        assert!(
            !hit_disabled.load(std::sync::atomic::Ordering::SeqCst),
            "disabled account must be skipped during catalog probe failover"
        );
        assert!(
            models.iter().any(|m| m == "failover-model-ok"),
            "expected catalog failover to u2, got {models:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn region_url_owned_by_and_scoped_availability_distinguish_cn_and_intl() {
        let cn_auth = json!({"domain": "www.codebuddy.cn"});
        let intl_auth = json!({"realm": "global", "domain": "www.workbuddy.ai"});
        assert_eq!(
            ModelRegistry::region_models_url(&cn_auth, false),
            format!("{}/v2/enterprises/personal/models", wb2a_types::accounts::UPSTREAM_BASE_CN)
        );
        assert_eq!(
            ModelRegistry::region_models_url(&intl_auth, true),
            format!("{}/v3/config", UPSTREAM_BASE_INTL)
        );
        assert_eq!(
            ModelRegionFlags { in_cn: true, in_intl: false }.owned_by(),
            "workbuddy-cn"
        );
        assert_eq!(
            ModelRegionFlags { in_cn: false, in_intl: true }.owned_by(),
            "workbuddy-intl"
        );
        assert_eq!(
            ModelRegionFlags { in_cn: true, in_intl: true }.owned_by(),
            "workbuddy"
        );
        assert_eq!(ModelRegionFlags::default().owned_by(), "codebuddy");

        let dir = std::env::temp_dir().join(format!("wb2a_mod_reg_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("accounts.json"),
            json!({
                "active_uid": "intl-u1",
                "accounts": {
                    "intl-u1": {
                        "auth": {"accessToken": "tok-i", "realm": "global", "domain": "www.workbuddy.ai", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "intl-u1"}
                    },
                    "cn-u1": {
                        "auth": {"accessToken": "tok-c", "domain": "www.codebuddy.cn", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "cn-u1"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("model_availability.json"),
            json!({
                "accounts": {
                    "cn-u1": {
                        "cn-only-m": {"source": "runtime-11102", "firstSeenMs": 1, "lastSeenMs": 1}
                    },
                    "intl-u1": {
                        "shared-m": {"source": "runtime-11102", "firstSeenMs": 1, "lastSeenMs": 1}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = Arc::new(CredentialManager::new(Arc::clone(&stor), turing, None));
        let reg = ModelRegistry::new(stor, cred);

        {
            let sig = reg.current_pool_signature();
            let mut regions = HashMap::new();
            regions.insert("cn-only-m".into(), ModelRegionFlags { in_cn: true, in_intl: false });
            regions.insert("intl-only-m".into(), ModelRegionFlags { in_cn: false, in_intl: true });
            regions.insert("shared-m".into(), ModelRegionFlags { in_cn: true, in_intl: true });
            let snapshot = CatalogSnapshot {
                models: vec!["intl-only-m".into(), "shared-m".into(), "cn-only-m".into()],
                windows: HashMap::new(),
                regions,
                region_uids: (Some("cn-u1".into()), Some("intl-u1".into())),
            };
            let mut guard = reg.state.lock();
            guard.active = snapshot.clone();
            guard.active_pool_key = Some(sig.key.clone());
            guard.active_pool_fp = Some(sig.fp.clone());
            guard.by_uid.insert(
                sig.key,
                CachedModelsEntry {
                    snapshot,
                    token_fp: sig.fp,
                    expires_at: Some(Instant::now() + MODELS_CACHE_TTL),
                },
            );
        }

        let resp = reg.build_list_response("all", false).await;
        let data = resp["data"].as_array().unwrap();
        let find = |id: &str| data.iter().find(|m| m["id"] == id).unwrap();
        assert_eq!(find("cn-only-m")["owned_by"], "workbuddy-cn");
        assert_eq!(find("cn-only-m")["availability"], "unavailable");
        assert_eq!(find("intl-only-m")["owned_by"], "workbuddy-intl");
        assert_eq!(find("intl-only-m")["availability"], "available");
        assert_eq!(find("shared-m")["owned_by"], "workbuddy");
        assert_eq!(find("shared-m")["availability"], "unavailable");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cache_hit_and_stale_fallback_restore_atomic_snapshot_on_a_b_a_switch() {
        let dir = std::env::temp_dir().join(format!("wb2a_mod_aba_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let write_pool = |active: &str, cn_uid: &str, intl_uid: &str| {
            std::fs::write(
                dir.join("accounts.json"),
                json!({
                    "active_uid": active,
                    "accounts": {
                        cn_uid: {
                            "auth": {"accessToken": format!("tok-{cn_uid}"), "domain": "www.codebuddy.cn", "expiresAt": 9_999_999_999_999i64},
                            "account": {"uid": cn_uid}
                        },
                        intl_uid: {
                            "auth": {"accessToken": format!("tok-{intl_uid}"), "realm": "global", "domain": "www.workbuddy.ai", "expiresAt": 9_999_999_999_999i64},
                            "account": {"uid": intl_uid}
                        }
                    }
                })
                .to_string(),
            )
            .unwrap();
        };
        std::fs::write(
            dir.join("model_availability.json"),
            json!({
                "accounts": {
                    "cn-a": { "cn-only-m": {"source": "runtime-11102", "firstSeenMs": 1, "lastSeenMs": 1} },
                    "intl-b": { "shared-m": {"source": "runtime-11102", "firstSeenMs": 1, "lastSeenMs": 1} }
                }
            })
            .to_string(),
        )
        .unwrap();

        let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_cn = Arc::clone(&fail_next);
        let fail_intl = Arc::clone(&fail_next);
        let app = Router::new()
            .route(
                "/v2/enterprises/personal/models",
                get(move |headers: axum::http::HeaderMap| {
                    let fail_cn = Arc::clone(&fail_cn);
                    async move {
                        if fail_cn.load(std::sync::atomic::Ordering::SeqCst) {
                            return (
                                axum::http::StatusCode::BAD_GATEWAY,
                                Json(json!({"code": 502, "msg": "down"})),
                            );
                        }
                        let uid = headers.get("x-user-id").and_then(|v| v.to_str().ok()).unwrap_or("");
                        if uid == "cn-a" {
                            (
                                axum::http::StatusCode::OK,
                                Json(json!({
                                    "code": 0,
                                    "data": {
                                        "models": [
                                            {"id": "cn-only-m", "maxInputTokens": 1_000_000},
                                            {"id": "shared-m", "maxInputTokens": 1_000_000}
                                        ]
                                    }
                                })),
                            )
                        } else {
                            (
                                axum::http::StatusCode::OK,
                                Json(json!({
                                    "code": 0,
                                    "data": {
                                        "models": [
                                            {"id": "cn-only-m", "maxInputTokens": 512_000},
                                            {"id": "shared-m", "maxInputTokens": 512_000},
                                            {"id": "b-only-m", "maxInputTokens": 64_000}
                                        ]
                                    }
                                })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/v3/config",
                get(move |headers: axum::http::HeaderMap| {
                    let fail_intl = Arc::clone(&fail_intl);
                    async move {
                        if fail_intl.load(std::sync::atomic::Ordering::SeqCst) {
                            return (
                                axum::http::StatusCode::BAD_GATEWAY,
                                Json(json!({"code": 502, "msg": "down"})),
                            );
                        }
                        let uid = headers.get("x-user-id").and_then(|v| v.to_str().ok()).unwrap_or("");
                        if uid == "intl-a" {
                            (
                                axum::http::StatusCode::OK,
                                Json(json!({
                                    "code": 0,
                                    "data": {
                                        "models": [
                                            {"id": "intl-only-m", "maxInputTokens": 128_000},
                                            {"id": "shared-m", "maxInputTokens": 200_000}
                                        ]
                                    }
                                })),
                            )
                        } else {
                            (
                                axum::http::StatusCode::OK,
                                Json(json!({
                                    "code": 0,
                                    "data": {
                                        "models": [
                                            {"id": "cn-only-m", "maxInputTokens": 512_000},
                                            {"id": "shared-m", "maxInputTokens": 512_000}
                                        ]
                                    }
                                })),
                            )
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = Arc::new(CredentialManager::new(Arc::clone(&stor), turing, None));
        let base = format!("http://{addr}");
        let reg = ModelRegistry::new(stor, Arc::clone(&cred))
            .with_region_base_overrides(base.clone(), base);

        // Pool A
        write_pool("cn-a", "cn-a", "intl-a");
        let resp_a1 = reg.build_list_response("all", false).await;
        assert_eq!(reg.model_region_scope("cn-only-m"), ModelRegionScope::CnOnly);
        let data_a1 = resp_a1["data"].as_array().unwrap();
        fn find_in<'a>(data: &'a [Value], id: &str) -> &'a Value {
            data.iter().find(|m| m["id"] == id).unwrap()
        }
        assert_eq!(find_in(data_a1, "cn-only-m")["owned_by"], "workbuddy-cn");
        assert_eq!(find_in(data_a1, "cn-only-m")["availability"], "unavailable");
        assert_eq!(find_in(data_a1, "shared-m")["context_length"], 200_000);

        // Pool B (overwrites active metadata with different region flags, UIDs, and windows)
        write_pool("cn-b", "cn-b", "intl-b");
        let resp_b = reg.build_list_response("all", false).await;
        let data_b = resp_b["data"].as_array().unwrap();
        assert_eq!(reg.model_region_scope("cn-only-m"), ModelRegionScope::Any);
        assert_eq!(find_in(data_b, "cn-only-m")["owned_by"], "workbuddy");
        assert_eq!(find_in(data_b, "shared-m")["context_length"], 512_000);
        assert_eq!(reg.reported_context_length("b-only-m"), Some(64_000));

        // Switch back to Pool A (cache hit) -> must restore Pool A snapshot atomically
        write_pool("cn-a", "cn-a", "intl-a");
        let resp_a2 = reg.build_list_response("all", false).await;
        let data_a2 = resp_a2["data"].as_array().unwrap();
        assert_eq!(reg.model_region_scope("cn-only-m"), ModelRegionScope::CnOnly);
        assert_eq!(find_in(data_a2, "cn-only-m")["owned_by"], "workbuddy-cn");
        assert_eq!(find_in(data_a2, "cn-only-m")["availability"], "unavailable");
        assert_eq!(find_in(data_a2, "intl-only-m")["owned_by"], "workbuddy-intl");
        assert_eq!(find_in(data_a2, "intl-only-m")["availability"], "available");
        assert_eq!(find_in(data_a2, "shared-m")["owned_by"], "workbuddy");
        assert_eq!(find_in(data_a2, "shared-m")["availability"], "available");
        assert_eq!(find_in(data_a2, "shared-m")["context_length"], 200_000);
        assert_eq!(reg.reported_context_length("b-only-m"), None);

        // Expire Pool A, switch back from Pool B while upstream fails -> stale fallback still restores A
        write_pool("cn-b", "cn-b", "intl-b");
        let _ = cred.read_all_accounts(true);
        let _ = reg.build_list_response("all", false).await;
        {
            let mut guard = reg.state.lock();
            guard.by_uid.get_mut("cn-a:c|intl-a:i").unwrap().expires_at =
                Some(Instant::now() - Duration::from_secs(1));
        }
        fail_next.store(true, std::sync::atomic::Ordering::SeqCst);
        write_pool("cn-a", "cn-a", "intl-a");
        let _ = cred.read_all_accounts(true);
        let resp_a3 = reg.build_list_response("all", false).await;
        let data_a3 = resp_a3["data"].as_array().unwrap();
        assert_eq!(find_in(data_a3, "cn-only-m")["owned_by"], "workbuddy-cn");
        assert_eq!(find_in(data_a3, "cn-only-m")["availability"], "unavailable");
        assert_eq!(find_in(data_a3, "shared-m")["context_length"], 200_000);
        assert_eq!(reg.reported_context_length("b-only-m"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cross_region_context_window_uses_safe_min_for_shared_models() {
        let dir = std::env::temp_dir().join(format!("wb2a_mod_win_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("accounts.json"),
            json!({
                "active_uid": "cn-u1",
                "accounts": {
                    "cn-u1": {
                        "auth": {"accessToken": "tok-c", "domain": "www.codebuddy.cn", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "cn-u1"}
                    },
                    "intl-u1": {
                        "auth": {"accessToken": "tok-i", "realm": "global", "domain": "www.workbuddy.ai", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "intl-u1"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let app = Router::new()
            .route(
                "/v2/enterprises/personal/models",
                get(|| async {
                    Json(json!({
                        "code": 0,
                        "data": {
                            "models": [
                                {"id": "cn-big-shared", "maxInputTokens": 1_000_000},
                                {"id": "intl-big-shared", "maxInputTokens": 200_000},
                                {"id": "one-sided-win", "maxInputTokens": 512_000},
                                {"id": "cn-only-win", "maxInputTokens": 1_000_000}
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/v3/config",
                get(|| async {
                    Json(json!({
                        "code": 0,
                        "data": {
                            "models": [
                                {"id": "cn-big-shared", "maxInputTokens": 200_000},
                                {"id": "intl-big-shared", "maxInputTokens": 1_000_000},
                                {"id": "one-sided-win"},
                                {"id": "intl-only-win", "maxInputTokens": 128_000}
                            ]
                        }
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = Arc::new(CredentialManager::new(Arc::clone(&stor), turing, None));
        let base = format!("http://{addr}");
        let reg = ModelRegistry::new(stor, cred).with_region_base_overrides(base.clone(), base);

        let resp = reg.build_list_response("all", false).await;
        let data = resp["data"].as_array().unwrap();
        let find = |id: &str| data.iter().find(|m| m["id"] == id).unwrap();
        assert_eq!(find("cn-big-shared")["context_length"], 200_000);
        assert_eq!(find("intl-big-shared")["context_length"], 200_000);
        assert_eq!(find("one-sided-win")["context_length"], 512_000);
        assert_eq!(find("cn-only-win")["context_length"], 1_000_000);
        assert_eq!(find("intl-only-win")["context_length"], 128_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn catalog_probe_skips_disabled_and_invalid_active_and_other_accounts() {
        let dir = std::env::temp_dir().join(format!("wb2a_mod_elig_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("accounts.json"),
            json!({
                "active_uid": "u_active_invalid",
                "accounts": {
                    "u_active_invalid": {
                        "auth": {
                            "accessToken": "active-invalid-tok",
                            "invalidReason": "revoked",
                            "expiresAt": 9_999_999_999_999i64
                        },
                        "account": {"uid": "u_active_invalid"}
                    },
                    "u_active_disabled": {
                        "disabled": true,
                        "auth": {"accessToken": "disabled-tok", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "u_active_disabled"}
                    },
                    "u_other_invalid": {
                        "auth": {
                            "accessToken": "other-invalid-tok",
                            "invalidReason": "  token expired  ",
                            "expiresAt": 9_999_999_999_999i64
                        },
                        "account": {"uid": "u_other_invalid"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let hit_tokens = Arc::new(Mutex::new(Vec::<String>::new()));
        let hit_tokens_srv = Arc::clone(&hit_tokens);
        let app = Router::new().route(
            "/models",
            get(move |headers: axum::http::HeaderMap| {
                let hit_tokens_srv = Arc::clone(&hit_tokens_srv);
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    hit_tokens_srv.lock().push(auth);
                    (
                        axum::http::StatusCode::OK,
                        Json(json!({"code": 0, "data": {"models": [{"id": "should-not-probe"}]}})),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = Arc::new(CredentialManager::new(Arc::clone(&stor), turing, None));
        let reg = ModelRegistry::new(stor, cred).with_endpoint_overrides(
            format!("http://{addr}/models"),
            format!("http://{addr}/models"),
        );

        let models = reg.fetch_remote_models().await;
        assert!(models.is_empty(), "no eligible accounts should yield empty catalog, got {models:?}");
        assert!(
            hit_tokens.lock().is_empty(),
            "ineligible active/other accounts must never be probed, got {:?}",
            *hit_tokens.lock()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn active_snapshot_invalidates_or_switches_when_account_pool_changes() {
        let dir = std::env::temp_dir().join(format!("wb2a_mod_pool_inv_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let write_pool = |active: &str, accounts: Value| {
            std::fs::write(
                dir.join("accounts.json"),
                json!({ "active_uid": active, "accounts": accounts }).to_string(),
            )
            .unwrap();
        };

        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_cn = Arc::clone(&hits);
        let app = Router::new()
            .route(
                "/v2/enterprises/personal/models",
                get(move |headers: axum::http::HeaderMap| {
                    let hits_cn = Arc::clone(&hits_cn);
                    async move {
                        hits_cn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let uid = headers.get("x-user-id").and_then(|v| v.to_str().ok()).unwrap_or("");
                        if uid == "cn-a" {
                            Json(json!({"code": 0, "data": {"models": [{"id": "cn-only-a"}]}}))
                        } else {
                            Json(json!({"code": 0, "data": {"models": [{"id": "shared-b"}]}}))
                        }
                    }
                }),
            )
            .route(
                "/v3/config",
                get(|headers: axum::http::HeaderMap| async move {
                    let uid = headers.get("x-user-id").and_then(|v| v.to_str().ok()).unwrap_or("");
                    if uid == "intl-a" {
                        Json(json!({"code": 0, "data": {"models": [{"id": "intl-only-a"}]}}))
                    } else {
                        Json(json!({"code": 0, "data": {"models": [{"id": "shared-b"}]}}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = Arc::new(CredentialManager::new(Arc::clone(&stor), turing, None));
        let base = format!("http://{addr}");
        let reg = ModelRegistry::new(stor, cred).with_region_base_overrides(base.clone(), base);

        let exp = 9_999_999_999_999i64;
        // Pool A loads catalog.
        write_pool(
            "cn-a",
            json!({
                "cn-a": {"auth": {"accessToken": "tok-ca", "domain": "www.codebuddy.cn", "expiresAt": exp}, "account": {"uid": "cn-a"}},
                "intl-a": {"auth": {"accessToken": "tok-ia", "realm": "global", "domain": "www.workbuddy.ai", "expiresAt": exp}, "account": {"uid": "intl-a"}}
            }),
        );
        let _ = reg.fetch_remote_models().await;
        assert!(reg.has_cached_regions());
        assert_eq!(reg.model_region_scope("cn-only-a"), ModelRegionScope::CnOnly);

        // Rotating active_uid within the same pool (e.g. roundrobin/failover) must keep snapshot valid.
        write_pool(
            "intl-a",
            json!({
                "cn-a": {"auth": {"accessToken": "tok-ca", "domain": "www.codebuddy.cn", "expiresAt": exp}, "account": {"uid": "cn-a"}},
                "intl-a": {"auth": {"accessToken": "tok-ia", "realm": "global", "domain": "www.workbuddy.ai", "expiresAt": exp}, "account": {"uid": "intl-a"}}
            }),
        );
        assert!(reg.has_cached_regions(), "active_uid rotation inside same pool must not invalidate active snapshot");
        assert_eq!(reg.model_region_scope("cn-only-a"), ModelRegionScope::CnOnly);

        // Switch to Pool B without calling /v1/models: stale Pool A active snapshot must invalidate.
        write_pool(
            "cn-b",
            json!({
                "cn-b": {"auth": {"accessToken": "tok-cb", "domain": "www.codebuddy.cn", "expiresAt": exp}, "account": {"uid": "cn-b"}},
                "intl-b": {"auth": {"accessToken": "tok-ib", "realm": "global", "domain": "www.workbuddy.ai", "expiresAt": exp}, "account": {"uid": "intl-b"}}
            }),
        );
        assert!(
            !reg.has_cached_regions(),
            "active snapshot from Pool A must not report cached regions for unseen Pool B"
        );
        assert_eq!(
            reg.model_region_scope("cn-only-a"),
            ModelRegionScope::Any,
            "stale Pool A CnOnly scope must not leak into unseen Pool B"
        );
        reg.warm_regions_if_needed().await;
        assert!(reg.has_cached_regions());
        assert_eq!(reg.model_region_scope("shared-b"), ModelRegionScope::Any);
        let hits_after_b = hits.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(hits_after_b, 2, "Pool B warm must fetch once");

        // Switch back to Pool A: must reuse Pool A's cached snapshot without hitting upstream.
        write_pool(
            "cn-a",
            json!({
                "cn-a": {"auth": {"accessToken": "tok-ca", "domain": "www.codebuddy.cn", "expiresAt": exp}, "account": {"uid": "cn-a"}},
                "intl-a": {"auth": {"accessToken": "tok-ia", "realm": "global", "domain": "www.workbuddy.ai", "expiresAt": exp}, "account": {"uid": "intl-a"}}
            }),
        );
        assert!(reg.has_cached_regions());
        assert_eq!(reg.model_region_scope("cn-only-a"), ModelRegionScope::CnOnly);
        reg.warm_regions_if_needed().await;
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            hits_after_b,
            "switching back to cached Pool A must not re-fetch upstream"
        );

        // Re-auth on Pool A (same UID, new accessToken): must invalidate active snapshot.
        write_pool(
            "cn-a",
            json!({
                "cn-a": {"auth": {"accessToken": "tok-ca-reauth", "domain": "www.codebuddy.cn", "expiresAt": exp}, "account": {"uid": "cn-a"}},
                "intl-a": {"auth": {"accessToken": "tok-ia", "realm": "global", "domain": "www.workbuddy.ai", "expiresAt": exp}, "account": {"uid": "intl-a"}}
            }),
        );
        assert!(
            !reg.has_cached_regions(),
            "re-authorized token on same UID must invalidate stale active snapshot"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_disk_cache_roundtrips_without_persisting_tokens() {
        let dir = std::env::temp_dir().join(format!("wb2a_catcache_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let storage = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = Arc::new(CredentialManager::new(Arc::clone(&storage), turing, None));
        let reg = ModelRegistry::new(storage, cred);

        let mut regions = HashMap::new();
        regions.insert("glm-5.3".to_owned(), ModelRegionFlags { in_cn: true, in_intl: false });
        let mut windows = HashMap::new();
        windows.insert("glm-5.3".to_owned(), 200_000);
        let snap = CatalogSnapshot {
            models: vec!["glm-5.3".to_owned()],
            windows,
            regions,
            region_uids: (Some("cn1".to_owned()), None),
        };
        reg.save_catalog_disk_cache("cn1:c", &snap);
        let path = reg.catalog_disk_cache_path("cn1:c");
        assert!(path.is_file());
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("accessToken") && !raw.contains("Bearer"));

        let loaded = reg.load_catalog_disk_cache("cn1:c").expect("cache should reload");
        assert_eq!(loaded.models, vec!["glm-5.3"]);
        assert_eq!(loaded.windows.get("glm-5.3"), Some(&200_000));
        assert!(loaded.regions.get("glm-5.3").is_some_and(|f| f.in_cn && !f.in_intl));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

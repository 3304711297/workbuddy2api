//! Multi-account rotation, per-(uid, model) monotonic cooldowns,
//! 11140 realm-bucketed restriction hold state machine, half-open probing,
//! and request-level override headers (`X-WorkBuddy-Account`, `X-WorkBuddy-Strategy`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};
use http::header::HeaderName;
use http::{HeaderMap, HeaderValue};
use parking_lot::Mutex;
use serde_json::{json, Value};

use wb2a_protocol::chat_errors::authoritative_code;
use wb2a_types::accounts::{upstream_base_for, UPSTREAM_BASE_INTL};

use crate::auth::{credential_readiness, CredentialManager};
use crate::classifier::{
    classify_11140, credit_exhausted_reset, extract_reset_ms, is_account_fault_signal,
    is_account_restriction, is_content_policy_violation, is_credit_exhausted_signal,
    is_rate_limit_signal, next_day_reset_ms, upstream_error_code, Class11140,
    ACCOUNT_FAULT_COOLDOWN_SEC, CREDIT_EXHAUSTED_MAX_SEC, DAILY_QUOTA_CODES, RATE_LIMIT_MAX_SEC,
    REQUEST_RATE_CODES,
};
use crate::storage::{now_epoch_ms, now_epoch_secs_f64, truncate_text, LogLevel, StorageService};

pub const RATE_LIMIT_CAP: usize = 64;
pub const ACCOUNT_COOLDOWN_CAP: usize = 256;
pub const FALLBACK_CAP: usize = 16;
pub const DAILY_QUOTA_FALLBACK_HOUR: u32 = 0;

pub const RESTRICTION_WINDOW_SEC: f64 = 900.0;
pub const RESTRICTION_HOLD_SEC: f64 = 1800.0;
pub const RESTRICTION_MIN_ACCOUNTS: usize = 2;
pub const RESTRICTION_PAUSE_BASE_SEC: f64 = 30.0;
pub const RESTRICTION_PAUSE_MAX_SEC: f64 = 600.0;
pub const RESTRICTION_CALM_RESET_SEC: f64 = 1800.0;

pub const ALL_COOLDOWN_RETRY_AFTER_SEC: u64 = 5;

#[derive(Clone, Debug)]
pub struct CooldownEntry {
    pub code: Value,
    pub kind: String,
    pub message: String,
    pub reset_at_ms: i64,
    pub reset_local: String,
    pub monotonic_until: Instant,
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
    pub uid: String,
    pub nickname: String,
}

#[derive(Clone, Debug)]
pub struct FallbackEvent {
    pub requested: String,
    pub actual: String,
    pub reason: String,
    pub count: u64,
    pub first_ms: i64,
    pub last_ms: i64,
}

#[derive(Clone, Debug)]
struct RestrictionBucket {
    hits: HashMap<String, Instant>,
    hold_until: Option<Instant>,
    streak: u32,
    last_trigger: Option<Instant>,
}

impl RestrictionBucket {
    fn new() -> Self {
        Self {
            hits: HashMap::new(),
            hold_until: None,
            streak: 0,
            last_trigger: None,
        }
    }
}

struct RateLimitInner {
    epoch: Instant,
    model_states: HashMap<String, CooldownEntry>,
    model_order: Vec<String>,
    account_cooldowns: HashMap<(String, String), CooldownEntry>,
    buckets: HashMap<String, RestrictionBucket>,
    global_hold_until: Option<Instant>,
    fallbacks: HashMap<String, FallbackEvent>,
    probes: HashSet<(String, String)>,
}

/// Snapshot of rate-limit state for `/api/rate_limit`.
pub struct RateLimitSnapshot {
    pub models_order: Vec<String>,
    pub model_states: HashMap<String, CooldownEntry>,
    pub account_cooldowns: Vec<((String, String), CooldownEntry)>,
    pub fallbacks: HashMap<String, FallbackEvent>,
}

/// Shared rate-limit, cooldown, 11140 hold, fallback, and half-open probe state.
pub struct RateLimitStore {
    inner: Mutex<RateLimitInner>,
}

impl Default for RateLimitStore {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimitStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(RateLimitInner {
                epoch: Instant::now(),
                model_states: HashMap::new(),
                model_order: Vec::new(),
                account_cooldowns: HashMap::new(),
                buckets: HashMap::new(),
                global_hold_until: None,
                fallbacks: HashMap::new(),
                probes: HashSet::new(),
            }),
        }
    }

    pub fn acquire_probe(&self, uid: &str, model: &str) -> bool {
        let mut inner = self.inner.lock();
        inner.probes.insert((uid.to_owned(), model.to_owned()))
    }

    pub fn release_probe(&self, uid: &str, model: &str) {
        let mut inner = self.inner.lock();
        inner.probes.remove(&(uid.to_owned(), model.to_owned()));
    }

    pub fn is_probe_inflight(&self, uid: &str, model: &str) -> bool {
        let inner = self.inner.lock();
        inner.probes.contains(&(uid.to_owned(), model.to_owned()))
    }

    pub fn reset_restriction_state(&self) {
        let mut inner = self.inner.lock();
        inner.buckets.clear();
        inner.global_hold_until = None;
    }

    pub fn restriction_hold_remaining(&self) -> f64 {
        let inner = self.inner.lock();
        let Some(until) = inner.global_hold_until else {
            return 0.0;
        };
        let now = Instant::now();
        if until > now {
            (until - now).as_secs_f64()
        } else {
            0.0
        }
    }

    pub fn restriction_pause_remaining(&self, realm: &str) -> f64 {
        let key = restriction_realm_key(realm);
        let inner = self.inner.lock();
        let Some(until) = inner.buckets.get(key).and_then(|b| b.hold_until) else {
            return 0.0;
        };
        let now = Instant::now();
        if until > now {
            (until - now).as_secs_f64()
        } else {
            0.0
        }
    }

    pub fn is_session_realm_paused(&self, session: &Value) -> bool {
        self.restriction_pause_remaining(account_realm(session)) > 0.0
    }

    pub fn note_account_restriction(
        &self,
        uid: &str,
        realm: &str,
        realm_pool_size: Option<usize>,
        known_realms: Option<&[String]>,
    ) -> f64 {
        if uid.is_empty() {
            return 0.0;
        }
        let now = Instant::now();
        let key = restriction_realm_key(realm).to_owned();
        let threshold = restriction_threshold(realm_pool_size);

        let mut inner = self.inner.lock();
        let bucket = inner
            .buckets
            .entry(key.clone())
            .or_insert_with(RestrictionBucket::new);

        let window = Duration::from_secs_f64(RESTRICTION_WINDOW_SEC);
        bucket
            .hits
            .retain(|_, ts| now.saturating_duration_since(*ts) <= window);
        bucket.hits.insert(uid.to_owned(), now);

        if bucket.hits.len() < threshold {
            return 0.0;
        }

        if let Some(last) = bucket.last_trigger {
            if now.saturating_duration_since(last).as_secs_f64() >= RESTRICTION_CALM_RESET_SEC {
                bucket.streak = 0;
            }
        }

        let exp_pow = bucket.streak.min(8);
        let pause = (RESTRICTION_PAUSE_BASE_SEC * (1u64 << exp_pow) as f64)
            .min(RESTRICTION_PAUSE_MAX_SEC);
        let pause_dur = Duration::from_secs_f64(pause);
        let new_until = now + pause_dur;
        bucket.hold_until = Some(match bucket.hold_until {
            Some(prev) if prev > new_until => prev,
            _ => new_until,
        });
        bucket.streak = bucket.streak.saturating_add(1);
        bucket.last_trigger = Some(now);
        bucket.hits.clear();
        let bucket_until = bucket.hold_until.unwrap_or(new_until);

        if let Some(known) = known_realms.filter(|r| !r.is_empty()) {
            let mut realms: Vec<String> = known
                .iter()
                .map(|r| restriction_realm_key(r).to_owned())
                .collect();
            if !realms.contains(&key) {
                realms.push(key);
            }
            realms.sort();
            realms.dedup();

            let mut holds = Vec::with_capacity(realms.len());
            let mut all_held = true;
            for r in &realms {
                match inner.buckets.get(r).and_then(|b| b.hold_until) {
                    Some(h) if h > now => holds.push(h),
                    _ => {
                        all_held = false;
                        break;
                    }
                }
            }
            inner.global_hold_until = if all_held {
                holds.into_iter().min()
            } else {
                None
            };
        } else {
            inner.global_hold_until = Some(match inner.global_hold_until {
                Some(prev) if prev > bucket_until => prev,
                _ => bucket_until,
            });
        }

        pause
    }

    pub fn record_account_restriction(
        &self,
        uid: &str,
        model: &str,
        err_text: &str,
        hold_sec: Option<f64>,
        nickname: &str,
    ) {
        if uid.is_empty() {
            return;
        }
        let hold = hold_sec.unwrap_or(RESTRICTION_HOLD_SEC).max(0.0);
        let now_ms = now_epoch_ms();
        let mono_now = Instant::now();
        let reset_ms = now_ms + (hold * 1000.0) as i64;
        let mut entry = CooldownEntry {
            code: json!(11140),
            kind: "account_restricted".to_owned(),
            message: truncate_text(err_text, 300),
            reset_at_ms: reset_ms,
            reset_local: format_local_hms(reset_ms),
            monotonic_until: mono_now + Duration::from_secs_f64(hold),
            first_seen_ms: now_ms,
            last_seen_ms: now_ms,
            uid: uid.to_owned(),
            nickname: nickname.to_owned(),
        };

        let mut inner = self.inner.lock();
        let key = (uid.to_owned(), model.to_owned());
        evict_account_cooldowns_if_full(&mut inner.account_cooldowns, &key, mono_now);
        if let Some(old) = inner.account_cooldowns.get(&key) {
            if old.reset_at_ms > entry.reset_at_ms {
                entry.reset_at_ms = old.reset_at_ms;
                entry.reset_local = old.reset_local.clone();
            }
            if old.monotonic_until > entry.monotonic_until {
                entry.monotonic_until = old.monotonic_until;
            }
            entry.first_seen_ms = old.first_seen_ms;
        }
        inner.account_cooldowns.insert(key, entry);
    }

    pub fn record_rate_limit(
        &self,
        model: &str,
        err_text: &str,
        uid: Option<&str>,
        status_code: Option<u16>,
        nickname: &str,
    ) {
        let credit_exhausted = is_credit_exhausted_signal(status_code, err_text);
        let account_fault = !credit_exhausted && is_account_fault_signal(status_code, err_text);
        if !credit_exhausted && !account_fault && !is_rate_limit_signal(status_code, err_text) {
            return;
        }

        let now_ms = now_epoch_ms();
        let mono_now = Instant::now();
        let mut real_code = upstream_error_code(err_text);
        if real_code.is_none() {
            real_code = if credit_exhausted {
                Some(json!(14018))
            } else if account_fault {
                Some(json!(14017))
            } else {
                None
            };
        }

        let (mut reset_ms, mut reset_local, delta_sec, kind) = if credit_exhausted {
            let (r_ms, r_loc) = credit_exhausted_reset(err_text);
            let delta = ((r_ms - now_ms) as f64 / 1000.0).clamp(5.0, CREDIT_EXHAUSTED_MAX_SEC);
            (r_ms, r_loc, delta, "credit_exhausted")
        } else if account_fault {
            let jitter = uniform_f64(-45.0, 45.0);
            let delta = ACCOUNT_FAULT_COOLDOWN_SEC + jitter;
            let r_ms = ((now_epoch_secs_f64() + delta) * 1000.0) as i64;
            (r_ms, format_local_hms(r_ms), delta, "account_fault")
        } else {
            let hit = extract_reset_ms(err_text);
            let code_str = real_code.as_ref().map(value_to_code_str).unwrap_or_default();
            let is_daily = !code_str.is_empty() && DAILY_QUOTA_CODES.contains(&code_str.as_str());
            let is_req_rate =
                !code_str.is_empty() && REQUEST_RATE_CODES.contains(&code_str.as_str());
            let (r_ms, r_loc, delta) = if let Some((h_ms, h_loc)) = hit {
                let max_sec = if is_req_rate { 120.0 } else { RATE_LIMIT_MAX_SEC };
                let d = ((h_ms - now_ms) as f64 / 1000.0).clamp(5.0, max_sec);
                (h_ms, h_loc, d)
            } else if is_daily {
                let (d_ms, d_loc) = next_day_reset_ms(DAILY_QUOTA_FALLBACK_HOUR);
                let d = ((d_ms - now_ms) as f64 / 1000.0).clamp(5.0, RATE_LIMIT_MAX_SEC);
                (d_ms, d_loc, d)
            } else if is_req_rate {
                let jitter = uniform_f64(-5.0, 5.0);
                let d = 20.0 + jitter;
                let r_ms = ((now_epoch_secs_f64() + d) * 1000.0) as i64;
                (r_ms, format_local_hms(r_ms), d)
            } else {
                let jitter = uniform_f64(-45.0, 45.0);
                let d = 300.0 + jitter;
                let r_ms = ((now_epoch_secs_f64() + d) * 1000.0) as i64;
                (r_ms, format_local_hms(r_ms), d)
            };
            let k = if is_daily {
                "daily_quota"
            } else if is_req_rate {
                "request_rate"
            } else {
                "rate_limit"
            };
            (r_ms, r_loc, delta, k)
        };

        let mut monotonic_until = mono_now + Duration::from_secs_f64(delta_sec.max(0.0));
        let curr_uid = uid.unwrap_or("").to_owned();

        let mut inner = self.inner.lock();
        if !inner.model_states.contains_key(model) && inner.model_states.len() >= RATE_LIMIT_CAP {
            let expired: Vec<String> = inner
                .model_states
                .iter()
                .filter(|(_, e)| e.reset_at_ms <= now_ms)
                .map(|(k, _)| k.clone())
                .collect();
            for k in expired {
                inner.model_states.remove(&k);
                inner.model_order.retain(|m| m != &k);
            }
            if inner.model_states.len() >= RATE_LIMIT_CAP {
                if let Some(oldest) = inner
                    .model_states
                    .iter()
                    .min_by_key(|(_, e)| e.last_seen_ms)
                    .map(|(k, _)| k.clone())
                {
                    inner.model_states.remove(&oldest);
                    inner.model_order.retain(|m| m != &oldest);
                }
            }
        }

        let prev_first_seen = inner
            .model_states
            .get(model)
            .map(|p| (p.reset_at_ms, p.first_seen_ms));
        if let Some(old_state) = inner.model_states.get(model) {
            if old_state.uid == curr_uid {
                if old_state.reset_at_ms > reset_ms {
                    reset_ms = old_state.reset_at_ms;
                    reset_local = old_state.reset_local.clone();
                }
                if old_state.monotonic_until > monotonic_until {
                    monotonic_until = old_state.monotonic_until;
                }
            }
        }

        let first_seen_ms = match prev_first_seen {
            Some((prev_reset, prev_first)) if prev_reset == reset_ms => prev_first,
            _ => now_ms,
        };

        let entry = CooldownEntry {
            code: real_code.unwrap_or_else(|| json!(if credit_exhausted { 14018 } else { 6004 })),
            kind: kind.to_owned(),
            message: truncate_text(err_text, 300),
            reset_at_ms: reset_ms,
            reset_local,
            monotonic_until,
            first_seen_ms,
            last_seen_ms: now_ms,
            uid: curr_uid.clone(),
            nickname: nickname.to_owned(),
        };

        if !inner.model_states.contains_key(model) {
            inner.model_order.push(model.to_owned());
        }
        inner.model_states.insert(model.to_owned(), entry.clone());

        if !curr_uid.is_empty() {
            let acc_key = (curr_uid, model.to_owned());
            evict_account_cooldowns_if_full(&mut inner.account_cooldowns, &acc_key, mono_now);
            let mut acc_entry = entry;
            if let Some(old_acc) = inner.account_cooldowns.get(&acc_key) {
                if old_acc.reset_at_ms > acc_entry.reset_at_ms {
                    acc_entry.reset_at_ms = old_acc.reset_at_ms;
                    acc_entry.reset_local = old_acc.reset_local.clone();
                }
                if old_acc.monotonic_until > acc_entry.monotonic_until {
                    acc_entry.monotonic_until = old_acc.monotonic_until;
                }
            }
            inner.account_cooldowns.insert(acc_key, acc_entry);
        }
    }

    pub fn is_account_cooldown(&self, uid: &str, model: &str) -> bool {
        if uid.is_empty() {
            return false;
        }
        let mono_now = Instant::now();
        let mut inner = self.inner.lock();
        let key = (uid.to_owned(), model.to_owned());
        let Some(entry) = inner.account_cooldowns.get(&key) else {
            return false;
        };
        if mono_now >= entry.monotonic_until {
            inner.account_cooldowns.remove(&key);
            return false;
        }
        true
    }

    /// Monotonic-relative ordering key matching Python `_get_cooldown_reset_ms`.
    pub fn get_cooldown_order_key(&self, uid: &str, model: &str) -> f64 {
        let inner = self.inner.lock();
        let key = (uid.to_owned(), model.to_owned());
        inner
            .account_cooldowns
            .get(&key)
            .map(|e| {
                e.monotonic_until
                    .saturating_duration_since(inner.epoch)
                    .as_secs_f64()
            })
            .unwrap_or(0.0)
    }

    pub fn clear_account_cooldown(&self, uid: &str, model: &str, req_start_ms: Option<f64>) {
        if uid.is_empty() {
            return;
        }
        let mut inner = self.inner.lock();
        let key = (uid.to_owned(), model.to_owned());
        let Some(entry) = inner.account_cooldowns.get(&key) else {
            return;
        };
        if let Some(start_ms) = req_start_ms {
            if (entry.last_seen_ms as f64) > start_ms {
                return;
            }
        }
        inner.account_cooldowns.remove(&key);
    }

    pub fn record_fallback_event(&self, requested: &str, actual: &str, reason: &str) {
        if requested.is_empty() || actual.is_empty() || requested == actual {
            return;
        }
        let now_ms = now_epoch_ms();
        let mut inner = self.inner.lock();
        if let Some(prev) = inner.fallbacks.get_mut(requested) {
            if prev.actual == actual {
                prev.count += 1;
                prev.last_ms = now_ms;
                return;
            }
        }
        if !inner.fallbacks.contains_key(requested) && inner.fallbacks.len() >= FALLBACK_CAP {
            if let Some(oldest) = inner
                .fallbacks
                .iter()
                .min_by_key(|(_, e)| e.last_ms)
                .map(|(k, _)| k.clone())
            {
                inner.fallbacks.remove(&oldest);
            }
        }
        inner.fallbacks.insert(
            requested.to_owned(),
            FallbackEvent {
                requested: requested.to_owned(),
                actual: actual.to_owned(),
                reason: if reason.is_empty() {
                    "unknown".to_owned()
                } else {
                    reason.to_owned()
                },
                count: 1,
                first_ms: now_ms,
                last_ms: now_ms,
            },
        );
    }

    pub fn snapshot(&self) -> RateLimitSnapshot {
        let inner = self.inner.lock();
        RateLimitSnapshot {
            models_order: inner.model_order.clone(),
            model_states: inner.model_states.clone(),
            account_cooldowns: inner
                .account_cooldowns
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            fallbacks: inner.fallbacks.clone(),
        }
    }
}

fn evict_account_cooldowns_if_full(
    map: &mut HashMap<(String, String), CooldownEntry>,
    key: &(String, String),
    mono_now: Instant,
) {
    if map.contains_key(key) || map.len() < ACCOUNT_COOLDOWN_CAP {
        return;
    }
    map.retain(|_, v| v.monotonic_until > mono_now);
    if map.len() < ACCOUNT_COOLDOWN_CAP {
        return;
    }
    if let Some(oldest_key) = map
        .iter()
        .min_by_key(|(_, v)| v.last_seen_ms)
        .map(|(k, _)| k.clone())
    {
        map.remove(&oldest_key);
    }
}

pub fn account_realm(session: &Value) -> &'static str {
    let auth = session.get("auth").unwrap_or(&Value::Null);
    if upstream_base_for(auth) == UPSTREAM_BASE_INTL {
        "global"
    } else {
        "cn"
    }
}

pub fn restriction_realm_key(realm: &str) -> &'static str {
    match realm.trim().to_ascii_lowercase().as_str() {
        "global" | "intl" | "international" => "global",
        _ => "cn",
    }
}

pub fn restriction_threshold(realm_pool_size: Option<usize>) -> usize {
    let size = realm_pool_size.unwrap_or(0);
    RESTRICTION_MIN_ACCOUNTS.max(size / 10)
}

pub fn restriction_scope_for_accounts(
    store: &RateLimitStore,
    accounts: &[(String, Value)],
    uid: &str,
    model: &str,
) -> (String, usize, Vec<String>) {
    let mut counts: HashMap<&'static str, usize> = HashMap::from([("cn", 0), ("global", 0)]);
    let mut known: HashSet<&'static str> = HashSet::new();
    let mut found: Option<&'static str> = None;

    for (u, session) in accounts {
        let r = account_realm(session);
        known.insert(r);
        if u == uid {
            found = Some(r);
        }
        if !model.is_empty() && store.is_account_cooldown(u, model) {
            continue;
        }
        *counts.entry(r).or_insert(0) += 1;
    }

    let realm = found.unwrap_or("cn");
    let mut known_list: Vec<String> = known.into_iter().map(|s| s.to_owned()).collect();
    known_list.sort();
    let healthy = counts.get(realm).copied().unwrap_or(0);
    (realm.to_owned(), healthy, known_list)
}

pub fn record_inband_penalty(
    store: &RateLimitStore,
    rotator: Option<&AccountRotator>,
    uid: &str,
    model_name: &str,
    err_payload: &str,
    failover_attempted: bool,
) {
    if is_content_policy_violation(200, err_payload) {
        return;
    }
    if is_account_restriction(200, err_payload) {
        if !failover_attempted {
            if !uid.is_empty() {
                store.record_account_restriction(uid, model_name, err_payload, None, "");
            }
            if let Some(rot) = rotator {
                let all_accs = rot.get_all_accounts();
                let (realm, healthy, known_realms) =
                    restriction_scope_for_accounts(store, &all_accs, uid, model_name);
                store.note_account_restriction(uid, &realm, Some(healthy), Some(&known_realms));
            }
        }
        return;
    }
    let nick = rotator.map(|r| r.nickname_for(uid)).unwrap_or_default();
    store.record_rate_limit(model_name, err_payload, Some(uid), Some(200), &nick);
}

pub fn parse_expiry_timestamp(v: &Value) -> i64 {
    if v.is_null() || v.is_boolean() {
        return 0;
    }
    if let Some(n) = v.as_i64() {
        if n <= 0 {
            return 0;
        }
        return if n > 1_000_000_000_000 { n / 1000 } else { n };
    }
    if let Some(f) = v.as_f64() {
        if !f.is_finite() || f <= 0.0 {
            return 0;
        }
        let val = f as i64;
        return if val > 1_000_000_000_000 {
            val / 1000
        } else {
            val
        };
    }
    let Some(raw) = v.as_str() else {
        return 0;
    };
    let s = raw.trim();
    if s.is_empty() {
        return 0;
    }
    if let Ok(val) = s.parse::<i64>() {
        if val <= 0 {
            return 0;
        }
        return if val > 1_000_000_000_000 {
            val / 1000
        } else {
            val
        };
    }
    let head = s.split('.').next().unwrap_or(s);
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(head, fmt) {
            return Local
                .from_local_datetime(&dt)
                .earliest()
                .map(|ldt| ldt.timestamp())
                .unwrap_or_else(|| dt.and_utc().timestamp());
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(head, "%Y-%m-%d") {
        if let Some(dt) = d.and_hms_opt(0, 0, 0) {
            return Local
                .from_local_datetime(&dt)
                .earliest()
                .map(|ldt| ldt.timestamp())
                .unwrap_or_else(|| dt.and_utc().timestamp());
        }
    }
    0
}

pub fn all_cooldown_response_parts(protocol: &str, model_name: &str) -> (u16, HeaderMap, Value) {
    let message = format!(
        "模型 {model_name} 所有账号均处于冷却中，正在执行单飞探测自愈，请稍后重试"
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("retry-after"),
        HeaderValue::from_str(&ALL_COOLDOWN_RETRY_AFTER_SEC.to_string()).unwrap(),
    );
    let body = if protocol == "anthropic" {
        json!({
            "type": "error",
            "error": {
                "type": "rate_limit_error",
                "message": message,
            }
        })
    } else {
        json!({
            "error": {
                "message": message,
                "type": "rate_limit_error",
                "code": "all_accounts_cooldown",
            }
        })
    };
    (429, headers, body)
}

#[derive(Debug)]
pub enum SelectOutcome {
    Selected {
        uid: String,
        headers: HeaderMap,
        probe_acquired: bool,
    },
    AllCooldownBusy,
    RestrictionHold {
        remain_secs: f64,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum RotatorError {
    #[error("未找到登录凭据，请先在桌面端登录 CodeBuddy/WorkBuddy")]
    NoCredentials(String),
}

struct RotatorInner {
    mode: String,
    rotate_count: usize,
    req_counter: usize,
    failover_counter: usize,
}

enum SelectPlan {
    Override(String),
    Active,
    Target(String),
    Probe(String),
    Busy,
    RestrictionHold(f64),
}

/// Multi-account scheduling and failover engine.
pub struct AccountRotator {
    cred: Option<Arc<CredentialManager>>,
    storage: Option<Arc<StorageService>>,
    store: Arc<RateLimitStore>,
    inner: Mutex<RotatorInner>,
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
            inner: Mutex::new(RotatorInner {
                mode: normalize_rotator_mode(mode),
                rotate_count: rotate_count.max(1),
                req_counter: 0,
                failover_counter: 0,
            }),
        }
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

    fn is_account_available(&self, uid: &str, session: &Value, model: &str) -> bool {
        !self.store.is_account_cooldown(uid, model) && !self.store.is_session_realm_paused(session)
    }

    pub fn get_candidate_uids(&self, model: &str) -> Vec<String> {
        self.get_all_accounts()
            .into_iter()
            .filter(|(uid, session)| self.is_account_available(uid, session, model))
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
        let all_accs = self.get_all_accounts();
        if all_accs.is_empty() {
            return Vec::new();
        }
        let ready: Vec<String> = all_accs
            .iter()
            .filter(|(uid, session)| self.is_account_available(uid, session, model))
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

    fn get_top_tier_uids(&self, uids: &[String]) -> Vec<String> {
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
        let mut target_uid = None;
        if let Some(raw_acc) = req_account {
            let cleaned = raw_acc.trim();
            if !cleaned.is_empty() {
                let all_accs = self.get_all_accounts();
                if let Some((uid, session)) = all_accs.iter().find(|(u, _)| u == cleaned) {
                    if self.is_account_available(uid, session, model) {
                        target_uid = Some(uid.clone());
                    } else {
                        self.log(
                            LogLevel::Debug,
                            &format!(
                                "⚠️ [Header 门禁] X-WorkBuddy-Account 指定账号 {}... 处于冷却或域暂停中，放弃指定并回退策略",
                                prefix8(uid)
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
                        if self.is_account_available(cand, session, model) {
                            target_uid = Some(cand.to_owned());
                        } else {
                            self.log(
                                LogLevel::Debug,
                                &format!(
                                    "⚠️ [Header 门禁] X-WorkBuddy-Account 指定别名账号 {}... 处于冷却或域暂停中，放弃指定并回退策略",
                                    prefix8(cand)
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

    fn probe_or_busy_plan(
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

    pub async fn select_account(
        &self,
        model: &str,
        override_uid: Option<&str>,
        override_mode: Option<&str>,
    ) -> Result<SelectOutcome, RotatorError> {
        let Some(cred) = self.cred.as_ref() else {
            return Err(RotatorError::NoCredentials(
                "未找到登录凭据，请先在桌面端登录 CodeBuddy/WorkBuddy".into(),
            ));
        };

        let all_accs = self.get_all_accounts();
        let active_uid = cred.get_active_uid();
        let unpaused_accs: Vec<(&str, &Value)> = all_accs
            .iter()
            .filter(|(_, session)| !self.store.is_session_realm_paused(session))
            .map(|(u, s)| (u.as_str(), s))
            .collect();
        let active_realm_paused = all_accs
            .iter()
            .find(|(u, _)| u == &active_uid)
            .is_some_and(|(_, s)| self.store.is_session_realm_paused(s));
        let candidates = self.get_candidate_uids_tiered(model);
        let top_tier = if candidates.is_empty() {
            Vec::new()
        } else {
            self.get_top_tier_uids(&candidates)
        };

        let (plan, switch_to) = {
            let mut inner = self.inner.lock();
            let mut plan = SelectPlan::Active;
            let mut switch_to: Option<String> = None;

            if !all_accs.is_empty() && unpaused_accs.is_empty() {
                let min_remain = all_accs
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
                    if unpaused_accs.iter().any(|(u, _)| *u == ov_uid) {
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

                if effective_mode == "off" || unpaused_accs.len() <= 1 {
                    if active_realm_paused {
                        if let Some(first) = candidates.first() {
                            plan = SelectPlan::Target(first.clone());
                        } else {
                            plan = self.probe_or_busy_plan(
                                &unpaused_accs,
                                &active_uid,
                                active_realm_paused,
                                model,
                            );
                        }
                    } else {
                        plan = SelectPlan::Active;
                    }
                } else if candidates.is_empty() {
                    plan = self.probe_or_busy_plan(
                        &unpaused_accs,
                        &active_uid,
                        active_realm_paused,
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
                    if active_realm_paused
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
                    .get_headers_for_uid(&uid)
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
                match cred.get_headers_for_uid(&uid).await {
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
                    .get_headers_for_uid(&uid)
                    .await
                    .map_err(RotatorError::NoCredentials)?;
                Ok(SelectOutcome::Selected {
                    uid,
                    headers,
                    probe_acquired: false,
                })
            }
            SelectPlan::Target(_) | SelectPlan::Active => {
                let headers = cred
                    .get_headers()
                    .await
                    .map_err(RotatorError::NoCredentials)?;
                Ok(SelectOutcome::Selected {
                    uid: active_uid,
                    headers,
                    probe_acquired: false,
                })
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
                .get_candidate_uids_tiered(model)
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
        cred.switch_active_account(&next_uid);
        let new_headers = cred.get_headers_for_uid(&next_uid).await.ok()?;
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

    fn log(&self, level: LogLevel, msg: &str) {
        if let Some(ref storage) = self.storage {
            storage.write_log(level, msg);
        }
    }
}

/// Anti-risk jitter before failover retry or blank-refusal retry (`0.5s ~ 1.2s`).
pub async fn failover_jitter(enabled: bool) {
    if !enabled {
        return;
    }
    let jitter_secs = uniform_f64(0.5, 1.2);
    tokio::time::sleep(Duration::from_secs_f64(jitter_secs)).await;
}

fn uniform_f64(lo: f64, hi: f64) -> f64 {
    let unit = ((rand::random::<u64>() >> 11) as f64) / ((1u64 << 53) as f64);
    lo + (hi - lo) * unit
}

/// Classify `11140` restriction when deciding whether stream errors trigger cooldowns/holds.
pub fn is_restriction_or_policy(status_code: u16, err_text: &str) -> Class11140 {
    classify_11140(status_code, err_text)
}

fn normalize_rotator_mode(mode: &str) -> String {
    match mode.trim().to_ascii_lowercase().as_str() {
        "failover" => "failover".to_owned(),
        "roundrobin" | "round_robin" => "roundrobin".to_owned(),
        "expire_priority" => "expire_priority".to_owned(),
        _ => "off".to_owned(),
    }
}

fn session_expire_at(session: &Value) -> i64 {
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

fn extract_err_code_str(err_text: &str) -> Option<String> {
    let v: Value = serde_json::from_str(err_text).ok()?;
    if let Some(auth_code) = authoritative_code(&v) {
        return Some(auth_code);
    }
    v.get("code")
        .map(value_to_code_str)
        .filter(|s| !s.is_empty())
}

fn value_to_code_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn format_local_hms(epoch_ms: i64) -> String {
    Local
        .timestamp_millis_opt(epoch_ms)
        .single()
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_default()
}

fn format_local_day(epoch_secs: i64) -> String {
    Local
        .timestamp_opt(epoch_secs, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "9999-99-99".to_owned())
}

fn prefix8(s: &str) -> &str {
    let end = s.char_indices().nth(8).map(|(i, _)| i).unwrap_or(s.len());
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::CredentialManager;
    use crate::storage::{KernelPaths, StorageService};
    use crate::turing::TuringTokenProvider;
    use std::path::PathBuf;

    struct TempGuard(PathBuf);
    impl TempGuard {
        fn new() -> Self {
            let p =
                std::env::temp_dir().join(format!("wb2a-rotator-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_accounts_env(
        accounts_json: Value,
    ) -> (TempGuard, Arc<CredentialManager>, Arc<StorageService>) {
        let dir = TempGuard::new();
        let app_dir = dir.0.join("app");
        let wb_dir = dir.0.join("wb");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::create_dir_all(&wb_dir).unwrap();
        std::fs::write(
            app_dir.join("accounts.json"),
            serde_json::to_string_pretty(&accounts_json).unwrap(),
        )
        .unwrap();

        let paths = KernelPaths {
            app_dir,
            legacy_app_dir: None,
            auth_dirs: vec![wb_dir],
            usage_log: None,
            snapshots_log: None,
            log_path: None,
            log_level: LogLevel::Info,
            log_payloads: false,
            snapshots_enabled: false,
            snapshots_keep: 100,
        };
        let storage = Arc::new(StorageService::new(paths));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| {
            Box::pin(async { None })
        }));
        let cred = Arc::new(
            CredentialManager::new(Arc::clone(&storage), turing, None)
                .with_test_overrides(None, None, None),
        );
        (dir, cred, storage)
    }

    fn future_session(uid: &str, nick: &str, domain: &str, expire_in_days: i64) -> Value {
        let exp_token = chrono::Utc::now().timestamp_millis() + 86_400_000;
        let exp_credit = chrono::Utc::now().timestamp() + expire_in_days * 86_400;
        json!({
            "auth": {
                "accessToken": format!("tok-{uid}"),
                "refreshToken": format!("ref-{uid}"),
                "expiresAt": exp_token,
                "domain": domain,
                "realm": if domain.contains("workbuddy.ai") { "global" } else { "cn" },
            },
            "account": {
                "uid": uid,
                "nickname": nick,
            },
            "credit": {
                "soonest_expire_at": exp_credit,
            }
        })
    }

    #[test]
    fn rate_limit_monotonic_max_and_late_clear_guard() {
        let store = RateLimitStore::new();
        store.record_rate_limit(
            "glm-5",
            r#"{"code":6004,"msg":"rate limit"}"#,
            Some("u1"),
            Some(429),
            "Alice",
        );
        assert!(store.is_account_cooldown("u1", "glm-5"));
        let first_snap = store.snapshot();
        let long_reset = first_snap.model_states["glm-5"].reset_at_ms;

        store.record_rate_limit(
            "glm-5",
            r#"{"code":14003,"msg":"busy"}"#,
            Some("u1"),
            Some(429),
            "Alice",
        );
        let second_snap = store.snapshot();
        assert_eq!(second_snap.model_states["glm-5"].reset_at_ms, long_reset);

        let before_ms = (second_snap.account_cooldowns[0].1.last_seen_ms - 10_000) as f64;
        store.clear_account_cooldown("u1", "glm-5", Some(before_ms));
        assert!(store.is_account_cooldown("u1", "glm-5"));

        let after_ms = (second_snap.account_cooldowns[0].1.last_seen_ms + 10_000) as f64;
        store.clear_account_cooldown("u1", "glm-5", Some(after_ms));
        assert!(!store.is_account_cooldown("u1", "glm-5"));
    }

    #[test]
    fn restriction_11140_realm_isolation_and_backoff() {
        let store = RateLimitStore::new();
        let realms = vec!["cn".to_owned(), "global".to_owned()];

        store.record_account_restriction("u1", "glm-5", "账号存在异常行为", None, "A");
        assert!(store.is_account_cooldown("u1", "glm-5"));
        assert!(!store.snapshot().model_states.contains_key("glm-5"));

        assert_eq!(
            store.note_account_restriction("u1", "cn", Some(10), Some(&realms)),
            0.0
        );
        assert_eq!(
            store.note_account_restriction("u1", "cn", Some(10), Some(&realms)),
            0.0
        );
        let pause1 = store.note_account_restriction("u2", "cn", Some(10), Some(&realms));
        assert!((pause1 - 30.0).abs() < 0.01);
        assert!(store.restriction_pause_remaining("cn") > 20.0);
        assert_eq!(store.restriction_pause_remaining("global"), 0.0);
        assert_eq!(store.restriction_hold_remaining(), 0.0);

        store.note_account_restriction("g1", "global", Some(5), Some(&realms));
        let gp = store.note_account_restriction("g2", "global", Some(5), Some(&realms));
        assert!((gp - 30.0).abs() < 0.01);
        assert!(store.restriction_hold_remaining() > 20.0);

        store.note_account_restriction("u3", "cn", Some(10), Some(&realms));
        let pause2 = store.note_account_restriction("u4", "cn", Some(10), Some(&realms));
        assert!((pause2 - 60.0).abs() < 0.01);
    }

    #[tokio::test]
    async fn rotator_fail_open_headers_tiered_selection_and_half_open_probe() {
        let (_dir, cred, storage) = make_accounts_env(json!({
            "active_uid": "u1",
            "accounts": {
                "u1": future_session("u1", "Alice", "www.codebuddy.cn", 10),
                "u2": future_session("u2", "Bob", "www.codebuddy.cn", 3),
                "u3": future_session("u3", "Bob", "www.workbuddy.ai", 20),
            }
        }));
        let store = Arc::new(RateLimitStore::new());
        let rotator =
            AccountRotator::new(Some(cred), Some(storage), Arc::clone(&store), "failover", 1);

        assert_eq!(
            rotator.get_candidate_uids_tiered("glm-5"),
            vec!["u2", "u1", "u3"]
        );

        let (ov_uid, ov_strat) =
            rotator.resolve_header_overrides("glm-5", Some("Bob"), Some("round_robin"));
        assert_eq!(ov_uid, None);
        assert_eq!(ov_strat.as_deref(), Some("roundrobin"));

        let (ov_uid2, _) = rotator.resolve_header_overrides("glm-5", Some("u3"), None);
        assert_eq!(ov_uid2.as_deref(), Some("u3"));

        for (u, reset_ms) in [("u1", 900_000i64), ("u2", 300_000i64), ("u3", 600_000i64)] {
            let msg = format!(
                r#"{{"code":6004,"msg":"将在 {} UTC+8 重置"}}"#,
                chrono::FixedOffset::east_opt(8 * 3600)
                    .unwrap()
                    .timestamp_millis_opt(now_epoch_ms() + reset_ms)
                    .single()
                    .unwrap()
                    .format("%Y-%m-%d %H:%M:%S")
            );
            store.record_rate_limit("glm-5", &msg, Some(u), Some(429), u);
        }

        let first = rotator.select_account("glm-5", None, None).await.unwrap();
        let probe_uid = match first {
            SelectOutcome::Selected {
                uid,
                probe_acquired,
                ..
            } => {
                assert!(probe_acquired);
                assert_eq!(uid, "u2");
                uid
            }
            other => panic!("expected first caller to acquire probe, got {other:?}"),
        };

        let second = rotator.select_account("glm-5", None, None).await.unwrap();
        assert!(matches!(second, SelectOutcome::AllCooldownBusy));

        store.release_probe(&probe_uid, "glm-5");
        assert!(!store.is_probe_inflight(&probe_uid, "glm-5"));
    }

    #[tokio::test]
    async fn rotator_failover_respects_11140_content_and_14003_budget() {
        let (_dir, cred, storage) = make_accounts_env(json!({
            "active_uid": "u1",
            "accounts": {
                "u1": future_session("u1", "Alice", "www.codebuddy.cn", 5),
                "u2": future_session("u2", "Bob", "www.codebuddy.cn", 10),
            }
        }));
        let store = Arc::new(RateLimitStore::new());
        let rotator =
            AccountRotator::new(Some(cred), Some(storage), Arc::clone(&store), "failover", 1);

        assert!(rotator
            .record_failure_and_failover(
                "u1",
                "glm-5",
                400,
                r#"{"code":11140,"msg":"内容未通过安全审核"}"#,
                Some(0)
            )
            .await
            .is_none());
        assert!(!store.is_account_cooldown("u1", "glm-5"));

        assert!(rotator
            .record_failure_and_failover(
                "u1",
                "glm-5",
                429,
                r#"{"code":14003,"msg":"模型请求繁忙"}"#,
                Some(1)
            )
            .await
            .is_none());
        assert!(store.is_account_cooldown("u1", "glm-5"));

        store.clear_account_cooldown("u1", "glm-5", None);
        let switched = rotator
            .record_failure_and_failover(
                "u1",
                "glm-5",
                429,
                r#"{"code":14003,"msg":"模型请求繁忙"}"#,
                Some(0),
            )
            .await
            .expect("should failover on attempt 0");
        assert_eq!(switched.0, "u2");
        assert!(store.is_account_cooldown("u1", "glm-5"));
    }

    #[test]
    fn account_cooldowns_prunes_expired_entries_before_capacity_eviction() {
        let store = RateLimitStore::new();
        // Record an active cooldown first so its last_seen_ms is the oldest in the map.
        store.record_account_restriction("u_active", "m_active", "restricted", Some(60.0), "Active");
        std::thread::sleep(Duration::from_millis(2));

        // Fill remaining capacity with already-expired entries (newer last_seen_ms, monotonic_until <= now).
        for i in 0..ACCOUNT_COOLDOWN_CAP {
            let uid = format!("u_exp_{i}");
            store.record_account_restriction(&uid, "m_exp", "expired", Some(0.0), &uid);
        }
        std::thread::sleep(Duration::from_millis(2));
        store.record_account_restriction("u_new", "m_new", "restricted", Some(60.0), "New");

        assert!(
            store.is_account_cooldown("u_active", "m_active"),
            "active cooldown must not be evicted before expired entries are pruned"
        );
        assert!(store.is_account_cooldown("u_new", "m_new"));
    }

    #[tokio::test]
    async fn mixed_realm_restriction_pause_routes_around_paused_realm_in_all_modes_and_overrides() {
        let (_dir, cred, storage) = make_accounts_env(json!({
            "active_uid": "u_cn1",
            "accounts": {
                "u_cn1": future_session("u_cn1", "CN1", "www.codebuddy.cn", 5),
                "u_cn2": future_session("u_cn2", "CN2", "www.codebuddy.cn", 6),
                "u_intl1": future_session("u_intl1", "Global1", "www.workbuddy.ai", 10),
                "u_intl2": future_session("u_intl2", "Global2", "www.workbuddy.ai", 12),
            }
        }));
        let store = Arc::new(RateLimitStore::new());
        let known = vec!["cn".to_owned(), "global".to_owned()];
        store.note_account_restriction("u_cn1", "cn", Some(2), Some(&known));
        let pause = store.note_account_restriction("u_cn2", "cn", Some(2), Some(&known));
        assert!(pause > 0.0);
        assert!(store.restriction_pause_remaining("cn") > 0.0);
        assert_eq!(store.restriction_pause_remaining("global"), 0.0);
        assert_eq!(store.restriction_hold_remaining(), 0.0);

        let rotator =
            AccountRotator::new(Some(cred), Some(storage), Arc::clone(&store), "off", 3);

        assert_eq!(
            rotator.get_candidate_uids("glm-5"),
            vec!["u_intl1".to_owned(), "u_intl2".to_owned()]
        );
        assert_eq!(
            rotator.get_candidate_uids_tiered("glm-5"),
            vec!["u_intl1".to_owned(), "u_intl2".to_owned()]
        );
        assert_eq!(
            rotator.resolve_header_overrides("glm-5", Some("u_cn1"), None).0,
            None,
            "override targeting paused realm must be rejected"
        );
        assert_eq!(
            rotator.resolve_header_overrides("glm-5", Some("CN2"), None).0,
            None,
            "nickname override targeting paused realm must be rejected"
        );

        for mode in ["off", "failover", "roundrobin"] {
            rotator.set_mode_and_count(mode, 3);
            let out = rotator.select_account("glm-5", None, None).await.unwrap();
            match out {
                SelectOutcome::Selected { uid, .. } => assert!(
                    uid == "u_intl1" || uid == "u_intl2",
                    "mode {mode} dispatched to paused cn account {uid}"
                ),
                other => panic!("mode {mode} expected Selected(global), got {other:?}"),
            }
        }

        // Now pause global realm too; all realms paused -> SelectOutcome::RestrictionHold (503 hold)
        store.note_account_restriction("u_intl1", "global", Some(2), Some(&known));
        let g_pause = store.note_account_restriction("u_intl2", "global", Some(2), Some(&known));
        assert!(g_pause > 0.0);
        let held = rotator.select_account("glm-5", None, None).await.unwrap();
        assert!(
            matches!(held, SelectOutcome::RestrictionHold { remain_secs } if remain_secs > 0.0),
            "expected RestrictionHold when every realm is paused, got {held:?}"
        );
    }
}

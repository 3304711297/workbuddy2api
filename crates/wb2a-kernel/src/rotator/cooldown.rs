//! Per-(uid, model) cooldowns, global model rate limits, fallback history, and half-open probes.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone};
use http::header::HeaderName;
use http::{HeaderMap, HeaderValue};
use parking_lot::Mutex;
use serde_json::{json, Value};

use wb2a_protocol::chat_errors::authoritative_code;

use crate::classifier::{
    credit_exhausted_reset, extract_reset_ms, is_account_fault_signal, is_credit_exhausted_signal,
    is_rate_limit_signal, next_day_reset_ms, upstream_error_code, ACCOUNT_FAULT_COOLDOWN_SEC,
    CREDIT_EXHAUSTED_MAX_SEC, DAILY_QUOTA_CODES, RATE_LIMIT_MAX_SEC, REQUEST_RATE_CODES,
};
use crate::storage::{now_epoch_ms, now_epoch_secs_f64, truncate_text};

pub const RATE_LIMIT_CAP: usize = 64;
pub const ACCOUNT_COOLDOWN_CAP: usize = 256;
pub const FALLBACK_CAP: usize = 16;
pub const DAILY_QUOTA_FALLBACK_HOUR: u32 = 0;

pub const ALL_COOLDOWN_RETRY_AFTER_SEC: u64 = 5;
pub const WAF_IP_WINDOW_SEC: f64 = 60.0;
pub const WAF_IP_THRESHOLD: usize = 2;
pub const WAF_IP_HOLD_SEC: f64 = 60.0;
pub const DEGRADE_FAIL_THRESHOLD: u32 = 5;
pub const DEGRADE_COOLDOWN_SEC: f64 = 600.0;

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
pub(super) struct RestrictionBucket {
    pub(super) hits: HashMap<String, Instant>,
    pub(super) hold_until: Option<Instant>,
    pub(super) streak: u32,
    pub(super) last_trigger: Option<Instant>,
}

impl RestrictionBucket {
    pub(super) fn new() -> Self {
        Self {
            hits: HashMap::new(),
            hold_until: None,
            streak: 0,
            last_trigger: None,
        }
    }
}

pub(super) struct RateLimitInner {
    pub(super) epoch: Instant,
    pub(super) model_states: HashMap<String, CooldownEntry>,
    pub(super) model_order: Vec<String>,
    pub(super) account_cooldowns: HashMap<(String, String), CooldownEntry>,
    pub(super) buckets: HashMap<String, RestrictionBucket>,
    pub(super) global_hold_until: Option<Instant>,
    pub(super) waf_hits: HashMap<String, Instant>,
    pub(super) waf_hold_until: Option<Instant>,
    pub(super) degrade_fails: HashMap<String, u32>,
    pub(super) degrade_until: HashMap<String, Instant>,
    pub(super) cached_balances: HashMap<String, f64>,
    pub(super) fallbacks: HashMap<String, FallbackEvent>,
    pub(super) probes: HashSet<(String, String)>,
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
    pub(super) inner: Mutex<RateLimitInner>,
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
                waf_hits: HashMap::new(),
                waf_hold_until: None,
                degrade_fails: HashMap::new(),
                degrade_until: HashMap::new(),
                cached_balances: HashMap::new(),
                fallbacks: HashMap::new(),
                probes: HashSet::new(),
            }),
        }
    }

    pub fn set_cached_balance(&self, uid: &str, remain: f64) {
        if uid.is_empty() || !remain.is_finite() {
            return;
        }
        self.inner
            .lock()
            .cached_balances
            .insert(uid.to_owned(), remain.max(0.0));
    }

    pub fn get_cached_balance(&self, uid: &str) -> Option<f64> {
        if uid.is_empty() {
            return None;
        }
        self.inner.lock().cached_balances.get(uid).copied()
    }

    /// Record an edge WAF 403 block for `uid`. Once `WAF_IP_THRESHOLD` distinct UIDs hit
    /// within `WAF_IP_WINDOW_SEC`, opens a non-renewing IP hold for `WAF_IP_HOLD_SEC`.
    pub fn record_waf_block(&self, uid: &str) -> f64 {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        if let Some(until) = inner.waf_hold_until {
            if until > now {
                return (until - now).as_secs_f64();
            }
            inner.waf_hold_until = None;
        }
        let window = Duration::from_secs_f64(WAF_IP_WINDOW_SEC);
        inner
            .waf_hits
            .retain(|_, ts| now.saturating_duration_since(*ts) <= window);
        if !uid.is_empty() {
            inner.waf_hits.insert(uid.to_owned(), now);
        }
        if inner.waf_hits.len() >= WAF_IP_THRESHOLD {
            inner.waf_hits.clear();
            inner.waf_hold_until = Some(now + Duration::from_secs_f64(WAF_IP_HOLD_SEC));
            return WAF_IP_HOLD_SEC;
        }
        0.0
    }

    pub fn waf_hold_remaining(&self) -> f64 {
        let mut inner = self.inner.lock();
        let Some(until) = inner.waf_hold_until else {
            return 0.0;
        };
        let now = Instant::now();
        if until > now {
            (until - now).as_secs_f64()
        } else {
            inner.waf_hold_until = None;
            0.0
        }
    }

    /// Track consecutive unclassified failures (unknown 4xx / transport errors).
    /// After `DEGRADE_FAIL_THRESHOLD`, puts `uid` into a flat `DEGRADE_COOLDOWN_SEC` degrade window.
    pub fn note_unknown_failure(&self, uid: &str) -> bool {
        if uid.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut inner = self.inner.lock();
        if inner.degrade_until.get(uid).is_some_and(|&u| u > now) {
            return true;
        }
        let count = inner.degrade_fails.entry(uid.to_owned()).or_insert(0);
        *count = count.saturating_add(1);
        if *count >= DEGRADE_FAIL_THRESHOLD {
            inner.degrade_fails.remove(uid);
            inner
                .degrade_until
                .insert(uid.to_owned(), now + Duration::from_secs_f64(DEGRADE_COOLDOWN_SEC));
            return true;
        }
        false
    }

    pub fn clear_unknown_failures(&self, uid: &str) {
        if uid.is_empty() {
            return;
        }
        let mut inner = self.inner.lock();
        inner.degrade_fails.remove(uid);
        inner.degrade_until.remove(uid);
    }

    pub fn is_account_degraded(&self, uid: &str) -> bool {
        if uid.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut inner = self.inner.lock();
        let Some(&until) = inner.degrade_until.get(uid) else {
            return false;
        };
        if now >= until {
            inner.degrade_until.remove(uid);
            return false;
        }
        true
    }

    /// Return unique UIDs currently in an active `credit_exhausted` cooldown.
    pub fn credit_exhausted_uids(&self) -> Vec<String> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        inner.account_cooldowns.retain(|_, v| v.monotonic_until > now);
        let mut uids: HashSet<String> = HashSet::new();
        for ((uid, _), entry) in &inner.account_cooldowns {
            if entry.kind == "credit_exhausted" && !uid.is_empty() {
                uids.insert(uid.clone());
            }
        }
        uids.into_iter().collect()
    }

    /// Clear ONLY `credit_exhausted` cooldowns for `uid` (used by background balance recovery).
    pub fn clear_credit_exhausted_for_uid(&self, uid: &str) -> usize {
        if uid.is_empty() {
            return 0;
        }
        let mut inner = self.inner.lock();
        let before = inner.account_cooldowns.len();
        inner
            .account_cooldowns
            .retain(|(u, _), e| !(u == uid && e.kind == "credit_exhausted"));
        before - inner.account_cooldowns.len()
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
}

impl RateLimitStore {
    pub fn record_rate_limit(
        &self,
        model: &str,
        err_text: &str,
        uid: Option<&str>,
        status_code: Option<u16>,
        nickname: &str,
    ) {
        self.record_rate_limit_with_retry_after(model, err_text, uid, status_code, nickname, None);
    }

    pub fn record_rate_limit_with_retry_after(
        &self,
        model: &str,
        err_text: &str,
        uid: Option<&str>,
        status_code: Option<u16>,
        nickname: &str,
        retry_after_sec: Option<f64>,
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
            } else if let Some(ra) = retry_after_sec.filter(|v| v.is_finite() && *v > 0.0) {
                let max_sec = if is_req_rate { 120.0 } else { RATE_LIMIT_MAX_SEC };
                let d = ra.clamp(1.0, max_sec);
                let r_ms = ((now_epoch_secs_f64() + d) * 1000.0) as i64;
                (r_ms, format_local_hms(r_ms), d)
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

pub(super) fn evict_account_cooldowns_if_full(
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
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return dt.timestamp().max(0);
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

pub(super) fn extract_err_code_str(err_text: &str) -> Option<String> {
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

pub(super) fn format_local_hms(epoch_ms: i64) -> String {
    Local
        .timestamp_millis_opt(epoch_ms)
        .single()
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_default()
}

pub(super) fn format_local_day(epoch_secs: i64) -> String {
    Local
        .timestamp_opt(epoch_secs, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "9999-99-99".to_owned())
}

pub(super) fn prefix8(s: &str) -> &str {
    let end = s.char_indices().nth(8).map(|(i, _)| i).unwrap_or(s.len());
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_expiry_timestamp_respects_rfc3339_offsets_and_local_fallback() {
        let expected_utc = chrono::DateTime::parse_from_rfc3339("2026-12-22T04:00:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(parse_expiry_timestamp(&json!("2026-12-22T04:00:00Z")), expected_utc);
        assert_eq!(parse_expiry_timestamp(&json!("2026-12-22T12:00:00+08:00")), expected_utc);
        assert_eq!(parse_expiry_timestamp(&json!("2026-12-22T04:00:00.123Z")), expected_utc);

        let naive = NaiveDateTime::parse_from_str("2026-12-22 12:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
        let expected_local = Local
            .from_local_datetime(&naive)
            .earliest()
            .unwrap()
            .timestamp();
        assert_eq!(parse_expiry_timestamp(&json!("2026-12-22 12:00:00")), expected_local);
    }

    #[test]
    fn waf_ip_breaker_degrade_retry_after_and_credit_recovery_invariants() {
        let store = RateLimitStore::new();

        // WAF IP breaker: single UID never trips threshold 2; second distinct UID opens 60s hold without renewing.
        assert_eq!(store.record_waf_block("u1"), 0.0);
        assert_eq!(store.record_waf_block("u1"), 0.0);
        assert_eq!(store.waf_hold_remaining(), 0.0);
        let hold = store.record_waf_block("u2");
        assert!((55.0..=60.0).contains(&hold), "expected ~60s WAF hold, got {hold}");
        let rem1 = store.waf_hold_remaining();
        assert!(rem1 > 0.0);
        let rem2 = store.record_waf_block("u3");
        assert!(rem2 <= rem1 + 0.01, "active WAF hold must not renew");

        // Unknown-failure degrade: 4 consecutive stay healthy, 5th degrades, success clears.
        for _ in 0..4 {
            assert!(!store.note_unknown_failure("u_deg"));
            assert!(!store.is_account_degraded("u_deg"));
        }
        assert!(store.note_unknown_failure("u_deg"));
        assert!(store.is_account_degraded("u_deg"));
        store.clear_unknown_failures("u_deg");
        assert!(!store.is_account_degraded("u_deg"));

        // Retry-After overrides default 14003 jitter and clamps 14003 at 120s.
        store.record_rate_limit_with_retry_after(
            "m_ra",
            r#"{"code":14003,"msg":"busy"}"#,
            Some("u_ra"),
            Some(429),
            "RA",
            Some(999.0),
        );
        let snap = store.snapshot();
        let ent = snap.model_states.get("m_ra").unwrap();
        let delta_sec = (ent.reset_at_ms - ent.last_seen_ms) as f64 / 1000.0;
        assert!((119.0..=121.0).contains(&delta_sec), "14003 Retry-After should cap at 120s, got {delta_sec}");

        // clear_credit_exhausted_for_uid removes only credit_exhausted cooldowns.
        store.record_rate_limit("m_cred", r#"{"code":14018,"msg":"credits exhausted"}"#, Some("u_mix"), Some(403), "Mix");
        store.record_rate_limit("m_rate", r#"{"code":6004,"msg":"rate limit"}"#, Some("u_mix"), Some(429), "Mix");
        assert!(store.credit_exhausted_uids().contains(&"u_mix".to_owned()));
        assert_eq!(store.clear_credit_exhausted_for_uid("u_mix"), 1);
        assert!(!store.is_account_cooldown("u_mix", "m_cred"));
        assert!(store.is_account_cooldown("u_mix", "m_rate"));
    }
}

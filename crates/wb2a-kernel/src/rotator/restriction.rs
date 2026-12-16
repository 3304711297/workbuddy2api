//! 11140 realm-bucketed account restriction hold state machine and penalty helpers.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use wb2a_types::accounts::{upstream_base_for, UPSTREAM_BASE_INTL};

use crate::classifier::{
    classify_11140, is_account_restriction, is_content_policy_violation, Class11140,
};
use crate::storage::{now_epoch_ms, truncate_text};

use super::cooldown::{
    evict_account_cooldowns_if_full, format_local_hms, CooldownEntry, RateLimitStore,
    RestrictionBucket,
};
use super::selector::AccountRotator;

pub const RESTRICTION_WINDOW_SEC: f64 = 900.0;
pub const RESTRICTION_HOLD_SEC: f64 = 1800.0;
pub const RESTRICTION_MIN_ACCOUNTS: usize = 2;
pub const RESTRICTION_PAUSE_BASE_SEC: f64 = 30.0;
pub const RESTRICTION_PAUSE_MAX_SEC: f64 = 600.0;
pub const RESTRICTION_CALM_RESET_SEC: f64 = 1800.0;

impl RateLimitStore {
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

/// Classify `11140` restriction when deciding whether stream errors trigger cooldowns/holds.
pub fn is_restriction_or_policy(status_code: u16, err_text: &str) -> Class11140 {
    classify_11140(status_code, err_text)
}

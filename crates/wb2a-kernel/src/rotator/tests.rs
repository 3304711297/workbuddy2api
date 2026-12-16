use chrono::TimeZone;
use serde_json::{json, Value};

use super::*;
use crate::auth::CredentialManager;
use crate::storage::{now_epoch_ms, KernelPaths, LogLevel, StorageService};
use crate::turing::TuringTokenProvider;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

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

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

#[tokio::test]
async fn roundrobin_and_override_exclude_decrypt_failed_accounts() {
    use wb2a_atrest::{seal_frame, Framing};

    let right_key = [0x33u8; 32];
    let wrong_key = [0x44u8; 32];
    let enc_at = seal_frame(&right_key, b"secret-at-bad", Framing::Field).unwrap();
    let enc_rt = seal_frame(&right_key, b"secret-rt-bad", Framing::Field).unwrap();
    let exp_token = chrono::Utc::now().timestamp_millis() + 86_400_000;
    let dir = TempGuard::new();
    let app_dir = dir.0.join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        app_dir.join("accounts.json"),
        serde_json::to_string_pretty(&json!({
            "active_uid": "u_bad",
            "accounts": {
                "u_bad": {
                    "auth": { "accessToken": enc_at, "refreshToken": enc_rt, "expiresAt": exp_token, "domain": "www.codebuddy.cn" },
                    "account": { "uid": "u_bad", "nickname": "BadEnc" }
                },
                "u_ok1": future_session("u_ok1", "OK1", "www.codebuddy.cn", 5),
                "u_ok2": future_session("u_ok2", "OK2", "www.codebuddy.cn", 6),
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let paths = KernelPaths {
        app_dir,
        ..Default::default()
    };
    let storage = Arc::new(StorageService::new(paths));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let cred = Arc::new(
        CredentialManager::new(Arc::clone(&storage), turing, None)
            .with_test_overrides(Some(wrong_key), None, None),
    );
    let store = Arc::new(RateLimitStore::new());
    let rotator = AccountRotator::new(Some(Arc::clone(&cred)), Some(storage), store, "roundrobin", 1);

    let cands = rotator.get_candidate_uids_tiered("glm-5");
    assert!(!cands.contains(&"u_bad".to_owned()), "解密失败账号不得进入轮换候选池: {cands:?}");
    assert_eq!(
        rotator.resolve_header_overrides("glm-5", Some("u_bad"), None).0,
        None,
        "显式指定解密失败账号必须 Fail-Open"
    );
    for _ in 0..4 {
        let out = rotator.select_account("glm-5", None, None).await.unwrap();
        match out {
            SelectOutcome::Selected { uid, headers, .. } => {
                assert_ne!(uid, "u_bad", "轮换绝不得选中解密失败账号");
                let auth_hdr = headers.get("authorization").unwrap().to_str().unwrap();
                assert_eq!(auth_hdr, format!("Bearer tok-{uid}"));
            }
            other => panic!("expected Selected healthy account, got {other:?}"),
        }
    }

    // 即使所有账号都解密失败，也不得误报为 11140 RestrictionHold。
    let all_bad_dir = TempGuard::new();
    let bad_app = all_bad_dir.0.join("app");
    std::fs::create_dir_all(&bad_app).unwrap();
    let enc_at2 = seal_frame(&right_key, b"secret-at-bad2", Framing::Field).unwrap();
    std::fs::write(
        bad_app.join("accounts.json"),
        json!({
            "active_uid": "u_bad_only",
            "accounts": {
                "u_bad_only": {
                    "auth": { "accessToken": enc_at2, "expiresAt": exp_token, "domain": "www.codebuddy.cn" },
                    "account": { "uid": "u_bad_only", "nickname": "BadOnly" }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let bad_storage = Arc::new(StorageService::new(KernelPaths {
        app_dir: bad_app,
        ..Default::default()
    }));
    let bad_turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let bad_cred = Arc::new(
        CredentialManager::new(bad_storage.clone(), bad_turing, None)
            .with_test_overrides(Some(wrong_key), None, None),
    );
    let bad_rot = AccountRotator::new(Some(bad_cred), Some(bad_storage), Arc::new(RateLimitStore::new()), "off", 1);
    let err = bad_rot.select_account("glm-5", None, None).await.unwrap_err();
    assert!(
        err.to_string().contains("凭据") || format!("{err:?}").contains("解密失败"),
        "全员解密失败应报错而非误入 RestrictionHold: {err:?}"
    );
}

#[tokio::test]
async fn select_account_and_failover_reject_deleted_uid_without_header_mismatch() {
    let (_dir, cred, storage) = make_accounts_env(json!({
        "active_uid": "u_a",
        "accounts": {
            "u_a": future_session("u_a", "A", "www.codebuddy.cn", 5),
            "u_b": future_session("u_b", "B", "www.codebuddy.cn", 6),
        }
    }));
    let store = Arc::new(RateLimitStore::new());
    let rotator = AccountRotator::new(Some(Arc::clone(&cred)), Some(Arc::clone(&storage)), store, "failover", 1);

    // 预热缓存后模拟并发删除 u_a（直接改写磁盘为仅剩 u_b）。
    let _ = cred.read_all_accounts(true);
    let acc_path = storage.paths().accounts_file();
    let mut disk: Value = serde_json::from_str(&std::fs::read_to_string(&acc_path).unwrap()).unwrap();
    disk["active_uid"] = json!("u_b");
    disk["accounts"].as_object_mut().unwrap().remove("u_a");
    std::fs::write(&acc_path, disk.to_string()).unwrap();

    // 并发删除后，每次 Selected 的 uid 与 Authorization Bearer token 必须严格一一对应。
    let mut handles = Vec::new();
    for _ in 0..8 {
        let r = &rotator;
        handles.push(async move { r.select_account("glm-5", Some("u_a"), None).await });
    }
    let results = futures_util::future::join_all(handles).await;
    for res in results {
        match res {
            Ok(SelectOutcome::Selected { uid, headers, .. }) => {
                let auth_hdr = headers.get("authorization").unwrap().to_str().unwrap();
                assert_eq!(auth_hdr, format!("Bearer tok-{uid}"), "UID 与实际 Bearer Token 不一致");
            }
            Err(RotatorError::NoCredentials(_)) => {}
            other => panic!("unexpected result: {other:?}"),
        }
    }
}

#[tokio::test]
async fn region_binding_enforces_cn_intl_and_dual_across_off_roundrobin_failover() {
    use crate::models::ModelRegistry;

    let (_dir, cred, storage) = make_accounts_env(json!({
        "active_uid": "u_intl1",
        "accounts": {
            "u_cn1": future_session("u_cn1", "CN1", "www.codebuddy.cn", 5),
            "u_cn2": future_session("u_cn2", "CN2", "www.codebuddy.cn", 6),
            "u_intl1": future_session("u_intl1", "INTL1", "www.workbuddy.ai", 3),
            "u_intl2": future_session("u_intl2", "INTL2", "www.workbuddy.ai", 4),
        }
    }));
    let models = Arc::new(ModelRegistry::new(Arc::clone(&storage), Arc::clone(&cred)));
    models.set_regions_for_test(
        vec!["cn-only", "hy4-preview"],
        vec!["intl-only"],
        vec!["dual-m"],
    );
    let store = Arc::new(RateLimitStore::new());
    let rotator = AccountRotator::new(Some(Arc::clone(&cred)), Some(Arc::clone(&storage)), Arc::clone(&store), "off", 1)
        .with_model_registry(Arc::clone(&models));

    // 1. off 模式：active 是国际版时，国内独有模型仍只路由国内版，且不篡改全局 active_uid
    let out = rotator.select_account("cn-only", None, None).await.unwrap();
    match out {
        SelectOutcome::Selected { uid, .. } => assert!(uid == "u_cn1" || uid == "u_cn2", "got {uid}"),
        other => panic!("expected CN account in off mode, got {other:?}"),
    }
    assert_eq!(cred.get_active_uid(), "u_intl1", "off mode must preserve global active_uid");

    // 别名 hy4 -> hy4-preview（国内独有）同样只能路由国内账号
    let alias_out = rotator.select_account("hy4", None, None).await.unwrap();
    match alias_out {
        SelectOutcome::Selected { uid, .. } => assert!(uid == "u_cn1" || uid == "u_cn2", "got {uid}"),
        other => panic!("expected CN account for aliased model, got {other:?}"),
    }

    // off 模式：双端模型保持 active（u_intl1）；显式 Header 指定跨区账号被拒绝并回退正确区域
    assert_eq!(
        rotator.resolve_header_overrides("cn-only", Some("u_intl1"), None).0,
        None,
        "override targeting wrong region must be rejected"
    );
    match rotator.select_account("cn-only", Some("u_intl1"), None).await.unwrap() {
        SelectOutcome::Selected { uid, .. } => assert!(uid == "u_cn1" || uid == "u_cn2", "got {uid}"),
        other => panic!("direct cross-region override must not route CN-only to Intl: {other:?}"),
    }
    match rotator.select_account("dual-m", None, None).await.unwrap() {
        SelectOutcome::Selected { uid, .. } => assert_eq!(uid, "u_intl1"),
        other => panic!("expected active intl account for dual-m in off mode, got {other:?}"),
    }

    // 2. roundrobin 模式：国内独有只在 CN 账号间轮换；国际独有只在 Intl 账号间轮换；双端允许双边
    rotator.set_mode_and_count("roundrobin", 1);
    let mut cn_seen = std::collections::HashSet::new();
    for _ in 0..4 {
        match rotator.select_account("cn-only", None, None).await.unwrap() {
            SelectOutcome::Selected { uid, .. } => {
                assert!(uid == "u_cn1" || uid == "u_cn2", "roundrobin leaked cn-only to {uid}");
                cn_seen.insert(uid);
            }
            other => panic!("expected CN account in roundrobin, got {other:?}"),
        }
    }
    assert_eq!(cn_seen.len(), 2, "roundrobin should rotate across both CN accounts");

    let mut intl_seen = std::collections::HashSet::new();
    for _ in 0..4 {
        match rotator.select_account("intl-only", None, None).await.unwrap() {
            SelectOutcome::Selected { uid, .. } => {
                assert!(uid == "u_intl1" || uid == "u_intl2", "roundrobin leaked intl-only to {uid}");
                intl_seen.insert(uid);
            }
            other => panic!("expected Intl account in roundrobin, got {other:?}"),
        }
    }
    assert_eq!(intl_seen.len(), 2, "roundrobin should rotate across both Intl accounts");

    let mut dual_seen = std::collections::HashSet::new();
    for _ in 0..6 {
        match rotator.select_account("dual-m", None, None).await.unwrap() {
            SelectOutcome::Selected { uid, .. } => {
                dual_seen.insert(uid);
            }
            other => panic!("expected dual-m account, got {other:?}"),
        }
    }
    assert!(
        dual_seen.iter().any(|u| u.starts_with("u_cn"))
            && dual_seen.iter().any(|u| u.starts_with("u_intl")),
        "dual model should rotate across both CN and Intl accounts, saw {dual_seen:?}"
    );

    // 3. failover 模式：active 在国际版但请求国内独有模型时必须切国内版；故障转移不得跨区泄漏
    rotator.set_mode_and_count("failover", 1);
    assert!(cred.switch_active_account("u_intl1"));
    match rotator.select_account("cn-only", None, None).await.unwrap() {
        SelectOutcome::Selected { uid, .. } => assert!(uid == "u_cn1" || uid == "u_cn2", "failover leaked cn-only to {uid}"),
        other => panic!("expected CN account in failover, got {other:?}"),
    }
    let fo1 = rotator
        .record_failure_and_failover("u_cn1", "cn-only", 429, r#"{"code":14003,"msg":"busy"}"#, Some(0))
        .await
        .expect("should failover from u_cn1 to u_cn2");
    assert_eq!(fo1.0, "u_cn2", "CN-only failover must stay in CN region");
    assert!(
        rotator
            .record_failure_and_failover("u_cn2", "cn-only", 429, r#"{"code":14003,"msg":"busy"}"#, Some(1))
            .await
            .is_none(),
        "CN-only failover must never fall over to Intl when both CN accounts are down"
    );

    // 4. 全 CN 冷却时，Half-Open 探针只放行 CN 账号，不会探测健康的国际账号
    for mode in ["off", "roundrobin", "failover"] {
        rotator.set_mode_and_count(mode, 1);
        store.release_probe("u_cn1", "cn-only");
        store.release_probe("u_cn2", "cn-only");
        assert!(cred.switch_active_account("u_intl1"));
        let probe_uid = match rotator.select_account("cn-only", None, None).await.unwrap() {
            SelectOutcome::Selected { uid, probe_acquired, .. } => {
                assert!(probe_acquired, "mode {mode} should acquire CN half-open probe");
                assert!(uid == "u_cn1" || uid == "u_cn2", "mode {mode} probed wrong region {uid}");
                uid
            }
            other => panic!("mode {mode} expected CN probe, got {other:?}"),
        };
        let busy = rotator.select_account("cn-only", None, None).await.unwrap();
        assert!(
            matches!(busy, SelectOutcome::AllCooldownBusy),
            "mode {mode} concurrent caller must wait instead of leaking to Intl, got {busy:?}"
        );
        store.release_probe(&probe_uid, "cn-only");
    }

    // 5. CN 域触发 11140 暂停而国际域健康时：cn-only 必须 RestrictionHold，dual-m 仍可走国际版
    let known = vec!["cn".to_owned(), "global".to_owned()];
    store.note_account_restriction("u_cn1", "cn", Some(2), Some(&known));
    assert!(store.note_account_restriction("u_cn2", "cn", Some(2), Some(&known)) > 0.0);
    assert!(matches!(
        rotator.select_account("cn-only", None, None).await.unwrap(),
        SelectOutcome::RestrictionHold { .. }
    ));
    match rotator.select_account("dual-m", None, None).await.unwrap() {
        SelectOutcome::Selected { uid, .. } => assert!(uid.starts_with("u_intl")),
        other => panic!("dual-m should still use healthy Intl realm, got {other:?}"),
    }

    // 6. 账号池完全没有对应区域账号时 fail-closed 返回 NoCredentials
    let (_d2, cred_only_intl, stor_only_intl) = make_accounts_env(json!({
        "active_uid": "u_intl1",
        "accounts": {
            "u_intl1": future_session("u_intl1", "INTL1", "www.workbuddy.ai", 3),
        }
    }));
    let models_only_intl = Arc::new(ModelRegistry::new(Arc::clone(&stor_only_intl), Arc::clone(&cred_only_intl)));
    models_only_intl.set_regions_for_test(vec!["cn-only"], vec![], vec![]);
    let rot_only_intl = AccountRotator::new(
        Some(cred_only_intl),
        Some(stor_only_intl),
        Arc::new(RateLimitStore::new()),
        "off",
        1,
    )
    .with_model_registry(models_only_intl);
    assert!(matches!(
        rot_only_intl.select_account("cn-only", None, None).await,
        Err(RotatorError::NoCredentials(_))
    ));
}

#[tokio::test]
async fn runtime_scheduling_excludes_disabled_and_invalid_reason_accounts() {
    let (_dir, cred, storage) = make_accounts_env(json!({
        "active_uid": "u_disabled",
        "accounts": {
            "u_disabled": {
                "disabled": true,
                "auth": {
                    "accessToken": "tok-disabled",
                    "expiresAt": chrono::Utc::now().timestamp_millis() + 86_400_000,
                    "domain": "www.codebuddy.cn"
                },
                "account": {"uid": "u_disabled", "nickname": "Disabled"}
            },
            "u_invalid": {
                "auth": {
                    "accessToken": "tok-invalid",
                    "invalidReason": "  revoked  ",
                    "expiresAt": chrono::Utc::now().timestamp_millis() + 86_400_000,
                    "domain": "www.codebuddy.cn"
                },
                "account": {"uid": "u_invalid", "nickname": "Invalid"}
            },
            "u_good": future_session("u_good", "Good", "www.codebuddy.cn", 5),
        }
    }));
    let store = Arc::new(RateLimitStore::new());
    let rotator = AccountRotator::new(Some(Arc::clone(&cred)), Some(Arc::clone(&storage)), Arc::clone(&store), "off", 1);

    // 1. off 模式：active 为 disabled 时必须切到合格账号 u_good，不得选 disabled 或 invalidReason
    assert_eq!(rotator.get_candidate_uids("glm-5"), vec!["u_good"]);
    assert_eq!(rotator.get_candidate_uids_tiered("glm-5"), vec!["u_good"]);
    assert_eq!(rotator.resolve_header_overrides("glm-5", Some("u_disabled"), None).0, None);
    assert_eq!(rotator.resolve_header_overrides("glm-5", Some("u_invalid"), None).0, None);
    match rotator.select_account("glm-5", None, None).await.unwrap() {
        SelectOutcome::Selected { uid, .. } => assert_eq!(uid, "u_good"),
        other => panic!("off mode must skip disabled active account, got {other:?}"),
    }

    // 2. active 为 invalidReason 时同样跳过；直接传跨区/不合格 override_uid 也不得命中
    assert!(cred.switch_active_account("u_invalid"));
    match rotator.select_account("glm-5", Some("u_invalid"), None).await.unwrap() {
        SelectOutcome::Selected { uid, .. } => assert_eq!(uid, "u_good"),
        other => panic!("off mode must skip invalidReason active account and override, got {other:?}"),
    }

    // 3. 严格取头边界同样拒绝 disabled 与 invalidReason
    assert!(cred.get_headers_for_uid_strict("u_disabled").await.is_err());
    assert!(cred.get_headers_for_uid_strict("u_invalid").await.is_err());

    // 4. u_good 冷却后，Half-Open 探针只允许选 u_good，不得选 disabled/invalidReason
    let msg = format!(
        r#"{{"code":6004,"msg":"将在 {} UTC+8 重置"}}"#,
        chrono::FixedOffset::east_opt(8 * 3600)
            .unwrap()
            .timestamp_millis_opt(now_epoch_ms() + 600_000)
            .single()
            .unwrap()
            .format("%Y-%m-%d %H:%M:%S")
    );
    store.record_rate_limit("glm-5", &msg, Some("u_good"), Some(429), "Good");
    store.record_rate_limit("glm-5", &msg, Some("u_disabled"), Some(429), "Disabled");
    for mode in ["off", "roundrobin", "failover"] {
        rotator.set_mode_and_count(mode, 1);
        store.release_probe("u_good", "glm-5");
        match rotator.select_account("glm-5", None, None).await.unwrap() {
            SelectOutcome::Selected { uid, probe_acquired, .. } => {
                assert!(probe_acquired);
                assert_eq!(uid, "u_good", "mode {mode} probed ineligible account {uid}");
            }
            other => panic!("mode {mode} expected probe on u_good, got {other:?}"),
        }
        assert!(
            rotator.record_failure_and_failover("u_good", "glm-5", 429, r#"{"code":14003,"msg":"busy"}"#, Some(0)).await.is_none(),
            "mode {mode} must not failover to disabled/invalidReason accounts"
        );
    }

    // 5. 账号池仅剩 disabled / invalidReason 账号时必须 fail-closed 返回 NoCredentials
    let (_d2, bad_cred, bad_stor) = make_accounts_env(json!({
        "active_uid": "u_invalid",
        "accounts": {
            "u_disabled": {
                "disabled": true,
                "auth": {
                    "accessToken": "tok-disabled",
                    "expiresAt": chrono::Utc::now().timestamp_millis() + 86_400_000,
                    "domain": "www.codebuddy.cn"
                },
                "account": {"uid": "u_disabled"}
            },
            "u_invalid": {
                "auth": {
                    "accessToken": "tok-invalid",
                    "invalidReason": "revoked",
                    "expiresAt": chrono::Utc::now().timestamp_millis() + 86_400_000,
                    "domain": "www.codebuddy.cn"
                },
                "account": {"uid": "u_invalid"}
            }
        }
    }));
    let bad_rot = AccountRotator::new(Some(bad_cred), Some(bad_stor), Arc::new(RateLimitStore::new()), "off", 1);
    assert!(matches!(
        bad_rot.select_account("glm-5", None, None).await,
        Err(RotatorError::NoCredentials(_))
    ));
}

#[tokio::test]
async fn strict_pin_lock_and_reserve_credits_enforce_hard_guards() {
    let exp = chrono::Utc::now().timestamp_millis() + 86_400_000;
    let dir = std::env::temp_dir().join(format!("wb2a_pin_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let accs = json!({
        "active_uid": "u1",
        "accounts": {
            "u1": { "auth": { "accessToken": "tok-1", "expiresAt": exp, "domain": "www.codebuddy.cn" }, "account": { "uid": "u1" } },
            "u2": { "auth": { "accessToken": "tok-2", "expiresAt": exp, "domain": "www.codebuddy.cn" }, "account": { "uid": "u2" } }
        }
    });
    std::fs::write(dir.join("accounts.json"), accs.to_string()).unwrap();
    std::fs::write(
        dir.join("settings.json"),
        json!({ "pinned_accounts": { "cn": "u2" }, "reserve_credits": 50 }).to_string(),
    )
    .unwrap();
    let storage = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let cred = Arc::new(CredentialManager::new(Arc::clone(&storage), turing, None));
    let store = Arc::new(RateLimitStore::new());
    let rot = AccountRotator::new(Some(cred), Some(Arc::clone(&storage)), Arc::clone(&store), "failover", 1);
    use crate::models::ModelRegionScope;

    // Pinned u2 must be selected even though active_uid is u1.
    match rot.select_account_with_scope("glm-5", None, None, ModelRegionScope::CnOnly).await.unwrap() {
        SelectOutcome::Selected { uid, .. } => assert_eq!(uid, "u2"),
        other => panic!("expected pinned u2, got {other:?}"),
    }
    // Failover must never leave pinned u2.
    assert!(
        rot.record_failure_and_failover_with_scope(
            "u2",
            "glm-5",
            ModelRegionScope::CnOnly,
            429,
            r#"{"code":6004,"msg":"rate limit"}"#,
            Some(0),
        )
        .await
        .is_none()
    );
    // Reserve credits <= 50 makes pinned u2 unavailable (returns PinnedUnavailable, never rotates to u1).
    store.set_cached_balance("u2", 40.0);
    assert!(matches!(
        rot.select_account_with_scope("glm-5", None, None, ModelRegionScope::CnOnly).await.unwrap(),
        SelectOutcome::PinnedUnavailable { ref realm, ref uid } if realm == "cn" && uid == "u2"
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

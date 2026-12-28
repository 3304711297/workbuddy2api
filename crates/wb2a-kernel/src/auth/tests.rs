use crate::storage::{KernelPaths, StorageService};
use crate::turing::TuringTokenProvider;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use super::*;
use axum::{routing::post, Json, Router};
use std::sync::atomic::{AtomicUsize, Ordering};
use uuid::Uuid;
use wb2a_atrest::{seal_frame, Framing};

#[tokio::test]
async fn decrypts_wb_encrypted_and_singleflights_refresh_across_concurrent_waiters() {
    let dir = std::env::temp_dir().join(format!("wb2a_auth_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = [0x42u8; 32];
    let enc_rt = seal_frame(&key, b"rt-old", Framing::Field).unwrap();
    let enc_at = seal_frame(&key, b"at-expired", Framing::Field).unwrap();

    let refresh_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&refresh_hits);
    let app = Router::new().route(
        "/v2/plugin/auth/token/refresh",
        post(move || {
            let h = Arc::clone(&hits_clone);
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(25)).await;
                Json(serde_json::json!({
                    "code": 0,
                    "data": {
                        "accessToken": "at-fresh",
                        "refreshToken": "rt-fresh",
                        "expiresIn": 3600
                    }
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let acc = serde_json::json!({
        "active_uid": "u1",
        "accounts": {
            "u1": {
                "auth": {
                    "accessToken": enc_at,
                    "refreshToken": enc_rt,
                    "expiresAt": 1000
                },
                "account": {"uid": "u1", "enterpriseId": "e1", "nickname": "Alice"}
            }
        }
    });
    std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();

    let storage = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { Some("v3:tok".into()) })));
    let mgr = Arc::new(
        CredentialManager::new(storage, turing, None).with_test_overrides(
            Some(key),
            Some(format!("http://{addr}")),
            None,
        ),
    );

    let sess = mgr.get_active_session().await.unwrap();
    assert_eq!(sess["auth"]["accessToken"], "at-fresh");
    assert_eq!(refresh_hits.load(Ordering::SeqCst), 1);

    let mut tasks = Vec::new();
    for _ in 0..5 {
        let m = Arc::clone(&mgr);
        tasks.push(tokio::spawn(async move { m.recover_session_on_401("u1", "r1").await }));
    }
    for t in tasks {
        let hdrs = t.await.unwrap().expect("recovered headers");
        assert_eq!(hdrs.get("x-device-token").unwrap(), "v3:tok");
    }
    assert_eq!(
        refresh_hits.load(Ordering::SeqCst),
        2,
        "并发 5 个 401 恢复应单飞合并为 1 次上游刷新（含预刷新共 2 次）"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn intl_headers_and_revoked_invalid_reason_persist_while_html_does_not() {
    let dir = std::env::temp_dir().join(format!("wb2a_auth_intl_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = Router::new().route(
        "/v2/plugin/auth/token/refresh",
        post(|| async {
            (
                axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"code": 12153, "msg": "invalid_grant revoked"})),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let acc = serde_json::json!({
        "active_uid": "u1",
        "accounts": {
            "u1": {
                "auth": {"accessToken": "at1", "refreshToken": "rt1", "expiresAt": 1, "domain": "www.workbuddy.ai"},
                "account": {"uid": "u1"}
            }
        }
    });
    std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();

    let stor = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let mgr = CredentialManager::new(stor, turing, None)
        .with_test_overrides(None, Some(format!("http://{addr}")), None);

    let intl_hdrs = mgr
        .build_headers_for(&serde_json::json!({"accessToken": "a", "domain": "www.workbuddy.ai"}), &serde_json::json!({"uid": "u1"}))
        .await;
    assert_eq!(intl_hdrs.get("x-no-enterprise-id").unwrap(), "1");
    assert_eq!(intl_hdrs.get("origin").unwrap(), "https://www.workbuddy.ai");
    assert!(intl_hdrs.get("x-device-token").is_none());
    let conv_id = intl_hdrs.get("x-conversation-id").and_then(|v| v.to_str().ok()).unwrap_or("");
    let req_id = intl_hdrs.get("x-conversation-request-id").and_then(|v| v.to_str().ok()).unwrap_or("");
    let msg_id = intl_hdrs.get("x-conversation-message-id").and_then(|v| v.to_str().ok()).unwrap_or("");
    assert!(!conv_id.is_empty() && conv_id.contains('-'));
    assert_eq!(req_id.len(), 32);
    assert!(req_id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(msg_id.len(), 32);
    assert!(msg_id.bytes().all(|b| b.is_ascii_hexdigit()));
    let intl_hdrs_2 = mgr
        .build_headers_for(&serde_json::json!({"accessToken": "a", "domain": "www.workbuddy.ai"}), &serde_json::json!({"uid": "u1"}))
        .await;
    assert_ne!(
        intl_hdrs.get("x-conversation-request-id"),
        intl_hdrs_2.get("x-conversation-request-id")
    );
    assert!(intl_hdrs.get("baggage").is_none());
    assert!(intl_hdrs.get("x-product").is_none());

    assert!(mgr.get_active_session().await.is_err());
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("accounts.json")).unwrap()).unwrap();
    assert!(saved["accounts"]["u1"]["auth"]["invalidReason"].as_str().unwrap().contains("12153"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn device_token_intl_setting_gates_intl_without_blocking_cn() {
    let dir = std::env::temp_dir().join(format!("wb2a_auth_dt_intl_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let stor = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| {
        Box::pin(async { Some("v3:domestic-tok".into()) })
    }));
    let mgr = CredentialManager::new(Arc::clone(&stor), turing, None);
    let cn_auth = serde_json::json!({"accessToken": "a", "domain": "www.codebuddy.cn"});
    let intl_auth = serde_json::json!({"accessToken": "a", "domain": "www.workbuddy.ai"});
    let acct = serde_json::json!({"uid": "u1"});

    assert!(should_send_device_token(&cn_auth, false));
    assert!(!should_send_device_token(&intl_auth, false));
    assert!(should_send_device_token(&intl_auth, true));
    assert_eq!(sdk_variant_for(&cn_auth), crate::turing::SdkVariant::Domestic);
    assert_eq!(sdk_variant_for(&intl_auth), crate::turing::SdkVariant::Overseas);

    // 默认（无 settings.json 或 device_token_intl=false）：CN 带头，Intl 不带头
    let cn_hdrs = mgr.build_headers_for(&cn_auth, &acct).await;
    assert_eq!(cn_hdrs.get("x-device-token").and_then(|v| v.to_str().ok()), Some("v3:domestic-tok"));
    let intl_off = mgr.build_headers_for(&intl_auth, &acct).await;
    assert!(intl_off.get("x-device-token").is_none());

    // 热读开启 device_token_intl=true 后，Intl 开始带头
    std::fs::write(dir.join("settings.json"), r#"{"device_token_intl":true}"#).unwrap();
    let _ = stor.load_app_settings(true);
    let intl_on = mgr.build_headers_for(&intl_auth, &acct).await;
    assert_eq!(intl_on.get("x-device-token").and_then(|v| v.to_str().ok()), Some("v3:domestic-tok"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn refresh_failure_preserves_www_authenticate_diagnostic_header() {
    let dir = std::env::temp_dir().join(format!("wb2a_auth_www_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = Router::new().route(
        "/v2/plugin/auth/token/refresh",
        post(|| async {
            (
                axum::http::StatusCode::UNAUTHORIZED,
                [(
                    axum::http::header::WWW_AUTHENTICATE,
                    r#"Bearer realm="corp", error="invalid_token", error_description="jwt expired""#,
                )],
                "Unauthorized",
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let acc = serde_json::json!({
        "active_uid": "u1",
        "accounts": {
            "u1": {
                "auth": {"accessToken": "at1", "refreshToken": "rt1", "expiresAt": 1},
                "account": {"uid": "u1"}
            }
        }
    });
    std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();

    let stor = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let mgr = CredentialManager::new(stor, turing, None)
        .with_test_overrides(None, Some(format!("http://{addr}")), None);

    let err = mgr.force_refresh_active().await.unwrap_err();
    assert!(
        err.contains("WWW-Authenticate") && err.contains("jwt expired"),
        "expected WWW-Authenticate challenge details in refresh error: {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_refreshed_auth_rejects_missing_or_empty_target_uid_without_clobbering_active_or_legacy() {
    let dir = std::env::temp_dir().join(format!("wb2a_auth_missing_uid_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let acc_path = dir.join("accounts.json");
    let legacy_path = dir.join("workbuddy-desktop.info");
    let acc = serde_json::json!({
        "active_uid": "u1",
        "accounts": {
            "u1": {
                "auth": {"accessToken": "at-u1-orig", "refreshToken": "rt1"},
                "account": {"uid": "u1"}
            }
        }
    });
    let legacy = serde_json::json!({
        "auth": {"accessToken": "at-legacy-orig", "refreshToken": "rt-leg"},
        "account": {"uid": "u1"}
    });
    std::fs::write(&acc_path, acc.to_string()).unwrap();
    std::fs::write(&legacy_path, legacy.to_string()).unwrap();

    let stor = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let mgr = CredentialManager::new(stor, turing, Some(legacy_path.clone()));

    assert!(mgr
        .save_refreshed_auth("deleted-u2", &serde_json::json!({"accessToken": "rogue-1"}))
        .is_err());
    assert!(mgr
        .save_refreshed_auth("", &serde_json::json!({"accessToken": "rogue-2"}))
        .is_err());

    let saved_acc: Value = serde_json::from_str(&std::fs::read_to_string(&acc_path).unwrap()).unwrap();
    let saved_leg: Value = serde_json::from_str(&std::fs::read_to_string(&legacy_path).unwrap()).unwrap();
    assert_eq!(saved_acc["accounts"]["u1"]["auth"]["accessToken"], "at-u1-orig");
    assert_eq!(saved_leg["auth"]["accessToken"], "at-legacy-orig");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_refreshed_auth_only_updates_legacy_info_when_target_is_active_account() {
    let dir = std::env::temp_dir().join(format!("wb2a_auth_legacy_guard_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let acc_path = dir.join("accounts.json");
    let legacy_path = dir.join("workbuddy-desktop.info");
    let acc = serde_json::json!({
        "active_uid": "u1",
        "accounts": {
            "u1": {
                "auth": {"accessToken": "at-u1-orig", "refreshToken": "rt1"},
                "account": {"uid": "u1"}
            },
            "u2": {
                "auth": {"accessToken": "at-u2-orig", "refreshToken": "rt2"},
                "account": {"uid": "u2"}
            }
        }
    });
    let legacy = serde_json::json!({
        "auth": {"accessToken": "at-legacy-u1", "refreshToken": "rt1"},
        "account": {"uid": "u1"}
    });
    std::fs::write(&acc_path, acc.to_string()).unwrap();
    std::fs::write(&legacy_path, legacy.to_string()).unwrap();

    let stor = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let mgr = CredentialManager::new(stor, turing, Some(legacy_path.clone()));

    // Refreshing non-active u2 must NOT overwrite active u1's workbuddy-desktop.info
    mgr.save_refreshed_auth("u2", &serde_json::json!({"accessToken": "at-u2-new", "refreshToken": "rt2"}))
        .unwrap();
    let after_u2_acc: Value = serde_json::from_str(&std::fs::read_to_string(&acc_path).unwrap()).unwrap();
    let after_u2_leg: Value = serde_json::from_str(&std::fs::read_to_string(&legacy_path).unwrap()).unwrap();
    assert_eq!(after_u2_acc["accounts"]["u2"]["auth"]["accessToken"], "at-u2-new");
    assert_eq!(after_u2_acc["accounts"]["u1"]["auth"]["accessToken"], "at-u1-orig");
    assert_eq!(after_u2_leg["auth"]["accessToken"], "at-legacy-u1");

    // Refreshing active u1 updates both accounts.json and legacy workbuddy-desktop.info
    mgr.save_refreshed_auth("u1", &serde_json::json!({"accessToken": "at-u1-new", "refreshToken": "rt1"}))
        .unwrap();
    let after_u1_acc: Value = serde_json::from_str(&std::fs::read_to_string(&acc_path).unwrap()).unwrap();
    let after_u1_leg: Value = serde_json::from_str(&std::fs::read_to_string(&legacy_path).unwrap()).unwrap();
    assert_eq!(after_u1_acc["accounts"]["u1"]["auth"]["accessToken"], "at-u1-new");
    assert_eq!(after_u1_leg["auth"]["accessToken"], "at-u1-new");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn accounts_lock_failure_fails_closed_without_unlocked_reads_or_writes() {
    let dir = std::env::temp_dir().join(format!("wb2a_auth_lock_fail_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let acc_path = dir.join("accounts.json");
    let legacy_path = dir.join("workbuddy-desktop.info");
    let log_path = dir.join("converter.log");

    let acc_raw = serde_json::json!({
        "active_uid": "u1",
        "accounts": {
            "u1": {
                "auth": {"accessToken": "at-u1-orig", "refreshToken": "rt1"},
                "account": {"uid": "u1"}
            },
            "u2": {
                "auth": {"accessToken": "at-u2-orig", "refreshToken": "rt2"},
                "account": {"uid": "u2"}
            }
        }
    })
    .to_string();
    let legacy_raw = serde_json::json!({
        "auth": {"accessToken": "at-legacy-u1", "refreshToken": "rt1"},
        "account": {"uid": "u1"}
    })
    .to_string();
    std::fs::write(&acc_path, &acc_raw).unwrap();
    std::fs::write(&legacy_path, &legacy_raw).unwrap();

    // Create a directory at <accounts.json>.lock so OS lock acquisition fails on all platforms/privileges.
    std::fs::create_dir_all(wb2a_types::fs_util::cross_process_lock_path(&acc_path)).unwrap();

    let stor = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        log_path: Some(log_path.clone()),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let mgr = CredentialManager::new(stor, turing, Some(legacy_path.clone()));

    assert!(
        mgr.read_raw_active_session().is_err(),
        "lock failure must refuse unlocked read and avoid falling back to legacy .info"
    );
    assert!(
        mgr.accounts_file_is_managed(),
        "lock failure on existing accounts.json must stay fail-closed"
    );
    assert!(
        mgr.list_all_accounts().is_empty(),
        "lock failure must not leak uncached unlocked reads or fall back to legacy .info"
    );
    assert!(
        !mgr.switch_active_account("u2"),
        "lock failure must refuse unlocked account switch"
    );
    mgr.set_invalid_reason("u1", Some("revoked"));
    assert!(
        mgr.save_refreshed_auth("u1", &serde_json::json!({"accessToken": "rogue"}))
            .is_err(),
        "lock failure must fail closed on save_refreshed_auth"
    );

    assert_eq!(std::fs::read_to_string(&acc_path).unwrap(), acc_raw);
    assert_eq!(std::fs::read_to_string(&legacy_path).unwrap(), legacy_raw);
    let log_text = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        log_text.contains("锁定 accounts.json 失败"),
        "lock failure should be explicitly logged: {log_text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn www_authenticate_suffix_formats_truncates_and_normalizes_crlf() {
    let empty_headers = reqwest::header::HeaderMap::new();
    assert_eq!(super::helpers::format_www_authenticate_suffix(&empty_headers), "");

    let mut blank_headers = reqwest::header::HeaderMap::new();
    blank_headers.insert(
        reqwest::header::WWW_AUTHENTICATE,
        reqwest::header::HeaderValue::from_static("   \t  "),
    );
    assert_eq!(super::helpers::format_www_authenticate_suffix(&blank_headers), "");

    let mut long_headers = reqwest::header::HeaderMap::new();
    let long_val = format!("  Bearer error=\"invalid_token\"\t{}", "x".repeat(200));
    long_headers.insert(
        reqwest::header::WWW_AUTHENTICATE,
        reqwest::header::HeaderValue::from_str(&long_val).unwrap(),
    );
    let formatted = super::helpers::format_www_authenticate_suffix(&long_headers);
    assert!(formatted.starts_with(" (WWW-Authenticate: Bearer error=\"invalid_token\"\t"));
    assert!(formatted.ends_with("…)"));
    assert!(formatted.chars().count() < 190);
}

#[tokio::test]
async fn refresh_401_json_persists_www_authenticate_into_invalid_reason() {
    let dir = std::env::temp_dir().join(format!("wb2a_auth_www_inv_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = Router::new().route(
        "/v2/plugin/auth/token/refresh",
        post(|| async {
            (
                axum::http::StatusCode::UNAUTHORIZED,
                [(
                    axum::http::header::WWW_AUTHENTICATE,
                    r#"Bearer error="invalid_grant", error_description="token revoked by edge""#,
                )],
                Json(serde_json::json!({ "code": 401, "msg": "unauthorized" })),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let acc = serde_json::json!({
        "active_uid": "u1",
        "accounts": {
            "u1": {
                "auth": {"accessToken": "at1", "refreshToken": "rt1", "expiresAt": 1},
                "account": {"uid": "u1"}
            }
        }
    });
    std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();

    let stor = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let mgr = CredentialManager::new(stor, turing, None)
        .with_test_overrides(None, Some(format!("http://{addr}")), None);

    let err = mgr.force_refresh_active().await.unwrap_err();
    assert!(err.contains("token revoked by edge"), "err={err}");

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("accounts.json")).unwrap()).unwrap();
    let inv = saved["accounts"]["u1"]["auth"]["invalidReason"]
        .as_str()
        .unwrap_or("");
    assert!(
        inv.contains("WWW-Authenticate") && inv.contains("token revoked by edge"),
        "expected WWW-Authenticate in persisted invalidReason: {inv}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn refresh_5xx_with_revoked_message_does_not_persist_invalid_reason() {
    let dir = std::env::temp_dir().join(format!("wb2a_auth_503_revoked_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = Router::new().route(
        "/v2/plugin/auth/token/refresh",
        post(|| async {
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "code": 503, "msg": "refresh token revoked" })),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let acc = serde_json::json!({
        "active_uid": "u1",
        "accounts": {
            "u1": {
                "auth": {"accessToken": "at1", "refreshToken": "rt1", "expiresAt": 1},
                "account": {"uid": "u1"}
            }
        }
    });
    std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();

    let stor = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let mgr = CredentialManager::new(stor, turing, None)
        .with_test_overrides(None, Some(format!("http://{addr}")), None);

    assert!(!super::helpers::is_definitive_refresh_dead(
        503,
        &serde_json::json!({ "code": 503, "msg": "refresh token revoked" })
    ));
    assert!(!super::helpers::is_refresh_failure_fatal(503, "revoked"));
    assert!(super::helpers::is_refresh_failure_fatal(401, "invalid_grant"));
    let err = mgr.force_refresh_active().await.unwrap_err();
    assert!(err.contains("503"), "err={err}");

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("accounts.json")).unwrap()).unwrap();
    assert!(
        saved["accounts"]["u1"]["auth"].get("invalidReason").is_none(),
        "HTTP 503 must not permanently stamp invalidReason: {}",
        saved["accounts"]["u1"]["auth"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn force_refresh_headers_for_uid_fails_closed_without_falling_back_to_active() {
    let dir = std::env::temp_dir().join(format!("wb2a_auth_uid_refresh_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let refresh_hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&refresh_hits);
    let app = Router::new().route(
        "/v2/plugin/auth/token/refresh",
        post(move || {
            let h = Arc::clone(&hits_c);
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                Json(serde_json::json!({
                    "code": 0,
                    "data": { "accessToken": "at-fresh", "refreshToken": "rt-fresh", "expiresIn": 3600 }
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let acc = serde_json::json!({
        "active_uid": "u1",
        "accounts": {
            "u1": {
                "auth": {"accessToken": "at1", "refreshToken": "rt1", "expiresAt": 1},
                "account": {"uid": "u1"}
            }
        }
    });
    std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();
    let storage = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let mgr = CredentialManager::new(storage, turing, None)
        .with_test_overrides(None, Some(format!("http://{addr}")), None);

    let empty_err = mgr.force_refresh_headers_for_uid("").await.unwrap_err();
    assert!(
        empty_err.contains("UID"),
        "空 UID 必须 fail-closed，不得回退 active_uid: {empty_err}"
    );
    let ws_err = mgr.force_refresh_headers_for_uid("   ").await.unwrap_err();
    assert!(
        ws_err.contains("UID"),
        "纯空白 UID 必须 fail-closed，不得回退 active_uid: {ws_err}"
    );
    let missing_err = mgr.force_refresh_headers_for_uid("ghost").await.unwrap_err();
    assert!(
        missing_err.contains("未找到账号"),
        "缺失 UID 必须 fail-closed: {missing_err}"
    );
    let strict_hdr_err = mgr.get_headers_for_uid_strict("ghost").await.unwrap_err();
    assert!(
        strict_hdr_err.contains("未找到账号"),
        "get_headers_for_uid_strict 缺失 UID 不得回退 active_uid: {strict_hdr_err}"
    );

    // 0 账号场景同样不得回退刷新 active_uid
    std::fs::write(
        dir.join("accounts.json"),
        serde_json::json!({"active_uid": "", "accounts": {}}).to_string(),
    )
    .unwrap();
    let no_accounts_err = mgr.force_refresh_headers_for_uid("ghost").await.unwrap_err();
    assert!(
        no_accounts_err.contains("未找到账号"),
        "accounts 为空时必须 fail-closed: {no_accounts_err}"
    );
    assert_eq!(
        refresh_hits.load(Ordering::SeqCst),
        0,
        "按 UID 刷新失败时不得静默刷新 active_uid 账号"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn session_heartbeat_respects_toggle_interval_clamp_and_never_marks_invalid() {
    use axum::http::StatusCode;
    assert_eq!(clamp_heartbeat_interval_secs(None), 3600);
    assert_eq!(clamp_heartbeat_interval_secs(Some(1)), 10);
    assert_eq!(clamp_heartbeat_interval_secs(Some(9999)), 3600);
    assert_eq!(clamp_heartbeat_interval_secs(Some(3554)), 3554);

    let dir = std::env::temp_dir().join(format!("wb2a_hb_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let fail_mode = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let h_c = Arc::clone(&hits);
    let f_c = Arc::clone(&fail_mode);
    let app = Router::new().route(
        "/v2/plugin/auth/sessions/heartbeat",
        post(move || {
            let h = Arc::clone(&h_c);
            let f = Arc::clone(&f_c);
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                if f.load(Ordering::SeqCst) {
                    (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": "boom"})))
                } else {
                    (StatusCode::OK, Json(serde_json::json!({"next_heartbeat_seconds": 3554})))
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let acc = serde_json::json!({
        "active_uid": "u1",
        "accounts": {
            "u1": {
                "auth": {"accessToken": "at1", "refreshToken": "rt1", "expiresAt": 9_999_999_999_999i64, "domain": "www.codebuddy.cn"},
                "account": {"uid": "u1"}
            },
            "u2_bad": {
                "auth": {"accessToken": "at2", "invalidReason": "revoked"},
                "account": {"uid": "u2_bad"}
            }
        }
    });
    std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();
    std::fs::write(dir.join("settings.json"), r#"{"session_heartbeat":false}"#).unwrap();
    let storage = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let mgr = CredentialManager::new(storage, turing, None)
        .with_test_overrides(None, Some(format!("http://{addr}")), None);

    let mut due = std::collections::HashMap::new();
    // 默认关闭：零请求
    mgr.heartbeat_all_active(10_000, &mut due).await;
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 热开启：只打健康账号 u1，跳过 invalidReason 账号 u2_bad
    std::fs::write(dir.join("settings.json"), r#"{"session_heartbeat":true}"#).unwrap();
    mgr.heartbeat_all_active(10_000, &mut due).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(due.get("u1").copied(), Some(10_000 + 3554 * 1000));

    // 未到点不重发
    mgr.heartbeat_all_active(10_000 + 120_000, &mut due).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 失败退避 300s，且绝不写 invalidReason
    fail_mode.store(true, Ordering::SeqCst);
    mgr.heartbeat_all_active(10_000 + 3554 * 1000, &mut due).await;
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(due.get("u1").copied(), Some(10_000 + 3554 * 1000 + 300 * 1000));
    let (_, after) = mgr.read_all_accounts(true);
    assert!(after["u1"]["auth"].get("invalidReason").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn get_headers_for_uid_and_recover_401_never_fallback_to_other_account() {
    let dir = std::env::temp_dir().join(format!("wb2a_auth_no_fb_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let exp = chrono::Utc::now().timestamp_millis() + 3_600_000;
    let acc = serde_json::json!({
        "active_uid": "u_b",
        "accounts": {
            "u_b": {
                "auth": { "accessToken": "tok-b", "refreshToken": "rt-b", "expiresAt": exp },
                "account": { "uid": "u_b" }
            }
        }
    });
    std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();
    let storage = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let mgr = CredentialManager::new(storage, turing, None);

    // 账号 A 已被删除，B 是当前活跃账号；按 A 取头必须失败，绝不能回退 B 的 Token。
    let err = mgr.get_headers_for_uid("u_a_deleted").await.unwrap_err();
    assert!(
        err.contains("未找到账号"),
        "get_headers_for_uid 缺失 UID 绝不能回退 active_uid B: {err}"
    );
    // 401 恢复指定已删除账号 A 时同样必须返回 None，绝不能刷新/返回 B。
    assert!(
        mgr.recover_session_on_401("u_a_deleted", "rid-test").await.is_none(),
        "recover_session_on_401 指定已删除 UID 时绝不能回退 active_uid B"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn execute_refresh_rejects_non_2xx_and_missing_token_without_clearing_invalid_reason() {
    use axum::http::StatusCode;
    let mode = Arc::new(AtomicUsize::new(0));
    let mode_c = Arc::clone(&mode);
    let app = Router::new().route(
        "/v2/plugin/auth/token/refresh",
        post(move || {
            let m = Arc::clone(&mode_c);
            async move {
                match m.load(Ordering::SeqCst) {
                    // Case 0: HTTP 500 with code=0 and valid data
                    0 => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "code": 0,
                            "data": { "accessToken": "at-bad-status", "refreshToken": "rt-2", "expiresIn": 3600 }
                        })),
                    ),
                    // Case 1: HTTP 200 with code=0 and null data
                    1 => (
                        StatusCode::OK,
                        Json(serde_json::json!({ "code": 0, "data": null })),
                    ),
                    // Case 2: HTTP 200 with code=0 and empty object (missing accessToken)
                    _ => (
                        StatusCode::OK,
                        Json(serde_json::json!({ "code": 0, "data": { "expiresIn": 3600 } })),
                    ),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = std::env::temp_dir().join(format!("wb2a_auth_ref_strict_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let acc = serde_json::json!({
        "active_uid": "u1",
        "accounts": {
            "u1": {
                "auth": {
                    "accessToken": "at-old",
                    "refreshToken": "rt-old",
                    "expiresAt": 1,
                    "invalidReason": "revoked-earlier"
                },
                "account": { "uid": "u1" }
            }
        }
    });
    std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();
    let storage = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let mgr = CredentialManager::new(storage, turing, None)
        .with_test_overrides(None, Some(format!("http://{addr}")), None);

    for case in 0..3 {
        mode.store(case, Ordering::SeqCst);
        let err = mgr.force_refresh_headers_for_uid("u1").await.unwrap_err();
        assert!(!err.is_empty(), "case {case} must reject invalid refresh response");
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("accounts.json")).unwrap())
                .unwrap();
        assert_eq!(
            saved["accounts"]["u1"]["auth"]["accessToken"].as_str(),
            Some("at-old"),
            "case {case} must not overwrite accessToken"
        );
        assert_eq!(
            saved["accounts"]["u1"]["auth"]["invalidReason"].as_str(),
            Some("revoked-earlier"),
            "case {case} must not clear invalidReason"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn decrypt_failure_is_logged_without_token_and_blocks_header_use() {
    let dir = std::env::temp_dir().join(format!("wb2a_auth_dec_fail_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let log_path = dir.join("kernel.log");
    let right_key = [0x11u8; 32];
    let wrong_key = [0x22u8; 32];
    let enc_at = seal_frame(&right_key, b"super-secret-plaintext-token", Framing::Field).unwrap();
    let exp = chrono::Utc::now().timestamp_millis() + 3_600_000;
    let acc = serde_json::json!({
        "active_uid": "u_good",
        "accounts": {
            "u_bad": {
                "auth": { "accessToken": enc_at, "refreshToken": "rt-bad", "expiresAt": exp },
                "account": { "uid": "u_bad", "nickname": "BadEnc" }
            },
            "u_good": {
                "auth": { "accessToken": "tok-good", "refreshToken": "rt-good", "expiresAt": exp },
                "account": { "uid": "u_good", "nickname": "Good" }
            }
        }
    });
    std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();
    let storage = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        log_path: Some(log_path.clone()),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
    let mgr = CredentialManager::new(storage, turing, None)
        .with_test_overrides(Some(wrong_key), None, None);

    // 账号列表保持可读（含 u_bad 与 u_good）
    let (_, all) = mgr.read_all_accounts(true);
    assert_eq!(all.len(), 2);
    // 解密失败的账号 readiness 必须是 2（不可用），且严格取头必须报错
    assert_eq!(credential_readiness(&all["u_bad"]), 2);
    let err = mgr.get_headers_for_uid_strict("u_bad").await.unwrap_err();
    assert!(
        err.contains("解密失败"),
        "解密失败账号取头应显式报错: {err}"
    );
    let log_text = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        log_text.contains("解密失败"),
        "应记录解密失败原因到日志: {log_text}"
    );
    assert!(
        !log_text.contains("super-secret-plaintext-token"),
        "日志绝不得泄露明文 Token"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

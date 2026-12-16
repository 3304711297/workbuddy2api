use axum::{
    routing::{get, post},
    Json, Router,
};
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use uuid::Uuid;
use wb2a_kernel::auth::CredentialManager;
use wb2a_kernel::models::ModelRegistry;
use wb2a_kernel::storage::{KernelPaths, StorageService};
use wb2a_kernel::turing::TuringTokenProvider;
use wb2a_kernel::upstream_prep::build_streaming_http_client;

#[tokio::test]
async fn all_sidecar_http_clients_bypass_broken_env_proxy() {
    // 1. Start a trap proxy that fails every connection with 502 and counts hits.
    let trap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_addr = trap_listener.local_addr().unwrap();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let proxy_hits_srv = Arc::clone(&proxy_hits);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = trap_listener.accept().await {
            proxy_hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = stream
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        }
    });

    // Poison all proxy env vars before constructing any reqwest::Client.
    let trap_url = format!("http://{trap_addr}");
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        std::env::set_var(key, &trap_url);
    }
    for key in ["NO_PROXY", "no_proxy"] {
        std::env::remove_var(key);
    }

    // 2. Start direct local mock upstream.
    let mock_app = Router::new()
        .route("/ping", get(|| async { "pong" }))
        .route(
            "/v2/plugin/auth/token/refresh",
            post(|| async {
                Json(json!({
                    "code": 0,
                    "data": {
                        "accessToken": "refreshed-at",
                        "refreshToken": "refreshed-rt",
                        "expiresIn": 3600
                    }
                }))
            }),
        )
        .route(
            "/models",
            get(|| async {
                Json(json!({
                    "code": 0,
                    "data": {
                        "models": [
                            { "id": "proxy-bypass-model", "maxInputTokens": 128000 }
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
                        "models": []
                    }
                }))
            }),
        );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_app).await;
    });

    // Prepare isolated temp dir with accounts.json.
    let dir = std::env::temp_dir().join(format!("wb2a_noproxy_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("accounts.json"),
        json!({
            "active_uid": "u1",
            "accounts": {
                "u1": {
                    "auth": {
                        "accessToken": "orig-at",
                        "refreshToken": "orig-rt",
                        "expiresAt": 9_999_999_999_999i64
                    },
                    "account": { "uid": "u1", "nickname": "Alice" }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let storage = Arc::new(StorageService::new(KernelPaths {
        app_dir: dir.clone(),
        ..Default::default()
    }));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));

    // Client 1: build_streaming_http_client
    let streaming_client = build_streaming_http_client(5.0);
    let ping_resp = streaming_client
        .get(format!("http://{up_addr}/ping"))
        .send()
        .await
        .expect("streaming client must bypass env proxy");
    assert_eq!(ping_resp.status().as_u16(), 200);
    assert_eq!(ping_resp.text().await.unwrap(), "pong");

    // Client 2: CredentialManager::new
    let cred = Arc::new(
        CredentialManager::new(Arc::clone(&storage), turing, None).with_test_overrides(
            None,
            Some(format!("http://{up_addr}")),
            None,
        ),
    );
    let refreshed_hdrs = cred
        .force_refresh_active()
        .await
        .expect("CredentialManager refresh client must bypass env proxy");
    assert!(refreshed_hdrs
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("refreshed-at")));

    // Client 3: ModelRegistry::new
    let registry = ModelRegistry::new(storage, cred).with_endpoint_overrides(
        format!("http://{up_addr}/models"),
        format!("http://{up_addr}/v3/config"),
    );
    let list = registry.build_list_response("all", false).await;
    let models = list["data"].as_array().expect("models array");
    assert!(
        models.iter().any(|m| m["id"] == "proxy-bypass-model"),
        "ModelRegistry client must bypass env proxy, got: {list}"
    );

    assert_eq!(
        proxy_hits.load(Ordering::SeqCst),
        0,
        "none of the 3 sidecar clients should touch the trap proxy"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

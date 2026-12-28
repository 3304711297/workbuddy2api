//! End-to-end black-box HTTP tests for security middlewares, routes, failover, and streaming.

use axum::http::StatusCode;
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::net::TcpListener;
use uuid::Uuid;
use wb2a_kernel::auth::CredentialManager;
use wb2a_kernel::models::ModelRegistry;
use wb2a_kernel::pacer::RequestPacer;
use wb2a_kernel::rotator::{AccountRotator, RateLimitStore};
use wb2a_kernel::server::{build_app_router, AppState, KernelConfig};
use wb2a_kernel::storage::{KernelPaths, StorageService};
use wb2a_kernel::turing::TuringTokenProvider;
use wb2a_kernel::upstream_prep::{build_streaming_http_client, KernelUpstreamConfig};

async fn spawn_mock_upstream() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let tool_try = Arc::new(AtomicUsize::new(0));
    let tool_try_c = Arc::clone(&tool_try);

    let mock_router = Router::new().route(
        "/v2/chat/completions",
        post(move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
            let tc_hits = Arc::clone(&tool_try_c);
            async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let model = body.get("model").and_then(Value::as_str).unwrap_or("");
                let has_tools = body.get("tools").and_then(Value::as_array).is_some_and(|a| !a.is_empty());

                if auth == "Bearer tok-429" {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        axum::Json(json!({ "code": 6004, "msg": "请求频率过高，请稍后再试" })),
                    )
                        .into_response_bytes();
                }
                if model == "gpt-5.4" {
                    return (
                        StatusCode::BAD_REQUEST,
                        axum::Json(json!({ "code": 11102, "msg": "this model is only available for authorized users" })),
                    )
                        .into_response_bytes();
                }
                if has_tools {
                    let n = tc_hits.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        let bad_sse = concat!(
                            "data: {\"id\":\"c1\",\"model\":\"glm-5.3\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{bad\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                            "data: [DONE]\n\n"
                        );
                        return sse_ok(bad_sse);
                    }
                    let good_sse = concat!(
                        "data: {\"id\":\"c1\",\"model\":\"glm-5.3\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    return sse_ok(good_sse);
                }
                let ok_sse = format!(
                    "data: {{\"id\":\"c1\",\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"delta\":{{\"reasoning_content\":\"plan\",\"content\":\"Hello world\"}},\"finish_reason\":null}}]}}\n\n\
                     data: {{\"id\":\"c1\",\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}}}\n\n\
                     data: [DONE]\n\n"
                );
                sse_ok(&ok_sse)
            }
        }),
    )
    .route(
        "/billing/meter/get-user-resource-summary",
        post(|| async {
            axum::Json(json!({
                "code": 0,
                "data": { "IsPaidUser": true, "Packages": [{ "PackageCode": "pro", "CycleTotalCapacity": "100", "CycleRemainCapacity": "80", "CycleUsedCapacity": "20" }] }
            }))
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let h = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });
    (format!("http://{addr}"), tool_try, h)
}

trait IntoRespBytes {
    fn into_response_bytes(self) -> axum::response::Response;
}

impl IntoRespBytes for (StatusCode, axum::Json<Value>) {
    fn into_response_bytes(self) -> axum::response::Response {
        axum::response::IntoResponse::into_response(self)
    }
}

fn sse_ok(text: &str) -> axum::response::Response {
    axum::response::IntoResponse::into_response((
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/event-stream; charset=utf-8",
        )],
        text.to_owned(),
    ))
}

async fn start_kernel(
    mock_base: &str,
    max_body_bytes: usize,
) -> (String, std::path::PathBuf, Arc<AppState>, tokio::task::JoinHandle<()>) {
    let dir = std::env::temp_dir().join(format!("wb2a_http_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let exp = chrono::Utc::now().timestamp_millis() + 3_600_000;
    let accounts = json!({
        "active_uid": "u1_bad",
        "accounts": {
            "u1_bad": {
                "auth": { "accessToken": "tok-429", "expiresAt": exp },
                "account": { "uid": "u1_bad", "nickname": "Bad", "expireAt": "2099-01-01" }
            },
            "u2_good": {
                "auth": { "accessToken": "tok-ok", "expiresAt": exp },
                "account": { "uid": "u2_good", "nickname": "Good", "expireAt": "2099-01-01" }
            }
        }
    });
    std::fs::write(dir.join("accounts.json"), accounts.to_string()).unwrap();

    let paths = KernelPaths {
        app_dir: dir.clone(),
        usage_log: Some(dir.join("usage.jsonl")),
        snapshots_log: Some(dir.join("snapshots.jsonl")),
        snapshots_enabled: true,
        snapshots_keep: 50,
        ..Default::default()
    };
    let storage = Arc::new(StorageService::new(paths));
    let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { Some("v3:dev".into()) })));
    let cred = Arc::new(CredentialManager::new(Arc::clone(&storage), turing, None));
    let store = Arc::new(RateLimitStore::new());
    let rotator = Arc::new(AccountRotator::new(
        Some(Arc::clone(&cred)),
        Some(Arc::clone(&storage)),
        store,
        "failover",
        1,
    ));
    let models = Arc::new(ModelRegistry::new(Arc::clone(&storage), Arc::clone(&cred)));
    let pacer = Arc::new(RequestPacer::new(4, 0.0, true));

    let cfg = KernelConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        api_key: Some("secret-k".to_owned()),
        model_list_mode: "all".to_owned(),
        max_body_mb: 1.0,
        max_body_bytes,
        rotate_mode: "failover".to_owned(),
        rotate_count: 1,
        allowed_origins_raw: "https://trusted.example".to_owned(),
        upstream_override: Some(mock_base.to_owned()),
        ua_override: None,
        upstream: KernelUpstreamConfig {
            upstream_override: Some(mock_base.to_owned()),
            failover_jitter: false,
            ..Default::default()
        },
    };
    let state = AppState::new(
        cfg,
        build_streaming_http_client(30.0),
        storage,
        cred,
        rotator,
        models,
        pacer,
    );
    let app = build_app_router(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let h = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), dir, state, h)
}

#[tokio::test]
async fn security_middlewares_enforce_origin_host_body_limit_hold_and_auth() {
    let (mock_base, _, mock_h) = spawn_mock_upstream().await;
    let (base, dir, state, h) = start_kernel(&mock_base, 128).await;
    let client = reqwest::Client::new();

    // 1. /health no auth required
    let r_health = client.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(r_health.status(), 200);
    let h_json: Value = r_health.json().await.unwrap();
    assert_eq!(h_json["status"], "ok");
    assert_eq!(h_json["authenticated"], true);
    assert_eq!(h_json["kernel"], "workbuddy2api-core");
    assert!(h_json["version"].as_str().map(|s| !s.is_empty()).unwrap_or(false));
    assert!(h_json["build_sha"].as_str().map(|s| !s.is_empty()).unwrap_or(false));

    // 2. Evil Origin rejected before body parsing
    let r_evil = client
        .post(format!("{base}/v1/chat/completions"))
        .header("origin", "https://evil.com")
        .body("not-even-json")
        .send()
        .await
        .unwrap();
    assert_eq!(r_evil.status(), 403);
    assert_eq!(r_evil.json::<Value>().await.unwrap()["error"]["type"], "invalid_origin");

    // 3. Trusted & Tauri origins pass OriginGuard (hit auth 401)
    let r_tauri = client
        .get(format!("{base}/v1/models"))
        .header("origin", "http://tauri.localhost")
        .send()
        .await
        .unwrap();
    assert_eq!(r_tauri.status(), 401);

    // 4. LocalHostOnly rejects spoofed Host
    let r_host = client
        .get(format!("{base}/health"))
        .header("host", "evil.example:8787")
        .send()
        .await
        .unwrap();
    assert_eq!(r_host.status(), 403);
    assert_eq!(r_host.json::<Value>().await.unwrap()["error"]["type"], "invalid_host");

    // 5. RequestBodyLimit returns 413 in OpenAI vs Anthropic shape
    let big_body = "x".repeat(256);
    let r_413_anth = client
        .post(format!("{base}/v1/messages"))
        .header("authorization", "Bearer secret-k")
        .body(big_body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r_413_anth.status(), 413);
    assert_eq!(r_413_anth.json::<Value>().await.unwrap()["type"], "error");

    let r_413_desens = client
        .post(format!("{base}/api/desensitize_check"))
        .header("authorization", "Bearer secret-k")
        .body(big_body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r_413_desens.status(), 413);
    assert_eq!(
        r_413_desens.json::<Value>().await.unwrap()["error"]["code"],
        "request_body_too_large"
    );

    // 5b. Non-UTF8 Authorization header bytes return 401 cleanly (no panic / connection drop)
    let r_nonutf8_auth = client
        .get(format!("{base}/v1/models"))
        .header(
            "authorization",
            reqwest::header::HeaderValue::from_bytes(b"aaaaa\xffb").unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r_nonutf8_auth.status(), 401);

    // 6. Restriction hold triggers 503 + Retry-After on /v1/* only (never /api/desensitize_check)
    state.rotator.store().note_account_restriction("u1", "cn", Some(2), None);
    state.rotator.store().note_account_restriction("u2", "cn", Some(2), None);
    let r_hold = client
        .post(format!("{base}/v1/chat/completions"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({"model":"auto","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_hold.status(), 503);
    assert_eq!(r_hold.headers().get("x-workbuddy-restriction-hold").unwrap(), "1");

    let r_desens_under_hold = client
        .post(format!("{base}/api/desensitize_check"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({"messages":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_desens_under_hold.status(), 200);
    state.rotator.store().reset_restriction_state();

    h.abort();
    mock_h.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn endpoints_support_failover_fallback_safe_tools_anthropic_responses_and_apis() {
    let (mock_base, tool_hits, mock_h) = spawn_mock_upstream().await;
    let (base, dir, _state, h) = start_kernel(&mock_base, 1024 * 1024).await;
    let client = reqwest::Client::new();

    // 1. Streaming /v1/chat/completions failovers from u1_bad (429) -> u2_good BEFORE committing header!
    let r_stream = client
        .post(format!("{base}/v1/chat/completions"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({"model": "glm-5.3", "stream": true, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_stream.status(), 200);
    assert_eq!(r_stream.headers().get("x-workbuddy-active-account").unwrap(), "u2_good");
    let sse_text = r_stream.text().await.unwrap();
    assert!(sse_text.contains("Hello world"));
    assert!(sse_text.contains("[DONE]"));

    // 2. Non-stream /v1/chat/completions with gpt-5.4 triggers 11102 fallback -> deepseek-v4-pro
    let r_fb = client
        .post(format!("{base}/v1/chat/completions"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({"model": "gpt-5.4", "stream": false, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_fb.status(), 200);
    assert_eq!(r_fb.headers().get("x-actual-model").unwrap(), "deepseek-v4-pro");
    assert_eq!(r_fb.headers().get("x-fallback-reason").unwrap(), "11102 unauthorized");
    let fb_json: Value = r_fb.json().await.unwrap();
    assert_eq!(fb_json["choices"][0]["message"]["content"], "Hello world");

    // 3. Safe tool-call stream repairs truncated JSON from first upstream hit via retry
    let r_safe = client
        .post(format!("{base}/v1/chat/completions"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({
            "model": "glm-5.3",
            "stream": true,
            "messages": [{"role": "user", "content": "run ls"}],
            "tools": [{"type": "function", "function": {"name": "bash", "parameters": {"type": "object"}}}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_safe.status(), 200);
    let safe_text = r_safe.text().await.unwrap();
    assert!(safe_text.contains("bash"));
    assert!(safe_text.contains("ls"));
    assert!(tool_hits.load(Ordering::SeqCst) >= 2);

    // 4. Anthropic /v1/messages non-stream + Responses /v1/responses multi-turn chain
    let r_anth = client
        .post(format!("{base}/v1/messages"))
        .header("x-api-key", "secret-k")
        .json(&json!({"model": "claude-sonnet", "messages": [{"role": "user", "content": "hi"}], "stream": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_anth.status(), 200);
    let anth_json: Value = r_anth.json().await.unwrap();
    assert_eq!(anth_json["type"], "message");
    assert_eq!(anth_json["model"], "claude-sonnet");

    let r_resp1 = client
        .post(format!("{base}/v1/responses"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({"model": "glm-5.3", "input": "turn 1", "stream": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_resp1.status(), 200);
    let resp1_id = r_resp1.json::<Value>().await.unwrap()["id"].as_str().unwrap().to_owned();

    let r_resp2 = client
        .post(format!("{base}/v1/responses"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({"model": "glm-5.3", "previous_response_id": resp1_id, "input": "turn 2", "stream": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_resp2.status(), 200);

    // 5. Management endpoints: /api/desensitize_check, /api/rate_limit, /api/snapshots, /api/usage_summary
    let r_des = client
        .post(format!("{base}/api/desensitize_check"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({"messages": [{"role": "system", "content": "Avoid SQL injection"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_des.status(), 200);
    assert_eq!(r_des.json::<Value>().await.unwrap()["poisoned"], true);

    let r_rl = client
        .get(format!("{base}/api/rate_limit"))
        .header("authorization", "Bearer secret-k")
        .send()
        .await
        .unwrap();
    assert_eq!(r_rl.status(), 200);
    let rl_json: Value = r_rl.json().await.unwrap();
    assert!(rl_json["models"].get("glm-5.3").is_some());
    assert!(rl_json["fallbacks"].get("gpt-5.4").is_some());

    let r_snaps = client
        .get(format!("{base}/api/snapshots?limit=10"))
        .header("authorization", "Bearer secret-k")
        .send()
        .await
        .unwrap();
    assert_eq!(r_snaps.status(), 200);
    assert!(r_snaps.json::<Value>().await.unwrap()["total"].as_u64().unwrap() >= 3);

    let r_bill = client
        .get(format!("{base}/api/usage_summary"))
        .header("authorization", "Bearer secret-k")
        .send()
        .await
        .unwrap();
    assert_eq!(r_bill.status(), 200);
    assert_eq!(r_bill.json::<Value>().await.unwrap()["remain"], 80.0);

    h.abort();
    mock_h.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn abnormal_finish_reason_drains_usage_and_fails_cleanly() {
    let mock_router = Router::new().route(
        "/v2/chat/completions",
        post(|axum::Json(body): axum::Json<Value>| async move {
            let model = body.get("model").and_then(Value::as_str).unwrap_or("");
            if model == "abort-stream" {
                let sse = concat!(
                    "data: {\"id\":\"c1\",\"model\":\"abort-stream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial \"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"c1\",\"model\":\"abort-stream\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"abort\"}]}\n\n",
                    "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":20,\"total_tokens\":120}}\n\n",
                    "data: [DONE]\n\n"
                );
                return sse_ok(sse);
            }
            if model == "aborted-same-chunk" {
                let sse = concat!(
                    "data: {\"id\":\"c2\",\"model\":\"aborted-same-chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":\"aborted\"}]}\n\n",
                    "data: {\"id\":\"c2\",\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":20,\"total_tokens\":120}}\n\n",
                    "data: [DONE]\n\n"
                );
                return sse_ok(sse);
            }
            if model == "neterr-after-progress" {
                let long_prefix = "x".repeat(220);
                let sse = format!(
                    "data: {{\"id\":\"c3\",\"model\":\"neterr-after-progress\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{long_prefix}\"}},\"finish_reason\":null}}]}}\n\n\
                     data: {{\"id\":\"c3\",\"model\":\"neterr-after-progress\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"network_error\"}}]}}\n\n\
                     data: {{\"id\":\"c3\",\"choices\":[],\"usage\":{{\"prompt_tokens\":100,\"completion_tokens\":20,\"total_tokens\":120}}}}\n\n\
                     data: [DONE]\n\n"
                );
                return sse_ok(&sse);
            }
            let ok_sse = concat!(
                "data: {\"id\":\"c4\",\"model\":\"glm-5.3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello world\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"c4\",\"model\":\"glm-5.3\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}\n\n",
                "data: [DONE]\n\n"
            );
            sse_ok(ok_sse)
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_h = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });
    let mock_base = format!("http://{mock_addr}");

    let (base, dir, _state, h) = start_kernel(&mock_base, 4096).await;
    let client = reqwest::Client::new();

    // 1. Streaming OpenAI chat abort before threshold progress
    let r_stream = client
        .post(format!("{base}/v1/chat/completions"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({
            "model": "abort-stream",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    let stream_text = r_stream.text().await.unwrap();
    assert!(stream_text.contains("upstream_error"), "stream_text={stream_text}");
    assert!(!stream_text.contains("[DONE]"), "stream_text={stream_text}");
    assert!(!stream_text.contains("\"finish_reason\":\"abort\""), "stream_text={stream_text}");

    // 2. Non-streaming OpenAI chat aborted -> HTTP 502 error (never HTTP 200 truncated)
    let r_nonstream = client
        .post(format!("{base}/v1/chat/completions"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({
            "model": "aborted-same-chunk",
            "stream": false,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_nonstream.status(), 502);
    let ns_json: Value = r_nonstream.json().await.unwrap();
    assert!(ns_json.get("error").is_some(), "ns_json={ns_json}");

    // 3. Streaming Anthropic Messages midstream network_error -> event: error, no message_stop/end_turn
    let r_anth = client
        .post(format!("{base}/v1/messages"))
        .header("x-api-key", "secret-k")
        .json(&json!({
            "model": "neterr-after-progress",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    let anth_text = r_anth.text().await.unwrap();
    assert!(anth_text.contains("event: error"), "anth_text={anth_text}");
    assert!(!anth_text.contains("message_stop"), "anth_text={anth_text}");
    assert!(!anth_text.contains("end_turn"), "anth_text={anth_text}");

    // 4. Streaming Responses midstream network_error -> response.failed, no response.completed
    let r_resp = client
        .post(format!("{base}/v1/responses"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({
            "model": "neterr-after-progress",
            "stream": true,
            "input": "hi"
        }))
        .send()
        .await
        .unwrap();
    let resp_text = r_resp.text().await.unwrap();
    assert!(resp_text.contains("response.failed"), "resp_text={resp_text}");
    assert!(!resp_text.contains("response.completed"), "resp_text={resp_text}");

    // 5. Subsequent normal request still succeeds
    let r_ok = client
        .post(format!("{base}/v1/chat/completions"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({
            "model": "glm-5.3",
            "stream": false,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_ok.status(), 200);
    let ok_json: Value = r_ok.json().await.unwrap();
    assert_eq!(ok_json["choices"][0]["message"]["content"], "Hello world");

    // 6. Verify usage ledger captured ok=false and trailing input/output tokens on all 4 aborted calls
    let usage_raw = std::fs::read_to_string(dir.join("usage.jsonl")).unwrap();
    let rows: Vec<Value> = usage_raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 5, "rows={rows:?}");
    for row in &rows[..4] {
        assert_eq!(row["ok"], json!(false), "row={row}");
        assert_eq!(row["input_tokens"], json!(100), "row={row}");
        assert_eq!(row["output_tokens"], json!(20), "row={row}");
    }
    assert_eq!(rows[4]["ok"], json!(true));

    h.abort();
    mock_h.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn responses_strips_additional_tools_before_upstream() {
    use axum::response::IntoResponse;
    let seen_bodies: Arc<tokio::sync::Mutex<Vec<Value>>> = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_bodies);
    let mock_router = Router::new().route(
        "/v2/chat/completions",
        post(move |axum::Json(body): axum::Json<Value>| {
            let seen_c = Arc::clone(&seen_c);
            async move {
                let has_dev = body
                    .get("messages")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().any(|m| m.get("role").and_then(Value::as_str) == Some("developer")));
                seen_c.lock().await.push(body);
                if has_dev {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(json!({
                            "code": 11128,
                            "msg": "Illegal API invocation from an unapproved channel"
                        })),
                    )
                        .into_response();
                }
                let sse = concat!(
                    "data: {\"id\":\"c_at\",\"model\":\"glm-5.3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7}}\n\n",
                    "data: [DONE]\n\n"
                );
                sse_ok(sse)
            }
        }),
    );
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let mock_h = tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    let mock_base = format!("http://{mock_addr}");
    let (base, dir, _state, h) = start_kernel(&mock_base, 4096).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/v1/responses"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({
            "model": "glm-5.3",
            "stream": false,
            "input": [
                {
                    "type": "additional_tools",
                    "id": "at_01",
                    "role": "developer",
                    "tools": [{ "type": "namespace", "name": "clock", "tools": ["sleep"] }]
                },
                {
                    "type": "message",
                    "role": "developer",
                    "content": "<tools>\nRemoved deferred tool namespaces:\n- mcp__artifact_session"
                },
                { "type": "message", "role": "user", "content": "ping" }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["output"][0]["phase"], "final_answer");

    let recorded = seen_bodies.lock().await;
    assert_eq!(recorded.len(), 1);
    let msgs = recorded[0]["messages"].as_array().unwrap();
    assert!(msgs.iter().all(|m| m["role"] != "developer"), "msgs={msgs:?}");
    assert!(msgs.iter().any(|m| m["role"] == "system" && m["content"].as_str().unwrap_or("").contains("Removed deferred tool namespaces")));
    assert!(msgs.iter().any(|m| m["role"] == "user" && m["content"] == "ping"));

    h.abort();
    mock_h.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn chat_stream_interrupted_without_terminal_emits_error_code_not_length() {
    let mock_router = Router::new().route(
        "/v2/chat/completions",
        post(|| async {
            let sse = "data: {\"id\":\"c_cut\",\"model\":\"glm-5.3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"half\"}}]}\n\n";
            sse_ok(sse)
        }),
    );
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let mock_h = tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    let mock_base = format!("http://{mock_addr}");
    let (base, dir, _state, h) = start_kernel(&mock_base, 4096).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({
            "model": "glm-5.3",
            "stream": true,
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("half"), "body={body}");
    assert!(!body.contains("\"finish_reason\":\"length\""), "must not disguise cut as length: {body}");
    assert!(
        body.contains("\"code\":\"upstream_stream_interrupted\""),
        "expected structured error code upstream_stream_interrupted: {body}"
    );

    h.abort();
    mock_h.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn responses_repacks_developer_inserted_before_first_tool_result() {
    let seen_bodies: Arc<tokio::sync::Mutex<Vec<Value>>> = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_bodies);

    let mock_router = Router::new().route(
        "/v2/chat/completions",
        post(move |axum::Json(body): axum::Json<Value>| {
            let seen_c = Arc::clone(&seen_c);
            async move {
                seen_c.lock().await.push(body);
                let sse = concat!(
                    "data: {\"id\":\"c_rp\",\"model\":\"glm-5.3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7}}\n\n",
                    "data: [DONE]\n\n"
                );
                sse_ok(sse)
            }
        }),
    );
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let mock_h = tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    let mock_base = format!("http://{mock_addr}");
    let (base, dir, _state, h) = start_kernel(&mock_base, 4096).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base}/v1/responses"))
        .header("authorization", "Bearer secret-k")
        .json(&json!({
            "model": "glm-5.3",
            "stream": false,
            "input": [
                { "type": "message", "role": "user", "content": "run tool" },
                { "type": "function_call", "call_id": "c00", "name": "read_file", "arguments": "{}" },
                { "type": "message", "role": "developer", "content": "<hook-context>" },
                { "type": "function_call_output", "call_id": "c00", "output": "file-content" }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let recorded = seen_bodies.lock().await;
    assert_eq!(recorded.len(), 1);
    let msgs = recorded[0]["messages"].as_array().unwrap();
    let roles: Vec<&str> = msgs
        .iter()
        .map(|m| m["role"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "system"], "msgs={msgs:?}");
    assert_eq!(msgs[2]["tool_call_id"], "c00");
    assert_eq!(msgs[3]["content"], "<hook-context>");

    h.abort();
    mock_h.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn responses_endpoint_round_trips_namespace_tools_stream_and_non_stream() {
    let seen_bodies: Arc<tokio::sync::Mutex<Vec<Value>>> =
        Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_bodies);

    let mock_router = Router::new().route(
        "/v2/chat/completions",
        post(move |axum::Json(body): axum::Json<Value>| {
            let seen_c = Arc::clone(&seen_c);
            async move {
                seen_c.lock().await.push(body);
                let sse = concat!(
                    "data: {\"id\":\"c_ns\",\"model\":\"glm-5.3\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_ml_1\",\"function\":{\"name\":\"mcp__muselink__muselink_claim_task\",\"arguments\":\"{\\\"id\\\":\\\"t1\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
                    "data: [DONE]\n\n"
                );
                sse_ok(sse)
            }
        }),
    );
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let mock_h = tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    let mock_base = format!("http://{mock_addr}");
    let (base, dir, _state, h) = start_kernel(&mock_base, 4096).await;
    let client = reqwest::Client::new();

    let req_body = |stream: bool| {
        json!({
            "model": "glm-5.3",
            "stream": stream,
            "tools": [{
                "type": "namespace",
                "name": "mcp__muselink",
                "description": "MuseLink local agent bridge",
                "tools": [{
                    "type": "function",
                    "name": "muselink_claim_task",
                    "description": "Claim a task",
                    "parameters": { "type": "object", "properties": { "id": { "type": "string" } } },
                    "strict": false,
                    "defer_loading": true
                }]
            }],
            "input": [
                { "type": "function_call", "call_id": "prev_1", "namespace": "mcp__muselink", "name": "muselink_claim_task", "arguments": "{}" },
                { "type": "function_call_output", "call_id": "prev_1", "output": "done" },
                { "type": "message", "role": "user", "content": "claim t1" }
            ]
        })
    };

    // Non-streaming round-trip
    let resp_ns = client
        .post(format!("{base}/v1/responses"))
        .header("authorization", "Bearer secret-k")
        .json(&req_body(false))
        .send()
        .await
        .unwrap();
    assert_eq!(resp_ns.status(), 200);
    let body_ns: Value = resp_ns.json().await.unwrap();
    let fc = body_ns["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call")
        .expect("function_call item missing");
    assert_eq!(fc["namespace"], "mcp__muselink");
    assert_eq!(fc["name"], "muselink_claim_task");
    assert_eq!(fc["call_id"], "call_ml_1");

    // Streaming round-trip
    let resp_s = client
        .post(format!("{base}/v1/responses"))
        .header("authorization", "Bearer secret-k")
        .json(&req_body(true))
        .send()
        .await
        .unwrap();
    assert_eq!(resp_s.status(), 200);
    let sse_text = resp_s.text().await.unwrap();
    assert!(
        sse_text.contains("\"namespace\":\"mcp__muselink\""),
        "SSE missing restored namespace: {sse_text}"
    );
    assert!(
        sse_text.contains("\"name\":\"muselink_claim_task\""),
        "SSE missing restored name: {sse_text}"
    );

    let recorded = seen_bodies.lock().await;
    assert_eq!(recorded.len(), 2);
    for sent in recorded.iter() {
        assert_eq!(
            sent["tools"][0]["function"]["name"],
            "mcp__muselink__muselink_claim_task"
        );
        assert!(sent["tools"][0]["function"].get("defer_loading").is_none());
        assert_eq!(
            sent["messages"][0]["tool_calls"][0]["function"]["name"],
            "mcp__muselink__muselink_claim_task"
        );
    }

    h.abort();
    mock_h.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

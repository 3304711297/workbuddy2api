//! Axum HTTP router and `/v1/chat/completions`, `/v1/messages`, `/v1/responses` protocol handlers.

use crate::auth::CredentialManager;
use crate::middleware::{
    auth_error_response, body_limit_413_response, check_auth, local_host_only_middleware,
    origin_guard_middleware, parse_allowed_origins, request_body_limit_middleware,
    restriction_hold_middleware,
};
use crate::models::{ModelRegionScope, ModelRegistry};
use crate::pacer::RequestPacer;
use crate::rotator::{all_cooldown_response_parts, AccountRotator, RotatorError, SelectOutcome};
use crate::routes_api::{
    api_checkin_claim, api_checkin_claim_all, api_checkin_status, api_desensitize_check,
    api_rate_limit, api_snapshots, api_usage_summary, health, list_models,
};
use crate::storage::{now_epoch_secs_f64, truncate_text, LogLevel, SnapshotContext, StorageService};
use crate::stream_sink::StreamTransform;
use crate::upstream_collect::{execute_collected_completion, CollectedOutcome};
use crate::upstream_prep::{
    prepare_outbound_body, short_rid, KernelUpstreamConfig, ProtocolKind,
};
use crate::upstream_retry::UpstreamContext;
use crate::upstream_safe::spawn_safe_stream_upstream;
use crate::upstream_stream::{spawn_stream_upstream, StreamStart};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{HeaderMap, HeaderName, HeaderValue};
use axum::http::StatusCode;
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use wb2a_protocol::anthropic::req::translate_anthropic_request;
use wb2a_protocol::anthropic::resp::translate_openai_response_to_anthropic;
use wb2a_protocol::chat::resolve_chat_output_limit;
use wb2a_protocol::error::ProtocolError;
use wb2a_protocol::responses::projection::project_responses_chat_body;
use wb2a_protocol::responses::req::{
    responses_request_to_chat_with_store_and_ns, ResponseHistoryStore,
};
use wb2a_protocol::responses::resp::chat_response_to_responses_with_ns;

#[derive(Clone, Debug)]
pub struct KernelConfig {
    pub host: String,
    pub port: u16,
    pub api_key: Option<String>,
    pub model_list_mode: String,
    pub max_body_mb: f64,
    pub max_body_bytes: usize,
    pub rotate_mode: String,
    pub rotate_count: usize,
    pub allowed_origins_raw: String,
    pub upstream_override: Option<String>,
    pub ua_override: Option<String>,
    pub upstream: KernelUpstreamConfig,
}

impl Default for KernelConfig {
    fn default() -> Self {
        let mb = 16.0;
        Self {
            host: "127.0.0.1".to_owned(),
            port: 8787,
            api_key: None,
            model_list_mode: "all".to_owned(),
            max_body_mb: mb,
            max_body_bytes: (mb * 1024.0 * 1024.0) as usize,
            rotate_mode: "off".to_owned(),
            rotate_count: 1,
            allowed_origins_raw: String::new(),
            upstream_override: None,
            ua_override: None,
            upstream: KernelUpstreamConfig::default(),
        }
    }
}

pub struct AppState {
    pub config: KernelConfig,
    pub storage: Arc<StorageService>,
    pub cred: Arc<CredentialManager>,
    pub rotator: Arc<AccountRotator>,
    pub models: Arc<ModelRegistry>,
    pub pacer: Arc<RequestPacer>,
    pub ctx: Arc<UpstreamContext>,
    pub history_store: Arc<ResponseHistoryStore>,
    pub allowed_origins: HashSet<String>,
}

impl AppState {
    pub fn new(
        config: KernelConfig,
        http: reqwest::Client,
        storage: Arc<StorageService>,
        cred: Arc<CredentialManager>,
        rotator: Arc<AccountRotator>,
        models: Arc<ModelRegistry>,
        pacer: Arc<RequestPacer>,
    ) -> Arc<Self> {
        let mut upstream_cfg = config.upstream.clone();
        if config.upstream_override.is_some() {
            upstream_cfg.upstream_override = config.upstream_override.clone();
        }
        if config.ua_override.is_some() {
            upstream_cfg.ua_override = config.ua_override.clone();
        }
        let ctx = Arc::new(UpstreamContext {
            http,
            storage: Arc::clone(&storage),
            cred: Arc::clone(&cred),
            rotator: Arc::clone(&rotator),
            pacer: Arc::clone(&pacer),
            cfg: upstream_cfg,
        });
        let allowed_origins = parse_allowed_origins(&config.allowed_origins_raw);
        rotator.attach_model_registry(Arc::clone(&models));
        Arc::new(Self {
            config,
            storage,
            cred,
            rotator,
            models,
            pacer,
            ctx,
            history_store: Arc::new(ResponseHistoryStore::default()),
            allowed_origins,
        })
    }
}

pub fn has_any_credentials(cred: &CredentialManager) -> bool {
    cred.peek_active_session().is_ok() || !cred.list_all_accounts().is_empty()
}

fn no_credentials_503() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "detail": {
                "error": {
                    "message": "未找到登录凭据，请先在桌面端登录 CodeBuddy/WorkBuddy",
                    "type": "auth_error",
                }
            }
        })),
    )
        .into_response()
}

fn all_cooldown_response(protocol: &str, model_name: &str) -> Response {
    let (status_u16, headers, body) = all_cooldown_response_parts(protocol, model_name);
    let status = StatusCode::from_u16(status_u16).unwrap_or(StatusCode::TOO_MANY_REQUESTS);
    (status, headers, Json(body)).into_response()
}

fn attach_meta_headers(
    resp: &mut Response,
    uid: &str,
    requested_model: &str,
    actual_model: &str,
    fallback_reason: Option<&str>,
) {
    let hdrs = resp.headers_mut();
    if !uid.is_empty() {
        if let Ok(hv) = HeaderValue::from_str(uid) {
            hdrs.insert(HeaderName::from_static("x-workbuddy-active-account"), hv);
        }
    }
    if actual_model != requested_model {
        if let Ok(hv) = HeaderValue::from_str(actual_model) {
            hdrs.insert(HeaderName::from_static("x-actual-model"), hv);
        }
        if let Ok(hv) = HeaderValue::from_str(requested_model) {
            hdrs.insert(HeaderName::from_static("x-requested-model"), hv);
        }
        if let Ok(hv) = HeaderValue::from_str(fallback_reason.unwrap_or("11102 unauthorized")) {
            hdrs.insert(HeaderName::from_static("x-fallback-reason"), hv);
        }
    }
}

fn stream_start_to_response(start: StreamStart) -> Response {
    (StatusCode::OK, start.headers, start.body).into_response()
}

fn parse_json_object(body: &[u8], anthropic_shape: bool) -> Result<Value, Box<Response>> {
    let val: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("bad json: {e}");
            let payload = if anthropic_shape {
                json!({ "type": "error", "error": { "type": "invalid_request_error", "message": msg } })
            } else {
                json!({ "detail": { "error": { "message": msg, "type": "invalid_request_error" } } })
            };
            return Err(Box::new((StatusCode::BAD_REQUEST, Json(payload)).into_response()));
        }
    };
    if !val.is_object() {
        let msg = "request body must be a JSON object";
        let payload = if anthropic_shape {
            json!({ "type": "error", "error": { "type": "invalid_request_error", "message": msg } })
        } else {
            json!({ "detail": { "error": { "message": msg, "type": "invalid_request_error" } } })
        };
        return Err(Box::new((StatusCode::BAD_REQUEST, Json(payload)).into_response()));
    }
    Ok(val)
}

async fn select_for_request(
    state: &AppState,
    headers: &HeaderMap,
    model_name: &str,
    region_model: &str,
    protocol: &str,
) -> Result<(String, reqwest::header::HeaderMap, bool, ModelRegionScope), Box<Response>> {
    state
        .rotator
        .sync_config(&state.config.rotate_mode, state.config.rotate_count);
    if state.config.upstream_override.is_none()
        && !state.models.has_cached_regions()
        && state.rotator.has_mixed_regions()
    {
        state.models.warm_regions_if_needed().await;
    }
    let scope = state.models.model_region_scope(region_model);
    let req_acc = headers.get("x-workbuddy-account").and_then(|v| v.to_str().ok());
    let req_strat = headers.get("x-workbuddy-strategy").and_then(|v| v.to_str().ok());
    let (ov_uid, ov_strat) = state
        .rotator
        .resolve_header_overrides_with_scope(model_name, req_acc, req_strat, scope);

    match state
        .rotator
        .select_account_with_scope(model_name, ov_uid.as_deref(), ov_strat.as_deref(), scope)
        .await
    {
        Ok(SelectOutcome::Selected {
            uid,
            headers,
            probe_acquired,
        }) => Ok((uid, headers, probe_acquired, scope)),
        Ok(SelectOutcome::AllCooldownBusy) => Err(Box::new(all_cooldown_response(protocol, model_name))),
        Ok(SelectOutcome::PinnedUnavailable { realm, uid }) => {
            let msg = format!("strictly pinned account {uid} ({realm}) is unavailable");
            let body = if protocol == "anthropic" {
                json!({ "type": "error", "error": { "type": "api_error", "message": msg } })
            } else {
                json!({ "error": { "message": msg, "type": "api_error", "code": "pinned_account_unavailable" } })
            };
            Err(Box::new((StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()))
        }
        Ok(SelectOutcome::RestrictionHold { remain_secs }) => {
            let path = if protocol == "anthropic" {
                "/v1/messages"
            } else {
                "/v1/chat/completions"
            };
            Err(Box::new(crate::middleware::restriction_hold_response(
                path,
                remain_secs,
            )))
        }
        Err(RotatorError::NoCredentials(_)) => Err(Box::new(no_credentials_503())),
    }
}

pub async fn chat_completions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    raw_bytes: Bytes,
) -> Response {
    if !check_auth(&headers, state.config.api_key.as_deref()) {
        state.storage.record_auth_denied("/v1/chat/completions", "invalid_api_key");
        return auth_error_response(false).into_response();
    }
    if !has_any_credentials(&state.cred) {
        return no_credentials_503();
    }
    if raw_bytes.len() > state.config.max_body_bytes {
        return body_limit_413_response(
            "/v1/chat/completions",
            raw_bytes.len(),
            state.config.max_body_bytes,
            state.config.max_body_mb,
        );
    }

    let payload = match parse_json_object(&raw_bytes, false) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let snap_ctx = SnapshotContext {
        endpoint: "/v1/chat/completions".to_owned(),
        request_body: payload.clone(),
    };
    let messages_len = payload
        .get("messages")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if messages_len == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": { "error": { "message": "messages is required", "type": "invalid_request_error" } } })),
        )
            .into_response();
    }

    let client_wants_stream = payload.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let out_limit = match resolve_chat_output_limit(payload.as_object().expect("checked object")) {
        Ok(lim) => lim,
        Err(ProtocolError::Validation { param, message }) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": { "message": message, "type": "invalid_request_error", "param": param }
                })),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "message": e.to_string(), "type": "invalid_request_error" } })),
            )
                .into_response();
        }
    };

    let prep = prepare_outbound_body(
        &payload,
        None,
        payload.get("model").and_then(Value::as_str),
        out_limit,
        false,
        &state.ctx.cfg,
        &state.storage,
    )
    .await;

    let rid = short_rid();
    let fast_tag = if prep.is_fast_mode { " | ⚡fast_mode" } else { "" };
    let tool_tag = if prep.tool_names.is_empty() {
        String::new()
    } else {
        format!(" | tools={:?}", prep.tool_names)
    };
    state.storage.write_log(
        LogLevel::Info,
        &format!(
            "[{rid}] ▶ REQUEST {}{fast_tag} | stream={client_wants_stream} | msgs={messages_len}{tool_tag}",
            prep.model_name
        ),
    );
    state
        .storage
        .write_payload_log(&format!("[{rid}] ── REQUEST BODY (发往后端) ──\n{}", prep.body));

    let (uid, up_hdrs, probe_acquired, region_scope) =
        match select_for_request(&state, &headers, &prep.model_name, &prep.mapped_model, "openai")
            .await
        {
            Ok(v) => v,
            Err(r) => return *r,
        };

    let t0 = now_epoch_secs_f64();
    let need_tool_repair = client_wants_stream && prep.has_tools && state.ctx.cfg.repair_stream_tools;

    if client_wants_stream && need_tool_repair {
        let start = spawn_safe_stream_upstream(
            Arc::clone(&state.ctx),
            prep,
            uid,
            up_hdrs,
            probe_acquired,
            region_scope,
            snap_ctx,
            rid,
            t0,
        )
        .await;
        return stream_start_to_response(start);
    }

    if client_wants_stream {
        let start = spawn_stream_upstream(
            Arc::clone(&state.ctx),
            prep,
            uid,
            up_hdrs,
            probe_acquired,
            region_scope,
            snap_ctx,
            rid,
            t0,
            true,
            StreamTransform::OpenAiPassthrough,
        )
        .await;
        return stream_start_to_response(start);
    }

    match execute_collected_completion(
        &state.ctx,
        ProtocolKind::OpenAi,
        prep,
        uid,
        up_hdrs,
        probe_acquired,
        region_scope,
        &snap_ctx,
        &rid,
        t0,
    )
    .await
    {
        CollectedOutcome::Success {
            collected,
            uid,
            actual_model,
            requested_model,
            fallback_reason,
        } => {
            let mut resp = (StatusCode::OK, Json(collected)).into_response();
            attach_meta_headers(
                &mut resp,
                &uid,
                &requested_model,
                &actual_model,
                fallback_reason.as_deref(),
            );
            resp
        }
        CollectedOutcome::Error { status, body } => {
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            (code, Json(body)).into_response()
        }
    }
}

pub async fn anthropic_messages(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    raw_bytes: Bytes,
) -> Response {
    if !check_auth(&headers, state.config.api_key.as_deref()) {
        state.storage.record_auth_denied("/v1/messages", "invalid_api_key");
        return auth_error_response(true).into_response();
    }
    if !has_any_credentials(&state.cred) {
        return no_credentials_503();
    }
    if raw_bytes.len() > state.config.max_body_bytes {
        return body_limit_413_response(
            "/v1/messages",
            raw_bytes.len(),
            state.config.max_body_bytes,
            state.config.max_body_mb,
        );
    }

    let raw_body = match parse_json_object(&raw_bytes, true) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let snap_ctx = SnapshotContext {
        endpoint: "/v1/messages".to_owned(),
        request_body: raw_body.clone(),
    };
    let payload = match translate_anthropic_request(&raw_body) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "type": "error", "error": { "type": "invalid_request_error", "message": e.to_string() } })),
            )
                .into_response();
        }
    };

    let client_wants_stream = payload.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let prep = prepare_outbound_body(
        &payload,
        Some(&raw_body),
        payload.get("model").and_then(Value::as_str),
        None,
        true,
        &state.ctx.cfg,
        &state.storage,
    )
    .await;

    let rid = short_rid();
    let fast_tag = if prep.is_fast_mode { " | ⚡fast_mode" } else { "" };
    state.storage.write_log(
        LogLevel::Info,
        &format!(
            "[{rid}] ▶ ANTHROPIC /v1/messages {}{fast_tag} | stream={client_wants_stream}",
            prep.model_name
        ),
    );

    let (uid, up_hdrs, probe_acquired, region_scope) =
        match select_for_request(&state, &headers, &prep.model_name, &prep.mapped_model, "anthropic")
            .await
        {
            Ok(v) => v,
            Err(r) => return *r,
        };

    let t0 = now_epoch_secs_f64();
    if client_wants_stream {
        let client_model = raw_body
            .get("model")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| prep.model_name.clone());
        let start = spawn_stream_upstream(
            Arc::clone(&state.ctx),
            prep,
            uid,
            up_hdrs,
            probe_acquired,
            region_scope,
            snap_ctx,
            rid,
            t0,
            true,
            StreamTransform::Anthropic {
                client_model,
                input_tokens: 0,
            },
        )
        .await;
        return stream_start_to_response(start);
    }

    match execute_collected_completion(
        &state.ctx,
        ProtocolKind::Anthropic,
        prep,
        uid,
        up_hdrs,
        probe_acquired,
        region_scope,
        &snap_ctx,
        &rid,
        t0,
    )
    .await
    {
        CollectedOutcome::Success {
            collected,
            uid,
            actual_model,
            requested_model,
            fallback_reason,
        } => {
            let mut anthropic_resp = translate_openai_response_to_anthropic(&collected);
            if let Some(m) = raw_body.get("model").cloned() {
                if let Some(obj) = anthropic_resp.as_object_mut() {
                    obj.insert("model".into(), m);
                }
            }
            let mut resp = (StatusCode::OK, Json(anthropic_resp)).into_response();
            attach_meta_headers(
                &mut resp,
                &uid,
                &requested_model,
                &actual_model,
                fallback_reason.as_deref(),
            );
            resp
        }
        CollectedOutcome::Error { status, body } => {
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            (code, Json(body)).into_response()
        }
    }
}

pub async fn openai_responses(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    raw_bytes: Bytes,
) -> Response {
    if !check_auth(&headers, state.config.api_key.as_deref()) {
        state.storage.record_auth_denied("/v1/responses", "invalid_api_key");
        return auth_error_response(false).into_response();
    }
    if !has_any_credentials(&state.cred) {
        return no_credentials_503();
    }
    if raw_bytes.len() > state.config.max_body_bytes {
        return body_limit_413_response(
            "/v1/responses",
            raw_bytes.len(),
            state.config.max_body_bytes,
            state.config.max_body_mb,
        );
    }

    let raw_body = match parse_json_object(&raw_bytes, false) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let snap_ctx = SnapshotContext {
        endpoint: "/v1/responses".to_owned(),
        request_body: raw_body.clone(),
    };

    let (mut chat_payload, ns_map) =
        match responses_request_to_chat_with_store_and_ns(&raw_body, &state.history_store) {
        Ok(p) => p,
        Err(ProtocolError::PreviousResponseNotFound { response_id }) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "message": format!("Previous response with id '{response_id}' was not found in the local response store. Start a new response chain, or resend the full conversation/input with previous_response_id omitted."),
                        "type": "invalid_request_error",
                        "code": "previous_response_not_found",
                        "param": "previous_response_id",
                    }
                })),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "detail": { "error": { "message": format!("invalid responses request: {e}"), "type": "invalid_request_error" } }
                })),
            )
                .into_response();
        }
    };

    let hdr_opt = headers
        .get("x-optimize-context")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let body_opt = raw_body.get("optimize_context").and_then(Value::as_bool);
    let should_opt = body_opt.unwrap_or_else(|| hdr_opt || state.ctx.cfg.optimize_context);
    if should_opt {
        let (projected, stats) = project_responses_chat_body(&chat_payload);
        chat_payload = projected;
        if stats.aggressive {
            state.storage.write_log(
                LogLevel::Info,
                &format!(
                    "✂️ [Codex投影压缩] 原消息 {}条({}字) → 投影后 {}条({}字), 剥离模板 {}条",
                    stats.original_messages,
                    stats.original_message_chars,
                    stats.projected_messages,
                    stats.projected_message_chars,
                    stats.dropped_harness_messages
                ),
            );
        }
    }

    let client_wants_stream = raw_body.get("stream").and_then(Value::as_bool).unwrap_or(true);
    let prep = prepare_outbound_body(
        &chat_payload,
        None,
        raw_body.get("model").and_then(Value::as_str),
        None,
        false,
        &state.ctx.cfg,
        &state.storage,
    )
    .await;

    let rid = short_rid();
    state.storage.write_log(
        LogLevel::Info,
        &format!(
            "[{rid}] ▶ RESPONSES /v1/responses {} | stream={client_wants_stream}",
            prep.model_name
        ),
    );

    let (uid, up_hdrs, probe_acquired, region_scope) =
        match select_for_request(&state, &headers, &prep.model_name, &prep.mapped_model, "openai")
            .await
        {
            Ok(v) => v,
            Err(r) => return *r,
        };

    let t0 = now_epoch_secs_f64();
    let prompt_messages = prep
        .body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if client_wants_stream {
        let mapped_model = prep.mapped_model.clone();
        let start = spawn_stream_upstream(
            Arc::clone(&state.ctx),
            prep,
            uid,
            up_hdrs,
            probe_acquired,
            region_scope,
            snap_ctx,
            rid,
            t0,
            false,
            StreamTransform::Responses {
                mapped_model,
                prompt_messages,
                history_store: Arc::clone(&state.history_store),
                ns_map,
            },
        )
        .await;
        return stream_start_to_response(start);
    }

    match execute_collected_completion(
        &state.ctx,
        ProtocolKind::Responses,
        prep,
        uid,
        up_hdrs,
        probe_acquired,
        region_scope,
        &snap_ctx,
        &rid,
        t0,
    )
    .await
    {
        CollectedOutcome::Success {
            collected,
            uid,
            actual_model: _,
            requested_model,
            fallback_reason: _,
        } => {
            let responses_obj = chat_response_to_responses_with_ns(
                &collected,
                &requested_model,
                Utc::now().timestamp(),
                &ns_map,
            );
            if let Some(resp_id) = responses_obj.get("id").and_then(Value::as_str) {
                let mut hist = prompt_messages;
                if let Some(out_msg) = collected.pointer("/choices/0/message") {
                    if !out_msg.is_null() {
                        hist.push(out_msg.clone());
                    }
                }
                state.history_store.cache(resp_id, hist);
            }
            let _ = truncate_text("", 1);
            let mut resp = (StatusCode::OK, Json(responses_obj)).into_response();
            if !uid.is_empty() {
                if let Ok(hv) = HeaderValue::from_str(&uid) {
                    resp.headers_mut()
                        .insert(HeaderName::from_static("x-workbuddy-active-account"), hv);
                }
            }
            resp
        }
        CollectedOutcome::Error { status, body } => {
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            (code, Json(body)).into_response()
        }
    }
}

pub fn build_app_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/messages", post(anthropic_messages))
        .route("/v1/responses", post(openai_responses))
        .route("/api/desensitize_check", post(api_desensitize_check))
        .route("/api/rate_limit", get(api_rate_limit))
        .route("/api/snapshots", get(api_snapshots))
        .route("/api/usage_summary", get(api_usage_summary))
        .route("/api/checkin/status", get(api_checkin_status))
        .route("/api/checkin/claim", post(api_checkin_claim))
        .route("/api/checkin/claim_all", post(api_checkin_claim_all))
        .method_not_allowed_fallback(|| async {
            (StatusCode::METHOD_NOT_ALLOWED, Json(json!({ "detail": "Method Not Allowed" })))
        })
        .layer(DefaultBodyLimit::disable())
        .layer(from_fn_with_state(Arc::clone(&state), local_host_only_middleware))
        .layer(from_fn_with_state(Arc::clone(&state), request_body_limit_middleware))
        .layer(from_fn_with_state(Arc::clone(&state), restriction_hold_middleware))
        .layer(axum::middleware::from_fn(crate::middleware::request_id_middleware))
        .layer(from_fn_with_state(Arc::clone(&state), origin_guard_middleware))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotator::RateLimitStore;
    use crate::storage::KernelPaths;
    use crate::turing::TuringTokenProvider;
    use uuid::Uuid;

    #[tokio::test]
    async fn select_for_request_uses_mapped_model_region_scope_across_modes() {
        let dir = std::env::temp_dir().join(format!("wb2a_srv_reg_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let exp = chrono::Utc::now().timestamp_millis() + 86_400_000;
        std::fs::write(
            dir.join("accounts.json"),
            json!({
                "active_uid": "u_intl",
                "accounts": {
                    "u_cn": {
                        "auth": {"accessToken": "tok-cn", "domain": "www.codebuddy.cn", "expiresAt": exp},
                        "account": {"uid": "u_cn", "nickname": "CN"}
                    },
                    "u_intl": {
                        "auth": {"accessToken": "tok-intl", "realm": "global", "domain": "www.workbuddy.ai", "expiresAt": exp},
                        "account": {"uid": "u_intl", "nickname": "INTL"}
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
        let rotator = Arc::new(AccountRotator::new(
            Some(Arc::clone(&cred)),
            Some(Arc::clone(&stor)),
            Arc::new(RateLimitStore::new()),
            "off",
            1,
        ));
        let models = Arc::new(ModelRegistry::new(Arc::clone(&stor), Arc::clone(&cred)));
        models.set_regions_for_test(vec!["fast-model"], vec!["intl-only"], vec![]);
        let cfg = KernelConfig {
            upstream_override: Some("http://127.0.0.1:9".to_owned()),
            rotate_mode: "off".to_owned(),
            ..Default::default()
        };
        let state = AppState::new(
            cfg,
            reqwest::Client::new(),
            stor,
            cred,
            rotator,
            models,
            Arc::new(RequestPacer::new(4, 0.0, true)),
        );

        let mut hdrs = HeaderMap::new();
        hdrs.insert("x-workbuddy-account", HeaderValue::from_static("u_intl"));
        // Simulate fast_mode remapping "auto" -> "fast-model" (CN-only).
        let (uid, _, _, scope) = select_for_request(&state, &hdrs, "auto", "fast-model", "openai")
            .await
            .expect("mapped CN-only model must route to CN even when header asks for Intl");
        assert_eq!(uid, "u_cn");
        assert_eq!(scope, ModelRegionScope::CnOnly);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn auto_fast_mode_failover_preserves_region_scope_across_all_three_paths() {
        use axum::body::to_bytes;
        use parking_lot::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = std::env::temp_dir().join(format!("wb2a_srv_fo_reg_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let exp = chrono::Utc::now().timestamp_millis() + 86_400_000;
        let write_accounts = |active: &str| {
            std::fs::write(
                dir.join("accounts.json"),
                json!({
                    "active_uid": active,
                    "accounts": {
                        "u_cn1": {
                            "auth": {"accessToken": "tok-cn1", "domain": "www.codebuddy.cn", "expiresAt": exp},
                            "account": {"uid": "u_cn1", "nickname": "CN1"}
                        },
                        "u_cn2": {
                            "auth": {"accessToken": "tok-cn2", "domain": "www.codebuddy.cn", "expiresAt": exp},
                            "account": {"uid": "u_cn2", "nickname": "CN2"}
                        },
                        "u_intl1": {
                            "auth": {"accessToken": "tok-intl1", "realm": "global", "domain": "www.workbuddy.ai", "expiresAt": exp},
                            "account": {"uid": "u_intl1", "nickname": "INTL1"}
                        }
                    }
                })
                .to_string(),
            )
            .unwrap();
        };
        write_accounts("u_cn1");

        // Mode 0: 429 then 401 (collected completion)
        // Mode 1: 429 then empty 200 stream (normal SSE passthrough)
        // Mode 2: 401 on IntlOnly safe stream
        let scenario = Arc::new(AtomicUsize::new(0));
        let seen_auths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen_auths);
        let scen_srv = Arc::clone(&scenario);
        let mock_app = Router::new().route(
            "/v2/chat/completions",
            post(move |headers: axum::http::HeaderMap| {
                let seen_srv = Arc::clone(&seen_srv);
                let scen_srv = Arc::clone(&scen_srv);
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let mode = scen_srv.load(Ordering::SeqCst);
                    seen_srv.lock().push(auth.clone());
                    match mode {
                        0 => {
                            if auth == "Bearer tok-cn1" {
                                (
                                    StatusCode::TOO_MANY_REQUESTS,
                                    Json(json!({"code": 14003, "msg": "busy"})),
                                )
                                    .into_response()
                            } else {
                                (
                                    StatusCode::UNAUTHORIZED,
                                    Json(json!({"code": 401, "msg": "unauthorized"})),
                                )
                                    .into_response()
                            }
                        }
                        1 => {
                            if auth == "Bearer tok-cn1" {
                                (
                                    StatusCode::TOO_MANY_REQUESTS,
                                    Json(json!({"code": 14003, "msg": "busy"})),
                                )
                                    .into_response()
                            } else {
                                (
                                    StatusCode::OK,
                                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                                    "",
                                )
                                    .into_response()
                            }
                        }
                        _ => (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"code": 401, "msg": "unauthorized"})),
                        )
                            .into_response(),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = Arc::new(CredentialManager::new(Arc::clone(&stor), turing, None));
        let rotator = Arc::new(AccountRotator::new(
            Some(Arc::clone(&cred)),
            Some(Arc::clone(&stor)),
            Arc::new(RateLimitStore::new()),
            "failover",
            1,
        ));
        let models = Arc::new(ModelRegistry::new(Arc::clone(&stor), Arc::clone(&cred)));
        let cfg = KernelConfig {
            upstream_override: Some(format!("http://{addr}")),
            rotate_mode: "failover".to_owned(),
            upstream: KernelUpstreamConfig {
                upstream_override: Some(format!("http://{addr}")),
                failover_jitter: false,
                repair_stream_tools: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let state = AppState::new(
            cfg,
            crate::upstream_prep::build_streaming_http_client(10.0),
            stor,
            Arc::clone(&cred),
            Arc::clone(&rotator),
            Arc::clone(&models),
            Arc::new(RequestPacer::new(4, 0.0, true)),
        );

        let fast_payload = json!({
            "model": "auto",
            "fast_mode": true,
            "messages": [{"role": "user", "content": "hi"}]
        });
        async fn make_prep(
            state: &AppState,
            fast_payload: &Value,
            stream: bool,
            with_tools: bool,
        ) -> crate::upstream_prep::PreparedRequest {
            let mut body = fast_payload.clone();
            if stream {
                body["stream"] = json!(true);
            }
            if with_tools {
                body["tools"] = json!([{
                    "type": "function",
                    "function": {"name": "ping", "parameters": {"type": "object", "properties": {}}}
                }]);
            }
            let prep = prepare_outbound_body(
                &body,
                None,
                Some("auto"),
                None,
                false,
                &state.ctx.cfg,
                &state.storage,
            )
            .await;
            assert_eq!(prep.model_name, "auto");
            assert_eq!(prep.mapped_model, "fast-model");
            prep
        }

        // Path 1: non-stream execute_collected_completion (fast-model = CnOnly)
        models.set_regions_for_test(vec!["fast-model"], vec![], vec![]);
        scenario.store(0, Ordering::SeqCst);
        seen_auths.lock().clear();
        let prep1 = make_prep(&state, &fast_payload, false, false).await;
        let (uid1, hdr1, pr1, sc1) =
            select_for_request(&state, &HeaderMap::new(), &prep1.model_name, &prep1.mapped_model, "openai")
                .await
                .unwrap();
        assert_eq!(sc1, ModelRegionScope::CnOnly);
        let snap = SnapshotContext {
            endpoint: "/v1/chat/completions".to_owned(),
            request_body: fast_payload.clone(),
        };
        let _ = execute_collected_completion(
            &state.ctx,
            ProtocolKind::OpenAi,
            prep1,
            uid1,
            hdr1,
            pr1,
            sc1,
            &snap,
            "r1",
            now_epoch_secs_f64(),
        )
        .await;
        let hits1 = seen_auths.lock().clone();
        assert!(hits1.contains(&"Bearer tok-cn1".to_owned()) && hits1.contains(&"Bearer tok-cn2".to_owned()), "expected CN failover, got {hits1:?}");
        assert!(!hits1.contains(&"Bearer tok-intl1".to_owned()), "collected completion leaked auto+fast_mode to Intl: {hits1:?}");

        // Path 2: normal SSE stream spawn_stream_upstream (429 -> u_cn2 -> empty stream; fast-model = CnOnly)
        rotator.store().clear_account_cooldown("u_cn1", "auto", None);
        rotator.store().clear_account_cooldown("u_cn2", "auto", None);
        write_accounts("u_cn1");
        scenario.store(1, Ordering::SeqCst);
        seen_auths.lock().clear();
        let prep2 = make_prep(&state, &fast_payload, true, false).await;
        let (uid2, hdr2, pr2, sc2) =
            select_for_request(&state, &HeaderMap::new(), &prep2.model_name, &prep2.mapped_model, "openai")
                .await
                .unwrap();
        assert_eq!(sc2, ModelRegionScope::CnOnly);
        let start2 = spawn_stream_upstream(
            Arc::clone(&state.ctx),
            prep2,
            uid2,
            hdr2,
            pr2,
            sc2,
            snap.clone(),
            "r2".to_owned(),
            now_epoch_secs_f64(),
            true,
            StreamTransform::OpenAiPassthrough,
        )
        .await;
        let _ = to_bytes(start2.body, 64 * 1024).await.unwrap();
        let hits2 = seen_auths.lock().clone();
        assert!(hits2.contains(&"Bearer tok-cn1".to_owned()) && hits2.contains(&"Bearer tok-cn2".to_owned()), "expected CN SSE failover, got {hits2:?}");
        assert!(!hits2.contains(&"Bearer tok-intl1".to_owned()), "SSE stream leaked auto+fast_mode to Intl: {hits2:?}");

        // Path 3: safe tool-repair stream spawn_safe_stream_upstream (fast-model = IntlOnly; 401 must not leak to CN)
        rotator.store().clear_account_cooldown("u_cn1", "auto", None);
        rotator.store().clear_account_cooldown("u_cn2", "auto", None);
        rotator.store().clear_account_cooldown("u_intl1", "auto", None);
        write_accounts("u_intl1");
        let models_intl = Arc::new(ModelRegistry::new(Arc::clone(&state.storage), Arc::clone(&cred)));
        models_intl.set_regions_for_test(vec![], vec!["fast-model"], vec![]);
        let rotator_intl = Arc::new(
            AccountRotator::new(
                Some(Arc::clone(&cred)),
                Some(Arc::clone(&state.storage)),
                Arc::new(RateLimitStore::new()),
                "failover",
                1,
            )
            .with_model_registry(Arc::clone(&models_intl)),
        );
        let state_intl = AppState::new(
            state.config.clone(),
            crate::upstream_prep::build_streaming_http_client(10.0),
            Arc::clone(&state.storage),
            Arc::clone(&cred),
            rotator_intl,
            models_intl,
            Arc::new(RequestPacer::new(4, 0.0, true)),
        );
        scenario.store(2, Ordering::SeqCst);
        seen_auths.lock().clear();
        let prep3 = make_prep(&state, &fast_payload, true, true).await;
        let (uid3, hdr3, pr3, sc3) = select_for_request(
            &state_intl,
            &HeaderMap::new(),
            &prep3.model_name,
            &prep3.mapped_model,
            "openai",
        )
        .await
        .unwrap();
        assert_eq!(uid3, "u_intl1");
        assert_eq!(sc3, ModelRegionScope::IntlOnly);
        let start3 = spawn_safe_stream_upstream(
            Arc::clone(&state_intl.ctx),
            prep3,
            uid3,
            hdr3,
            pr3,
            sc3,
            snap,
            "r3".to_owned(),
            now_epoch_secs_f64(),
        )
        .await;
        let _ = to_bytes(start3.body, 64 * 1024).await.unwrap();
        let hits3 = seen_auths.lock().clone();
        assert_eq!(hits3, vec!["Bearer tok-intl1".to_owned()], "safe stream leaked IntlOnly auto+fast_mode to CN: {hits3:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

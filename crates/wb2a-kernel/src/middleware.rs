//! HTTP security middlewares and constant-time API key authentication.

use crate::storage::LogLevel;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{HeaderMap, HeaderName, HeaderValue, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::Arc;
use subtle::ConstantTimeEq;

const RESTRICTION_HOLD_PATHS: [&str; 3] =
    ["/v1/chat/completions", "/v1/messages", "/v1/responses"];
const BODY_LIMIT_PATHS: [&str; 4] = [
    "/v1/chat/completions",
    "/v1/messages",
    "/v1/responses",
    "/api/desensitize_check",
];
const TAURI_ORIGIN_HOST: &str = "tauri.localhost";

pub fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if matches!(h.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return true;
    }
    h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub fn extract_hostname(host_header: &str) -> String {
    let h = host_header.trim().to_ascii_lowercase();
    if h.starts_with('[') {
        if let Some(end) = h.find(']') {
            return h[1..end].to_owned();
        }
        return h;
    }
    if h.matches(':').count() == 1 {
        return h.split(':').next().unwrap_or("").to_owned();
    }
    h
}

pub fn parse_allowed_origins(raw: &str) -> HashSet<String> {
    raw.split(',')
        .map(|s| s.trim().to_ascii_lowercase().trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn is_allowed_origin(origin: &str, extra_allowed: &HashSet<String>) -> bool {
    let trimmed = origin.trim();
    if trimmed.is_empty()
        || trimmed.len() > 2048
        || !trimmed.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
        return false;
    }
    let normalized = trimmed.to_ascii_lowercase();
    if extra_allowed.contains(normalized.trim_end_matches('/')) {
        return true;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    // Check raw authority for '@' edge cases
    if let Some(after_scheme) = trimmed.split_once("://").map(|(_, rest)| rest) {
        let authority = after_scheme.split('/').next().unwrap_or("");
        if authority.contains('@') {
            return false;
        }
    }
    if !matches!(parsed.path(), "" | "/") || parsed.query().is_some() || parsed.fragment().is_some() {
        return false;
    }
    let Some(raw_host) = parsed.host_str() else {
        return false;
    };
    let host = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host)
        .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    match parsed.scheme() {
        "http" | "https" => is_loopback_host(&host) || host == TAURI_ORIGIN_HOST,
        "tauri" => host == "localhost",
        // Trust model: default listener is loopback-only and extensions still require explicit
        // host permissions to call 127.0.0.1. Any extension ID is currently accepted to preserve
        // existing browser-extension workflows; set `api_key` if stricter isolation is required.
        "chrome-extension" => true,
        _ => false,
    }
}

fn json_status_response(status: StatusCode, payload: &Value, extra_headers: &[(&'static str, String)]) -> Response {
    let mut resp = (status, axum::Json(payload.clone())).into_response();
    for (k, v) in extra_headers {
        if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            resp.headers_mut().insert(hn, hv);
        }
    }
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    resp
}

fn format_mb_g(v: f64) -> String {
    if v.fract() == 0.0 && v >= 0.0 && v <= (u64::MAX as f64) {
        format!("{}", v as u64)
    } else {
        format!("{v}")
    }
}

pub fn body_limit_413_response(path: &str, size: usize, max_bytes: usize, max_mb: f64) -> Response {
    let mb_disp = format_mb_g(max_mb);
    let message = format!(
        "request body size ({size} bytes) exceeds limit of {max_bytes} bytes ({mb_disp} MB)"
    );
    let payload = if path == "/v1/messages" {
        json!({
            "type": "error",
            "error": { "type": "invalid_request_error", "message": message },
        })
    } else {
        json!({
            "error": {
                "message": message,
                "type": "invalid_request_error",
                "code": "request_body_too_large",
            }
        })
    };
    json_status_response(StatusCode::PAYLOAD_TOO_LARGE, &payload, &[])
}

pub async fn origin_guard_middleware(
    State(state): State<Arc<crate::server::AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    if !is_loopback_host(&state.config.host) {
        return next.run(req).await;
    }
    for val in req.headers().get_all("origin") {
        let origin = String::from_utf8_lossy(val.as_bytes()).into_owned();
        if !is_allowed_origin(&origin, &state.allowed_origins) {
            let shown: String = if origin.chars().count() > 100 {
                format!("{}...", origin.chars().take(100).collect::<String>())
            } else {
                origin.clone()
            };
            state.storage.write_log(
                LogLevel::Info,
                &format!("拒绝跨站请求: {} {} Origin={:?}", req.method(), req.uri().path(), shown),
            );
            let payload = json!({
                "error": {
                    "message": format!("forbidden origin: {shown}"),
                    "type": "invalid_origin",
                    "hint": "cross-site browser requests are blocked; list trusted origins in WORKBUDDY2API_ALLOWED_ORIGINS (comma-separated)",
                }
            });
            return json_status_response(StatusCode::FORBIDDEN, &payload, &[]);
        }
    }
    next.run(req).await
}

pub fn restriction_hold_response(path: &str, remain_secs: f64) -> Response {
    let secs = (remain_secs + 0.999) as u64;
    let message = format!(
        "upstream restricted several accounts recently (code 11140); dispatch paused for {secs}s to avoid further bans — do not rotate accounts or retry in a loop"
    );
    let payload = if path == "/v1/messages" {
        json!({ "type": "error", "error": { "type": "api_error", "message": message } })
    } else {
        json!({
            "error": {
                "message": message,
                "type": "api_error",
                "code": "account_restricted_hold",
            }
        })
    };
    json_status_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &payload,
        &[
            ("retry-after", secs.to_string()),
            ("x-workbuddy-restriction-hold", "1".to_owned()),
        ],
    )
}

pub fn waf_ip_blocked_response(path: &str, remain_secs: f64) -> Response {
    let secs = (remain_secs + 0.999) as u64;
    let message = format!(
        "upstream edge WAF blocked multiple accounts from this IP; dispatch paused for {secs}s — do not rotate accounts or retry in a loop"
    );
    let payload = if path == "/v1/messages" {
        json!({ "type": "error", "error": { "type": "api_error", "message": message } })
    } else {
        json!({
            "error": {
                "message": message,
                "type": "api_error",
                "code": "waf_ip_blocked",
            }
        })
    };
    json_status_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &payload,
        &[
            ("retry-after", secs.to_string()),
            ("x-workbuddy-waf-hold", "1".to_owned()),
        ],
    )
}

pub async fn request_id_middleware(req: Request<Body>, next: Next) -> Response {
    let is_v1 = req.uri().path().starts_with("/v1/");
    let mut resp = next.run(req).await;
    if is_v1 && !resp.headers().contains_key("x-request-id") {
        let rid = uuid::Uuid::new_v4().simple().to_string();
        if let Ok(hv) = HeaderValue::from_str(&rid) {
            resp.headers_mut()
                .insert(HeaderName::from_static("x-request-id"), hv);
        }
    }
    resp
}

pub fn daily_quota_exhausted_response(path: &str, remain_secs: u64) -> Response {
    let secs = remain_secs.max(1);
    let message = format!(
        "daily token quota limit reached; dispatch paused until local midnight ({secs}s remaining)"
    );
    let payload = if path == "/v1/messages" {
        json!({ "type": "error", "error": { "type": "rate_limit_error", "message": message } })
    } else {
        json!({
            "error": {
                "message": message,
                "type": "rate_limit_error",
                "code": "daily_quota_exhausted",
            }
        })
    };
    json_status_response(
        StatusCode::TOO_MANY_REQUESTS,
        &payload,
        &[("retry-after", secs.to_string())],
    )
}

fn secs_until_local_midnight() -> u64 {
    use chrono::{Duration as ChronoDuration, Local, TimeZone};
    let now = Local::now();
    let tomorrow = now.date_naive() + ChronoDuration::days(1);
    let midnight = tomorrow
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| Local.from_local_datetime(&dt).earliest());
    midnight
        .map(|ldt| (ldt - now).num_seconds().max(1) as u64)
        .unwrap_or(3600)
}

pub async fn restriction_hold_middleware(
    State(state): State<Arc<crate::server::AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path();
    if !RESTRICTION_HOLD_PATHS.contains(&path) {
        return next.run(req).await;
    }
    let waf_remain = state.rotator.store().waf_hold_remaining();
    if waf_remain > 0.0 {
        return waf_ip_blocked_response(path, waf_remain);
    }
    let limit = state
        .storage
        .load_app_settings(false)
        .get("daily_token_limit")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if limit > 0 && state.storage.today_tokens_used() >= limit {
        return daily_quota_exhausted_response(path, secs_until_local_midnight());
    }
    let remain = state.rotator.store().restriction_hold_remaining();
    if remain <= 0.0 {
        return next.run(req).await;
    }
    restriction_hold_response(path, remain)
}

pub async fn request_body_limit_middleware(
    State(state): State<Arc<crate::server::AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    if (method != Method::POST && method != Method::PUT) || !BODY_LIMIT_PATHS.contains(&path.as_str()) {
        return next.run(req).await;
    }
    let max_bytes = state.config.max_body_bytes;
    let max_mb = state.config.max_body_mb;

    if let Some(cl) = req.headers().get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()) {
        if let Ok(declared) = cl.trim().parse::<usize>() {
            if declared > max_bytes {
                // Briefly drain incoming bytes (bounded by time + cap) so clients writing the
                // declared payload over loopback read our 413 instead of hitting TCP RST (10054).
                let (_parts, body) = req.into_parts();
                let mut stream = body.into_data_stream();
                let drain_cap = (max_bytes.saturating_mul(2)).clamp(1024 * 1024, 32 * 1024 * 1024);
                let _ = tokio::time::timeout(std::time::Duration::from_millis(100), async {
                    let mut drained = 0usize;
                    while let Some(Ok(chunk)) = stream.next().await {
                        drained = drained.saturating_add(chunk.len());
                        if drained >= drain_cap {
                            break;
                        }
                    }
                })
                .await;
                let mut resp = body_limit_413_response(&path, declared, max_bytes, max_mb);
                resp.headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
                return resp;
            }
        }
    }

    let (parts, body) = req.into_parts();
    let mut stream = body.into_data_stream();
    let mut buf = Vec::<u8>::new();
    while let Some(chunk_res) = stream.next().await {
        let Ok(chunk) = chunk_res else {
            return body_limit_413_response(&path, buf.len(), max_bytes, max_mb);
        };
        buf.extend_from_slice(&chunk);
        if buf.len() > max_bytes {
            let mut resp = body_limit_413_response(&path, buf.len(), max_bytes, max_mb);
            resp.headers_mut()
                .insert(CONNECTION, HeaderValue::from_static("close"));
            return resp;
        }
    }

    let rebuilt = Request::from_parts(parts, Body::from(Bytes::from(buf)));
    next.run(rebuilt).await
}

pub async fn local_host_only_middleware(
    State(state): State<Arc<crate::server::AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    if !is_loopback_host(&state.config.host) {
        return next.run(req).await;
    }
    let host_header = req
        .headers()
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !is_loopback_host(&extract_hostname(host_header)) {
        let payload = json!({
            "error": {
                "message": format!("forbidden host: {host_header}"),
                "type": "invalid_host",
            }
        });
        return json_status_response(StatusCode::FORBIDDEN, &payload, &[]);
    }
    next.run(req).await
}

pub fn check_auth(headers: &HeaderMap, expected_key: Option<&str>) -> bool {
    let Some(key) = expected_key.filter(|s| !s.is_empty()) else {
        return true;
    };
    let mut token: &[u8] = &[];
    if let Some(auth_val) = headers.get("authorization") {
        let bytes = auth_val.as_bytes();
        if bytes.get(..7).is_some_and(|p| p.eq_ignore_ascii_case(b"bearer ")) {
            if let Some(rest) = bytes.get(7..).and_then(|r| std::str::from_utf8(r).ok()) {
                token = rest.trim().as_bytes();
            }
        }
    }
    if token.is_empty() {
        if let Some(xkey) = headers.get("x-api-key") {
            token = xkey.as_bytes();
        }
    }
    bool::from(token.ct_eq(key.as_bytes()))
}

pub fn auth_error_response(anthropic_shape: bool) -> (StatusCode, axum::Json<Value>) {
    if anthropic_shape {
        (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({
                "type": "error",
                "error": { "type": "authentication_error", "message": "invalid api key" }
            })),
        )
    } else {
        (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({
                "detail": { "error": { "message": "invalid api key", "type": "auth_error" } }
            })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_auth_handles_non_utf8_headers_without_panicking() {
        let mut h_split = HeaderMap::new();
        h_split.insert(
            "authorization",
            HeaderValue::from_bytes(b"aaaaa\xffb").unwrap(),
        );
        assert!(!check_auth(&h_split, Some("secret-k")));

        let mut h_bad_bearer = HeaderMap::new();
        h_bad_bearer.insert(
            "authorization",
            HeaderValue::from_bytes(b"Bearer \xff\xfe").unwrap(),
        );
        assert!(!check_auth(&h_bad_bearer, Some("secret-k")));

        let mut h_bad_xkey = HeaderMap::new();
        h_bad_xkey.insert("x-api-key", HeaderValue::from_bytes(b"\xff\xfe").unwrap());
        assert!(!check_auth(&h_bad_xkey, Some("secret-k")));

        let mut h_ok = HeaderMap::new();
        h_ok.insert("authorization", HeaderValue::from_static("bEaReR  secret-k "));
        assert!(check_auth(&h_ok, Some("secret-k")));
    }

    #[test]
    fn origin_guard_enforces_exact_origin_shape_and_documents_extension_model() {
        let extra = parse_allowed_origins("https://trusted.example");
        assert!(is_allowed_origin("http://127.0.0.1:8787", &extra));
        assert!(is_allowed_origin("http://tauri.localhost", &extra));
        assert!(is_allowed_origin("tauri://localhost", &extra));
        assert!(is_allowed_origin("https://trusted.example", &extra));
        assert!(is_allowed_origin("chrome-extension://abcdefghijklmnopabcdefghijklmnop", &extra));

        // 严格拒绝伪造主机名、userinfo、路径/查询串、null 与空扩展 ID
        assert!(!is_allowed_origin("null", &extra));
        assert!(!is_allowed_origin("https://evil.com", &extra));
        assert!(!is_allowed_origin("http://localhost.evil.com", &extra));
        assert!(!is_allowed_origin("http://localhost@evil.com", &extra));
        assert!(!is_allowed_origin("chrome-extension://", &extra));
        assert!(!is_allowed_origin("chrome-extension://abcdef/popup.html", &extra));
        assert!(!is_allowed_origin("chrome-extension://abcdef?x=1", &extra));
    }

    #[tokio::test]
    async fn request_id_middleware_sets_32_hex_on_v1_and_waf_response_sets_503() {
        use axum::{routing::get, Router};
        use tower::ServiceExt;

        let app = Router::new()
            .route("/v1/ping", get(|| async { "ok" }))
            .route("/health", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(request_id_middleware));

        let r1 = app
            .clone()
            .oneshot(Request::builder().uri("/v1/ping").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let rid = r1.headers().get("x-request-id").unwrap().to_str().unwrap();
        assert_eq!(rid.len(), 32);
        assert!(rid.chars().all(|c| c.is_ascii_hexdigit()));

        let r2 = app
            .oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(r2.headers().get("x-request-id").is_none());

        let waf = waf_ip_blocked_response("/v1/chat/completions", 42.1);
        assert_eq!(waf.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(waf.headers().get("x-workbuddy-waf-hold").unwrap(), "1");
        assert_eq!(waf.headers().get("retry-after").unwrap(), "43");

        let dq = daily_quota_exhausted_response("/v1/chat/completions", 120);
        assert_eq!(dq.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(dq.headers().get("retry-after").unwrap(), "120");
    }
}

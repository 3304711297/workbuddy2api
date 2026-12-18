//! Manual daily check-in endpoints (`GET /api/checkin/status`, `POST /api/checkin/claim`).

use crate::auth::CredentialManager;
use crate::storage::{truncate_text, LogLevel, StorageService};
use chrono::{Duration as ChronoDuration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use reqwest::header::HeaderMap;
use serde_json::{json, Value};
use std::time::Duration;
use wb2a_types::accounts::{is_intl_domain, UPSTREAM_BASE_CN, UPSTREAM_BASE_INTL};

pub const CHECKIN_STATUS_PATH: &str = "/v2/billing/meter/checkin-activity-status";
pub const CHECKIN_CLAIM_PATH: &str = "/v2/billing/meter/daily-checkin";

pub fn checkin_code_status(code: i64) -> &'static str {
    match code {
        1001 | 10001 => "already_claimed",
        1002 => "not_eligible",
        1003 => "event_ended",
        _ => "unknown",
    }
}

/// Only treat check-in activity as ended when `active === false` AND `end_time` parses as a past CST instant.
pub fn is_checkin_activity_closed(st: &Value, now_cst_utc_secs: Option<i64>) -> bool {
    let Some(obj) = st.as_object() else {
        return false;
    };
    if obj.get("active") != Some(&Value::Bool(false)) {
        return false;
    }
    let end_raw = obj
        .get("end_time")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if end_raw.is_empty() {
        return false;
    }

    let now_utc = now_cst_utc_secs.unwrap_or_else(|| Utc::now().timestamp());
    let cst_offset_secs = 8 * 3600;

    if let Ok(ndt) = NaiveDateTime::parse_from_str(end_raw, "%Y-%m-%d %H:%M:%S") {
        let end_utc = ndt.and_utc().timestamp() - cst_offset_secs;
        return now_utc > end_utc;
    }
    if let Ok(nd) = NaiveDate::parse_from_str(end_raw, "%Y-%m-%d") {
        if let Some(start) = nd.and_hms_opt(0, 0, 0) {
            let end_cst = start + ChronoDuration::days(1) - ChronoDuration::seconds(1);
            let end_utc = Utc.from_utc_datetime(&end_cst).timestamp() - cst_offset_secs;
            return now_utc > end_utc;
        }
    }
    false
}

#[derive(Debug)]
enum CheckinError {
    Auth(String),
    Other(String),
}

impl CheckinError {
    fn message(&self) -> &str {
        match self {
            Self::Auth(s) | Self::Other(s) => s,
        }
    }

    fn is_auth(&self) -> bool {
        matches!(self, Self::Auth(_))
    }
}

fn checkin_target_url(path: &str, headers: &HeaderMap, base_override: Option<&str>) -> String {
    if let Some(b) = base_override {
        return format!("{}{}", b.trim_end_matches('/'), path);
    }
    let domain = headers
        .get("x-domain")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let base = if is_intl_domain(domain) {
        UPSTREAM_BASE_INTL
    } else {
        UPSTREAM_BASE_CN
    };
    format!("{base}{path}")
}

async fn checkin_post(
    client: &reqwest::Client,
    url: &str,
    headers: HeaderMap,
) -> Result<Value, CheckinError> {
    let resp = client
        .post(url)
        .timeout(Duration::from_secs(15))
        .headers(headers)
        .json(&json!({}))
        .send()
        .await
        .map_err(|e| CheckinError::Other(e.to_string()))?;

    let status = resp.status().as_u16();
    let text = resp
        .text()
        .await
        .map_err(|e| CheckinError::Other(e.to_string()))?;

    if status == 200 {
        return serde_json::from_str::<Value>(&text)
            .map_err(|e| CheckinError::Other(format!("签到响应非 JSON: {e}")));
    }

    let detail = if let Ok(Value::Object(err_obj)) = serde_json::from_str::<Value>(&text) {
        if let Some(code) = err_obj.get("code").and_then(Value::as_i64) {
            if matches!(code, 1001 | 10001 | 1002 | 1003) {
                return Ok(Value::Object(err_obj));
            }
        }
        let msg = err_obj
            .get("msg")
            .or_else(|| err_obj.get("message"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if msg.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {msg}")
        }
    } else {
        let trimmed = text.trim();
        if trimmed.to_ascii_lowercase().contains("<html") || trimmed.is_empty() {
            format!("HTTP {status}")
        } else {
            let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("HTTP {status}: {}", truncate_text(&collapsed, 120))
        }
    };

    if status == 401 {
        Err(CheckinError::Auth(detail))
    } else {
        Err(CheckinError::Other(detail))
    }
}

async fn checkin_post_with_retry(
    client: &reqwest::Client,
    cred: &CredentialManager,
    path: &str,
    base_override: Option<&str>,
) -> Result<Value, CheckinError> {
    let headers = cred.get_headers().await.map_err(CheckinError::Other)?;
    let url = checkin_target_url(path, &headers, base_override);
    match checkin_post(client, &url, headers).await {
        Ok(v) => Ok(v),
        Err(CheckinError::Other(e)) => Err(CheckinError::Other(e)),
        Err(CheckinError::Auth(first_err)) => {
            if !cred.has_active_refresh_token() {
                return Err(CheckinError::Auth(format!(
                    "账号授权已失效或被吊销（上游返回 {first_err}），请刷新 Token 或重新网页授权登录"
                )));
            }
            let new_headers = match cred.force_refresh_active().await {
                Ok(h) => h,
                Err(ref_err) => {
                    return Err(CheckinError::Auth(format!(
                        "账号登录态已失效，自动刷新失败（{ref_err}），请重新网页授权登录"
                    )));
                }
            };
            let retry_url = checkin_target_url(path, &new_headers, base_override);
            match checkin_post(client, &retry_url, new_headers).await {
                Ok(v) => Ok(v),
                Err(CheckinError::Auth(retry_err)) => Err(CheckinError::Auth(format!(
                    "账号登录态已失效或被吊销（{retry_err}），请重新网页授权登录"
                ))),
                Err(CheckinError::Other(other_err)) => Err(CheckinError::Other(other_err)),
            }
        }
    }
}

fn val_or_zero(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => json!(0),
        Some(Value::Number(n)) if n.as_i64() == Some(0) => json!(0),
        Some(other) => other.clone(),
    }
}

/// Execute `GET /api/checkin/status` and return `(http_status, json_body)`.
pub async fn get_checkin_status(
    client: &reqwest::Client,
    cred: Option<&CredentialManager>,
    storage: &StorageService,
    base_override: Option<&str>,
) -> (u16, Value) {
    let Some(c) = cred else {
        let msg = "未找到登录凭据（请先在桌面端登录）";
        storage.write_log(LogLevel::Info, &format!("✗ 签到状态查询失败: {msg}"));
        return (503, json!({ "ok": false, "error": msg, "auth_invalid": false }));
    };

    let body = match checkin_post_with_retry(client, c, CHECKIN_STATUS_PATH, base_override).await {
        Ok(b) => b,
        Err(e) => {
            let msg = e.message();
            storage.write_log(LogLevel::Info, &format!("✗ 签到状态查询失败: {msg}"));
            return (
                503,
                json!({ "ok": false, "error": msg, "auth_invalid": e.is_auth() }),
            );
        }
    };

    let code = body.get("code").and_then(Value::as_i64);
    if code.is_some_and(|c| c != 0) || (body.get("code").is_some_and(|v| !v.is_null() && v.as_i64().is_none())) {
        let err = body
            .get("msg")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .cloned()
            .unwrap_or(body);
        return (200, json!({ "ok": false, "error": err }));
    }

    let data = body
        .get("data")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!({}));
    (200, json!({ "ok": true, "data": data }))
}

/// Execute `POST /api/checkin/claim` and return `(http_status, json_body)`.
pub async fn claim_checkin(
    client: &reqwest::Client,
    cred: Option<&CredentialManager>,
    storage: &StorageService,
    base_override: Option<&str>,
) -> (u16, Value) {
    let Some(c) = cred else {
        let msg = "未找到登录凭据（请先在桌面端登录）";
        storage.write_log(LogLevel::Info, &format!("✗ 每日签到失败: {msg}"));
        return (503, json!({ "ok": false, "error": msg, "auth_invalid": false }));
    };

    let st_body = match checkin_post_with_retry(client, c, CHECKIN_STATUS_PATH, base_override).await {
        Ok(b) => b,
        Err(e) => {
            let msg = e.message();
            storage.write_log(LogLevel::Info, &format!("✗ 每日签到失败: {msg}"));
            return (
                503,
                json!({ "ok": false, "error": msg, "auth_invalid": e.is_auth() }),
            );
        }
    };

    let st_code_ok = st_body.get("code").is_none_or(|v| v.is_null() || v.as_i64() == Some(0));
    let st = if st_code_ok {
        st_body
            .get("data")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };

    if st.get("today_checked_in").and_then(Value::as_bool).unwrap_or(false)
        || st.get("today_checked_in").and_then(Value::as_i64).is_some_and(|n| n != 0)
    {
        return (
            200,
            json!({
                "ok": false,
                "status": "already_claimed",
                "msg": "今天已签到，请明天再来",
                "credit": val_or_zero(st.get("today_credit")),
                "streak_days": val_or_zero(st.get("streak_days")),
                "activity": { "active": st.get("active").cloned().unwrap_or(Value::Null), "end_time": st.get("end_time").cloned().unwrap_or(Value::Null) },
            }),
        );
    }

    if is_checkin_activity_closed(&st, None) {
        return (
            200,
            json!({
                "ok": false,
                "status": "event_ended",
                "msg": "签到活动已结束",
                "credit": 0,
                "streak_days": val_or_zero(st.get("streak_days")),
                "activity": { "active": st.get("active").cloned().unwrap_or(Value::Null), "end_time": st.get("end_time").cloned().unwrap_or(Value::Null) },
            }),
        );
    }

    let body = match checkin_post_with_retry(client, c, CHECKIN_CLAIM_PATH, base_override).await {
        Ok(b) => b,
        Err(e) => {
            let msg = e.message();
            storage.write_log(LogLevel::Info, &format!("✗ 每日签到失败: {msg}"));
            return (
                503,
                json!({ "ok": false, "error": msg, "auth_invalid": e.is_auth() }),
            );
        }
    };

    let code = body.get("code").and_then(Value::as_i64).unwrap_or(0);
    let payload = body
        .get("data")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!({}));

    if code != 0 {
        return (
            200,
            json!({
                "ok": false,
                "code": code,
                "status": checkin_code_status(code),
                "msg": body.get("msg").and_then(Value::as_str).unwrap_or(""),
                "credit": val_or_zero(payload.get("credit")),
                "streak_days": val_or_zero(payload.get("streak_days")),
            }),
        );
    }

    (
        200,
        json!({
            "ok": true,
            "credit": val_or_zero(payload.get("credit")),
            "streak_days": val_or_zero(payload.get("streak_days")),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::KernelPaths;
    use crate::turing::TuringTokenProvider;
    use axum::routing::post;
    use axum::{http::StatusCode, Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use uuid::Uuid;

    #[test]
    fn activity_closed_respects_cst_boundary_and_fail_open_defaults() {
        let now = Utc
            .with_ymd_and_hms(2026, 5, 2, 16, 0, 1) // 2026-05-03 00:00:01 CST
            .unwrap()
            .timestamp();
        assert!(is_checkin_activity_closed(
            &json!({ "active": false, "end_time": "2026-05-02" }),
            Some(now)
        ));
        assert!(!is_checkin_activity_closed(
            &json!({ "active": true, "end_time": "2026-05-02" }),
            Some(now)
        ));
        assert!(!is_checkin_activity_closed(
            &json!({ "active": false, "end_time": "2026-05-03" }),
            Some(now)
        ));
    }

    #[tokio::test]
    async fn checkin_status_retries_once_on_401_and_claim_normalizes_10001() {
        let dir = std::env::temp_dir().join(format!("wb2a_chk_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let claim_hits = Arc::new(AtomicUsize::new(0));
        let claim_hits_c = Arc::clone(&claim_hits);

        let app = Router::new()
            .route(
                "/v2/plugin/auth/token/refresh",
                post(|| async {
                    Json(json!({
                        "code": 0,
                        "data": { "accessToken": "tok-new", "refreshToken": "rt-new", "expiresIn": 3600 }
                    }))
                }),
            )
            .route(
                CHECKIN_STATUS_PATH,
                post(|headers: axum::http::HeaderMap| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth == "Bearer tok-old" {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "code": 401 })));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "code": 0,
                            "data": { "active": true, "today_checked_in": false, "streak_days": 3 }
                        })),
                    )
                }),
            )
            .route(
                CHECKIN_CLAIM_PATH,
                post(move || {
                    let h = Arc::clone(&claim_hits_c);
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "code": 10001, "msg": "今天已签到，请明天再来" })),
                        )
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let now_ms = chrono::Utc::now().timestamp_millis() + 3_600_000;
        let acc = json!({
            "active_uid": "u1",
            "accounts": {
                "u1": {
                    "auth": { "accessToken": "tok-old", "refreshToken": "rt-old", "expiresAt": now_ms },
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
        let base = format!("http://{addr}");
        let cred = CredentialManager::new(Arc::clone(&storage), turing, None)
            .with_test_overrides(None, Some(base.clone()), None);
        let client = reqwest::Client::new();

        let (st_code, st_body) = get_checkin_status(&client, Some(&cred), &storage, Some(&base)).await;
        assert_eq!(st_code, 200);
        assert_eq!(st_body["ok"], true);
        assert_eq!(st_body["data"]["streak_days"], 3);

        let (cl_code, cl_body) = claim_checkin(&client, Some(&cred), &storage, Some(&base)).await;
        assert_eq!(cl_code, 200);
        assert_eq!(cl_body["ok"], false);
        assert_eq!(cl_body["status"], "already_claimed");
        assert_eq!(claim_hits.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn global_account_checkin_routes_via_intl_domain_without_skipping() {
        let dir = std::env::temp_dir().join(format!("wb2a_chk_intl_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let saw_intl_domain = Arc::new(AtomicUsize::new(0));
        let saw_intl_c = Arc::clone(&saw_intl_domain);

        let app = Router::new()
            .route(
                CHECKIN_STATUS_PATH,
                post(|| async {
                    Json(json!({
                        "code": 0,
                        "data": { "active": true, "today_checked_in": false, "streak_days": 2 }
                    }))
                }),
            )
            .route(
                CHECKIN_CLAIM_PATH,
                post(move |headers: axum::http::HeaderMap| {
                    let hits = Arc::clone(&saw_intl_c);
                    async move {
                        if headers.get("x-domain").and_then(|v| v.to_str().ok()) == Some("www.workbuddy.ai") {
                            hits.fetch_add(1, Ordering::SeqCst);
                        }
                        Json(json!({
                            "code": 0,
                            "data": { "credit": 25, "streak_days": 3 }
                        }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let now_ms = chrono::Utc::now().timestamp_millis() + 3_600_000;
        let acc = json!({
            "active_uid": "u-intl",
            "accounts": {
                "u-intl": {
                    "auth": { "accessToken": "tok-intl", "refreshToken": "rt-intl", "expiresAt": now_ms, "realm": "global", "domain": "www.workbuddy.ai" },
                    "account": { "uid": "u-intl" }
                }
            }
        });
        std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();

        let storage = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let base = format!("http://{addr}");
        let cred = CredentialManager::new(Arc::clone(&storage), turing, None);
        let client = reqwest::Client::new();

        let (cl_code, cl_body) = claim_checkin(&client, Some(&cred), &storage, Some(&base)).await;
        assert_eq!(cl_code, 200);
        assert_eq!(cl_body["ok"], true);
        assert_eq!(cl_body["credit"], 25);
        assert_eq!(cl_body["streak_days"], 3);
        assert_eq!(saw_intl_domain.load(Ordering::SeqCst), 1);

        let mut intl_hdrs = HeaderMap::new();
        intl_hdrs.insert(
            "x-domain",
            reqwest::header::HeaderValue::from_static("www.workbuddy.ai"),
        );
        assert_eq!(
            checkin_target_url(CHECKIN_CLAIM_PATH, &intl_hdrs, None),
            format!("{UPSTREAM_BASE_INTL}{CHECKIN_CLAIM_PATH}")
        );
        let mut cn_hdrs = HeaderMap::new();
        cn_hdrs.insert(
            "x-domain",
            reqwest::header::HeaderValue::from_static("copilot.tencent.com"),
        );
        assert_eq!(
            checkin_target_url(CHECKIN_CLAIM_PATH, &cn_hdrs, None),
            format!("{UPSTREAM_BASE_CN}{CHECKIN_CLAIM_PATH}")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

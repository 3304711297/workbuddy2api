//! Manual daily check-in endpoints (`GET /api/checkin/status`, `POST /api/checkin/claim`).

use crate::auth::CredentialManager;
use crate::storage::{sanitize_log_text, truncate_text, LogLevel, StorageService};
use chrono::{Duration as ChronoDuration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use reqwest::header::HeaderMap;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;
use std::time::Duration;
use wb2a_types::accounts::{is_intl_domain, UPSTREAM_BASE_CN, UPSTREAM_BASE_INTL};

pub const CHECKIN_STATUS_PATH: &str = "/v2/billing/meter/checkin-activity-status";
pub const CHECKIN_CLAIM_PATH: &str = "/v2/billing/meter/daily-checkin";
const CHECKIN_PROCESSING_RECHECK_DELAY: Duration = Duration::from_secs(3);

static CHECKIN_ALREADY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^\s*(?:(?:您|你)?(?:今日|今天)?(?:已经|已)(?:签到(?:过)?|签过|打卡(?:过)?)(?:了)?(?:$|[。！!，,；;\s])|(?:已经|已)领取|already\b)",
    )
    .ok()
});

pub fn is_checkin_already_message(msg: &str) -> bool {
    let trimmed = msg.trim();
    if trimmed.is_empty() || trimmed.contains("失败") {
        return false;
    }
    CHECKIN_ALREADY_RE
        .as_ref()
        .is_some_and(|re| re.is_match(trimmed))
}

/// Split overloaded `code=10001` check-in responses by HTTP status and semantic message.
pub fn classify_checkin_10001(http_status: u16, msg: &str) -> &'static str {
    let trimmed = msg.trim();
    let low = trimmed.to_ascii_lowercase();
    if matches!(http_status, 0 | 400)
        && (trimmed.contains("企业") || low.contains("enterprise"))
    {
        return "enterprise_not_supported";
    }
    if http_status == 429 && trimmed.starts_with("请求处理中") {
        return "processing";
    }
    if http_status == 500 && trimmed.contains("稍后重试") {
        return "retryable";
    }
    if is_checkin_already_message(trimmed) {
        return "already_claimed";
    }
    "unknown"
}

pub fn checkin_code_status(code: i64) -> &'static str {
    match code {
        1001 => "already_claimed",
        1002 => "not_eligible",
        1003 => "event_ended",
        _ => "unknown",
    }
}

fn checkin_code_status_with_context(http_status: u16, code: i64, msg: &str) -> &'static str {
    if code == 10001 {
        classify_checkin_10001(http_status, msg)
    } else {
        checkin_code_status(code)
    }
}

fn json_number_as_f64(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// Extract claimed credit amount, falling back to `daily_credit + bonus_credit`
/// when `credit` is absent or zero (newer split check-in receipts).
pub fn checkin_credit_amount(payload: &Value) -> Value {
    let direct = payload.get("credit");
    let direct_nonzero = match direct {
        None | Some(Value::Null) => false,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => {
            let t = s.trim();
            !t.is_empty() && t.parse::<f64>().map(|f| f != 0.0).unwrap_or(true)
        }
        Some(_) => true,
    };
    if direct_nonzero {
        return val_or_zero(direct);
    }
    let mut sum = 0.0_f64;
    let mut any = false;
    for key in ["daily_credit", "bonus_credit"] {
        if let Some(n) = json_number_as_f64(payload.get(key)) {
            sum += n;
            any = true;
        }
    }
    if !any {
        return val_or_zero(direct);
    }
    if (sum - sum.trunc()).abs() < f64::EPSILON && sum >= i64::MIN as f64 && sum <= i64::MAX as f64
    {
        json!(sum as i64)
    } else {
        json!(sum)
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

/// Parse `msg` or `message` field from a JSON body safely.
fn raw_response_msg(body: &Value) -> &str {
    body.get("msg")
        .or_else(|| body.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

async fn checkin_post(
    client: &reqwest::Client,
    url: &str,
    headers: HeaderMap,
) -> Result<(u16, Value), CheckinError> {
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
        let body = serde_json::from_str::<Value>(&text)
            .map_err(|e| CheckinError::Other(format!("签到响应非 JSON: {e}")))?;
        return Ok((status, body));
    }

    let detail = if let Ok(Value::Object(err_obj)) = serde_json::from_str::<Value>(&text) {
        if let Some(code) = err_obj.get("code").and_then(Value::as_i64) {
            let allow_code = matches!(code, 1001..=1003)
                || (code == 10001 && matches!(status, 400 | 429 | 500));
            if allow_code {
                return Ok((status, Value::Object(err_obj)));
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
            format!("HTTP {status}: {}", truncate_text(&sanitize_log_text(msg), 160))
        }
    } else {
        let trimmed = text.trim();
        if trimmed.to_ascii_lowercase().contains("<html") || trimmed.is_empty() {
            format!("HTTP {status}")
        } else {
            let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("HTTP {status}: {}", truncate_text(&sanitize_log_text(&collapsed), 120))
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
) -> Result<(u16, Value), CheckinError> {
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

/// Strict check for `today_checked_in`: only accepts boolean `true` or integer `1`
/// (prevents string `"false"` or malformed objects from falsely registering as claimed).
fn is_checked_in_strict(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        _ => false,
    }
}

/// Strict check for check-in API business code: accepts absent/null or exact integer `i64`.
fn parse_checkin_code_strict(body: &Value) -> Result<i64, String> {
    match body.get("code") {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(n)) => n
            .as_i64()
            .ok_or_else(|| "签到响应 code 不是有效整数".to_owned()),
        Some(other) => Err(format!("签到响应 code 类型异常：{other}")),
    }
}

fn data_object_or_empty(body: &Value) -> Result<Value, String> {
    match body.get("data") {
        None | Some(Value::Null) => Ok(json!({})),
        Some(v @ Value::Object(_)) => Ok(v.clone()),
        Some(_) => Err("签到响应 data 字段不是 JSON 对象".to_owned()),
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

    let (_, body) = match checkin_post_with_retry(client, c, CHECKIN_STATUS_PATH, base_override).await {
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
    claim_checkin_with_delay(
        client,
        cred,
        storage,
        base_override,
        CHECKIN_PROCESSING_RECHECK_DELAY,
    )
    .await
}

async fn claim_checkin_with_delay(
    client: &reqwest::Client,
    cred: Option<&CredentialManager>,
    storage: &StorageService,
    base_override: Option<&str>,
    recheck_delay: Duration,
) -> (u16, Value) {
    let Some(c) = cred else {
        let msg = "未找到登录凭据（请先在桌面端登录）";
        storage.write_log(LogLevel::Info, &format!("✗ 每日签到失败: {msg}"));
        return (503, json!({ "ok": false, "error": msg, "auth_invalid": false }));
    };

    let (_, st_body) = match checkin_post_with_retry(client, c, CHECKIN_STATUS_PATH, base_override).await {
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

    let st_code_ok = parse_checkin_code_strict(&st_body).is_ok_and(|c| c == 0);
    let st = if st_code_ok {
        data_object_or_empty(&st_body).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };

    if is_checked_in_strict(st.get("today_checked_in")) {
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

    let (http_status, body) = match checkin_post_with_retry(client, c, CHECKIN_CLAIM_PATH, base_override).await {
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

    let code = match parse_checkin_code_strict(&body) {
        Ok(c) => c,
        Err(msg) => {
            return (200, json!({ "ok": false, "status": "unknown", "msg": msg, "credit": 0, "streak_days": 0 }));
        }
    };
    let payload = match data_object_or_empty(&body) {
        Ok(d) => d,
        Err(msg) => {
            return (200, json!({ "ok": false, "status": "unknown", "msg": msg, "credit": 0, "streak_days": 0 }));
        }
    };

    if code != 0 {
        let raw_msg = raw_response_msg(&body);
        let mut status_label = checkin_code_status_with_context(http_status, code, raw_msg);
        let mut credit = checkin_credit_amount(&payload);
        let mut streak = val_or_zero(payload.get("streak_days"));
        if code == 10001 && matches!(status_label, "processing" | "unknown") {
            if status_label == "processing" && !recheck_delay.is_zero() {
                tokio::time::sleep(recheck_delay).await;
            }
            if let Ok((_, re_body)) = checkin_post_with_retry(client, c, CHECKIN_STATUS_PATH, base_override).await {
                if parse_checkin_code_strict(&re_body).is_ok_and(|rc| rc == 0) {
                    if let Ok(re_st) = data_object_or_empty(&re_body) {
                        if is_checked_in_strict(re_st.get("today_checked_in")) {
                            status_label = "already_claimed";
                            credit = val_or_zero(re_st.get("today_credit"));
                            streak = val_or_zero(re_st.get("streak_days"));
                        }
                    }
                }
            }
        }
        return (
            200,
            json!({
                "ok": false,
                "code": code,
                "status": status_label,
                "msg": raw_msg,
                "credit": credit,
                "streak_days": streak,
            }),
        );
    }

    (
        200,
        json!({
            "ok": true,
            "credit": checkin_credit_amount(&payload),
            "streak_days": val_or_zero(payload.get("streak_days")),
        }),
    )
}

fn mask_phone_like(s: &str) -> String {
    let digits: Vec<char> = s.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 7 && s.chars().all(|c| c.is_ascii_digit() || c == '+' || c == '-' || c == ' ') {
        let prefix: String = digits[..3].iter().collect();
        let suffix: String = digits[digits.len().saturating_sub(4)..].iter().collect();
        return format!("{prefix}****{suffix}");
    }
    s.to_owned()
}

fn account_display_name(sess: &Value, uid: &str) -> String {
    let acct = sess.get("account");
    for key in ["nickname", "phoneNumber", "phone_number", "uid"] {
        if let Some(s) = acct.and_then(|a| a.get(key)).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                if key == "phoneNumber" || key == "phone_number" {
                    return mask_phone_like(trimmed);
                }
                return trimmed.to_string();
            }
        }
    }
    uid.to_string()
}

async fn checkin_post_with_retry_uid(
    client: &reqwest::Client,
    cred: &CredentialManager,
    uid: &str,
    headers: HeaderMap,
    path: &str,
    base_override: Option<&str>,
) -> Result<(u16, Value, HeaderMap), CheckinError> {
    let url = checkin_target_url(path, &headers, base_override);
    let sent_headers = headers.clone();
    match checkin_post(client, &url, headers).await {
        Ok((st, v)) => Ok((st, v, sent_headers)),
        Err(CheckinError::Other(e)) => Err(CheckinError::Other(e)),
        Err(CheckinError::Auth(first_err)) => {
            let new_headers = match cred.force_refresh_headers_for_uid(uid).await {
                Ok(h) => h,
                Err(ref_err) => {
                    return Err(CheckinError::Auth(format!(
                        "账号授权已失效或被吊销（上游返回 {first_err}），自动刷新失败（{ref_err}），请重新网页授权登录"
                    )));
                }
            };
            let retry_url = checkin_target_url(path, &new_headers, base_override);
            let retry_sent = new_headers.clone();
            match checkin_post(client, &retry_url, new_headers).await {
                Ok((st, v)) => Ok((st, v, retry_sent)),
                Err(CheckinError::Auth(retry_err)) => Err(CheckinError::Auth(format!(
                    "账号登录态已失效或被吊销（{retry_err}），请重新网页授权登录"
                ))),
                Err(CheckinError::Other(other_err)) => Err(CheckinError::Other(other_err)),
            }
        }
    }
}

fn account_error_result(uid: &str, nickname: &str, msg: &str, auth_invalid: bool) -> Value {
    json!({
        "uid": uid,
        "nickname": nickname,
        "ok": false,
        "status": "error",
        "credit": 0,
        "streak_days": 0,
        "error": msg,
        "auth_invalid": auth_invalid,
    })
}

async fn claim_checkin_for_account(
    client: &reqwest::Client,
    cred: &CredentialManager,
    uid: &str,
    nickname: &str,
    base_override: Option<&str>,
) -> Value {
    let headers = match cred.get_headers_for_uid_strict(uid).await {
        Ok(h) => h,
        Err(e) => return account_error_result(uid, nickname, &e, true),
    };

    let (_, st_body, headers) =
        match checkin_post_with_retry_uid(client, cred, uid, headers, CHECKIN_STATUS_PATH, base_override)
            .await
        {
            Ok(v) => v,
            Err(e) => return account_error_result(uid, nickname, e.message(), e.is_auth()),
        };

    let st_code_ok = st_body
        .get("code")
        .is_none_or(|v| v.is_null() || v.as_i64() == Some(0));
    if !st_code_ok {
        let code = st_body.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let raw_msg = st_body
            .get("msg")
            .or_else(|| st_body.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("查询签到状态失败");
        let msg = truncate_text(&sanitize_log_text(raw_msg), 160);
        return account_error_result(
            uid,
            nickname,
            &format!("查询签到状态异常（code={code}）：{msg}"),
            code == 401,
        );
    }
    let st = match data_object_or_empty(&st_body) {
        Ok(d) => d,
        Err(msg) => return account_error_result(uid, nickname, &msg, false),
    };

    if is_checked_in_strict(st.get("today_checked_in")) {
        return json!({
            "uid": uid,
            "nickname": nickname,
            "ok": false,
            "status": "already_claimed",
            "credit": val_or_zero(st.get("today_credit")),
            "streak_days": val_or_zero(st.get("streak_days")),
            "msg": "今天已签到，请明天再来",
        });
    }

    if is_checkin_activity_closed(&st, None) {
        return json!({
            "uid": uid,
            "nickname": nickname,
            "ok": false,
            "status": "event_ended",
            "credit": 0,
            "streak_days": val_or_zero(st.get("streak_days")),
            "msg": "签到活动已结束",
        });
    }

    let (http_status, body, retry_hdrs) = match checkin_post_with_retry_uid(
        client,
        cred,
        uid,
        headers,
        CHECKIN_CLAIM_PATH,
        base_override,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return account_error_result(uid, nickname, e.message(), e.is_auth()),
    };

    let code = match parse_checkin_code_strict(&body) {
        Ok(c) => c,
        Err(msg) => return account_error_result(uid, nickname, &msg, false),
    };
    let payload = match data_object_or_empty(&body) {
        Ok(d) => d,
        Err(msg) => return account_error_result(uid, nickname, &msg, false),
    };

    if code != 0 {
        let raw_msg = raw_response_msg(&body);
        let mut status_label = checkin_code_status_with_context(http_status, code, raw_msg);
        let mut credit = checkin_credit_amount(&payload);
        let mut streak = val_or_zero(payload.get("streak_days"));
        if code == 10001 && matches!(status_label, "processing" | "unknown") {
            if status_label == "processing" {
                tokio::time::sleep(CHECKIN_PROCESSING_RECHECK_DELAY).await;
            }
            if let Ok((_, re_body, _)) = checkin_post_with_retry_uid(
                client,
                cred,
                uid,
                retry_hdrs,
                CHECKIN_STATUS_PATH,
                base_override,
            )
            .await
            {
                if parse_checkin_code_strict(&re_body).is_ok_and(|rc| rc == 0) {
                    if let Ok(re_st) = data_object_or_empty(&re_body) {
                        if is_checked_in_strict(re_st.get("today_checked_in")) {
                            status_label = "already_claimed";
                            credit = val_or_zero(re_st.get("today_credit"));
                            streak = val_or_zero(re_st.get("streak_days"));
                        }
                    }
                }
            }
        }
        let msg = truncate_text(&sanitize_log_text(raw_msg), 160);
        return json!({
            "uid": uid,
            "nickname": nickname,
            "ok": false,
            "code": code,
            "status": status_label,
            "credit": credit,
            "streak_days": streak,
            "msg": msg,
        });
    }

    json!({
        "uid": uid,
        "nickname": nickname,
        "ok": true,
        "status": "claimed",
        "credit": checkin_credit_amount(&payload),
        "streak_days": val_or_zero(payload.get("streak_days")),
    })
}

/// 一键为全部账号签到：逐账号查询状态并领取，返回每个账号的结果与汇总计数。
pub async fn claim_checkin_all(
    client: &reqwest::Client,
    cred: Option<&CredentialManager>,
    storage: &StorageService,
    base_override: Option<&str>,
) -> (u16, Value) {
    let Some(_flight) = storage.try_acquire_checkin_all() else {
        let msg = "一键签到正在进行中，请勿重复提交";
        return (
            409,
            json!({ "ok": false, "error": msg, "auth_invalid": false, "total": 0, "results": [] }),
        );
    };
    let Some(c) = cred else {
        let msg = "未找到登录凭据（请先在桌面端登录）";
        storage.write_log(LogLevel::Info, &format!("✗ 一键签到失败: {msg}"));
        return (
            503,
            json!({ "ok": false, "error": msg, "auth_invalid": false, "total": 0, "results": [] }),
        );
    };

    let active_uid = c.get_active_uid();
    let mut accounts: Vec<(String, Value)> = c.list_all_accounts();
    if accounts.is_empty() {
        let msg = "未找到登录凭据（请先在桌面端登录）";
        storage.write_log(LogLevel::Info, &format!("✗ 一键签到失败: {msg}"));
        return (
            503,
            json!({ "ok": false, "error": msg, "auth_invalid": false, "total": 0, "results": [] }),
        );
    }
    // 活跃账号优先，其余按 UID 排序保证输出顺序稳定
    accounts.sort_by(|(a, _), (b, _)| {
        (a != &active_uid, a.as_str()).cmp(&(b != &active_uid, b.as_str()))
    });

    let mut results = Vec::with_capacity(accounts.len());
    let mut claimed = 0usize;
    let mut already_claimed = 0usize;
    let mut event_ended = 0usize;
    let mut skipped_enterprise = 0usize;
    let mut failed = 0usize;

    for (uid, sess) in accounts {
        let nickname = account_display_name(&sess, &uid);
        let result = claim_checkin_for_account(client, c, &uid, &nickname, base_override).await;
        let status = result
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("error")
            .to_owned();
        match status.as_str() {
            "claimed" => {
                claimed += 1;
                let credit = result.get("credit").cloned().unwrap_or(json!(0));
                let streak = result.get("streak_days").cloned().unwrap_or(json!(0));
                storage.write_log(
                    LogLevel::Info,
                    &format!("✓ 一键签到 {nickname} 成功: +{credit} 积分（连续 {streak} 天）"),
                );
            }
            "already_claimed" => {
                already_claimed += 1;
                storage.write_log(
                    LogLevel::Info,
                    &format!("- 一键签到 {nickname}: 今日已签到"),
                );
            }
            "event_ended" => {
                event_ended += 1;
                storage.write_log(
                    LogLevel::Info,
                    &format!("- 一键签到 {nickname}: 签到活动已结束"),
                );
            }
            "enterprise_not_supported" => {
                skipped_enterprise += 1;
                storage.write_log(
                    LogLevel::Info,
                    &format!("- 一键签到 {nickname}: 企业账号不支持每日签到"),
                );
            }
            _ => {
                failed += 1;
                let msg = result
                    .get("error")
                    .or_else(|| result.get("msg"))
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                storage.write_log(
                    LogLevel::Info,
                    &format!("✗ 一键签到 {nickname} 失败: {}", sanitize_log_text(msg)),
                );
            }
        }
        results.push(result);
    }

    let total = results.len();
    storage.write_log(
        LogLevel::Info,
        &format!(
            "一键签到完成: 共 {total} 个账号，成功 {claimed}，已签到 {already_claimed}，活动结束 {event_ended}，企业跳过 {skipped_enterprise}，失败 {failed}"
        ),
    );

    (
        200,
        json!({
            "ok": true,
            "total": total,
            "claimed": claimed,
            "already_claimed": already_claimed,
            "event_ended": event_ended,
            "skipped_enterprise": skipped_enterprise,
            "failed": failed,
            "results": results,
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

    #[tokio::test]
    async fn claim_checkin_all_reports_each_account_and_skips_already_checked_in() {
        let dir = std::env::temp_dir().join(format!("wb2a_chk_all_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let claim_hits = Arc::new(AtomicUsize::new(0));
        let claim_hits_c = Arc::clone(&claim_hits);

        let app = Router::new()
            .route(
                CHECKIN_STATUS_PATH,
                post(|headers: axum::http::HeaderMap| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth == "Bearer tok-already" {
                        return Json(json!({
                            "code": 0,
                            "data": { "active": true, "today_checked_in": true, "today_credit": 20, "streak_days": 7 }
                        }));
                    }
                    Json(json!({
                        "code": 0,
                        "data": { "active": true, "today_checked_in": false, "streak_days": 3 }
                    }))
                }),
            )
            .route(
                CHECKIN_CLAIM_PATH,
                post(move |headers: axum::http::HeaderMap| {
                    let hits = Arc::clone(&claim_hits_c);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if auth == "Bearer tok-good" {
                            return Json(json!({
                                "code": 0,
                                "data": { "credit": 15, "streak_days": 4 }
                            }));
                        }
                        Json(json!({ "code": 0, "data": { "credit": 0, "streak_days": 0 } }))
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
            "active_uid": "u-good",
            "accounts": {
                "u-good": {
                    "auth": { "accessToken": "tok-good", "refreshToken": "rt-good", "expiresAt": now_ms },
                    "account": { "uid": "u-good", "nickname": "GoodUser" }
                },
                "u-already": {
                    "auth": { "accessToken": "tok-already", "refreshToken": "rt-already", "expiresAt": now_ms },
                    "account": { "uid": "u-already", "nickname": "AlreadyUser" }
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
            .with_test_overrides(None, None, None);
        let client = reqwest::Client::new();

        let (code, body) = claim_checkin_all(&client, Some(&cred), &storage, Some(&base)).await;
        assert_eq!(code, 200);
        assert_eq!(body["ok"], true);
        assert_eq!(body["total"], 2);
        assert_eq!(body["claimed"], 1);
        assert_eq!(body["already_claimed"], 1);
        assert_eq!(body["failed"], 0);
        assert_eq!(claim_hits.load(Ordering::SeqCst), 1, "已签到账号不得再发领取请求");
        let results = body["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["uid"], "u-good");
        assert_eq!(results[0]["nickname"], "GoodUser");
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[0]["credit"], 15);
        assert_eq!(results[1]["uid"], "u-already");
        assert_eq!(results[1]["nickname"], "AlreadyUser");
        assert_eq!(results[1]["status"], "already_claimed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn claim_checkin_all_returns_503_when_no_accounts() {
        let dir = std::env::temp_dir().join(format!("wb2a_chk_all_empty_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("accounts.json"),
            json!({"active_uid": "", "accounts": {}}).to_string(),
        )
        .unwrap();
        let storage = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = CredentialManager::new(Arc::clone(&storage), turing, None);
        let client = reqwest::Client::new();

        let (code, body) = claim_checkin_all(&client, Some(&cred), &storage, None).await;
        assert_eq!(code, 503);
        assert_eq!(body["ok"], false);
        assert_eq!(body["total"], 0);
        assert!(body["error"]
            .as_str()
            .unwrap_or("")
            .contains("未找到登录凭据"));

        let (code_none, body_none) = claim_checkin_all(&client, None, &storage, None).await;
        assert_eq!(code_none, 503);
        assert_eq!(body_none["ok"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn claim_checkin_all_retries_401_with_refresh_and_reports_event_ended() {
        let dir = std::env::temp_dir().join(format!("wb2a_chk_all_retry_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let refresh_hits = Arc::new(AtomicUsize::new(0));
        let refresh_c = Arc::clone(&refresh_hits);
        let claim_hits = Arc::new(AtomicUsize::new(0));
        let claim_c = Arc::clone(&claim_hits);

        let app = Router::new()
            .route(
                "/v2/plugin/auth/token/refresh",
                post(move |headers: axum::http::HeaderMap| {
                    let hits = Arc::clone(&refresh_c);
                    async move {
                        let uid = headers
                            .get("x-user-id")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let rt = headers
                            .get("x-refresh-token")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        assert_eq!(uid, "u-old", "刷新请求必须定向到目标 UID u-old");
                        assert_eq!(rt, "rt-old", "刷新请求必须携带目标账号 refreshToken");
                        hits.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "code": 0,
                            "data": { "accessToken": "tok-new", "refreshToken": "rt-new", "expiresIn": 3600 }
                        }))
                    }
                }),
            )
            .route(
                CHECKIN_STATUS_PATH,
                post(|headers: axum::http::HeaderMap| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    match auth {
                        "Bearer tok-old" => (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "code": 401 })),
                        ),
                        "Bearer tok-ended" => (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "data": { "active": false, "end_time": "2020-01-01", "today_checked_in": false }
                            })),
                        ),
                        _ => (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "data": { "active": true, "today_checked_in": false, "streak_days": 3 }
                            })),
                        ),
                    }
                }),
            )
            .route(
                CHECKIN_CLAIM_PATH,
                post(move |headers: axum::http::HeaderMap| {
                    let hits = Arc::clone(&claim_c);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if auth != "Bearer tok-new" {
                            return Json(json!({ "code": 999, "msg": "unexpected token" }));
                        }
                        Json(json!({ "code": 0, "data": { "credit": 10, "streak_days": 5 } }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let now_ms = chrono::Utc::now().timestamp_millis() + 3_600_000;
        // active_uid 设为 u-ended，u-old 是非活跃账号：覆盖「非活跃账号 401 按 UID 刷新重试」路径
        let acc = json!({
            "active_uid": "u-ended",
            "accounts": {
                "u-old": {
                    "auth": { "accessToken": "tok-old", "refreshToken": "rt-old", "expiresAt": now_ms },
                    "account": { "uid": "u-old", "nickname": "OldUser" }
                },
                "u-ended": {
                    "auth": { "accessToken": "tok-ended", "refreshToken": "rt-ended", "expiresAt": now_ms },
                    "account": { "uid": "u-ended", "nickname": "EndedUser" }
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

        let (code, body) = claim_checkin_all(&client, Some(&cred), &storage, Some(&base)).await;
        assert_eq!(code, 200);
        assert_eq!(body["ok"], true);
        assert_eq!(body["total"], 2);
        assert_eq!(body["claimed"], 1);
        assert_eq!(body["event_ended"], 1);
        assert_eq!(body["failed"], 0);
        assert_eq!(refresh_hits.load(Ordering::SeqCst), 1, "401 后应按 UID 刷新并重试一次");
        assert_eq!(claim_hits.load(Ordering::SeqCst), 1, "活动已结束账号不得发领取请求");
        let results = body["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        // 活跃账号 u-ended 排第一，非活跃账号 u-old 排第二
        assert_eq!(results[0]["uid"], "u-ended");
        assert_eq!(results[0]["status"], "event_ended");
        assert_eq!(results[1]["uid"], "u-old");
        assert_eq!(results[1]["status"], "claimed");

        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("accounts.json")).unwrap())
                .unwrap();
        assert_eq!(
            saved["accounts"]["u-ended"]["auth"]["accessToken"], "tok-ended",
            "非活跃账号刷新不得污染活跃账号 u-ended 的凭据"
        );
        assert_eq!(saved["accounts"]["u-old"]["auth"]["accessToken"], "tok-new");

        // 并发单飞守卫：进行中再触发必须返回 409 Conflict
        {
            let _held = storage.try_acquire_checkin_all().expect("should acquire guard");
            let (conflict_code, conflict_body) =
                claim_checkin_all(&client, Some(&cred), &storage, Some(&base)).await;
            assert_eq!(conflict_code, 409);
            assert_eq!(conflict_body["ok"], false);
        }

        // 手机号日志脱敏检查
        assert_eq!(mask_phone_like("13800138000"), "138****8000");
        assert_eq!(
            account_display_name(&json!({"account": {"phoneNumber": "13800138000"}}), "u1"),
            "138****8000"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strict_checkin_receipt_validation_rejects_ambiguous_types() {
        assert!(!is_checked_in_strict(Some(&json!("false"))));
        assert!(!is_checked_in_strict(Some(&json!("true"))));
        assert!(!is_checked_in_strict(Some(&json!(0))));
        assert!(is_checked_in_strict(Some(&json!(1))));
        assert!(is_checked_in_strict(Some(&json!(true))));
        assert!(!is_checked_in_strict(Some(&json!(false))));
        assert_eq!(parse_checkin_code_strict(&json!({ "code": 0 })), Ok(0));
        assert_eq!(parse_checkin_code_strict(&json!({})), Ok(0));
        assert!(parse_checkin_code_strict(&json!({ "code": "0" })).is_err());
        assert!(data_object_or_empty(&json!({ "data": {} })).is_ok());
        assert!(data_object_or_empty(&json!({ "data": "bad" })).is_err());
        assert_eq!(
            checkin_credit_amount(&json!({ "credit": 0, "daily_credit": 50, "bonus_credit": 30 })),
            json!(80)
        );
        assert_eq!(
            checkin_credit_amount(&json!({ "daily_credit": 100 })),
            json!(100)
        );
        assert_eq!(
            checkin_credit_amount(&json!({ "credit": 25, "daily_credit": 50, "bonus_credit": 30 })),
            json!(25)
        );
        assert!(is_checkin_already_message("今天已签到，请明天再来"));
        assert!(is_checkin_already_message("already checked in"));
        assert!(!is_checkin_already_message("已签到失败，请重试"));
        assert!(!is_checkin_already_message("未签到"));
    }

    #[tokio::test]
    async fn checkin_10001_splits_enterprise_retryable_processing_and_unknown() {
        async fn run_case(
            claim_status: StatusCode,
            claim_body: Value,
            recheck_checked_in: bool,
        ) -> Value {
            let dir = std::env::temp_dir().join(format!("wb2a_chk10001_{}", Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            let status_hits = Arc::new(AtomicUsize::new(0));
            let status_hits_c = Arc::clone(&status_hits);

            let app = Router::new()
                .route(
                    CHECKIN_STATUS_PATH,
                    post(move || {
                        let hits = Arc::clone(&status_hits_c);
                        async move {
                            let n = hits.fetch_add(1, Ordering::SeqCst);
                            let checked = if n == 0 { false } else { recheck_checked_in };
                            Json(json!({
                                "code": 0,
                                "data": { "active": true, "today_checked_in": checked, "streak_days": 5 }
                            }))
                        }
                    }),
                )
                .route(
                    CHECKIN_CLAIM_PATH,
                    post(move || {
                        let b = claim_body.clone();
                        async move { (claim_status, Json(b)) }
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
                        "auth": { "accessToken": "tok", "expiresAt": now_ms },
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
            let (_, body) =
                claim_checkin_with_delay(&client, Some(&cred), &storage, Some(&base), Duration::ZERO)
                    .await;
            let _ = std::fs::remove_dir_all(&dir);
            body
        }

        // Enterprise denial (400 + 10001 + 企业) must NOT be reported as already_claimed.
        let ent = run_case(
            StatusCode::BAD_REQUEST,
            json!({ "code": 10001, "msg": "企业账号不支持该操作" }),
            false,
        )
        .await;
        assert_eq!(ent["status"], "enterprise_not_supported", "got: {ent}");

        // Transient failure (500 + 10001 + 稍后重试) must NOT be reported as already_claimed.
        let retryable = run_case(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "code": 10001, "msg": "签到失败，请稍后重试" }),
            false,
        )
        .await;
        assert_eq!(retryable["status"], "retryable", "got: {retryable}");

        // Processing 429 confirmed claimed on recheck -> already_claimed.
        let proc_done = run_case(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "code": 10001, "msg": "请求处理中，请勿重复操作" }),
            true,
        )
        .await;
        assert_eq!(proc_done["status"], "already_claimed", "got: {proc_done}");

        // Processing 429 still unchecked on recheck -> processing.
        let proc_wait = run_case(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "code": 10001, "msg": "请求处理中，请勿重复操作" }),
            false,
        )
        .await;
        assert_eq!(proc_wait["status"], "processing", "got: {proc_wait}");

        // Unknown 10001 business error without fresh checked_in -> unknown (never already_claimed).
        let unk = run_case(
            StatusCode::BAD_REQUEST,
            json!({ "code": 10001, "msg": "10001:eventCode is empty or not string" }),
            false,
        )
        .await;
        assert_eq!(unk["status"], "unknown", "got: {unk}");
    }
}

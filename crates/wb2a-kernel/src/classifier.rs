//! Upstream error & 11140 three-way classifier aligned with authoritative business-code rules.

use chrono::{Duration as ChronoDuration, FixedOffset, NaiveDateTime, TimeZone, Utc};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;
use wb2a_protocol::chat_errors::{authoritative_code, find_code_anywhere};

pub const CREDIT_EXHAUSTED_MAX_SEC: f64 = 90_000.0;
pub const RATE_LIMIT_MAX_SEC: f64 = 90_000.0;
pub const ACCOUNT_FAULT_COOLDOWN_SEC: f64 = 300.0;

pub const CREDIT_EXHAUSTED_CODES: &[&str] = &[
    "14001", "14002", "14012", "14013", "14014", "14018", "14019",
];
pub const ACCOUNT_FAULT_CODES: &[&str] = &["14015", "14016", "14017"];
pub const DAILY_QUOTA_CODES: &[&str] = &["6004", "6008"];
pub const REQUEST_RATE_CODES: &[&str] = &["14003"];
pub const RATE_LIMIT_CODES: &[&str] = &[
    "6000", "6001", "6002", "6003", "6004", "6005", "6006", "6007", "6008", "14003", "14024",
];

const CREDIT_EXHAUSTED_PHRASES: &[&str] = &[
    "额度已用尽",
    "额度不足",
    "余额不足",
    "积分不足",
    "加量包",
    "credits exhausted",
    "credit exhausted",
    "insufficient credit",
    "insufficient credits",
    "quota exceeded",
];

const SOFT_RATE_PHRASES: &[&str] = &[
    "usage limit exceeded",
    "model usage limit exceeded",
    "usage limit reached",
    "rate limit",
    "rate-limited",
    "too many requests",
];

static RATE_LIMIT_RESET_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"将在\s*(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2})\s*UTC\+8\s*重置").ok()
});
static CODE_TOLERANT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#""code"\s*:\s*"?([0-9]{2,8}(?:-[0-9]{1,4})?)"?"#).ok());

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Class11140 {
    None,
    Content,
    AccountRestricted,
    ModelRate,
}

/// Extract semantic user-facing text fields without scanning raw JSON keys/requestIds.
pub fn semantic_text(data: &Value) -> String {
    let Some(map) = data.as_object() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for key in ["msg", "message", "displayMsg", "displayTips"] {
        match map.get(key) {
            Some(Value::String(s)) => parts.push(s.as_str()),
            Some(Value::Object(sub_map)) => {
                for sub in ["zh", "zh-hant", "en"] {
                    if let Some(Value::String(s)) = sub_map.get(sub) {
                        parts.push(s.as_str());
                    }
                }
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        if let Some(Value::Object(err_map)) = map.get("error") {
            for key in ["msg", "message"] {
                if let Some(Value::String(s)) = err_map.get(key) {
                    parts.push(s.as_str());
                }
            }
        }
    }
    parts.join(" ")
}

/// Extract structured business code preserving original JSON type (`int` or `string`) for `/api/rate_limit`.
/// Falls back to a tolerant regex when the upstream body is malformed JSON (e.g. unquoted `11-128`).
pub fn upstream_error_code(err_text: &str) -> Option<Value> {
    if err_text.is_empty() {
        return None;
    }
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(err_text) {
        if let Some(code) = map.get("code") {
            if is_nonzero_code(code) {
                return Some(code.clone());
            }
        }
        return scan_nested_code(&Value::Object(map), 0);
    }
    let re = CODE_TOLERANT_RE.as_ref()?;
    let raw = re.captures(err_text)?.get(1)?.as_str().trim();
    if raw.is_empty() || raw == "0" {
        return None;
    }
    if raw.contains('-') || raw.starts_with('0') {
        Some(Value::String(raw.to_owned()))
    } else if let Ok(n) = raw.parse::<i64>() {
        Some(Value::Number(n.into()))
    } else {
        Some(Value::String(raw.to_owned()))
    }
}

/// Parse an upstream HTTP `Retry-After` header (delta-seconds or IMF-fixdate / RFC 2822).
/// Returns `Some(seconds)` clamped to `[1.0, RATE_LIMIT_MAX_SEC]`, or `None` if absent/invalid.
pub fn parse_retry_after_secs(headers: &http::HeaderMap) -> Option<f64> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some(secs.clamp(1.0, RATE_LIMIT_MAX_SEC));
        }
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        let diff = (dt.with_timezone(&Utc) - Utc::now()).num_milliseconds() as f64 / 1000.0;
        if diff.is_finite() && diff > 0.0 {
            return Some(diff.clamp(1.0, RATE_LIMIT_MAX_SEC));
        }
    }
    None
}

fn is_json_business_envelope(err_text: &str) -> bool {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(err_text.trim()) else {
        return false;
    };
    map.contains_key("code") || map.contains_key("msg") || map.contains_key("error")
}

/// Detect reverse-proxy / API-gateway HTML 401/403 auth rejection pages (distinct from session revocation).
pub fn is_gateway_auth_html(status_code: u16, err_text: &str) -> bool {
    if !matches!(status_code, 401 | 403) {
        return false;
    }
    let t = err_text.trim();
    if t.is_empty() || is_json_business_envelope(t) {
        return false;
    }
    let low = t.to_ascii_lowercase();
    let looks_html = low.contains("<html")
        || low.contains("<!doctype")
        || low.contains("<head")
        || low.contains("<title");
    looks_html
        && (low.contains("openresty")
            || low.contains("apisix")
            || low.contains("nginx")
            || low.contains("authorization required")
            || low.contains("401 unauthorized")
            || low.contains("403 forbidden"))
}

/// Detect edge WAF IP-level 403 block pages (non-JSON-envelope 403, excluding gateway auth HTML).
pub fn is_waf_block(status_code: u16, err_text: &str) -> bool {
    if status_code != 403 {
        return false;
    }
    let t = err_text.trim();
    !t.is_empty() && !is_json_business_envelope(t) && !is_gateway_auth_html(status_code, t)
}

fn is_nonzero_code(v: &Value) -> bool {
    match v {
        Value::String(s) => {
            let t = s.trim();
            !t.is_empty() && t != "0"
        }
        Value::Number(n) => n.to_string() != "0",
        _ => false,
    }
}

fn scan_nested_code(v: &Value, depth: usize) -> Option<Value> {
    if depth > 4 {
        return None;
    }
    match v {
        Value::Object(map) => {
            if let Some(c) = map.get("code").filter(|c| is_nonzero_code(c)) {
                return Some(c.clone());
            }
            for child in map.values() {
                if matches!(child, Value::Object(_) | Value::Array(_)) {
                    if let Some(found) = scan_nested_code(child, depth + 1) {
                        return Some(found);
                    }
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr.iter().take(20) {
                if matches!(child, Value::Object(_) | Value::Array(_)) {
                    if let Some(found) = scan_nested_code(child, depth + 1) {
                        return Some(found);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn has_content_phrase(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    text.contains("内容未通过安全审核")
        || text.contains("未通过安全审核")
        || low.contains("request illegal")
}

/// Three-way split for code 11140: `Content`, `AccountRestricted`, or `ModelRate`.
pub fn classify_11140(_status_code: u16, err_text: &str) -> Class11140 {
    let t = err_text.trim();
    if t.is_empty() {
        return Class11140::None;
    }
    let msg: String = match serde_json::from_str::<Value>(t).ok() {
        Some(ref data @ Value::Object(_)) => {
            if let Some(auth_code) = authoritative_code(data) {
                if auth_code != "11140" {
                    return Class11140::None;
                }
            } else if !find_code_anywhere(data, &["11140"]) {
                let s = semantic_text(data);
                return if has_content_phrase(&s) {
                    Class11140::Content
                } else {
                    Class11140::None
                };
            }
            semantic_text(data)
        }
        _ => {
            if has_content_phrase(t) {
                return Class11140::Content;
            }
            if !t.contains("11140") {
                return Class11140::None;
            }
            t.to_owned()
        }
    };

    let low = msg.to_ascii_lowercase();
    if [
        "rate-limiting",
        "rate limiting",
        "rate limit",
        "too many requests",
        "usage limit",
        "请求过于频繁",
        "限流",
    ]
    .iter()
    .any(|m| low.contains(m) || msg.contains(m))
    {
        return Class11140::ModelRate;
    }
    if [
        "account restricted",
        "account is restricted",
        "account has been restricted",
        "restricted account",
        "account illegal",
        "unusual activity",
        "账号受限",
        "账号被限制",
        "账号存在异常行为",
        "账号异常",
        "账号非法",
        "账户受限",
        "账户被限制",
        "账户存在异常行为",
        "账户异常",
        "账户非法",
        "已被限制",
    ]
    .iter()
    .any(|m| low.contains(m) || msg.contains(m))
    {
        return Class11140::AccountRestricted;
    }
    Class11140::Content
}

pub fn is_account_restriction(status_code: u16, err_text: &str) -> bool {
    classify_11140(status_code, err_text) == Class11140::AccountRestricted
}

pub fn is_content_policy_violation(status_code: u16, err_text: &str) -> bool {
    classify_11140(status_code, err_text) == Class11140::Content
}

pub fn is_unauthorized_model_error(status_code: u16, err_text: &str) -> bool {
    status_code == 400
        && err_text.contains("11102")
        && (err_text.contains("only available for authorized users")
            || err_text.contains("service info not found"))
}

fn contains_credit_phrase(text: &str, low: &str) -> bool {
    CREDIT_EXHAUSTED_PHRASES
        .iter()
        .any(|p| text.contains(p) || low.contains(p))
}

pub fn is_credit_exhausted_signal(status_code: Option<u16>, err_text: &str) -> bool {
    if status_code.is_some_and(|s| s < 400) {
        return false;
    }
    let t = err_text.trim();
    if t.is_empty() {
        return false;
    }
    // HTTP 429 carries rate-limit semantics by default: only treat as credit_exhausted
    // when an authoritative credit-exhausted business code is explicitly present.
    let is_429 = status_code == Some(429);
    match serde_json::from_str::<Value>(t) {
        Ok(ref data @ Value::Object(_)) => {
            if let Some(auth_code) = authoritative_code(data) {
                return CREDIT_EXHAUSTED_CODES.contains(&auth_code.as_str());
            }
            if find_code_anywhere(data, CREDIT_EXHAUSTED_CODES) {
                return true;
            }
            if is_429 {
                return false;
            }
            let msg = semantic_text(data);
            if msg.is_empty() {
                return false;
            }
            let low = msg.to_ascii_lowercase();
            if SOFT_RATE_PHRASES.iter().any(|p| low.contains(p)) {
                return false;
            }
            contains_credit_phrase(&msg, &low)
        }
        Ok(_) => false,
        Err(_) => {
            if is_429 || t.trim_start().starts_with('<') {
                return false;
            }
            let low = t.to_ascii_lowercase();
            if SOFT_RATE_PHRASES.iter().any(|p| low.contains(p)) {
                return false;
            }
            contains_credit_phrase(t, &low)
        }
    }
}

pub fn is_account_fault_signal(status_code: Option<u16>, err_text: &str) -> bool {
    if status_code.is_some_and(|s| s < 400) {
        return false;
    }
    let t = err_text.trim();
    if t.is_empty() {
        return false;
    }
    let Ok(ref data @ Value::Object(_)) = serde_json::from_str::<Value>(t) else {
        return false;
    };
    if let Some(auth_code) = authoritative_code(data) {
        return ACCOUNT_FAULT_CODES.contains(&auth_code.as_str());
    }
    find_code_anywhere(data, ACCOUNT_FAULT_CODES)
}

fn rate_limit_phrase_hit(text: &str, allow_numeric: bool) -> bool {
    let low = text.to_ascii_lowercase();
    if text.contains("频率限制")
        || text.contains("频率过高")
        || text.contains("使用量超出")
        || text.contains("请求过于频繁")
        || text.contains("请求频繁")
        || text.contains("模型请求繁忙")
        || low.contains("too many requests")
        || low.contains("rate limit")
        || low.contains("rate-limited")
        || low.contains("usage limit exceeded")
        || low.contains("usage limit reached")
    {
        return true;
    }
    allow_numeric && (text.contains("429") || text.contains("6004"))
}

fn rate_limit_semantic_msg(data: &Value) -> String {
    let Some(map) = data.as_object() else {
        return String::new();
    };
    let mut parts = Vec::new();
    match map.get("msg").or_else(|| map.get("message")) {
        Some(Value::String(s)) if !s.is_empty() => parts.push(s.clone()),
        Some(v) if !v.is_null() => parts.push(v.to_string()),
        _ => {}
    }
    match map.get("displayMsg") {
        Some(Value::Object(d)) => {
            if let Some(Value::String(s)) = d.get("zh") {
                if !s.is_empty() {
                    parts.push(s.clone());
                }
            }
            if let Some(Value::String(s)) = d.get("en") {
                if !s.is_empty() {
                    parts.push(s.clone());
                }
            }
        }
        Some(Value::String(s)) if !s.is_empty() => parts.push(s.clone()),
        _ => {}
    }
    parts.join(" ").trim().to_owned()
}

pub fn is_rate_limit_signal(status_code: Option<u16>, err_text: &str) -> bool {
    if let Ok(ref data @ Value::Object(_)) = serde_json::from_str::<Value>(err_text) {
        if let Some(auth_code) = authoritative_code(data) {
            return RATE_LIMIT_CODES.contains(&auth_code.as_str());
        }
        if find_code_anywhere(data, RATE_LIMIT_CODES) {
            return true;
        }
        let msg = rate_limit_semantic_msg(data);
        return rate_limit_phrase_hit(&msg, true)
            || (status_code == Some(429) && msg.trim().is_empty());
    }
    if status_code == Some(429) {
        return true;
    }
    rate_limit_phrase_hit(err_text, false)
}

/// Extract exact UTC+8 reset timestamp from upstream messages (`将在 <datetime> UTC+8 重置`).
pub fn extract_reset_ms(err_text: &str) -> Option<(i64, String)> {
    let re = RATE_LIMIT_RESET_RE.as_ref()?;
    let caps = re.captures(err_text)?;
    let dt_str = caps.get(1)?.as_str();
    let naive = NaiveDateTime::parse_from_str(dt_str, "%Y-%m-%d %H:%M:%S").ok()?;
    let tz8 = FixedOffset::east_opt(8 * 3600)?;
    let dt = tz8.from_local_datetime(&naive).single()?;
    Some((dt.timestamp_millis(), dt_str[11..].to_owned()))
}

/// Compute next UTC+8 daily reset boundary (`hour:00:00`).
pub fn next_day_reset_ms(hour: u32) -> (i64, String) {
    let utc8_offset = ChronoDuration::hours(8);
    let now_utc8 = Utc::now() + utc8_offset;
    let time = chrono::NaiveTime::from_hms_opt(hour, 0, 0).unwrap_or_default();
    let mut nxt_date = now_utc8.date_naive() + ChronoDuration::days(1);
    let mut nxt_naive = nxt_date.and_time(time);
    if nxt_naive <= now_utc8.naive_utc() {
        nxt_date += ChronoDuration::days(1);
        nxt_naive = nxt_date.and_time(time);
    }
    let formatted = nxt_naive.format("%Y-%m-%d %H:%M:%S").to_string();
    let ts_ms = (nxt_naive - utc8_offset).and_utc().timestamp_millis();
    (ts_ms, formatted)
}

pub fn credit_exhausted_reset(err_text: &str) -> (i64, String) {
    extract_reset_ms(err_text).unwrap_or_else(|| next_day_reset_ms(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_three_way_11140_and_authoritative_top_level_codes() {
        assert_eq!(
            classify_11140(400, r#"{"code":11140,"msg":"内容未通过安全审核，请调整后重试"}"#),
            Class11140::Content
        );
        assert_eq!(
            classify_11140(400, r#"{"code":11140,"msg":"账号存在异常行为，已被限制使用"}"#),
            Class11140::AccountRestricted
        );
        assert_eq!(
            classify_11140(400, r#"{"code":11140,"msg":"The model provider is rate-limiting requests."}"#),
            Class11140::ModelRate
        );
        assert!(!is_rate_limit_signal(
            Some(429),
            r#"{"code":11102,"msg":"model unavailable","details":{"code":6004}}"#
        ));
        assert!(is_rate_limit_signal(
            Some(400),
            r#"{"code":6004,"msg":"使用量已超出频率限制"}"#
        ));
        assert!(is_rate_limit_signal(
            Some(400),
            r#"{"code":14024,"msg":"model pool usage limit exceeded"}"#
        ));
        assert!(is_rate_limit_signal(
            Some(429),
            r#"{"code":14024,"msg":"UsageLimitExceededModelPool"}"#
        ));
        assert!(!is_credit_exhausted_signal(
            Some(429),
            r#"{"code":14024,"msg":"UsageLimitExceededModelPool"}"#
        ));
        assert!(!is_account_fault_signal(
            Some(429),
            r#"{"code":14024,"msg":"UsageLimitExceededModelPool"}"#
        ));
        assert!(!REQUEST_RATE_CODES.contains(&"14024"));
        assert!(is_credit_exhausted_signal(
            Some(403),
            r#"{"error":{"data":{"code":14018,"msg":"credit exhausted"}}}"#
        ));
        assert!(!is_credit_exhausted_signal(
            Some(429),
            r#"{"msg":"model usage limit exceeded"}"#
        ));
        assert!(is_account_fault_signal(
            Some(429),
            r#"{"error":{"data":{"code":14017}}}"#
        ));
        assert!(!is_rate_limit_signal(
            Some(502),
            "<html>502 Bad Gateway upstream 429 error</html>"
        ));
        let (ms, hhmmss) = extract_reset_ms("将在 2026-09-13 20:28:49 UTC+8 重置").unwrap();
        assert_eq!(hhmmss, "20:28:49");
        assert!(ms > 0);
    }

    #[test]
    fn http_429_beats_phrase_credit_exhausted_and_tolerant_code_extracts_malformed_json() {
        // HTTP 429 with generic "quota exceeded" phrase must stay soft rate-limit, not hard credit cooldown.
        assert!(!is_credit_exhausted_signal(
            Some(429),
            r#"{"msg":"quota exceeded temporarily"}"#
        ));
        assert!(!is_credit_exhausted_signal(Some(429), "quota exceeded"));
        // Authoritative credit-exhausted code still wins even on 429.
        assert!(is_credit_exhausted_signal(
            Some(429),
            r#"{"code":14018,"msg":"credits exhausted"}"#
        ));
        // 403 phrase fallback stays intact.
        assert!(is_credit_exhausted_signal(
            Some(403),
            r#"{"msg":"credits exhausted"}"#
        ));
        // Tolerant regex parses malformed JSON business code without quotes.
        assert_eq!(
            upstream_error_code(r#"{invalid "code": 11-128, "msg":"missing conv"}"#),
            Some(Value::String("11-128".to_owned()))
        );
        assert_eq!(
            upstream_error_code(r#"{invalid "code": 14003}"#),
            Some(Value::Number(14003.into()))
        );
        // Gateway HTML vs WAF 403 vs business JSON 403.
        assert!(is_gateway_auth_html(
            401,
            "<html><title>401 Authorization Required</title><body>openresty</body></html>"
        ));
        assert!(is_gateway_auth_html(
            403,
            "<html><head><title>403 Forbidden</title></head><body>nginx</body></html>"
        ));
        assert!(!is_gateway_auth_html(
            403,
            r#"{"code":14018,"msg":"openresty credits exhausted"}"#
        ));
        assert!(is_waf_block(403, "<html><body>Access denied by edge WAF</body></html>"));
        assert!(!is_waf_block(
            403,
            "<html><title>403 Forbidden</title><body>nginx</body></html>"
        ));
        assert!(!is_waf_block(403, r#"{"code":14018,"msg":"no credits"}"#));
        assert!(!is_waf_block(429, "Access denied"));

        // Retry-After seconds and HTTP-date parsing.
        let mut h_sec = http::HeaderMap::new();
        h_sec.insert("retry-after", http::HeaderValue::from_static("45"));
        assert_eq!(parse_retry_after_secs(&h_sec), Some(45.0));
        let mut h_zero = http::HeaderMap::new();
        h_zero.insert("retry-after", http::HeaderValue::from_static("0"));
        assert_eq!(parse_retry_after_secs(&h_zero), Some(1.0));
        let mut h_bad = http::HeaderMap::new();
        h_bad.insert("retry-after", http::HeaderValue::from_static("not-a-date"));
        assert_eq!(parse_retry_after_secs(&h_bad), None);
        let future = (Utc::now() + ChronoDuration::seconds(90)).to_rfc2822();
        let mut h_dt = http::HeaderMap::new();
        h_dt.insert("retry-after", http::HeaderValue::from_str(&future).unwrap());
        let parsed = parse_retry_after_secs(&h_dt).expect("HTTP-date should parse");
        assert!((80.0..=95.0).contains(&parsed), "unexpected parsed Retry-After: {parsed}");
    }

    #[test]
    fn classify_11140_scans_display_tips_and_excludes_rate_limit_markers() {
        assert_eq!(
            classify_11140(
                400,
                r#"{"code":11140,"msg":"denied","displayTips":"Account has been restricted"}"#
            ),
            Class11140::AccountRestricted
        );
        assert_eq!(
            classify_11140(
                400,
                r#"{"code":11140,"msg":"账号异常","displayTips":"too many requests, please retry"}"#
            ),
            Class11140::ModelRate
        );
        assert_eq!(
            classify_11140(400, r#"{"code":11140,"msg":"账户受限，请联系客服"}"#),
            Class11140::AccountRestricted
        );
        assert_eq!(
            classify_11140(400, r#"{"code":11140,"msg":"usage limit exceeded"}"#),
            Class11140::ModelRate
        );
    }
}

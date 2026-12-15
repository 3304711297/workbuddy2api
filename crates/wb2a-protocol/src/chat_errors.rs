use crate::chat::{abnormal_finish_error_json, is_error_finish_reason};
use crate::error::ProtocolError;
use serde_json::{json, Map, Value};

pub const CODE_SEARCH_BUDGET: usize = 200;

fn value_as_trimmed_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Extract top-level authoritative numeric business code (excluding `"0"`, empty, bool, or placeholders like `"unknown"`).
pub fn authoritative_code(data: &Value) -> Option<String> {
    let map = data.as_object()?;
    let code = map.get("code")?;
    if code.is_null() || code.is_boolean() {
        return None;
    }
    let s = value_as_trimmed_string(code)?;
    if s.is_empty() || s == "0" {
        return None;
    }
    let digits = s.strip_prefix('-').unwrap_or(&s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(s)
}

/// Bounded recursive search for nested `"code"` matching `wanted`.
pub fn find_code_anywhere(obj: &Value, wanted: &[&str]) -> bool {
    let mut stack: Vec<&Value> = vec![obj];
    let mut remaining = CODE_SEARCH_BUDGET;
    while let Some(cur) = stack.pop() {
        if remaining == 0 {
            return false;
        }
        remaining -= 1;
        match cur {
            Value::Object(map) => {
                if let Some(code_val) = map.get("code") {
                    if !code_val.is_null() && !code_val.is_boolean() {
                        if let Some(s) = value_as_trimmed_string(code_val) {
                            if wanted.contains(&s.as_str()) {
                                return true;
                            }
                        }
                    }
                }
                for v in map.values() {
                    if matches!(v, Value::Object(_) | Value::Array(_)) {
                        stack.push(v);
                    }
                }
            }
            Value::Array(arr) => {
                for v in arr {
                    if matches!(v, Value::Object(_) | Value::Array(_)) {
                        stack.push(v);
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// Detect HTTP 200 in-band SSE error frames when `choices` is absent/empty.
pub fn extract_sse_error_frame(obj: &Value) -> Option<String> {
    let map = obj.as_object()?;
    let has_choices = match map.get("choices") {
        Some(Value::Array(a)) => !a.is_empty(),
        _ => false,
    };
    if has_choices {
        return None;
    }
    if map.get("error").is_some_and(Value::is_object) {
        return serde_json::to_string(obj).ok();
    }
    if let Some(code) = map.get("code") {
        if !code.is_null() && !code.is_boolean() {
            if let Some(s) = value_as_trimmed_string(code) {
                if !s.is_empty() && s != "0" {
                    let has_msg_key = ["msg", "message", "displayMsg"]
                        .iter()
                        .any(|k| map.contains_key(*k));
                    if has_msg_key || authoritative_code(obj).is_some() {
                        return serde_json::to_string(obj).ok();
                    }
                }
            }
        }
    }
    None
}

/// Parse an HTTP 200 non-SSE body: only full `chat.completion` with non-empty `choices` succeeds.
pub fn parse_non_sse_body(text: &str, model: Option<&str>) -> Result<Value, ProtocolError> {
    let snippet = text.trim();
    if snippet.is_empty() {
        return Err(ProtocolError::UpstreamInBand {
            status: 200,
            raw: "(empty body)".to_string(),
        });
    }
    let Ok(mut data) = serde_json::from_str::<Value>(snippet) else {
        return Err(ProtocolError::UpstreamInBand {
            status: 200,
            raw: snippet.to_string(),
        });
    };
    if let Some(choices) = data
        .get("choices")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        if let Some(abn) = choices
            .iter()
            .find(|c| is_error_finish_reason(c.get("finish_reason")))
        {
            let fr = abn
                .get("finish_reason")
                .and_then(Value::as_str)
                .unwrap_or("error");
            return Err(ProtocolError::UpstreamInBand {
                status: 200,
                raw: abnormal_finish_error_json(fr),
            });
        }
        if let Some(obj) = data.as_object_mut() {
            if !obj.contains_key("model") {
                obj.insert(
                    "model".into(),
                    Value::String(model.filter(|m| !m.is_empty()).unwrap_or("unknown").to_string()),
                );
            }
        }
        return Ok(data);
    }
    Err(ProtocolError::UpstreamInBand {
        status: 200,
        raw: snippet.to_string(),
    })
}

fn code_equals_11140(code: &Value) -> bool {
    value_as_trimmed_string(code).as_deref() == Some("11140")
}

fn extract_msg_field(map: &Map<String, Value>) -> String {
    map.get("msg")
        .or_else(|| map.get("message"))
        .and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Null => None,
            other => Some(other.to_string()),
        })
        .unwrap_or_default()
}

/// Normalize an upstream error payload into canonical OpenAI `{"error": {...}}` JSON.
pub fn openai_error_body(raw: &[u8], status: u16) -> Value {
    let parsed: Option<Value> = serde_json::from_slice(raw).ok();
    if let Some(Value::Object(ref map)) = parsed {
        if map.get("error").is_some_and(Value::is_object) {
            return Value::Object(map.clone());
        }
        let code = map.get("code");
        let msg = extract_msg_field(map);
        if code.is_some_and(code_equals_11140) {
            let reason = if msg.is_empty() {
                "请调整提示词后重试"
            } else {
                msg.as_str()
            };
            return json!({
                "error": {
                    "message": format!("上游内容安全审核未通过 (11140): {reason}"),
                    "type": "invalid_request_error",
                    "code": 11140,
                }
            });
        }
        let disp_msg = map
            .get("displayMsg")
            .and_then(Value::as_object)
            .and_then(|d| {
                ["zh", "zh-hant", "en"]
                    .iter()
                    .find_map(|k| d.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
            })
            .unwrap_or("");
        let fallback_status = format!("upstream error (HTTP {status})");
        let text = if !disp_msg.is_empty() {
            disp_msg.to_string()
        } else if !msg.is_empty() {
            msg.clone()
        } else {
            fallback_status
        };
        let mut err = Map::new();
        err.insert("message".into(), Value::String(text.clone()));
        err.insert(
            "type".into(),
            Value::String(
                if status == 400 {
                    "invalid_request_error"
                } else {
                    "upstream_error"
                }
                .to_string(),
            ),
        );
        if let Some(c) = code.filter(|v| !v.is_null()) {
            err.insert("code".into(), c.clone());
        }
        if !msg.is_empty() && msg != text {
            err.insert("upstream_message".into(), Value::String(msg));
        }
        return json!({ "error": err });
    }
    let text: String = String::from_utf8_lossy(raw).chars().take(500).collect();
    let message = if text.is_empty() {
        format!("upstream error (HTTP {status})")
    } else {
        text
    };
    json!({
        "error": {
            "message": message,
            "type": "upstream_error",
            "code": status,
        }
    })
}

/// Official Anthropic error type mapping by HTTP status.
pub fn anthropic_error_type(status: u16) -> &'static str {
    match status {
        400 | 422 => "invalid_request_error",
        401 => "authentication_error",
        402 => "billing_error",
        403 => "permission_error",
        404 => "not_found_error",
        409 => "conflict_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        500 | 502 | 503 => "api_error",
        504 => "timeout_error",
        529 => "overloaded_error",
        400..=499 => "invalid_request_error",
        _ => "api_error",
    }
}

/// Normalize upstream error into Anthropic `{"type": "error", "error": {...}}`.
pub fn anthropic_error_body(raw: &[u8], status: u16) -> Value {
    let openai = openai_error_body(raw, status);
    let inner = openai.get("error").and_then(Value::as_object);
    let mut err = Map::new();
    err.insert(
        "type".into(),
        Value::String(anthropic_error_type(status).to_string()),
    );
    if let Some(msg) = inner.and_then(|m| m.get("message")) {
        err.insert("message".into(), msg.clone());
    }
    if let Some(code) = inner.and_then(|m| m.get("code")) {
        err.insert("code".into(), code.clone());
    }
    json!({
        "type": "error",
        "error": err,
    })
}

/// Normalize raw error bytes for SSE error frame emission, including 11140 content moderation rewriting.
pub fn safe_err_raw(raw: &[u8], status: u16) -> Value {
    if let Ok(data) = serde_json::from_slice::<Value>(raw) {
        if let Some(map) = data.as_object() {
            let code = map.get("code");
            let msg = extract_msg_field(map);
            let is_11140 = if let Some(c) = code.filter(|v| !v.is_null()) {
                code_equals_11140(c)
            } else {
                msg.contains("内容未通过安全审核")
                    || msg.contains("未通过安全审核")
                    || msg.to_ascii_lowercase().contains("request illegal")
            };
            if is_11140 {
                let reason = if msg.is_empty() {
                    "请调整提示词后重试"
                } else {
                    msg.as_str()
                };
                return json!({
                    "error": {
                        "message": format!("上游内容安全审核未通过 (11140): {reason}"),
                        "type": "invalid_request_error",
                        "code": 11140,
                    }
                });
            }
        }
        return data;
    }
    let text: String = String::from_utf8_lossy(raw).chars().take(500).collect();
    if text.contains("11140")
        || text.contains("内容未通过安全审核")
        || text.to_ascii_lowercase().contains("request illegal")
    {
        return json!({
            "error": {
                "message": "上游内容安全审核未通过 (11140)，请调整提示词后重试",
                "type": "invalid_request_error",
                "code": 11140,
            }
        });
    }
    json!({
        "error": {
            "message": text,
            "type": "upstream_error",
            "code": status,
        }
    })
}

pub fn sse_error_event(raw: &[u8], status: u16) -> Vec<u8> {
    let payload = safe_err_raw(raw, status);
    let encoded = serde_json::to_string(&payload).unwrap_or_else(|_| {
        format!(r#"{{"error":{{"message":"upstream error","type":"upstream_error","code":{status}}}}}"#)
    });
    format!("data: {encoded}\n\n").into_bytes()
}

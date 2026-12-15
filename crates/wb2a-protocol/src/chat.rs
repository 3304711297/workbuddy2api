pub use crate::chat_errors::{
    anthropic_error_body, anthropic_error_type, authoritative_code, extract_sse_error_frame,
    find_code_anywhere, openai_error_body, parse_non_sse_body, safe_err_raw, sse_error_event,
    CODE_SEARCH_BUDGET,
};
pub use crate::pseudo_stream::build_pseudo_stream_chunks;
pub use crate::schema::{harden_schema_keywords, harden_tools_schema};

use crate::error::ProtocolError;
use crate::usage::usage_int;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use wb2a_types::accounts::is_intl_domain;

pub const MAX_CHAT_OUTPUT_LIMIT: i64 = (1 << 53) - 1;
pub const INTL_FALLBACK_SYSTEM: &str =
    "Follow the user's instructions and respond in the language they use.";

/// Validate `max_tokens` and `max_completion_tokens`, collapsing them to upstream `max_tokens`.
pub fn resolve_chat_output_limit(payload: &Map<String, Value>) -> Result<Option<i64>, ProtocolError> {
    let mut limit: Option<i64> = None;
    for param in ["max_tokens", "max_completion_tokens"] {
        let Some(val) = payload.get(param) else {
            continue;
        };
        if val.is_null() {
            continue;
        }
        let int_val = val
            .as_i64()
            .filter(|_| !val.is_boolean() && !val.is_f64())
            .filter(|&v| (1..=MAX_CHAT_OUTPUT_LIMIT).contains(&v));
        let Some(v) = int_val else {
            return Err(ProtocolError::Validation {
                param: Some(param.to_string()),
                message: format!("{param} must be an integer between 1 and {MAX_CHAT_OUTPUT_LIMIT}"),
            });
        };
        if let Some(prev) = limit {
            if prev != v {
                return Err(ProtocolError::Validation {
                    param: Some(param.to_string()),
                    message: "max_tokens and max_completion_tokens must match when both are provided"
                        .to_string(),
                });
            }
        }
        limit = Some(v);
    }
    Ok(limit)
}

pub fn normalize_finish_reason(value: Option<&Value>) -> String {
    let Some(v) = value else {
        return String::new();
    };
    let raw = match v {
        Value::Null => return String::new(),
        Value::String(s) => s.as_str().to_string(),
        other => other.to_string(),
    };
    raw.trim().to_ascii_lowercase().replace('-', "_")
}

/// Return whether an upstream `finish_reason` signals abnormal termination.
pub fn is_error_finish_reason(value: Option<&Value>) -> bool {
    matches!(
        normalize_finish_reason(value).as_str(),
        "error" | "abort" | "aborted" | "network_error"
    )
}

/// Build a canonical OpenAI-shaped in-band JSON error payload for abnormal `finish_reason`.
pub fn abnormal_finish_error_json(reason: &str) -> String {
    let label: String = reason.trim().chars().take(64).collect();
    let label = if label.is_empty() { "error" } else { label.as_str() };
    json!({
        "error": {
            "message": format!("upstream stream aborted (finish_reason={label})"),
            "type": "upstream_error",
            "code": "upstream_aborted",
        }
    })
    .to_string()
}

/// Merge cumulative upstream `usage` fields without letting lower/empty totals clobber tokens.
pub fn merge_usage_object(dst: &mut Map<String, Value>, src: &Map<String, Value>) {
    if src.is_empty() {
        return;
    }
    let new_total = usage_int(src.get("total_tokens"));
    let old_total = usage_int(dst.get("total_tokens"));
    let should_merge = match (old_total, new_total) {
        (_, None) | (None, Some(_)) => true,
        (Some(old), Some(new)) => new >= old,
    };
    if should_merge {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
}

/// Detect empty/false content-filter refusals eligible for single same-account retry.
pub fn is_blank_refusal(result: &Value) -> bool {
    let Some(choices) = result.get("choices").and_then(Value::as_array) else {
        return false;
    };
    let Some(choice) = choices.first().and_then(Value::as_object) else {
        return false;
    };
    if normalize_finish_reason(choice.get("finish_reason")) != "content_filter" {
        return false;
    }
    let Some(msg) = choice.get("message").and_then(Value::as_object) else {
        return false;
    };
    if msg
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return false;
    }

    let Some(usage) = result.get("usage").and_then(Value::as_object) else {
        return false;
    };
    let total = match usage_int(usage.get("total_tokens")) {
        Some(t) => t,
        None => {
            let pt = usage_int(usage.get("prompt_tokens"));
            let ct = usage_int(usage.get("completion_tokens"));
            if pt.is_none() && ct.is_none() {
                return false;
            }
            pt.unwrap_or(0) + ct.unwrap_or(0)
        }
    };
    if total != 0 {
        return false;
    }

    for k in [
        "prompt_tokens",
        "completion_tokens",
        "input_tokens",
        "output_tokens",
    ] {
        if usage_int(usage.get(k)).is_some_and(|v| v != 0) {
            return false;
        }
    }
    for detail_key in ["completion_tokens_details", "prompt_tokens_details"] {
        if let Some(detail) = usage.get(detail_key).and_then(Value::as_object) {
            if usage_int(detail.get("reasoning_tokens")).is_some_and(|v| v != 0) {
                return false;
            }
        }
    }

    let text_len = match msg.get("content") {
        None | Some(Value::Null) => 0,
        Some(Value::String(s)) => s.chars().count(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|b| b.as_object()?.get("text")?.as_str())
            .map(|s| s.chars().count())
            .sum(),
        Some(other) => other.to_string().chars().count(),
    };
    text_len <= 200
}

fn content_has_nonempty(content: Option<&Value>) -> bool {
    let Some(val) = content else {
        return false;
    };
    match val {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(arr) => arr.iter().any(|blk| match blk {
            Value::String(s) => !s.trim().is_empty(),
            Value::Object(obj) => {
                let btype = obj
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if matches!(btype.as_str(), "text" | "input_text" | "output_text" | "") {
                    obj.get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                } else {
                    true
                }
            }
            _ => false,
        }),
        Value::Bool(b) => *b,
        _ => true,
    }
}

/// International realm requires message[0] to be a non-empty `system` message.
pub fn ensure_intl_system(body: &mut Value, domain: &str) {
    if !is_intl_domain(domain) {
        return;
    }
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    if messages.is_empty() {
        return;
    }
    if let Some(first_obj) = messages.first_mut().and_then(Value::as_object_mut) {
        let is_sys = first_obj
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| r.trim().eq_ignore_ascii_case("system"));
        if is_sys {
            if !content_has_nonempty(first_obj.get("content")) {
                first_obj.insert("content".into(), Value::String(INTL_FALLBACK_SYSTEM.to_string()));
            }
            return;
        }
    }
    messages.insert(
        0,
        json!({ "role": "system", "content": INTL_FALLBACK_SYSTEM }),
    );
}

/// Normalize streaming `tool_call.index` values (numbers, strings, negatives, bool -> 0).
pub fn normalize_tool_call_index(val: Option<&Value>) -> usize {
    let Some(v) = val else {
        return 0;
    };
    match v {
        Value::Bool(_) | Value::Null => 0,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                usize::try_from(i).unwrap_or(0)
            } else if let Some(u) = n.as_u64() {
                usize::try_from(u).unwrap_or(0)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && f >= 0.0 && f <= (usize::MAX as f64) {
                    f as usize
                } else {
                    0
                }
            } else {
                0
            }
        }
        Value::String(s) => s
            .trim()
            .parse::<isize>()
            .ok()
            .filter(|&n| n >= 0)
            .map(|n| n as usize)
            .unwrap_or(0),
        _ => 0,
    }
}

/// Resolve slot index for a streaming `tool_call` delta: explicit `index` -> match by `id` -> next slot.
pub fn resolve_tool_slot_key<T>(
    slots: &BTreeMap<usize, T>,
    id_of: impl Fn(&T) -> Option<&str>,
    tc: &Value,
) -> usize {
    if let Some(idx_val) = tc.get("index").filter(|v| !v.is_null()) {
        return normalize_tool_call_index(Some(idx_val));
    }
    if let Some(tc_id) = tc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        for (k, slot) in slots {
            if id_of(slot) == Some(tc_id) {
                return *k;
            }
        }
        return slots.keys().max().map_or(0, |m| m + 1);
    }
    slots.keys().max().copied().unwrap_or(0)
}

/// Validate aggregated `tool_calls` before returning to client or re-streaming.
pub fn validate_tool_calls(tool_calls: Option<&Value>) -> Result<(), String> {
    let Some(tcs) = tool_calls.and_then(Value::as_array) else {
        return Ok(());
    };
    for (i, tc) in tcs.iter().enumerate() {
        let Some(obj) = tc.as_object() else {
            return Err(format!("tool_calls[{i}] 不是 object"));
        };
        let fn_obj = obj.get("function").and_then(Value::as_object);
        let name = fn_obj
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if name.trim().is_empty() {
            return Err(format!("tool_calls[{i}].name 为空或缺失"));
        }
        if let Some(args_val) = fn_obj.and_then(|f| f.get("arguments")).filter(|v| !v.is_null()) {
            let args_str = match args_val {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            if !args_str.trim().is_empty() {
                let parsed: Value = serde_json::from_str(&args_str).map_err(|e| {
                    let snippet: String = args_str.chars().take(100).collect();
                    format!("tool_calls[{i}].arguments 不是有效 JSON ({e}): {snippet:?}")
                })?;
                if !parsed.is_object() {
                    let snippet: String = args_str.chars().take(100).collect();
                    return Err(format!(
                        "tool_calls[{i}].arguments 必须为 JSON object: {snippet:?}"
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_chat_output_limit_validates_types_bounds_and_mismatch() {
        let p_ok = json!({ "max_tokens": 1024, "max_completion_tokens": 1024 });
        assert_eq!(resolve_chat_output_limit(p_ok.as_object().unwrap()).unwrap(), Some(1024));

        let p_bool = json!({ "max_tokens": true });
        assert!(resolve_chat_output_limit(p_bool.as_object().unwrap()).is_err());

        let p_mismatch = json!({ "max_tokens": 100, "max_completion_tokens": 200 });
        assert!(resolve_chat_output_limit(p_mismatch.as_object().unwrap()).is_err());
    }

    #[test]
    fn blank_refusal_and_inband_error_and_intl_system_rules() {
        let refusal = json!({
            "choices": [{ "finish_reason": "content-filter", "message": { "role": "assistant", "content": "Sorry." } }],
            "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 }
        });
        assert!(is_blank_refusal(&refusal));

        let contradiction = json!({
            "choices": [{ "finish_reason": "content_filter", "message": { "role": "assistant", "content": "No" } }],
            "usage": { "prompt_tokens": 12, "completion_tokens": 0, "total_tokens": 0 }
        });
        assert!(!is_blank_refusal(&contradiction));

        let mut intl_req = json!({ "messages": [{ "role": "user", "content": "hi" }] });
        ensure_intl_system(&mut intl_req, "www.workbuddy.ai");
        assert_eq!(intl_req["messages"][0]["role"], "system");

        let mut slots = BTreeMap::new();
        slots.insert(0usize, Some("call_a".to_string()));
        slots.insert(1usize, Some("call_b".to_string()));
        assert_eq!(
            resolve_tool_slot_key(&slots, |v| v.as_deref(), &json!({ "index": "1" })),
            1
        );
        assert_eq!(
            resolve_tool_slot_key(&slots, |v| v.as_deref(), &json!({ "id": "call_a" })),
            0
        );
        assert_eq!(
            resolve_tool_slot_key(&slots, |v| v.as_deref(), &json!({ "id": "call_c" })),
            2
        );

        let err_frame = json!({ "code": 11140, "msg": "内容未通过安全审核" });
        assert!(extract_sse_error_frame(&err_frame).is_some());
        let anthropic_err = anthropic_error_body(b"rate limited", 429);
        assert_eq!(anthropic_err["error"]["type"], "rate_limit_error");
        assert!(validate_tool_calls(Some(&json!([
            { "id": "c1", "function": { "name": "bash", "arguments": "{\"cmd\":\"ls\"}" } }
        ])))
        .is_ok());
        assert!(parse_non_sse_body(r#"{"code":11102,"msg":"bad"}"#, Some("auto")).is_err());
        assert!(parse_non_sse_body(
            r#"{"choices":[{"message":{"role":"assistant","content":"partial"},"finish_reason":"abort"}]}"#,
            Some("auto")
        )
        .is_err());
    }
}

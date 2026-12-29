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
use std::collections::{BTreeMap, HashSet};
use wb2a_types::accounts::is_intl_domain;

pub const MAX_CHAT_OUTPUT_LIMIT: i64 = (1 << 53) - 1;
pub const INTL_FALLBACK_SYSTEM: &str =
    "Follow the user's instructions and respond in the language they use.";
/// Neutral ~270-token behavioral prompt (MIT, karminski/deepseek-v4.1-flash-1214-issue-pov)
/// used when opting into short-system padding for affected DeepSeek Flash models.
pub const DEEPSEEK_SYSTEM_PAD: &str = "You are a helpful assistant. Reply in a clear and friendly way. Stay on the topic the user raised. Use plain language and complete sentences. Give accurate information when it is known. Ask a short follow-up when a needed detail is missing. Keep a calm and practical tone. Organize longer answers into short paragraphs. Prefer concrete examples over vague advice. State assumptions when the request is underspecified. Correct mistakes plainly if the user points them out. Keep the reply focused on one request at a time. Use everyday words instead of jargon. Offer a brief summary at the end of a long answer. Number steps when the user asks for a procedure. Leave out unrelated background. Be polite without adding filler. Match the user's language. Keep punctuation ordinary. Do not invent citations or quotations. Say so when a fact is uncertain. Keep code examples small when the user asks for code. Explain a technical term the first time it appears. Use a neutral and respectful tone. Answer the question that was asked before adding extras. Break a long list into groups. Preserve names and numbers the user supplied. Avoid repeating the question back at length. Start with the result, then add detail. Keep each paragraph on a single idea. Stay consistent with earlier replies in the same chat. Prefer the simplest solution that meets the request. Be direct.";
/// Minimum estimated token count for leading `system`/`developer` block before padding triggers.
pub const DEEPSEEK_MIN_SYSTEM_TOKENS: usize = 270;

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

/// Normalize missing, `null`, or empty-array `messages[].content` to `""`.
/// Upstream rejects those forms with HTTP 400 `code=4001 param is invalid`,
/// while accepting `content: ""` across roles.
pub fn normalize_message_content(messages: &mut [Value]) -> bool {
    let mut changed = false;
    for msg in messages {
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        let needs_empty = match obj.get("content") {
            None | Some(Value::Null) => true,
            Some(Value::Array(arr)) => arr.is_empty(),
            _ => false,
        };
        if needs_empty {
            obj.insert("content".into(), Value::String(String::new()));
            changed = true;
        }
    }
    changed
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

/// Affected DeepSeek Flash models verified to exhibit the 1214 short-system collapse.
pub fn needs_deepseek_system_padding(model: &str) -> bool {
    matches!(
        model.trim().to_ascii_lowercase().as_str(),
        "deepseek-v4.1-flash" | "deepseek-v4.1-flash-sg" | "deepseek-v4-flash"
    )
}

fn estimate_prompt_tokens(text: &str) -> usize {
    // Conservative lower-bound estimate calibrated against DeepSeek's tokenizer:
    // plain English prose averages ~5.3 chars/token (1430 chars ~= 270 tokens),
    // and CJK averages ~1.5-2 chars/token.
    let mut ascii = 0usize;
    let mut non_ascii = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            non_ascii += 1;
        }
    }
    ascii / 5 + non_ascii / 2
}

fn collect_message_text(content: Option<&Value>, out: &mut String) {
    let Some(val) = content else {
        return;
    };
    match val {
        Value::String(s) => {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(s);
        }
        Value::Array(arr) => {
            for blk in arr {
                match blk {
                    Value::String(s) => {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(s);
                    }
                    Value::Object(obj) => {
                        let btype = obj
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase();
                        if matches!(btype.as_str(), "text" | "input_text" | "output_text" | "") {
                            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                                if !out.is_empty() {
                                    out.push('\n');
                                }
                                out.push_str(t);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Append a neutral ~270-token `system` message after the leading contiguous
/// `system`/`developer` block when targeting affected DeepSeek Flash models with
/// a missing or short system prompt.
///
/// Design borrows the non-destructive `Append` insertion point from
/// `misakano7545/workbuddy2api-panel` (MIT) and idempotency/fail-open semantics
/// from `decolua/9router` (MIT): existing messages and multimodal parts stay
/// untouched, retries never duplicate the padding message, and malformed bodies
/// pass through unchanged.
pub fn ensure_deepseek_system_padding(body: &mut Value, model: &str) -> bool {
    if !needs_deepseek_system_padding(model) {
        return false;
    }
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };
    if messages.is_empty() {
        return false;
    }

    let mut insert_at = 0usize;
    let mut leading_text = String::new();
    for msg in messages.iter() {
        let Some(obj) = msg.as_object() else {
            break;
        };
        let is_sys = obj
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| {
                let role = r.trim();
                role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer")
            });
        if !is_sys {
            break;
        }
        let mut msg_text = String::new();
        collect_message_text(obj.get("content"), &mut msg_text);
        if msg_text.trim() == DEEPSEEK_SYSTEM_PAD
            || msg_text.split("\n\n").any(|seg| seg.trim() == DEEPSEEK_SYSTEM_PAD)
        {
            return false;
        }
        if !msg_text.is_empty() {
            if !leading_text.is_empty() {
                leading_text.push('\n');
            }
            leading_text.push_str(&msg_text);
        }
        insert_at += 1;
    }

    if estimate_prompt_tokens(&leading_text) >= DEEPSEEK_MIN_SYSTEM_TOKENS {
        return false;
    }

    messages.insert(
        insert_at,
        json!({ "role": "system", "content": DEEPSEEK_SYSTEM_PAD }),
    );
    true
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

fn has_nonempty_tool_calls(obj: &Map<String, Value>) -> bool {
    obj.get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|tcs| !tcs.is_empty())
}

fn assistant_tool_call_ids(msg: &Value) -> Option<HashSet<String>> {
    let obj = msg.as_object()?;
    if obj.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let tcs = obj.get("tool_calls").and_then(Value::as_array)?;
    if tcs.is_empty() {
        return None;
    }
    let ids: HashSet<String> = tcs
        .iter()
        .filter_map(|tc| tc.as_object())
        .filter_map(|tc| tc.get("id").and_then(Value::as_str))
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    (!ids.is_empty()).then_some(ids)
}

/// Reorder non-`tool` messages inserted between an `assistant[tool_calls]` message
/// and its matching `tool` result messages so matching results stay contiguous directly
/// after the assistant message, preserving relative order of both results and intervening
/// messages. Stops at the next `assistant[tool_calls]`, at a `user` turn boundary when no
/// result has been matched yet, or once all declared IDs in the batch are matched.
pub fn repack_tool_result_blocks(messages: &mut Vec<Value>) -> bool {
    if messages.len() < 3 {
        return false;
    }
    let len = messages.len();
    let mut out: Vec<Value> = Vec::with_capacity(len);
    let mut changed = false;
    let mut i = 0;

    while i < len {
        let Some(want) = assistant_tool_call_ids(&messages[i]) else {
            out.push(messages[i].clone());
            i += 1;
            continue;
        };

        out.push(messages[i].clone());
        i += 1;

        let mut results: Vec<Value> = Vec::new();
        let mut matched: HashSet<String> = HashSet::new();
        let mut between: Vec<Value> = Vec::new();
        let mut saw_non_tool = false;

        while i < len {
            let Some(mm) = messages[i].as_object() else {
                break;
            };
            let role = mm.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "tool" {
                let id = mm.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
                if !want.contains(id) {
                    between.push(messages[i].clone());
                    saw_non_tool = true;
                    i += 1;
                    continue;
                }
                results.push(messages[i].clone());
                matched.insert(id.to_owned());
                if saw_non_tool {
                    changed = true;
                }
                i += 1;
                if matched.len() == want.len() {
                    break;
                }
                continue;
            }
            if role == "assistant" && has_nonempty_tool_calls(mm) {
                break;
            }
            if results.is_empty() && role == "user" {
                break;
            }
            between.push(messages[i].clone());
            saw_non_tool = true;
            i += 1;
        }

        out.extend(results);
        out.extend(between);
    }

    if !changed {
        return false;
    }
    *messages = out;
    true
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

    fn mk_asst_calls(ids: &[&str]) -> Value {
        let tcs: Vec<Value> = ids
            .iter()
            .map(|id| json!({ "id": id, "type": "function", "function": { "name": "f", "arguments": "{}" } }))
            .collect();
        json!({ "role": "assistant", "content": "", "tool_calls": tcs })
    }

    fn mk_tool(id: &str) -> Value {
        json!({ "role": "tool", "tool_call_id": id, "content": format!("res-{id}") })
    }

    fn msg_sig(msgs: &[Value]) -> Vec<String> {
        msgs.iter()
            .map(|m| {
                let role = m.get("role").and_then(Value::as_str).unwrap_or("");
                if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
                    let ids: Vec<&str> = tcs
                        .iter()
                        .filter_map(|tc| tc.get("id").and_then(Value::as_str))
                        .collect();
                    format!("{role}.calls({})", ids.join(","))
                } else if role == "tool" {
                    let id = m.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
                    format!("tool({id})")
                } else {
                    let content = m.get("content").and_then(Value::as_str).unwrap_or("");
                    format!("{role}:{content}")
                }
            })
            .collect()
    }

    #[test]
    fn repack_tool_result_blocks_moves_inserted_system_and_developer_after_results() {
        // Case 1: system inserted before the first (and only) tool result (issue #419)
        let mut single = vec![
            mk_asst_calls(&["c00"]),
            json!({ "role": "system", "content": "hook" }),
            mk_tool("c00"),
        ];
        assert!(repack_tool_result_blocks(&mut single));
        assert_eq!(
            msg_sig(&single),
            vec!["assistant.calls(c00)", "tool(c00)", "system:hook"]
        );

        // Case 2: developer before first result + system between results preserve relative order
        let mut multi = vec![
            mk_asst_calls(&["c00", "c01"]),
            json!({ "role": "developer", "content": "a" }),
            mk_tool("c00"),
            json!({ "role": "system", "content": "b" }),
            mk_tool("c01"),
        ];
        assert!(repack_tool_result_blocks(&mut multi));
        assert_eq!(
            msg_sig(&multi),
            vec![
                "assistant.calls(c00,c01)",
                "tool(c00)",
                "tool(c01)",
                "developer:a",
                "system:b",
            ]
        );

        // Case 3: orphan tool result does not block following matching result, and is not dropped
        let mut orphan = vec![
            mk_asst_calls(&["c00", "c01"]),
            mk_tool("c00"),
            mk_tool("x99"),
            mk_tool("c01"),
        ];
        assert!(repack_tool_result_blocks(&mut orphan));
        assert_eq!(
            msg_sig(&orphan),
            vec!["assistant.calls(c00,c01)", "tool(c00)", "tool(c01)", "tool(x99)"]
        );

        // Case 4: duplicate matching result id does not pull a later turn's reused id
        let mut dup_stop = vec![
            mk_asst_calls(&["c00"]),
            json!({ "role": "system", "content": "a" }),
            mk_tool("c00"),
            json!({ "role": "system", "content": "b" }),
            mk_tool("c00"),
        ];
        assert!(repack_tool_result_blocks(&mut dup_stop));
        assert_eq!(
            msg_sig(&dup_stop),
            vec![
                "assistant.calls(c00)",
                "tool(c00)",
                "system:a",
                "system:b",
                "tool(c00)",
            ]
        );
    }

    #[test]
    fn repack_tool_result_blocks_respects_boundaries_and_preserves_valid_batches() {
        // User turn boundary before any matched result stops scan (avoids cross-turn id reuse)
        let mut user_boundary = vec![
            mk_asst_calls(&["c00"]),
            json!({ "role": "system", "content": "hook" }),
            json!({ "role": "user", "content": "next" }),
            mk_tool("c00"),
        ];
        let orig_user = user_boundary.clone();
        assert!(!repack_tool_result_blocks(&mut user_boundary));
        assert_eq!(user_boundary, orig_user);

        // Next assistant[tool_calls] group head is never swallowed; later group still repacks
        let mut next_head_untouched = vec![
            mk_asst_calls(&["c00"]),
            json!({ "role": "system", "content": "h1" }),
            mk_asst_calls(&["c01"]),
            mk_tool("c01"),
        ];
        let orig_next = next_head_untouched.clone();
        assert!(!repack_tool_result_blocks(&mut next_head_untouched));
        assert_eq!(next_head_untouched, orig_next);

        let mut second_group_repacked = vec![
            mk_asst_calls(&["c00"]),
            json!({ "role": "system", "content": "h1" }),
            mk_asst_calls(&["c01"]),
            json!({ "role": "system", "content": "h2" }),
            mk_tool("c01"),
        ];
        assert!(repack_tool_result_blocks(&mut second_group_repacked));
        assert_eq!(
            msg_sig(&second_group_repacked),
            vec![
                "assistant.calls(c00)",
                "system:h1",
                "assistant.calls(c01)",
                "tool(c01)",
                "system:h2",
            ]
        );

        // Already contiguous batch with trailing system/user stays untouched
        let mut valid = vec![
            mk_asst_calls(&["c00", "c01"]),
            mk_tool("c00"),
            mk_tool("c01"),
            json!({ "role": "system", "content": "after" }),
            json!({ "role": "user", "content": "next" }),
        ];
        let orig_valid = valid.clone();
        assert!(!repack_tool_result_blocks(&mut valid));
        assert_eq!(valid, orig_valid);

        // Empty tool_call ids are ignored without reordering
        let mut empty_id = vec![
            mk_asst_calls(&[""]),
            json!({ "role": "system", "content": "hook" }),
            mk_tool(""),
        ];
        let orig_empty = empty_id.clone();
        assert!(!repack_tool_result_blocks(&mut empty_id));
        assert_eq!(empty_id, orig_empty);
    }

    #[test]
    fn normalize_message_content_handles_missing_null_and_empty_array() {
        let mut msgs = vec![
            json!({ "role": "user", "content": null }),
            json!({ "role": "assistant" }),
            json!({ "role": "user", "content": [] }),
            json!({ "role": "user", "content": "hi" }),
            json!({ "role": "user", "content": [{ "type": "text", "text": "x" }] }),
            json!("not-an-object"),
        ];
        assert!(normalize_message_content(&mut msgs));
        assert_eq!(msgs[0]["content"], json!(""));
        assert_eq!(msgs[1]["content"], json!(""));
        assert_eq!(msgs[2]["content"], json!(""));
        assert_eq!(msgs[3]["content"], json!("hi"));
        assert_eq!(msgs[4]["content"], json!([{ "type": "text", "text": "x" }]));
        assert_eq!(msgs[5], json!("not-an-object"));
        assert!(!normalize_message_content(&mut msgs));
    }

    #[test]
    fn ensure_deepseek_system_padding_handles_models_thresholds_blocks_and_idempotency() {
        // Affected models without system prompt get padded at index 0
        for model in [
            "deepseek-v4.1-flash",
            "deepseek-v4.1-flash-sg",
            "deepseek-v4-flash",
            " DeepSeek-V4.1-Flash ",
        ] {
            let mut body = json!({
                "model": model,
                "messages": [{ "role": "user", "content": "Hi" }]
            });
            assert!(ensure_deepseek_system_padding(&mut body, model), "model={model}");
            let msgs = body["messages"].as_array().unwrap();
            assert_eq!(msgs.len(), 2);
            assert_eq!(msgs[0]["role"], json!("system"));
            assert_eq!(msgs[0]["content"], json!(DEEPSEEK_SYSTEM_PAD));
            assert_eq!(msgs[1]["content"], json!("Hi"));
            // Idempotent on retry
            assert!(!ensure_deepseek_system_padding(&mut body, model));
            assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        }

        // Unaffected models and empty/missing messages stay untouched
        for model in ["deepseek-v4-pro", "deepseek-v3-2-volc", "glm-5.3"] {
            let mut body = json!({
                "model": model,
                "messages": [{ "role": "user", "content": "Hi" }]
            });
            assert!(!ensure_deepseek_system_padding(&mut body, model));
            assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        }
        let mut empty = json!({ "model": "deepseek-v4.1-flash", "messages": [] });
        assert!(!ensure_deepseek_system_padding(&mut empty, "deepseek-v4.1-flash"));
        let mut missing = json!({ "model": "deepseek-v4.1-flash" });
        assert!(!ensure_deepseek_system_padding(&mut missing, "deepseek-v4.1-flash"));

        // Leading contiguous system/developer block is preserved verbatim; padding inserts after it
        let mut with_block = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                { "role": "system", "content": "You are a helpful assistant." },
                { "role": "developer", "content": [{ "type": "text", "text": "Reply concisely." }] },
                { "role": "user", "content": "Hi" },
                { "role": "system", "content": "mid-turn note" }
            ]
        });
        assert!(ensure_deepseek_system_padding(&mut with_block, "deepseek-v4.1-flash"));
        let msgs = with_block["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 5);
        assert_eq!(msgs[0]["content"], json!("You are a helpful assistant."));
        assert_eq!(msgs[1]["content"], json!([{ "type": "text", "text": "Reply concisely." }]));
        assert_eq!(msgs[2]["role"], json!("system"));
        assert_eq!(msgs[2]["content"], json!(DEEPSEEK_SYSTEM_PAD));
        assert_eq!(msgs[3]["content"], json!("Hi"));
        assert_eq!(msgs[4]["content"], json!("mid-turn note"));

        // 1,100 ASCII chars (~210 real DeepSeek tokens, below 270) still triggers padding
        let short_ish = "a".repeat(1100);
        let mut body_1100 = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                { "role": "system", "content": short_ish },
                { "role": "user", "content": "Hi" }
            ]
        });
        assert!(ensure_deepseek_system_padding(&mut body_1100, "deepseek-v4.1-flash"));

        // Long English (>= 1350 ASCII chars) and long Chinese (>= 540 CJK chars) stay untouched
        let long_en = "word ".repeat(300);
        let mut body_en = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                { "role": "system", "content": long_en },
                { "role": "user", "content": "Hi" }
            ]
        });
        assert!(!ensure_deepseek_system_padding(&mut body_en, "deepseek-v4.1-flash"));

        let long_zh = "请遵循以下规则并保持准确回答。".repeat(45);
        let mut body_zh = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                { "role": "system", "content": long_zh },
                { "role": "user", "content": "你好" }
            ]
        });
        assert!(!ensure_deepseek_system_padding(&mut body_zh, "deepseek-v4.1-flash"));

        // Embedded segment idempotency when client already carries the exact pad text
        let mut already_embedded = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                { "role": "system", "content": format!("Custom rule.\n\n{DEEPSEEK_SYSTEM_PAD}") },
                { "role": "user", "content": "Hi" }
            ]
        });
        assert!(!ensure_deepseek_system_padding(&mut already_embedded, "deepseek-v4.1-flash"));
    }
}

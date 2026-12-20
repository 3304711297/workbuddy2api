use crate::error::ProtocolError;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::sync::OnceLock;
use uuid::Uuid;

const MAX_CACHED_RESPONSES: usize = 256;

/// Thread-safe FIFO cache storing deep-cloned message histories by `response_id`.
#[derive(Debug, Default)]
pub struct ResponseHistoryStore {
    inner: Mutex<VecDeque<(String, Vec<Value>)>>,
}

impl ResponseHistoryStore {
    pub fn cache(&self, resp_id: &str, messages: Vec<Value>) {
        if resp_id.is_empty() || messages.is_empty() {
            return;
        }
        let cloned: Vec<Value> = messages.into_iter().collect();
        let mut guard = self.inner.lock();
        if let Some(pos) = guard.iter().position(|(id, _)| id == resp_id) {
            guard.remove(pos);
        }
        if guard.len() >= MAX_CACHED_RESPONSES {
            for _ in 0..32 {
                if guard.pop_front().is_none() {
                    break;
                }
            }
        }
        guard.push_back((resp_id.to_string(), cloned));
    }

    pub fn get(&self, resp_id: &str) -> Option<Vec<Value>> {
        let guard = self.inner.lock();
        guard
            .iter()
            .rev()
            .find(|(id, _)| id == resp_id)
            .map(|(_, msgs)| msgs.clone())
    }
}

static GLOBAL_HISTORY_STORE: OnceLock<ResponseHistoryStore> = OnceLock::new();

fn global_store() -> &'static ResponseHistoryStore {
    GLOBAL_HISTORY_STORE.get_or_init(ResponseHistoryStore::default)
}

pub fn cache_response_messages(resp_id: &str, messages: &[Value]) {
    global_store().cache(resp_id, messages.to_vec());
}

pub fn get_cached_response_messages(resp_id: &str) -> Option<Vec<Value>> {
    global_store().get(resp_id)
}

pub(crate) fn rand_id(prefix: &str) -> String {
    let hex = Uuid::new_v4().simple().to_string();
    format!("{prefix}{}", &hex[..24])
}

fn merge_reasoning(existing: &mut String, addition: &str) {
    if addition.is_empty() {
        return;
    }
    if existing.is_empty() {
        existing.push_str(addition);
    } else if existing != addition {
        existing.push('\n');
        existing.push_str(addition);
    }
}

fn extract_reasoning_text(item: &Map<String, Value>) -> String {
    if let Some(summary) = item.get("summary") {
        let mut text = String::new();
        match summary {
            Value::Array(arr) => {
                let parts: Vec<&str> = arr
                    .iter()
                    .filter_map(|p| match p {
                        Value::String(s) if !s.is_empty() => Some(s.as_str()),
                        Value::Object(obj) => obj
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty()),
                        _ => None,
                    })
                    .collect();
                text = parts.join("\n");
            }
            Value::String(s) => text = s.clone(),
            _ => {}
        }
        if !text.is_empty() {
            return text;
        }
    }
    match item.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|p| match p {
                    Value::String(s) => Some(s.as_str()),
                    Value::Object(obj) => {
                        let ptype = obj.get("type").and_then(Value::as_str).unwrap_or("");
                        if matches!(ptype, "reasoning_text" | "text" | "output_text" | "summary_text") {
                            obj.get("text").and_then(Value::as_str).filter(|s| !s.is_empty())
                        } else {
                            None
                        }
                    }
                    _ => None,
                })
                .collect();
            parts.join("\n")
        }
        _ => String::new(),
    }
}

fn image_url_part(item: &Map<String, Value>) -> Option<Value> {
    match item.get("image_url") {
        Some(Value::String(u)) => Some(json!({ "type": "image_url", "image_url": { "url": u } })),
        Some(Value::Object(iu)) => {
            if iu.contains_key("url") {
                Some(json!({ "type": "image_url", "image_url": iu }))
            } else if let Some(top_url) = item.get("url").and_then(Value::as_str) {
                let mut fixed = iu.clone();
                fixed.insert("url".into(), json!(top_url));
                Some(json!({ "type": "image_url", "image_url": fixed }))
            } else {
                Some(json!({ "type": "image_url", "image_url": iu }))
            }
        }
        _ => item
            .get("url")
            .and_then(Value::as_str)
            .map(|u| json!({ "type": "image_url", "image_url": { "url": u } })),
    }
}

fn extract_text_part(obj: &Map<String, Value>) -> Option<&str> {
    let ptype = obj.get("type").and_then(Value::as_str).unwrap_or("");
    if matches!(ptype, "input_text" | "text" | "output_text") {
        Some(obj.get("text").and_then(Value::as_str).unwrap_or(""))
    } else if ptype == "refusal" {
        Some(
            obj.get("refusal")
                .or_else(|| obj.get("text"))
                .and_then(Value::as_str)
                .unwrap_or(""),
        )
    } else {
        None
    }
}

fn extract_content(content: Option<&Value>) -> Value {
    let Some(val) = content else {
        return Value::String(String::new());
    };
    match val {
        Value::Null => Value::String(String::new()),
        Value::String(s) => Value::String(s.clone()),
        Value::Array(arr) => {
            let has_image = arr.iter().any(|p| {
                p.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "input_image" || t == "image_url")
            });
            if !has_image {
                let mut text = String::new();
                for p in arr {
                    match p {
                        Value::String(s) => text.push_str(s),
                        Value::Object(obj) => {
                            if let Some(t) = extract_text_part(obj) {
                                text.push_str(t);
                            }
                        }
                        _ => {}
                    }
                }
                return Value::String(text);
            }
            let mut result = Vec::new();
            for p in arr {
                match p {
                    Value::String(s) => result.push(json!({ "type": "text", "text": s })),
                    Value::Object(obj) => {
                        if let Some(t) = extract_text_part(obj) {
                            result.push(json!({ "type": "text", "text": t }));
                        } else if matches!(
                            obj.get("type").and_then(Value::as_str).unwrap_or(""),
                            "input_image" | "image_url"
                        ) {
                            if let Some(img) = image_url_part(obj) {
                                result.push(img);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Value::Array(result)
        }
        other => Value::String(serde_json::to_string(other).unwrap_or_else(|_| other.to_string())),
    }
}

fn convert_input_items(items: &[Value]) -> Result<Vec<Value>, ProtocolError> {
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_assistant_content: Option<Value> = None;
    let mut pending_tool_calls: Vec<Value> = Vec::new();
    let mut pending_reasoning = String::new();

    let flush_assistant = |msgs: &mut Vec<Value>,
                           pac: &mut Option<Value>,
                           ptc: &mut Vec<Value>,
                           pr: &mut String| {
        if pac.is_some() || !ptc.is_empty() {
            let mut msg = Map::new();
            msg.insert("role".into(), json!("assistant"));
            msg.insert(
                "content".into(),
                pac.take().unwrap_or_else(|| Value::String(String::new())),
            );
            if !ptc.is_empty() {
                msg.insert("tool_calls".into(), Value::Array(std::mem::take(ptc)));
            }
            if !pr.is_empty() {
                msg.insert("reasoning_content".into(), Value::String(std::mem::take(pr)));
            }
            msgs.push(Value::Object(msg));
        }
    };

    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let item_type = obj.get("type").and_then(Value::as_str);
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("");

        if item_type == Some("additional_tools") {
            continue;
        }

        if matches!(item_type, None | Some("message")) && matches!(role, "user" | "system" | "developer") {
            flush_assistant(
                &mut messages,
                &mut pending_assistant_content,
                &mut pending_tool_calls,
                &mut pending_reasoning,
            );
            pending_reasoning.clear();
            let mapped_role = if role == "developer" { "system" } else { role };
            let content = extract_content(obj.get("content"));
            messages.push(json!({ "role": mapped_role, "content": content }));
            continue;
        }

        if item_type == Some("input_image") {
            flush_assistant(
                &mut messages,
                &mut pending_assistant_content,
                &mut pending_tool_calls,
                &mut pending_reasoning,
            );
            let img = image_url_part(obj).unwrap_or_else(|| json!({ "type": "image_url", "image_url": { "url": "" } }));
            messages.push(json!({ "role": "user", "content": [img] }));
            continue;
        }

        if matches!(item_type, None | Some("message")) && role == "assistant" {
            flush_assistant(
                &mut messages,
                &mut pending_assistant_content,
                &mut pending_tool_calls,
                &mut pending_reasoning,
            );
            pending_assistant_content = Some(extract_content(obj.get("content")));
            if let Some(inline_calls) = obj.get("tool_calls").and_then(Value::as_array) {
                for tc in inline_calls {
                    if tc.is_object() {
                        pending_tool_calls.push(tc.clone());
                    }
                }
            }
            if let Some(rc) = obj.get("reasoning_content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                merge_reasoning(&mut pending_reasoning, rc);
            }
            continue;
        }

        if item_type == Some("reasoning") {
            let text = extract_reasoning_text(obj);
            if !text.is_empty() {
                merge_reasoning(&mut pending_reasoning, &text);
            }
            continue;
        }

        if item_type == Some("function_call") {
            if pending_assistant_content.is_none() {
                pending_assistant_content = Some(Value::String(String::new()));
            }
            let call_id = obj
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()))
                .ok_or_else(|| ProtocolError::Validation {
                    param: Some("input".into()),
                    message: "function_call item missing required 'call_id': inventing one would break function_call_output correlation on retry".into(),
                })?;
            let args = match obj.get("arguments") {
                Some(Value::String(s)) => s.clone(),
                Some(other) if !other.is_null() => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
                _ => "{}".into(),
            };
            pending_tool_calls.push(json!({
                "id": call_id,
                "type": "function",
                "function": {
                    "name": obj.get("name").and_then(Value::as_str).unwrap_or(""),
                    "arguments": args
                }
            }));
            continue;
        }

        if item_type == Some("function_call_output") {
            flush_assistant(
                &mut messages,
                &mut pending_assistant_content,
                &mut pending_tool_calls,
                &mut pending_reasoning,
            );
            let mut content = extract_content(obj.get("output"));
            if matches!(content, Value::Array(ref a) if a.is_empty()) {
                content = Value::String(String::new());
            }
            messages.push(json!({
                "role": "tool",
                "tool_call_id": obj.get("call_id").and_then(Value::as_str).unwrap_or(""),
                "content": content
            }));
            continue;
        }

        if !role.is_empty() {
            flush_assistant(
                &mut messages,
                &mut pending_assistant_content,
                &mut pending_tool_calls,
                &mut pending_reasoning,
            );
            let content = extract_content(obj.get("content"));
            let tool_call_id = obj
                .get("tool_call_id")
                .or_else(|| obj.get("call_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let mapped_role = if role == "function" {
                if tool_call_id.is_some() {
                    "tool"
                } else {
                    "user"
                }
            } else {
                role
            };
            let mut msg = Map::new();
            msg.insert("role".into(), json!(mapped_role));
            msg.insert("content".into(), content);
            if mapped_role == "tool" {
                if let Some(id) = tool_call_id {
                    msg.insert("tool_call_id".into(), json!(id));
                }
                if let Some(name) = obj.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    msg.insert("name".into(), json!(name));
                }
            }
            messages.push(Value::Object(msg));
        }
    }

    flush_assistant(
        &mut messages,
        &mut pending_assistant_content,
        &mut pending_tool_calls,
        &mut pending_reasoning,
    );
    Ok(messages)
}

fn convert_tools_for_chat(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|t| {
            let obj = t.as_object()?;
            if obj.get("type").and_then(Value::as_str) != Some("function") {
                return None;
            }
            if obj.contains_key("function") {
                return Some(t.clone());
            }
            let mut fn_obj = Map::new();
            fn_obj.insert(
                "name".into(),
                json!(obj.get("name").and_then(Value::as_str).unwrap_or("")),
            );
            for k in ["description", "parameters", "strict"] {
                if let Some(v) = obj.get(k) {
                    fn_obj.insert(k.into(), v.clone());
                }
            }
            Some(json!({ "type": "function", "function": fn_obj }))
        })
        .collect()
}

fn convert_tool_choice_for_chat(tc: &Value, has_tools: bool) -> Option<Value> {
    if !has_tools || tc.is_null() {
        return None;
    }
    match tc {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            let low = trimmed.to_ascii_lowercase();
            Some(if matches!(low.as_str(), "auto" | "none" | "required") {
                json!(low)
            } else {
                json!(trimmed)
            })
        }
        Value::Object(obj) => {
            let typ = obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if matches!(typ.as_str(), "auto" | "none" | "required") {
                return Some(json!(typ));
            }
            if typ == "function" {
                let name = obj
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .or_else(|| obj.get("name").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                return Some(json!({ "type": "function", "function": { "name": name } }));
            }
            Some(tc.clone())
        }
        _ => None,
    }
}

pub fn responses_request_to_chat(body: &Value) -> Result<Value, ProtocolError> {
    responses_request_to_chat_with_store(body, global_store())
}

/// Convert OpenAI `/v1/responses` request into Chat Completions request with `previous_response_id` store.
pub fn responses_request_to_chat_with_store(
    body: &Value,
    store: &ResponseHistoryStore,
) -> Result<Value, ProtocolError> {
    let Some(obj) = body.as_object() else {
        return Err(ProtocolError::Validation {
            param: None,
            message: "request body must be a JSON object".into(),
        });
    };

    let mut messages = Vec::new();
    if let Some(prev_id) = obj.get("previous_response_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let hist = store.get(prev_id).ok_or_else(|| ProtocolError::PreviousResponseNotFound {
            response_id: prev_id.to_string(),
        })?;
        messages.extend(hist);
    }

    match obj.get("input") {
        Some(Value::String(s)) => {
            if !s.trim().is_empty() {
                messages.push(json!({ "role": "user", "content": s }));
            }
        }
        Some(Value::Array(items)) => {
            messages.extend(convert_input_items(items)?);
        }
        _ => {}
    }

    if let Some(instr) = obj.get("instructions").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        messages.insert(0, json!({ "role": "system", "content": instr }));
    }

    let mut chat = Map::new();
    chat.insert("messages".into(), Value::Array(messages));
    chat.insert("stream".into(), json!(true));

    if let Some(model) = obj.get("model") {
        chat.insert("model".into(), model.clone());
    }

    let converted_tools = obj
        .get("tools")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|a| convert_tools_for_chat(a))
        .unwrap_or_default();
    let has_tools = !converted_tools.is_empty();
    if has_tools {
        chat.insert("tools".into(), Value::Array(converted_tools));
    }

    if let Some(tc) = obj.get("tool_choice") {
        if let Some(mapped) = convert_tool_choice_for_chat(tc, has_tools) {
            chat.insert("tool_choice".into(), mapped);
        }
    }

    for key in [
        "temperature",
        "top_p",
        "stop",
        "seed",
        "presence_penalty",
        "frequency_penalty",
        "response_format",
        "reasoning_effort",
    ] {
        if let Some(val) = obj.get(key) {
            chat.insert(key.into(), val.clone());
        }
    }

    // Standard nested Responses API fields when top-level aliases are absent.
    if !chat.contains_key("reasoning_effort") {
        if let Some(eff) = body.pointer("/reasoning/effort").filter(|v| v.is_string()) {
            chat.insert("reasoning_effort".into(), eff.clone());
        }
    }
    if !chat.contains_key("response_format") {
        if let Some(fmt) = body.pointer("/text/format").filter(|v| v.is_object()) {
            chat.insert("response_format".into(), fmt.clone());
        }
    }

    if let Some(mot) = obj.get("max_output_tokens") {
        chat.insert("max_tokens".into(), mot.clone());
    } else if let Some(mt) = obj.get("max_tokens") {
        chat.insert("max_tokens".into(), mt.clone());
    }

    Ok(Value::Object(chat))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_response_id_miss_errors_and_instructions_pin_at_index_zero() {
        let store = ResponseHistoryStore::default();
        let err = responses_request_to_chat_with_store(
            &json!({ "previous_response_id": "resp_missing", "input": "hi" }),
            &store,
        )
        .unwrap_err();
        assert!(matches!(err, ProtocolError::PreviousResponseNotFound { .. }));

        store.cache("resp_1", vec![json!({ "role": "user", "content": "turn1" })]);
        let res = responses_request_to_chat_with_store(
            &json!({
                "model": "gpt-5",
                "previous_response_id": "resp_1",
                "instructions": "be concise",
                "input": [
                    { "type": "reasoning", "summary": [{ "type": "summary_text", "text": "thought" }] },
                    { "type": "function_call", "call_id": "c1", "name": "exec_command", "arguments": "{}" },
                    { "type": "function_call_output", "call_id": "c1", "output": "ok" }
                ],
                "max_output_tokens": 500
            }),
            &store,
        )
        .unwrap();
        assert_eq!(res["messages"][0], json!({ "role": "system", "content": "be concise" }));
        assert_eq!(res["messages"][1], json!({ "role": "user", "content": "turn1" }));
        assert_eq!(res["messages"][2]["role"], "assistant");
        assert_eq!(res["messages"][2]["reasoning_content"], "thought");
        assert_eq!(res["messages"][3]["role"], "tool");
        assert_eq!(res["max_tokens"], 500);
    }

    #[test]
    fn function_call_missing_call_id_errors_and_multimodal_output_preserved() {
        let bad = json!({ "input": [{ "type": "function_call", "name": "bash", "arguments": "{}" }] });
        assert!(responses_request_to_chat(&bad).is_err());

        let img_out = responses_request_to_chat(&json!({
            "input": [{
                "type": "function_call_output",
                "call_id": "c1",
                "output": [
                    { "type": "input_text", "text": "view:" },
                    { "type": "input_image", "url": "data:image/png;base64,AA==" }
                ]
            }]
        }))
        .unwrap();
        let tool_content = img_out["messages"][0]["content"].as_array().unwrap();
        assert_eq!(tool_content[1]["image_url"]["url"], "data:image/png;base64,AA==");
    }

    #[test]
    fn responses_input_handles_string_summary_refusal_legacy_function_and_parallel_replay() {
        let out = responses_request_to_chat(&json!({
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "refusal", "refusal": "cannot comply directly" }]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        { "type": "input_text", "text": "check image:" },
                        { "type": "input_image", "url": "data:image/png;base64,AA==" },
                        { "type": "refusal", "refusal": "safe note" }
                    ]
                },
                { "type": "reasoning", "summary": ["first thought", "second thought"] },
                { "type": "function_call", "call_id": "c1", "name": "read_file", "arguments": "{\"path\":\"a\"}" },
                { "type": "reasoning", "summary": ["third thought"] },
                { "type": "function_call", "call_id": "c2", "name": "read_file", "arguments": "{\"path\":\"b\"}" },
                { "type": "function_call_output", "call_id": "c1", "output": "res-a" },
                { "type": "function_call_output", "call_id": "c2", "output": "res-b" },
                { "role": "function", "tool_call_id": "c3", "name": "legacy_fn", "content": "ok3" },
                { "role": "function", "name": "anon_fn", "content": "fallback user" }
            ]
        }))
        .unwrap();

        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "assistant");
        assert_eq!(msgs[0]["content"], "cannot comply directly");

        assert_eq!(msgs[1]["role"], "user");
        let mm = msgs[1]["content"].as_array().unwrap();
        assert_eq!(mm.len(), 3);
        assert_eq!(mm[2], json!({ "type": "text", "text": "safe note" }));

        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(
            msgs[2]["reasoning_content"],
            "first thought\nsecond thought\nthird thought"
        );
        let tcs = msgs[2]["tool_calls"].as_array().unwrap();
        assert_eq!(tcs.len(), 2);
        assert_eq!(tcs[0]["id"], "c1");
        assert_eq!(tcs[1]["id"], "c2");

        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[4]["role"], "tool");
        assert_eq!(msgs[5]["role"], "tool");
        assert_eq!(msgs[5]["tool_call_id"], "c3");
        assert_eq!(msgs[5]["name"], "legacy_fn");
        assert_eq!(msgs[6]["role"], "user");
        assert_eq!(msgs[6]["content"], "fallback user");
    }

    #[test]
    fn skips_additional_tools_input_items_without_emitting_developer_message_or_breaking_tool_batch() {
        let out = responses_request_to_chat(&json!({
            "model": "glm-5.3",
            "input": [
                {
                    "type": "additional_tools",
                    "id": "at_01",
                    "role": "developer",
                    "tools": [
                        { "type": "namespace", "name": "clock", "tools": ["sleep"] }
                    ]
                },
                {
                    "type": "message",
                    "role": "developer",
                    "content": "<tools>\nRemoved deferred tool namespaces:\n- mcp__artifact_session"
                },
                { "type": "reasoning", "summary": ["think"] },
                {
                    "type": "additional_tools",
                    "id": "at_02",
                    "tools": [{ "type": "namespace", "name": "functions", "tools": ["exec"] }]
                },
                { "type": "function_call", "call_id": "c1", "name": "exec", "arguments": "{}" },
                { "type": "function_call_output", "call_id": "c1", "output": "ok" },
                { "type": "message", "role": "user", "content": "hi" }
            ]
        }))
        .unwrap();

        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4, "msgs={msgs:?}");
        assert_eq!(msgs[0]["role"], "system");
        assert!(msgs[0]["content"]
            .as_str()
            .unwrap()
            .contains("Removed deferred tool namespaces"));
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["reasoning_content"], "think");
        assert_eq!(msgs[1]["tool_calls"][0]["id"], "c1");
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[2]["tool_call_id"], "c1");
        assert_eq!(msgs[3]["role"], "user");
        assert_eq!(msgs[3]["content"], "hi");
        assert!(msgs.iter().all(|m| m["role"] != "developer"));
    }
}

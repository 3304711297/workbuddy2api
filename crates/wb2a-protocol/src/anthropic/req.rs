use crate::anthropic::hints::{extract_system_prompt, strip_attribution, strip_client_usage_hints};
use crate::error::ProtocolError;
use serde_json::{json, Map, Value};

pub const EMPTY_USER_TURN_CONTENT: &str = "(no content)";

pub fn translate_content_part(block: &Value) -> Value {
    let Some(obj) = block.as_object() else {
        return json!({ "type": "text", "text": block.to_string() });
    };
    let btype = obj.get("type").and_then(Value::as_str).unwrap_or("");
    if btype == "text" {
        return json!({
            "type": "text",
            "text": obj.get("text").and_then(Value::as_str).unwrap_or("")
        });
    }
    if btype == "image" {
        let src = obj.get("source").and_then(Value::as_object);
        let stype = src.and_then(|s| s.get("type")).and_then(Value::as_str).unwrap_or("");
        let url = match stype {
            "base64" => {
                let mt = src
                    .and_then(|s| s.get("media_type"))
                    .and_then(Value::as_str)
                    .unwrap_or("image/png");
                let data = src.and_then(|s| s.get("data")).and_then(Value::as_str).unwrap_or("");
                format!("data:{mt};base64,{data}")
            }
            "url" => src
                .and_then(|s| s.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            _ => src
                .and_then(|s| s.get("data"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        };
        let mut image_url = Map::new();
        image_url.insert("url".into(), Value::String(url));
        if let Some(detail) = obj
            .get("detail")
            .and_then(Value::as_str)
            .filter(|d| matches!(*d, "low" | "high" | "auto"))
        {
            image_url.insert("detail".into(), Value::String(detail.to_owned()));
        }
        return json!({
            "type": "image_url",
            "image_url": Value::Object(image_url)
        });
    }
    let serialized = serde_json::to_string(block).unwrap_or_else(|_| block.to_string());
    json!({ "type": "text", "text": serialized })
}

fn mark_tool_result_error(content: Value) -> Value {
    const PREFIX: &str = "Tool execution failed.";
    match content {
        Value::String(s) if s.trim().is_empty() => Value::String(PREFIX.to_owned()),
        Value::String(s) => Value::String(format!("{PREFIX}\n{s}")),
        Value::Array(mut arr) => {
            arr.insert(0, json!({ "type": "text", "text": PREFIX }));
            Value::Array(arr)
        }
        other => other,
    }
}

/// Format Anthropic `tool_result.content`: keep structured multimodal array if images exist, else join text with `\n`.
pub fn format_tool_result_content(content: Option<&Value>) -> Value {
    let Some(val) = content else {
        return Value::String(String::new());
    };
    match val {
        Value::String(s) => Value::String(s.clone()),
        Value::Array(arr) => {
            let has_image = arr
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("image"));
            if !has_image {
                let parts: Vec<String> = arr
                    .iter()
                    .map(|item| match item {
                        Value::Object(obj) if obj.get("type").and_then(Value::as_str) == Some("text") => {
                            obj.get("text").and_then(Value::as_str).unwrap_or("").to_string()
                        }
                        Value::String(s) => s.clone(),
                        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
                    })
                    .collect();
                return Value::String(parts.join("\n"));
            }
            let parts: Vec<Value> = arr
                .iter()
                .filter_map(|item| match item {
                    Value::Object(obj) if obj.get("type").and_then(Value::as_str) == Some("image") => {
                        Some(translate_content_part(item))
                    }
                    Value::Object(obj) if obj.get("type").and_then(Value::as_str) == Some("text") => {
                        let text = obj.get("text").and_then(Value::as_str).unwrap_or("");
                        (!text.is_empty()).then(|| json!({ "type": "text", "text": text }))
                    }
                    Value::String(s) => (!s.is_empty()).then(|| json!({ "type": "text", "text": s })),
                    other => {
                        let s = serde_json::to_string(other).unwrap_or_else(|_| other.to_string());
                        Some(json!({ "type": "text", "text": s }))
                    }
                })
                .collect();
            Value::Array(parts)
        }
        Value::Object(_) | Value::Number(_) | Value::Bool(_) => {
            Value::String(serde_json::to_string(val).unwrap_or_else(|_| val.to_string()))
        }
        Value::Null => Value::String(String::new()),
    }
}

fn translate_anthropic_messages(messages: &[Value]) -> Result<Vec<Value>, ProtocolError> {
    let mut openai_msgs: Vec<Value> = Vec::new();

    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
        let content = obj.get("content");

        match role {
            "assistant" => match content {
                Some(Value::String(s)) => {
                    let cleaned = strip_client_usage_hints(s);
                    if !cleaned.trim().is_empty() || s.trim().is_empty() {
                        openai_msgs.push(json!({ "role": "assistant", "content": cleaned }));
                    }
                }
                Some(Value::Array(blocks)) => {
                    let mut text_parts: Vec<String> = Vec::new();
                    let mut thinking_parts: Vec<String> = Vec::new();
                    let mut tool_calls: Vec<Value> = Vec::new();
                    let mut signature_val: Option<String> = None;

                    for block in blocks {
                        let Some(bobj) = block.as_object() else {
                            continue;
                        };
                        match bobj.get("type").and_then(Value::as_str).unwrap_or("") {
                            "text" => {
                                let raw = bobj.get("text").and_then(Value::as_str).unwrap_or("");
                                if !raw.is_empty() {
                                    text_parts.push(strip_client_usage_hints(raw));
                                }
                            }
                            "thinking" => {
                                let th = bobj.get("thinking").and_then(Value::as_str).unwrap_or("");
                                if !th.is_empty() {
                                    thinking_parts.push(th.to_string());
                                }
                                if let Some(sig) = bobj.get("signature").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                    signature_val = Some(sig.to_string());
                                }
                            }
                            "redacted_thinking" => {
                                let data = bobj.get("data").and_then(Value::as_str).unwrap_or("");
                                let placeholder = if data.is_empty() {
                                    "[redacted_thinking]".to_string()
                                } else {
                                    let head: String = data.chars().take(16).collect();
                                    format!("[redacted_thinking: {head}...]")
                                };
                                thinking_parts.push(placeholder);
                            }
                            "tool_use" => {
                                let id = bobj.get("id").and_then(Value::as_str).unwrap_or("");
                                if id.is_empty() {
                                    return Err(ProtocolError::Validation {
                                        param: Some("messages".into()),
                                        message: "tool_use block missing required 'id': inventing one would break tool_result correlation on retry".into(),
                                    });
                                }
                                let inp = bobj.get("input");
                                let arg_str = match inp {
                                    Some(Value::String(s)) => s.clone(),
                                    Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
                                    None => "{}".into(),
                                };
                                tool_calls.push(json!({
                                    "id": id,
                                    "type": "function",
                                    "function": {
                                        "name": bobj.get("name").and_then(Value::as_str).unwrap_or(""),
                                        "arguments": arg_str
                                    }
                                }));
                            }
                            _ => {}
                        }
                    }

                    let mut asst = Map::new();
                    asst.insert("role".into(), json!("assistant"));
                    asst.insert("_anthropic_original_content".into(), Value::Array(blocks.clone()));
                    if let Some(sig) = signature_val {
                        asst.insert("_anthropic_signature".into(), json!(sig));
                    }
                    if !text_parts.is_empty() {
                        asst.insert("content".into(), Value::String(text_parts.join("\n")));
                    } else if !tool_calls.is_empty() {
                        asst.insert("content".into(), Value::Null);
                    } else {
                        asst.insert("content".into(), Value::String(String::new()));
                    }
                    if !tool_calls.is_empty() {
                        asst.insert("tool_calls".into(), Value::Array(tool_calls));
                    }
                    if !thinking_parts.is_empty() {
                        asst.insert("reasoning_content".into(), Value::String(thinking_parts.join("\n")));
                    }
                    openai_msgs.push(Value::Object(asst));
                }
                _ => {}
            },
            "user" => match content {
                Some(Value::String(s)) => {
                    let cleaned = strip_client_usage_hints(s);
                    if !cleaned.trim().is_empty() || s.trim().is_empty() {
                        openai_msgs.push(json!({ "role": "user", "content": cleaned }));
                    }
                }
                Some(Value::Array(blocks)) => {
                    let mut tool_results = Vec::new();
                    let mut user_blocks = Vec::new();
                    for blk in blocks {
                        let Some(bobj) = blk.as_object() else {
                            continue;
                        };
                        if bobj.get("type").and_then(Value::as_str) == Some("tool_result") {
                            tool_results.push(bobj);
                        } else {
                            user_blocks.push(blk);
                        }
                    }

                    for tr in tool_results {
                        let call_id = tr
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .or_else(|| tr.get("id").and_then(Value::as_str))
                            .unwrap_or("");
                        let mut tr_content = format_tool_result_content(tr.get("content"));
                        if tr.get("is_error").and_then(Value::as_bool) == Some(true) {
                            tr_content = mark_tool_result_error(tr_content);
                        }
                        openai_msgs.push(json!({
                            "role": "tool",
                            "tool_call_id": call_id,
                            "content": tr_content
                        }));
                    }

                    if !user_blocks.is_empty() {
                        let has_images = user_blocks
                            .iter()
                            .any(|b| b.get("type").and_then(Value::as_str) == Some("image"));
                        if !has_images {
                            let raw_texts: Vec<&str> = user_blocks
                                .iter()
                                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                                .map(|b| b.get("text").and_then(Value::as_str).unwrap_or(""))
                                .collect();
                            let cleaned: Vec<String> = raw_texts
                                .iter()
                                .map(|t| strip_client_usage_hints(t))
                                .filter(|t| !t.trim().is_empty())
                                .collect();
                            let joined = cleaned.join("\n");
                            if !joined.trim().is_empty() || raw_texts.iter().all(|t| t.trim().is_empty()) {
                                openai_msgs.push(json!({ "role": "user", "content": joined }));
                            }
                        } else {
                            let parts: Vec<Value> = user_blocks
                                .iter()
                                .filter(|b| {
                                    b.get("type").and_then(Value::as_str) != Some("text")
                                        || !b.get("text").and_then(Value::as_str).unwrap_or("").is_empty()
                                })
                                .map(|b| translate_content_part(b))
                                .collect();
                            openai_msgs.push(json!({ "role": "user", "content": parts }));
                        }
                    }
                }
                _ => {}
            },
            "system" => match content {
                Some(Value::String(s)) => {
                    let cleaned = strip_attribution(s);
                    if !cleaned.trim().is_empty() || s.trim().is_empty() {
                        openai_msgs.push(json!({ "role": "system", "content": cleaned }));
                    }
                }
                Some(Value::Array(items)) => {
                    if let Some(sys_text) = extract_system_prompt(Some(&Value::Array(items.clone()))) {
                        openai_msgs.push(json!({ "role": "system", "content": sys_text }));
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    if messages
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        == Some("user")
    {
        let last_out_role = openai_msgs
            .last()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if last_out_role != "user" && last_out_role != "tool" {
            openai_msgs.push(json!({ "role": "user", "content": EMPTY_USER_TURN_CONTENT }));
        }
    }

    Ok(openai_msgs)
}

fn translate_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|t| {
            let obj = t.as_object()?;
            if obj.get("type").and_then(Value::as_str) == Some("function") && obj.contains_key("function") {
                return Some(t.clone());
            }
            let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
            let params = obj
                .get("input_schema")
                .filter(|v| !v.is_null() && !matches!(v, Value::Bool(false)))
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            let mut fn_obj = Map::new();
            fn_obj.insert("name".into(), json!(name));
            fn_obj.insert("parameters".into(), params);
            if let Some(desc) = obj.get("description") {
                fn_obj.insert("description".into(), desc.clone());
            }
            Some(json!({ "type": "function", "function": fn_obj }))
        })
        .collect()
}

fn translate_tool_choice(choice: &Value) -> Value {
    match choice {
        Value::String(s) => match s.as_str() {
            "auto" => json!("auto"),
            "any" => json!("required"),
            "none" => json!("none"),
            _ => choice.clone(),
        },
        Value::Object(obj) => match obj.get("type").and_then(Value::as_str).unwrap_or("") {
            "auto" => json!("auto"),
            "any" => json!("required"),
            "none" => json!("none"),
            "tool" => json!({
                "type": "function",
                "function": { "name": obj.get("name").and_then(Value::as_str).unwrap_or("") }
            }),
            _ => choice.clone(),
        },
        _ => choice.clone(),
    }
}

pub fn response_format_from_output_config(output_config: Option<&Value>) -> Option<Value> {
    let cfg = output_config?.as_object()?;
    let fmt = cfg.get("format")?.as_object()?;
    if fmt.get("type").and_then(Value::as_str) != Some("json_schema") {
        return None;
    }
    let schema = fmt.get("schema")?.as_object()?;
    if schema.is_empty() {
        return None;
    }
    Some(json!({
        "type": "json_schema",
        "json_schema": {
            "name": "response",
            "strict": true,
            "schema": Value::Object(schema.clone())
        }
    }))
}

/// Strip internal `_anthropic_*` sidecar fields before sending upstream.
pub fn strip_anthropic_sidecar(target: &Value) -> Value {
    match target {
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|item| match item {
                    Value::Object(obj) => {
                        let cleaned: Map<String, Value> = obj
                            .iter()
                            .filter(|(k, _)| !k.starts_with("_anthropic_"))
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        Value::Object(cleaned)
                    }
                    other => other.clone(),
                })
                .collect(),
        ),
        Value::Object(obj) => {
            let mut cleaned = Map::new();
            for (k, v) in obj {
                if k.starts_with("_anthropic_") {
                    continue;
                }
                if k == "messages" && v.is_array() {
                    cleaned.insert(k.clone(), strip_anthropic_sidecar(v));
                } else {
                    cleaned.insert(k.clone(), v.clone());
                }
            }
            Value::Object(cleaned)
        }
        other => other.clone(),
    }
}

/// Translate an Anthropic `/v1/messages` body into OpenAI Chat Completions JSON.
pub fn translate_anthropic_request(body: &Value) -> Result<Value, ProtocolError> {
    let Some(obj) = body.as_object() else {
        return Err(ProtocolError::Validation {
            param: None,
            message: "request body must be a JSON object".into(),
        });
    };

    let messages_raw = obj
        .get("messages")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| ProtocolError::Validation {
            param: Some("messages".into()),
            message: "messages: Field required and must be a non-empty list".into(),
        })?;

    let mut req = Map::new();
    if let Some(m) = obj.get("model") {
        req.insert("model".into(), m.clone());
    }

    let mut openai_msgs = Vec::new();
    if let Some(sys) = extract_system_prompt(obj.get("system")) {
        openai_msgs.push(json!({ "role": "system", "content": sys }));
    }
    openai_msgs.extend(translate_anthropic_messages(messages_raw)?);
    req.insert("messages".into(), Value::Array(openai_msgs));

    if let Some(tools) = obj.get("tools").and_then(Value::as_array).filter(|a| !a.is_empty()) {
        req.insert("tools".into(), Value::Array(translate_tools(tools)));
    }
    if let Some(tc) = obj.get("tool_choice").filter(|v| !v.is_null()) {
        req.insert("tool_choice".into(), translate_tool_choice(tc));
    }
    if let Some(mt) = obj.get("max_tokens") {
        req.insert("max_tokens".into(), mt.clone());
    } else if let Some(mot) = obj.get("max_output_tokens") {
        req.insert("max_tokens".into(), mot.clone());
    }
    if let Some(temp) = obj.get("temperature").filter(|v| !v.is_null()) {
        req.insert("temperature".into(), temp.clone());
    }
    if let Some(tp) = obj.get("top_p").filter(|v| !v.is_null()) {
        req.insert("top_p".into(), tp.clone());
    }
    if let Some(stops) = obj.get("stop_sequences").filter(|v| !v.is_null() && !matches!(v, Value::Array(a) if a.is_empty())) {
        req.insert("stop".into(), stops.clone());
    }

    if let Some(th) = obj.get("thinking").and_then(Value::as_object) {
        match th.get("type").and_then(Value::as_str) {
            Some("disabled") => {
                req.insert("reasoning_effort".into(), json!("disable"));
                req.insert("chat_template_kwargs".into(), json!({ "enable_thinking": false }));
                req.insert("thinking".into(), json!({ "type": "disabled" }));
            }
            Some("enabled") => {
                req.insert("chat_template_kwargs".into(), json!({ "enable_thinking": true }));
                let budget_num = th
                    .get("budget_tokens")
                    .filter(|v| !v.is_boolean())
                    .and_then(|v| v.as_i64().or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)));
                if let Some(b_int) = budget_num {
                    req.insert("thinking_budget".into(), json!(b_int));
                    let effort = if b_int <= 1024 {
                        "low"
                    } else if b_int <= 4096 {
                        "medium"
                    } else {
                        "high"
                    };
                    req.insert("reasoning_effort".into(), json!(effort));
                } else {
                    req.insert("reasoning_effort".into(), json!("high"));
                }
            }
            Some("adaptive") => {
                req.insert("chat_template_kwargs".into(), json!({ "enable_thinking": true }));
            }
            _ => {}
        }
    }

    if !req.contains_key("reasoning_effort") {
        let effort_raw = obj
            .get("effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                obj.get("output_config")
                    .and_then(|c| c.get("effort"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        if let Some(eff) = effort_raw {
            req.insert("reasoning_effort".into(), json!(eff.to_ascii_lowercase()));
        }
    }

    if let Some(rf) = response_format_from_output_config(obj.get("output_config")) {
        req.insert("response_format".into(), rf);
    }

    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    req.insert("stream".into(), json!(stream));
    Ok(Value::Object(req))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translate_anthropic_request_handles_hints_tools_thinking_and_empty_turn_fallback() {
        let req = json!({
            "model": "claude-sonnet-4-5",
            "system": [
                { "type": "text", "text": "x-anthropic-billing-header: foo\nYou help users.\n<system-reminder>Token usage: 100/200; 100 remaining</system-reminder>" }
            ],
            "messages": [
                { "role": "user", "content": "<total_tokens>500 tokens left</total_tokens>" }
            ],
            "thinking": { "type": "enabled", "budget_tokens": 2048 },
            "output_config": { "format": { "type": "json_schema", "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } } } },
            "stream": true
        });
        let out = translate_anthropic_request(&req).unwrap();
        assert_eq!(out["messages"][0]["role"], "system");
        assert_eq!(out["messages"][0]["content"], "You help users.");
        assert_eq!(out["messages"][1], json!({ "role": "user", "content": "(no content)" }));
        assert_eq!(out["reasoning_effort"], "medium");
        assert_eq!(out["thinking_budget"], 2048);
        assert_eq!(out["response_format"]["type"], "json_schema");
    }

    #[test]
    fn tool_result_image_mixed_keeps_valid_multimodal_parts() {
        let out = format_tool_result_content(Some(&json!([
            { "type": "text", "text": "screenshot:" },
            { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AA==" } }
        ])));
        let arr = out.as_array().unwrap();
        assert_eq!(arr[0], json!({ "type": "text", "text": "screenshot:" }));
        assert_eq!(arr[1]["type"], "image_url");

        let plain = format_tool_result_content(Some(&json!([
            { "type": "text", "text": "a" },
            { "type": "text", "text": "b" }
        ])));
        assert_eq!(plain, "a\nb");
    }

    #[test]
    fn tool_use_without_id_fails_validation_and_sidecar_strips_underscore_keys() {
        let bad = json!({
            "messages": [{ "role": "assistant", "content": [{ "type": "tool_use", "name": "bash", "input": {} }] }]
        });
        assert!(translate_anthropic_request(&bad).is_err());

        let dirty = json!({
            "model": "m1",
            "messages": [{ "role": "assistant", "content": "", "_anthropic_signature": "sig", "_anthropic_original_content": [] }]
        });
        let clean = strip_anthropic_sidecar(&dirty);
        assert!(clean["messages"][0].get("_anthropic_signature").is_none());
    }

    #[test]
    fn adaptive_thinking_and_top_level_or_output_config_effort_map_to_reasoning_effort() {
        let top_level = json!({
            "model": "claude-sonnet-4-6",
            "messages": [{ "role": "user", "content": "hi" }],
            "thinking": { "type": "adaptive" },
            "effort": " High "
        });
        let out1 = translate_anthropic_request(&top_level).unwrap();
        assert_eq!(out1["reasoning_effort"], "high");
        assert_eq!(out1["chat_template_kwargs"]["enable_thinking"], true);

        let nested = json!({
            "model": "claude-sonnet-4-6",
            "messages": [{ "role": "user", "content": "hi" }],
            "output_config": { "effort": "medium" }
        });
        let out2 = translate_anthropic_request(&nested).unwrap();
        assert_eq!(out2["reasoning_effort"], "medium");

        let disabled_wins = json!({
            "model": "claude-sonnet-4-6",
            "messages": [{ "role": "user", "content": "hi" }],
            "thinking": { "type": "disabled" },
            "effort": "high"
        });
        let out3 = translate_anthropic_request(&disabled_wins).unwrap();
        assert_eq!(out3["reasoning_effort"], "disable");

        let blank_ignored = json!({
            "model": "claude-sonnet-4-6",
            "messages": [{ "role": "user", "content": "hi" }],
            "effort": "   "
        });
        let out4 = translate_anthropic_request(&blank_ignored).unwrap();
        assert!(out4.get("reasoning_effort").is_none());
    }

    #[test]
    fn multimodal_image_content_omits_zero_length_text_blocks() {
        let req = json!({
            "model": "kimi-k3.2-flash",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "" },
                    { "type": "image", "source": { "type": "url", "url": "https://example.invalid/a.png" } },
                    { "type": "text", "text": "describe" },
                    { "type": "text", "text": "" }
                ]
            }]
        });
        let out = translate_anthropic_request(&req).unwrap();
        let parts = out["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2, "zero-length text blocks must be omitted: {parts:?}");
        assert_eq!(parts[0]["type"], "image_url");
        assert_eq!(parts[1]["text"], "describe");

        let tr_parts = format_tool_result_content(Some(&json!([
            { "type": "text", "text": "" },
            { "type": "image", "source": { "type": "url", "url": "https://example.invalid/b.png" } },
            ""
        ])));
        let tr_arr = tr_parts.as_array().unwrap();
        assert_eq!(tr_arr.len(), 1, "empty text omitted in multimodal tool_result: {tr_arr:?}");
        assert_eq!(tr_arr[0]["type"], "image_url");
    }

    #[test]
    fn preserves_image_detail_and_marks_tool_result_is_error() {
        let req = json!({
            "model": "claude-sonnet-4-6",
            "messages": [
                {
                    "role": "assistant",
                    "content": [{ "type": "tool_use", "id": "tu_1", "name": "bash", "input": {} }]
                },
                {
                    "role": "user",
                    "content": [
                        { "type": "tool_result", "tool_use_id": "tu_1", "is_error": true, "content": "exit status 1" },
                        { "type": "image", "detail": "high", "source": { "type": "url", "url": "https://example.invalid/x.png" } },
                        { "type": "image", "detail": "bogus", "source": { "type": "url", "url": "https://example.invalid/y.png" } }
                    ]
                }
            ]
        });
        let out = translate_anthropic_request(&req).unwrap();
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs[1]["role"], "tool");
        assert_eq!(msgs[1]["content"], "Tool execution failed.\nexit status 1");
        let user_parts = msgs[2]["content"].as_array().unwrap();
        assert_eq!(user_parts[0]["image_url"]["detail"], "high");
        assert!(user_parts[1]["image_url"].get("detail").is_none());

        let empty_err = json!({
            "model": "claude-sonnet-4-6",
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "tu_2", "is_error": true, "content": "" },
                    { "type": "tool_result", "tool_use_id": "tu_3", "is_error": true, "content": [
                        { "type": "image", "source": { "type": "url", "url": "https://example.invalid/z.png" } }
                    ] }
                ]
            }]
        });
        let out2 = translate_anthropic_request(&empty_err).unwrap();
        let m2 = out2["messages"].as_array().unwrap();
        assert_eq!(m2[0]["content"], "Tool execution failed.");
        let arr = m2[1]["content"].as_array().unwrap();
        assert_eq!(arr[0], json!({ "type": "text", "text": "Tool execution failed." }));
        assert_eq!(arr[1]["type"], "image_url");
    }
}

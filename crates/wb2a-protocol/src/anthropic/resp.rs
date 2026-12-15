use crate::usage::translate_usage_to_anthropic;
use serde_json::{json, Value};
use uuid::Uuid;

pub fn map_anthropic_id(raw_id: Option<&str>) -> String {
    let raw = raw_id.filter(|s| !s.is_empty());
    match raw {
        None => format!("msg_{}", Uuid::new_v4().simple()),
        Some(s) if s.starts_with("chatcmpl-") => format!("msg_{}", &s["chatcmpl-".len()..]),
        Some(s) if s.starts_with("msg_") => s.to_string(),
        Some(s) => format!("msg_{s}"),
    }
}

fn short_call_id() -> String {
    let hex = Uuid::new_v4().simple().to_string();
    format!("call_{}", &hex[..8])
}

/// Translate non-streaming OpenAI Chat Completions response into Anthropic Messages JSON.
pub fn translate_openai_response_to_anthropic(openai_resp: &Value) -> Value {
    let msg_id = map_anthropic_id(openai_resp.get("id").and_then(Value::as_str));
    let model = openai_resp.get("model").and_then(Value::as_str).unwrap_or("");
    let choices = openai_resp.get("choices").and_then(Value::as_array);

    let mut content_blocks: Vec<Value> = Vec::new();
    let mut finish_reason: Option<&str> = None;

    if let Some(choice) = choices.and_then(|c| c.first()).and_then(Value::as_object) {
        finish_reason = choice.get("finish_reason").and_then(Value::as_str);
        let msg = choice.get("message").and_then(Value::as_object);

        if let Some(m) = msg {
            let reasoning = m
                .get("reasoning_content")
                .or_else(|| m.get("reasoning"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            if let Some(r) = reasoning {
                content_blocks.push(json!({ "type": "thinking", "thinking": r }));
            }

            if let Some(txt) = m.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                content_blocks.push(json!({ "type": "text", "text": txt }));
            }

            if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let tc_id = tc
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(short_call_id);
                    let fn_obj = tc.get("function").and_then(Value::as_object);
                    let name = fn_obj
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let raw_args = fn_obj.and_then(|f| f.get("arguments"));
                    let input = match raw_args {
                        Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::String(s.clone())),
                        Some(Value::Object(_)) => raw_args.cloned().unwrap_or_else(|| json!({})),
                        _ => json!({}),
                    };
                    content_blocks.push(json!({
                        "type": "tool_use",
                        "id": tc_id,
                        "name": name,
                        "input": input
                    }));
                }
            }
        }
    }

    let has_tool_use = content_blocks
        .iter()
        .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"));
    let fr = finish_reason.map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
    let stop_reason = if has_tool_use || matches!(fr.as_str(), "tool_calls" | "function_call") {
        "tool_use"
    } else if matches!(fr.as_str(), "length" | "max_tokens") {
        "max_tokens"
    } else if matches!(fr.as_str(), "content_filter" | "sensitive" | "safety") {
        "stop_sequence"
    } else {
        "end_turn"
    };

    let usage = translate_usage_to_anthropic(openai_resp.get("usage"), None);
    json!({
        "id": msg_id,
        "type": "message",
        "role": "assistant",
        "content": content_blocks,
        "model": model,
        "stop_reason": stop_reason,
        "stop_sequence": Value::Null,
        "usage": usage
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_thinking_text_tool_calls_and_cache_usage() {
        let openai = json!({
            "id": "chatcmpl-xyz",
            "model": "claude-sonnet",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "reasoning_content": "plan",
                    "content": "running",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "bash", "arguments": "{\"cmd\":\"ls\"}" }
                    }]
                }
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "prompt_tokens_details": { "cached_tokens": 30 }
            }
        });
        let res = translate_openai_response_to_anthropic(&openai);
        assert_eq!(res["id"], "msg_xyz");
        assert_eq!(res["stop_reason"], "tool_use");
        assert_eq!(res["content"][0], json!({ "type": "thinking", "thinking": "plan" }));
        assert_eq!(res["content"][1], json!({ "type": "text", "text": "running" }));
        assert_eq!(res["content"][2]["type"], "tool_use");
        assert_eq!(res["content"][2]["input"], json!({ "cmd": "ls" }));
        assert_eq!(res["usage"]["input_tokens"], 70);
        assert_eq!(res["usage"]["cache_read_input_tokens"], 30);
    }
}

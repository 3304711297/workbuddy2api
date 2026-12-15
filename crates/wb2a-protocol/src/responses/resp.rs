use crate::responses::req::rand_id;
use crate::usage::build_responses_usage;
use serde_json::{json, Value};

/// Non-streaming conversion: OpenAI Chat Completions JSON -> Responses API response object.
pub fn chat_response_to_responses(chat_resp: &Value, model: &str, created_ts: i64) -> Value {
    let choice = chat_resp
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object);
    let msg = choice.and_then(|c| c.get("message")).and_then(Value::as_object);

    let mut output: Vec<Value> = Vec::new();
    let content = msg.and_then(|m| m.get("content")).and_then(Value::as_str).unwrap_or("");
    let has_tool_calls = msg.and_then(|m| m.get("tool_calls")).and_then(Value::as_array).is_some_and(|a| !a.is_empty());

    if !content.is_empty() || !has_tool_calls {
        output.push(json!({
            "type": "message",
            "id": rand_id("msg_"),
            "status": "completed",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": content, "annotations": [] }]
        }));
    }

    if let Some(tcs) = msg.and_then(|m| m.get("tool_calls")).and_then(Value::as_array) {
        for tc in tcs {
            let fn_obj = tc.get("function").and_then(Value::as_object);
            let args = match fn_obj.and_then(|f| f.get("arguments")) {
                Some(Value::String(s)) => s.clone(),
                Some(other) if !other.is_null() => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
                _ => "{}".into(),
            };
            output.push(json!({
                "type": "function_call",
                "id": rand_id("fc_"),
                "call_id": tc.get("id").and_then(Value::as_str).unwrap_or(""),
                "name": fn_obj.and_then(|f| f.get("name")).and_then(Value::as_str).unwrap_or(""),
                "arguments": args,
                "status": "completed"
            }));
        }
    }

    let usage = build_responses_usage(chat_resp.get("usage"));
    let resp_id = chat_resp
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| rand_id("resp_"));
    let resp_model = chat_resp
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| (!model.is_empty()).then_some(model))
        .unwrap_or("unknown");

    json!({
        "id": resp_id,
        "object": "response",
        "created_at": created_ts,
        "status": "completed",
        "model": resp_model,
        "output": output,
        "usage": usage
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_non_stream_chat_with_tools_and_usage_to_responses() {
        let chat = json!({
            "id": "resp-123",
            "model": "deepseek-v3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "done",
                    "tool_calls": [{
                        "id": "call_1",
                        "function": { "name": "bash", "arguments": "{\"cmd\":\"pwd\"}" }
                    }]
                }
            }],
            "usage": {
                "prompt_tokens": 30,
                "completion_tokens": 10,
                "total_tokens": 40
            }
        });
        let res = chat_response_to_responses(&chat, "fallback", 1700000000);
        assert_eq!(res["object"], "response");
        assert_eq!(res["status"], "completed");
        assert_eq!(res["output"].as_array().unwrap().len(), 2);
        assert_eq!(res["output"][0]["type"], "message");
        assert_eq!(res["output"][1]["type"], "function_call");
        assert_eq!(res["usage"]["total_tokens"], 40);
    }
}

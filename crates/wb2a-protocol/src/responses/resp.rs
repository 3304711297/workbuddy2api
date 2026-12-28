use crate::responses::req::{apply_namespace_to_fc_item, rand_id, NamespaceToolMap};
use crate::usage::build_responses_usage;
use serde_json::{json, Value};

pub fn chat_response_to_responses(chat_resp: &Value, model: &str, created_ts: i64) -> Value {
    chat_response_to_responses_with_ns(chat_resp, model, created_ts, &NamespaceToolMap::default())
}

/// Non-streaming conversion: OpenAI Chat Completions JSON -> Responses API response object,
/// restoring `namespace` and original `name` on namespaced `function_call` items.
pub fn chat_response_to_responses_with_ns(
    chat_resp: &Value,
    model: &str,
    created_ts: i64,
    ns_map: &NamespaceToolMap,
) -> Value {
    let choice = chat_resp
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object);
    let msg = choice.and_then(|c| c.get("message")).and_then(Value::as_object);

    let resp_id = chat_resp
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| rand_id("resp_"));

    let mut output: Vec<Value> = Vec::new();
    let content = msg.and_then(|m| m.get("content")).and_then(Value::as_str).unwrap_or("");
    let has_tool_calls = msg.and_then(|m| m.get("tool_calls")).and_then(Value::as_array).is_some_and(|a| !a.is_empty());

    if !content.is_empty() || !has_tool_calls {
        let phase = if has_tool_calls { "commentary" } else { "final_answer" };
        output.push(json!({
            "type": "message",
            "id": rand_id("msg_"),
            "status": "completed",
            "phase": phase,
            "role": "assistant",
            "content": [{ "type": "output_text", "text": content, "annotations": [] }]
        }));
    }

    if let Some(tcs) = msg.and_then(|m| m.get("tool_calls")).and_then(Value::as_array) {
        for (idx, tc) in tcs.iter().enumerate() {
            let fn_obj = tc.get("function").and_then(Value::as_object);
            let args = match fn_obj.and_then(|f| f.get("arguments")) {
                Some(Value::String(s)) => s.clone(),
                Some(other) if !other.is_null() => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
                _ => "{}".into(),
            };
            let call_id = tc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("call_{resp_id}_{idx}"));
            let raw_name = fn_obj.and_then(|f| f.get("name")).and_then(Value::as_str).unwrap_or("");
            let mut fc_item = json!({
                "type": "function_call",
                "id": rand_id("fc_"),
                "call_id": call_id,
                "name": raw_name,
                "arguments": args,
                "status": "completed"
            });
            apply_namespace_to_fc_item(&mut fc_item, raw_name, ns_map);
            output.push(fc_item);
        }
    }

    let usage = build_responses_usage(chat_resp.get("usage"));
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

    #[test]
    fn sets_message_phase_and_synthesizes_empty_call_id_fallback() {
        let final_chat = json!({
            "id": "resp-final",
            "model": "glm-5.3",
            "choices": [{ "message": { "role": "assistant", "content": "done" } }]
        });
        let final_res = chat_response_to_responses(&final_chat, "fallback", 1700000000);
        assert_eq!(final_res["output"][0]["phase"], "final_answer");

        let tool_chat = json!({
            "id": "resp-tool",
            "model": "glm-5.3",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "checking",
                    "tool_calls": [
                        { "id": "", "function": { "name": "read", "arguments": "{}" } },
                        { "function": { "name": "grep", "arguments": "{}" } }
                    ]
                }
            }]
        });
        let tool_res = chat_response_to_responses(&tool_chat, "fallback", 1700000000);
        assert_eq!(tool_res["output"][0]["phase"], "commentary");
        let cid0 = tool_res["output"][1]["call_id"].as_str().unwrap();
        let cid1 = tool_res["output"][2]["call_id"].as_str().unwrap();
        assert!(!cid0.is_empty(), "cid0 must not be empty");
        assert!(!cid1.is_empty(), "cid1 must not be empty");
        assert_ne!(cid0, cid1, "synthesized call_ids must be unique");
    }

    #[test]
    fn restores_namespace_and_original_name_in_non_stream_function_calls() {
        let (_chat, ns_map) = crate::responses::req::responses_request_to_chat_with_store_and_ns(
            &json!({
                "model": "deepseek-v4.1-flash",
                "tools": [{
                    "type": "namespace",
                    "name": "mcp__muselink",
                    "tools": [{ "type": "function", "name": "muselink_claim_task", "parameters": { "type": "object" } }]
                }],
                "input": "list"
            }),
            &crate::responses::req::ResponseHistoryStore::default(),
        )
        .unwrap();
        let chat_resp = json!({
            "id": "resp-ns",
            "model": "deepseek-v4.1-flash",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        { "id": "c1", "function": { "name": "mcp__muselink__muselink_claim_task", "arguments": "{}" } },
                        { "id": "c2", "function": { "name": "plain_tool", "arguments": "{}" } }
                    ]
                }
            }]
        });
        let res = chat_response_to_responses_with_ns(&chat_resp, "fallback", 1700000000, &ns_map);
        let out = res["output"].as_array().unwrap();
        assert_eq!(out[0]["namespace"], "mcp__muselink");
        assert_eq!(out[0]["name"], "muselink_claim_task");
        assert!(out[1].get("namespace").is_none());
        assert_eq!(out[1]["name"], "plain_tool");
    }
}

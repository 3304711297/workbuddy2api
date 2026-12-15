use serde_json::{json, Map, Value};
use uuid::Uuid;

fn char_chunks(s: &str, chunk_chars: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut cur = String::new();
    let mut count = 0usize;
    for ch in s.chars() {
        cur.push(ch);
        count += 1;
        if count == chunk_chars {
            chunks.push(std::mem::take(&mut cur));
            count = 0;
        }
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

/// Emit OpenAI SSE chunks from a collected completion object (32-char UTF-8 safe slices).
pub fn build_pseudo_stream_chunks(
    collected: &Value,
    fallback_model: &str,
    created_ts: i64,
) -> Vec<Vec<u8>> {
    let cid = collected
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("chatcmpl-{}", Uuid::new_v4().simple()));
    let created = collected
        .get("created")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
        .unwrap_or(created_ts);
    let model = collected
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_model);

    let choice = collected
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object);
    let msg = choice.and_then(|c| c.get("message")).and_then(Value::as_object);
    let role = msg
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .unwrap_or("assistant");
    let content = msg.and_then(|m| m.get("content")).and_then(Value::as_str);
    let reasoning = msg
        .and_then(|m| m.get("reasoning_content").or_else(|| m.get("reasoning")))
        .and_then(Value::as_str);
    let tool_calls = msg.and_then(|m| m.get("tool_calls")).and_then(Value::as_array);
    let finish_reason = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(if tool_calls.is_some_and(|a| !a.is_empty()) {
            "tool_calls"
        } else {
            "stop"
        });
    let usage = collected.get("usage");

    let mut out = Vec::new();
    let mut role_sent = false;
    let mut emit_chunk = |mut delta: Map<String, Value>| {
        if !role_sent {
            role_sent = true;
            delta.insert("role".into(), Value::String(role.to_string()));
        }
        let payload = json!({
            "id": cid,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": Value::Null }]
        });
        out.push(format!("data: {payload}\n\n").into_bytes());
    };

    if let Some(rc) = reasoning.filter(|s| !s.is_empty()) {
        for slice in char_chunks(rc, 32) {
            let mut d = Map::new();
            d.insert("reasoning_content".into(), Value::String(slice));
            emit_chunk(d);
        }
    }

    if let Some(text) = content.filter(|s| !s.is_empty()) {
        for slice in char_chunks(text, 32) {
            let mut d = Map::new();
            d.insert("content".into(), Value::String(slice));
            emit_chunk(d);
        }
    }

    if let Some(tcs) = tool_calls {
        for (idx, tc) in tcs.iter().enumerate() {
            let fn_obj = tc.get("function").and_then(Value::as_object);
            let mut d = Map::new();
            d.insert(
                "tool_calls".into(),
                json!([{
                    "index": idx,
                    "id": tc.get("id").cloned().unwrap_or(Value::Null),
                    "type": tc.get("type").and_then(Value::as_str).unwrap_or("function"),
                    "function": {
                        "name": fn_obj.and_then(|f| f.get("name")).cloned().unwrap_or(Value::Null),
                        "arguments": ""
                    }
                }]),
            );
            emit_chunk(d);

            let raw_args = fn_obj
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .unwrap_or("");
            for slice in char_chunks(raw_args, 32) {
                let mut arg_delta = Map::new();
                arg_delta.insert(
                    "tool_calls".into(),
                    json!([{ "index": idx, "function": { "arguments": slice } }]),
                );
                emit_chunk(arg_delta);
            }
        }
    }

    let mut end_chunk = json!({
        "id": cid,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish_reason }]
    });
    if let Some(u) = usage.filter(|v| !v.is_null()) {
        if let Some(obj) = end_chunk.as_object_mut() {
            obj.insert("usage".into(), u.clone());
        }
    }
    out.push(format!("data: {end_chunk}\n\n").into_bytes());
    out.push(b"data: [DONE]\n\n".to_vec());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_utf8_safe_pseudo_stream_chunks() {
        let chunks = build_pseudo_stream_chunks(
            &json!({
                "id": "chatcmpl-1",
                "model": "m1",
                "choices": [{
                    "message": { "role": "assistant", "content": "你好世界".repeat(12) },
                    "finish_reason": "stop"
                }]
            }),
            "m1",
            100,
        );
        assert_eq!(chunks.len(), 4);
    }
}

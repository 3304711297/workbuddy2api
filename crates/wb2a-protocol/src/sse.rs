use serde_json::{json, Map, Value};

const EMPTY_DELTA_KEYS: &[&str] = &["content", "reasoning_content"];

/// Byte-level SSE line buffer splitting on `\n` and trimming trailing `\r`.
#[derive(Debug, Default)]
pub struct SseLineBuffer {
    buf: Vec<u8>,
}

impl SseLineBuffer {
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        if chunk.is_empty() {
            return Vec::new();
        }
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line = self.buf.drain(..pos).collect::<Vec<u8>>();
            self.buf.drain(..1);
            if line.ends_with(b"\r") {
                line.pop();
            }
            out.push(line);
        }
        out
    }

    pub fn flush(&mut self) -> Vec<Vec<u8>> {
        if self.buf.is_empty() {
            return Vec::new();
        }
        let mut line = std::mem::take(&mut self.buf);
        if line.ends_with(b"\r") {
            line.pop();
        }
        vec![line]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SseDataItem {
    Done,
    Json(Value),
    Raw(Vec<u8>),
}

fn is_empty_delta_val(v: &Value) -> bool {
    v.is_null() || v.as_str().is_some_and(str::is_empty)
}

/// Clean empty `content` / `reasoning_content` from SSE deltas and patch usage-only `choices: []`.
pub fn sanitize_delta_obj(obj: &Value) -> (bool, Value) {
    let Some(map) = obj.as_object() else {
        return (false, obj.clone());
    };
    let mut changed = false;
    let mut out_map = map.clone();

    if let Some(Value::Array(choices)) = map.get("choices") {
        if !choices.is_empty() {
            let mut new_choices = Vec::with_capacity(choices.len());
            for ch in choices {
                let Some(ch_obj) = ch.as_object() else {
                    new_choices.push(ch.clone());
                    continue;
                };
                let Some(delta_obj) = ch_obj.get("delta").and_then(Value::as_object) else {
                    new_choices.push(ch.clone());
                    continue;
                };

                let mut new_delta = delta_obj.clone();
                let mut delta_changed = false;
                let mut drop_delta = false;

                for key in EMPTY_DELTA_KEYS {
                    let Some(v) = new_delta.get(*key) else {
                        continue;
                    };
                    if is_empty_delta_val(v) {
                        if new_delta.len() == 1 {
                            drop_delta = true;
                            delta_changed = true;
                            break;
                        }
                        new_delta.remove(*key);
                        delta_changed = true;
                    }
                }

                // Strip inert WorkBuddy SSE placeholders (`function_call: null`, `extra_fields: null`,
                // `refusal: ""` / `refusal: null`) without dropping real payloads.
                if !drop_delta {
                    for key in ["function_call", "extra_fields"] {
                        if new_delta.get(key).is_some_and(Value::is_null) {
                            new_delta.remove(key);
                            delta_changed = true;
                        }
                    }
                    if new_delta.get("refusal").is_some_and(is_empty_delta_val) {
                        new_delta.remove("refusal");
                        delta_changed = true;
                    }
                    if delta_changed && new_delta.is_empty() {
                        drop_delta = true;
                    }
                }

                // Upstream PR #276 (niyouqianma/workbuddy2api-hub): omit empty `function.name: ""`
                // placeholders in streaming `tool_calls` deltas so clients do not overwrite an
                // already received tool name while keeping index/id/arguments intact.
                if !drop_delta {
                    if let Some(Value::Array(tool_calls)) = new_delta.get_mut("tool_calls") {
                        for tc in tool_calls.iter_mut() {
                            if let Some(fn_obj) =
                                tc.get_mut("function").and_then(Value::as_object_mut)
                            {
                                if fn_obj.get("name").and_then(Value::as_str) == Some("") {
                                    fn_obj.remove("name");
                                    delta_changed = true;
                                }
                            }
                        }
                    }
                }

                if drop_delta {
                    let has_finish = ch_obj
                        .get("finish_reason")
                        .is_some_and(|v| !v.is_null() && !v.as_str().is_some_and(str::is_empty));
                    changed = true;
                    if has_finish {
                        let idx = ch_obj.get("index").cloned().unwrap_or_else(|| json!(0));
                        let fin = ch_obj.get("finish_reason").cloned().unwrap_or(Value::Null);
                        new_choices.push(json!({
                            "index": idx,
                            "delta": {},
                            "finish_reason": fin
                        }));
                    }
                } else if delta_changed {
                    let mut new_ch = ch_obj.clone();
                    new_ch.insert("delta".into(), Value::Object(new_delta));
                    new_choices.push(Value::Object(new_ch));
                    changed = true;
                } else {
                    new_choices.push(ch.clone());
                }
            }
            if changed {
                out_map.insert("choices".into(), Value::Array(new_choices));
            }
        }
    }

    // Strict OpenAI SDK compat: trailing usage frame with `"choices": []` needs an empty delta item.
    let has_usage = out_map
        .get("usage")
        .and_then(Value::as_object)
        .is_some_and(|u| !u.is_empty());
    let has_empty_choices = out_map
        .get("choices")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    if has_usage && has_empty_choices {
        out_map.insert("choices".into(), json!([{ "index": 0, "delta": {} }]));
        changed = true;
    }

    if !changed {
        (false, obj.clone())
    } else {
        (true, Value::Object(out_map))
    }
}

pub fn sanitize_sse_data(data: &str) -> String {
    if data == "[DONE]" {
        return data.to_string();
    }
    let Ok(obj) = serde_json::from_str::<Value>(data) else {
        return data.to_string();
    };
    let (changed, new_obj) = sanitize_delta_obj(&obj);
    if !changed {
        return data.to_string();
    }
    serde_json::to_string(&new_obj).unwrap_or_else(|_| data.to_string())
}

pub fn parse_sse_data_objects(evt: &[u8]) -> Vec<SseDataItem> {
    let mut out = Vec::new();
    for ln in evt.split(|&b| b == b'\n') {
        let trimmed_start = trim_ascii_start(ln);
        if !trimmed_start.starts_with(b"data:") {
            continue;
        }
        let payload = trim_ascii(&trimmed_start[5..]);
        if payload.is_empty() || payload.eq_ignore_ascii_case(b"[DONE]") {
            out.push(SseDataItem::Done);
            continue;
        }
        match serde_json::from_slice::<Value>(payload) {
            Ok(v) => out.push(SseDataItem::Json(v)),
            Err(_) => out.push(SseDataItem::Raw(payload.to_vec())),
        }
    }
    out
}

fn trim_ascii_start(s: &[u8]) -> &[u8] {
    let idx = s.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(s.len());
    &s[idx..]
}

fn trim_ascii(s: &[u8]) -> &[u8] {
    let start = s.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(s.len());
    let end = s.iter().rposition(|b| !b.is_ascii_whitespace()).map_or(start, |i| i + 1);
    &s[start..end]
}

pub fn encode_sse_chunk(obj: &Value) -> Vec<u8> {
    let mut buf = Vec::with_capacity(128);
    buf.extend_from_slice(b"data: ");
    if let Ok(s) = serde_json::to_string(obj) {
        buf.extend_from_slice(s.as_bytes());
    }
    buf.extend_from_slice(b"\n\n");
    buf
}

pub fn reasoning_text(obj: &Value) -> Option<&str> {
    obj.get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|ch| ch.get("delta"))
        .and_then(|d| d.get("reasoning_content"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn has_non_reasoning_delta(obj: &Value) -> bool {
    let Some(map) = obj.as_object() else {
        return true;
    };
    if map.get("error").is_some_and(|v| !v.is_null() && !matches!(v, Value::Bool(false))) {
        return true;
    }
    let Some(ch) = map
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return true;
    };
    let Some(ch_obj) = ch.as_object() else {
        return true;
    };
    if ch_obj
        .get("finish_reason")
        .is_some_and(|v| !v.is_null() && !v.as_str().is_some_and(str::is_empty))
    {
        return true;
    }
    let Some(delta) = ch_obj.get("delta").and_then(Value::as_object) else {
        return true;
    };
    delta.get("content").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        || delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || delta.get("refusal").is_some_and(|v| !v.is_null() && !v.as_str().is_some_and(str::is_empty))
}

fn remove_reasoning_from_delta(obj: &Value) -> Value {
    let Some(map) = obj.as_object() else {
        return obj.clone();
    };
    let Some(choices) = map.get("choices").and_then(Value::as_array) else {
        return obj.clone();
    };
    let mut changed = false;
    let mut new_choices = Vec::with_capacity(choices.len());
    for ch in choices {
        let Some(ch_obj) = ch.as_object() else {
            new_choices.push(ch.clone());
            continue;
        };
        let Some(delta_obj) = ch_obj.get("delta").and_then(Value::as_object) else {
            new_choices.push(ch.clone());
            continue;
        };
        if delta_obj
            .get("reasoning_content")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            new_choices.push(ch.clone());
            continue;
        }
        let mut new_delta = delta_obj.clone();
        new_delta.remove("reasoning_content");
        let mut new_ch = ch_obj.clone();
        new_ch.insert("delta".into(), Value::Object(new_delta));
        new_choices.push(Value::Object(new_ch));
        changed = true;
    }
    if !changed {
        return obj.clone();
    }
    let mut out = map.clone();
    out.insert("choices".into(), Value::Array(new_choices));
    Value::Object(out)
}

/// Real-time SSE reasoning splitter that decouples inline reasoning from `content` / `tool_calls`.
#[derive(Debug, Clone)]
pub struct ReasoningCoalescer {
    pub enabled: bool,
}

impl Default for ReasoningCoalescer {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl ReasoningCoalescer {
    pub fn feed(&self, evt: &[u8]) -> Vec<Vec<u8>> {
        if evt.is_empty() {
            return Vec::new();
        }
        if !self.enabled {
            return vec![evt.to_vec()];
        }
        let items = parse_sse_data_objects(evt);
        if items.is_empty() {
            return vec![evt.to_vec()];
        }
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            match item {
                SseDataItem::Done => out.push(b"data: [DONE]\n\n".to_vec()),
                SseDataItem::Raw(_) => out.push(evt.to_vec()),
                SseDataItem::Json(o) => {
                    if !o.is_object() {
                        out.push(evt.to_vec());
                        continue;
                    }
                    let rc = reasoning_text(&o).map(ToString::to_string);
                    let advancing = has_non_reasoning_delta(&o);
                    if let (Some(rc_str), true) = (rc, advancing) {
                        let mut delta = Map::new();
                        delta.insert("reasoning_content".into(), Value::String(rc_str));
                        out.push(encode_sse_chunk(&json!({
                            "choices": [{ "index": 0, "delta": delta }]
                        })));
                        let stripped = remove_reasoning_from_delta(&o);
                        out.push(encode_sse_chunk(&stripped));
                    } else {
                        out.push(encode_sse_chunk(&o));
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn line_buffer_reassembles_fragmented_crlf_and_lf_lines() {
        let mut lb = SseLineBuffer::default();
        assert!(lb.feed(b"data: {\"a\":").is_empty());
        let l1 = lb.feed(b"1}\r\ndata: [DONE]\n");
        assert_eq!(l1, vec![b"data: {\"a\":1}".to_vec(), b"data: [DONE]".to_vec()]);
        assert_eq!(lb.feed(b"tail"), Vec::<Vec<u8>>::new());
        assert_eq!(lb.flush(), vec![b"tail".to_vec()]);
    }

    #[test]
    fn sanitize_delta_strips_empty_fields_and_fixes_empty_choices_usage_frame() {
        let mixed = json!({
            "choices": [{
                "index": 0,
                "delta": { "content": "", "reasoning_content": "thinking..." }
            }]
        });
        let (changed, cleaned) = sanitize_delta_obj(&mixed);
        assert!(changed);
        assert!(cleaned["choices"][0]["delta"].get("content").is_none());
        assert_eq!(cleaned["choices"][0]["delta"]["reasoning_content"], "thinking...");

        let usage_tail = json!({
            "choices": [],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
        });
        let (changed_u, fixed_u) = sanitize_delta_obj(&usage_tail);
        assert!(changed_u);
        assert_eq!(fixed_u["choices"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn sanitize_delta_omits_only_empty_tool_call_function_names() {
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [
                        { "index": 0, "id": "call_1", "function": { "name": "", "arguments": "{\"a\":" } },
                        { "index": 1, "id": "call_2", "function": { "name": "read_file", "arguments": "{}" } }
                    ]
                }
            }]
        });
        let (changed, cleaned) = sanitize_delta_obj(&chunk);
        assert!(changed);
        let tcs = cleaned["choices"][0]["delta"]["tool_calls"].as_array().unwrap();
        assert_eq!(tcs.len(), 2);
        assert_eq!(tcs[0]["index"], 0);
        assert_eq!(tcs[0]["id"], "call_1");
        assert!(tcs[0]["function"].get("name").is_none());
        assert_eq!(tcs[0]["function"]["arguments"], "{\"a\":");
        assert_eq!(tcs[1]["function"]["name"], "read_file");
        assert_eq!(tcs[1]["function"]["arguments"], "{}");

        let clean_only_non_empty = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [
                        { "index": 0, "function": { "name": "bash", "arguments": "{}" } }
                    ]
                }
            }]
        });
        assert!(!sanitize_delta_obj(&clean_only_non_empty).0);
    }

    #[test]
    fn sanitize_delta_strips_inert_null_and_empty_refusal_placeholders() {
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "content": "hello",
                    "function_call": null,
                    "extra_fields": null,
                    "refusal": ""
                }
            }]
        });
        let (changed, cleaned) = sanitize_delta_obj(&chunk);
        assert!(changed);
        assert_eq!(cleaned["choices"][0]["delta"], json!({ "content": "hello" }));

        let only_inert = json!({
            "choices": [{
                "index": 0,
                "delta": { "function_call": null, "extra_fields": null, "refusal": "" }
            }]
        });
        let (changed2, cleaned2) = sanitize_delta_obj(&only_inert);
        assert!(changed2);
        assert_eq!(cleaned2["choices"].as_array().unwrap().len(), 0);

        let real_refusal = json!({
            "choices": [{ "index": 0, "delta": { "refusal": "policy" } }]
        });
        assert!(!sanitize_delta_obj(&real_refusal).0);
    }

    #[test]
    fn reasoning_coalescer_splits_interleaved_reasoning_from_tool_calls() {
        let coal = ReasoningCoalescer::default();
        let evt = br#"data: {"choices":[{"index":0,"delta":{"reasoning_content":"plan","tool_calls":[{"index":0,"id":"c1"}]}}]}"#;
        let out = coal.feed(evt);
        assert_eq!(out.len(), 2);
        let first = String::from_utf8(out[0].clone()).unwrap();
        let second = String::from_utf8(out[1].clone()).unwrap();
        assert!(first.contains("\"reasoning_content\":\"plan\""));
        assert!(!first.contains("tool_calls"));
        assert!(!second.contains("reasoning_content"));
        assert!(second.contains("tool_calls"));
    }
}

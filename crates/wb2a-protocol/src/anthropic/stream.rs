use crate::anthropic::resp::map_anthropic_id;
use crate::chat::{is_error_finish_reason, normalize_tool_call_index, resolve_tool_slot_key};
use crate::usage::{translate_usage_to_anthropic, usage_int};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Copy, Clone, PartialEq, Eq)]
enum ActiveBlock {
    Thinking,
    Text,
    ToolUse,
}

struct ToolMeta {
    id: Option<String>,
    name: Option<String>,
    pending_args: String,
}

struct ToolBlock {
    block_index: usize,
    id: String,
    name: String,
    closed: bool,
}

pub struct AnthropicStreamTranslator {
    pub model: String,
    model_explicit: bool,
    pub message_id: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    last_raw_usage: Option<Value>,
    estimated_tokens: u64,
    current_block_index: usize,
    active_block: Option<ActiveBlock>,
    thinking_sealed: bool,
    known_tools: BTreeMap<usize, ToolMeta>,
    tool_blocks: BTreeMap<usize, ToolBlock>,
    message_start_emitted: bool,
    message_delta_emitted: bool,
    message_stop_emitted: bool,
    finish_reason: Option<String>,
    had_tool_call: bool,
    finished: bool,
}

fn format_sse(event: &str, data: Value) -> String {
    let payload = serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string());
    format!("event: {event}\ndata: {payload}\n\n")
}

fn is_terminal_finish_reason(reason: Option<&Value>) -> bool {
    if is_error_finish_reason(reason) {
        return false;
    }
    let Some(r) = reason else {
        return false;
    };
    let Some(s) = r.as_str() else {
        return false;
    };
    let trimmed = s.trim().to_ascii_lowercase();
    !matches!(
        trimmed.as_str(),
        "" | "null" | "none" | "nil" | "undefined" | "false" | "0" | "in_progress" | "generating"
    )
}

fn short_call_id() -> String {
    let hex = Uuid::new_v4().simple().to_string();
    format!("call_{}", &hex[..8])
}

impl AnthropicStreamTranslator {
    pub fn new(model: Option<&str>, message_id: Option<&str>, input_tokens: u64) -> Self {
        let model_explicit = model.is_some_and(|s| !s.is_empty());
        Self {
            model: model
                .filter(|s| !s.is_empty())
                .unwrap_or("claude-3-5-sonnet-20241022")
                .to_string(),
            model_explicit,
            message_id: map_anthropic_id(message_id),
            input_tokens,
            output_tokens: 0,
            last_raw_usage: None,
            estimated_tokens: 0,
            current_block_index: 0,
            active_block: None,
            thinking_sealed: false,
            known_tools: BTreeMap::new(),
            tool_blocks: BTreeMap::new(),
            message_start_emitted: false,
            message_delta_emitted: false,
            message_stop_emitted: false,
            finish_reason: None,
            had_tool_call: false,
            finished: false,
        }
    }

    fn make_message_start(&mut self) -> String {
        self.message_start_emitted = true;
        format_sse(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": self.model,
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": {
                        "input_tokens": self.input_tokens,
                        "output_tokens": 1
                    }
                }
            }),
        )
    }

    fn map_finish_reason(&self, reason: Option<&str>) -> &'static str {
        if self.had_tool_call {
            return "tool_use";
        }
        let r = reason.map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
        match r.as_str() {
            "stop" | "eos" | "done" | "complete" => "end_turn",
            "tool_calls" | "function_call" => "tool_use",
            "length" | "max_tokens" => "max_tokens",
            "content_filter" | "sensitive" | "safety" => "stop_sequence",
            _ => "end_turn",
        }
    }

    fn update_usage(&mut self, raw_usage: &Value) {
        let Some(u) = raw_usage.as_object() else {
            return;
        };
        self.last_raw_usage = Some(raw_usage.clone());
        if let Some(out) = usage_int(
            u.get("completion_tokens")
                .filter(|v| !v.is_null())
                .or_else(|| u.get("output_tokens")),
        ) {
            self.output_tokens = out.max(0) as u64;
        }
        if let Some(inp) = usage_int(
            u.get("prompt_tokens")
                .filter(|v| !v.is_null())
                .or_else(|| u.get("input_tokens")),
        ) {
            self.input_tokens = inp.max(0) as u64;
        }
    }

    fn build_delta_usage(&self, tokens_out: u64) -> Value {
        if let Some(raw) = self.last_raw_usage.as_ref().filter(|v| v.as_object().is_some_and(|m| !m.is_empty())) {
            translate_usage_to_anthropic(Some(raw), Some(tokens_out))
        } else {
            json!({
                "input_tokens": self.input_tokens,
                "output_tokens": tokens_out
            })
        }
    }

    fn close_all_tool_blocks(&mut self) -> Vec<String> {
        let mut events = Vec::new();
        for block in self.tool_blocks.values_mut() {
            if !block.closed {
                block.closed = true;
                events.push(format_sse(
                    "content_block_stop",
                    json!({ "type": "content_block_stop", "index": block.block_index }),
                ));
            }
        }
        if self.active_block == Some(ActiveBlock::ToolUse) {
            self.active_block = None;
        }
        events
    }

    fn close_active_block(&mut self) -> Vec<String> {
        if self.active_block == Some(ActiveBlock::ToolUse) {
            return self.close_all_tool_blocks();
        }
        let mut events = Vec::new();
        if let Some(active) = self.active_block {
            if active == ActiveBlock::Thinking {
                self.thinking_sealed = true;
            }
            events.push(format_sse(
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": self.current_block_index }),
            ));
            self.current_block_index += 1;
            self.active_block = None;
        }
        events
    }

    pub fn feed_chunk(&mut self, chunk: &Value) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        if let Some(err_data) = chunk.get("error").and_then(Value::as_object) {
            let code_str = err_data.get("code").map(|c| match c {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            });
            let err_type = match code_str.as_deref() {
                Some("429") => "rate_limit_error",
                Some("500" | "502" | "503") => "api_error",
                _ => "invalid_request_error",
            };
            let msg = err_data
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("upstream error");
            self.finished = true;
            return vec![format_sse(
                "error",
                json!({
                    "type": "error",
                    "error": { "type": err_type, "message": msg }
                }),
            )];
        }

        let mut events = Vec::new();
        if !self.model_explicit {
            if let Some(m) = chunk.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.model = m.to_string();
            }
        }
        if !self.message_start_emitted {
            if let Some(id) = chunk.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.message_id = map_anthropic_id(Some(id));
            }
        }
        if let Some(usage) = chunk.get("usage").filter(|u| u.as_object().is_some_and(|m| !m.is_empty())) {
            self.update_usage(usage);
        }

        let Some(choices) = chunk.get("choices").and_then(Value::as_array) else {
            return events;
        };
        let Some(choice) = choices.first() else {
            return events;
        };

        if !self.message_start_emitted {
            events.push(self.make_message_start());
        }

        let delta = choice.get("delta");
        let finish_reason = choice.get("finish_reason");
        if is_error_finish_reason(finish_reason) {
            let fr = finish_reason
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("error");
            self.finished = true;
            return vec![format_sse(
                "error",
                json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": format!("upstream stream aborted (finish_reason={fr})")
                    }
                }),
            )];
        }

        if let Some(reasoning) = delta
            .and_then(|d| d.get("reasoning_content").or_else(|| d.get("reasoning")))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.estimated_tokens += (reasoning.chars().count() as u64 / 4).max(1);
            if !self.thinking_sealed {
                if self.active_block != Some(ActiveBlock::Thinking) {
                    events.extend(self.close_active_block());
                    self.active_block = Some(ActiveBlock::Thinking);
                    events.push(format_sse(
                        "content_block_start",
                        json!({
                            "type": "content_block_start",
                            "index": self.current_block_index,
                            "content_block": { "type": "thinking", "thinking": "" }
                        }),
                    ));
                }
                events.push(format_sse(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta",
                        "index": self.current_block_index,
                        "delta": { "type": "thinking_delta", "thinking": reasoning }
                    }),
                ));
            }
        }

        if let Some(content) = delta.and_then(|d| d.get("content")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.thinking_sealed = true;
            self.estimated_tokens += (content.chars().count() as u64 / 4).max(1);
            if self.active_block != Some(ActiveBlock::Text) {
                events.extend(self.close_active_block());
                self.active_block = Some(ActiveBlock::Text);
                events.push(format_sse(
                    "content_block_start",
                    json!({
                        "type": "content_block_start",
                        "index": self.current_block_index,
                        "content_block": { "type": "text", "text": "" }
                    }),
                ));
            }
            events.push(format_sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": self.current_block_index,
                    "delta": { "type": "text_delta", "text": content }
                }),
            ));
        }

        if let Some(tool_calls) = delta.and_then(|d| d.get("tool_calls")).and_then(Value::as_array).filter(|a| !a.is_empty()) {
            for tc in tool_calls {
                let tc_idx = if tc.get("index").is_some_and(|v| !v.is_null()) {
                    normalize_tool_call_index(tc.get("index"))
                } else {
                    resolve_tool_slot_key(&self.known_tools, |m| m.id.as_deref(), tc)
                };
                let fn_obj = tc.get("function").and_then(Value::as_object);
                let tc_id = tc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
                let tc_name = fn_obj.and_then(|f| f.get("name")).and_then(Value::as_str).filter(|s| !s.is_empty());
                let args_delta = fn_obj.and_then(|f| f.get("arguments")).and_then(Value::as_str).filter(|s| !s.is_empty());
                if let Some(args) = args_delta {
                    self.estimated_tokens += (args.chars().count() as u64 / 4).max(1);
                }

                let (meta_id, meta_name, flushed_args) = {
                    let meta = self.known_tools.entry(tc_idx).or_insert(ToolMeta {
                        id: None,
                        name: None,
                        pending_args: String::new(),
                    });
                    if meta.id.is_none() {
                        meta.id = tc_id.map(ToString::to_string);
                    }
                    if meta.name.is_none() {
                        meta.name = tc_name.map(ToString::to_string);
                    }
                    if !self.tool_blocks.contains_key(&tc_idx) {
                        if let Some(args) = args_delta {
                            meta.pending_args.push_str(args);
                        }
                        if meta.name.is_none() {
                            continue;
                        }
                        let buffered = std::mem::take(&mut meta.pending_args);
                        (meta.id.clone(), meta.name.clone(), buffered)
                    } else {
                        (meta.id.clone(), meta.name.clone(), String::new())
                    }
                };

                self.thinking_sealed = true;
                self.had_tool_call = true;
                if matches!(self.active_block, Some(ActiveBlock::Thinking | ActiveBlock::Text)) {
                    events.extend(self.close_active_block());
                }
                self.active_block = Some(ActiveBlock::ToolUse);

                let (block_idx, emit_args) = match self.tool_blocks.get_mut(&tc_idx) {
                    Some(b) => {
                        if b.id.is_empty() {
                            if let Some(id) = tc_id {
                                b.id = id.to_string();
                            }
                        }
                        if b.name.is_empty() {
                            if let Some(name) = tc_name {
                                b.name = name.to_string();
                            }
                        }
                        (b.block_index, args_delta.map(ToString::to_string))
                    }
                    None => {
                        let tool_id = meta_id.or_else(|| tc_id.map(ToString::to_string)).unwrap_or_else(short_call_id);
                        let tool_name = meta_name.or_else(|| tc_name.map(ToString::to_string)).unwrap_or_default();
                        let block_idx = self.current_block_index;
                        self.current_block_index += 1;
                        self.tool_blocks.insert(
                            tc_idx,
                            ToolBlock {
                                block_index: block_idx,
                                id: tool_id.clone(),
                                name: tool_name.clone(),
                                closed: false,
                            },
                        );
                        events.push(format_sse(
                            "content_block_start",
                            json!({
                                "type": "content_block_start",
                                "index": block_idx,
                                "content_block": {
                                    "type": "tool_use",
                                    "id": tool_id,
                                    "name": tool_name,
                                    "input": {}
                                }
                            }),
                        ));
                        let buffered = (!flushed_args.is_empty()).then_some(flushed_args);
                        (block_idx, buffered)
                    }
                };
                if let Some(partial_json) = emit_args {
                    events.push(format_sse(
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": block_idx,
                            "delta": { "type": "input_json_delta", "partial_json": partial_json }
                        }),
                    ));
                }
            }
        }

        if is_terminal_finish_reason(finish_reason) {
            let fr_str = finish_reason.and_then(Value::as_str).map(|s| s.trim().to_string());
            self.finish_reason = fr_str.clone();
            events.extend(self.close_active_block());
            events.extend(self.close_all_tool_blocks());

            if !self.message_delta_emitted {
                let stop_reason = self.map_finish_reason(fr_str.as_deref());
                let tokens_out = if self.output_tokens > 0 {
                    self.output_tokens
                } else {
                    self.estimated_tokens.max(1)
                };
                let usage = self.build_delta_usage(tokens_out);
                events.push(format_sse(
                    "message_delta",
                    json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": stop_reason, "stop_sequence": Value::Null },
                        "usage": usage
                    }),
                ));
                self.message_delta_emitted = true;
            }
        }

        events
    }

    pub fn feed_line(&mut self, line: &str) -> Vec<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            return Vec::new();
        }
        let payload = trimmed
            .strip_prefix("data:")
            .map(str::trim)
            .unwrap_or(trimmed);
        if payload == "[DONE]" {
            return self.finalize();
        }
        let Ok(chunk) = serde_json::from_str::<Value>(payload) else {
            return Vec::new();
        };
        self.feed_chunk(&chunk)
    }

    pub fn finalize(&mut self) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut events = Vec::new();
        if !self.message_start_emitted {
            events.push(self.make_message_start());
        }
        events.extend(self.close_active_block());
        events.extend(self.close_all_tool_blocks());

        if !self.message_delta_emitted {
            let stop_reason = self.map_finish_reason(self.finish_reason.as_deref());
            let tokens_out = if self.output_tokens > 0 {
                self.output_tokens
            } else {
                self.estimated_tokens.max(1)
            };
            let usage = self.build_delta_usage(tokens_out);
            events.push(format_sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": stop_reason, "stop_sequence": Value::Null },
                    "usage": usage
                }),
            ));
            self.message_delta_emitted = true;
        }
        if !self.message_stop_emitted {
            events.push(format_sse("message_stop", json!({ "type": "message_stop" })));
            self.message_stop_emitted = true;
        }
        self.finished = true;
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn translates_thinking_sealed_after_text_parallel_tools_and_usage() {
        let mut tr = AnthropicStreamTranslator::new(Some("claude-sonnet"), Some("chatcmpl-abc"), 0);
        let e1 = tr.feed_chunk(&json!({
            "choices": [{ "delta": { "reasoning_content": "step1" }, "finish_reason": null }]
        }));
        assert!(e1.iter().any(|s| s.contains("\"type\":\"message_start\"") || s.contains("\"type\": \"message_start\"")));
        assert!(e1.iter().any(|s| s.contains("thinking_delta")));

        let e2 = tr.feed_chunk(&json!({
            "choices": [{ "delta": { "content": "hello" }, "finish_reason": null }]
        }));
        assert!(e2.iter().any(|s| s.contains("\"type\":\"content_block_stop\"") || s.contains("\"type\": \"content_block_stop\"")));
        assert!(e2.iter().any(|s| s.contains("text_delta")));

        let e_late = tr.feed_chunk(&json!({
            "choices": [{ "delta": { "reasoning_content": "late" }, "finish_reason": null }]
        }));
        assert!(e_late.is_empty());

        let e3 = tr.feed_chunk(&json!({
            "choices": [{ "delta": { "tool_calls": [{ "index": "0", "id": "c1", "function": { "name": "bash", "arguments": "{\"a\":" } }] }, "finish_reason": null }]
        }));
        let e4 = tr.feed_chunk(&json!({
            "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": "1}" } }] }, "finish_reason": null }]
        }));
        let start_count = e3.iter().chain(e4.iter()).filter(|s| s.contains("content_block_start")).count();
        assert_eq!(start_count, 1);

        let e_end = tr.feed_line(r#"data: {"usage":{"prompt_tokens":50,"completion_tokens":12,"prompt_tokens_details":{"cached_tokens":10}},"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#);
        let e_done = tr.feed_line("data: [DONE]");
        let all_end = [e_end, e_done].concat().join("");
        assert!(all_end.contains("message_delta"));
        assert!(all_end.contains("tool_use"));
        assert!(all_end.contains("cache_read_input_tokens"));
        assert!(all_end.contains("message_stop"));
    }

    #[test]
    fn abnormal_finish_reason_emits_error_and_blocks_message_stop() {
        for reason in ["abort", "aborted", "ABORT", "network_error", "error"] {
            let mut tr = AnthropicStreamTranslator::new(Some("claude-sonnet"), Some("chatcmpl-abort"), 0);
            let _ = tr.feed_chunk(&json!({
                "choices": [{ "delta": { "content": "partial" }, "finish_reason": null }]
            }));
            let err_ev = tr.feed_chunk(&json!({
                "choices": [{ "delta": {}, "finish_reason": reason }]
            }));
            let done_ev = tr.feed_line("data: [DONE]");
            let fin_ev = tr.finalize();
            let tail = [err_ev, done_ev, fin_ev].concat().join("");
            assert!(tail.contains("event: error"), "reason={reason} tail={tail}");
            assert!(!tail.contains("message_stop"), "reason={reason} tail={tail}");
            assert!(!tail.contains("end_turn"), "reason={reason} tail={tail}");
        }
    }

    #[test]
    fn delays_tool_use_open_until_name_arrives_and_flushes_buffered_args() {
        let mut tr = AnthropicStreamTranslator::new(Some("claude-sonnet"), Some("chatcmpl-late"), 0);
        let e1 = tr.feed_chunk(&json!({
            "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "call_late", "function": { "arguments": "{\"cmd\":" } }] }, "finish_reason": null }]
        }));
        let e2 = tr.feed_chunk(&json!({
            "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": "\"ls\"}" } }] }, "finish_reason": null }]
        }));
        let before_name = [e1, e2].concat().join("");
        assert!(!before_name.contains("content_block_start"), "must not open unnamed tool_use: {before_name}");
        assert!(!before_name.contains("input_json_delta"), "must buffer args until name arrives: {before_name}");

        let e3 = tr.feed_chunk(&json!({
            "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "name": "bash" } }] }, "finish_reason": null }]
        }));
        let on_name = e3.join("");
        assert_eq!(e3.iter().filter(|s| s.contains("content_block_start")).count(), 1, "{on_name}");
        assert!(on_name.contains("\"id\":\"call_late\""), "{on_name}");
        assert!(on_name.contains("\"name\":\"bash\""), "{on_name}");
        assert!(on_name.contains("input_json_delta"), "{on_name}");
        assert!(on_name.contains("{\\\"cmd\\\":\\\"ls\\\"}"), "{on_name}");

        let e_end = tr.feed_chunk(&json!({
            "choices": [{ "delta": {}, "finish_reason": "tool_calls" }]
        }));
        let e_done = tr.feed_line("data: [DONE]");
        let tail = [e_end, e_done].concat().join("");
        assert!(tail.contains("content_block_stop"), "{tail}");
        assert!(tail.contains("\"stop_reason\":\"tool_use\""), "{tail}");
        assert!(tail.contains("message_stop"), "{tail}");

        let mut unnamed = AnthropicStreamTranslator::new(Some("claude-sonnet"), Some("chatcmpl-unnamed"), 0);
        let u1 = unnamed.feed_chunk(&json!({
            "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "call_noname", "function": { "arguments": "{}" } }] }, "finish_reason": null }]
        }));
        let u2 = unnamed.feed_chunk(&json!({
            "choices": [{ "delta": {}, "finish_reason": "stop" }]
        }));
        let u3 = unnamed.feed_line("data: [DONE]");
        let unnamed_all = [u1, u2, u3].concat().join("");
        assert!(!unnamed_all.contains("content_block_start"), "unnamed tool_use must never open: {unnamed_all}");
        assert!(unnamed_all.contains("\"stop_reason\":\"end_turn\""), "{unnamed_all}");
    }
}

use crate::chat::{is_error_finish_reason, normalize_tool_call_index, resolve_tool_slot_key};
use crate::responses::req::{apply_namespace_to_fc_item, rand_id, NamespaceToolMap};
use crate::usage::build_responses_usage;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

struct ToolCallSlot {
    id: String,
    name: String,
    args: String,
    fc_id: String,
    output_idx: usize,
    emitted: bool,
}

/// Real-time Chat Completions SSE -> OpenAI Responses SSE event stream converter.
pub struct ResponsesStreamConverter {
    pub resp_id: String,
    pub msg_id: String,
    pub model: String,
    pub created_at: i64,
    pub sequence_number: u64,
    emitted_created: bool,
    emitted_msg_item: bool,
    emitted_content_part: bool,
    content: String,
    reasoning_content: String,
    tool_calls: BTreeMap<usize, ToolCallSlot>,
    usage: Option<Value>,
    failed: bool,
    saw_terminal: bool,
    incomplete_reason: Option<&'static str>,
    next_output_index: usize,
    msg_output_idx: Option<usize>,
    ns_map: NamespaceToolMap,
}

impl ResponsesStreamConverter {
    pub fn new(model: &str, created_at: i64) -> Self {
        Self {
            resp_id: rand_id("resp_"),
            msg_id: rand_id("msg_"),
            model: model.to_string(),
            created_at,
            sequence_number: 0,
            emitted_created: false,
            emitted_msg_item: false,
            emitted_content_part: false,
            content: String::new(),
            reasoning_content: String::new(),
            tool_calls: BTreeMap::new(),
            usage: None,
            failed: false,
            saw_terminal: false,
            incomplete_reason: None,
            next_output_index: 0,
            msg_output_idx: None,
            ns_map: NamespaceToolMap::default(),
        }
    }

    pub fn with_namespace_map(mut self, ns_map: NamespaceToolMap) -> Self {
        self.ns_map = ns_map;
        self
    }

    pub fn is_failed(&self) -> bool {
        self.failed
    }

    fn alloc_output_index(&mut self) -> usize {
        let idx = self.next_output_index;
        self.next_output_index += 1;
        idx
    }

    fn fmt(&mut self, event_type: &str, mut data: Map<String, Value>) -> String {
        let seq = self.sequence_number;
        self.sequence_number += 1;
        data.insert("type".into(), json!(event_type));
        data.insert("sequence_number".into(), json!(seq));
        let serialized = serde_json::to_string(&Value::Object(data)).unwrap_or_else(|_| "{}".to_string());
        format!("data: {serialized}\n\n")
    }

    fn effective_call_id(resp_id: &str, tc: &ToolCallSlot) -> String {
        if !tc.id.is_empty() {
            tc.id.clone()
        } else {
            format!("call_{resp_id}_{}", tc.output_idx)
        }
    }

    fn build_msg_item(&self, status: &str, empty: bool) -> Value {
        let content = if empty {
            json!([])
        } else {
            json!([{ "type": "output_text", "text": self.content, "annotations": [] }])
        };
        let mut item = json!({
            "type": "message",
            "id": self.msg_id,
            "status": status,
            "role": "assistant",
            "content": content
        });
        if status == "completed" {
            let phase = if self.tool_calls.is_empty() {
                "final_answer"
            } else {
                "commentary"
            };
            if let Some(obj) = item.as_object_mut() {
                obj.insert("phase".into(), json!(phase));
            }
        }
        item
    }

    fn build_fc_item(
        resp_id: &str,
        tc: &ToolCallSlot,
        status: &str,
        ns_map: &NamespaceToolMap,
    ) -> Value {
        let mut item = json!({
            "type": "function_call",
            "id": tc.fc_id,
            "call_id": Self::effective_call_id(resp_id, tc),
            "name": tc.name,
            "arguments": tc.args,
            "status": status
        });
        apply_namespace_to_fc_item(&mut item, &tc.name, ns_map);
        item
    }

    fn build_response_obj(&self, status: &str) -> Value {
        let mut items: Vec<(usize, Value)> = Vec::new();
        if self.emitted_msg_item || !self.content.is_empty() {
            let oi = self.msg_output_idx.unwrap_or(0);
            items.push((oi, self.build_msg_item(status, false)));
        }
        for tc in self.tool_calls.values() {
            if tc.emitted {
                items.push((
                    tc.output_idx,
                    Self::build_fc_item(&self.resp_id, tc, status, &self.ns_map),
                ));
            }
        }
        items.sort_by_key(|(oi, _)| *oi);
        let output: Vec<Value> = items.into_iter().map(|(_, v)| v).collect();
        let usage = build_responses_usage(self.usage.as_ref());
        json!({
            "id": self.resp_id,
            "object": "response",
            "created_at": self.created_at,
            "status": status,
            "model": self.model,
            "output": output,
            "usage": usage
        })
    }

    fn emit_failed(&mut self, msg: &str, code: &str) -> String {
        let mut events = String::new();
        self.failed = true;
        if !self.emitted_created {
            let resp = self.build_response_obj("in_progress");
            let mut m = Map::new();
            m.insert("response".into(), resp);
            events.push_str(&self.fmt("response.created", m));
            self.emitted_created = true;
        }
        let mut resp_failed = self.build_response_obj("failed");
        if let Some(obj) = resp_failed.as_object_mut() {
            obj.insert("error".into(), json!({ "message": msg, "code": code }));
        }
        let mut m = Map::new();
        m.insert("response".into(), resp_failed);
        events.push_str(&self.fmt("response.failed", m));
        events
    }

    pub fn feed_chunk(&mut self, chunk: &Value) -> String {
        if self.failed {
            return String::new();
        }
        if let Some(u) = chunk.get("usage").filter(|v| v.as_object().is_some_and(|m| !m.is_empty())) {
            self.usage = Some(u.clone());
        }

        if let Some(err_data) = chunk.get("error").and_then(Value::as_object) {
            let err_msg = err_data
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("upstream error");
            let err_code = err_data
                .get("code")
                .map(|c| match c {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_else(|| "502".to_string());
            return self.emit_failed(err_msg, &err_code);
        }

        if let Some(choices) = chunk.get("choices").and_then(Value::as_array) {
            for ch in choices {
                let fr = ch.get("finish_reason");
                if is_error_finish_reason(fr) {
                    let reason = fr.and_then(Value::as_str).map(str::trim).unwrap_or("error");
                    return self.emit_failed(
                        &format!("upstream stream aborted (finish_reason={reason})"),
                        "upstream_aborted",
                    );
                }
                if let Some(reason_raw) = fr.and_then(Value::as_str).map(str::trim) {
                    if reason_raw.eq_ignore_ascii_case("length") {
                        self.incomplete_reason = Some("max_output_tokens");
                    } else if reason_raw.eq_ignore_ascii_case("content_filter") {
                        self.incomplete_reason = Some("content_filter");
                    }
                }
                if fr.is_some_and(|v| !v.is_null() && !v.as_str().is_some_and(str::is_empty)) {
                    self.saw_terminal = true;
                }
            }
        }

        let mut events = String::new();
        if let Some(model) = chunk.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.model = model.to_string();
        }
        if !self.emitted_created {
            let resp = self.build_response_obj("in_progress");
            let mut m1 = Map::new();
            m1.insert("response".into(), resp.clone());
            events.push_str(&self.fmt("response.created", m1));
            let mut m2 = Map::new();
            m2.insert("response".into(), resp);
            events.push_str(&self.fmt("response.in_progress", m2));
            self.emitted_created = true;
        }

        let Some(choices) = chunk.get("choices").and_then(Value::as_array) else {
            return events;
        };

        for choice in choices {
            let delta = choice.get("delta").and_then(Value::as_object);
            if let Some(rc) = delta
                .and_then(|d| d.get("reasoning_content").or_else(|| d.get("reasoning")))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                self.reasoning_content.push_str(rc);
            }

            if let Some(content) = delta.and_then(|d| d.get("content")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                if !self.emitted_msg_item {
                    let oi = self.alloc_output_index();
                    self.msg_output_idx = Some(oi);
                    let mut m = Map::new();
                    m.insert("response_id".into(), json!(self.resp_id));
                    m.insert("output_index".into(), json!(oi));
                    m.insert("item".into(), self.build_msg_item("in_progress", true));
                    events.push_str(&self.fmt("response.output_item.added", m));
                    self.emitted_msg_item = true;
                }
                if !self.emitted_content_part {
                    let oi = self.msg_output_idx.unwrap_or(0);
                    let mut m = Map::new();
                    m.insert("response_id".into(), json!(self.resp_id));
                    m.insert("item_id".into(), json!(self.msg_id));
                    m.insert("output_index".into(), json!(oi));
                    m.insert("content_index".into(), json!(0));
                    m.insert("part".into(), json!({ "type": "output_text", "text": "", "annotations": [] }));
                    events.push_str(&self.fmt("response.content_part.added", m));
                    self.emitted_content_part = true;
                }
                self.content.push_str(content);
                let oi = self.msg_output_idx.unwrap_or(0);
                let mut m = Map::new();
                m.insert("response_id".into(), json!(self.resp_id));
                m.insert("item_id".into(), json!(self.msg_id));
                m.insert("output_index".into(), json!(oi));
                m.insert("content_index".into(), json!(0));
                m.insert("delta".into(), json!(content));
                events.push_str(&self.fmt("response.output_text.delta", m));
            }

            if let Some(tcs) = delta.and_then(|d| d.get("tool_calls")).and_then(Value::as_array) {
                for tc in tcs {
                    let idx = if tc.get("index").is_some_and(|v| !v.is_null()) {
                        normalize_tool_call_index(tc.get("index"))
                    } else {
                        resolve_tool_slot_key(
                            &self.tool_calls,
                            |s| (!s.id.is_empty()).then_some(s.id.as_str()),
                            tc,
                        )
                    };
                    if !self.tool_calls.contains_key(&idx) {
                        let oi = self.alloc_output_index();
                        self.tool_calls.insert(
                            idx,
                            ToolCallSlot {
                                id: tc.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                                name: String::new(),
                                args: String::new(),
                                fc_id: rand_id("fc_"),
                                output_idx: oi,
                                emitted: false,
                            },
                        );
                    }
                    let fn_obj = tc.get("function").and_then(Value::as_object);
                    let (oi, fc_id, slot_id, need_emit_added, fc_item_opt, arg_delta_opt) = {
                        let slot = self.tool_calls.get_mut(&idx).expect("slot inserted");
                        if slot.id.is_empty() {
                            if let Some(id) = tc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                slot.id = id.to_string();
                            }
                        }
                        if slot.name.is_empty() {
                            if let Some(name) = fn_obj.and_then(|f| f.get("name")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                slot.name = name.to_string();
                            }
                        }
                        let mut emit_item = None;
                        let need_add = !slot.emitted;
                        if need_add {
                            slot.emitted = true;
                            emit_item = Some(Self::build_fc_item(
                                &self.resp_id,
                                slot,
                                "in_progress",
                                &self.ns_map,
                            ));
                        }
                        let args_piece = fn_obj
                            .and_then(|f| f.get("arguments"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                        if let Some(ref a) = args_piece {
                            slot.args.push_str(a);
                        }
                        (
                            slot.output_idx,
                            slot.fc_id.clone(),
                            Self::effective_call_id(&self.resp_id, slot),
                            need_add,
                            emit_item,
                            args_piece,
                        )
                    };

                    if need_emit_added {
                        let mut m = Map::new();
                        m.insert("response_id".into(), json!(self.resp_id));
                        m.insert("output_index".into(), json!(oi));
                        m.insert("item".into(), fc_item_opt.expect("item set"));
                        events.push_str(&self.fmt("response.output_item.added", m));
                    }
                    if let Some(piece) = arg_delta_opt {
                        let mut m = Map::new();
                        m.insert("response_id".into(), json!(self.resp_id));
                        m.insert("item_id".into(), json!(fc_id));
                        m.insert("call_id".into(), json!(slot_id));
                        m.insert("output_index".into(), json!(oi));
                        m.insert("delta".into(), json!(piece));
                        events.push_str(&self.fmt("response.function_call_arguments.delta", m));
                    }
                }
            }
        }

        events
    }

    pub fn finish(&mut self) -> String {
        if self.failed {
            return String::new();
        }
        if !self.saw_terminal && (!self.content.is_empty() || !self.tool_calls.is_empty() || self.emitted_msg_item) {
            let mut events = String::new();
            if !self.emitted_created {
                let resp = self.build_response_obj("in_progress");
                let mut m = Map::new();
                m.insert("response".into(), resp);
                events.push_str(&self.fmt("response.created", m));
                self.emitted_created = true;
            }
            let mut resp_failed = self.build_response_obj("failed");
            if let Some(obj) = resp_failed.as_object_mut() {
                obj.insert(
                    "error".into(),
                    json!({
                        "message": "upstream stream interrupted before a completion marker; the answer may be truncated",
                        "code": "upstream_stream_interrupted"
                    }),
                );
            }
            let mut m = Map::new();
            m.insert("response".into(), resp_failed);
            events.push_str(&self.fmt("response.failed", m));
            self.failed = true;
            return events;
        }

        let mut events = String::new();
        let terminal_status = if self.incomplete_reason.is_some() {
            "incomplete"
        } else {
            "completed"
        };
        if self.emitted_content_part {
            let oi = self.msg_output_idx.unwrap_or(0);
            let mut m1 = Map::new();
            m1.insert("response_id".into(), json!(self.resp_id));
            m1.insert("item_id".into(), json!(self.msg_id));
            m1.insert("output_index".into(), json!(oi));
            m1.insert("content_index".into(), json!(0));
            m1.insert("text".into(), json!(self.content));
            events.push_str(&self.fmt("response.output_text.done", m1));

            let mut m2 = Map::new();
            m2.insert("response_id".into(), json!(self.resp_id));
            m2.insert("item_id".into(), json!(self.msg_id));
            m2.insert("output_index".into(), json!(oi));
            m2.insert("content_index".into(), json!(0));
            m2.insert("part".into(), json!({ "type": "output_text", "text": self.content, "annotations": [] }));
            events.push_str(&self.fmt("response.content_part.done", m2));
        }

        if self.emitted_msg_item {
            let oi = self.msg_output_idx.unwrap_or(0);
            let mut m = Map::new();
            m.insert("response_id".into(), json!(self.resp_id));
            m.insert("output_index".into(), json!(oi));
            m.insert("item".into(), self.build_msg_item(terminal_status, false));
            events.push_str(&self.fmt("response.output_item.done", m));
        }

        let emitted_tools: Vec<(usize, String, String, String, Value)> = self
            .tool_calls
            .values()
            .filter(|tc| tc.emitted)
            .map(|tc| {
                (
                    tc.output_idx,
                    tc.fc_id.clone(),
                    Self::effective_call_id(&self.resp_id, tc),
                    tc.args.clone(),
                    Self::build_fc_item(&self.resp_id, tc, terminal_status, &self.ns_map),
                )
            })
            .collect();

        for (oi, fc_id, call_id, args, completed_item) in emitted_tools {
            let mut m1 = Map::new();
            m1.insert("response_id".into(), json!(self.resp_id));
            m1.insert("item_id".into(), json!(fc_id));
            m1.insert("call_id".into(), json!(call_id));
            m1.insert("output_index".into(), json!(oi));
            m1.insert("arguments".into(), json!(args));
            events.push_str(&self.fmt("response.function_call_arguments.done", m1));

            let mut m2 = Map::new();
            m2.insert("response_id".into(), json!(self.resp_id));
            m2.insert("output_index".into(), json!(oi));
            m2.insert("item".into(), completed_item);
            events.push_str(&self.fmt("response.output_item.done", m2));
        }

        if let Some(reason) = self.incomplete_reason {
            let mut resp = self.build_response_obj("incomplete");
            if let Some(obj) = resp.as_object_mut() {
                obj.insert("incomplete_details".into(), json!({ "reason": reason }));
            }
            let mut m = Map::new();
            m.insert("response".into(), resp);
            events.push_str(&self.fmt("response.incomplete", m));
        } else {
            let mut m = Map::new();
            m.insert("response".into(), self.build_response_obj("completed"));
            events.push_str(&self.fmt("response.completed", m));
        }
        events
    }

    pub fn build_assistant_message(&self) -> Value {
        let mut msg = Map::new();
        msg.insert("role".into(), json!("assistant"));
        msg.insert("content".into(), json!(self.content));
        if !self.reasoning_content.is_empty() {
            msg.insert("reasoning_content".into(), json!(self.reasoning_content));
        }
        if !self.tool_calls.is_empty() {
            let tcs: Vec<Value> = self
                .tool_calls
                .values()
                .map(|tc| {
                    let id = Self::effective_call_id(&self.resp_id, tc);
                    json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": tc.name,
                            "arguments": tc.args
                        }
                    })
                })
                .collect();
            msg.insert("tool_calls".into(), Value::Array(tcs));
        }
        Value::Object(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_monotonic_sequence_and_numeric_tool_order_and_truncation_sentinel() {
        let mut conv = ResponsesStreamConverter::new("gpt-5", 1700000000);
        let s1 = conv.feed_chunk(&json!({
            "choices": [{
                "delta": {
                    "reasoning_content": "plan",
                    "content": "hi",
                    "tool_calls": [
                        { "index": "10", "id": "c10", "function": { "name": "t10", "arguments": "{}" } },
                        { "index": "2", "id": "c2", "function": { "name": "t2", "arguments": "{}" } }
                    ]
                },
                "finish_reason": null
            }]
        }));
        assert!(s1.contains("response.created"));
        assert!(s1.contains("response.output_text.delta"));
        assert!(s1.contains("\"sequence_number\":0"));
        assert!(s1.contains("\"sequence_number\":1"));

        let truncated_end = conv.finish();
        assert!(truncated_end.contains("response.failed"));
        assert!(truncated_end.contains("upstream_stream_interrupted"));
        assert!(conv.is_failed());

        let replay = conv.build_assistant_message();
        assert_eq!(replay["reasoning_content"], "plan");
        assert_eq!(replay["tool_calls"][0]["id"], "c2");
        assert_eq!(replay["tool_calls"][1]["id"], "c10");
    }

    #[test]
    fn abnormal_finish_reason_emits_response_failed_not_completed() {
        for reason in ["abort", "aborted", "ABORT", "network_error", "error"] {
            let mut conv = ResponsesStreamConverter::new("gpt-5", 1700000000);
            let _ = conv.feed_chunk(&json!({
                "choices": [{ "delta": { "content": "partial" }, "finish_reason": null }]
            }));
            let err_ev = conv.feed_chunk(&json!({
                "choices": [{ "delta": {}, "finish_reason": reason }]
            }));
            let fin_ev = conv.finish();
            let tail = format!("{err_ev}{fin_ev}");
            assert!(conv.is_failed(), "reason={reason}");
            assert!(tail.contains("response.failed"), "reason={reason} tail={tail}");
            assert!(!tail.contains("response.completed"), "reason={reason} tail={tail}");
        }
    }

    #[test]
    fn stream_sets_message_phase_on_completion_and_consistent_empty_call_id_fallback() {
        let mut final_conv = ResponsesStreamConverter::new("glm-5.3", 1700000000);
        let _ = final_conv.feed_chunk(&json!({
            "choices": [{ "delta": { "content": "all set" }, "finish_reason": null }]
        }));
        let _ = final_conv.feed_chunk(&json!({
            "choices": [{ "delta": {}, "finish_reason": "stop" }]
        }));
        let final_ev = final_conv.finish();
        assert!(final_ev.contains("\"phase\":\"final_answer\""), "final_ev={final_ev}");

        let mut tool_conv = ResponsesStreamConverter::new("glm-5.3", 1700000000);
        let added = tool_conv.feed_chunk(&json!({
            "choices": [{
                "delta": {
                    "content": "checking",
                    "tool_calls": [{ "index": 0, "id": "", "function": { "name": "ls", "arguments": "{}" } }]
                },
                "finish_reason": null
            }]
        }));
        assert!(!added.contains("\"phase\":\"final_answer\""), "in_progress must not claim final_answer: {added}");
        let _ = tool_conv.feed_chunk(&json!({
            "choices": [{ "delta": {}, "finish_reason": "tool_calls" }]
        }));
        let done_ev = tool_conv.finish();
        assert!(done_ev.contains("\"phase\":\"commentary\""), "done_ev={done_ev}");
        let replay = tool_conv.build_assistant_message();
        let replay_id = replay["tool_calls"][0]["id"].as_str().unwrap();
        assert!(!replay_id.is_empty());
        assert!(
            added.contains(&format!("\"call_id\":\"{replay_id}\"")),
            "added call_id mismatch: replay_id={replay_id} added={added}"
        );
        assert!(
            done_ev.contains(&format!("\"call_id\":\"{replay_id}\"")),
            "done call_id mismatch: replay_id={replay_id} done_ev={done_ev}"
        );
    }

    #[test]
    fn streams_restored_namespace_and_keeps_flat_name_in_replay_history() {
        let (_chat, ns_map) = crate::responses::req::responses_request_to_chat_with_store_and_ns(
            &json!({
                "model": "deepseek-v4.1-flash",
                "tools": [{
                    "type": "namespace",
                    "name": "mcp__muselink",
                    "tools": [{ "type": "function", "name": "muselink_claim_task", "parameters": { "type": "object" } }]
                }],
                "input": "claim"
            }),
            &crate::responses::req::ResponseHistoryStore::default(),
        )
        .unwrap();
        let mut conv = ResponsesStreamConverter::new("deepseek-v4.1-flash", 1700000000)
            .with_namespace_map(ns_map);
        let added = conv.feed_chunk(&json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_ns_1",
                        "function": { "name": "mcp__muselink__muselink_claim_task", "arguments": "{}" }
                    }]
                },
                "finish_reason": null
            }]
        }));
        let _ = conv.feed_chunk(&json!({
            "choices": [{ "delta": {}, "finish_reason": "tool_calls" }]
        }));
        let done_ev = conv.finish();
        for ev_block in [added.as_str(), done_ev.as_str()] {
            assert!(
                ev_block.contains("\"namespace\":\"mcp__muselink\""),
                "missing namespace in SSE: {ev_block}"
            );
            assert!(
                ev_block.contains("\"name\":\"muselink_claim_task\""),
                "missing restored name in SSE: {ev_block}"
            );
        }
        let replay = conv.build_assistant_message();
        assert_eq!(
            replay["tool_calls"][0]["function"]["name"],
            "mcp__muselink__muselink_claim_task"
        );
    }

    #[test]
    fn length_and_content_filter_emit_response_incomplete_not_completed() {
        for (finish_reason, expected_reason) in [
            ("length", "max_output_tokens"),
            ("content_filter", "content_filter"),
        ] {
            let mut conv = ResponsesStreamConverter::new("gpt-5", 1700000000);
            let _ = conv.feed_chunk(&json!({
                "choices": [{ "delta": { "content": "partial" }, "finish_reason": null }]
            }));
            let _ = conv.feed_chunk(&json!({
                "choices": [{ "delta": {}, "finish_reason": finish_reason }]
            }));
            let fin_ev = conv.finish();
            assert!(!conv.is_failed(), "reason={finish_reason}");
            assert!(
                fin_ev.contains("\"type\":\"response.incomplete\""),
                "reason={finish_reason} fin_ev={fin_ev}"
            );
            assert!(
                fin_ev.contains(&format!("\"reason\":\"{expected_reason}\"")),
                "reason={finish_reason} fin_ev={fin_ev}"
            );
            assert!(
                fin_ev.contains("\"status\":\"incomplete\""),
                "reason={finish_reason} fin_ev={fin_ev}"
            );
            assert!(
                !fin_ev.contains("response.completed"),
                "reason={finish_reason} fin_ev={fin_ev}"
            );
        }
    }
}

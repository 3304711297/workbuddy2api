//! Upstream SSE pass-through streaming, observation window, and usage accounting.

use crate::models::ModelRegionScope;
use crate::rotator::failover_jitter;
use crate::storage::{
    now_epoch_secs_f64, truncate_text, LogLevel, SnapshotContext, StorageService, UsageWriteParams,
};
use crate::stream_sink::{build_sse_response_headers, StreamSink, StreamTransform};
use crate::upstream_prep::{
    ensure_intl_system_for_headers, resolve_upstream_url, sync_pacer_from_settings,
    KernelUpstreamConfig, PreparedRequest, ProbeGuard, BLANK_REFUSAL_MAX_CHARS,
    BLANK_REFUSAL_MAX_RETRIES,
};
use crate::upstream_retry::{handle_stream_failure, AttemptState, RetryAction, UpstreamContext};
use axum::body::Body;
use axum::http::header::HeaderMap;
use bytes::Bytes;
use futures_util::stream;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use wb2a_protocol::chat::{
    abnormal_finish_error_json, extract_sse_error_frame, is_blank_refusal,
    is_error_finish_reason, merge_usage_object, normalize_finish_reason, openai_error_body,
    resolve_tool_slot_key, sse_error_event,
};
use wb2a_protocol::sse::{
    encode_sse_chunk, reasoning_text, sanitize_delta_obj, ReasoningCoalescer, SseLineBuffer,
};

const TOOL_ARGS_OBS_MAX_BYTES: usize = 512 * 1024;

#[derive(Default)]
struct ToolSlotObs {
    id: Option<String>,
    args: String,
    skipped: bool,
}

#[derive(Default)]
struct ToolCallArgsObserver {
    slots: BTreeMap<usize, ToolSlotObs>,
}

impl ToolCallArgsObserver {
    fn observe(&mut self, tc: &Value) {
        let Some(args) = tc.pointer("/function/arguments").and_then(Value::as_str) else {
            return;
        };
        if args.is_empty() {
            return;
        }
        let key = resolve_tool_slot_key(&self.slots, |s| s.id.as_deref(), tc);
        let slot = self.slots.entry(key).or_default();
        if slot.id.is_none() {
            slot.id = tc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
        if slot.skipped {
            return;
        }
        if slot.args.len().saturating_add(args.len()) > TOOL_ARGS_OBS_MAX_BYTES {
            slot.args.clear();
            slot.skipped = true;
            return;
        }
        slot.args.push_str(args);
    }

    fn find_truncated_slot(&self) -> Option<usize> {
        for (&key, slot) in &self.slots {
            if slot.skipped {
                continue;
            }
            let trimmed = slot.args.trim();
            if trimmed.is_empty() {
                continue;
            }
            if serde_json::from_str::<Value>(trimmed).is_err() {
                return Some(key);
            }
        }
        None
    }
}
use wb2a_protocol::usage::{has_usage_payload, usage_cache_counts, usage_int, usage_requested};

const ABNORMAL_FINISH_DRAIN_FRAMES: u8 = 4;

pub struct StreamStart {
    pub headers: HeaderMap,
    pub body: Body,
}

pub(crate) fn receiver_to_body(rx: mpsc::Receiver<Result<Bytes, Infallible>>) -> Body {
    let st = stream::unfold(rx, |mut receiver| async move {
        receiver.recv().await.map(|item| (item, receiver))
    });
    Body::from_stream(st)
}

pub(crate) struct UsageRecordGuard {
    storage: Arc<StorageService>,
    snap_ctx: SnapshotContext,
    recorded: bool,
    pub(crate) model: String,
    pub(crate) requested_model: String,
    pub(crate) fallback_reason: Option<String>,
    pub(crate) t0: f64,
    pub(crate) ttft_ms: Option<i64>,
    pub(crate) usage_map: Map<String, Value>,
    pub(crate) retry_count: u32,
    pub(crate) retry_reason: Option<String>,
    pub(crate) terminal_error: Option<String>,
    pub(crate) saw_done: bool,
    pub(crate) finish_reason: Option<String>,
    use_disconnect_logic: bool,
}

impl UsageRecordGuard {
    pub(crate) fn new(
        storage: Arc<StorageService>,
        snap_ctx: SnapshotContext,
        model: String,
        requested_model: String,
        t0: f64,
        use_disconnect_logic: bool,
    ) -> Self {
        Self {
            storage,
            snap_ctx,
            recorded: false,
            model,
            requested_model,
            fallback_reason: None,
            t0,
            ttft_ms: None,
            usage_map: Map::new(),
            retry_count: 0,
            retry_reason: None,
            terminal_error: None,
            saw_done: false,
            finish_reason: None,
            use_disconnect_logic,
        }
    }

    pub(crate) fn sync_meta(&mut self, st: &AttemptState) {
        self.model = st.actual_model.clone();
        self.fallback_reason = st.fallback_reason.clone();
    }

    pub(crate) fn record_now(&mut self, ok: bool, error: Option<String>, snapshot_resp: Option<String>) {
        if self.recorded {
            return;
        }
        self.recorded = true;
        let usage_val = Value::Object(self.usage_map.clone());
        let (cr, cw) = usage_cache_counts(Some(&usage_val));
        self.storage.record_usage(
            UsageWriteParams {
                model: self.model.clone(),
                ok,
                started_at_secs: self.t0,
                input_tokens: self
                    .usage_map
                    .get("prompt_tokens")
                    .and_then(|v| usage_int(Some(v)))
                    .map(|n| n.max(0) as u64),
                output_tokens: self
                    .usage_map
                    .get("completion_tokens")
                    .and_then(|v| usage_int(Some(v)))
                    .map(|n| n.max(0) as u64),
                ttft_ms: self.ttft_ms,
                error,
                retry_count: self.retry_count,
                retry_reason: self.retry_reason.clone(),
                requested_model: Some(self.requested_model.clone()),
                fallback_reason: self.fallback_reason.clone(),
                cache_read_tokens: cr.map(|n| n.max(0) as u64),
                cache_write_tokens: cw.map(|n| n.max(0) as u64),
                snapshot_resp,
            },
            Some(&self.snap_ctx),
        );
    }
}

impl Drop for UsageRecordGuard {
    fn drop(&mut self) {
        if self.recorded {
            return;
        }
        if self.use_disconnect_logic {
            let done_clean =
                self.terminal_error.is_none() && (self.saw_done || self.finish_reason.is_some());
            let err = if done_clean {
                None
            } else {
                self.terminal_error
                    .clone()
                    .or_else(|| Some("client disconnected".to_owned()))
            };
            self.record_now(done_clean, err, None);
        } else {
            let err = self
                .terminal_error
                .clone()
                .or_else(|| Some("stream ended unexpectedly".to_owned()));
            self.record_now(false, err, None);
        }
    }
}

#[derive(Default)]
struct AttemptObs {
    line_buf: SseLineBuffer,
    evt_buf: Vec<u8>,
    pending_events: VecDeque<Vec<u8>>,
    attempt_content: Vec<String>,
    tool_names: Vec<String>,
    attempt_saw_progress: bool,
    saw_filter: bool,
    total_events: usize,
    saw_done: bool,
    saw_tool_calls: bool,
    dsml_converted: bool,
    dsml_tc_idx: usize,
    dsml_disabled: bool,
    tool_args_obs: ToolCallArgsObserver,
    inband_err_raw: Option<String>,
    abnormal_finish_raw: Option<String>,
    abnormal_drain_left: u8,
    abnormal_drain_done: bool,
}

impl AttemptObs {
    fn reset(&mut self, guard: &mut UsageRecordGuard) {
        *self = Self::default();
        guard.ttft_ms = None;
        guard.usage_map.clear();
        guard.saw_done = false;
        guard.finish_reason = None;
    }

    fn drain_complete(&self) -> bool {
        self.inband_err_raw.is_some() || self.abnormal_drain_done
    }

    fn finalize_abnormal(&mut self) {
        if self.abnormal_finish_raw.is_some() {
            self.abnormal_drain_done = true;
            if self.inband_err_raw.is_none() {
                self.inband_err_raw = self.abnormal_finish_raw.take();
            }
        }
    }

    fn drain_abnormal_event(&mut self, evt: &[u8], guard: &mut UsageRecordGuard) {
        for ln in evt.split(|&b| b == b'\n') {
            if ln.is_empty() {
                continue;
            }
            let start = ln.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(ln.len());
            let s = &ln[start..];
            if !s.starts_with(b"data:") {
                continue;
            }
            let raw_p = &s[5..];
            let ps = raw_p.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(raw_p.len());
            let pe = raw_p.iter().rposition(|b| !b.is_ascii_whitespace()).map_or(ps, |i| i + 1);
            let payload = &raw_p[ps..pe];
            if payload.is_empty() || payload.eq_ignore_ascii_case(b"[DONE]") {
                self.finalize_abnormal();
                return;
            }
            if let Ok(obj) = serde_json::from_slice::<Value>(payload) {
                if let Some(u) = obj.get("usage").and_then(Value::as_object) {
                    merge_usage_object(&mut guard.usage_map, u);
                }
            }
        }
        self.abnormal_drain_left = self.abnormal_drain_left.saturating_sub(1);
        if self.abnormal_drain_left == 0 {
            self.finalize_abnormal();
        }
    }

    fn progress_reached(&self, finish_reason: Option<&str>, usage: &Map<String, Value>) -> bool {
        if self.attempt_saw_progress || !self.tool_names.is_empty() {
            return true;
        }
        let fr_val = finish_reason.map(|s| Value::String(s.to_owned()));
        let fr = normalize_finish_reason(fr_val.as_ref());
        if !fr.is_empty() && fr != "content_filter" && !is_error_finish_reason(fr_val.as_ref()) {
            return true;
        }
        if usage.values().any(|v| usage_int(Some(v)).is_some_and(|n| n > 0)) {
            return true;
        }
        self.attempt_content.iter().map(|s| s.chars().count()).sum::<usize>() > BLANK_REFUSAL_MAX_CHARS
    }

    fn pending_refusal_view(&self, finish_reason: Option<&str>, usage: &Map<String, Value>) -> Value {
        let content_joined = self.attempt_content.concat();
        let tcs: Option<Vec<Value>> = if self.tool_names.is_empty() {
            None
        } else {
            Some(self.tool_names.iter().map(|n| json!({ "function": { "name": n } })).collect())
        };
        json!({
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": if content_joined.is_empty() { Value::Null } else { Value::String(content_joined) },
                    "tool_calls": tcs,
                },
                "finish_reason": finish_reason,
            }],
            "usage": Value::Object(usage.clone()),
        })
    }

    fn feed_and_coalesce(
        &mut self,
        chunk: &[u8],
        flush: bool,
        cfg: &KernelUpstreamConfig,
        coal: &ReasoningCoalescer,
        dsml: &mut wb2a_protocol::dsml::DsmlRepair,
        guard: &mut UsageRecordGuard,
    ) -> Vec<Vec<u8>> {
        for line in self.line_buf.feed(chunk) {
            self.evt_buf.extend_from_slice(&line);
            self.evt_buf.push(b'\n');
        }
        if flush {
            for line in self.line_buf.flush() {
                self.evt_buf.extend_from_slice(&line);
                self.evt_buf.push(b'\n');
            }
        }

        let mut events = Vec::new();
        while let Some(pos) = self.evt_buf.windows(2).position(|w| w == b"\n\n") {
            let evt = self.evt_buf[..pos].to_vec();
            self.evt_buf.drain(..pos + 2);
            events.push(evt);
        }
        if flush && self.evt_buf.iter().any(|b| !b.is_ascii_whitespace()) {
            let lines_rem: Vec<Vec<u8>> = self
                .evt_buf
                .split(|&b| b == b'\n')
                .filter(|ln| ln.iter().any(|b| !b.is_ascii_whitespace()))
                .map(|ln| ln.to_vec())
                .collect();
            let has_ctrl = lines_rem.iter().any(|ln| {
                let idx = ln.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(ln.len());
                let s = &ln[idx..];
                s.starts_with(b"event:") || s.starts_with(b"id:") || s.starts_with(b"retry:")
            });
            if has_ctrl {
                let mut trimmed = self.evt_buf.as_slice();
                while trimmed.starts_with(b"\n") {
                    trimmed = &trimmed[1..];
                }
                while trimmed.ends_with(b"\n") {
                    trimmed = &trimmed[..trimmed.len() - 1];
                }
                events.push(trimmed.to_vec());
            } else {
                events.extend(lines_rem);
            }
            self.evt_buf.clear();
        }

        let mut out = Vec::new();
        for evt in events {
            if self.abnormal_finish_raw.is_some() {
                self.drain_abnormal_event(&evt, guard);
                if self.drain_complete() {
                    break;
                }
                continue;
            }
            if evt.starts_with(b":") {
                let mut e = evt;
                e.extend_from_slice(b"\n\n");
                out.push(e);
                continue;
            }
            let mut cleaned_lines: Vec<Vec<u8>> = Vec::new();
            let mut any_changed = false;
            let mut drop_evt = false;

            for ln in evt.split(|&b| b == b'\n') {
                if ln.is_empty() {
                    continue;
                }
                let start = ln.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(ln.len());
                let s = &ln[start..];
                if !s.starts_with(b"data:") {
                    cleaned_lines.push(ln.to_vec());
                    continue;
                }
                let raw_p = &s[5..];
                let ps = raw_p.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(raw_p.len());
                let pe = raw_p.iter().rposition(|b| !b.is_ascii_whitespace()).map_or(ps, |i| i + 1);
                let payload = &raw_p[ps..pe];
                if payload.is_empty() || payload.eq_ignore_ascii_case(b"[DONE]") {
                    self.saw_done = true;
                    guard.saw_done = true;
                    cleaned_lines.push(b"data: [DONE]".to_vec());
                    continue;
                }
                let Ok(obj) = serde_json::from_slice::<Value>(payload) else {
                    cleaned_lines.push(ln.to_vec());
                    continue;
                };
                if let Some(err_raw) = extract_sse_error_frame(&obj) {
                    if self.inband_err_raw.is_none() {
                        self.inband_err_raw = Some(err_raw);
                    }
                    any_changed = true;
                    drop_evt = true;
                    break;
                }
                if let Some(u) = obj.get("usage").and_then(Value::as_object) {
                    merge_usage_object(&mut guard.usage_map, u);
                }
                if let Some(choices) = obj.get("choices").and_then(Value::as_array) {
                    if let Some(abn) = choices
                        .iter()
                        .find(|c| is_error_finish_reason(c.get("finish_reason")))
                    {
                        let fr = abn
                            .get("finish_reason")
                            .and_then(Value::as_str)
                            .unwrap_or("error");
                        self.abnormal_finish_raw = Some(abnormal_finish_error_json(fr));
                        self.abnormal_drain_left = ABNORMAL_FINISH_DRAIN_FRAMES;
                        guard.finish_reason = None;
                        drop_evt = true;
                        break;
                    }
                    for ch in choices {
                        if let Some(fr) = ch.get("finish_reason").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            guard.finish_reason = Some(fr.to_owned());
                            if normalize_finish_reason(Some(&Value::String(fr.to_owned()))) == "content_filter" {
                                self.saw_filter = true;
                            }
                        }
                        let Some(delta) = ch.get("delta").and_then(Value::as_object) else {
                            continue;
                        };
                        if let Some(content) = delta.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            if guard.ttft_ms.is_none() && guard.t0 > 0.0 {
                                guard.ttft_ms = Some(((now_epoch_secs_f64() - guard.t0) * 1000.0) as i64);
                            }
                            self.attempt_content.push(content.to_owned());
                        }
                        if reasoning_text(&obj).is_some() {
                            self.attempt_saw_progress = true;
                        }
                        if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                            if !tcs.is_empty() {
                                self.saw_tool_calls = true;
                                self.attempt_saw_progress = true;
                            }
                            for tc in tcs {
                                if let Some(nm) = tc.pointer("/function/name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                    self.tool_names.push(nm.to_owned());
                                }
                                self.tool_args_obs.observe(tc);
                            }
                        }
                        if !self.attempt_saw_progress
                            && self.progress_reached(guard.finish_reason.as_deref(), &guard.usage_map)
                        {
                            self.attempt_saw_progress = true;
                        }
                    }
                    if drop_evt {
                        break;
                    }
                }

                let mut cur_changed = false;
                let mut cur_obj = obj;
                if cfg.repair_stream_tools && !self.dsml_disabled {
                    let mut flush_prefix: Option<String> = None;
                    let mut dsml_hit_real_tc = false;
                    if let Some(choices) = cur_obj.get_mut("choices").and_then(Value::as_array_mut) {
                        for ch in choices.iter_mut() {
                            if let Some(delta) = ch.get_mut("delta").and_then(Value::as_object_mut) {
                                if delta
                                    .get("tool_calls")
                                    .and_then(Value::as_array)
                                    .is_some_and(|a| !a.is_empty())
                                {
                                    let tail = dsml.flush();
                                    if !tail.is_empty() {
                                        flush_prefix = Some(tail);
                                    }
                                    dsml_hit_real_tc = true;
                                    break;
                                }
                                if let Some(s) = delta.get("content").and_then(Value::as_str).map(ToOwned::to_owned) {
                                    let (plain, calls) = dsml.feed(&s);
                                    if !calls.is_empty() {
                                        if plain.is_empty() {
                                            delta.remove("content");
                                        } else {
                                            delta.insert("content".into(), Value::String(plain));
                                        }
                                        let tc_arr: Vec<Value> = calls
                                            .into_iter()
                                            .map(|c| {
                                                let idx = self.dsml_tc_idx;
                                                self.dsml_tc_idx += 1;
                                                self.tool_names.push(c.name.clone());
                                                json!({
                                                    "index": idx,
                                                    "id": format!("call_dsml_{idx}"),
                                                    "type": "function",
                                                    "function": {
                                                        "name": c.name,
                                                        "arguments": c.arguments,
                                                    }
                                                })
                                            })
                                            .collect();
                                        delta.insert("tool_calls".into(), Value::Array(tc_arr));
                                        self.dsml_converted = true;
                                        self.saw_tool_calls = true;
                                        self.attempt_saw_progress = true;
                                        cur_changed = true;
                                    } else if plain != s {
                                        if plain.is_empty() {
                                            delta.remove("content");
                                        } else {
                                            delta.insert("content".into(), Value::String(plain));
                                        }
                                        cur_changed = true;
                                    }
                                }
                            }
                            if self.dsml_converted
                                && ch.get("finish_reason").and_then(Value::as_str) == Some("stop")
                            {
                                if let Some(m) = ch.as_object_mut() {
                                    m.insert("finish_reason".into(), Value::String("tool_calls".to_owned()));
                                }
                                guard.finish_reason = Some("tool_calls".to_owned());
                                cur_changed = true;
                            }
                        }
                    }
                    if let Some(tail) = flush_prefix {
                        let synth = encode_sse_chunk(&json!({
                            "choices": [{ "index": 0, "delta": { "content": tail } }]
                        }));
                        out.push(synth);
                    }
                    if dsml_hit_real_tc {
                        self.dsml_disabled = true;
                    }
                }
                if cfg.strip_empty_delta {
                    let (ch, new_obj) = sanitize_delta_obj(&cur_obj);
                    cur_changed = cur_changed || ch;
                    cur_obj = new_obj;
                } else if cur_obj.get("usage").and_then(Value::as_object).is_some_and(|u| !u.is_empty())
                    && cur_obj.get("choices").and_then(Value::as_array).is_some_and(Vec::is_empty)
                {
                    if let Some(m) = cur_obj.as_object_mut() {
                        m.insert("choices".into(), json!([{ "index": 0, "delta": {} }]));
                        cur_changed = true;
                    }
                }

                if cur_changed {
                    any_changed = true;
                    if let Ok(s) = serde_json::to_string(&cur_obj) {
                        cleaned_lines.push([b"data: ".as_slice(), s.as_bytes()].concat());
                    }
                } else {
                    cleaned_lines.push(ln.to_vec());
                }
            }

            if drop_evt || (self.inband_err_raw.is_some() && cleaned_lines.is_empty()) {
                if self.inband_err_raw.is_some() {
                    break;
                }
                continue;
            }
            let cleaned_evt = if any_changed {
                let mut joined = cleaned_lines.join(b"\n".as_slice());
                joined.extend_from_slice(b"\n\n");
                joined
            } else {
                let mut e = evt;
                e.extend_from_slice(b"\n\n");
                e
            };
            if cfg.coalesce_reasoning {
                out.extend(coal.feed(&cleaned_evt));
            } else {
                out.push(cleaned_evt);
            }
            if self.inband_err_raw.is_some() {
                break;
            }
        }
        if flush && self.abnormal_finish_raw.is_some() {
            self.finalize_abnormal();
        }
        if flush && !self.dsml_disabled && cfg.repair_stream_tools {
            let tail = dsml.flush();
            if !tail.is_empty() {
                let synth = encode_sse_chunk(&json!({
                    "choices": [{ "index": 0, "delta": { "content": tail } }]
                }));
                let done_pos = out.iter().rposition(|b| b.windows(12).any(|w| w == b"data: [DONE]"));
                if let Some(pos) = done_pos {
                    out.insert(pos, synth);
                } else {
                    out.push(synth);
                }
            }
        }
        out
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn spawn_stream_upstream(
    ctx: Arc<UpstreamContext>,
    prep: PreparedRequest,
    initial_uid: String,
    initial_headers: HeaderMap,
    probe_acquired: bool,
    region_scope: ModelRegionScope,
    snap_ctx: SnapshotContext,
    rid: String,
    t0: f64,
    include_cache_headers: bool,
    transform: StreamTransform,
) -> StreamStart {
    let (header_tx, header_rx) = oneshot::channel();
    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    let wait_uid = initial_uid.clone();

    tokio::spawn(async move {
        let mut sink = StreamSink::new(
            header_tx,
            chunk_tx,
            initial_uid.clone(),
            include_cache_headers,
            transform,
        );
        let probe_guard = ProbeGuard::new(
            Arc::clone(ctx.rotator.store()),
            prep.model_name.clone(),
            &initial_uid,
            probe_acquired,
        );
        sync_pacer_from_settings(&ctx.pacer, &ctx.storage);
        let permit_opt = tokio::select! {
            _ = sink.closed() => None,
            p = ctx.pacer.acquire(Some(&prep.model_name)) => Some(p),
        };
        let Some(mut permit) = permit_opt else {
            return;
        };

        let ok = drive_passthrough_stream(
            &ctx,
            prep,
            initial_uid,
            initial_headers,
            region_scope,
            snap_ctx,
            rid,
            t0,
            &mut sink,
        )
        .await;
        if !sink.is_closed() {
            sink.finish().await;
            if ok {
                permit.mark_success();
            }
        }
        drop(probe_guard);
    });

    let headers = match header_rx.await {
        Ok(h) => h,
        Err(_) => build_sse_response_headers(&wait_uid, include_cache_headers),
    };
    StreamStart {
        headers,
        body: receiver_to_body(chunk_rx),
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_passthrough_stream(
    ctx: &UpstreamContext,
    prep: PreparedRequest,
    initial_uid: String,
    initial_headers: HeaderMap,
    region_scope: ModelRegionScope,
    snap_ctx: SnapshotContext,
    rid: String,
    t0: f64,
    sink: &mut StreamSink,
) -> bool {
    let model_name = prep.model_name;
    let mut st = AttemptState::new(
        initial_uid,
        initial_headers,
        prep.body,
        model_name.clone(),
        region_scope,
    );
    let mut usage_guard = UsageRecordGuard::new(
        Arc::clone(&ctx.storage),
        snap_ctx,
        st.actual_model.clone(),
        model_name.clone(),
        t0,
        true,
    );

    let max_attempts = ctx.rotator.get_retry_budget(&model_name, None) + 1;
    let mut fallback_notified = false;
    let mut blank_retries = 0usize;
    let coal = ReasoningCoalescer {
        enabled: ctx.cfg.coalesce_reasoning,
    };
    let mut obs = AttemptObs::default();
    let mut dsml = wb2a_protocol::dsml::DsmlRepair::new(
        wb2a_protocol::dsml::tool_name_allowlist(&st.body),
        true,
    );
    let mut raw_parts: Vec<u8> = Vec::new();
    let capture_raw = ctx.storage.paths().log_payloads;
    let read_timeout = Duration::from_secs_f64(ctx.cfg.read_timeout_secs.max(1.0));

    for attempt in 0..max_attempts {
        let url = resolve_upstream_url(ctx.cfg.upstream_override.as_deref(), &st.headers);
        ensure_intl_system_for_headers(&mut st.body, &st.headers);
        crate::upstream_prep::ensure_conversation_id_header(&mut st.headers, &st.body);

        let resp_res = tokio::select! {
            _ = sink.closed() => return false,
            r = ctx.http.post(&url).headers(st.headers.clone()).json(&st.body).send() => r,
        };
        let resp = match resp_res {
            Ok(r) => r,
            Err(e) => {
                let err_str = e.to_string();
                match handle_stream_failure(
                    ctx, &mut st, false, !obs.attempt_saw_progress, &err_str, &err_str, attempt, max_attempts, &rid,
                )
                .await
                {
                    RetryAction::RetrySameAccount => {
                        obs.reset(&mut usage_guard);
dsml.reset();
                        continue;
                    }
                    RetryAction::RetryNewAccount(nu) => {
                        sink.set_active_uid(&nu);
                        obs.reset(&mut usage_guard);
dsml.reset();
                        continue;
                    }
                    RetryAction::Terminal { status, usage_error, .. } => {
                        usage_guard.terminal_error = Some(usage_error.clone());
                        usage_guard.record_now(false, Some(usage_error), None);
                        let _ = sink.emit(sse_error_event(err_str.as_bytes(), status)).await;
                        return false;
                    }
                }
            }
        };

        let status = resp.status().as_u16();
        if status != 200 {
            let retry_after_sec = crate::classifier::parse_retry_after_secs(resp.headers());
            let err = resp.bytes().await.unwrap_or_default().to_vec();
            let action = crate::upstream_retry::handle_http_failure_with_retry_after(
                ctx,
                &mut st,
                status,
                err,
                retry_after_sec,
                attempt,
                max_attempts,
                &rid,
                "⚠️ 上游内容安全审核拦截 (11140)，不切号直接返回客户端流式错误帧",
            )
            .await;
            usage_guard.sync_meta(&st);
            match action {
                RetryAction::RetrySameAccount => {
                    obs.reset(&mut usage_guard);
                    dsml.reset();
                    continue;
                }
                RetryAction::RetryNewAccount(nu) => {
                    sink.set_active_uid(&nu);
                    obs.reset(&mut usage_guard);
                    dsml.reset();
                    continue;
                }
                RetryAction::Terminal { status, raw, usage_error, .. } => {
                    usage_guard.terminal_error = Some(usage_error.clone());
                    usage_guard.record_now(false, Some(usage_error), None);
                    let _ = sink.emit(sse_error_event(&raw, status)).await;
                    return false;
                }
            }
        }

        sink.set_active_uid(&st.uid);
        if st.fallback_tried && !fallback_notified {
            fallback_notified = true;
            let comment = format!(
                ": fallback: requested_model={model_name} actual_model={} reason={}\n\n",
                st.actual_model,
                st.fallback_reason.as_deref().unwrap_or("11102 unauthorized")
            );
            if !sink.emit(comment.into_bytes()).await {
                return false;
            }
        }

        let mut stream = resp.bytes_stream();
        let mut transport_err: Option<String> = None;
        loop {
            let item = tokio::select! {
                _ = sink.closed() => return false,
                nxt = tokio::time::timeout(read_timeout, stream.next()) => nxt,
            };
            match item {
                Err(_) => {
                    transport_err = Some("upstream read timeout".to_owned());
                    break;
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => {
                    transport_err = Some(e.to_string());
                    break;
                }
                Ok(Some(Ok(chunk))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    if capture_raw {
                        raw_parts.extend_from_slice(&chunk);
                    }
                    for evt in obs.feed_and_coalesce(&chunk, false, &ctx.cfg, &coal, &mut dsml, &mut usage_guard) {
                        obs.total_events += 1;
                        if !obs.attempt_saw_progress {
                            obs.pending_events.push_back(evt);
                            continue;
                        }
                        while let Some(pend) = obs.pending_events.pop_front() {
                            if !sink.emit(pend).await {
                                return false;
                            }
                        }
                        if !sink.emit(evt).await {
                            return false;
                        }
                    }
                    if obs.drain_complete() {
                        break;
                    }
                }
            }
        }

        if obs.abnormal_finish_raw.is_some() {
            obs.finalize_abnormal();
            transport_err = None;
        }

        if let Some(err_str) = transport_err {
            match handle_stream_failure(
                ctx, &mut st, false, !obs.attempt_saw_progress, &err_str, &err_str, attempt, max_attempts, &rid,
            )
            .await
            {
                RetryAction::RetrySameAccount => {
                    obs.reset(&mut usage_guard);
dsml.reset();
                    continue;
                }
                RetryAction::RetryNewAccount(nu) => {
                    sink.set_active_uid(&nu);
                    obs.reset(&mut usage_guard);
dsml.reset();
                    continue;
                }
                RetryAction::Terminal { status, usage_error, .. } => {
                    usage_guard.terminal_error = Some(usage_error.clone());
                    usage_guard.record_now(false, Some(usage_error), None);
                    let _ = sink.emit(sse_error_event(err_str.as_bytes(), status)).await;
                    return false;
                }
            }
        }

        if !obs.drain_complete() {
            for evt in obs.feed_and_coalesce(&[], true, &ctx.cfg, &coal, &mut dsml, &mut usage_guard) {
                obs.total_events += 1;
                if !obs.attempt_saw_progress {
                    obs.pending_events.push_back(evt);
                    continue;
                }
                while let Some(pend) = obs.pending_events.pop_front() {
                    if !sink.emit(pend).await {
                        return false;
                    }
                }
                if !sink.emit(evt).await {
                    return false;
                }
            }
        }

        if let Some(inband_raw) = obs.inband_err_raw.take() {
            if !obs.attempt_saw_progress {
                obs.pending_events.clear();
                match handle_stream_failure(
                    ctx, &mut st, true, true, &inband_raw, &inband_raw, attempt, max_attempts, &rid,
                )
                .await
                {
                    RetryAction::RetrySameAccount => {
                        obs.reset(&mut usage_guard);
dsml.reset();
                        continue;
                    }
                    RetryAction::RetryNewAccount(nu) => {
                        sink.set_active_uid(&nu);
                        obs.reset(&mut usage_guard);
dsml.reset();
                        continue;
                    }
                    RetryAction::Terminal { is_content_rejected, usage_error, .. } => {
                        if is_content_rejected {
                            usage_guard.terminal_error = Some(usage_error.clone());
                            usage_guard.record_now(false, Some(usage_error), None);
                            let _ = sink.emit(sse_error_event(inband_raw.as_bytes(), 400)).await;
                        } else {
                            let trunc = truncate_text(&inband_raw, 200);
                            usage_guard.terminal_error = Some(trunc.clone());
                            usage_guard.record_now(false, Some(trunc), None);
                            let _ = sink.emit(encode_sse_chunk(&openai_error_body(inband_raw.as_bytes(), 502))).await;
                        }
                        return false;
                    }
                }
            }
            let _ = handle_stream_failure(
                ctx, &mut st, true, false, &inband_raw, &inband_raw, attempt, max_attempts, &rid,
            )
            .await;
            usage_guard.terminal_error = Some(truncate_text(&inband_raw, 200));
            while let Some(pend) = obs.pending_events.pop_front() {
                if !sink.emit(pend).await {
                    return false;
                }
            }
            let _ = sink.emit(encode_sse_chunk(&openai_error_body(inband_raw.as_bytes(), 502))).await;
            break;
        }

        if obs.total_events == 0 {
            if attempt + 1 < max_attempts {
                if let Some((nu, nh)) = ctx
                    .rotator
                    .record_failure_and_failover_with_scope(
                        &st.uid,
                        &model_name,
                        st.region_scope,
                        502,
                        "upstream returned an empty stream",
                        Some(attempt),
                    )
                    .await
                {
                    st.uid = nu;
                    st.headers = nh;
                    sink.set_active_uid(&st.uid);
                }
                obs.reset(&mut usage_guard);
dsml.reset();
                failover_jitter(ctx.cfg.failover_jitter).await;
                continue;
            }
            let msg = "upstream returned an empty stream".to_owned();
            usage_guard.terminal_error = Some(msg.clone());
            usage_guard.record_now(false, Some(msg.clone()), None);
            let _ = sink
                .emit(encode_sse_chunk(&json!({ "error": { "message": msg, "type": "upstream_error" } })))
                .await;
            return false;
        }

        if usage_guard.terminal_error.is_none() && !obs.saw_done && usage_guard.finish_reason.is_none() {
            let msg = "upstream stream interrupted before completion marker".to_owned();
            usage_guard.terminal_error = Some(msg.clone());
            while let Some(pend) = obs.pending_events.pop_front() {
                if !sink.emit(pend).await {
                    return false;
                }
            }
            let _ = sink
                .emit(encode_sse_chunk(&json!({
                    "error": {
                        "message": msg,
                        "type": "upstream_error",
                        "code": "upstream_stream_interrupted"
                    }
                })))
                .await;
            break;
        }

        if !obs.pending_events.is_empty() {
            let view = obs.pending_refusal_view(usage_guard.finish_reason.as_deref(), &usage_guard.usage_map);
            if is_blank_refusal(&view) && blank_retries < BLANK_REFUSAL_MAX_RETRIES && attempt + 1 < max_attempts {
                blank_retries += 1;
                ctx.storage.write_log(
                    LogLevel::Info,
                    &format!(
                        "[{rid}] ⚠️ 上游抽样空拒答 (finish={:?}, tokens=0, 正文仅拒答文案)，同账号重试 ({blank_retries}/{BLANK_REFUSAL_MAX_RETRIES})...",
                        usage_guard.finish_reason
                    ),
                );
                obs.reset(&mut usage_guard);
dsml.reset();
                failover_jitter(ctx.cfg.failover_jitter).await;
                continue;
            }
            while let Some(pend) = obs.pending_events.pop_front() {
                if !sink.emit(pend).await {
                    return false;
                }
            }
        }
        break;
    }

    if usage_guard.terminal_error.is_none() {
        let model_key = st.body.get("model").and_then(Value::as_str).unwrap_or(&model_name);
        ctx.storage.mark_model_available(model_key, &st.uid);
        if !st.uid.is_empty() {
            ctx.rotator
                .store()
                .clear_account_cooldown(&st.uid, &model_name, Some(t0 * 1000.0));
            ctx.rotator.store().clear_unknown_failures(&st.uid);
        }
    }

    if capture_raw && !raw_parts.is_empty() {
        let raw_s = String::from_utf8_lossy(&raw_parts);
        ctx.storage
            .write_payload_log(&format!("[{rid}] ── RESPONSE RAW SSE ──\n{raw_s}"));
    }

    let usage_val = Value::Object(usage_guard.usage_map.clone());
    let mut record_ok = usage_guard.terminal_error.is_none();
    let mut record_err = usage_guard.terminal_error.clone();
    if record_ok && obs.saw_tool_calls && !has_usage_payload(Some(&usage_val)) && usage_requested(&st.body) {
        record_ok = false;
        record_err = Some("tool_calls stream interrupted before usage".to_owned());
    }
    if record_ok {
        if let Some(bad_slot) = obs.tool_args_obs.find_truncated_slot() {
            record_ok = false;
            record_err = Some(format!("truncated tool_calls JSON ({bad_slot})"));
            ctx.storage.write_log(
                LogLevel::Info,
                &format!("[{rid}] ⚠️ 直通流检测到截断的 tool_calls JSON (slot={bad_slot})"),
            );
        }
    }
    usage_guard.record_now(record_ok, record_err, None);
    usage_guard.terminal_error.is_none()
}

#[cfg(test)]
mod tool_args_obs_tests {
    use super::*;

    #[test]
    fn detects_truncated_and_accepts_valid_split_tool_call_json() {
        let mut ok_obs = ToolCallArgsObserver::default();
        ok_obs.observe(&json!({ "index": 0, "id": "call_1", "function": { "arguments": "{\"a\":" } }));
        ok_obs.observe(&json!({ "function": { "arguments": "1}" } }));
        assert_eq!(ok_obs.find_truncated_slot(), None);

        let mut bad_obs = ToolCallArgsObserver::default();
        bad_obs.observe(&json!({ "index": 0, "id": "call_2", "function": { "arguments": "{\"path\":\"foo" } }));
        assert!(bad_obs.find_truncated_slot().is_some());

        let mut huge_obs = ToolCallArgsObserver::default();
        let big = format!("\"{}", "a".repeat(TOOL_ARGS_OBS_MAX_BYTES + 16));
        huge_obs.observe(&json!({ "index": 0, "function": { "arguments": big } }));
        assert_eq!(huge_obs.find_truncated_slot(), None, "超限槽位跳过观测避免误报/OOM");
    }
}

//! Tool-call repair streaming (`_safe_stream_upstream`): collect, validate `tool_calls`, pseudo-stream.

use crate::models::ModelRegionScope;
use crate::rotator::failover_jitter;
use crate::storage::{LogLevel, SnapshotContext};
use crate::stream_sink::{build_sse_response_headers, StreamSink, StreamTransform};
use crate::upstream_collect::{collect_stream, log_finish};
use crate::upstream_prep::{
    ensure_intl_system_for_headers, resolve_upstream_url, snapshot_excerpt, sync_pacer_from_settings,
    PreparedRequest, ProbeGuard, BLANK_REFUSAL_MAX_RETRIES,
};
use crate::upstream_retry::{handle_stream_failure, AttemptState, RetryAction, UpstreamContext};
use crate::upstream_stream::{receiver_to_body, StreamStart, UsageRecordGuard};
use axum::http::header::HeaderMap;
use bytes::Bytes;
use chrono::Utc;
use serde_json::Value;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use wb2a_protocol::chat::{build_pseudo_stream_chunks, is_blank_refusal, sse_error_event, validate_tool_calls};

#[allow(clippy::too_many_arguments)]
pub async fn spawn_safe_stream_upstream(
    ctx: Arc<UpstreamContext>,
    prep: PreparedRequest,
    initial_uid: String,
    initial_headers: HeaderMap,
    probe_acquired: bool,
    region_scope: ModelRegionScope,
    snap_ctx: SnapshotContext,
    rid: String,
    t0: f64,
) -> StreamStart {
    let (header_tx, header_rx) = oneshot::channel();
    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    let wait_uid = initial_uid.clone();

    tokio::spawn(async move {
        let mut sink = StreamSink::new(
            header_tx,
            chunk_tx,
            initial_uid.clone(),
            true,
            StreamTransform::OpenAiPassthrough,
        );
        let model_name = prep.model_name.clone();
        let probe_guard = ProbeGuard::new(
            Arc::clone(ctx.rotator.store()),
            model_name.clone(),
            &initial_uid,
            probe_acquired,
        );

        sync_pacer_from_settings(&ctx.pacer, &ctx.storage);
        let permit_opt = tokio::select! {
            _ = sink.closed() => None,
            p = ctx.pacer.acquire(Some(&model_name)) => Some(p),
        };
        let Some(mut permit) = permit_opt else {
            return;
        };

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
            false,
        );

        let max_attempts = ctx.rotator.get_retry_budget(&model_name, None) + 1;
        let mut blank_retries = 0usize;
        let mut collected_opt: Option<(Value, Option<i64>)> = None;
        let read_timeout = Duration::from_secs_f64(ctx.cfg.read_timeout_secs.max(1.0));

        for attempt in 0..max_attempts {
            let url = resolve_upstream_url(ctx.cfg.upstream_override.as_deref(), &st.headers);
            ensure_intl_system_for_headers(&mut st.body, &st.headers);
            crate::upstream_prep::ensure_conversation_id_header(&mut st.headers, &st.body);

            let resp_res = tokio::select! {
                _ = sink.closed() => return,
                r = ctx.http.post(&url).headers(st.headers.clone()).json(&st.body).send() => r,
            };
            let resp = match resp_res {
                Ok(r) => r,
                Err(e) => {
                    let err_str = e.to_string();
                    match handle_stream_failure(
                        &ctx, &mut st, false, true, &err_str, &err_str, attempt, max_attempts, &rid,
                    )
                    .await
                    {
                        RetryAction::RetrySameAccount => continue,
                        RetryAction::RetryNewAccount(nu) => {
                            sink.set_active_uid(&nu);
                            continue;
                        }
                        RetryAction::Terminal { status, usage_error, .. } => {
                            usage_guard.terminal_error = Some(usage_error.clone());
                            usage_guard.record_now(false, Some(usage_error), None);
                            let _ = sink.emit(sse_error_event(err_str.as_bytes(), status)).await;
                            return;
                        }
                    }
                }
            };

            let status = resp.status().as_u16();
            if status != 200 {
                let retry_after_sec = crate::classifier::parse_retry_after_secs(resp.headers());
                let raw = resp.bytes().await.unwrap_or_default().to_vec();
                let action = crate::upstream_retry::handle_http_failure_with_retry_after(
                    &ctx,
                    &mut st,
                    status,
                    raw,
                    retry_after_sec,
                    attempt,
                    max_attempts,
                    &rid,
                    "⚠️ 上游内容安全审核拦截 (11140)，不切号直接返回客户端流式错误帧",
                )
                .await;
                usage_guard.sync_meta(&st);
                match action {
                    RetryAction::RetrySameAccount => continue,
                    RetryAction::RetryNewAccount(nu) => {
                        sink.set_active_uid(&nu);
                        continue;
                    }
                    RetryAction::Terminal { status, raw, usage_error, .. } => {
                        usage_guard.terminal_error = Some(usage_error.clone());
                        usage_guard.record_now(false, Some(usage_error), None);
                        let _ = sink.emit(sse_error_event(&raw, status)).await;
                        return;
                    }
                }
            }

            sink.set_active_uid(&st.uid);
            match collect_stream(resp, t0, read_timeout).await {
                Ok((mut collected, ttft)) => {
                    if ctx.cfg.repair_stream_tools {
                        let allow = wb2a_protocol::dsml::tool_name_allowlist(&st.body);
                        let repaired = wb2a_protocol::dsml::repair_completion_dsml(&mut collected, &allow, true);
                        if repaired > 0 {
                            ctx.storage.write_log(
                                LogLevel::Info,
                                &format!("[{rid}] 🔧 从聚合流正文中还原 {repaired} 个 DSML 工具调用"),
                            );
                        }
                    }
                    if is_blank_refusal(&collected)
                        && blank_retries < BLANK_REFUSAL_MAX_RETRIES
                        && attempt + 1 < max_attempts
                    {
                        blank_retries += 1;
                        failover_jitter(ctx.cfg.failover_jitter).await;
                        continue;
                    }
                    let tcs = collected.pointer("/choices/0/message/tool_calls");
                    match validate_tool_calls(tcs) {
                        Ok(()) => {
                            collected_opt = Some((collected, ttft));
                            break;
                        }
                        Err(reason) if attempt + 1 >= max_attempts => {
                            usage_guard.retry_reason = Some(reason);
                            collected_opt = Some((collected, ttft));
                            break;
                        }
                        Err(reason) => {
                            usage_guard.retry_count += 1;
                            usage_guard.retry_reason = Some(reason.clone());
                            ctx.storage.write_log(
                                LogLevel::Info,
                                &format!(
                                    "[{rid}] ⚠️ 检测到流式 tool_calls 损坏 ({reason})，自动重试 ({}/{max_attempts})...",
                                    attempt + 1
                                ),
                            );
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                    }
                }
                Err(err) => {
                    let raw_p = err.raw_payload();
                    let disp = err.display_msg();
                    match handle_stream_failure(
                        &ctx,
                        &mut st,
                        err.is_inband(),
                        true,
                        &raw_p,
                        &disp,
                        attempt,
                        max_attempts,
                        &rid,
                    )
                    .await
                    {
                        RetryAction::RetrySameAccount => continue,
                        RetryAction::RetryNewAccount(nu) => {
                            sink.set_active_uid(&nu);
                            continue;
                        }
                        RetryAction::Terminal { status, raw, usage_error, is_content_rejected } => {
                            if let Some(u) = err.usage().and_then(Value::as_object) {
                                wb2a_protocol::chat::merge_usage_object(&mut usage_guard.usage_map, u);
                            }
                            usage_guard.terminal_error = Some(usage_error.clone());
                            usage_guard.record_now(false, Some(usage_error.clone()), None);
                            let err_ev = if is_content_rejected {
                                sse_error_event(&raw, 400)
                            } else {
                                sse_error_event(usage_error.as_bytes(), status)
                            };
                            let _ = sink.emit(err_ev).await;
                            return;
                        }
                    }
                }
            }
        }

        let Some((collected, ttft)) = collected_opt else {
            let msg = "tool_calls aggregate failed".to_owned();
            usage_guard.terminal_error = Some(msg.clone());
            usage_guard.record_now(false, Some(msg), None);
            let _ = sink
                .emit(sse_error_event(
                    br#"{"error":{"message":"tool_calls aggregate failed","type":"upstream_error"}}"#,
                    502,
                ))
                .await;
            return;
        };

        if st.fallback_tried {
            let comment = format!(
                ": fallback: requested_model={model_name} actual_model={} reason={}\n\n",
                st.actual_model,
                st.fallback_reason.as_deref().unwrap_or("11102 unauthorized")
            );
            if !sink.emit(comment.into_bytes()).await {
                return;
            }
        }

        let model_key = st.body.get("model").and_then(Value::as_str).unwrap_or(&model_name);
        ctx.storage.mark_model_available(model_key, &st.uid);
        if !st.uid.is_empty() {
            ctx.rotator
                .store()
                .clear_account_cooldown(&st.uid, &model_name, Some(t0 * 1000.0));
            ctx.rotator.store().clear_unknown_failures(&st.uid);
        }

        for chunk in build_pseudo_stream_chunks(&collected, &model_name, Utc::now().timestamp()) {
            if !sink.emit(chunk).await {
                return;
            }
        }
        sink.finish().await;
        permit.mark_success();

        log_finish(
            &ctx.storage,
            &model_name,
            t0,
            &collected,
            &rid,
            Some(&st.actual_model),
            st.fallback_reason.as_deref(),
        );
        if let Some(u) = collected.get("usage").and_then(Value::as_object) {
            usage_guard.usage_map = u.clone();
        }
        usage_guard.ttft_ms = ttft;
        usage_guard.record_now(true, None, snapshot_excerpt(&collected));
        drop(probe_guard);
    });

    let headers = match header_rx.await {
        Ok(h) => h,
        Err(_) => build_sse_response_headers(&wait_uid, true),
    };
    StreamStart {
        headers,
        body: receiver_to_body(chunk_rx),
    }
}

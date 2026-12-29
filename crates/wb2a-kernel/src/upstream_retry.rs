//! Shared upstream failure disposition (401 refresh, 11140 content guard, 11102 fallback, failover).

use crate::auth::CredentialManager;
use crate::classifier::{is_content_policy_violation, is_unauthorized_model_error};
use crate::models::ModelRegionScope;
use crate::pacer::RequestPacer;
use crate::rotator::{failover_jitter, record_inband_penalty, AccountRotator};
use crate::storage::{truncate_text, LogLevel, StorageService};
use crate::upstream_prep::{map_model, KernelUpstreamConfig};
use reqwest::header::HeaderMap;
use serde_json::Value;
use std::sync::Arc;
use wb2a_types::models::GPT_FALLBACK_MAP;

#[derive(Clone)]
pub struct UpstreamContext {
    pub http: reqwest::Client,
    pub storage: Arc<StorageService>,
    pub cred: Arc<CredentialManager>,
    pub rotator: Arc<AccountRotator>,
    pub pacer: Arc<RequestPacer>,
    pub cfg: KernelUpstreamConfig,
}

pub struct AttemptState {
    pub uid: String,
    pub headers: HeaderMap,
    pub body: Value,
    pub model_name: String,
    pub actual_model: String,
    pub region_scope: ModelRegionScope,
    pub fallback_tried: bool,
    pub fallback_reason: Option<String>,
    pub auth_refresh_tried: bool,
}

impl AttemptState {
    pub fn new(
        uid: String,
        headers: HeaderMap,
        body: Value,
        model_name: String,
        region_scope: ModelRegionScope,
    ) -> Self {
        let actual_model = body
            .get("model")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| map_model(&model_name));
        Self {
            uid,
            headers,
            body,
            model_name,
            actual_model,
            region_scope,
            fallback_tried: false,
            fallback_reason: None,
            auth_refresh_tried: false,
        }
    }
}

pub enum RetryAction {
    RetrySameAccount,
    RetryNewAccount(String),
    Terminal {
        status: u16,
        raw: Vec<u8>,
        usage_error: String,
        is_content_rejected: bool,
    },
}

pub fn gpt_fallback_target(model: &str) -> Option<&'static str> {
    GPT_FALLBACK_MAP
        .iter()
        .find(|(k, _)| *k == model)
        .map(|(_, v)| *v)
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_http_failure(
    ctx: &UpstreamContext,
    st: &mut AttemptState,
    status: u16,
    raw: Vec<u8>,
    attempt: usize,
    max_attempts: usize,
    rid: &str,
    content_reject_note: &str,
) -> RetryAction {
    let err_str = String::from_utf8_lossy(&raw).into_owned();
    ctx.storage.write_log(
        LogLevel::Info,
        &format!(
            "[{rid}] ✗ HTTP {status} | {} | {}",
            st.model_name,
            truncate_text(&err_str, 200)
        ),
    );
    ctx.storage
        .write_payload_log(&format!("[{rid}] ── ERROR BODY ──\n{err_str}"));

    if status == 401 && !st.auth_refresh_tried && attempt + 1 < max_attempts {
        st.auth_refresh_tried = true;
        if let Some(nh) = ctx.cred.recover_session_on_401(&st.uid, rid).await {
            st.headers = nh;
            return RetryAction::RetrySameAccount;
        }
    }

    if is_content_policy_violation(status, &err_str) {
        ctx.storage
            .write_log(LogLevel::Info, &format!("[{rid}] {content_reject_note}"));
        return RetryAction::Terminal {
            status: 400,
            raw,
            usage_error: "HTTP 400 (11140 content rejected)".to_owned(),
            is_content_rejected: true,
        };
    }

    let nick = ctx.rotator.nickname_for(&st.uid);
    ctx.rotator
        .store()
        .record_rate_limit(&st.model_name, &err_str, Some(&st.uid), Some(status), &nick);

    let curr_body_model = st
        .body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if !st.fallback_tried && is_unauthorized_model_error(status, &err_str) {
        if let Some(fb) = gpt_fallback_target(&curr_body_model) {
            st.fallback_tried = true;
            st.fallback_reason = Some("11102 unauthorized".to_owned());
            st.actual_model = fb.to_owned();
            ctx.storage.mark_model_unavailable(&curr_body_model, &st.uid);
            ctx.rotator.store().record_fallback_event(
                &st.model_name,
                &st.actual_model,
                "11102 unauthorized",
            );
            ctx.storage.write_log(
                LogLevel::Info,
                &format!(
                    "[{rid}] ⚠️ 原请求模型 {} (映射: {curr_body_model}) 上游未授权 (11102)，平滑降级至实际模型 {} 重试 (原因: 11102 unauthorized)",
                    st.model_name, st.actual_model
                ),
            );
            if let Some(obj) = st.body.as_object_mut() {
                obj.insert("model".into(), Value::String(fb.to_owned()));
            }
            return RetryAction::RetrySameAccount;
        } else {
            let target = if curr_body_model.is_empty() {
                st.model_name.as_str()
            } else {
                curr_body_model.as_str()
            };
            ctx.storage.mark_model_unavailable(target, &st.uid);
        }
    }

    if attempt + 1 < max_attempts {
        if let Some((nu, nh)) = ctx
            .rotator
            .record_failure_and_failover_with_scope(
                &st.uid,
                &st.model_name,
                st.region_scope,
                status,
                &err_str,
                Some(attempt),
            )
            .await
        {
            st.uid = nu.clone();
            st.headers = nh;
            failover_jitter(ctx.cfg.failover_jitter).await;
            return RetryAction::RetryNewAccount(nu);
        }
    }

    RetryAction::Terminal {
        status,
        raw,
        usage_error: format!("HTTP {status}"),
        is_content_rejected: false,
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_stream_failure(
    ctx: &UpstreamContext,
    st: &mut AttemptState,
    is_inband: bool,
    allow_failover: bool,
    err_payload: &str,
    err_display: &str,
    attempt: usize,
    max_attempts: usize,
    rid: &str,
) -> RetryAction {
    if is_inband && is_content_policy_violation(200, err_payload) {
        ctx.storage.write_log(
            LogLevel::Info,
            &format!("[{rid}] ⚠️ 上游带内内容安全审核拦截 (11140)，不切号直接返回客户端"),
        );
        return RetryAction::Terminal {
            status: 400,
            raw: err_payload.as_bytes().to_vec(),
            usage_error: "HTTP 400 (11140 content rejected)".to_owned(),
            is_content_rejected: true,
        };
    }

    let err_status = if is_inband { 200 } else { 502 };
    let failover_attempted = allow_failover && (attempt + 1 < max_attempts);
    if failover_attempted {
        if let Some((nu, nh)) = ctx
            .rotator
            .record_failure_and_failover_with_scope(
                &st.uid,
                &st.model_name,
                st.region_scope,
                err_status,
                err_payload,
                Some(attempt),
            )
            .await
        {
            st.uid = nu.clone();
            st.headers = nh;
            failover_jitter(ctx.cfg.failover_jitter).await;
            return RetryAction::RetryNewAccount(nu);
        }
    }

    if is_inband {
        record_inband_penalty(
            ctx.rotator.store(),
            Some(&ctx.rotator),
            &st.uid,
            &st.model_name,
            err_payload,
            failover_attempted,
        );
    }

    ctx.storage.write_log(
        LogLevel::Info,
        &format!("[{rid}] ✗ 网络错误 | {} | {err_display}", st.model_name),
    );
    RetryAction::Terminal {
        status: 502,
        raw: err_payload.as_bytes().to_vec(),
        usage_error: format!("upstream error: {err_display}"),
        is_content_rejected: false,
    }
}

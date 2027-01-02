//! Shared upstream failure disposition (401 refresh, 11140 content guard, 11102 fallback, failover).

use crate::auth::CredentialManager;
use crate::classifier::{
    is_account_fault_signal, is_content_policy_violation, is_credit_exhausted_signal,
    is_gateway_auth_html, is_rate_limit_signal, is_unauthorized_model_error, is_waf_block,
};
use crate::models::ModelRegionScope;
use crate::pacer::RequestPacer;
use crate::rotator::{failover_jitter, record_inband_penalty, AccountRotator};
use crate::storage::{truncate_text, LogLevel, StorageService};
use crate::upstream_prep::{map_model, KernelUpstreamConfig};
use reqwest::header::HeaderMap;
use serde_json::{json, Value};
use std::sync::Arc;
use wb2a_protocol::chat_errors::authoritative_code;
use wb2a_types::models::GPT_FALLBACK_MAP;

fn header_token_fp(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("authorization")?.to_str().ok()?.trim();
    let tok = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
        .unwrap_or(raw)
        .trim();
    if tok.is_empty() {
        return None;
    }
    Some(wb2a_atrest::sha256_hex8(tok.as_bytes()))
}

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
    pub sent_token_fp: Option<String>,
    pub body: Value,
    pub model_name: String,
    pub actual_model: String,
    pub region_scope: ModelRegionScope,
    pub fallback_tried: bool,
    pub fallback_reason: Option<String>,
    pub auth_refresh_tried: bool,
    pub after_tools_tried: bool,
}

impl AttemptState {
    pub fn new(
        uid: String,
        headers: HeaderMap,
        body: Value,
        model_name: String,
        region_scope: ModelRegionScope,
    ) -> Self {
        let sent_token_fp = header_token_fp(&headers);
        let actual_model = body
            .get("model")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| map_model(&model_name));
        Self {
            uid,
            headers,
            sent_token_fp,
            body,
            model_name,
            actual_model,
            region_scope,
            fallback_tried: false,
            fallback_reason: None,
            auth_refresh_tried: false,
            after_tools_tried: false,
        }
    }

    pub fn update_headers(&mut self, nh: HeaderMap) {
        self.sent_token_fp = header_token_fp(&nh);
        self.headers = nh;
    }

    /// True if the account's live token fingerprint still matches the snapshot sent for this attempt.
    fn matches_live_grant(&self, cred: &CredentialManager) -> bool {
        let Some(ref sent_fp) = self.sent_token_fp else {
            return true;
        };
        let Some(live_fp) = cred.current_token_fp(&self.uid) else {
            return true;
        };
        sent_fp == &live_fp
    }
}

pub fn is_after_tools_refusal(status: u16, err_str: &str) -> bool {
    if !(400..500).contains(&status) {
        return false;
    }
    if let Ok(ref data @ Value::Object(_)) = serde_json::from_str::<Value>(err_str) {
        if authoritative_code(data).as_deref() == Some("11153") {
            return true;
        }
    }
    err_str.to_ascii_lowercase().contains("must end with a user message")
}

/// Insert an empty assistant message between trailing `tool` results and trailing `user` turns
/// to satisfy upstream 11153 ("must end with a user message") without rotating accounts.
pub fn repair_after_tools_payload(body: &mut Value) -> bool {
    let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };
    if msgs.is_empty() {
        return false;
    }
    let role_of = |v: &Value| {
        v.get("role")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default()
    };
    let mut idx = msgs.len();
    while idx > 0 && role_of(&msgs[idx - 1]) == "user" {
        idx -= 1;
    }
    if idx == 0 || idx == msgs.len() || role_of(&msgs[idx - 1]) != "tool" {
        return false;
    }
    msgs.insert(idx, json!({ "role": "assistant", "content": "" }));
    true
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
    handle_http_failure_with_retry_after(
        ctx,
        st,
        status,
        raw,
        None,
        attempt,
        max_attempts,
        rid,
        content_reject_note,
    )
    .await
}

async fn confirm_cn_invalid_token_401(ctx: &UpstreamContext, st: &AttemptState) -> bool {
    let domain = st
        .headers
        .get("x-domain")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if wb2a_types::accounts::is_intl_domain(domain) {
        return true;
    }
    let base = ctx
        .cfg
        .upstream_override
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .unwrap_or(wb2a_types::accounts::UPSTREAM_BASE_CN);
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let url = format!("{base}/v2/plugin/account");
    let Ok(resp) = client.get(&url).headers(st.headers.clone()).send().await else {
        return false;
    };
    if resp.status().as_u16() != 401 {
        return false;
    }
    let www = resp
        .headers()
        .get("www-authenticate")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    www.contains("error=\"invalid_token\"") || www.contains("error=invalid_token")
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_http_failure_with_retry_after(
    ctx: &UpstreamContext,
    st: &mut AttemptState,
    status: u16,
    raw: Vec<u8>,
    retry_after_sec: Option<f64>,
    attempt: usize,
    max_attempts: usize,
    rid: &str,
    content_reject_note: &str,
) -> RetryAction {
    let err_str = String::from_utf8_lossy(&raw).into_owned();
    let is_gw_html = is_gateway_auth_html(status, &err_str);
    let logged_body = if is_gw_html {
        "<HTML gateway auth rejection omitted>".to_owned()
    } else {
        truncate_text(&err_str, 200)
    };
    ctx.storage.write_log(
        LogLevel::Info,
        &format!("[{rid}] ✗ HTTP {status} | {} | {logged_body}", st.model_name),
    );
    if !is_gw_html {
        ctx.storage
            .write_payload_log(&format!("[{rid}] ── ERROR BODY ──\n{err_str}"));
    }

    let same_grant = st.matches_live_grant(&ctx.cred);

    if status == 401 && !st.auth_refresh_tried && attempt + 1 < max_attempts {
        let should_refresh = if is_gw_html {
            confirm_cn_invalid_token_401(ctx, st).await
        } else {
            true
        };
        st.auth_refresh_tried = true;
        if should_refresh {
            if let Some(nh) = ctx.cred.recover_session_on_401(&st.uid, rid).await {
                st.update_headers(nh);
                return RetryAction::RetrySameAccount;
            }
        }
    }

    if is_gw_html {
        let payload = serde_json::to_vec(&json!({
            "error": {
                "message": format!("upstream gateway rejected authorization (HTTP {status} HTML page)"),
                "type": "upstream_auth_rejected",
                "code": "upstream_auth_rejected",
            }
        }))
        .unwrap_or_default();
        return RetryAction::Terminal {
            status: 502,
            raw: payload,
            usage_error: "HTTP 502 (upstream_auth_rejected)".to_owned(),
            is_content_rejected: false,
        };
    }

    if is_waf_block(status, &err_str) {
        if same_grant {
            let hold = ctx.rotator.store().record_waf_block(&st.uid);
            if hold > 0.0 {
                ctx.storage.write_log(
                    LogLevel::Info,
                    &format!("[{rid}] ⚠️ [WAF IP 熔断] 多账号连续命中 403 WAF 拦截，暂停派发 {hold:.0}s"),
                );
                let payload = serde_json::to_vec(&json!({
                    "error": {
                        "message": format!("upstream edge WAF blocked multiple accounts from this IP; dispatch paused for {hold:.0}s"),
                        "type": "api_error",
                        "code": "waf_ip_blocked",
                    }
                }))
                .unwrap_or_default();
                return RetryAction::Terminal {
                    status: 503,
                    raw: payload,
                    usage_error: "HTTP 503 (waf_ip_blocked)".to_owned(),
                    is_content_rejected: false,
                };
            }
        }
        return RetryAction::Terminal {
            status,
            raw,
            usage_error: format!("HTTP {status} (waf_blocked)"),
            is_content_rejected: false,
        };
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

    if !st.after_tools_tried
        && attempt + 1 < max_attempts
        && is_after_tools_refusal(status, &err_str)
        && repair_after_tools_payload(&mut st.body)
    {
        st.after_tools_tried = true;
        ctx.storage.write_log(
            LogLevel::Info,
            &format!("[{rid}] ⚠️ 上游返回 11153（工具结果后须衔接助手回合），同号补空 assistant 消息重试一次"),
        );
        return RetryAction::RetrySameAccount;
    }

    if !same_grant {
        ctx.storage.write_log(
            LogLevel::Info,
            &format!("[{rid}] ℹ️ 发送后账号凭据已更新，跳过旧快照对账号 {} 的错误回写", st.uid),
        );
        return RetryAction::Terminal {
            status,
            raw,
            usage_error: format!("HTTP {status}"),
            is_content_rejected: false,
        };
    }

    let nick = ctx.rotator.nickname_for(&st.uid);
    let is_classified = is_credit_exhausted_signal(Some(status), &err_str)
        || is_account_fault_signal(Some(status), &err_str)
        || is_rate_limit_signal(Some(status), &err_str);
    ctx.rotator.store().record_rate_limit_with_retry_after(
        &st.model_name,
        &err_str,
        Some(&st.uid),
        Some(status),
        &nick,
        retry_after_sec,
    );

    let curr_body_model = st
        .body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let is_unauth_model = is_unauthorized_model_error(status, &err_str);
    if !st.fallback_tried && is_unauth_model {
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

    if !is_classified
        && !is_unauth_model
        && status != 401
        && ctx.rotator.store().note_unknown_failure(&st.uid)
    {
        ctx.storage.write_log(
            LogLevel::Info,
            &format!("[{rid}] ⚠️ 账号 {} 连续未知失败达到阈值，进入临时降权冷却", st.uid),
        );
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
            st.update_headers(nh);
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
    if !is_inband && st.matches_live_grant(&ctx.cred) {
        ctx.rotator.store().note_unknown_failure(&st.uid);
    }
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
            st.update_headers(nh);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_and_repairs_11153_after_tools_payload() {
        assert!(is_after_tools_refusal(
            400,
            r#"{"code":11153,"msg":"bad request"}"#
        ));
        assert!(is_after_tools_refusal(
            400,
            r#"{"error":{"message":"conversation must end with a user message"}}"#
        ));
        assert!(!is_after_tools_refusal(
            500,
            r#"{"code":11153,"msg":"must end with a user message"}"#
        ));
        assert!(!is_after_tools_refusal(
            400,
            r#"{"code":11102,"msg":"unauthorized"}"#
        ));

        let mut body = json!({
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "assistant", "content": "", "tool_calls": [{ "id": "c1" }] },
                { "role": "tool", "tool_call_id": "c1", "content": "ok" },
                { "role": "user", "content": "continue" }
            ]
        });
        assert!(repair_after_tools_payload(&mut body));
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 5);
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[3], json!({ "role": "assistant", "content": "" }));
        assert_eq!(msgs[4]["role"], "user");

        // Idempotent: second repair must return false (already separated by empty assistant).
        assert!(!repair_after_tools_payload(&mut body));

        // Plain user message without preceding tool turn must not be modified.
        let mut normal = json!({ "messages": [{ "role": "user", "content": "hello" }] });
        assert!(!repair_after_tools_payload(&mut normal));
    }

    #[tokio::test]
    async fn gateway_html_waf_hold_and_stale_grant_guard_behave_safely() {
        let dir = std::env::temp_dir().join(format!("wb2a_retry_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("accounts.json"),
            json!({
                "active_uid": "u1",
                "accounts": {
                    "u1": {
                        "auth": { "accessToken": "tok-new", "expiresAt": 9_999_999_999_000i64 },
                        "account": { "uid": "u1", "nickname": "A1" }
                    },
                    "u2": {
                        "auth": { "accessToken": "tok-u2", "expiresAt": 9_999_999_999_000i64 },
                        "account": { "uid": "u2", "nickname": "A2" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let storage = Arc::new(StorageService::new(crate::storage::KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(crate::turing::TuringTokenProvider::with_fetcher(|| {
            Box::pin(async { None })
        }));
        let cred = Arc::new(CredentialManager::new(Arc::clone(&storage), turing, None));
        let store = Arc::new(crate::rotator::RateLimitStore::new());
        let rotator = Arc::new(AccountRotator::new(
            Some(Arc::clone(&cred)),
            Some(Arc::clone(&storage)),
            Arc::clone(&store),
            "failover",
            1,
        ));
        let ctx = UpstreamContext {
            http: reqwest::Client::new(),
            storage,
            cred,
            rotator,
            pacer: Arc::new(RequestPacer::new(4, 0.0, true)),
            cfg: KernelUpstreamConfig::default(),
        };

        // 1. HTML 403 gateway auth rejection returns 502 upstream_auth_rejected without tripping WAF.
        let mut h1 = HeaderMap::new();
        h1.insert("authorization", "Bearer tok-new".parse().unwrap());
        let mut st1 = AttemptState::new("u1".into(), h1, json!({"model": "glm-5"}), "glm-5".into(), ModelRegionScope::Any);
        let act_gw = handle_http_failure_with_retry_after(
            &ctx,
            &mut st1,
            403,
            b"<html><title>403 Forbidden</title><body>openresty</body></html>".to_vec(),
            None,
            0,
            2,
            "rgw",
            "reject",
        )
        .await;
        match act_gw {
            RetryAction::Terminal { status, usage_error, .. } => {
                assert_eq!(status, 502);
                assert!(usage_error.contains("upstream_auth_rejected"));
            }
            _ => panic!("expected terminal 502 for gateway auth HTML"),
        }
        assert_eq!(store.waf_hold_remaining(), 0.0);

        // 2. Stale grant (sent tok-old while live disk holds tok-new) skips error writeback.
        let mut h_stale = HeaderMap::new();
        h_stale.insert("authorization", "Bearer tok-old".parse().unwrap());
        let mut st_stale = AttemptState::new("u1".into(), h_stale, json!({"model": "glm-5"}), "glm-5".into(), ModelRegionScope::Any);
        let _ = handle_http_failure_with_retry_after(
            &ctx,
            &mut st_stale,
            429,
            br#"{"code":6004,"msg":"rate limit"}"#.to_vec(),
            Some(120.0),
            0,
            1,
            "rst",
            "reject",
        )
        .await;
        assert!(!store.is_account_cooldown("u1", "glm-5"));

        // 3. Two distinct UIDs hitting edge WAF 403 trigger 503 waf_ip_blocked hold.
        let mut h1b = HeaderMap::new();
        h1b.insert("authorization", "Bearer tok-new".parse().unwrap());
        let mut st_w1 = AttemptState::new("u1".into(), h1b, json!({"model": "glm-5"}), "glm-5".into(), ModelRegionScope::Any);
        let _ = handle_http_failure_with_retry_after(
            &ctx, &mut st_w1, 403, b"<html><body>edge WAF blocked</body></html>".to_vec(), None, 0, 2, "rw1", "reject",
        ).await;
        assert_eq!(store.waf_hold_remaining(), 0.0);

        let mut h2 = HeaderMap::new();
        h2.insert("authorization", "Bearer tok-u2".parse().unwrap());
        let mut st_w2 = AttemptState::new("u2".into(), h2, json!({"model": "glm-5"}), "glm-5".into(), ModelRegionScope::Any);
        let act_w2 = handle_http_failure_with_retry_after(
            &ctx, &mut st_w2, 403, b"<html><body>edge WAF blocked</body></html>".to_vec(), None, 0, 2, "rw2", "reject",
        ).await;
        match act_w2 {
            RetryAction::Terminal { status, usage_error, .. } => {
                assert_eq!(status, 503);
                assert!(usage_error.contains("waf_ip_blocked"));
            }
            _ => panic!("expected terminal 503 on second WAF UID"),
        }
        assert!(store.waf_hold_remaining() > 0.0);

        // 4. CN HTML 401 secondary confirmation: non-invalid_token skips refresh; invalid_token refreshes.
        use axum::{routing::get, routing::post, Router};
        let refresh_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rh = Arc::clone(&refresh_hits);
        let probe_invalid = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pi = Arc::clone(&probe_invalid);
        let mock = Router::new()
            .route(
                "/v2/plugin/account",
                get(move || {
                    let is_inv = pi.load(std::sync::atomic::Ordering::SeqCst);
                    async move {
                        if is_inv {
                            (
                                axum::http::StatusCode::UNAUTHORIZED,
                                [("www-authenticate", "Bearer error=\"invalid_token\"")],
                                "unauthorized",
                            )
                        } else {
                            (
                                axum::http::StatusCode::OK,
                                [("www-authenticate", "")],
                                "ok",
                            )
                        }
                    }
                }),
            )
            .route(
                "/v2/plugin/auth/token/refresh",
                post(move || {
                    let h = Arc::clone(&rh);
                    async move {
                        h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        axum::Json(json!({
                            "code": 0,
                            "data": { "accessToken": "tok-refreshed", "refreshToken": "rt-new", "expiresIn": 3600 }
                        }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });
        let base = format!("http://{addr}");
        let dir2 = std::env::temp_dir().join(format!("wb2a_cn401_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir2).unwrap();
        std::fs::write(
            dir2.join("accounts.json"),
            json!({
                "active_uid": "u_cn",
                "accounts": {
                    "u_cn": {
                        "auth": { "accessToken": "tok-cn", "refreshToken": "rt-cn", "domain": "www.codebuddy.cn", "expiresAt": 9_999_999_999_000i64 },
                        "account": { "uid": "u_cn" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let st2 = Arc::new(StorageService::new(crate::storage::KernelPaths { app_dir: dir2.clone(), ..Default::default() }));
        let turing2 = Arc::new(crate::turing::TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred2 = Arc::new(CredentialManager::new(Arc::clone(&st2), turing2, None).with_test_overrides(None, Some(base.clone()), None));
        let store2 = Arc::new(crate::rotator::RateLimitStore::new());
        let rot2 = Arc::new(AccountRotator::new(Some(Arc::clone(&cred2)), Some(Arc::clone(&st2)), store2, "failover", 1));
        let ctx2 = UpstreamContext {
            http: reqwest::Client::new(),
            storage: st2,
            cred: cred2,
            rotator: rot2,
            pacer: Arc::new(RequestPacer::new(4, 0.0, true)),
            cfg: KernelUpstreamConfig { upstream_override: Some(base), ..Default::default() },
        };
        let mut hcn = HeaderMap::new();
        hcn.insert("authorization", "Bearer tok-cn".parse().unwrap());
        hcn.insert("x-domain", "www.codebuddy.cn".parse().unwrap());
        let mut st_cn1 = AttemptState::new("u_cn".into(), hcn.clone(), json!({"model": "glm-5"}), "glm-5".into(), ModelRegionScope::CnOnly);
        let a1 = handle_http_failure_with_retry_after(
            &ctx2, &mut st_cn1, 401, b"<html><title>401 Authorization Required</title><body>openresty</body></html>".to_vec(), None, 0, 2, "rcn1", "reject",
        ).await;
        assert!(matches!(a1, RetryAction::Terminal { status: 502, .. }));
        assert_eq!(refresh_hits.load(std::sync::atomic::Ordering::SeqCst), 0, "non-invalid_token probe must not refresh");

        probe_invalid.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut st_cn2 = AttemptState::new("u_cn".into(), hcn, json!({"model": "glm-5"}), "glm-5".into(), ModelRegionScope::CnOnly);
        let a2 = handle_http_failure_with_retry_after(
            &ctx2, &mut st_cn2, 401, b"<html><title>401 Authorization Required</title><body>openresty</body></html>".to_vec(), None, 0, 2, "rcn2", "reject",
        ).await;
        assert!(matches!(a2, RetryAction::RetrySameAccount));
        assert_eq!(refresh_hits.load(std::sync::atomic::Ordering::SeqCst), 1, "invalid_token probe must trigger single refresh");

        let _ = std::fs::remove_dir_all(&dir2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

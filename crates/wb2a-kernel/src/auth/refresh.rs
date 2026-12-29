//! Singleflight OAuth token refresh, 401 recovery, and background refresher task.

use reqwest::header::HeaderMap;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use wb2a_types::accounts::{is_account_session_eligible, upstream_base_for};

use crate::storage::{now_epoch_ms, LogLevel};

const SESSION_HEARTBEAT_PATH: &str = "/v2/plugin/auth/sessions/heartbeat";
const HEARTBEAT_MIN_SECS: i64 = 10;
const HEARTBEAT_MAX_SECS: i64 = 3600;
const HEARTBEAT_DEFAULT_SECS: i64 = 3600;
const HEARTBEAT_FAIL_BACKOFF_SECS: i64 = 300;
const HEARTBEAT_TIMEOUT_SECS: u64 = 15;

pub(crate) fn clamp_heartbeat_interval_secs(raw: Option<i64>) -> i64 {
    raw.map(|v| v.clamp(HEARTBEAT_MIN_SECS, HEARTBEAT_MAX_SECS))
        .unwrap_or(HEARTBEAT_DEFAULT_SECS)
}

use super::accounts::{CredentialManager, RefreshError};
use super::helpers::{
    auth_is_expired, auth_still_valid_now, build_refresh_headers, format_www_authenticate_suffix,
    is_definitive_refresh_dead, is_refresh_failure_fatal, refresh_dead_kind,
    refresh_failure_detail, session_has_encrypted_envelope, session_token_fp,
    validate_refresh_response,
};

impl CredentialManager {
    async fn execute_refresh(&self, target_uid: &str, sess: &Value) -> Result<(), RefreshError> {
        let auth = sess.get("auth").cloned().unwrap_or_else(|| Value::Object(Map::new()));
        let account = sess.get("account").cloned().unwrap_or_else(|| Value::Object(Map::new()));
        let rt = auth.get("refreshToken").and_then(Value::as_str).unwrap_or("").to_owned();
        if rt.is_empty() {
            return Err(RefreshError {
                msg: "缺少 refreshToken".into(),
                fatal: true,
            });
        }
        let intl_enabled = self
            .storage
            .load_app_settings(false)
            .get("device_token_intl")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let dev_tok = if super::helpers::should_send_device_token(&auth, intl_enabled) {
            self.turing.get_token_for(super::helpers::sdk_variant_for(&auth)).await
        } else {
            None
        };
        let headers = build_refresh_headers(
            &auth,
            &account,
            &rt,
            self.ua_override.as_deref(),
            dev_tok.as_deref(),
        );
        let base = self
            .refresh_base_override
            .as_deref()
            .unwrap_or_else(|| upstream_base_for(&auth));
        let url = format!("{base}/v2/plugin/auth/token/refresh");
        let resp = self
            .client
            .post(&url)
            .headers(headers)
            .json(&serde_json::json!({}))
            .send()
            .await
            .map_err(|e| RefreshError {
                msg: format!("刷新 token 网络失败：{e}"),
                fatal: false,
            })?;
        let status = resp.status().as_u16();
        let www_auth_suffix = format_www_authenticate_suffix(resp.headers());
        let raw_text = resp.text().await.unwrap_or_default();
        let data = serde_json::from_str::<Value>(&raw_text).unwrap_or(Value::String(raw_text));
        let new_data_obj = match validate_refresh_response(status, &data) {
            Ok(obj) => obj,
            Err(reason) => {
                let kind = refresh_dead_kind(&data);
                let detail = if (200..300).contains(&status)
                    && data.get("code").and_then(Value::as_i64) == Some(0)
                {
                    format!("HTTP {status}，{reason}{www_auth_suffix}")
                } else {
                    format!("{}{}", refresh_failure_detail(status, &data), www_auth_suffix)
                };
                if is_definitive_refresh_dead(status, &data) {
                    self.set_invalid_reason(target_uid, Some(&detail));
                }
                let fatal = is_refresh_failure_fatal(status, kind);
                return Err(RefreshError {
                    msg: format!("刷新 token 失败（{detail}）"),
                    fatal,
                });
            }
        };

        let mut new_auth = Value::Object(new_data_obj.clone());
        if let Some(obj) = new_auth.as_object_mut() {
            obj.remove("invalidReason");
            if obj.get("domain").is_none_or(Value::is_null) {
                if let Some(d) = auth.get("domain") {
                    obj.insert("domain".into(), d.clone());
                }
            }
            let now_ms = now_epoch_ms();
            obj.insert("lastRefreshTime".into(), Value::from(now_ms));
            if obj.get("expiresAt").is_none_or(Value::is_null) {
                if let Some(ei) = obj.get("expiresIn").and_then(Value::as_i64) {
                    obj.insert("expiresAt".into(), Value::from(now_ms + ei * 1000));
                }
            }
            if obj.get("refreshExpiresAt").is_none_or(Value::is_null) {
                if let Some(rei) = obj.get("refreshExpiresIn").and_then(Value::as_i64) {
                    obj.insert("refreshExpiresAt".into(), Value::from(now_ms + rei * 1000));
                }
            }
        }
        self.save_refreshed_auth(target_uid, &new_auth)
            .map_err(|msg| RefreshError { msg, fatal: false })?;
        let _ = self.read_all_accounts(true);
        Ok(())
    }

    pub async fn get_active_session(&self) -> Result<Value, String> {
        let initial = self.peek_active_session()?;
        let auth = initial.get("auth").cloned().unwrap_or(Value::Null);
        if !auth_is_expired(&auth) {
            return Ok(initial);
        }
        let _guard = self.active_refresh_lock.lock().await;
        let fresh = self.peek_active_session()?;
        let fresh_auth = fresh.get("auth").cloned().unwrap_or(Value::Null);
        if !auth_is_expired(&fresh_auth) {
            return Ok(fresh);
        }
        let uid = fresh
            .get("account")
            .and_then(|a| a.get("uid"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.read_all_accounts(false).0);
        let uid_lock = (!uid.is_empty()).then(|| self.get_uid_lock(&uid));
        let _uid_guard = match uid_lock.as_ref() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        if let Err(err) = self.execute_refresh(&uid, &fresh).await {
            if !err.fatal && auth_still_valid_now(&fresh_auth) {
                self.storage.write_log(
                    LogLevel::Info,
                    &format!("⚠️ 提前刷新失败但旧 token 尚未真实过期，本轮暂沿用旧凭据：{}", err.msg),
                );
                return Ok(fresh);
            }
            return Err(err.msg);
        }
        self.peek_active_session()
    }

    pub async fn get_headers(&self) -> Result<HeaderMap, String> {
        let sess = self.get_active_session().await?;
        let auth = sess.get("auth").cloned().unwrap_or(Value::Null);
        let acct = sess.get("account").cloned().unwrap_or(Value::Null);
        Ok(self.build_headers_for(&auth, &acct).await)
    }

    pub async fn get_headers_for_uid(&self, uid: &str) -> Result<HeaderMap, String> {
        self.get_headers_for_uid_strict(uid).await
    }

    /// 严格按 UID 读取上游请求头（供调度路径、401 恢复与一键签到等按 UID 操作使用）。
    /// 目标 UID 缺失/为空/未匹配/解密失败时严格 fail-closed，绝不静默回退到 active_uid 或其他账号。
    pub async fn get_headers_for_uid_strict(&self, uid: &str) -> Result<HeaderMap, String> {
        if uid.trim().is_empty() {
            return Err("获取请求头失败：缺少目标账号 UID".to_owned());
        }
        let (_, accounts) = self.read_all_accounts(false);
        let mut sess = match accounts.get(uid).cloned() {
            Some(s) => s,
            None if accounts.is_empty()
                && self.legacy_info_path.is_some()
                && !self.accounts_file_is_managed() =>
            {
                let legacy = self.peek_active_session()?;
                let legacy_uid = legacy
                    .get("account")
                    .and_then(|a| a.get("uid"))
                    .and_then(Value::as_str)
                    .filter(|u| !u.is_empty())
                    .unwrap_or("default");
                if legacy_uid != uid {
                    return Err(format!("未找到账号 {uid}"));
                }
                legacy
            }
            None => return Err(format!("未找到账号 {uid}")),
        };
        if let Some(reason) = self
            .accounts_cache
            .lock()
            .decrypt_errors
            .get(uid)
            .cloned()
        {
            return Err(format!("账号 {uid} 凭据解密失败：{reason}"));
        }
        if session_has_encrypted_envelope(&sess) {
            return Err(format!("账号 {uid} 凭据解密失败：仍存在未解密的 $wbEncrypted 信封"));
        }
        if !is_account_session_eligible(&sess) {
            return Err(format!("账号 {uid} 已禁用或授权已失效"));
        }
        let mut auth = sess.get("auth").cloned().unwrap_or(Value::Null);
        let expires_at = auth.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
        if expires_at > 0.0 && auth_is_expired(&auth) {
            let _ = self.refresh_session_tokens(uid, &sess, false).await;
            let (_, updated) = self.read_all_accounts(true);
            if let Some(fresh) = updated.get(uid) {
                if let Some(reason) = self
                    .accounts_cache
                    .lock()
                    .decrypt_errors
                    .get(uid)
                    .cloned()
                {
                    return Err(format!("账号 {uid} 凭据解密失败：{reason}"));
                }
                if session_has_encrypted_envelope(fresh) {
                    return Err(format!("账号 {uid} 凭据解密失败：仍存在未解密的 $wbEncrypted 信封"));
                }
                if !is_account_session_eligible(fresh) {
                    return Err(format!("账号 {uid} 已禁用或授权已失效"));
                }
                sess = fresh.clone();
                auth = sess.get("auth").cloned().unwrap_or(Value::Null);
            } else if self.accounts_file_is_managed() {
                return Err(format!("账号 {uid} 在刷新期间已被移除"));
            }
        }
        let acct = sess.get("account").cloned().unwrap_or(Value::Null);
        Ok(self.build_headers_for(&auth, &acct).await)
    }

    async fn refresh_session_tokens(&self, uid: &str, sess: &Value, force: bool) -> Result<(), String> {
        // 统一锁序：active_refresh_lock -> uid_lock，防止活跃账号在代理 401 恢复与一键签到间双刷 RT。
        let _active_guard = self.active_refresh_lock.lock().await;
        let lock = self.get_uid_lock(uid);
        let _guard = lock.lock().await;
        let old_lr = sess
            .get("auth")
            .and_then(|a| a.get("lastRefreshTime"))
            .and_then(Value::as_i64);
        let (_, accounts) = self.read_all_accounts(true);
        let fresh_sess = match accounts.get(uid).cloned() {
            Some(s) => s,
            None if accounts.is_empty()
                && self.legacy_info_path.is_some()
                && !self.accounts_file_is_managed() =>
            {
                sess.clone()
            }
            None => return Err(format!("未找到账号 {uid}")),
        };
        let fresh_auth = fresh_sess.get("auth").cloned().unwrap_or(Value::Null);
        if !auth_is_expired(&fresh_auth) {
            let new_lr = fresh_auth.get("lastRefreshTime").and_then(Value::as_i64);
            if !force || (new_lr.is_some() && new_lr != old_lr) {
                return Ok(());
            }
        }
        self.execute_refresh(uid, &fresh_sess)
            .await
            .map_err(|e| e.msg)
    }

    pub async fn recover_session_on_401(&self, uid: &str, rid: &str) -> Option<HeaderMap> {
        let target_uid = if uid.is_empty() { self.get_active_uid() } else { uid.to_owned() };
        let session = if !target_uid.is_empty() {
            self.list_all_accounts()
                .into_iter()
                .find(|(u, _)| u == &target_uid)
                .map(|(_, s)| s)?
        } else {
            self.peek_active_session().ok()?
        };
        if !target_uid.is_empty() && self.is_account_decrypt_failed(&target_uid) {
            return None;
        }

        let auth = session.get("auth")?;
        if auth.get("refreshToken").and_then(Value::as_str).is_none_or(|s| s.trim().is_empty()) {
            return None;
        }

        let active_uid = self.get_active_uid();
        if !target_uid.is_empty() && !active_uid.is_empty() && target_uid != active_uid {
            if let Err(err) = self.refresh_session_tokens(&target_uid, &session, true).await {
                self.storage.write_log(LogLevel::Info, &format!("[{rid}] ⚠️ 401 刷新失败: {err}"));
                return None;
            }
            let (_, accounts) = self.read_all_accounts(true);
            let fresh = accounts.get(&target_uid)?;
            if fresh.get("auth").and_then(|a| a.get("invalidReason")).is_some() {
                return None;
            }
            return self.get_headers_for_uid_strict(&target_uid).await.ok();
        }

        let old_fp = session_token_fp(&session);
        let old_lr = session
            .get("auth")
            .and_then(|a| a.get("lastRefreshTime"))
            .and_then(Value::as_i64);
        let _guard = self.active_refresh_lock.lock().await;
        // 并发 401 单飞复检：持锁后重读磁盘，若先行者已刷新成功则直接复用新头，
        // 若目标账号已被移除或已被标为永久失效则直接返回 None，绝不回退其他账号。
        let (_, fresh_accounts) = self.read_all_accounts(true);
        let current_sess = if !target_uid.is_empty() {
            match fresh_accounts.get(&target_uid).cloned() {
                Some(s) => s,
                None if fresh_accounts.is_empty()
                    && self.legacy_info_path.is_some()
                    && !self.accounts_file_is_managed() =>
                {
                    let legacy = self.peek_active_session().ok()?;
                    let legacy_uid = legacy
                        .get("account")
                        .and_then(|a| a.get("uid"))
                        .and_then(Value::as_str)
                        .filter(|u| !u.is_empty())
                        .unwrap_or("default");
                    if legacy_uid != target_uid {
                        return None;
                    }
                    legacy
                }
                None => return None,
            }
        } else {
            self.peek_active_session().ok()?
        };
        if let Some(fresh_auth) = current_sess.get("auth") {
            if fresh_auth
                .get("invalidReason")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                return None;
            }
            let new_fp = session_token_fp(&current_sess);
            let new_lr = fresh_auth.get("lastRefreshTime").and_then(Value::as_i64);
            if new_fp != old_fp || (new_lr.is_some() && new_lr != old_lr) {
                return if !target_uid.is_empty() {
                    self.get_headers_for_uid_strict(&target_uid).await.ok()
                } else {
                    self.get_headers().await.ok()
                };
            }
        }
        if let Err(err) = self.execute_refresh(&target_uid, &current_sess).await {
            self.storage.write_log(LogLevel::Info, &format!("[{rid}] ⚠️ 401 刷新失败: {}", err.msg));
            return None;
        }
        if !target_uid.is_empty() {
            self.get_headers_for_uid_strict(&target_uid).await.ok()
        } else {
            self.get_headers().await.ok()
        }
    }

    pub fn has_active_refresh_token(&self) -> bool {
        self.peek_active_session()
            .ok()
            .and_then(|s| {
                s.get("auth")
                    .and_then(|a| a.get("refreshToken"))
                    .and_then(Value::as_str)
                    .map(|rt| !rt.trim().is_empty())
            })
            .unwrap_or(false)
    }

    pub async fn force_refresh_active(&self) -> Result<HeaderMap, String> {
        let _guard = self.active_refresh_lock.lock().await;
        let session = self.peek_active_session()?;
        let uid = session
            .get("account")
            .and_then(|a| a.get("uid"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.read_all_accounts(false).0);
        let has_rt = session
            .get("auth")
            .and_then(|a| a.get("refreshToken"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !has_rt {
            return Err("账号未携带 refreshToken".to_owned());
        }
        self.execute_refresh(&uid, &session)
            .await
            .map_err(|e| e.msg)?;
        let fresh = self.peek_active_session()?;
        let auth = fresh.get("auth").cloned().unwrap_or(Value::Null);
        let acct = fresh.get("account").cloned().unwrap_or(Value::Null);
        Ok(self.build_headers_for(&auth, &acct).await)
    }

    /// 强制刷新指定账号的 token 并返回新的上游请求头（供一键签到等按 UID 操作使用）。
    /// 目标 UID 缺失或未匹配时严格 fail-closed，绝不回退刷新 active_uid 账号
    /// （避免静默刷新错误账号；与 save_refreshed_auth 的 target_uid 不变量一致）。
    pub async fn force_refresh_headers_for_uid(&self, uid: &str) -> Result<HeaderMap, String> {
        if uid.trim().is_empty() {
            return Err("强制刷新失败：缺少目标账号 UID".to_owned());
        }
        let (_, accounts) = self.read_all_accounts(true);
        let session = match accounts.get(uid).cloned() {
            Some(s) => s,
            None if accounts.is_empty()
                && self.legacy_info_path.is_some()
                && !self.accounts_file_is_managed() =>
            {
                let legacy = self.peek_active_session()?;
                let legacy_uid = legacy
                    .get("account")
                    .and_then(|a| a.get("uid"))
                    .and_then(Value::as_str)
                    .filter(|u| !u.is_empty())
                    .unwrap_or("default");
                if legacy_uid != uid {
                    return Err(format!("未找到账号 {uid}"));
                }
                legacy
            }
            None => return Err(format!("未找到账号 {uid}")),
        };
        if let Some(reason) = self.account_decrypt_error(uid) {
            return Err(format!("账号 {uid} 凭据解密失败：{reason}"));
        }
        let has_rt = session
            .get("auth")
            .and_then(|a| a.get("refreshToken"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !has_rt {
            return Err("账号未携带 refreshToken".to_owned());
        }
        self.refresh_session_tokens(uid, &session, true).await?;
        let (_, updated) = self.read_all_accounts(true);
        let fresh = match updated.get(uid).cloned() {
            Some(s) => s,
            None if updated.is_empty()
                && self.legacy_info_path.is_some()
                && !self.accounts_file_is_managed() =>
            {
                self.peek_active_session()?
            }
            None => return Err(format!("刷新后未找到账号 {uid}")),
        };
        if let Some(reason) = fresh
            .get("auth")
            .and_then(|a| a.get("invalidReason"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Err(format!("账号授权已失效（{reason}）"));
        }
        let auth = fresh.get("auth").cloned().unwrap_or(Value::Null);
        let acct = fresh.get("account").cloned().unwrap_or(Value::Null);
        Ok(self.build_headers_for(&auth, &acct).await)
    }

    pub async fn refresh_all_expiring(&self, threshold_secs: f64) {
        let threshold_ms = threshold_secs * 1000.0;
        let now_ms = now_epoch_ms() as f64;
        for (uid, sess) in self.list_all_accounts() {
            if self.is_account_decrypt_failed(&uid) || session_has_encrypted_envelope(&sess) {
                continue;
            }
            let Some(auth) = sess.get("auth") else { continue };
            if auth.get("invalidReason").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
                continue;
            }
            if auth.get("refreshToken").and_then(Value::as_str).is_none_or(str::is_empty) {
                continue;
            }
            let exp_ms = auth.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
            if exp_ms <= 0.0 || (exp_ms - now_ms) <= threshold_ms {
                let _ = self.refresh_session_tokens(&uid, &sess, false).await;
            }
        }
    }

    /// 热读 `settings.json.session_heartbeat`（默认关闭），开启后按上游
    /// `next_heartbeat_seconds`（钳位 10..=3600s）低频发送 `sessions/heartbeat`。
    /// 心跳失败仅退避 5 分钟，绝不标记 `invalidReason`。
    pub async fn heartbeat_all_active(
        &self,
        now_ms: i64,
        next_due_ms: &mut HashMap<String, i64>,
    ) {
        let enabled = self
            .storage
            .load_app_settings(false)
            .get("session_heartbeat")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !enabled {
            return;
        }
        let accounts = self.list_all_accounts();
        next_due_ms.retain(|uid, _| accounts.iter().any(|(u, _)| u == uid));
        for (uid, sess) in accounts {
            if self.is_account_decrypt_failed(&uid) || session_has_encrypted_envelope(&sess) {
                continue;
            }
            if let Some(&due) = next_due_ms.get(&uid) {
                if now_ms < due {
                    continue;
                }
            }
            let Some(auth) = sess.get("auth") else { continue };
            if auth
                .get("invalidReason")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                continue;
            }
            let Some(access_tok) = auth
                .get("accessToken")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                continue;
            };
            let domain = auth
                .get("domain")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("www.codebuddy.cn");
            let ua = super::helpers::user_agent_for(Some(domain), self.ua_override.as_deref());
            let base = self
                .refresh_base_override
                .as_deref()
                .unwrap_or_else(|| upstream_base_for(auth));
            let url = format!("{base}{SESSION_HEARTBEAT_PATH}");
            let resp = self
                .client
                .post(&url)
                .timeout(Duration::from_secs(HEARTBEAT_TIMEOUT_SECS))
                .header("Authorization", format!("Bearer {access_tok}"))
                .header("Content-Type", "application/json")
                .header("Accept", "application/json")
                .header("X-User-Id", &uid)
                .header("X-Domain", domain)
                .header("User-Agent", ua)
                .json(&serde_json::json!({}))
                .send()
                .await;
            let short_uid: String = uid.chars().take(8).collect();
            match resp {
                Ok(r) if r.status().is_success() => {
                    let body: Value = r.json().await.unwrap_or(Value::Null);
                    let next_secs = clamp_heartbeat_interval_secs(
                        body.get("next_heartbeat_seconds").and_then(Value::as_i64),
                    );
                    next_due_ms.insert(uid, now_ms.saturating_add(next_secs * 1000));
                    self.storage.write_log(
                        LogLevel::Info,
                        &format!("💓 会话保活心跳成功 {short_uid}（{domain}），下次 {next_secs}s 后"),
                    );
                }
                Ok(r) => {
                    let status = r.status().as_u16();
                    next_due_ms.insert(
                        uid,
                        now_ms.saturating_add(HEARTBEAT_FAIL_BACKOFF_SECS * 1000),
                    );
                    self.storage.write_log(
                        LogLevel::Info,
                        &format!("⚠️ 会话保活心跳 HTTP {status} {short_uid}（{domain}），退避 {HEARTBEAT_FAIL_BACKOFF_SECS}s"),
                    );
                }
                Err(e) => {
                    next_due_ms.insert(
                        uid,
                        now_ms.saturating_add(HEARTBEAT_FAIL_BACKOFF_SECS * 1000),
                    );
                    self.storage.write_log(
                        LogLevel::Info,
                        &format!("⚠️ 会话保活心跳网络失败 {short_uid}（{domain}）：{e}，退避 {HEARTBEAT_FAIL_BACKOFF_SECS}s"),
                    );
                }
            }
        }
    }
}

pub struct BackgroundTokenRefresher {
    cancel: CancellationToken,
    handle: Option<JoinHandle<()>>,
}

impl BackgroundTokenRefresher {
    pub fn start(cred: Arc<CredentialManager>, interval: Duration, threshold_secs: f64) -> Self {
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let handle = tokio::spawn(async move {
            let mut heartbeat_due = HashMap::new();
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = tokio::time::sleep(interval) => {
                        cred.refresh_all_expiring(threshold_secs).await;
                        cred.heartbeat_all_active(now_epoch_ms(), &mut heartbeat_due).await;
                    }
                }
            }
        });
        Self {
            cancel,
            handle: Some(handle),
        }
    }

    pub async fn stop(mut self) {
        self.cancel.cancel();
        if let Some(h) = self.handle.take() {
            let _ = h.await;
        }
    }
}

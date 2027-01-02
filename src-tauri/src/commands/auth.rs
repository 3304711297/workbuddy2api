//! 登录与授权 (OAuth) 以及多账号管理命令

use serde::{Deserialize, Serialize};

use super::shared::{
    ensure_session_decrypted, load_accounts_state, load_accounts_state_locked,
    save_accounts_state_locked,
};

// ---------------------------------------------------------------------------
// 登录数据模型
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LoginState {
    pub state: String,
    pub auth_url: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TokenPollResult {
    pub code: i64,
    pub msg: String,
    pub data: Option<serde_json::Value>,
    #[serde(default)]
    pub persisted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_uid: Option<String>,
}

#[derive(Clone, Debug)]
struct PendingOAuthToken {
    auth_val: serde_json::Value,
    origin: &'static str,
    domain: &'static str,
    is_intl: bool,
    auth_received_at_ms: i64,
}

const MAX_PENDING_OAUTH_TOKENS: usize = 32;
static PENDING_OAUTH_TOKENS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, PendingOAuthToken>>,
> = std::sync::OnceLock::new();

fn pending_oauth_store() -> &'static std::sync::Mutex<std::collections::HashMap<String, PendingOAuthToken>> {
    PENDING_OAUTH_TOKENS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn stash_pending_oauth(state: &str, entry: PendingOAuthToken) {
    if state.trim().is_empty() {
        return;
    }
    if let Ok(mut map) = pending_oauth_store().lock() {
        if map.len() >= MAX_PENDING_OAUTH_TOKENS && !map.contains_key(state) {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, v)| v.auth_received_at_ms)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        map.insert(state.to_string(), entry);
    }
}

fn take_pending_oauth(state: &str) -> Option<PendingOAuthToken> {
    pending_oauth_store().lock().ok()?.get(state).cloned()
}

fn clear_pending_oauth(state: &str) {
    if let Ok(mut map) = pending_oauth_store().lock() {
        map.remove(state);
    }
}

async fn fetch_account_profile_at(
    client: &reqwest::Client,
    acct_url: &str,
    origin: &str,
    domain: &str,
    is_intl: bool,
    token: &str,
) -> Result<(String, serde_json::Value), String> {
    let mut acct_req = client
        .get(acct_url)
        .header("Authorization", format!("Bearer {token}"))
        .header("X-Domain", domain)
        .header("User-Agent", "workbuddy2api/2.0");
    if is_intl {
        acct_req = acct_req
            .header("X-No-Enterprise-Id", "1")
            .header("Origin", origin)
            .header("Referer", format!("{origin}/"));
    }
    let acct_resp = acct_req
        .send()
        .await
        .map_err(|e| format!("获取账号资料失败（网络错误）: {e}"))?;
    let status = acct_resp.status();
    let raw = acct_resp
        .text()
        .await
        .map_err(|e| format!("读取账号资料响应失败: {e}"))?;
    if !status.is_success() {
        let snippet: String = raw.trim().chars().take(120).collect();
        return Err(format!(
            "获取账号资料失败（HTTP {}）: {snippet}",
            status.as_u16()
        ));
    }
    let acct_json: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("账号资料响应 JSON 解析失败: {e}"))?;
    if acct_json.get("code").and_then(|v| v.as_i64()) != Some(0) {
        let code_disp = acct_json
            .get("code")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "None".to_string());
        let msg_disp = acct_json
            .get("msg")
            .and_then(|v| v.as_str())
            .unwrap_or("响应异常");
        return Err(format!("获取账号资料失败（code={code_disp}）: {msg_disp}"));
    }
    let acct_data = acct_json
        .get("data")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(|| "获取账号资料失败：响应缺少有效 data 对象".to_string())?;
    let uid = acct_data
        .get("uid")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "获取账号资料失败：响应缺少有效 uid".to_string())?
        .to_string();
    Ok((uid, acct_data))
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AccountItem {
    pub uid: String,
    pub nickname: String,
    pub phone_number: Option<String>,
    pub enterprise_name: Option<String>,
    pub token_expires_at: i64,
    pub token_expired: bool,
    pub token_invalid_reason: Option<String>,
    pub is_active: bool,
    pub last_updated: i64,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub is_intl: bool,
}

const CN_DOMAIN: &str = "www.codebuddy.cn";
const INTL_DOMAIN: &str = "www.workbuddy.ai";

fn oauth_origin_and_domain(region: Option<&str>) -> (&'static str, &'static str, bool) {
    let is_intl = region.is_some_and(|r| {
        let low = r.trim().to_ascii_lowercase();
        low == "intl" || low == "global"
    });
    if is_intl {
        (wb2a_types::UPSTREAM_BASE_INTL, INTL_DOMAIN, true)
    } else {
        (wb2a_types::UPSTREAM_BASE_CN, CN_DOMAIN, false)
    }
}

fn ensure_auth_domain(auth: &mut serde_json::Value, default_domain: &str, is_intl: bool) {
    if let Some(obj) = auth.as_object_mut() {
        let missing_domain = obj
            .get("domain")
            .and_then(|v| v.as_str())
            .is_none_or(|s| s.trim().is_empty());
        if missing_domain {
            obj.insert("domain".into(), serde_json::json!(default_domain));
        }
        if is_intl
            && obj
                .get("realm")
                .and_then(|v| v.as_str())
                .is_none_or(|s| s.trim().is_empty())
        {
            obj.insert("realm".into(), serde_json::json!("global"));
        }
    }
}

fn resolve_account_domain(auth: Option<&serde_json::Value>) -> (String, bool) {
    if let Some(a) = auth {
        let is_intl = super::shared::upstream_base_for(a) == wb2a_types::UPSTREAM_BASE_INTL;
        let dom = a
            .get("domain")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(if is_intl { INTL_DOMAIN } else { CN_DOMAIN });
        (dom.to_string(), is_intl)
    } else {
        (CN_DOMAIN.to_string(), false)
    }
}

/// 把上游下发的相对有效期（expiresIn / refreshExpiresIn）归一成绝对时间戳。
///
/// auth/token 与刷新响应给的是「从签发时刻起多少秒」，而账号列表、内核
/// `_auth_is_expired()`、`token_refresher.py` 都只认 `expiresAt`。缺字段会被
/// 当成 0 → 刚签发的新凭据立即显示「token 已过期」。刷新路径也不能保留旧
/// 绝对时间：响应里的相对 TTL 属于新 token，旧 expiresAt 已经失效。
fn normalize_auth_expiry(auth: &mut serde_json::Value, now_ms: i64) {
    let Some(obj) = auth.as_object_mut() else {
        return;
    };
    let mut saw_relative_ttl = false;
    if let Some(seconds) = obj.get("expiresIn").and_then(|v| v.as_i64()).filter(|v| *v > 0) {
        obj.insert(
            "expiresAt".into(),
            serde_json::json!(now_ms.saturating_add(seconds.saturating_mul(1_000))),
        );
        saw_relative_ttl = true;
    }
    if let Some(seconds) = obj
        .get("refreshExpiresIn")
        .and_then(|v| v.as_i64())
        .filter(|v| *v > 0)
    {
        obj.insert(
            "refreshExpiresAt".into(),
            serde_json::json!(now_ms.saturating_add(seconds.saturating_mul(1_000))),
        );
        saw_relative_ttl = true;
    }
    if saw_relative_ttl {
        obj.insert("lastRefreshTime".into(), serde_json::json!(now_ms));
    }
}

fn auth_session_for_save(
    acct_data: &serde_json::Value,
    auth_val: &serde_json::Value,
    now_ms: i64,
) -> serde_json::Value {
    let mut saved_auth = auth_val.clone();
    normalize_auth_expiry(&mut saved_auth, now_ms);
    serde_json::json!({ "account": acct_data, "auth": saved_auth })
}

fn merge_refreshed_auth(
    session: &mut serde_json::Value,
    new_data: &serde_json::Value,
    now_ms: i64,
) -> Result<(), &'static str> {
    let Some(new_obj) = new_data.as_object() else {
        return Err("刷新响应缺少有效 data 对象");
    };
    let has_token = new_obj
        .get("accessToken")
        .or_else(|| new_obj.get("token"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());
    if !has_token {
        return Err("刷新响应缺少有效 accessToken");
    }
    let Some(auth_mut) = session.get_mut("auth") else {
        return Err("账号缺少 auth 节点");
    };
    let Some(obj) = auth_mut.as_object_mut() else {
        return Err("账号 auth 节点不是对象");
    };
    for (k, v) in new_obj {
        obj.insert(k.clone(), v.clone());
    }
    obj.remove("invalidReason");
    normalize_auth_expiry(auth_mut, now_ms);
    Ok(())
}

/// 与账号卡片现有 60 秒宽限保持一致；缺失/非法 expiresAt 维持「已过期」。
fn auth_token_expiry(auth: &serde_json::Value, now_ms: i64) -> (i64, bool) {
    let exp = auth.get("expiresAt").and_then(|v| v.as_i64()).unwrap_or(0);
    (exp, now_ms >= exp.saturating_sub(60_000))
}

// ---------------------------------------------------------------------------
// 登录与授权 (OAuth)
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn auth_begin(platform: String, region: Option<String>) -> Result<LoginState, String> {
    let (origin, domain, _is_intl) = oauth_origin_and_domain(region.as_deref());
    let url = reqwest::Url::parse_with_params(
        &format!("{origin}/v2/plugin/auth/state"),
        &[("platform", platform.as_str())],
    )
    .map_err(|e| e.to_string())?;
    // 腾讯上游直连即可，绕过环境代理，避免受 Karing 节点故障影响
    let dev_tok = shared_turing_token_for_auth(&serde_json::json!({ "domain": domain })).await;
    let client = super::shared::upstream_client(30);
    let req = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("X-No-Authorization", "true")
        .header("X-No-User-Id", "true")
        .header("X-No-Enterprise-Id", "true")
        .header("X-No-Department-Info", "true")
        .body("");
    let resp = apply_optional_device_token(req, dev_tok.as_deref())
        .send()
        .await
        .map_err(|e| format!("auth/state 请求失败: {e}"))?;
    let body: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    let data = body
        .get("data")
        .ok_or_else(|| format!("auth/state 响应异常: {body}"))?;
    Ok(LoginState {
        state: data
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        auth_url: data
            .get("authUrl")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
    })
}

#[tauri::command]
pub async fn auth_poll(state: String, region: Option<String>) -> Result<TokenPollResult, String> {
    let (origin, domain, is_intl) = oauth_origin_and_domain(region.as_deref());
    let url = reqwest::Url::parse_with_params(
        &format!("{origin}/v2/plugin/auth/token"),
        &[("state", state.as_str())],
    )
    .map_err(|e| e.to_string())?;
    // 腾讯上游直连即可，绕过环境代理，避免受 Karing 节点故障影响
    let dev_tok = shared_turing_token_for_auth(&serde_json::json!({ "domain": domain })).await;
    let client = super::shared::upstream_client(30);
    let req = client
        .get(url)
        .header("X-No-Authorization", "true")
        .header("X-No-User-Id", "true")
        .header("X-No-Enterprise-Id", "true")
        .header("X-No-Department-Info", "true");
    let resp = apply_optional_device_token(req, dev_tok.as_deref())
        .send()
        .await
        .map_err(|e| format!("auth/token 轮询失败: {e}"))?;
    let resp_status = resp.status();
    let raw_body = resp.text().await.map_err(|e| e.to_string())?;
    if !resp_status.is_success() {
        let snippet: String = raw_body.trim().chars().take(120).collect();
        return Err(format!(
            "auth/token 轮询 HTTP {}：{snippet}",
            resp_status.as_u16()
        ));
    }
    let body: serde_json::Value =
        serde_json::from_str(&raw_body).map_err(|e| format!("auth/token 响应 JSON 解析失败: {e}"))?;

    let code = body.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
    let msg = body.get("msg").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let data = body.get("data").cloned().filter(|v| !v.is_null());

    if code != 0 {
        return Ok(TokenPollResult {
            code,
            msg,
            data: None,
            persisted: false,
            persist_error: None,
            account_uid: None,
        });
    }

    let Some(ref d) = data else {
        return Ok(TokenPollResult {
            code,
            msg,
            data: None,
            persisted: false,
            persist_error: Some("授权响应缺少 data 数据，账号未保存".to_string()),
            account_uid: None,
        });
    };
    let auth_val = d.get("auth").unwrap_or(d);
    let token = auth_val
        .get("accessToken")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or_default();
    if token.is_empty() {
        return Ok(TokenPollResult {
            code,
            msg,
            data: None,
            persisted: false,
            persist_error: Some("授权响应缺少有效 accessToken，账号未保存".to_string()),
            account_uid: None,
        });
    }

    let auth_received_at_ms = chrono::Utc::now().timestamp_millis();
    let mut normalized_auth = auth_val.clone();
    ensure_auth_domain(&mut normalized_auth, domain, is_intl);
    // 请求 account 接口以获取详细资料 (nickname, uid 等)，严格校验 HTTP 状态 / code / uid
    let acct_url = format!("{origin}/v2/plugin/account");
    let (uid, acct_data) = match fetch_account_profile_at(
        &client,
        &acct_url,
        origin,
        domain,
        is_intl,
        token,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            stash_pending_oauth(
                &state,
                PendingOAuthToken {
                    auth_val: normalized_auth,
                    origin,
                    domain,
                    is_intl,
                    auth_received_at_ms,
                },
            );
            return Ok(TokenPollResult {
                code: 0,
                msg,
                data: None,
                persisted: false,
                persist_error: Some(err),
                account_uid: None,
            });
        }
    };

    let full_session = auth_session_for_save(&acct_data, &normalized_auth, auth_received_at_ms);
    let guard = super::shared::lock_accounts()?;
    let mut st = load_accounts_state_locked(&guard);
    st.active_uid = uid.clone();
    st.accounts.insert(uid.clone(), full_session);
    save_accounts_state_locked(&guard, &st)
        .map_err(|e| format!("保存账号凭据失败: {e}"))?;
    let verified = load_accounts_state_locked(&guard);
    if !verified.accounts.contains_key(&uid) {
        return Ok(TokenPollResult {
            code: 0,
            msg,
            data: None,
            persisted: false,
            persist_error: Some("账号凭据写入后校验失败，未确认落盘".to_string()),
            account_uid: None,
        });
    }
    clear_pending_oauth(&state);

    Ok(TokenPollResult {
        code: 0,
        msg,
        data: Some(serde_json::json!({ "uid": uid })),
        persisted: true,
        persist_error: None,
        account_uid: Some(uid),
    })
}

// ---------------------------------------------------------------------------
// 多账号管理 (Accounts Management)
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn auth_retry_persist(
    state: String,
    region: Option<String>,
) -> Result<TokenPollResult, String> {
    let Some(pending) = take_pending_oauth(&state) else {
        return Ok(TokenPollResult {
            code: -1,
            msg: String::new(),
            data: None,
            persisted: false,
            persist_error: Some("未找到待重试的授权凭据，请重新发起网页授权登录".to_string()),
            account_uid: None,
        });
    };
    if let Some(raw_region) = region.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let (_, _, req_intl) = oauth_origin_and_domain(Some(raw_region));
        if req_intl != pending.is_intl {
            return Err("重试区域与原始授权区域不一致，请重新发起网页授权登录".to_string());
        }
    }
    let token = pending
        .auth_val
        .get("accessToken")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or_default();
    if token.is_empty() {
        clear_pending_oauth(&state);
        return Err("待保存凭据缺少有效 accessToken，请重新发起网页授权登录".to_string());
    }
    let client = super::shared::upstream_client(30);
    let acct_url = format!("{}/v2/plugin/account", pending.origin);
    let (uid, acct_data) = match fetch_account_profile_at(
        &client,
        &acct_url,
        pending.origin,
        pending.domain,
        pending.is_intl,
        token,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            return Ok(TokenPollResult {
                code: 0,
                msg: String::new(),
                data: None,
                persisted: false,
                persist_error: Some(err),
                account_uid: None,
            });
        }
    };
    let full_session = auth_session_for_save(
        &acct_data,
        &pending.auth_val,
        pending.auth_received_at_ms,
    );
    let guard = super::shared::lock_accounts()?;
    let mut st = load_accounts_state_locked(&guard);
    st.active_uid = uid.clone();
    st.accounts.insert(uid.clone(), full_session);
    save_accounts_state_locked(&guard, &st)
        .map_err(|e| format!("保存账号凭据失败: {e}"))?;
    let verified = load_accounts_state_locked(&guard);
    if !verified.accounts.contains_key(&uid) {
        return Ok(TokenPollResult {
            code: 0,
            msg: String::new(),
            data: None,
            persisted: false,
            persist_error: Some("账号凭据写入后校验失败，未确认落盘".to_string()),
            account_uid: None,
        });
    }
    clear_pending_oauth(&state);
    Ok(TokenPollResult {
        code: 0,
        msg: "ok".to_string(),
        data: Some(serde_json::json!({ "uid": uid })),
        persisted: true,
        persist_error: None,
        account_uid: Some(uid),
    })
}

#[tauri::command]
pub fn accounts_list() -> Result<Vec<AccountItem>, String> {
    let st = load_accounts_state()?;
    let mut list = Vec::new();
    let now_ms = chrono::Utc::now().timestamp_millis();

    for (uid, val) in &st.accounts {
        let nickname = val.pointer("/account/nickname").and_then(|v| v.as_str()).unwrap_or("—").to_string();
        let phone = val.pointer("/account/phoneNumber").and_then(|v| v.as_str()).map(|s| s.to_string());
        let enterprise = val.pointer("/account/enterpriseName").and_then(|v| v.as_str()).map(|s| s.to_string());
        let (exp, expired) = val
            .get("auth")
            .map(|auth| auth_token_expiry(auth, now_ms))
            .unwrap_or((0, true));
        let mut token_invalid_reason = val
            .pointer("/auth/invalidReason")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if token_invalid_reason.is_none()
            && val
                .pointer("/auth/accessToken")
                .is_some_and(wb2a_atrest::is_envelope)
        {
            token_invalid_reason = Some(
                "检测到 $wbEncrypted 加密凭据但无法解密，请确认 WorkBuddy 客户端已安装或设置 WORKBUDDY_AT_REST_KEY"
                    .to_string(),
            );
        }
        let is_active = uid == &st.active_uid;
        let (domain, is_intl) = resolve_account_domain(val.get("auth"));

        list.push(AccountItem {
            uid: uid.clone(),
            nickname,
            phone_number: phone,
            enterprise_name: enterprise,
            token_expires_at: exp,
            token_expired: expired,
            token_invalid_reason,
            is_active,
            last_updated: now_ms,
            domain,
            is_intl,
        });
    }

    // 活跃账号排在最前面
    list.sort_by_key(|a| std::cmp::Reverse(a.is_active));
    Ok(list)
}

fn desktop_import_candidates() -> Vec<(std::path::PathBuf, &'static str, bool)> {
    let home = wb2a_types::user_home();
    let local = super::shared::local_appdata();
    vec![
        (home.join(".workbuddy-ai").join("auth").join("workbuddy-desktop-ai.info"), INTL_DOMAIN, true),
        (home.join(".workbuddy").join("auth").join("workbuddy-desktop-ai.info"), INTL_DOMAIN, true),
        (home.join(".workbuddy").join("auth").join("workbuddy-desktop.info"), CN_DOMAIN, false),
        (
            local
                .join("CodeBuddyExtension")
                .join("Data")
                .join("Public")
                .join("auth")
                .join("workbuddy-desktop-ai.info"),
            INTL_DOMAIN,
            true,
        ),
        (
            local
                .join("CodeBuddyExtension")
                .join("Data")
                .join("Public")
                .join("auth")
                .join("workbuddy-desktop.info"),
            CN_DOMAIN,
            false,
        ),
    ]
}

fn is_transient_file_lock(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(32)
}

fn read_desktop_info_with_retry(
    path: &std::path::Path,
    attempts: usize,
    delay: std::time::Duration,
) -> Result<String, String> {
    let tries = attempts.max(1);
    let mut last_err = String::new();
    for i in 0..tries {
        match std::fs::read(path) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes)
                    .map_err(|e| format!("UTF-8 解码失败: {e}"))?;
                return Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned());
            }
            Err(e) => {
                last_err = e.to_string();
                if i + 1 < tries && is_transient_file_lock(&e) {
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                    continue;
                }
                return Err(last_err);
            }
        }
    }
    Err(last_err)
}

fn extract_clean_desktop_session(
    raw_json: &str,
    default_domain: &str,
    default_intl: bool,
) -> Result<(String, serde_json::Value), String> {
    let mut doc: serde_json::Value =
        serde_json::from_str(raw_json).map_err(|e| format!("凭据 JSON 解析失败: {e}"))?;
    if !doc.is_object() {
        return Err("凭据根节点不是对象".into());
    }
    ensure_session_decrypted(&mut doc)?;
    let acct = doc
        .get("account")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(|| "缺少 account 节点".to_string())?;
    let uid = acct
        .get("uid")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "缺少有效 uid".to_string())?
        .to_string();
    let mut auth = doc
        .get("auth")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(|| "缺少 auth 节点".to_string())?;
    let has_token = auth
        .get("accessToken")
        .or_else(|| auth.get("token"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());
    if !has_token {
        return Err("缺少有效 accessToken".into());
    }
    ensure_auth_domain(&mut auth, default_domain, default_intl);
    Ok((uid, serde_json::json!({ "account": acct, "auth": auth })))
}

fn auth_freshness_key(auth: Option<&serde_json::Value>) -> (i64, i64) {
    let Some(a) = auth else {
        return (0, 0);
    };
    let last_refresh = a
        .get("lastRefreshTime")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let expires_at = a
        .get("expiresAt")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    (last_refresh, expires_at)
}

fn should_replace_existing_session(
    existing: Option<&serde_json::Value>,
    candidate: &serde_json::Value,
) -> bool {
    let Some(cur) = existing else {
        return true;
    };
    let cur_invalid = cur
        .pointer("/auth/invalidReason")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());
    if cur_invalid {
        return true;
    }
    auth_freshness_key(candidate.get("auth")) > auth_freshness_key(cur.get("auth"))
}

fn pick_freshest_desktop_sessions(
    candidates: Vec<(String, serde_json::Value)>,
) -> Vec<(String, serde_json::Value)> {
    let mut order: Vec<String> = Vec::new();
    let mut by_uid: std::collections::HashMap<String, serde_json::Value> =
        std::collections::HashMap::new();
    for (uid, sess) in candidates {
        match by_uid.get(&uid) {
            None => {
                order.push(uid.clone());
                by_uid.insert(uid, sess);
            }
            Some(prev) => {
                if auth_freshness_key(sess.get("auth")) > auth_freshness_key(prev.get("auth")) {
                    by_uid.insert(uid, sess);
                }
            }
        }
    }
    order
        .into_iter()
        .filter_map(|uid| by_uid.remove(&uid).map(|sess| (uid, sess)))
        .collect()
}

fn format_desktop_import_error(errors: &[String], imported_count: usize) -> String {
    let detail = errors.join("；");
    if imported_count > 0 {
        format!("已导入 {imported_count} 个账号，但部分桌面端凭据读取失败：{detail}")
    } else {
        format!("未发现可更新的桌面端账号，且部分凭据读取失败：{detail}")
    }
}

fn finalize_desktop_import(
    st: &mut super::shared::AccountsState,
    imported_entries: Vec<(String, serde_json::Value)>,
    errors: &[String],
    now_ms: i64,
) -> (Vec<AccountItem>, bool, Option<String>) {
    let mut items = Vec::new();
    let mut changed = false;
    for (uid, sess) in imported_entries {
        if !should_replace_existing_session(st.accounts.get(&uid), &sess) {
            continue;
        }
        if st.active_uid.trim().is_empty() {
            st.active_uid = uid.clone();
        }
        let nickname = sess
            .pointer("/account/nickname")
            .and_then(|v| v.as_str())
            .unwrap_or("—")
            .to_string();
        let phone = sess
            .pointer("/account/phoneNumber")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let enterprise = sess
            .pointer("/account/enterpriseName")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let (exp, expired) = sess
            .get("auth")
            .map(|a| auth_token_expiry(a, now_ms))
            .unwrap_or((0, true));
        let (domain, is_intl) = resolve_account_domain(sess.get("auth"));
        let is_active = uid == st.active_uid;
        st.accounts.insert(uid.clone(), sess);
        changed = true;
        items.push(AccountItem {
            uid,
            nickname,
            phone_number: phone,
            enterprise_name: enterprise,
            token_expires_at: exp,
            token_expired: expired,
            token_invalid_reason: None,
            is_active,
            last_updated: now_ms,
            domain,
            is_intl,
        });
    }
    let err = (!errors.is_empty()).then(|| format_desktop_import_error(errors, items.len()));
    (items, changed, err)
}

#[tauri::command]
pub fn accounts_import_desktop() -> Result<Vec<AccountItem>, String> {
    let mut parsed_entries: Vec<(String, serde_json::Value)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    for (path, default_domain, default_intl) in desktop_import_candidates() {
        if !path.is_file() {
            continue;
        }
        let raw = match read_desktop_info_with_retry(&path, 3, std::time::Duration::from_millis(250)) {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        match extract_clean_desktop_session(&raw, default_domain, default_intl) {
            Ok(entry) => parsed_entries.push(entry),
            Err(e) => {
                errors.push(format!("{}: {e}", path.display()));
            }
        }
    }

    let imported_entries = pick_freshest_desktop_sessions(parsed_entries);
    if imported_entries.is_empty() {
        return Err(if !errors.is_empty() {
            format!("未找到可导入的本机桌面端账号（{}）", errors.join("；"))
        } else {
            "未在本机发现 WorkBuddy / WorkBuddy AI 桌面端登录凭据".into()
        });
    }

    let now_ms = chrono::Utc::now().timestamp_millis();
    let guard = super::shared::lock_accounts()?;
    let mut st = load_accounts_state_locked(&guard);
    let (items, changed, err) =
        finalize_desktop_import(&mut st, imported_entries, &errors, now_ms);
    if changed {
        save_accounts_state_locked(&guard, &st)?;
    }
    if let Some(msg) = err {
        return Err(msg);
    }
    Ok(items)
}

#[tauri::command]
pub fn accounts_switch(uid: String) -> Result<String, String> {
    let guard = super::shared::lock_accounts()?;
    let mut st = load_accounts_state_locked(&guard);
    if !st.accounts.contains_key(&uid) {
        return Err(format!("账号不存在: {uid}"));
    }
    st.active_uid = uid.clone();
    save_accounts_state_locked(&guard, &st)?;
    Ok(format!("已切换活跃账号为 {uid}"))
}

#[tauri::command]
pub fn accounts_delete(uid: String) -> Result<String, String> {
    let guard = super::shared::lock_accounts()?;
    let mut st = load_accounts_state_locked(&guard);
    st.accounts.remove(&uid);
    if st.active_uid == uid {
        st.active_uid = st.accounts.keys().next().cloned().unwrap_or_default();
    }
    save_accounts_state_locked(&guard, &st)?;
    Ok(format!("已删除账号 {uid}"))
}

fn refresh_dead_kind(raw_text: &str) -> &'static str {
    let lower = raw_text.to_lowercase();
    for (needle, kind) in [
        ("revoked", "revoked"),
        ("expired", "expired"),
        ("invalid_grant", "invalid_grant"),
        ("12153", "12153"),
        ("<html", "gateway_html"),
    ] {
        if lower.contains(needle) {
            return kind;
        }
    }
    if serde_json::from_str::<serde_json::Value>(raw_text).is_ok() {
        "unknown"
    } else {
        "non_json"
    }
}

pub(crate) fn format_refresh_failure_detail(status: u16, raw_body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_body) {
        if let Some(obj) = val.as_object() {
            let code_disp = obj
                .get("code")
                .map(|c| c.to_string())
                .unwrap_or_else(|| "None".to_string());
            let kind = refresh_dead_kind(raw_body);
            let msg_disp = obj
                .get("msg")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| val.to_string());
            return format!("刷新失败（HTTP {status}，code={code_disp}，kind={kind}）：{msg_disp}");
        }
    }
    let kind = refresh_dead_kind(raw_body);
    let snippet: String = raw_body.trim().chars().take(120).collect();
    format!("刷新失败（HTTP {status}，kind={kind}，非 JSON 响应）：{snippet}")
}

pub(crate) fn format_refresh_failure_detail_with_headers(
    status: u16,
    raw_body: &str,
    headers: &reqwest::header::HeaderMap,
) -> String {
    format!(
        "{}{}",
        format_refresh_failure_detail(status, raw_body),
        wb2a_kernel::auth::format_www_authenticate_suffix(headers)
    )
}

fn is_definitive_refresh_dead(
    status: u16,
    body: Option<&serde_json::Value>,
    raw_body: &str,
) -> bool {
    if status >= 500 {
        return false;
    }
    let Some(body_val) = body.filter(|v| v.is_object()) else {
        return false;
    };
    if wb2a_kernel::auth::validate_refresh_response(status, body_val).is_ok() {
        return false;
    }
    let kind = refresh_dead_kind(raw_body);
    matches!(kind, "revoked" | "expired" | "invalid_grant" | "12153") || status == 401
}

fn mark_account_invalid_reason(uid: &str, detail: &str) {
    let guard = match super::shared::lock_accounts() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("[mark_account_invalid_reason] {e}");
            return;
        }
    };
    let mut st = load_accounts_state_locked(&guard);
    if let Some(session) = st.accounts.get_mut(uid) {
        if let Some(auth_obj) = session.get_mut("auth").and_then(|v| v.as_object_mut()) {
            auth_obj.insert("invalidReason".into(), serde_json::json!(detail));
            if let Err(e) = save_accounts_state_locked(&guard, &st) {
                eprintln!("[mark_account_invalid_reason] 保存失败: {e}");
            }
        }
    }
}

static SHARED_TURING: std::sync::OnceLock<wb2a_kernel::turing::TuringTokenProvider> =
    std::sync::OnceLock::new();

pub(crate) fn apply_optional_device_token(
    req: reqwest::RequestBuilder,
    device_token: Option<&str>,
) -> reqwest::RequestBuilder {
    if let Some(tok) = device_token.map(str::trim).filter(|s| !s.is_empty()) {
        req.header("X-Device-Token", tok)
    } else {
        req
    }
}

async fn shared_turing_token_for_auth(auth: &serde_json::Value) -> Option<String> {
    let intl_enabled = crate::load_app_config().device_token_intl;
    if !wb2a_kernel::auth::should_send_device_token(auth, intl_enabled) {
        return None;
    }
    let variant = wb2a_kernel::auth::sdk_variant_for(auth);
    let turing = SHARED_TURING.get_or_init(wb2a_kernel::turing::TuringTokenProvider::new);
    turing.get_token_for(variant).await
}

pub(crate) fn build_manual_refresh_headers(
    auth: &serde_json::Value,
    account: &serde_json::Value,
    refresh_token: &str,
    device_token: Option<&str>,
) -> reqwest::header::HeaderMap {
    wb2a_kernel::auth::build_refresh_headers(auth, account, refresh_token, None, device_token)
}

async fn refresh_headers_for_account(
    auth: &serde_json::Value,
    account: &serde_json::Value,
    refresh_token: &str,
) -> reqwest::header::HeaderMap {
    let dev_tok = shared_turing_token_for_auth(auth).await;
    build_manual_refresh_headers(auth, account, refresh_token, dev_tok.as_deref())
}

#[tauri::command]
pub async fn accounts_refresh_token(uid: Option<String>) -> Result<String, String> {
    let (target_uid, refresh_token, auth_snap, acct_snap, upstream_base) = {
        let guard = super::shared::lock_accounts()?;
        let st = load_accounts_state_locked(&guard);
        let target_uid = uid.unwrap_or_else(|| st.active_uid.clone());
        let mut session = st
            .accounts
            .get(&target_uid)
            .cloned()
            .ok_or_else(|| format!("未找到指定账号: {target_uid}"))?;
        ensure_session_decrypted(&mut session)?;
        let auth = session.get("auth").ok_or("缺少 auth 节点")?;
        let refresh_token = auth
            .get("refreshToken")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or("缺少 refreshToken")?
            .to_string();
        let acct = session
            .get("account")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let upstream_base = super::shared::upstream_base_for(auth).to_string();
        (
            target_uid,
            refresh_token,
            auth.clone(),
            acct,
            upstream_base,
        )
    };

    // 上游出口按账号区域选（国际版 token 打国内站会被边缘 401），绕过环境代理避免节点故障
    let refresh_headers =
        refresh_headers_for_account(&auth_snap, &acct_snap, &refresh_token).await;
    let client = super::shared::upstream_client(30);
    let resp = client
        .post(format!("{upstream_base}/v2/plugin/auth/token/refresh"))
        .headers(refresh_headers)
        .body("{}")
        .send()
        .await
        .map_err(|e| format!("刷新网络错误: {e}"))?;

    let status = resp.status().as_u16();
    let resp_headers = resp.headers().clone();
    let raw_text = resp
        .text()
        .await
        .map_err(|e| format!("读取刷新响应失败: {e}"))?;
    let body: serde_json::Value = match serde_json::from_str(&raw_text) {
        Ok(v) => v,
        Err(_) => {
            return Err(format_refresh_failure_detail_with_headers(
                status,
                &raw_text,
                &resp_headers,
            ))
        }
    };
    let new_data_obj = match wb2a_kernel::auth::validate_refresh_response(status, &body) {
        Ok(obj) => obj,
        Err(reason) => {
            let detail = if (200..300).contains(&status)
                && body.get("code").and_then(|v| v.as_i64()) == Some(0)
            {
                format!(
                    "刷新失败（HTTP {status}，{reason}）{}",
                    wb2a_kernel::auth::format_www_authenticate_suffix(&resp_headers)
                )
            } else {
                format_refresh_failure_detail_with_headers(status, &raw_text, &resp_headers)
            };
            if is_definitive_refresh_dead(status, Some(&body), &raw_text) {
                mark_account_invalid_reason(&target_uid, &detail);
            }
            return Err(detail);
        }
    };
    let expected_token = new_data_obj
        .get("accessToken")
        .or_else(|| new_data_obj.get("token"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("刷新失败（HTTP {status}，刷新响应缺少有效 accessToken）"))?
        .to_string();

    // await 返回后重新持锁读取最新 accounts.json，避免覆盖并发期间的切换/删除/新增
    let new_data = serde_json::Value::Object(new_data_obj.clone());
    let guard = super::shared::lock_accounts()?;
    let mut st = load_accounts_state_locked(&guard);
    let session = st
        .accounts
        .get_mut(&target_uid)
        .ok_or_else(|| format!("账号在刷新期间已被移除: {target_uid}"))?;
    merge_refreshed_auth(session, &new_data, chrono::Utc::now().timestamp_millis())
        .map_err(|e| format!("刷新失败：{e}"))?;
    save_accounts_state_locked(&guard, &st)?;

    // 写入后重读确认新凭据确实生效且未残留失效标记
    let reloaded = load_accounts_state_locked(&guard);
    let persisted_tok = reloaded
        .accounts
        .get(&target_uid)
        .and_then(|s| s.get("auth"))
        .and_then(|a| a.get("accessToken").or_else(|| a.get("token")))
        .and_then(|v| v.as_str())
        .map(str::trim);
    if persisted_tok != Some(expected_token.as_str()) {
        return Err(format!("刷新失败：写入后复核未确认新凭据生效 ({target_uid})"));
    }

    Ok("Token 刷新成功".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn login_and_refresh_paths_are_wired_to_expiry_normalization() {
        // 归一函数本身正确，但调用点被绕开时新登录仍会缺 expiresAt。
        // 用生产源码切片锁定两条写入路径的接线（网络命令本身难以在单测里驱动）。
        let src = include_str!("auth.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or(src);
        let poll_start = production.find("pub async fn auth_poll").expect("缺少 auth_poll");
        let poll_end = production[poll_start..]
            .find("// 多账号管理")
            .map(|i| poll_start + i)
            .expect("缺少 auth_poll 结束边界");
        let poll = &production[poll_start..poll_end];
        assert!(
            poll.contains("auth_session_for_save("),
            "auth_poll 未在落盘前调用有效期归一化"
        );
        assert!(
            poll.contains("auth_received_at_ms"),
            "auth_poll 必须使用接收时刻作为相对 TTL 的锚点"
        );

        let refresh_start = production
            .find("pub async fn accounts_refresh_token")
            .expect("缺少 accounts_refresh_token");
        let refresh = &production[refresh_start..];
        assert!(
            refresh.contains("merge_refreshed_auth("),
            "手动刷新未调用有效期归一化，会保留旧 token 的绝对过期时间"
        );

        let list_start = production.find("pub fn accounts_list").expect("缺少 accounts_list");
        let list_end = production[list_start..]
            .find("pub fn accounts_switch")
            .map(|i| list_start + i)
            .expect("缺少 accounts_list 结束边界");
        let list = &production[list_start..list_end];
        assert!(
            list.contains("auth_token_expiry("),
            "账号列表未复用统一的过期判定"
        );
    }

    #[test]
    fn auth_poll_persists_absolute_expiry_for_relative_token_ttl() {
        let received_at_ms = 1_793_947_135_517_i64;
        let account = json!({ "uid": "uid-login", "nickname": "新登录账号" });
        // auth/token 的真实形状：只有相对秒数，没有 expiresAt / refreshExpiresAt。
        let auth = json!({
            "accessToken": "new-access-token",
            "refreshToken": "new-refresh-token",
            "expiresIn": 2_592_000,
            "refreshExpiresIn": 5_183_999,
        });

        let session = auth_session_for_save(&account, &auth, received_at_ms);

        assert_eq!(
            session.pointer("/auth/expiresAt").and_then(|v| v.as_i64()),
            Some(received_at_ms + 2_592_000_000),
            "登录落盘前必须把 expiresIn 换算成绝对 expiresAt"
        );
        assert_eq!(
            session.pointer("/auth/refreshExpiresAt").and_then(|v| v.as_i64()),
            Some(received_at_ms + 5_183_999_000),
            "refreshExpiresIn 同理，缺字段会让后台续期与账号卡片各自误判"
        );
        let (exp, expired) = auth_token_expiry(session.get("auth").unwrap(), received_at_ms + 1_000);
        assert_eq!(exp, received_at_ms + 2_592_000_000);
        assert!(!expired, "刚签发的新 token 不得被账号列表判为已过期");
    }

    #[test]
    fn refresh_uses_new_relative_ttl_instead_of_stale_absolute_expiry() {
        let refreshed_at_ms = 1_793_950_000_000_i64;
        let mut session = json!({
            "account": { "uid": "uid-refresh" },
            "auth": {
                "accessToken": "old-access-token",
                "refreshToken": "old-refresh-token",
                "expiresIn": 60,
                "expiresAt": 1_000,
                "refreshExpiresAt": 2_000,
            }
        });
        let new_data = json!({
            "accessToken": "rotated-access-token",
            "refreshToken": "rotated-refresh-token",
            "expiresIn": 3_600,
            "refreshExpiresIn": 7_200,
        });

        merge_refreshed_auth(&mut session, &new_data, refreshed_at_ms).unwrap();

        assert_eq!(
            session.pointer("/auth/expiresAt").and_then(|v| v.as_i64()),
            Some(refreshed_at_ms + 3_600_000),
            "刷新响应给的是新 token 的相对 TTL，不能保留旧 token 的绝对过期时间"
        );
        assert_eq!(
            session.pointer("/auth/refreshExpiresAt").and_then(|v| v.as_i64()),
            Some(refreshed_at_ms + 7_200_000)
        );
        let (_, expired) = auth_token_expiry(session.get("auth").unwrap(), refreshed_at_ms + 1_000);
        assert!(!expired);
    }

    #[test]
    fn refresh_failure_detail_formats_html_and_json_safely() {
        let html_err = format_refresh_failure_detail(
            502,
            "<html><body>502 Bad Gateway 网关异常</body></html>",
        );
        assert!(html_err.contains("HTTP 502"));
        assert!(html_err.contains("kind=gateway_html"));
        assert!(html_err.contains("非 JSON 响应"));

        let json_err = format_refresh_failure_detail(
            401,
            r#"{"code":12153,"msg":"refresh token invalid"}"#,
        );
        assert!(json_err.contains("HTTP 401"));
        assert!(json_err.contains("code=12153"));
        assert!(json_err.contains("kind=12153"));
        assert!(json_err.contains("refresh token invalid"));

        let utf8_long = "啊".repeat(150);
        let non_json = format_refresh_failure_detail(500, &utf8_long);
        assert!(non_json.contains("kind=non_json"));
        assert_eq!(non_json.split("：").nth(1).unwrap().chars().count(), 120);
    }

    #[test]
    fn definitive_dead_detection_skips_gateway_html_and_merge_clears_invalid_reason() {
        let revoked_raw = r#"{"code":12153,"msg":"invalid_grant: refresh token revoked"}"#;
        let revoked_json: serde_json::Value = serde_json::from_str(revoked_raw).unwrap();
        assert!(is_definitive_refresh_dead(401, Some(&revoked_json), revoked_raw));
        assert!(is_definitive_refresh_dead(200, Some(&revoked_json), revoked_raw));

        // 网关 HTML 拦截绝不可误标永久吊销
        assert!(!is_definitive_refresh_dead(401, None, "<html>401 Authorization Required</html>"));
        // 502 未知错误不可误标永久吊销
        let err_502 = r#"{"code":500,"msg":"internal error"}"#;
        let err_502_json: serde_json::Value = serde_json::from_str(err_502).unwrap();
        assert!(!is_definitive_refresh_dead(502, Some(&err_502_json), err_502));

        // 刷新成功后 merge_refreshed_auth 必须清掉遗留的 invalidReason
        let mut session = json!({
            "account": { "uid": "u1" },
            "auth": {
                "accessToken": "old",
                "refreshToken": "old-rt",
                "invalidReason": "HTTP 401，code=12153，kind=revoked：revoked",
            }
        });
        merge_refreshed_auth(
            &mut session,
            &json!({"accessToken": "new", "refreshToken": "new-rt", "expiresIn": 3600}),
            1_794_000_000_000_i64,
        )
        .unwrap();
        assert!(session.pointer("/auth/invalidReason").is_none());

        // 空/缺 token 的 data 绝不得清除 invalidReason
        let mut invalid_session = json!({
            "account": { "uid": "u2" },
            "auth": {
                "accessToken": "old",
                "invalidReason": "revoked"
            }
        });
        assert!(merge_refreshed_auth(&mut invalid_session, &json!({}), 1_794_000_000_000_i64).is_err());
        assert_eq!(
            invalid_session.pointer("/auth/invalidReason").and_then(|v| v.as_str()),
            Some("revoked")
        );
        assert!(merge_refreshed_auth(&mut invalid_session, &serde_json::Value::Null, 1_794_000_000_000_i64).is_err());
        assert_eq!(
            invalid_session.pointer("/auth/invalidReason").and_then(|v| v.as_str()),
            Some("revoked")
        );
    }

    #[test]
    fn fetch_account_profile_validates_http_code_data_and_uid() {
        use std::io::{Read, Write};
        fn spawn_acct_mock(status: &'static str, body: &'static str) -> (String, std::thread::JoinHandle<()>) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            });
            (format!("http://{addr}/v2/plugin/account"), handle)
        }
        let client = super::super::shared::upstream_client(10);

        for (status, body, needle) in [
            ("502 Bad Gateway", r#"{"code":0,"data":{"uid":"u1"}}"#, "502"),
            ("200 OK", r#"{"code":500,"msg":"boom","data":{"uid":"u1"}}"#, "code=500"),
            ("200 OK", r#"{"code":0,"data":null}"#, "data"),
            ("200 OK", r#"{"code":0,"data":{"uid":"   "}}"#, "uid"),
        ] {
            let (url, h) = spawn_acct_mock(status, body);
            let err = tauri::async_runtime::block_on(fetch_account_profile_at(
                &client,
                &url,
                "https://www.workbuddy.ai",
                "www.workbuddy.ai",
                true,
                "tok-1",
            ))
            .unwrap_err();
            let _ = h.join();
            assert!(err.contains(needle), "expected {needle} in {err}");
        }

        let (ok_url, h_ok) = spawn_acct_mock("200 OK", r#"{"code":0,"data":{"uid":"u-ok","nickname":"Alice"}}"#);
        let (uid, data) = tauri::async_runtime::block_on(fetch_account_profile_at(
            &client,
            &ok_url,
            "https://www.workbuddy.ai",
            "www.workbuddy.ai",
            true,
            "tok-1",
        ))
        .unwrap();
        let _ = h_ok.join();
        assert_eq!(uid, "u-ok");
        assert_eq!(data["nickname"], "Alice");
    }

    #[test]
    fn manual_refresh_validator_rejects_non_2xx_and_invalid_payloads() {
        assert!(wb2a_kernel::auth::validate_refresh_response(
            500,
            &json!({"code": 0, "data": {"accessToken": "tok"}})
        )
        .is_err());
        assert!(wb2a_kernel::auth::validate_refresh_response(
            200,
            &json!({"code": 0, "data": null})
        )
        .is_err());
        assert!(wb2a_kernel::auth::validate_refresh_response(
            200,
            &json!({"code": 0, "data": {"expiresIn": 3600}})
        )
        .is_err());
        assert!(wb2a_kernel::auth::validate_refresh_response(
            200,
            &json!({"code": 0, "data": {"accessToken": "tok-fresh"}})
        )
        .is_ok());
    }

    #[test]
    fn manual_refresh_uses_kernel_headers_and_matches_cn_intl_contracts() {
        let src = include_str!("auth.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or(src);
        let refresh_start = production
            .find("pub async fn accounts_refresh_token")
            .expect("缺少 accounts_refresh_token");
        let refresh = &production[refresh_start..];
        assert!(
            !refresh.contains("workbuddy2api/2.0"),
            "手动刷新不应硬编码旧 UA workbuddy2api/2.0"
        );
        assert!(
            refresh.contains("refresh_headers_for_account("),
            "手动刷新必须复用内核 Header 构造链路"
        );

        let cn_hdrs = build_manual_refresh_headers(
            &json!({"accessToken": "at-cn", "domain": "www.codebuddy.cn"}),
            &json!({"uid": "u-cn", "enterpriseId": "ent-1"}),
            "rt-cn",
            Some("dev-cn"),
        );
        assert_eq!(cn_hdrs.get("x-domain").unwrap(), "www.codebuddy.cn");
        assert_eq!(cn_hdrs.get("x-enterprise-id").unwrap(), "ent-1");
        assert_eq!(cn_hdrs.get("x-tenant-id").unwrap(), "ent-1");
        assert_eq!(cn_hdrs.get("x-refresh-token").unwrap(), "rt-cn");
        assert_eq!(cn_hdrs.get("x-auth-refresh-source").unwrap(), "plugin");
        assert_eq!(cn_hdrs.get("x-device-token").unwrap(), "dev-cn");
        assert!(cn_hdrs
            .get("user-agent")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("CodeBuddy/"));

        let intl_hdrs = build_manual_refresh_headers(
            &json!({"accessToken": "at-intl", "domain": "www.workbuddy.ai"}),
            &json!({"uid": "u-intl"}),
            "rt-intl",
            Some("dev-intl"),
        );
        assert_eq!(intl_hdrs.get("x-domain").unwrap(), "www.workbuddy.ai");
        assert_eq!(intl_hdrs.get("x-no-enterprise-id").unwrap(), "1");
        assert_eq!(intl_hdrs.get("origin").unwrap(), "https://www.workbuddy.ai");
        assert_eq!(intl_hdrs.get("referer").unwrap(), "https://www.workbuddy.ai/");
        assert_eq!(intl_hdrs.get("x-refresh-token").unwrap(), "rt-intl");
        assert_eq!(intl_hdrs.get("x-device-token").unwrap(), "dev-intl");
        assert!(intl_hdrs
            .get("user-agent")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("WorkBuddy/"));
    }

    #[test]
    fn oauth_device_token_attaches_when_present_and_skips_account_endpoint() {
        let client = reqwest::Client::new();
        let req_with = apply_optional_device_token(
            client.get("http://127.0.0.1/v2/plugin/auth/token"),
            Some("  v3:oauth-tok  "),
        )
        .build()
        .unwrap();
        assert_eq!(
            req_with.headers().get("x-device-token").and_then(|v| v.to_str().ok()),
            Some("v3:oauth-tok")
        );

        let req_empty = apply_optional_device_token(
            client.get("http://127.0.0.1/v2/plugin/auth/token"),
            Some("   "),
        )
        .build()
        .unwrap();
        assert!(req_empty.headers().get("x-device-token").is_none());

        let src = include_str!("auth.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or(src);
        let begin_start = production.find("pub async fn auth_begin").expect("缺少 auth_begin");
        let poll_start = production.find("pub async fn auth_poll").expect("缺少 auth_poll");
        let acct_marker = production[poll_start..]
            .find("let acct_url =")
            .map(|i| poll_start + i)
            .expect("缺少 acct_url");
        let acct_end = production[acct_marker..]
            .find("// 多账号管理")
            .map(|i| acct_marker + i)
            .expect("缺少 auth_poll 结束边界");
        assert!(production[begin_start..poll_start].contains("apply_optional_device_token("));
        assert!(production[poll_start..acct_marker].contains("apply_optional_device_token("));
        assert!(!production[acct_marker..acct_end].contains("x-device-token"));
        assert!(!production[acct_marker..acct_end].contains("apply_optional_device_token("));
    }

    #[test]
    fn oauth_region_routes_cn_intl_and_imports_clean_desktop_session() {
        assert_eq!(
            oauth_origin_and_domain(None),
            (wb2a_types::UPSTREAM_BASE_CN, CN_DOMAIN, false)
        );
        assert_eq!(
            oauth_origin_and_domain(Some("cn")),
            (wb2a_types::UPSTREAM_BASE_CN, CN_DOMAIN, false)
        );
        assert_eq!(
            oauth_origin_and_domain(Some("intl")),
            (wb2a_types::UPSTREAM_BASE_INTL, INTL_DOMAIN, true)
        );
        assert_eq!(
            oauth_origin_and_domain(Some("GLOBAL")),
            (wb2a_types::UPSTREAM_BASE_INTL, INTL_DOMAIN, true)
        );

        let mut intl_auth = json!({ "accessToken": "tok-1" });
        ensure_auth_domain(&mut intl_auth, INTL_DOMAIN, true);
        assert_eq!(intl_auth["domain"], INTL_DOMAIN);
        assert_eq!(intl_auth["realm"], "global");
        assert_eq!(resolve_account_domain(Some(&intl_auth)), (INTL_DOMAIN.to_string(), true));

        let desktop_raw = json!({
            "account": { "uid": "intl-u1", "nickname": "IntlUser" },
            "auth": { "accessToken": "plain-tok" },
            "accounts": [{ "stale": true }],
            "allAccounts": [{ "stale": true }]
        })
        .to_string();
        let (uid, cleaned) =
            extract_clean_desktop_session(&desktop_raw, INTL_DOMAIN, true).unwrap();
        assert_eq!(uid, "intl-u1");
        assert!(cleaned.get("accounts").is_none());
        assert!(cleaned.get("allAccounts").is_none());
        assert_eq!(cleaned.pointer("/auth/domain").and_then(|v| v.as_str()), Some(INTL_DOMAIN));
        assert_eq!(cleaned.pointer("/auth/realm").and_then(|v| v.as_str()), Some("global"));

        let missing_tok = json!({ "account": { "uid": "u2" }, "auth": {} }).to_string();
        assert!(extract_clean_desktop_session(&missing_tok, CN_DOMAIN, false).is_err());

        // 同 uid 多份桌面端凭据须择新，且绝不以较旧/同代桌面凭据覆盖 accounts.json 中健康的新会话
        let stale_cn = json!({
            "account": { "uid": "cn-u1" },
            "auth": { "accessToken": "old-tok", "lastRefreshTime": 1000, "expiresAt": 2000 }
        });
        let fresh_cn = json!({
            "account": { "uid": "cn-u1" },
            "auth": { "accessToken": "new-tok", "lastRefreshTime": 2000, "expiresAt": 3000 }
        });
        let revoked_cn = json!({
            "account": { "uid": "cn-u1" },
            "auth": { "accessToken": "dead-tok", "lastRefreshTime": 9000, "expiresAt": 9999, "invalidReason": "revoked" }
        });
        let picked = pick_freshest_desktop_sessions(vec![
            ("cn-u1".into(), stale_cn.clone()),
            ("cn-u1".into(), fresh_cn.clone()),
        ]);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].1.pointer("/auth/accessToken").and_then(|v| v.as_str()), Some("new-tok"));
        assert!(!should_replace_existing_session(Some(&fresh_cn), &stale_cn));
        assert!(!should_replace_existing_session(Some(&fresh_cn), &fresh_cn));
        assert!(should_replace_existing_session(Some(&stale_cn), &fresh_cn));
        assert!(should_replace_existing_session(Some(&revoked_cn), &stale_cn));
        assert!(should_replace_existing_session(None, &fresh_cn));

        // 国际版凭据解密失败且国内版为同代旧会话时，绝不静默返回 Ok([])（误报“未发现更新”）
        let mut st = super::super::shared::AccountsState {
            active_uid: "cn-u1".into(),
            accounts: std::collections::HashMap::from([("cn-u1".into(), fresh_cn.clone())]),
        };
        let errs = vec!["workbuddy-desktop-ai.info: 无法读取桌面端加密凭据".to_string()];
        let (items, changed, err) = finalize_desktop_import(
            &mut st,
            vec![("cn-u1".into(), stale_cn.clone())],
            &errs,
            5000,
        );
        assert!(items.is_empty());
        assert!(!changed);
        let msg = err.expect("partial decryption failure must not be swallowed");
        assert!(msg.contains("workbuddy-desktop-ai.info"));

        // 一方成功写入、另一方解密失败时，保留有效写入并仍回报错误
        let mut st2 = super::super::shared::AccountsState::default();
        let (items2, changed2, err2) = finalize_desktop_import(
            &mut st2,
            vec![("cn-u1".into(), fresh_cn.clone())],
            &errs,
            5000,
        );
        assert_eq!(items2.len(), 1);
        assert!(changed2);
        assert!(err2.unwrap().contains("已导入 1 个账号"));
    }

    #[test]
    fn refresh_failure_detail_with_headers_appends_www_authenticate_when_present() {
        let empty = reqwest::header::HeaderMap::new();
        assert_eq!(
            format_refresh_failure_detail_with_headers(401, "Unauthorized", &empty),
            format_refresh_failure_detail(401, "Unauthorized")
        );

        let mut hdrs = reqwest::header::HeaderMap::new();
        hdrs.insert(
            reqwest::header::WWW_AUTHENTICATE,
            reqwest::header::HeaderValue::from_static(
                r#"Bearer error="invalid_token", error_description="token expired""#,
            ),
        );
        let with_hdr = format_refresh_failure_detail_with_headers(
            401,
            r#"{"code":401,"msg":"expired"}"#,
            &hdrs,
        );
        assert!(with_hdr.contains("HTTP 401"));
        assert!(with_hdr.contains("WWW-Authenticate"));
        assert!(with_hdr.contains("token expired"));
    }

    #[test]
    fn desktop_import_candidates_includes_migrated_ai_edition_paths() {
        let norm: Vec<String> = desktop_import_candidates()
            .into_iter()
            .map(|(p, _, _)| p.to_string_lossy().replace('\\', "/").to_ascii_lowercase())
            .collect();
        assert!(
            norm.iter().any(|s| s.ends_with("/.workbuddy/auth/workbuddy-desktop-ai.info")),
            "missing ~/.workbuddy/auth/workbuddy-desktop-ai.info in {norm:?}"
        );
        assert!(
            norm.iter().any(|s| s.ends_with("/codebuddyextension/data/public/auth/workbuddy-desktop-ai.info")),
            "missing CodeBuddyExtension/.../workbuddy-desktop-ai.info in {norm:?}"
        );
        // Verify BOM stripping in read_desktop_info_with_retry.
        let tmp = std::env::temp_dir().join(format!("wb2a_auth_bom_{}", std::process::id()));
        let _ = std::fs::write(&tmp, "\u{feff}{\"ok\":true}");
        assert_eq!(
            read_desktop_info_with_retry(&tmp, 2, std::time::Duration::ZERO).as_deref(),
            Ok("{\"ok\":true}")
        );
        let _ = std::fs::remove_file(&tmp);
    }
}

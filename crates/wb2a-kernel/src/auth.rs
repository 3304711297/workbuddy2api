//! Multi-account credential loading, `$wbEncrypted` at-rest decryption, singleflight refresh, and headers.

use crate::storage::{
    file_sig, now_epoch_ms, sanitize_log_text, truncate_text, KernelPaths, LogLevel, StorageService,
};
use crate::turing::TuringTokenProvider;
use parking_lot::Mutex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use wb2a_atrest::decrypt_session_secrets;
use wb2a_types::accounts::{is_intl_domain, upstream_base_for, UPSTREAM_BASE_INTL};
use wb2a_types::fs_util::{
    acquire_cross_process_file_lock, atomic_write_secret_file, env_compat_sidecar,
    read_text_strip_bom, CrossProcessFileLock,
};

const DEFAULT_DOMAIN: &str = "www.codebuddy.cn";
const INTL_DOMAIN: &str = "www.workbuddy.ai";
const DEFAULT_UA_CN: &str = "CLI/2.63.2 CodeBuddy/2.63.2";
const DEFAULT_UA_INTL: &str = "WorkBuddy/5.5.2 WorkBuddy AI/5.5.2 CLI/5.5.2";

pub fn user_agent_for(domain: Option<&str>, ua_override: Option<&str>) -> String {
    if let Some(ov) = ua_override.map(str::trim).filter(|s| !s.is_empty()) {
        return ov.to_owned();
    }
    if let Some(env_ua) = env_compat_sidecar("USER_AGENT") {
        let trimmed = env_ua.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if domain.is_some_and(is_intl_domain) {
        DEFAULT_UA_INTL.to_owned()
    } else {
        DEFAULT_UA_CN.to_owned()
    }
}

/// Build the full upstream request header map for CN/Global accounts.
pub fn build_upstream_headers(
    auth: &Value,
    account: &Value,
    ua_override: Option<&str>,
    device_token: Option<&str>,
) -> HeaderMap {
    let base = upstream_base_for(auth);
    let intl = base == UPSTREAM_BASE_INTL;
    let domain = auth
        .get("domain")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(if intl { INTL_DOMAIN } else { DEFAULT_DOMAIN });
    let ua = user_agent_for(Some(domain), ua_override);
    let access_tok = auth.get("accessToken").and_then(Value::as_str).unwrap_or("");
    let uid = account.get("uid").and_then(Value::as_str).unwrap_or("");
    let ent = account.get("enterpriseId").and_then(Value::as_str).unwrap_or("");

    let mut map = HeaderMap::new();
    let insert = |m: &mut HeaderMap, k: &'static str, v: &str| {
        if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            m.insert(hn, hv);
        }
    };
    insert(&mut map, "content-type", "application/json");
    insert(&mut map, "accept", "application/json");
    insert(&mut map, "authorization", &format!("Bearer {access_tok}"));
    insert(&mut map, "x-user-id", uid);
    insert(&mut map, "x-domain", domain);
    insert(&mut map, "user-agent", &ua);
    if intl {
        insert(&mut map, "x-no-enterprise-id", "1");
        insert(&mut map, "origin", UPSTREAM_BASE_INTL);
        insert(&mut map, "referer", &format!("{UPSTREAM_BASE_INTL}/"));
    } else {
        insert(&mut map, "x-enterprise-id", ent);
        insert(&mut map, "x-tenant-id", ent);
    }
    if let Some(dev_tok) = device_token.filter(|s| !s.is_empty()) {
        insert(&mut map, "x-device-token", dev_tok);
    }
    map
}

/// Build token-refresh request headers, adding `x-refresh-token` and `x-auth-refresh-source`.
pub fn build_refresh_headers(
    auth: &Value,
    account: &Value,
    refresh_token: &str,
    ua_override: Option<&str>,
    device_token: Option<&str>,
) -> HeaderMap {
    let mut headers = build_upstream_headers(auth, account, ua_override, device_token);
    if let Ok(hv) = HeaderValue::from_str(refresh_token) {
        headers.insert("x-refresh-token", hv);
    }
    headers.insert("x-auth-refresh-source", HeaderValue::from_static("plugin"));
    headers
}

pub fn auth_is_expired(auth: &Value) -> bool {
    let expires_at = auth.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
    (now_epoch_ms() as f64) >= (expires_at - 60_000.0)
}

pub fn auth_still_valid_now(auth: &Value) -> bool {
    let Some(map) = auth.as_object() else {
        return false;
    };
    let has_tok = map
        .get("token")
        .or_else(|| map.get("accessToken"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if !has_tok {
        return false;
    }
    let exp_ms = map.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
    exp_ms > (now_epoch_ms() as f64)
}

pub fn credential_readiness(session: &Value) -> u8 {
    let Some(auth) = session.get("auth").filter(|v| v.as_object().is_some_and(|m| !m.is_empty())) else {
        return 1;
    };
    if auth.get("invalidReason").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
        return 2;
    }
    let has_tok = auth
        .get("token")
        .or_else(|| auth.get("accessToken"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if has_tok && !auth_is_expired(auth) {
        return 0;
    }
    let has_rt = auth
        .get("refreshToken")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if has_rt {
        let ref_exp = auth
            .get("refreshExpiresAt")
            .or_else(|| auth.get("refresh_expires_at"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if ref_exp > 0.0 && (now_epoch_ms() as f64) >= ref_exp {
            return 2;
        }
        return 1;
    }
    2
}

pub fn is_valid_auth_json(path: &Path) -> bool {
    let Ok(raw) = read_text_strip_bom(path) else {
        return false;
    };
    let trimmed = raw.trim();
    if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
        return false;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    map.contains_key("auth") || map.contains_key("accessToken") || map.contains_key("token")
}

pub fn find_auth_file(paths: &KernelPaths) -> Option<PathBuf> {
    for d in &paths.auth_dirs {
        if !d.is_dir() {
            continue;
        }
        let desktop_info = d.join("workbuddy-desktop.info");
        if desktop_info.is_file() && is_valid_auth_json(&desktop_info) {
            return Some(desktop_info);
        }
        if let Ok(entries) = std::fs::read_dir(d) {
            let mut info_files: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("info"))
                .collect();
            info_files.sort();
            for f in info_files {
                let name = f.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if name.starts_with('.') || name.starts_with('_') || name.ends_with(".tmp") || name.ends_with(".bak") {
                    continue;
                }
                if is_valid_auth_json(&f) {
                    return Some(f);
                }
            }
        }
    }
    None
}

fn session_token_fp(sess: &Value) -> (String, String) {
    let Some(auth) = sess.get("auth").and_then(Value::as_object) else {
        return (String::new(), String::new());
    };
    let at_val = auth.get("accessToken").or_else(|| auth.get("token"));
    let rt_val = auth.get("refreshToken");
    let fmt = |v: Option<&Value>| match v {
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
        None => String::new(),
    };
    (fmt(at_val), fmt(rt_val))
}

fn refresh_dead_kind(data: &Value) -> &'static str {
    let text = match data {
        Value::String(s) => s.to_ascii_lowercase(),
        other => serde_json::to_string(other).unwrap_or_default().to_ascii_lowercase(),
    };
    for (needle, kind) in [
        ("revoked", "revoked"),
        ("expired", "expired"),
        ("invalid_grant", "invalid_grant"),
        ("12153", "12153"),
        ("<html", "gateway_html"),
    ] {
        if text.contains(needle) {
            return kind;
        }
    }
    if data.is_string() { "non_json" } else { "unknown" }
}

fn is_definitive_refresh_dead(status: u16, data: &Value) -> bool {
    let Some(map) = data.as_object() else {
        return false;
    };
    if map.get("code").and_then(Value::as_i64) == Some(0) && map.get("data").is_some() {
        return false;
    }
    let kind = refresh_dead_kind(data);
    matches!(kind, "revoked" | "expired" | "invalid_grant" | "12153") || status == 401
}

fn refresh_failure_detail(status: u16, data: &Value) -> String {
    let kind = refresh_dead_kind(data);
    if let Some(map) = data.as_object() {
        let code = map.get("code").map(|v| v.to_string()).unwrap_or_else(|| "None".into());
        let msg = map.get("msg").and_then(Value::as_str).map(|s| s.to_owned()).unwrap_or_else(|| data.to_string());
        format!("HTTP {status}，code={code}，kind={kind}：{msg}")
    } else {
        let shape = if data.is_string() { "非 JSON 响应" } else { "响应不是 JSON 对象" };
        let raw = truncate_text(&sanitize_log_text(&data.to_string()), 120);
        format!("HTTP {status}，kind={kind}（{shape}）：{raw}")
    }
}

#[derive(Default)]
struct AccountsCacheState {
    sig: Option<(u128, u64)>,
    active_uid: String,
    accounts: HashMap<String, Value>,
    token_fp: HashMap<String, (String, String)>,
}

#[derive(Default)]
struct ActiveSessionCache {
    mtime_max: u128,
    cached: Option<Value>,
}

#[derive(Debug)]
struct RefreshError {
    msg: String,
    fatal: bool,
}

pub struct CredentialManager {
    storage: Arc<StorageService>,
    turing: Arc<TuringTokenProvider>,
    legacy_info_path: Option<PathBuf>,
    client: reqwest::Client,
    accounts_lock: Mutex<()>,
    accounts_cache: Mutex<AccountsCacheState>,
    session_cache: Mutex<ActiveSessionCache>,
    active_refresh_lock: tokio::sync::Mutex<()>,
    uid_refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    relogged_uids: Mutex<HashSet<String>>,
    atrest_key_override: Option<[u8; 32]>,
    refresh_base_override: Option<String>,
    ua_override: Option<String>,
}

impl CredentialManager {
    pub fn new(
        storage: Arc<StorageService>,
        turing: Arc<TuringTokenProvider>,
        legacy_info_path: Option<PathBuf>,
    ) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            storage,
            turing,
            legacy_info_path,
            client,
            accounts_lock: Mutex::new(()),
            accounts_cache: Mutex::new(AccountsCacheState::default()),
            session_cache: Mutex::new(ActiveSessionCache::default()),
            active_refresh_lock: tokio::sync::Mutex::new(()),
            uid_refresh_locks: Mutex::new(HashMap::new()),
            relogged_uids: Mutex::new(HashSet::new()),
            atrest_key_override: None,
            refresh_base_override: None,
            ua_override: None,
        }
    }

    pub fn with_test_overrides(
        mut self,
        atrest_key: Option<[u8; 32]>,
        refresh_base: Option<String>,
        ua_override: Option<String>,
    ) -> Self {
        self.atrest_key_override = atrest_key;
        self.refresh_base_override = refresh_base;
        self.ua_override = ua_override;
        self
    }

    fn get_uid_lock(&self, uid: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.uid_refresh_locks.lock();
        Arc::clone(
            locks
                .entry(uid.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn decrypt_session(&self, mut session: Value) -> Result<Value, String> {
        decrypt_session_secrets(&mut session, self.atrest_key_override.as_ref())
            .map_err(|e| format!("桌面端加密凭据解密失败：{e}"))?;
        Ok(session)
    }

    pub fn take_relogged_uids(&self) -> Vec<String> {
        let mut set = self.relogged_uids.lock();
        set.drain().collect()
    }

    pub fn read_all_accounts(&self, force: bool) -> (String, HashMap<String, Value>) {
        let acc_path = self.storage.paths().accounts_file();
        if !acc_path.is_file() {
            let mut cache = self.accounts_cache.lock();
            cache.sig = None;
            cache.active_uid.clear();
            cache.accounts.clear();
            cache.token_fp.clear();
            return (String::new(), HashMap::new());
        }
        let _file_guard = match self.lock_accounts_file() {
            Ok(guard) => guard,
            Err(e) => {
                self.storage.write_log(LogLevel::Info, &format!("[auth] {e}"));
                let cache = self.accounts_cache.lock();
                return (cache.active_uid.clone(), cache.accounts.clone());
            }
        };
        let Some(sig) = file_sig(&acc_path) else {
            let mut cache = self.accounts_cache.lock();
            cache.sig = None;
            cache.active_uid.clear();
            cache.accounts.clear();
            cache.token_fp.clear();
            return (String::new(), HashMap::new());
        };
        {
            let cache = self.accounts_cache.lock();
            if !force && cache.sig == Some(sig) && !cache.accounts.is_empty() {
                return (cache.active_uid.clone(), cache.accounts.clone());
            }
        }
        if let Ok(raw) = read_text_strip_bom(&acc_path) {
            if let Ok(Value::Object(cfg)) = serde_json::from_str::<Value>(&raw) {
                let active_uid = cfg
                    .get("active_uid")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut accounts = HashMap::new();
                if let Some(acc_obj) = cfg.get("accounts").and_then(Value::as_object) {
                    let mut next_fp = HashMap::new();
                    let prev_fp = { self.accounts_cache.lock().token_fp.clone() };
                    for (u, sess) in acc_obj {
                        let fp = session_token_fp(sess);
                        if let Some(prev) = prev_fp.get(u) {
                            if prev != &fp && (!fp.0.is_empty() || !fp.1.is_empty()) {
                                self.relogged_uids.lock().insert(u.clone());
                            }
                        }
                        next_fp.insert(u.clone(), fp);
                        let decrypted = self.decrypt_session(sess.clone()).unwrap_or_else(|_| sess.clone());
                        accounts.insert(u.clone(), decrypted);
                    }
                    let mut cache = self.accounts_cache.lock();
                    cache.token_fp = next_fp;
                    cache.active_uid = active_uid.clone();
                    cache.accounts = accounts.clone();
                    cache.sig = Some(sig);
                    return (active_uid, accounts);
                }
            }
        }
        let cache = self.accounts_cache.lock();
        (cache.active_uid.clone(), cache.accounts.clone())
    }

    fn lock_accounts_file(
        &self,
    ) -> Result<(CrossProcessFileLock, parking_lot::MutexGuard<'_, ()>), String> {
        let acc_path = self.storage.paths().accounts_file();
        let in_process = self.accounts_lock.lock();
        let cross_process = acquire_cross_process_file_lock(&acc_path).map_err(|e| {
            format!(
                "锁定 accounts.json 失败 ({}.lock): {e}",
                acc_path.display()
            )
        })?;
        // Tuple elements drop in declaration order: OS lock drops before in-process mutex.
        Ok((cross_process, in_process))
    }

    fn read_raw_active_session(&self) -> Result<Value, String> {
        let acc_path = self.storage.paths().accounts_file();
        if acc_path.is_file() {
            let raw_opt = {
                let _guard = self.lock_accounts_file()?;
                read_text_strip_bom(&acc_path).ok()
            };
            if let Some(raw) = raw_opt {
                if let Ok(Value::Object(cfg)) = serde_json::from_str::<Value>(&raw) {
                    if let Some(accounts) = cfg.get("accounts").and_then(Value::as_object) {
                        let active_uid = cfg.get("active_uid").and_then(Value::as_str).unwrap_or("");
                        if active_uid.is_empty() {
                            return Err("无可用凭据：accounts.json 缺少 active_uid 或 accounts 结构（已阻止回退读取遗留 .info）".into());
                        }
                        let Some(sess) = accounts.get(active_uid) else {
                            return Err(format!("无可用凭据：accounts.json 中不存在活跃账号 {active_uid} 的会话"));
                        };
                        return self.decrypt_session(sess.clone());
                    }
                }
            }
        }
        let Some(ref legacy) = self.legacy_info_path else {
            return Err("无可用凭据：accounts.json 缺少有效活跃会话，且未找到 legacy .info 文件".into());
        };
        let raw = read_text_strip_bom(legacy).map_err(|e| format!("读取 auth 凭据失败: {e}"))?;
        let val = serde_json::from_str::<Value>(&raw).map_err(|e| format!("解析 auth 凭据失败: {e}"))?;
        self.decrypt_session(val)
    }

    pub fn peek_active_session(&self) -> Result<Value, String> {
        let mut max_mt = 0u128;
        let acc_p = self.storage.paths().accounts_file();
        if let Some((mt, _)) = file_sig(&acc_p) {
            max_mt = max_mt.max(mt);
        }
        if let Some(ref leg) = self.legacy_info_path {
            if let Some((mt, _)) = file_sig(leg) {
                max_mt = max_mt.max(mt);
            }
        }
        {
            let guard = self.session_cache.lock();
            if guard.cached.is_some() && guard.mtime_max == max_mt {
                if let Some(ref v) = guard.cached {
                    return Ok(v.clone());
                }
            }
        }
        let loaded = self.read_raw_active_session()?;
        let mut guard = self.session_cache.lock();
        guard.cached = Some(loaded.clone());
        guard.mtime_max = max_mt;
        Ok(loaded)
    }

    pub fn get_active_uid(&self) -> String {
        self.peek_active_session()
            .ok()
            .and_then(|s| s.get("account").and_then(|a| a.get("uid")).and_then(Value::as_str).map(ToOwned::to_owned))
            .unwrap_or_default()
    }

    pub fn list_all_accounts(&self) -> Vec<(String, Value)> {
        let (_, accounts) = self.read_all_accounts(false);
        if accounts.is_empty() && self.legacy_info_path.is_some() && !self.accounts_file_is_managed() {
            if let Ok(s) = self.peek_active_session() {
                let uid = s
                    .get("account")
                    .and_then(|a| a.get("uid"))
                    .and_then(Value::as_str)
                    .filter(|u| !u.is_empty())
                    .unwrap_or("default")
                    .to_owned();
                return vec![(uid, s)];
            }
        }
        accounts.into_iter().collect()
    }

    fn accounts_file_is_managed(&self) -> bool {
        let p = self.storage.paths().accounts_file();
        if !p.is_file() {
            return false;
        }
        let _guard = match self.lock_accounts_file() {
            Ok(g) => g,
            Err(e) => {
                self.storage.write_log(LogLevel::Info, &format!("[auth] {e}"));
                // accounts.json 已存在但加锁失败时按受管模式 fail-closed，禁止静默回退到 legacy .info。
                return true;
            }
        };
        read_text_strip_bom(&p)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .is_some_and(|v| v.get("accounts").is_some_and(Value::is_object))
    }

    pub fn switch_active_account(&self, uid: &str) -> bool {
        let acc_path = self.storage.paths().accounts_file();
        if !acc_path.is_file() {
            return false;
        }
        let ok = {
            let _guard = match self.lock_accounts_file() {
                Ok(g) => g,
                Err(e) => {
                    self.storage
                        .write_log(LogLevel::Info, &format!("[auth] 切换活跃账号失败：{e}"));
                    return false;
                }
            };
            if !acc_path.is_file() {
                return false;
            }
            let Ok(raw) = read_text_strip_bom(&acc_path) else {
                return false;
            };
            let Ok(mut cfg) = serde_json::from_str::<Value>(&raw) else {
                return false;
            };
            let exists = cfg
                .get("accounts")
                .and_then(Value::as_object)
                .is_some_and(|a| a.contains_key(uid));
            if !exists {
                return false;
            }
            if let Some(obj) = cfg.as_object_mut() {
                obj.insert("active_uid".into(), Value::String(uid.to_owned()));
            }
            let Ok(text) = serde_json::to_string_pretty(&cfg) else {
                return false;
            };
            if atomic_write_secret_file(&acc_path, &text).is_err() {
                return false;
            }
            self.accounts_cache.lock().sig = None;
            true
        };
        if ok {
            let mut sc = self.session_cache.lock();
            sc.cached = self.read_raw_active_session().ok();
            sc.mtime_max = file_sig(&self.storage.paths().accounts_file()).map(|s| s.0).unwrap_or(0);
        }
        ok
    }

    fn set_invalid_reason(&self, uid: &str, detail: Option<&str>) {
        if uid.is_empty() {
            return;
        }
        let acc_path = self.storage.paths().accounts_file();
        if !acc_path.is_file() {
            return;
        }
        let _guard = match self.lock_accounts_file() {
            Ok(g) => g,
            Err(e) => {
                self.storage.write_log(
                    LogLevel::Info,
                    &format!("[auth] 记录账号 {uid} 失效原因失败：{e}"),
                );
                return;
            }
        };
        if !acc_path.is_file() {
            return;
        }
        let Ok(raw) = read_text_strip_bom(&acc_path) else {
            return;
        };
        let Ok(mut cfg) = serde_json::from_str::<Value>(&raw) else {
            return;
        };
        let Some(acc_obj) = cfg
            .get_mut("accounts")
            .and_then(Value::as_object_mut)
            .and_then(|a| a.get_mut(uid))
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        let auth_val = acc_obj
            .entry("auth".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(auth_map) = auth_val.as_object_mut() else {
            return;
        };
        match detail {
            None => {
                if auth_map.remove("invalidReason").is_none() {
                    return;
                }
            }
            Some(msg) => {
                if auth_map.get("invalidReason").and_then(Value::as_str) == Some(msg) {
                    return;
                }
                auth_map.insert("invalidReason".into(), Value::String(msg.to_owned()));
            }
        }
        if let Ok(text) = serde_json::to_string_pretty(&cfg) {
            if atomic_write_secret_file(&acc_path, &text).is_ok() {
                self.accounts_cache.lock().sig = None;
                self.session_cache.lock().cached = None;
            }
        }
    }

    fn save_refreshed_auth(&self, target_uid: &str, new_auth: &Value) -> Result<(), String> {
        let _guard = self.lock_accounts_file()?;
        let acc_path = self.storage.paths().accounts_file();
        let mut active_uid = String::new();
        let mut wrote_managed = false;
        if acc_path.is_file() {
            let raw = read_text_strip_bom(&acc_path).map_err(|e| format!("读 accounts.json 失败: {e}"))?;
            let mut cfg = serde_json::from_str::<Value>(&raw).map_err(|e| format!("解析 accounts.json 失败: {e}"))?;
            active_uid = cfg.get("active_uid").and_then(Value::as_str).unwrap_or("").to_owned();
            let accounts = cfg
                .get_mut("accounts")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| "accounts.json 缺少 accounts 字段".to_owned())?;
            if target_uid.is_empty() {
                return Err("写回刷新凭据失败：缺少 target_uid（已阻止回退覆盖 active_uid）".to_owned());
            }
            let entry = accounts
                .get_mut(target_uid)
                .and_then(Value::as_object_mut)
                .ok_or_else(|| format!("accounts.json 缺少目标账号 {target_uid}（已阻止回退覆盖 active_uid）"))?;
            entry.insert("auth".into(), new_auth.clone());
            let text = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
            atomic_write_secret_file(&acc_path, &text).map_err(|e| format!("写入真源 accounts.json 失败：{e}"))?;
            self.accounts_cache.lock().sig = None;
            wrote_managed = true;
        }
        let should_sync_legacy =
            !wrote_managed || (!active_uid.is_empty() && target_uid == active_uid);
        if should_sync_legacy {
            if let Some(ref legacy) = self.legacy_info_path {
                if let Ok(raw) = read_text_strip_bom(legacy) {
                    if let Ok(mut s) = serde_json::from_str::<Value>(&raw) {
                        let legacy_uid = s
                            .get("account")
                            .and_then(|a| a.get("uid"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let legacy_matches = legacy_uid.is_empty()
                            || target_uid.is_empty()
                            || legacy_uid == target_uid;
                        if legacy_matches {
                            if let Some(obj) = s.as_object_mut() {
                                obj.insert("auth".into(), new_auth.clone());
                                if let Ok(text) = serde_json::to_string_pretty(&s) {
                                    let _ = atomic_write_secret_file(legacy, &text);
                                }
                            }
                        }
                    }
                }
            }
        }
        self.session_cache.lock().cached = None;
        Ok(())
    }

    pub async fn build_headers_for(&self, auth: &Value, account: &Value) -> HeaderMap {
        let dev_tok = self.turing.get_token().await;
        build_upstream_headers(auth, account, self.ua_override.as_deref(), dev_tok.as_deref())
    }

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
        let dev_tok = self.turing.get_token().await;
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
        let raw_text = resp.text().await.unwrap_or_default();
        let data = serde_json::from_str::<Value>(&raw_text).unwrap_or(Value::String(raw_text));
        let ok_code = data.get("code").and_then(Value::as_i64) == Some(0);
        let new_data = data.get("data").filter(|d| d.is_object());
        if !ok_code || new_data.is_none() {
            let kind = refresh_dead_kind(&data);
            let detail = refresh_failure_detail(status, &data);
            if is_definitive_refresh_dead(status, &data) {
                self.set_invalid_reason(target_uid, Some(&detail));
            }
            let fatal = matches!(status, 400 | 401 | 403)
                || matches!(kind, "revoked" | "expired" | "invalid_grant" | "12153");
            return Err(RefreshError {
                msg: format!("刷新 token 失败（{detail}）"),
                fatal,
            });
        }

        let mut new_auth = new_data.cloned().unwrap_or_default();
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
        let (_, accounts) = self.read_all_accounts(false);
        let Some(mut sess) = accounts.get(uid).cloned() else {
            return self.get_headers().await;
        };
        let mut auth = sess.get("auth").cloned().unwrap_or(Value::Null);
        let expires_at = auth.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
        if expires_at > 0.0 && auth_is_expired(&auth) {
            let _ = self.refresh_session_tokens(uid, &sess, false).await;
            let (_, updated) = self.read_all_accounts(false);
            if let Some(fresh) = updated.get(uid) {
                sess = fresh.clone();
                auth = sess.get("auth").cloned().unwrap_or(Value::Null);
            }
        }
        let acct = sess.get("account").cloned().unwrap_or(Value::Null);
        Ok(self.build_headers_for(&auth, &acct).await)
    }

    async fn refresh_session_tokens(&self, uid: &str, sess: &Value, force: bool) -> Result<(), String> {
        let lock = self.get_uid_lock(uid);
        let _guard = lock.lock().await;
        let old_lr = sess
            .get("auth")
            .and_then(|a| a.get("lastRefreshTime"))
            .and_then(Value::as_i64);
        let (_, accounts) = self.read_all_accounts(true);
        let fresh_sess = accounts.get(uid).cloned().unwrap_or_else(|| sess.clone());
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
                .map(|(_, s)| s)
        } else {
            None
        }
        .or_else(|| self.peek_active_session().ok())?;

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
            return self.get_headers_for_uid(&target_uid).await.ok();
        }

        let _guard = self.active_refresh_lock.lock().await;
        if let Err(err) = self.execute_refresh(&target_uid, &session).await {
            self.storage.write_log(LogLevel::Info, &format!("[{rid}] ⚠️ 401 刷新失败: {}", err.msg));
            return None;
        }
        if !target_uid.is_empty() {
            self.get_headers_for_uid(&target_uid).await.ok()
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

    pub async fn refresh_all_expiring(&self, threshold_secs: f64) {
        let threshold_ms = threshold_secs * 1000.0;
        let now_ms = now_epoch_ms() as f64;
        for (uid, sess) in self.list_all_accounts() {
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
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = tokio::time::sleep(interval) => {
                        cred.refresh_all_expiring(threshold_secs).await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use uuid::Uuid;
    use wb2a_atrest::{seal_frame, Framing};

    #[tokio::test]
    async fn decrypts_wb_encrypted_and_singleflights_refresh_across_concurrent_waiters() {
        let dir = std::env::temp_dir().join(format!("wb2a_auth_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = [0x42u8; 32];
        let enc_rt = seal_frame(&key, b"rt-old", Framing::Field).unwrap();
        let enc_at = seal_frame(&key, b"at-expired", Framing::Field).unwrap();

        let refresh_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&refresh_hits);
        let app = Router::new().route(
            "/v2/plugin/auth/token/refresh",
            post(move || {
                let h = Arc::clone(&hits_clone);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    Json(serde_json::json!({
                        "code": 0,
                        "data": {
                            "accessToken": "at-fresh",
                            "refreshToken": "rt-fresh",
                            "expiresIn": 3600
                        }
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let acc = serde_json::json!({
            "active_uid": "u1",
            "accounts": {
                "u1": {
                    "auth": {
                        "accessToken": enc_at,
                        "refreshToken": enc_rt,
                        "expiresAt": 1000
                    },
                    "account": {"uid": "u1", "enterpriseId": "e1", "nickname": "Alice"}
                }
            }
        });
        std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();

        let storage = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { Some("v3:tok".into()) })));
        let mgr = Arc::new(
            CredentialManager::new(storage, turing, None).with_test_overrides(
                Some(key),
                Some(format!("http://{addr}")),
                None,
            ),
        );

        let sess = mgr.get_active_session().await.unwrap();
        assert_eq!(sess["auth"]["accessToken"], "at-fresh");
        assert_eq!(refresh_hits.load(Ordering::SeqCst), 1);

        let mut tasks = Vec::new();
        for _ in 0..5 {
            let m = Arc::clone(&mgr);
            tasks.push(tokio::spawn(async move { m.recover_session_on_401("u1", "r1").await }));
        }
        for t in tasks {
            let hdrs = t.await.unwrap().expect("recovered headers");
            assert_eq!(hdrs.get("x-device-token").unwrap(), "v3:tok");
        }
        assert!(refresh_hits.load(Ordering::SeqCst) >= 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn intl_headers_and_revoked_invalid_reason_persist_while_html_does_not() {
        let dir = std::env::temp_dir().join(format!("wb2a_auth_intl_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = Router::new().route(
            "/v2/plugin/auth/token/refresh",
            post(|| async {
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"code": 12153, "msg": "invalid_grant revoked"})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let acc = serde_json::json!({
            "active_uid": "u1",
            "accounts": {
                "u1": {
                    "auth": {"accessToken": "at1", "refreshToken": "rt1", "expiresAt": 1, "domain": "www.workbuddy.ai"},
                    "account": {"uid": "u1"}
                }
            }
        });
        std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let mgr = CredentialManager::new(stor, turing, None)
            .with_test_overrides(None, Some(format!("http://{addr}")), None);

        let intl_hdrs = mgr
            .build_headers_for(&serde_json::json!({"accessToken": "a", "domain": "www.workbuddy.ai"}), &serde_json::json!({"uid": "u1"}))
            .await;
        assert_eq!(intl_hdrs.get("x-no-enterprise-id").unwrap(), "1");
        assert_eq!(intl_hdrs.get("origin").unwrap(), "https://www.workbuddy.ai");

        assert!(mgr.get_active_session().await.is_err());
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("accounts.json")).unwrap()).unwrap();
        assert!(saved["accounts"]["u1"]["auth"]["invalidReason"].as_str().unwrap().contains("12153"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_refreshed_auth_rejects_missing_or_empty_target_uid_without_clobbering_active_or_legacy() {
        let dir = std::env::temp_dir().join(format!("wb2a_auth_missing_uid_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let acc_path = dir.join("accounts.json");
        let legacy_path = dir.join("workbuddy-desktop.info");
        let acc = serde_json::json!({
            "active_uid": "u1",
            "accounts": {
                "u1": {
                    "auth": {"accessToken": "at-u1-orig", "refreshToken": "rt1"},
                    "account": {"uid": "u1"}
                }
            }
        });
        let legacy = serde_json::json!({
            "auth": {"accessToken": "at-legacy-orig", "refreshToken": "rt-leg"},
            "account": {"uid": "u1"}
        });
        std::fs::write(&acc_path, acc.to_string()).unwrap();
        std::fs::write(&legacy_path, legacy.to_string()).unwrap();

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let mgr = CredentialManager::new(stor, turing, Some(legacy_path.clone()));

        assert!(mgr
            .save_refreshed_auth("deleted-u2", &serde_json::json!({"accessToken": "rogue-1"}))
            .is_err());
        assert!(mgr
            .save_refreshed_auth("", &serde_json::json!({"accessToken": "rogue-2"}))
            .is_err());

        let saved_acc: Value = serde_json::from_str(&std::fs::read_to_string(&acc_path).unwrap()).unwrap();
        let saved_leg: Value = serde_json::from_str(&std::fs::read_to_string(&legacy_path).unwrap()).unwrap();
        assert_eq!(saved_acc["accounts"]["u1"]["auth"]["accessToken"], "at-u1-orig");
        assert_eq!(saved_leg["auth"]["accessToken"], "at-legacy-orig");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_refreshed_auth_only_updates_legacy_info_when_target_is_active_account() {
        let dir = std::env::temp_dir().join(format!("wb2a_auth_legacy_guard_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let acc_path = dir.join("accounts.json");
        let legacy_path = dir.join("workbuddy-desktop.info");
        let acc = serde_json::json!({
            "active_uid": "u1",
            "accounts": {
                "u1": {
                    "auth": {"accessToken": "at-u1-orig", "refreshToken": "rt1"},
                    "account": {"uid": "u1"}
                },
                "u2": {
                    "auth": {"accessToken": "at-u2-orig", "refreshToken": "rt2"},
                    "account": {"uid": "u2"}
                }
            }
        });
        let legacy = serde_json::json!({
            "auth": {"accessToken": "at-legacy-u1", "refreshToken": "rt1"},
            "account": {"uid": "u1"}
        });
        std::fs::write(&acc_path, acc.to_string()).unwrap();
        std::fs::write(&legacy_path, legacy.to_string()).unwrap();

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let mgr = CredentialManager::new(stor, turing, Some(legacy_path.clone()));

        // Refreshing non-active u2 must NOT overwrite active u1's workbuddy-desktop.info
        mgr.save_refreshed_auth("u2", &serde_json::json!({"accessToken": "at-u2-new", "refreshToken": "rt2"}))
            .unwrap();
        let after_u2_acc: Value = serde_json::from_str(&std::fs::read_to_string(&acc_path).unwrap()).unwrap();
        let after_u2_leg: Value = serde_json::from_str(&std::fs::read_to_string(&legacy_path).unwrap()).unwrap();
        assert_eq!(after_u2_acc["accounts"]["u2"]["auth"]["accessToken"], "at-u2-new");
        assert_eq!(after_u2_acc["accounts"]["u1"]["auth"]["accessToken"], "at-u1-orig");
        assert_eq!(after_u2_leg["auth"]["accessToken"], "at-legacy-u1");

        // Refreshing active u1 updates both accounts.json and legacy workbuddy-desktop.info
        mgr.save_refreshed_auth("u1", &serde_json::json!({"accessToken": "at-u1-new", "refreshToken": "rt1"}))
            .unwrap();
        let after_u1_acc: Value = serde_json::from_str(&std::fs::read_to_string(&acc_path).unwrap()).unwrap();
        let after_u1_leg: Value = serde_json::from_str(&std::fs::read_to_string(&legacy_path).unwrap()).unwrap();
        assert_eq!(after_u1_acc["accounts"]["u1"]["auth"]["accessToken"], "at-u1-new");
        assert_eq!(after_u1_leg["auth"]["accessToken"], "at-u1-new");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&acc_path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(&legacy_path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accounts_lock_failure_fails_closed_without_unlocked_reads_or_writes() {
        let dir = std::env::temp_dir().join(format!("wb2a_auth_lock_fail_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let acc_path = dir.join("accounts.json");
        let legacy_path = dir.join("workbuddy-desktop.info");
        let log_path = dir.join("converter.log");

        let acc_raw = serde_json::json!({
            "active_uid": "u1",
            "accounts": {
                "u1": {
                    "auth": {"accessToken": "at-u1-orig", "refreshToken": "rt1"},
                    "account": {"uid": "u1"}
                },
                "u2": {
                    "auth": {"accessToken": "at-u2-orig", "refreshToken": "rt2"},
                    "account": {"uid": "u2"}
                }
            }
        })
        .to_string();
        let legacy_raw = serde_json::json!({
            "auth": {"accessToken": "at-legacy-u1", "refreshToken": "rt1"},
            "account": {"uid": "u1"}
        })
        .to_string();
        std::fs::write(&acc_path, &acc_raw).unwrap();
        std::fs::write(&legacy_path, &legacy_raw).unwrap();

        // Create a directory at <accounts.json>.lock so OS lock acquisition fails on all platforms/privileges.
        std::fs::create_dir_all(wb2a_types::fs_util::cross_process_lock_path(&acc_path)).unwrap();

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            log_path: Some(log_path.clone()),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let mgr = CredentialManager::new(stor, turing, Some(legacy_path.clone()));

        assert!(
            mgr.read_raw_active_session().is_err(),
            "lock failure must refuse unlocked read and avoid falling back to legacy .info"
        );
        assert!(
            mgr.accounts_file_is_managed(),
            "lock failure on existing accounts.json must stay fail-closed"
        );
        assert!(
            mgr.list_all_accounts().is_empty(),
            "lock failure must not leak uncached unlocked reads or fall back to legacy .info"
        );
        assert!(
            !mgr.switch_active_account("u2"),
            "lock failure must refuse unlocked account switch"
        );
        mgr.set_invalid_reason("u1", Some("revoked"));
        assert!(
            mgr.save_refreshed_auth("u1", &serde_json::json!({"accessToken": "rogue"}))
                .is_err(),
            "lock failure must fail closed on save_refreshed_auth"
        );

        assert_eq!(std::fs::read_to_string(&acc_path).unwrap(), acc_raw);
        assert_eq!(std::fs::read_to_string(&legacy_path).unwrap(), legacy_raw);
        let log_text = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            log_text.contains("锁定 accounts.json 失败"),
            "lock failure should be explicitly logged: {log_text}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

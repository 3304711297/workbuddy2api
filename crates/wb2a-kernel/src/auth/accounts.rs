//! CredentialManager account store, cross-process locking, and desktop session decryption.

use parking_lot::Mutex;
use reqwest::header::HeaderMap;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use wb2a_atrest::decrypt_session_secrets;
use wb2a_types::fs_util::{
    acquire_cross_process_file_lock, atomic_write_secret_file, read_text_strip_bom,
    CrossProcessFileLock,
};

use crate::storage::{file_sig, sanitize_log_text, LogLevel, StorageService};
use crate::turing::TuringTokenProvider;

use super::helpers::{build_upstream_headers, session_token_fp};

#[derive(Default)]
pub(super) struct AccountsCacheState {
    pub(super) sig: Option<(u128, u64)>,
    pub(super) active_uid: String,
    pub(super) accounts: HashMap<String, Value>,
    pub(super) token_fp: HashMap<String, (String, String)>,
    pub(super) decrypt_errors: HashMap<String, String>,
}

#[derive(Default)]
pub(super) struct ActiveSessionCache {
    pub(super) mtime_max: u128,
    pub(super) cached: Option<Value>,
}

#[derive(Debug)]
pub(super) struct RefreshError {
    pub(super) msg: String,
    pub(super) fatal: bool,
}

pub struct CredentialManager {
    pub(super) storage: Arc<StorageService>,
    pub(super) turing: Arc<TuringTokenProvider>,
    pub(super) legacy_info_path: Option<PathBuf>,
    pub(super) client: reqwest::Client,
    pub(super) accounts_lock: Mutex<()>,
    pub(super) accounts_cache: Mutex<AccountsCacheState>,
    pub(super) session_cache: Mutex<ActiveSessionCache>,
    pub(super) active_refresh_lock: tokio::sync::Mutex<()>,
    pub(super) uid_refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(super) relogged_uids: Mutex<HashSet<String>>,
    pub(super) atrest_key_override: Option<[u8; 32]>,
    pub(super) refresh_base_override: Option<String>,
    pub(super) ua_override: Option<String>,
}

impl CredentialManager {
    pub fn new(
        storage: Arc<StorageService>,
        turing: Arc<TuringTokenProvider>,
        legacy_info_path: Option<PathBuf>,
    ) -> Self {
        let client = crate::upstream_prep::build_direct_http_client(Duration::from_secs(15));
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

    pub(super) fn get_uid_lock(&self, uid: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.uid_refresh_locks.lock();
        Arc::clone(
            locks
                .entry(uid.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    pub(super) fn decrypt_session(&self, mut session: Value) -> Result<Value, String> {
        decrypt_session_secrets(&mut session, self.atrest_key_override.as_ref())
            .map_err(|e| format!("桌面端加密凭据解密失败：{e}"))?;
        Ok(session)
    }

    pub fn account_decrypt_error(&self, uid: &str) -> Option<String> {
        let _ = self.read_all_accounts(false);
        self.accounts_cache.lock().decrypt_errors.get(uid).cloned()
    }

    pub fn is_account_decrypt_failed(&self, uid: &str) -> bool {
        self.account_decrypt_error(uid).is_some()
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
            cache.decrypt_errors.clear();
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
            cache.decrypt_errors.clear();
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
                    let mut next_decrypt_errors = HashMap::new();
                    let prev_fp = { self.accounts_cache.lock().token_fp.clone() };
                    for (u, sess) in acc_obj {
                        let fp = session_token_fp(sess);
                        if let Some(prev) = prev_fp.get(u) {
                            if prev != &fp && (!fp.0.is_empty() || !fp.1.is_empty()) {
                                self.relogged_uids.lock().insert(u.clone());
                            }
                        }
                        next_fp.insert(u.clone(), fp);
                        match self.decrypt_session(sess.clone()) {
                            Ok(decrypted) => {
                                accounts.insert(u.clone(), decrypted);
                            }
                            Err(err) => {
                                let safe_err = sanitize_log_text(&err);
                                let short_uid: String = u.chars().take(8).collect();
                                self.storage.write_log(
                                    LogLevel::Info,
                                    &format!(
                                        "[auth] 账号 {short_uid} 凭据解密失败，已排除出调度候选池：{safe_err}"
                                    ),
                                );
                                next_decrypt_errors.insert(u.clone(), safe_err);
                                accounts.insert(u.clone(), sess.clone());
                            }
                        }
                    }
                    let mut cache = self.accounts_cache.lock();
                    cache.token_fp = next_fp;
                    cache.decrypt_errors = next_decrypt_errors;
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

    pub(super) fn lock_accounts_file(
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

    pub(super) fn read_raw_active_session(&self) -> Result<Value, String> {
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

    /// SHA-256 8-byte hex fingerprint of the account's current access token, if readable.
    pub fn current_token_fp(&self, uid: &str) -> Option<String> {
        if uid.is_empty() {
            return None;
        }
        let (_, accs) = self.read_all_accounts(false);
        let sess = accs.get(uid)?;
        let auth = sess.get("auth")?.as_object()?;
        let tok = auth
            .get("accessToken")
            .or_else(|| auth.get("token"))
            .and_then(Value::as_str)?
            .trim();
        if tok.is_empty() || tok.starts_with("$wbEncrypted") || tok.contains("envelope") {
            return None;
        }
        Some(wb2a_atrest::sha256_hex8(tok.as_bytes()))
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

    pub(super) fn accounts_file_is_managed(&self) -> bool {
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

    pub(super) fn set_invalid_reason(&self, uid: &str, detail: Option<&str>) {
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

    pub(super) fn save_refreshed_auth(&self, target_uid: &str, new_auth: &Value) -> Result<(), String> {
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
        let intl_enabled = self
            .storage
            .load_app_settings(false)
            .get("device_token_intl")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let dev_tok = if super::helpers::should_send_device_token(auth, intl_enabled) {
            self.turing.get_token_for(super::helpers::sdk_variant_for(auth)).await
        } else {
            None
        };
        build_upstream_headers(auth, account, self.ua_override.as_deref(), dev_tok.as_deref())
    }
}

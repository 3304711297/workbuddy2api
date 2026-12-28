//! 跨域共享工具：路径与环境变量解析、多账号状态持久化。
//! 供 auth/billing/agents/proxy 等子模块复用；对兄弟子模块以 pub(super) 暴露，不对 crate 其他部分泄露。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// 路径与环境变量解析工具（禁止在业务代码里硬编码开发机绝对路径）
// 约定：环境变量覆盖 → 通用派生路径 → 原路径作最终回退（保证既有环境行为不变）
// ---------------------------------------------------------------------------

/// 读取环境变量，未设置或为空时返回 None
pub(super) use wb2a_types::fs_util::env_nonempty;

/// 读取环境变量（带项目改名兼容）：新名 `WORKBUDDY2API_<suffix>` 优先，
/// 回退旧名 `C2O_<suffix>`（CodeBuddy2OpenAI 时代前缀）。
///
/// 项目更名后保留旧前缀，避免既有用户环境行为静默失效。
pub(super) fn env_compat(suffix: &str) -> Option<String> {
    wb2a_types::fs_util::env_compat_host(suffix)
}

// ---------------------------------------------------------------------------
// 统一 HTTP 客户端构造：本机环回直连优先
// ---------------------------------------------------------------------------

fn build_no_proxy_client(timeout_secs: u64) -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// 构造「绕过一切系统/环境代理」的 reqwest 客户端，专用于访问本机环回地址（127.0.0.1 等）。
///
/// 背景：reqwest 默认 `trust_env` 会读取 `HTTP_PROXY/HTTPS_PROXY/ALL_PROXY`；
/// 按常用超时档位通过 `OnceLock` 复用客户端实例，保留连接池与 SChannel 上下文。
pub(super) fn local_client(timeout_secs: u64) -> reqwest::Client {
    use std::sync::OnceLock;
    static LOCAL_8: OnceLock<reqwest::Client> = OnceLock::new();
    static LOCAL_10: OnceLock<reqwest::Client> = OnceLock::new();
    static LOCAL_20: OnceLock<reqwest::Client> = OnceLock::new();
    static LOCAL_30: OnceLock<reqwest::Client> = OnceLock::new();
    static LOCAL_120: OnceLock<reqwest::Client> = OnceLock::new();

    match timeout_secs {
        8 => LOCAL_8.get_or_init(|| build_no_proxy_client(8)).clone(),
        10 => LOCAL_10.get_or_init(|| build_no_proxy_client(10)).clone(),
        20 => LOCAL_20.get_or_init(|| build_no_proxy_client(20)).clone(),
        30 => LOCAL_30.get_or_init(|| build_no_proxy_client(30)).clone(),
        120 => LOCAL_120.get_or_init(|| build_no_proxy_client(120)).clone(),
        other => build_no_proxy_client(other),
    }
}

/// 构造访问腾讯上游（copilot.tencent.com / www.workbuddy.ai）的客户端。
///
/// 两个域名均可直连，无需也不应经过代理；同样显式绕过环境代理并按超时档位复用连接池。
pub(super) fn upstream_client(timeout_secs: u64) -> reqwest::Client {
    use std::sync::OnceLock;
    static UPSTREAM_10: OnceLock<reqwest::Client> = OnceLock::new();
    static UPSTREAM_20: OnceLock<reqwest::Client> = OnceLock::new();
    static UPSTREAM_30: OnceLock<reqwest::Client> = OnceLock::new();
    static UPSTREAM_60: OnceLock<reqwest::Client> = OnceLock::new();

    match timeout_secs {
        10 => UPSTREAM_10.get_or_init(|| build_no_proxy_client(10)).clone(),
        20 => UPSTREAM_20.get_or_init(|| build_no_proxy_client(20)).clone(),
        30 => UPSTREAM_30.get_or_init(|| build_no_proxy_client(30)).clone(),
        60 => UPSTREAM_60.get_or_init(|| build_no_proxy_client(60)).clone(),
        other => build_no_proxy_client(other),
    }
}

/// 上游出口基址与区域选择委托 `wb2a_types::accounts`（避免桌面端与 sidecar 漂移）。
pub(super) use wb2a_types::accounts::upstream_base_for;

/// 账号与探测区域（国内版 CN / 国际版 Global）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AccountRegion {
    Cn,
    Intl,
}

impl AccountRegion {
    pub(super) fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cn" | "domestic" => Ok(Self::Cn),
            "intl" | "global" | "overseas" => Ok(Self::Intl),
            other => Err(format!("不支持的区域：{other}（仅支持 cn / intl）")),
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Cn => "cn",
            Self::Intl => "intl",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Cn => "国内版",
            Self::Intl => "国际版",
        }
    }
}

pub(super) fn account_region_of(auth: Option<&serde_json::Value>) -> AccountRegion {
    if auth.is_some_and(|a| upstream_base_for(a) == wb2a_types::UPSTREAM_BASE_INTL) {
        AccountRegion::Intl
    } else {
        AccountRegion::Cn
    }
}

pub(super) fn account_display_label(uid: &str, session: &serde_json::Value) -> String {
    if let Some(nick) = session
        .pointer("/account/nickname")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return nick.to_string();
    }
    if let Some(phone) = session
        .pointer("/account/phoneNumber")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return phone.to_string();
    }
    uid.chars().take(8).collect()
}

/// 按区域选出优先账号：跳过 disabled / invalidReason / 未解密信封；
/// 未过期优先于已过期（已过期账号仍保留兜底，以便内核按需续期或返回真实 401），
/// 同档内优先活跃账号，最后按 UID 字典序稳定选择。
pub(super) fn select_account_for_region(
    state: &AccountsState,
    region: AccountRegion,
    now_ms: i64,
) -> Option<(String, serde_json::Value)> {
    let mut candidates: Vec<(bool, bool, String, serde_json::Value)> = Vec::new();
    for (uid, sess) in &state.accounts {
        if sess.get("disabled").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let auth = sess.get("auth");
        if account_region_of(auth) != region {
            continue;
        }
        let invalid = auth
            .and_then(|a| a.get("invalidReason"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if invalid {
            continue;
        }
        if auth
            .and_then(|a| a.get("accessToken"))
            .is_some_and(wb2a_atrest::is_envelope)
        {
            continue;
        }
        let exp = auth
            .and_then(|a| a.get("expiresAt"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let expired = now_ms >= exp.saturating_sub(60_000);
        let not_active = uid != &state.active_uid;
        candidates.push((expired, not_active, uid.clone(), sess.clone()));
    }
    candidates.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    candidates.into_iter().next().map(|(_, _, uid, sess)| (uid, sess))
}

/// %LOCALAPPDATA%（委托 `wb2a_types::fs_util`）
pub(crate) fn local_appdata() -> PathBuf {
    wb2a_types::fs_util::local_appdata()
}

/// 用户主目录（委托 `wb2a_types::fs_util`）
pub(super) fn user_home() -> PathBuf {
    wb2a_types::fs_util::user_home()
}

pub(crate) fn local_app_dir() -> PathBuf {
    wb2a_types::fs_util::local_app_dir()
}

// ---------------------------------------------------------------------------
// 多账号存取与持久化逻辑
// ---------------------------------------------------------------------------

pub use wb2a_types::accounts::AccountsState;

fn accounts_db_path() -> PathBuf {
    local_app_dir().join("accounts.json")
}

fn desktop_auth_info_path() -> PathBuf {
    local_appdata().join("CodeBuddyExtension\\Data\\Public\\auth\\workbuddy-desktop.info")
}

pub(super) fn ensure_session_decrypted(session: &mut serde_json::Value) -> Result<(), String> {
    wb2a_atrest::decrypt_session_secrets(session, None).map_err(|e| e.to_string())
}

pub(super) fn decode_desktop_info_session(
    raw: &str,
    key_override: Option<&[u8; 32]>,
) -> Option<(String, serde_json::Value, bool)> {
    let mut val = serde_json::from_str::<serde_json::Value>(raw).ok()?;
    let uid = val.pointer("/account/uid").and_then(|v| v.as_str())?.to_string();
    let decrypted_ok = wb2a_atrest::decrypt_session_secrets(&mut val, key_override).is_ok();
    Some((uid, val, decrypted_ok))
}

fn load_accounts_state_at_locked(
    _guard: &AccountsLockGuard,
    p: &Path,
    desktop_info: Option<&Path>,
) -> AccountsState {
    if p.exists() {
        if let Ok(raw) = read_text_strip_bom(p) {
            if let Ok(mut st) = serde_json::from_str::<AccountsState>(&raw) {
                for val in st.accounts.values_mut() {
                    let _ = ensure_session_decrypted(val);
                }
                return st;
            }
        }
    }

    // 若 accounts.json 尚不存在，尝试从 workbuddy-desktop.info 初始化
    let mut state = AccountsState {
        active_uid: String::new(),
        accounts: HashMap::new(),
    };

    if let Some(desktop_info) = desktop_info {
        if desktop_info.exists() {
            if let Ok(raw) = read_text_strip_bom(desktop_info) {
                if let Some((uid_str, val, decrypted_ok)) = decode_desktop_info_session(&raw, None) {
                    state.active_uid = uid_str.clone();
                    state.accounts.insert(uid_str, val);
                    if decrypted_ok {
                        if let Err(e) =
                            save_accounts_state_at_locked(_guard, p, Some(desktop_info), &state)
                        {
                            eprintln!(
                                "[load_accounts_state] 初始化写入 {} 失败: {e}",
                                p.display()
                            );
                        }
                    }
                }
            }
        }
    }

    state
}

pub(super) fn load_accounts_state_locked(_guard: &AccountsLockGuard) -> AccountsState {
    let desktop_info = desktop_auth_info_path();
    load_accounts_state_at_locked(_guard, &accounts_db_path(), Some(&desktop_info))
}

#[cfg(test)]
pub(super) fn load_accounts_state_at(
    p: &Path,
    desktop_info: Option<&Path>,
) -> Result<AccountsState, String> {
    let guard = lock_accounts_at(p)?;
    Ok(load_accounts_state_at_locked(&guard, p, desktop_info))
}

pub(super) fn load_accounts_state() -> Result<AccountsState, String> {
    let guard = lock_accounts()?;
    Ok(load_accounts_state_locked(&guard))
}

static ACCOUNTS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) struct AccountsLockGuard {
    // Drop OS file lock before releasing the in-process mutex.
    _cross_process: wb2a_types::CrossProcessFileLock,
    _in_process: std::sync::MutexGuard<'static, ()>,
}

pub(super) fn lock_accounts_at(db_path: &Path) -> Result<AccountsLockGuard, String> {
    let in_process = ACCOUNTS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cross_process = wb2a_types::acquire_cross_process_file_lock(db_path).map_err(|e| {
        format!(
            "锁定账号凭据文件失败 ({}.lock): {e}",
            db_path.display()
        )
    })?;
    Ok(AccountsLockGuard {
        _cross_process: cross_process,
        _in_process: in_process,
    })
}

pub(super) fn lock_accounts() -> Result<AccountsLockGuard, String> {
    lock_accounts_at(&accounts_db_path())
}

/// 安全原子写入文件（委托 `wb2a_types::fs_util`）。
pub(crate) fn atomic_write_file(target: &Path, content: &str) -> std::io::Result<()> {
    wb2a_types::fs_util::atomic_write_file(target, content)
}

/// 安全原子写入凭据等敏感文件。
pub(crate) fn atomic_write_secret_file(target: &Path, content: &str) -> std::io::Result<()> {
    wb2a_types::fs_util::atomic_write_secret_file(target, content)
}

pub(super) fn save_accounts_state_at_locked(
    _guard: &AccountsLockGuard,
    p: &Path,
    desktop_info: Option<&Path>,
    st: &AccountsState,
) -> Result<(), String> {
    let raw = serde_json::to_string_pretty(st).map_err(|e| e.to_string())?;
    atomic_write_secret_file(p, &raw).map_err(|e| e.to_string())?;

    // 如果有活跃账号，同步写回到 workbuddy-desktop.info 保证外部 converter 无缝可用
    if !st.active_uid.is_empty() {
        if let (Some(target_path), Some(active_val)) =
            (desktop_info, st.accounts.get(&st.active_uid))
        {
            if let Ok(out) = serde_json::to_string_pretty(active_val) {
                let _ = atomic_write_secret_file(target_path, &out);
            }
        }
    }

    Ok(())
}

pub(super) fn save_accounts_state_locked(
    _guard: &AccountsLockGuard,
    st: &AccountsState,
) -> Result<(), String> {
    let desktop_info = desktop_auth_info_path();
    save_accounts_state_at_locked(_guard, &accounts_db_path(), Some(&desktop_info), st)
}

#[cfg(test)]
pub(super) fn save_accounts_state_at(
    p: &Path,
    desktop_info: Option<&Path>,
    st: &AccountsState,
) -> Result<(), String> {
    let guard = lock_accounts_at(p)?;
    save_accounts_state_at_locked(&guard, p, desktop_info, st)
}

/// 读取文本文件并剥掉**一个**前导 UTF-8 BOM（委托 `wb2a_types::fs_util`）。
pub(crate) fn read_text_strip_bom(path: &Path) -> std::io::Result<String> {
    wb2a_types::fs_util::read_text_strip_bom(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wb2a_types::accounts::{UPSTREAM_BASE_CN, UPSTREAM_BASE_INTL};

    #[test]
    fn strips_leading_bom_and_leaves_bomless_text_untouched() {
        let dir = std::env::temp_dir().join(format!("wb2a_bom_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        let with_bom = dir.join("with_bom.json");
        std::fs::write(&with_bom, "\u{feff}{\"port\":9000}").unwrap();
        let stripped = read_text_strip_bom(&with_bom).unwrap();
        assert_eq!(stripped, "{\"port\":9000}", "必须剥掉前导 BOM");
        // 剥掉后 serde_json 必须能解析（这正是 helper 存在的理由）
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&stripped).unwrap()["port"],
            9000
        );

        // 对照组：不剥 BOM 时 serde_json 确实失败（否则上面的断言等于没验证）
        let raw = std::fs::read_to_string(&with_bom).unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(&raw).is_err());

        let plain = dir.join("plain.json");
        std::fs::write(&plain, "{\"port\":8787}").unwrap();
        assert_eq!(read_text_strip_bom(&plain).unwrap(), "{\"port\":8787}", "无 BOM 文件原样返回");

        // 只剥一个：正文里出现的 U+FEFF（零宽不换行空格）不属于 BOM，不得被误删
        let inner = dir.join("inner.json");
        std::fs::write(&inner, "{\"s\":\"a\u{feff}b\"}").unwrap();
        assert_eq!(read_text_strip_bom(&inner).unwrap(), "{\"s\":\"a\u{feff}b\"}");

        // 文件不存在：原样透传 io::Error，调用方的 `if let Ok` 回退逻辑不变
        assert!(read_text_strip_bom(&dir.join("missing.json")).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upstream_base_follows_realm_then_domain() {
        // 显式 realm 优先
        assert_eq!(upstream_base_for(&serde_json::json!({"realm": "global"})), UPSTREAM_BASE_INTL);
        assert_eq!(upstream_base_for(&serde_json::json!({"realm": "cn", "domain": "www.workbuddy.ai"})), UPSTREAM_BASE_CN);
        // 缺 realm 回退 domain（含 codebuddy.ai 国际版家族）
        assert_eq!(upstream_base_for(&serde_json::json!({"domain": "www.workbuddy.ai"})), UPSTREAM_BASE_INTL);
        assert_eq!(upstream_base_for(&serde_json::json!({"domain": "www.codebuddy.ai"})), UPSTREAM_BASE_INTL);
        assert_eq!(upstream_base_for(&serde_json::json!({"domain": "www.codebuddy.cn"})), UPSTREAM_BASE_CN);
        // 两者都缺 → 国内站（老凭据零回归）
        assert_eq!(upstream_base_for(&serde_json::json!({})), UPSTREAM_BASE_CN);
    }

    fn has_any_tmp_file(dir: &Path) -> bool {
        std::fs::read_dir(dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
    }

    #[test]
    fn test_atomic_write_file_normal() {
        let dir = std::env::temp_dir().join(format!("c2o_test_atomic_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let target = dir.join("accounts.json");

        let content = "{\"active_uid\":\"123\",\"accounts\":{}}";
        assert!(atomic_write_file(&target, content).is_ok());

        assert!(target.exists());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), content);
        assert!(!has_any_tmp_file(&dir), "成功后不得遗留 .tmp 文件");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_atomic_write_file_overwrite() {
        let dir = std::env::temp_dir().join(format!("c2o_test_overwrite_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let target = dir.join("accounts.json");

        // 先写入初版
        std::fs::write(&target, "old_version").unwrap();

        let new_content = "{\"active_uid\":\"new_uid\",\"accounts\":{}}";
        assert!(atomic_write_file(&target, new_content).is_ok());

        assert_eq!(std::fs::read_to_string(&target).unwrap(), new_content);
        assert!(!has_any_tmp_file(&dir), "覆盖保存成功后不得遗留 .tmp 文件");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_atomic_write_file_failure_preserves_original() {
        let dir = std::env::temp_dir().join(format!("c2o_test_fail_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let target = dir.join("accounts.json");

        let original = "original_protected_content";
        std::fs::write(&target, original).unwrap();

        // 在 Windows 上以排他且无共享删除权限打开目标文件，制造 rename 失败
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // share_mode = 0 表示不给任何共享读/写/删除权限
            let lock_guard = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&target);

            if let Ok(_guard) = lock_guard {
                let res = atomic_write_file(&target, "corrupt_data");
                assert!(res.is_err(), "目标文件被独占锁定时应报错");
                // 释放锁验证原文件是否完好
                drop(_guard);
            }
        }

        // 验证原文件未被破坏
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            original,
            "保存失败时原文件必须保持完整"
        );
        assert!(!has_any_tmp_file(&dir), "失败时临时文件必须被清理");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_info_import_decrypts_wb_encrypted_session_with_key() {
        let secret_b64 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let key = wb2a_atrest::key_from_secret_text(secret_b64).unwrap();
        let enc_at = wb2a_atrest::seal_frame(&key, b"tk-secret-access", wb2a_atrest::Framing::Field).unwrap();
        let enc_rt = wb2a_atrest::seal_frame(&key, b"tk-secret-refresh", wb2a_atrest::Framing::Field).unwrap();
        let enc_nick = wb2a_atrest::seal_frame(&key, "测试桌面账号".as_bytes(), wb2a_atrest::Framing::Field).unwrap();
        let raw = serde_json::json!({
            "account": { "uid": "u-enc", "nickname": enc_nick },
            "auth": { "accessToken": enc_at, "refreshToken": enc_rt }
        })
        .to_string();

        let (uid, session, decrypted_ok) = decode_desktop_info_session(&raw, Some(&key)).unwrap();
        assert_eq!(uid, "u-enc");
        assert!(decrypted_ok);
        assert_eq!(session.pointer("/auth/accessToken").and_then(|v| v.as_str()), Some("tk-secret-access"));
        assert_eq!(session.pointer("/auth/refreshToken").and_then(|v| v.as_str()), Some("tk-secret-refresh"));
        assert_eq!(session.pointer("/account/nickname").and_then(|v| v.as_str()), Some("测试桌面账号"));
    }

    #[test]
    fn load_accounts_state_and_ensure_decrypted_preserves_plaintext_and_rejects_unreadable_envelopes() {
        let mut plaintext = serde_json::json!({
            "account": { "uid": "u-plain", "nickname": "plain" },
            "auth": { "accessToken": "plain-at", "refreshToken": "plain-rt" }
        });
        assert!(ensure_session_decrypted(&mut plaintext).is_ok());

        let fake_env = serde_json::json!({ "$wbEncrypted": 1, "envelope": "invalid-b64" });
        let mut encrypted = serde_json::json!({
            "account": { "uid": "u-bad" },
            "auth": { "accessToken": fake_env }
        });
        assert!(ensure_session_decrypted(&mut encrypted).is_err());
    }

    #[test]
    fn accounts_lock_failure_refuses_unlocked_read_and_write() {
        let dir = std::env::temp_dir().join(format!("wb2a_tauri_lock_fail_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let acc_path = dir.join("accounts.json");
        let original = r#"{"active_uid":"u1","accounts":{"u1":{"account":{"uid":"u1"}}}}"#;
        std::fs::write(&acc_path, original).unwrap();

        // 把 <accounts.json>.lock 建为目录，使跨进程文件锁在所有 OS/权限下必败
        std::fs::create_dir_all(wb2a_types::cross_process_lock_path(&acc_path)).unwrap();

        assert!(lock_accounts_at(&acc_path).is_err(), "加锁失败时不得返回有效锁守卫");
        assert!(
            load_accounts_state_at(&acc_path, None).is_err(),
            "加锁失败时不得降级无锁读取"
        );
        let replacement = AccountsState {
            active_uid: "u2".to_string(),
            accounts: HashMap::new(),
        };
        assert!(
            save_accounts_state_at(&acc_path, None, &replacement).is_err(),
            "加锁失败时不得降级无锁写入"
        );
        assert_eq!(
            std::fs::read_to_string(&acc_path).unwrap(),
            original,
            "加锁失败不得破坏原有 accounts.json"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn spawn_keepalive_counter_server(
        expected_requests: usize,
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = std::sync::Arc::new(AtomicUsize::new(0));
        let accepts_srv = accepts.clone();
        let handle = std::thread::spawn(move || {
            let mut handled = 0usize;
            while handled < expected_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                while handled < expected_requests {
                    let mut filled = 0usize;
                    let mut got_headers = false;
                    while filled < buf.len() {
                        match stream.read(&mut buf[filled..]) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                filled += n;
                                if buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
                                    got_headers = true;
                                    break;
                                }
                            }
                        }
                    }
                    if !got_headers {
                        break;
                    }
                    handled += 1;
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                    let _ = stream.flush();
                }
            }
        });
        (addr, accepts, handle)
    }

    #[test]
    fn local_and_upstream_clients_reuse_connection_pool_via_oncelock() {
        use std::sync::atomic::Ordering;

        let (local_addr, local_accepts, local_srv) = spawn_keepalive_counter_server(3);
        let (up_addr, up_accepts, up_srv) = spawn_keepalive_counter_server(3);

        tauri::async_runtime::block_on(async move {
            for _ in 0..3 {
                let txt = local_client(10)
                    .get(format!("http://{local_addr}/health"))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                assert_eq!(txt, "ok");

                let up_txt = upstream_client(30)
                    .get(format!("http://{up_addr}/ping"))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                assert_eq!(up_txt, "ok");
            }
        });

        let _ = local_srv.join();
        let _ = up_srv.join();
        assert_eq!(
            local_accepts.load(Ordering::SeqCst),
            1,
            "local_client(10) 应复用连接池，3 次请求只建立 1 条 TCP 连接"
        );
        assert_eq!(
            up_accepts.load(Ordering::SeqCst),
            1,
            "upstream_client(30) 应复用连接池，3 次请求只建立 1 条 TCP 连接"
        );
    }

    #[test]
    fn region_account_selection_isolates_cn_and_intl_and_prefers_healthy_active() {
        let now_ms = 1_700_000_000_000i64;
        let valid_exp = now_ms + 3_600_000;
        let expired_exp = now_ms - 60_000;

        assert_eq!(AccountRegion::parse("cn").unwrap(), AccountRegion::Cn);
        assert_eq!(AccountRegion::parse("domestic").unwrap(), AccountRegion::Cn);
        assert_eq!(AccountRegion::parse("INTL").unwrap(), AccountRegion::Intl);
        assert_eq!(AccountRegion::parse("global").unwrap(), AccountRegion::Intl);
        assert!(AccountRegion::parse("mars").is_err());

        let mut accounts = HashMap::new();
        accounts.insert(
            "cn-invalid".to_string(),
            serde_json::json!({
                "account": {"nickname": "bad-cn"},
                "auth": {"accessToken": "tok", "domain": "www.codebuddy.cn", "expiresAt": valid_exp, "invalidReason": "revoked"}
            }),
        );
        accounts.insert(
            "cn-expired".to_string(),
            serde_json::json!({
                "account": {"nickname": "exp-cn"},
                "auth": {"accessToken": "tok", "domain": "www.codebuddy.cn", "expiresAt": expired_exp}
            }),
        );
        accounts.insert(
            "cn-ok".to_string(),
            serde_json::json!({
                "account": {"nickname": "ok-cn"},
                "auth": {"accessToken": "tok", "domain": "www.codebuddy.cn", "expiresAt": valid_exp}
            }),
        );
        accounts.insert(
            "intl-enc".to_string(),
            serde_json::json!({
                "account": {"nickname": "enc-intl"},
                "auth": {"accessToken": {"$wbEncrypted": 1, "envelope": "AAAA"}, "domain": "www.workbuddy.ai", "expiresAt": valid_exp}
            }),
        );
        accounts.insert(
            "intl-disabled".to_string(),
            serde_json::json!({
                "disabled": true,
                "account": {"nickname": "dis-intl"},
                "auth": {"accessToken": "tok", "realm": "global", "domain": "www.workbuddy.ai", "expiresAt": valid_exp}
            }),
        );
        accounts.insert(
            "intl-ok".to_string(),
            serde_json::json!({
                "account": {"nickname": "ok-intl"},
                "auth": {"accessToken": "tok", "realm": "global", "domain": "www.workbuddy.ai", "expiresAt": valid_exp}
            }),
        );

        let st = AccountsState {
            active_uid: "intl-ok".to_string(),
            accounts,
        };

        let (cn_uid, cn_sess) = select_account_for_region(&st, AccountRegion::Cn, now_ms).expect("应选出健康国内账号");
        assert_eq!(cn_uid, "cn-ok");
        assert_eq!(account_display_label(&cn_uid, &cn_sess), "ok-cn");

        let (intl_uid, intl_sess) = select_account_for_region(&st, AccountRegion::Intl, now_ms).expect("应选出健康国际账号");
        assert_eq!(intl_uid, "intl-ok");
        assert_eq!(account_display_label(&intl_uid, &intl_sess), "ok-intl");

        // 仅剩已过期但未失效账号时仍允许选出（供内核按需续期）；完全无有效账号则返回 None
        let mut only_exp = HashMap::new();
        only_exp.insert(
            "cn-expired".to_string(),
            serde_json::json!({
                "account": {"phoneNumber": "13800000000"},
                "auth": {"accessToken": "tok", "domain": "www.codebuddy.cn", "expiresAt": expired_exp}
            }),
        );
        let st_exp = AccountsState { active_uid: "cn-expired".to_string(), accounts: only_exp };
        let (exp_uid, exp_sess) = select_account_for_region(&st_exp, AccountRegion::Cn, now_ms).unwrap();
        assert_eq!(exp_uid, "cn-expired");
        assert_eq!(account_display_label(&exp_uid, &exp_sess), "13800000000");
        assert!(select_account_for_region(&st_exp, AccountRegion::Intl, now_ms).is_none());
    }
}

//! Desktop executable discovery and at-rest secret key derivation/caching.

use crate::AtRestError;
use base64::Engine as _;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const ENV_KEY: &str = "WORKBUDDY_AT_REST_KEY";
pub const ENV_EXE: &str = "WORKBUDDY_APP_EXECUTABLE";

const HELPER_TIMEOUT: Duration = Duration::from_secs(15);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(60);

const HELPER_SCRIPT: &str = r#"try {
  const c = require('crypto');
  const p = JSON.parse(process._linkedBinding('electron_browser_workbuddy_storage').loggerGet());
  if (p.version !== 1 || typeof p.atRestSecretKey !== 'string') process.exit(2);
  const b = Buffer.from(p.atRestSecretKey, 'base64');
  if (b.length !== 32 || b.toString('base64') !== p.atRestSecretKey || b.every(x => x === 0)) process.exit(2);
  const k = c.createHash('sha256').update(p.atRestSecretKey, 'utf8').digest();
  process.stdout.write(k.toString('base64'));
  k.fill(0); b.fill(0);
} catch (_) { process.exit(2); }"#;

#[derive(Default)]
struct KeyCacheState {
    key: Option<[u8; 32]>,
    failed: Option<(String, Instant)>,
}

static KEY_CACHE: OnceLock<Mutex<KeyCacheState>> = OnceLock::new();
static RESOLVE_SINGLEFLIGHT: OnceLock<Mutex<()>> = OnceLock::new();
static B64_KEY_RE: OnceLock<Regex> = OnceLock::new();

fn key_cache() -> &'static Mutex<KeyCacheState> {
    KEY_CACHE.get_or_init(|| Mutex::new(KeyCacheState::default()))
}

fn singleflight_lock() -> &'static Mutex<()> {
    RESOLVE_SINGLEFLIGHT.get_or_init(|| Mutex::new(()))
}

fn b64_key_re() -> &'static Regex {
    B64_KEY_RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9+/]{43}=$").expect("valid constant regex"))
}

/// Derive the 32-byte key by SHA-256 hashing the canonical 44-char base64 UTF-8 text.
pub fn key_from_secret_text(secret: &str) -> Result<[u8; 32], AtRestError> {
    let raw = secret.trim();
    if !b64_key_re().is_match(raw) {
        return Err(AtRestError::Message(
            "atRestSecretKey 必须是 32 字节的规范 base64".into(),
        ));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .map_err(|e| AtRestError::Message(format!("atRestSecretKey 解码失败：{e}")))?;
    if decoded.len() != 32 || decoded.iter().all(|&b| b == 0) {
        return Err(AtRestError::Message(
            "atRestSecretKey 是零值哨兵或长度非法，拒绝使用".into(),
        ));
    }
    let digest = Sha256::digest(raw.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

/// Parse `WORKBUDDY_AT_REST_KEY` as either `loggerGet` JSON payload or raw 32-byte base64 key.
pub fn key_from_env(raw: &str) -> Result<[u8; 32], AtRestError> {
    let text = raw.trim();
    if text.starts_with('{') {
        let payload: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| AtRestError::Message(format!("{ENV_KEY} 载荷 JSON 解析失败：{e}")))?;
        if payload.get("version").and_then(|v| v.as_i64()) != Some(1) {
            return Err(AtRestError::Message(format!("{ENV_KEY} 载荷缺少 version=1")));
        }
        let secret = payload
            .get("atRestSecretKey")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return key_from_secret_text(secret);
    }

    let decoded = base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|e| {
            AtRestError::Message(format!("{ENV_KEY} 既不是载荷 JSON 也不是 base64：{e}"))
        })?;
    if decoded.len() != 32 {
        return Err(AtRestError::Message(format!(
            "{ENV_KEY} 解码后应为 32 字节密钥，实际 {} 字节",
            decoded.len()
        )));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&decoded);
    Ok(out)
}

/// Clear in-memory key and negative cache (primarily for tests / key rotation).
pub fn forget_key() {
    if let Ok(mut guard) = key_cache().lock() {
        guard.key = None;
        guard.failed = None;
    }
}

/// Return desktop executable candidate paths for the host OS.
pub fn desktop_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(target_os = "macos")]
    {
        for app in ["WorkBuddy", "WorkBuddyAI"] {
            for root in [
                PathBuf::from("/Applications"),
                wb2a_types::user_home().join("Applications"),
            ] {
                out.push(
                    root.join(format!("{app}.app"))
                        .join("Contents")
                        .join("MacOS")
                        .join(app),
                );
            }
        }
        return out;
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let local_share = wb2a_types::user_home().join(".local").join("share");
        for root in [
            PathBuf::from("/opt"),
            local_share,
            PathBuf::from("/usr/lib"),
        ] {
            for app in ["WorkBuddy", "workbuddy"] {
                for exe in ["workbuddy", "WorkBuddy", "WorkBuddyAI"] {
                    out.push(root.join(app).join(exe));
                }
            }
        }
        return out;
    }

    #[cfg(target_os = "windows")]
    {
        let names = ["WorkBuddy.exe", "WorkBuddyAI.exe", "WorkBuddy", "WorkBuddyAI"];
        let mut bases = Vec::new();
        for env_name in [
            "LOCALAPPDATA",
            "APPDATA",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "USERPROFILE",
        ] {
            if let Some(root) = wb2a_types::env_nonempty(env_name) {
                for name in ["WorkBuddy", "workbuddy"] {
                    bases.push(Path::new(&root).join(name));
                    bases.push(Path::new(&root).join("Programs").join(name));
                }
            }
        }
        for base in bases {
            for exe in names {
                out.push(base.join(exe));
            }
        }
        out
    }
}

/// Locate the installed WorkBuddy desktop executable if present.
pub fn find_desktop_exe() -> Option<PathBuf> {
    if let Some(explicit) = wb2a_types::env_nonempty(ENV_EXE) {
        let p = PathBuf::from(explicit);
        return p.exists().then_some(p);
    }
    desktop_candidates().into_iter().find(|p| p.is_file())
}

fn run_helper(exe: &Path) -> Result<[u8; 32], AtRestError> {
    let mut cmd = Command::new(exe);
    cmd.args(["-e", HELPER_SCRIPT])
        .env("ELECTRON_RUN_AS_NODE", "1")
        .env_remove("NODE_OPTIONS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| AtRestError::Message(format!("无法启动 WorkBuddy 客户端读取密钥：{e}")))?;

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() >= HELPER_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AtRestError::Message(
                    "读取 WorkBuddy 构建密钥超时，请重试".into(),
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => {
                let _ = child.kill();
                return Err(AtRestError::Message(format!(
                    "等待 WorkBuddy 客户端读取密钥失败：{e}"
                )));
            }
        }
    }

    let output = child
        .wait_with_output()
        .map_err(|e| AtRestError::Message(format!("读取 WorkBuddy 客户端输出失败：{e}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() || stdout.len() != 44 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail: String = stderr.trim().chars().take(200).collect();
        let detail_part = if detail.is_empty() {
            String::new()
        } else {
            format!("（{detail}）")
        };
        return Err(AtRestError::Message(format!(
            "当前 WorkBuddy 客户端未提供可用的官方密钥接口{detail_part}：请更新客户端后重试，或设置 {ENV_KEY} 手工提供密钥"
        )));
    }
    let key = base64::engine::general_purpose::STANDARD
        .decode(&stdout)
        .map_err(|e| AtRestError::Message(format!("客户端返回的密钥不是合法 base64：{e}")))?;
    if key.len() != 32 {
        return Err(AtRestError::Message(format!(
            "客户端返回的密钥长度异常（{} 字节）",
            key.len()
        )));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&key);
    Ok(out)
}

/// Resolve the 32-byte at-rest key (`WORKBUDDY_AT_REST_KEY` -> cache -> desktop helper).
pub fn resolve_key(refresh: bool) -> Result<[u8; 32], AtRestError> {
    if !refresh {
        if let Ok(guard) = key_cache().lock() {
            if let Some(k) = guard.key {
                return Ok(k);
            }
            if let Some((ref msg, at)) = guard.failed {
                if at.elapsed() < NEGATIVE_CACHE_TTL {
                    return Err(AtRestError::Message(msg.clone()));
                }
            }
        }
    }

    let _sf = singleflight_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    if !refresh {
        if let Ok(guard) = key_cache().lock() {
            if let Some(k) = guard.key {
                return Ok(k);
            }
            if let Some((ref msg, at)) = guard.failed {
                if at.elapsed() < NEGATIVE_CACHE_TTL {
                    return Err(AtRestError::Message(msg.clone()));
                }
            }
        }
    }

    if let Some(override_val) = wb2a_types::env_nonempty(ENV_KEY) {
        let key = key_from_env(&override_val)?;
        if let Ok(mut guard) = key_cache().lock() {
            guard.key = Some(key);
            guard.failed = None;
        }
        return Ok(key);
    }

    let Some(exe) = find_desktop_exe() else {
        let message = format!(
            "无法读取桌面端加密凭据：未找到 WorkBuddy 桌面客户端安装路径。请安装/更新客户端，或设置 {ENV_EXE} 指向可执行文件，或用 {ENV_KEY} 手工提供密钥。"
        );
        if let Ok(mut guard) = key_cache().lock() {
            guard.failed = Some((message.clone(), Instant::now()));
        }
        return Err(AtRestError::Message(message));
    };

    match run_helper(&exe) {
        Ok(key) => {
            if let Ok(mut guard) = key_cache().lock() {
                guard.key = Some(key);
                guard.failed = None;
            }
            Ok(key)
        }
        Err(err) => {
            if let Ok(mut guard) = key_cache().lock() {
                guard.failed = Some((err.to_string(), Instant::now()));
            }
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn key_from_secret_text_hashes_base64_utf8_and_rejects_zeros() {
        let raw_b64 = base64::engine::general_purpose::STANDARD.encode((0..32u8).collect::<Vec<_>>());
        let expected = Sha256::digest(raw_b64.as_bytes());
        assert_eq!(key_from_secret_text(&raw_b64).unwrap().as_slice(), expected.as_slice());

        let zero_b64 = base64::engine::general_purpose::STANDARD.encode([0u8; 32]);
        assert!(key_from_secret_text(&zero_b64).is_err());
        assert!(key_from_secret_text("not-valid-b64").is_err());
    }

    #[test]
    fn key_from_env_accepts_payload_json_and_raw_b64() {
        let secret_b64 = base64::engine::general_purpose::STANDARD.encode((0..32u8).collect::<Vec<_>>());
        let expected = Sha256::digest(secret_b64.as_bytes());

        let json_payload = format!(r#"{{"version":1,"atRestSecretKey":"{secret_b64}"}}"#);
        assert_eq!(key_from_env(&json_payload).unwrap().as_slice(), expected.as_slice());

        let raw_key_b64 = base64::engine::general_purpose::STANDARD.encode(expected);
        assert_eq!(key_from_env(&raw_key_b64).unwrap().as_slice(), expected.as_slice());

        assert!(key_from_env("not-base64-at-all").is_err());
    }

    #[test]
    fn desktop_candidates_omits_drive_root_scan_while_keeping_env_locations() {
        let cands = desktop_candidates();
        assert!(!cands.is_empty());
        #[cfg(target_os = "windows")]
        {
            for p in &cands {
                let s = p.to_string_lossy().to_ascii_lowercase();
                for drive in ["c:", "d:", "e:", "f:"] {
                    let prefix = format!("{drive}\\workbuddy\\");
                    assert!(
                        !s.starts_with(&prefix),
                        "drive-root candidate should be disabled by default: {s}"
                    );
                }
            }
            assert!(
                cands.iter().any(|p| p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("WorkBuddy.exe"))),
                "standard env-based desktop candidates should remain"
            );
        }
    }
}

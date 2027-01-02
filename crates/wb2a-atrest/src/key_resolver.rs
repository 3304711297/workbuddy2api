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
pub const ENV_DRIVES: &str = "WORKBUDDY_TURING_DRIVES";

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

fn list_sorted_version_dirs(parent: &Path, prefix_filter: Option<&str>) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut items: Vec<(Vec<u32>, String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let name = entry.file_name().to_str()?.to_owned();
            if name.starts_with('.') {
                return None;
            }
            if let Some(prefix) = prefix_filter {
                if !name.to_ascii_lowercase().starts_with(prefix) {
                    return None;
                }
            }
            let mut nums = Vec::new();
            let mut cur: Option<u32> = None;
            for ch in name.chars() {
                if let Some(d) = ch.to_digit(10) {
                    cur = Some(cur.unwrap_or(0).saturating_mul(10).saturating_add(d));
                } else if let Some(n) = cur.take() {
                    nums.push(n);
                }
            }
            if let Some(n) = cur {
                nums.push(n);
            }
            if nums.is_empty() {
                nums.push(0);
            }
            Some((nums, name, path))
        })
        .collect();
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    items.into_iter().map(|(_, _, p)| p).collect()
}

fn parse_drive_letters(raw: &str) -> Vec<char> {
    let mut drives = Vec::new();
    for tok in raw.split([',', ';', ' ', '\t', '\r', '\n']) {
        let trimmed = tok.trim();
        if let Some(ch) = trimmed.chars().next().filter(|c| c.is_ascii_alphabetic()) {
            let upper = ch.to_ascii_uppercase();
            if !drives.contains(&upper) {
                drives.push(upper);
            }
        }
    }
    drives
}

fn is_workbuddy_desktop_display_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.contains("workbuddy") && !lower.contains("workbuddy2api")
}

fn parse_uninstall_entry_dir(raw: &str, is_display_icon: bool) -> Option<PathBuf> {
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if !is_display_icon {
        let trimmed = s.trim_matches('"').trim();
        return (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
    }
    if let Some(rest) = s.strip_prefix('"') {
        s = rest.split('"').next().unwrap_or("").trim();
    } else if let Some((path_part, idx_part)) = s.rsplit_once(',') {
        let idx = idx_part.trim();
        if !idx.is_empty()
            && idx
                .strip_prefix('-')
                .unwrap_or(idx)
                .bytes()
                .all(|b| b.is_ascii_digit())
        {
            s = path_part.trim();
        }
    }
    if s.is_empty() {
        return None;
    }
    let p = Path::new(s);
    if p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    {
        return p
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf);
    }
    Some(p.to_path_buf())
}

/// Extract candidate install roots from BOTH `InstallLocation` and `DisplayIcon`
/// so a stale `InstallLocation` never masks a valid `DisplayIcon`.
fn parse_uninstall_install_roots(
    install_location: Option<&str>,
    display_icon: Option<&str>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(loc) = install_location {
        if let Some(dir) = parse_uninstall_entry_dir(loc, false) {
            push_unique_path(&mut out, &mut seen, dir);
        }
    }
    if let Some(icon) = display_icon {
        if let Some(dir) = parse_uninstall_entry_dir(icon, true) {
            push_unique_path(&mut out, &mut seen, dir);
        }
    }
    out
}

fn is_strict_semver(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    (2..=4).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 8 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Read `<base>/activation.record` (`WB-ACTIVATION-1` header, line 4 = active version).
fn read_activated_version(base: &Path) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(base.join("activation.record")).ok()?;
    let mut buf = Vec::new();
    file.take(4096).read_to_end(&mut buf).ok()?;
    let text = std::str::from_utf8(&buf).ok()?;
    let mut lines = text.lines();
    if lines.next()?.trim() != "WB-ACTIVATION-1" {
        return None;
    }
    let ver = lines.nth(2)?.trim();
    is_strict_semver(ver).then(|| ver.to_owned())
}

/// Extract the last canonical 44-char base64 key line from helper stdout,
/// tolerating launcher prefix log lines.
fn parse_helper_key_output(stdout: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(stdout).ok()?;
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.len() == 44 && b64_key_re().is_match(trimmed) {
            return Some(trimmed.to_owned());
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn uninstall_install_roots() -> Vec<PathBuf> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};
    use winreg::RegKey;

    let mut roots = Vec::new();
    let hives = [
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
        (
            HKEY_CURRENT_USER,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
    ];
    for (hive, subkey) in hives {
        let Ok(parent) = RegKey::predef(hive).open_subkey_with_flags(subkey, KEY_READ) else {
            continue;
        };
        for name in parent.enum_keys().flatten() {
            let Ok(entry) = parent.open_subkey_with_flags(&name, KEY_READ) else {
                continue;
            };
            let display_name: String = match entry.get_value("DisplayName") {
                Ok(v) => v,
                Err(_) => continue,
            };
            if !is_workbuddy_desktop_display_name(&display_name) {
                continue;
            }
            let install_location: Option<String> = entry.get_value("InstallLocation").ok();
            let display_icon: Option<String> = entry.get_value("DisplayIcon").ok();
            roots.extend(parse_uninstall_install_roots(
                install_location.as_deref(),
                display_icon.as_deref(),
            ));
        }
    }
    roots
}

#[cfg(not(target_os = "windows"))]
fn uninstall_install_roots() -> Vec<PathBuf> {
    Vec::new()
}

fn push_unique_path(
    out: &mut Vec<PathBuf>,
    seen: &mut std::collections::HashSet<String>,
    cand: PathBuf,
) {
    let key = cand
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if seen.insert(key) {
        out.push(cand);
    }
}

fn standard_env_roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for env_name in [
        "LOCALAPPDATA",
        "APPDATA",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "USERPROFILE",
    ] {
        if let Some(root) = wb2a_types::env_nonempty(env_name) {
            out.push(PathBuf::from(root));
        }
    }
    out
}

/// Build candidate desktop executable paths from explicit roots, optional `WORKBUDDY_TURING_DRIVES`,
/// and exact Windows Uninstall registry install directories.
/// Blind drive-root scanning stays disabled unless `drives` is explicitly provided.
pub fn desktop_candidates_from_env(
    env_roots: &[PathBuf],
    drives: Option<&str>,
    registry_roots: &[PathBuf],
) -> Vec<PathBuf> {
    let app_dirs = ["WorkBuddy", "workbuddy", "WorkBuddyAI", "workbuddyai"];
    let app_names = ["WorkBuddy-app.exe", "WorkBuddyAI-app.exe"];
    let root_names = ["WorkBuddy.exe", "WorkBuddyAI.exe", "WorkBuddy", "WorkBuddyAI"];

    let mut bases = Vec::new();
    let mut seen_bases = std::collections::HashSet::new();
    for root in env_roots {
        for name in app_dirs {
            push_unique_path(&mut bases, &mut seen_bases, root.join(name));
            push_unique_path(
                &mut bases,
                &mut seen_bases,
                root.join("Programs").join(name),
            );
        }
    }
    if let Some(drives_raw) = drives.filter(|s| !s.trim().is_empty()) {
        for drive in parse_drive_letters(drives_raw) {
            let root = PathBuf::from(format!("{drive}:\\"));
            for name in app_dirs {
                push_unique_path(&mut bases, &mut seen_bases, root.join(name));
                push_unique_path(
                    &mut bases,
                    &mut seen_bases,
                    root.join("Programs").join(name),
                );
            }
        }
    }
    for root in registry_roots {
        push_unique_path(&mut bases, &mut seen_bases, root.clone());
    }

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // Pass 1: versioned Electron binaries across ALL bases (never let a root stub shadow them).
    // Prefer the version pinned by `<base>/activation.record` before descending semver fallback.
    for base in &bases {
        let versions_dir = base.join("versions");
        let mut ver_dirs = Vec::new();
        if let Some(active) = read_activated_version(base) {
            let active_dir = versions_dir.join(active);
            if active_dir.is_dir() {
                ver_dirs.push(active_dir);
            }
        }
        ver_dirs.extend(list_sorted_version_dirs(&versions_dir, None));
        for ver_dir in ver_dirs {
            for exe in app_names {
                push_unique_path(&mut out, &mut seen, ver_dir.join(exe));
            }
            if ver_dir.join("resources").is_dir() {
                for exe in ["WorkBuddy.exe", "WorkBuddyAI.exe"] {
                    push_unique_path(&mut out, &mut seen, ver_dir.join(exe));
                }
            }
        }
    }
    // Pass 2: root executables as fallback.
    for base in &bases {
        for exe in app_names {
            push_unique_path(&mut out, &mut seen, base.join(exe));
        }
        for exe in root_names {
            push_unique_path(&mut out, &mut seen, base.join(exe));
        }
    }
    out
}

/// Return desktop executable candidate paths on Windows (versioned `*-app.exe` preferred).
/// Scans standard env locations, optional `WORKBUDDY_TURING_DRIVES`, and exact Uninstall registry entries.
pub fn desktop_candidates() -> Vec<PathBuf> {
    let env_roots = standard_env_roots();
    let drives = wb2a_types::env_nonempty(ENV_DRIVES);
    let registry_roots = uninstall_install_roots();
    desktop_candidates_from_env(&env_roots, drives.as_deref(), &registry_roots)
}

/// Locate the installed WorkBuddy desktop executable if present.
pub fn find_desktop_exe() -> Option<PathBuf> {
    if let Some(explicit) = wb2a_types::env_nonempty(ENV_EXE) {
        let p = PathBuf::from(explicit);
        return p.exists().then_some(p);
    }
    desktop_candidates().into_iter().find(|p| p.is_file())
}

const MAX_PIPE_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

fn spawn_pipe_drain<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
) -> Option<std::thread::JoinHandle<Vec<u8>>> {
    pipe.map(|mut reader| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match std::io::Read::read(&mut reader, &mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let remaining = MAX_PIPE_CAPTURE_BYTES.saturating_sub(buf.len());
                        if remaining > 0 {
                            buf.extend_from_slice(&chunk[..n.min(remaining)]);
                        }
                    }
                }
            }
            buf
        })
    })
}

fn run_command_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
) -> Result<std::process::Output, AtRestError> {
    let mut child = cmd
        .spawn()
        .map_err(|e| AtRestError::Message(format!("无法启动 WorkBuddy 客户端读取密钥：{e}")))?;

    // Concurrently drain stdout and stderr before waiting for exit so large outputs
    // cannot fill Windows' 4KB anonymous pipe buffer and deadlock the child.
    let stdout_handle = spawn_pipe_drain(child.stdout.take());
    let stderr_handle = spawn_pipe_drain(child.stderr.take());

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AtRestError::Message(
                    "读取 WorkBuddy 构建密钥超时，请重试".into(),
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AtRestError::Message(format!(
                    "等待 WorkBuddy 客户端读取密钥失败：{e}"
                )));
            }
        }
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

fn run_helper(exe: &Path) -> Result<[u8; 32], AtRestError> {
    let mut cmd = Command::new(exe);
    cmd.args(["-e", HELPER_SCRIPT]);
    for (k, _) in std::env::vars_os() {
        let upper = k.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("NODE_")
            || upper.starts_with("ELECTRON_")
            || upper.starts_with("WORKBUDDY_")
        {
            cmd.env_remove(&k);
        }
    }
    cmd.env("ELECTRON_RUN_AS_NODE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = run_command_with_timeout(&mut cmd, HELPER_TIMEOUT)?;
    let stdout = parse_helper_key_output(&output.stdout).unwrap_or_default();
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
        let env_roots = standard_env_roots();
        let cands = desktop_candidates_from_env(&env_roots, None, &[]);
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

    #[test]
    fn desktop_candidates_includes_explicit_drives_and_registry_roots_with_versioned_first() {
        let tmp = std::env::temp_dir().join(format!("wb2a_atrest_reg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let reg_root = tmp.join("WorkBuddyAI");
        let ver_dir = reg_root.join("versions").join("5.13.4");
        std::fs::create_dir_all(&ver_dir).unwrap();
        let env_base = tmp.join("env_base");
        std::fs::create_dir_all(&env_base).unwrap();

        let cands = desktop_candidates_from_env(
            std::slice::from_ref(&env_base),
            Some("D"),
            std::slice::from_ref(&reg_root),
        );
        let norm: Vec<String> = cands
            .iter()
            .map(|p| p.to_string_lossy().replace('\\', "/").to_ascii_lowercase())
            .collect();
        let ver_idx = norm
            .iter()
            .position(|s| s.ends_with("/workbuddyai/versions/5.13.4/workbuddyai-app.exe"))
            .expect("registry versioned exe must be discovered");
        let stub_idx = norm
            .iter()
            .position(|s| s.ends_with("/env_base/workbuddy/workbuddy.exe"))
            .expect("env fallback exe must remain");
        assert!(
            ver_idx < stub_idx,
            "versioned app.exe from registry must precede root stub fallback"
        );
        assert!(
            norm.iter().any(|s| s == "d:/workbuddyai/workbuddyai.exe"),
            "explicit WORKBUDDY_TURING_DRIVES=D must include D:\\WorkBuddyAI"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn desktop_candidates_prefers_activation_record_over_higher_semver_dir() {
        let tmp = std::env::temp_dir().join(format!("wb2a_atrest_act_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let reg_root = tmp.join("WorkBuddy");
        let v_active = reg_root.join("versions").join("5.12.0");
        let v_staged = reg_root.join("versions").join("5.14.0");
        std::fs::create_dir_all(&v_active).unwrap();
        std::fs::create_dir_all(&v_staged).unwrap();
        std::fs::write(
            reg_root.join("activation.record"),
            "WB-ACTIVATION-1\nline2\nline3\n5.12.0\n",
        )
        .unwrap();

        let cands = desktop_candidates_from_env(&[], None, std::slice::from_ref(&reg_root));
        let norm: Vec<String> = cands
            .iter()
            .map(|p| p.to_string_lossy().replace('\\', "/").to_ascii_lowercase())
            .collect();
        let active_idx = norm
            .iter()
            .position(|s| s.ends_with("/versions/5.12.0/workbuddy-app.exe"))
            .expect("activated version must be listed");
        let staged_idx = norm
            .iter()
            .position(|s| s.ends_with("/versions/5.14.0/workbuddy-app.exe"))
            .expect("staged version must stay as fallback");
        assert!(
            active_idx < staged_idx,
            "activation.record version 5.12.0 must precede higher semver 5.14.0: {norm:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_uninstall_install_root_and_display_name_filter() {
        assert!(is_workbuddy_desktop_display_name("WorkBuddy AI 5.13.4"));
        assert!(is_workbuddy_desktop_display_name("WorkBuddy 5.12.3"));
        assert!(!is_workbuddy_desktop_display_name("workbuddy2api"));
        assert!(!is_workbuddy_desktop_display_name("Other App"));

        assert_eq!(
            parse_uninstall_install_roots(
                Some(r#"  "D:\workbuddyai"  "#),
                Some(r"C:\fallback\WorkBuddy.exe,0"),
            ),
            vec![
                PathBuf::from(r"D:\workbuddyai"),
                PathBuf::from(r"C:\fallback"),
            ]
        );
        // Case-insensitive dedup keeps InstallLocation only once when both match.
        assert_eq!(
            parse_uninstall_install_roots(
                Some(r"D:\WorkBuddyAI"),
                Some(r#""d:\workbuddyai\WorkBuddyAI.exe",0"#),
            ),
            vec![PathBuf::from(r"D:\WorkBuddyAI")]
        );
        assert_eq!(
            parse_uninstall_install_roots(None, Some(r#"D:\workbuddy\WorkBuddy.exe,0"#)),
            vec![PathBuf::from(r"D:\workbuddy")]
        );
        assert_eq!(
            parse_uninstall_install_roots(None, Some(r#""D:\workbuddyai\WorkBuddyAI.exe",0"#)),
            vec![PathBuf::from(r"D:\workbuddyai")]
        );
        assert!(parse_uninstall_install_roots(Some("  "), Some("")).is_empty());

        // Helper stdout tolerates launcher prefix log lines.
        let sample_key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let noisy = format!("[launcher] boot ok\n{sample_key}\n");
        assert_eq!(parse_helper_key_output(noisy.as_bytes()), Some(sample_key.to_owned()));
        assert_eq!(parse_helper_key_output(b"[launcher] only noise\n"), None);
    }

    #[test]
    fn run_command_with_timeout_drains_large_stdout_and_stderr_without_deadlock() {
        use std::io::Write;
        const CHILD_MODE_ENV: &str = "WB2A_ATREST_PIPE_CHILD_MODE";
        if let Ok(mode) = std::env::var(CHILD_MODE_ENV) {
            if mode == "flood" {
                let out_chunk = vec![b'O'; 128 * 1024];
                let err_chunk = vec![b'E'; 128 * 1024];
                let mut stdout = std::io::stdout().lock();
                let mut stderr = std::io::stderr().lock();
                stdout.write_all(&out_chunk).unwrap();
                stdout.flush().unwrap();
                stderr.write_all(&err_chunk).unwrap();
                stderr.flush().unwrap();
                return;
            }
            if mode == "sleep" {
                std::thread::sleep(Duration::from_secs(5));
                return;
            }
        }

        let exe = std::env::current_exe().unwrap();
        let mut flood_cmd = Command::new(&exe);
        flood_cmd
            .args([
                "--exact",
                "key_resolver::tests::run_command_with_timeout_drains_large_stdout_and_stderr_without_deadlock",
            ])
            .env(CHILD_MODE_ENV, "flood")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = run_command_with_timeout(&mut flood_cmd, Duration::from_secs(2))
            .expect("concurrent pipe draining must prevent 4KB pipe deadlock");
        assert!(output.status.success());
        assert!(
            output.stdout.windows(128 * 1024).any(|w| w.iter().all(|&b| b == b'O')),
            "full 128KB stdout must be captured without truncation/deadlock"
        );
        assert!(
            output.stderr.windows(128 * 1024).any(|w| w.iter().all(|&b| b == b'E')),
            "full 128KB stderr must be captured without truncation/deadlock"
        );

        let mut sleep_cmd = Command::new(&exe);
        sleep_cmd
            .args([
                "--exact",
                "key_resolver::tests::run_command_with_timeout_drains_large_stdout_and_stderr_without_deadlock",
            ])
            .env(CHILD_MODE_ENV, "sleep")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let t0 = Instant::now();
        let err = run_command_with_timeout(&mut sleep_cmd, Duration::from_millis(200))
            .expect_err("stalled child must time out");
        assert!(err.to_string().contains("超时"), "unexpected error: {err}");
        assert!(t0.elapsed() < Duration::from_secs(2));
    }
}

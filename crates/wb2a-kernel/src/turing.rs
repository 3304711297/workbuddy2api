//! Controlled Turing device-token provider with strict SDK validation,
//! singleflight deduplication, monotonic caching, and WorkBuddy Electron Node fallback.

use parking_lot::Mutex;
use serde::Deserialize;
use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;
use wb2a_types::fs_util::env_nonempty;

pub const TURING_TTL: Duration = Duration::from_secs(600);
pub const TURING_FAIL_BACKOFF: Duration = Duration::from_secs(60);
const HELPER_TIMEOUT: Duration = Duration::from_secs(20);

const REL_SDK_PATHS: [&str; 2] = [
    "resources/app.asar.unpacked/native/turing-sdk",
    "resources/native/turing-sdk",
];

const BASE_ENV_KEYS: [&str; 6] = [
    "LOCALAPPDATA",
    "APPDATA",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "USERPROFILE",
    "HOME",
];

#[derive(Debug, Deserialize)]
struct PackageMeta {
    name: Option<String>,
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HelperOutput {
    token: Option<String>,
}

fn dir_contains_ignore_case(dir: &Path, target: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(target))
    })
}

fn dir_has_turing_node_binary(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let Some(name) = entry.file_name().to_str().map(|s| s.to_ascii_lowercase()) else {
            return false;
        };
        if !name.ends_with(".node") {
            return false;
        }
        name.starts_with("turingsdk")
            || name.starts_with("turing_sdk")
            || name.starts_with("turing-sdk")
    })
}

fn package_json_marks_turing(dir: &Path) -> bool {
    let pkg_path = dir.join("package.json");
    let Ok(raw) = std::fs::read_to_string(pkg_path) else {
        return false;
    };
    let Ok(meta) = serde_json::from_str::<PackageMeta>(&raw) else {
        return false;
    };
    let in_name = meta
        .name
        .as_deref()
        .is_some_and(|s| s.to_ascii_lowercase().contains("turing"));
    let in_desc = meta
        .description
        .as_deref()
        .is_some_and(|s| s.to_ascii_lowercase().contains("turing"));
    in_name || in_desc
}

/// Validate whether `dir` looks like a legitimate Turing SDK directory.
/// When `strict = true`, `index.cjs` alone is rejected and either `TuringShieldSDK.dll`
/// or (`turing[_-]?sdk*.node` + Turing metadata in `package.json`) is required.
pub fn looks_like_sdk(dir: &Path, strict: bool) -> bool {
    if !dir.is_dir() || !dir.join("index.cjs").is_file() {
        return false;
    }
    if !strict {
        return true;
    }
    if dir_contains_ignore_case(dir, "TuringShieldSDK.dll") {
        return true;
    }
    let has_native = dir_has_turing_node_binary(dir)
        || dir_has_turing_node_binary(&dir.join("build").join("Release"));
    has_native && package_json_marks_turing(dir)
}

fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for seg in rel.split('/') {
        out.push(seg);
    }
    out
}

fn push_unique_candidate(out: &mut Vec<PathBuf>, seen: &mut HashSet<String>, cand: PathBuf) {
    let key = cand.to_string_lossy().replace('\\', "/");
    if seen.insert(key) {
        out.push(cand);
    }
}

fn append_install_base_variants(out: &mut Vec<PathBuf>, seen: &mut HashSet<String>, base: &Path) {
    for app_dir in ["WorkBuddy", "workbuddy"] {
        let app_root = base.join(app_dir);
        for rel in REL_SDK_PATHS {
            push_unique_candidate(out, seen, join_rel(&app_root, rel));
        }
    }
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

#[derive(Debug, Clone, Default)]
pub struct SdkSearchEnv {
    pub explicit_sdk_dir: Option<String>,
    pub drives: Option<String>,
    pub base_dirs: Vec<String>,
}

impl SdkSearchEnv {
    pub fn from_process() -> Self {
        let explicit_sdk_dir = env_nonempty("WORKBUDDY_TURING_SDK_DIR");
        let drives = env_nonempty("WORKBUDDY_TURING_DRIVES");
        let mut base_dirs: Vec<String> = BASE_ENV_KEYS
            .into_iter()
            .filter_map(env_nonempty)
            .collect();
        if let Some(local) = env_nonempty("LOCALAPPDATA") {
            base_dirs.push(Path::new(&local).join("Programs").to_string_lossy().into_owned());
        }
        Self {
            explicit_sdk_dir,
            drives,
            base_dirs,
        }
    }
}

fn explicit_sdk_base_and_candidates(env: &SdkSearchEnv) -> (Option<PathBuf>, Vec<PathBuf>) {
    let Some(raw) = env.explicit_sdk_dir.as_deref().filter(|s| !s.is_empty()) else {
        return (None, Vec::new());
    };
    let explicit = std::path::absolute(Path::new(raw)).unwrap_or_else(|_| PathBuf::from(raw));
    let mut cands = Vec::new();
    let mut seen = HashSet::new();
    if looks_like_sdk(&explicit, false) {
        push_unique_candidate(&mut cands, &mut seen, explicit.clone());
    } else {
        for rel in REL_SDK_PATHS {
            push_unique_candidate(&mut cands, &mut seen, join_rel(&explicit, rel));
        }
    }
    (Some(explicit), cands)
}

/// Collect candidate Turing SDK directories from explicit search configuration.
/// Drive-root scanning is strictly disabled unless `drives` (`WORKBUDDY_TURING_DRIVES`) is set.
pub fn collect_candidate_dirs_with(env: &SdkSearchEnv) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let (_, explicit_cands) = explicit_sdk_base_and_candidates(env);
    for cand in explicit_cands {
        push_unique_candidate(&mut out, &mut seen, cand);
    }

    for base in &env.base_dirs {
        if !base.is_empty() {
            append_install_base_variants(&mut out, &mut seen, Path::new(base));
        }
    }

    if let Some(drives_raw) = env.drives.as_deref().filter(|s| !s.is_empty()) {
        for drive in parse_drive_letters(drives_raw) {
            let root = PathBuf::from(format!("{drive}:\\"));
            append_install_base_variants(&mut out, &mut seen, &root);
        }
    }
    out
}

/// Collect candidate Turing SDK directories in discovery priority order.
/// Drive-root scanning is strictly disabled unless `WORKBUDDY_TURING_DRIVES` is explicitly set.
pub fn collect_candidate_dirs() -> Vec<PathBuf> {
    collect_candidate_dirs_with(&SdkSearchEnv::from_process())
}

/// Two-round SDK selection against provided search environment.
pub fn find_sdk_dir_with(env: &SdkSearchEnv) -> Option<PathBuf> {
    let (explicit_root, _) = explicit_sdk_base_and_candidates(env);
    let explicit_key = explicit_root
        .as_ref()
        .map(|p| p.to_string_lossy().replace('\\', "/").to_ascii_lowercase());
    let candidates = collect_candidate_dirs_with(env);

    for cand in &candidates {
        if let Some(ref exp_key) = explicit_key {
            let cand_key = cand
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase();
            if &cand_key == exp_key {
                continue;
            }
        }
        if looks_like_sdk(cand, true) {
            return Some(cand.clone());
        }
    }

    if let Some(exp) = explicit_root {
        if looks_like_sdk(&exp, false) {
            return Some(exp);
        }
        for rel in REL_SDK_PATHS {
            let sub = join_rel(&exp, rel);
            if looks_like_sdk(&sub, false) {
                return Some(sub);
            }
        }
    }
    None
}

/// Two-round SDK selection: Round 1 scans non-explicit candidates with `strict = true`;
/// Round 2 falls back to explicit `WORKBUDDY_TURING_SDK_DIR` with `strict = false`.
pub fn find_sdk_dir() -> Option<PathBuf> {
    find_sdk_dir_with(&SdkSearchEnv::from_process())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeRuntime {
    Standard(PathBuf),
    ElectronAsNode(PathBuf),
}

/// Resolve Node runtime cleanly: PATH `node` -> managed `.workbuddy/binaries/node` -> `WorkBuddy.exe` (`ELECTRON_RUN_AS_NODE=1`).
pub fn find_node_runtimes(sdk_dir: Option<&Path>) -> Vec<NodeRuntime> {
    let mut runtimes = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |rt: NodeRuntime| {
        let path_str = match &rt {
            NodeRuntime::Standard(p) | NodeRuntime::ElectronAsNode(p) => {
                p.to_string_lossy().to_ascii_lowercase()
            }
        };
        if seen.insert(path_str) {
            runtimes.push(rt);
        }
    };

    if let Some(path_var) = std::env::var_os("PATH") {
        let exe_name = "node.exe";
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(exe_name);
            if cand.is_file() {
                push(NodeRuntime::Standard(cand));
            }
        }
    }

    if let Some(local) = env_nonempty("LOCALAPPDATA") {
        let base = Path::new(&local)
            .join(".workbuddy")
            .join("binaries")
            .join("node");
        for cand in [base.join("node.exe"), base.join("workspace").join("node.exe")] {
            if cand.is_file() {
                push(NodeRuntime::Standard(cand));
            }
        }
        for name in ["WorkBuddy.exe", "WorkBuddy-app.exe"] {
            let wb_exe = Path::new(&local).join("WorkBuddy").join(name);
            if wb_exe.is_file() {
                push(NodeRuntime::ElectronAsNode(wb_exe));
            }
            let prog_exe = Path::new(&local).join("Programs").join("WorkBuddy").join(name);
            if prog_exe.is_file() {
                push(NodeRuntime::ElectronAsNode(prog_exe));
            }
        }
    }

    if let Some(sdk) = sdk_dir {
        for anc in sdk.ancestors().take(6) {
            for name in ["WorkBuddy.exe", "WorkBuddy-app.exe"] {
                let wb_exe = anc.join(name);
                if wb_exe.is_file() {
                    push(NodeRuntime::ElectronAsNode(wb_exe));
                }
            }
        }
    }

    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = env_nonempty(key) {
            for name in ["WorkBuddy.exe", "WorkBuddy-app.exe"] {
                let wb_exe = Path::new(&base).join("WorkBuddy").join(name);
                if wb_exe.is_file() {
                    push(NodeRuntime::ElectronAsNode(wb_exe));
                }
            }
        }
    }
    runtimes
}

pub fn resolve_helper_script() -> Option<PathBuf> {
    if let Some(explicit) = env_nonempty("WORKBUDDY2API_TURING_HELPER") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().take(6) {
            let direct = anc.join("turing_helper.cjs");
            if direct.is_file() {
                return Some(direct);
            }
            let res = anc.join("resources").join("turing_helper.cjs");
            if res.is_file() {
                return Some(res);
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let p = cwd.join("turing_helper.cjs");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

pub const MAX_DEVICE_TOKEN_BYTES: usize = 128 * 1024;

/// 校验设备令牌：1..=128 KiB 且仅含可见 ASCII（0x21..=0x7e），避免非法字符/CRLF/超大载荷污染缓存。
pub fn is_valid_device_token(tok: &str) -> bool {
    !tok.is_empty()
        && tok.len() <= MAX_DEVICE_TOKEN_BYTES
        && tok.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

async fn run_subprocess_helper(helper: &Path, sdk_dir: Option<&Path>) -> Option<String> {
    let runtimes = find_node_runtimes(sdk_dir);
    for rt in runtimes {
        let mut cmd = match &rt {
            NodeRuntime::Standard(exe) => {
                let mut c = Command::new(exe);
                c.env_remove("ELECTRON_RUN_AS_NODE");
                c
            }
            NodeRuntime::ElectronAsNode(exe) => {
                let mut c = Command::new(exe);
                c.env("ELECTRON_RUN_AS_NODE", "1");
                c
            }
        };
        cmd.arg(helper)
            .env_remove("NODE_OPTIONS")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let Ok(child) = cmd.spawn() else {
            continue;
        };
        let Ok(Ok(out)) = tokio::time::timeout(HELPER_TIMEOUT, child.wait_with_output()).await
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&out.stdout) else {
            continue;
        };
        if let Ok(parsed) = serde_json::from_str::<HelperOutput>(text.trim()) {
            if let Some(tok) = parsed
                .token
                .map(|s| s.trim().to_owned())
                .filter(|s| is_valid_device_token(s))
            {
                return Some(tok);
            }
        }
    }
    None
}

type FetchFuture = Pin<Box<dyn Future<Output = Option<String>> + Send>>;
type FetchFn = Box<dyn Fn() -> FetchFuture + Send + Sync>;

#[derive(Debug, Default)]
struct CacheState {
    token: Option<String>,
    token_at: Option<Instant>,
    fail_at: Option<Instant>,
}

pub struct TuringTokenProvider {
    cache: Mutex<CacheState>,
    flight: tokio::sync::Mutex<()>,
    fetcher: FetchFn,
}

impl Default for TuringTokenProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for TuringTokenProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TuringTokenProvider").finish()
    }
}

impl TuringTokenProvider {
    pub fn new() -> Self {
        Self::with_fetcher(|| {
            Box::pin(async move {
                let helper = resolve_helper_script()?;
                let sdk_dir = find_sdk_dir()?;
                run_subprocess_helper(&helper, Some(&sdk_dir)).await
            })
        })
    }

    pub fn with_fetcher<F>(fetcher: F) -> Self
    where
        F: Fn() -> FetchFuture + Send + Sync + 'static,
    {
        Self {
            cache: Mutex::new(CacheState::default()),
            flight: tokio::sync::Mutex::new(()),
            fetcher: Box::new(fetcher),
        }
    }

    /// Return cached device token or fetch via singleflight mutex, backing off 60s on failure.
    pub async fn get_token(&self) -> Option<String> {
        let now = Instant::now();
        {
            let st = self.cache.lock();
            if let (Some(tok), Some(at)) = (&st.token, st.token_at) {
                if now.saturating_duration_since(at) < TURING_TTL {
                    return Some(tok.clone());
                }
            } else if let Some(fail_at) = st.fail_at {
                if now.saturating_duration_since(fail_at) < TURING_FAIL_BACKOFF {
                    return None;
                }
            }
        }

        let _flight = self.flight.lock().await;
        let now2 = Instant::now();
        {
            let st = self.cache.lock();
            if let (Some(tok), Some(at)) = (&st.token, st.token_at) {
                if now2.saturating_duration_since(at) < TURING_TTL {
                    return Some(tok.clone());
                }
            } else if let Some(fail_at) = st.fail_at {
                if now2.saturating_duration_since(fail_at) < TURING_FAIL_BACKOFF {
                    return None;
                }
            }
        }

        let fetched = (self.fetcher)().await;
        let mut st = self.cache.lock();
        let done_at = Instant::now();
        match fetched {
            Some(tok) if !tok.trim().is_empty() => {
                let trimmed = tok.trim().to_owned();
                st.token = Some(trimmed.clone());
                st.token_at = Some(done_at);
                st.fail_at = None;
                Some(trimmed)
            }
            _ => {
                st.token = None;
                st.token_at = None;
                st.fail_at = Some(done_at);
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use uuid::Uuid;

    #[test]
    fn find_sdk_dir_prefers_strict_regular_over_explicit_and_disables_default_drive_scan() {
        let sandbox = std::env::temp_dir().join(format!("wb2a_findsdk_{}", Uuid::new_v4().simple()));
        let regular = sandbox
            .join("local")
            .join("WorkBuddy")
            .join("resources")
            .join("app.asar.unpacked")
            .join("native")
            .join("turing-sdk");
        let explicit_strong = sandbox.join("explicit_strong");
        std::fs::create_dir_all(&regular).unwrap();
        std::fs::create_dir_all(&explicit_strong).unwrap();
        for d in [&regular, &explicit_strong] {
            std::fs::write(d.join("index.cjs"), "").unwrap();
            std::fs::write(d.join("turing_sdk.node"), "").unwrap();
            std::fs::write(d.join("package.json"), r#"{"name":"workbuddy-turing-sdk"}"#).unwrap();
        }

        let env = SdkSearchEnv {
            explicit_sdk_dir: Some(explicit_strong.to_string_lossy().into_owned()),
            drives: None,
            base_dirs: vec![sandbox.join("local").to_string_lossy().into_owned()],
        };

        assert_eq!(find_sdk_dir_with(&env).as_deref(), Some(regular.as_path()));
        let cands = collect_candidate_dirs_with(&env);
        assert!(!cands.iter().any(|p| {
            let s = p.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
            s.starts_with("z:/")
        }));

        let env_z = SdkSearchEnv {
            explicit_sdk_dir: None,
            drives: Some("Z,Z:".to_owned()),
            base_dirs: vec![],
        };
        let with_z = collect_candidate_dirs_with(&env_z);
        let z_count = with_z
            .iter()
            .filter(|p| {
                let s = p.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
                s.starts_with("z:/workbuddy/")
            })
            .count();
        assert_eq!(z_count, 4);

        let _ = std::fs::remove_dir_all(&sandbox);
    }

    #[tokio::test]
    async fn turing_provider_singleflights_concurrent_misses_and_caches_token() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let provider = Arc::new(TuringTokenProvider::with_fetcher(move || {
            let c = Arc::clone(&calls_ref);
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                Some("v3:test-token".to_owned())
            })
        }));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let p = Arc::clone(&provider);
            handles.push(tokio::spawn(async move { p.get_token().await }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap().as_deref(), Some("v3:test-token"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn turing_provider_negative_cache_backs_off_after_failure() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let provider = TuringTokenProvider::with_fetcher(move || {
            let c = Arc::clone(&calls_ref);
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                None
            })
        });
        assert_eq!(provider.get_token().await, None);
        assert_eq!(provider.get_token().await, None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn validates_device_token_ascii_and_128k_cap() {
        let valid_38k = format!("v3:{}", "A".repeat(38 * 1024));
        assert!(is_valid_device_token(&valid_38k));
        assert!(is_valid_device_token(&"x".repeat(MAX_DEVICE_TOKEN_BYTES)));
        assert!(!is_valid_device_token(""));
        assert!(!is_valid_device_token(&"x".repeat(MAX_DEVICE_TOKEN_BYTES + 1)));
        assert!(!is_valid_device_token("v3:bad token"));
        assert!(!is_valid_device_token("v3:bad\ntoken"));
        assert!(!is_valid_device_token("v3:中文"));
    }
}

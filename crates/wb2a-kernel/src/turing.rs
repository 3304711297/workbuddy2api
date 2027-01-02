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

/// Target Turing SDK channel variant matching the account domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdkVariant {
    Domestic,
    Overseas,
}

impl SdkVariant {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Domestic => "domestic",
            Self::Overseas => "overseas",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SdkVariantStatus {
    None,
    Valid(String),
    Invalid,
}

struct StrictVariantMarker(String);

impl<'de> Deserialize<'de> for StrictVariantMarker {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MarkerVisitor;
        impl<'de> serde::de::Visitor<'de> for MarkerVisitor {
            type Value = StrictVariantMarker;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object with a single non-empty string 'variant' field")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut found: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "variant" {
                        if found.is_some() {
                            return Err(serde::de::Error::duplicate_field("variant"));
                        }
                        let raw: String = map.next_value()?;
                        let trimmed = raw.trim().to_ascii_lowercase();
                        if trimmed.is_empty() {
                            return Err(serde::de::Error::custom("empty variant"));
                        }
                        found = Some(trimmed);
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                found
                    .map(StrictVariantMarker)
                    .ok_or_else(|| serde::de::Error::missing_field("variant"))
            }
        }
        deserializer.deserialize_map(MarkerVisitor)
    }
}

fn parse_version_tuple(name: &str) -> Vec<u32> {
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
    nums
}

fn inspect_sdk_variant(dir: &Path) -> SdkVariantStatus {
    let mut resolved: Option<String> = None;
    for p in [
        dir.join("build").join("Release").join("turing-sdk-variant.json"),
        dir.join("turing-sdk-variant.json"),
    ] {
        match std::fs::symlink_metadata(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return SdkVariantStatus::Invalid,
            Ok(meta) if !meta.file_type().is_file() => return SdkVariantStatus::Invalid,
            Ok(_) => {}
        }
        let Ok(raw) = std::fs::read_to_string(&p) else {
            return SdkVariantStatus::Invalid;
        };
        let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let Ok(marker) = serde_json::from_str::<StrictVariantMarker>(clean) else {
            return SdkVariantStatus::Invalid;
        };
        if let Some(ref prev) = resolved {
            if prev != &marker.0 {
                return SdkVariantStatus::Invalid;
            }
        } else {
            resolved = Some(marker.0);
        }
    }
    match resolved {
        Some(v) => SdkVariantStatus::Valid(v),
        None => SdkVariantStatus::None,
    }
}

fn explicit_variant_allowed(dir: &Path, target: SdkVariant) -> bool {
    match inspect_sdk_variant(dir) {
        SdkVariantStatus::None => true,
        SdkVariantStatus::Valid(v) => v == target.as_str(),
        SdkVariantStatus::Invalid => false,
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
            Some((parse_version_tuple(&name), name, path))
        })
        .collect();
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    items.into_iter().map(|(_, _, p)| p).collect()
}

fn append_app_root_candidates(
    out: &mut Vec<PathBuf>,
    seen: &mut HashSet<String>,
    app_root: &Path,
) {
    let versions_dir = app_root.join("versions");
    for ver_dir in list_sorted_version_dirs(&versions_dir, None) {
        for rel in REL_SDK_PATHS {
            push_unique_candidate(out, seen, join_rel(&ver_dir, rel));
        }
    }
    for rel in REL_SDK_PATHS {
        push_unique_candidate(out, seen, join_rel(app_root, rel));
    }
    for ver_dir in list_sorted_version_dirs(app_root, Some("app-")) {
        for rel in REL_SDK_PATHS {
            push_unique_candidate(out, seen, join_rel(&ver_dir, rel));
        }
    }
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
/// Accepts `index.cjs` (preferred) or bare `turing[_-]?sdk*.node` fallback.
/// When `strict = true`, either `TuringShieldSDK.dll` or (`turing[_-]?sdk*.node` + Turing metadata in `package.json`) is required.
pub fn looks_like_sdk(dir: &Path, strict: bool) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let has_index = dir.join("index.cjs").is_file();
    let has_native = dir_has_turing_node_binary(dir)
        || dir_has_turing_node_binary(&dir.join("build").join("Release"));
    if !has_index && !has_native {
        return false;
    }
    if !strict {
        return true;
    }
    if dir_contains_ignore_case(dir, "TuringShieldSDK.dll") {
        return true;
    }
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
    for app_dir in ["WorkBuddy", "workbuddy", "WorkBuddyAI", "workbuddyai"] {
        let app_root = base.join(app_dir);
        append_app_root_candidates(out, seen, &app_root);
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
        append_app_root_candidates(&mut cands, &mut seen, &explicit);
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

/// Two-round SDK selection against provided search environment for the requested channel variant.
/// For `SdkVariant::Overseas`, Round 1 accepts only `variant == "overseas"` and never falls back to domestic.
pub fn find_sdk_dir_for_variant_with(env: &SdkSearchEnv, variant: SdkVariant) -> Option<PathBuf> {
    let (explicit_root, _) = explicit_sdk_base_and_candidates(env);
    let explicit_key = explicit_root
        .as_ref()
        .map(|p| p.to_string_lossy().replace('\\', "/").to_ascii_lowercase());
    let candidates = collect_candidate_dirs_with(env);

    let mut fallback_unspecified: Option<PathBuf> = None;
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
        if !looks_like_sdk(cand, true) {
            continue;
        }
        match (variant, inspect_sdk_variant(cand)) {
            (SdkVariant::Overseas, SdkVariantStatus::Valid(ref v)) if v == "overseas" => {
                return Some(cand.clone())
            }
            (SdkVariant::Overseas, _) => continue,
            (SdkVariant::Domestic, SdkVariantStatus::Valid(ref v)) if v == "domestic" => {
                return Some(cand.clone())
            }
            (SdkVariant::Domestic, SdkVariantStatus::Valid(_))
            | (SdkVariant::Domestic, SdkVariantStatus::Invalid) => continue,
            (SdkVariant::Domestic, SdkVariantStatus::None) => {
                if fallback_unspecified.is_none() {
                    fallback_unspecified = Some(cand.clone());
                }
            }
        }
    }
    if variant == SdkVariant::Domestic && fallback_unspecified.is_some() {
        return fallback_unspecified;
    }

    if let Some(exp) = explicit_root {
        if looks_like_sdk(&exp, false) && explicit_variant_allowed(&exp, variant) {
            return Some(exp);
        }
        for rel in REL_SDK_PATHS {
            let sub = join_rel(&exp, rel);
            if looks_like_sdk(&sub, false) && explicit_variant_allowed(&sub, variant) {
                return Some(sub);
            }
        }
    }
    None
}

/// Two-round SDK selection against provided search environment (domestic default).
pub fn find_sdk_dir_with(env: &SdkSearchEnv) -> Option<PathBuf> {
    find_sdk_dir_for_variant_with(env, SdkVariant::Domestic)
}

/// Two-round SDK selection for a specific channel variant.
pub fn find_sdk_dir_for_variant(variant: SdkVariant) -> Option<PathBuf> {
    find_sdk_dir_for_variant_with(&SdkSearchEnv::from_process(), variant)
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

/// Push Electron runtimes from `dir`, preferring `WorkBuddy*-app.exe` and only
/// accepting `WorkBuddy*.exe` when sibling `resources/` exists (avoids outer Squirrel stubs).
fn append_electron_runtimes_in_dir(dir: &Path, push: &mut impl FnMut(NodeRuntime)) {
    let has_resources = dir.join("resources").is_dir();
    for name in ["WorkBuddyAI-app.exe", "WorkBuddy-app.exe"] {
        let app_exe = dir.join(name);
        if app_exe.is_file() {
            push(NodeRuntime::ElectronAsNode(app_exe));
        }
    }
    if has_resources {
        for name in ["WorkBuddyAI.exe", "WorkBuddy.exe"] {
            let wb_exe = dir.join(name);
            if wb_exe.is_file() {
                push(NodeRuntime::ElectronAsNode(wb_exe));
            }
        }
    }
}

fn append_electron_runtimes_under_app_root(app_root: &Path, push: &mut impl FnMut(NodeRuntime)) {
    for ver_dir in list_sorted_version_dirs(&app_root.join("versions"), None) {
        append_electron_runtimes_in_dir(&ver_dir, push);
    }
    append_electron_runtimes_in_dir(app_root, push);
    for ver_dir in list_sorted_version_dirs(app_root, Some("app-")) {
        append_electron_runtimes_in_dir(&ver_dir, push);
    }
}

/// Resolve Node runtime cleanly: PATH `node` -> managed `.workbuddy/binaries/node` -> `WorkBuddy*-app.exe` / `WorkBuddy*.exe` (`ELECTRON_RUN_AS_NODE=1`).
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
    }

    if let Some(sdk) = sdk_dir {
        for anc in sdk.ancestors().take(6) {
            append_electron_runtimes_in_dir(anc, &mut push);
        }
    }

    if let Some(local) = env_nonempty("LOCALAPPDATA") {
        for app_dir in ["WorkBuddy", "WorkBuddyAI"] {
            append_electron_runtimes_under_app_root(&Path::new(&local).join(app_dir), &mut push);
            append_electron_runtimes_under_app_root(
                &Path::new(&local).join("Programs").join(app_dir),
                &mut push,
            );
        }
    }

    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = env_nonempty(key) {
            for app_dir in ["WorkBuddy", "WorkBuddyAI"] {
                append_electron_runtimes_under_app_root(&Path::new(&base).join(app_dir), &mut push);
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

#[cfg(any(windows, test))]
const MINIMAL_WINDOWS_ENV_KEYS: [&str; 17] = [
    "SystemRoot",
    "WINDIR",
    "SystemDrive",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "LOCALAPPDATA",
    "APPDATA",
    "ProgramData",
    "ComSpec",
    "PATH",
    "PATHEXT",
    "WORKBUDDY_TURING_CHANNEL_ID",
    "WORKBUDDY_TURING_PRODUCT_NAME",
    "WORKBUDDY_TURING_VERSION",
    "WORKBUDDY_TURING_TMF_SERVER_URL",
    "WORKBUDDY_TURING_DRIVES",
];

#[cfg(any(windows, test))]
fn select_minimal_windows_env<I>(vars: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    vars.into_iter()
        .filter(|(k, _)| {
            MINIMAL_WINDOWS_ENV_KEYS
                .iter()
                .any(|allowed| k.eq_ignore_ascii_case(allowed))
        })
        .collect()
}

async fn run_subprocess_helper(
    helper: &Path,
    sdk_dir: Option<&Path>,
    variant: SdkVariant,
) -> Option<String> {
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
        #[cfg(windows)]
        {
            cmd.env_clear();
            for (k, v) in select_minimal_windows_env(std::env::vars()) {
                cmd.env(k, v);
            }
            if matches!(rt, NodeRuntime::ElectronAsNode(_)) {
                cmd.env("ELECTRON_RUN_AS_NODE", "1");
            }
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.arg(helper)
            .env("WORKBUDDY_TURING_VARIANT", variant.as_str())
            .env_remove("NODE_OPTIONS")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(sdk) = sdk_dir {
            cmd.env("WORKBUDDY_TURING_SDK_DIR", sdk);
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
type VariantFetchFn = Box<dyn Fn(SdkVariant) -> FetchFuture + Send + Sync>;

#[derive(Debug, Default)]
struct CacheState {
    token: Option<String>,
    token_at: Option<Instant>,
    fail_at: Option<Instant>,
}

pub struct TuringTokenProvider {
    domestic_cache: Mutex<CacheState>,
    overseas_cache: Mutex<CacheState>,
    domestic_flight: tokio::sync::Mutex<()>,
    overseas_flight: tokio::sync::Mutex<()>,
    fetcher: VariantFetchFn,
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
        Self::with_variant_fetcher(|variant| {
            Box::pin(async move {
                let helper = resolve_helper_script()?;
                let sdk_dir = find_sdk_dir_for_variant(variant)?;
                run_subprocess_helper(&helper, Some(&sdk_dir), variant).await
            })
        })
    }

    pub fn with_fetcher<F>(fetcher: F) -> Self
    where
        F: Fn() -> FetchFuture + Send + Sync + 'static,
    {
        Self::with_variant_fetcher(move |_variant| fetcher())
    }

    pub fn with_variant_fetcher<F>(fetcher: F) -> Self
    where
        F: Fn(SdkVariant) -> FetchFuture + Send + Sync + 'static,
    {
        Self {
            domestic_cache: Mutex::new(CacheState::default()),
            overseas_cache: Mutex::new(CacheState::default()),
            domestic_flight: tokio::sync::Mutex::new(()),
            overseas_flight: tokio::sync::Mutex::new(()),
            fetcher: Box::new(fetcher),
        }
    }

    /// Return cached domestic device token or fetch via singleflight mutex, backing off 60s on failure.
    pub async fn get_token(&self) -> Option<String> {
        self.get_token_for(SdkVariant::Domestic).await
    }

    /// Return cached device token for the given SDK channel variant (isolated cache & singleflight).
    pub async fn get_token_for(&self, variant: SdkVariant) -> Option<String> {
        let (cache, flight) = match variant {
            SdkVariant::Domestic => (&self.domestic_cache, &self.domestic_flight),
            SdkVariant::Overseas => (&self.overseas_cache, &self.overseas_flight),
        };
        let now = Instant::now();
        {
            let st = cache.lock();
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

        let _flight = flight.lock().await;
        let now2 = Instant::now();
        {
            let st = cache.lock();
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

        let fetched = (self.fetcher)(variant).await;
        let mut st = cache.lock();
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

    #[test]
    fn find_sdk_dir_scans_versions_desc_prefers_domestic_and_rejects_no_index_cjs() {
        let sandbox =
            std::env::temp_dir().join(format!("wb2a_ver_sdk_{}", Uuid::new_v4().simple()));
        let app_root = sandbox.join("WorkBuddy");
        let make_ver = |ver: &str, variant: Option<&str>| {
            let sdk = app_root
                .join("versions")
                .join(ver)
                .join("resources")
                .join("app.asar.unpacked")
                .join("native")
                .join("turing-sdk");
            std::fs::create_dir_all(sdk.join("build").join("Release")).unwrap();
            std::fs::write(sdk.join("index.cjs"), "").unwrap();
            std::fs::write(sdk.join("turing_sdk.node"), "").unwrap();
            std::fs::write(sdk.join("package.json"), r#"{"name":"workbuddy-turing-sdk"}"#).unwrap();
            if let Some(v) = variant {
                std::fs::write(
                    sdk.join("build").join("Release").join("turing-sdk-variant.json"),
                    format!(r#"{{"variant":"{v}"}}"#),
                )
                .unwrap();
            }
            sdk
        };
        let _stub = make_ver(".5.13.9.stub", Some("domestic"));
        let _older = make_ver("5.9.9", Some("domestic"));
        let latest_domestic = make_ver("5.13.2", Some("domestic"));
        let _overseas = make_ver("5.13.4", Some("overseas"));

        // 仅含任意非 turing .node（无 index.cjs）仍须严格/宽松双拒；合规裸 turing_sdk.node 允许回落
        let evil_node = sandbox.join("evil-bare-node");
        std::fs::create_dir_all(&evil_node).unwrap();
        std::fs::write(evil_node.join("evil.node"), "").unwrap();
        std::fs::write(evil_node.join("package.json"), r#"{"name":"workbuddy-turing-sdk"}"#)
            .unwrap();
        assert!(!looks_like_sdk(&evil_node, true));
        assert!(!looks_like_sdk(&evil_node, false));

        let bare_valid = sandbox.join("bare-node");
        std::fs::create_dir_all(&bare_valid).unwrap();
        std::fs::write(bare_valid.join("turing_sdk.node"), "").unwrap();
        std::fs::write(bare_valid.join("package.json"), r#"{"name":"workbuddy-turing-sdk"}"#)
            .unwrap();
        assert!(looks_like_sdk(&bare_valid, true));
        assert!(looks_like_sdk(&bare_valid, false));

        let env = SdkSearchEnv {
            explicit_sdk_dir: None,
            drives: None,
            base_dirs: vec![sandbox.to_string_lossy().into_owned()],
        };
        assert_eq!(find_sdk_dir_with(&env).as_deref(), Some(latest_domestic.as_path()));

        // 外层 Squirrel WorkBuddy.exe（无同级 resources/）必须跳过；同级 WorkBuddy-app.exe 优先
        std::fs::write(app_root.join("WorkBuddy.exe"), "stub").unwrap();
        let ver_dir = app_root.join("versions").join("5.13.2");
        let app_exe = ver_dir.join("WorkBuddy-app.exe");
        let inner_wb = ver_dir.join("WorkBuddy.exe");
        std::fs::write(&app_exe, "electron").unwrap();
        std::fs::write(&inner_wb, "electron").unwrap();

        let mut found = Vec::new();
        append_electron_runtimes_under_app_root(&app_root, &mut |rt| found.push(rt));
        assert_eq!(
            found,
            vec![
                NodeRuntime::ElectronAsNode(app_exe),
                NodeRuntime::ElectronAsNode(inner_wb),
            ]
        );

        let _ = std::fs::remove_dir_all(&sandbox);
    }

    #[test]
    fn find_sdk_dir_skips_overseas_only_in_strict_round() {
        let sandbox =
            std::env::temp_dir().join(format!("wb2a_overseas_{}", Uuid::new_v4().simple()));
        let sdk = sandbox
            .join("WorkBuddy")
            .join("versions")
            .join("5.13.4")
            .join("resources")
            .join("app.asar.unpacked")
            .join("native")
            .join("turing-sdk");
        std::fs::create_dir_all(sdk.join("build").join("Release")).unwrap();
        std::fs::write(sdk.join("index.cjs"), "").unwrap();
        std::fs::write(sdk.join("turing_sdk.node"), "").unwrap();
        std::fs::write(sdk.join("package.json"), r#"{"name":"workbuddy-turing-sdk"}"#).unwrap();
        std::fs::write(
            sdk.join("build").join("Release").join("turing-sdk-variant.json"),
            r#"{"variant":"overseas"}"#,
        )
        .unwrap();

        let env = SdkSearchEnv {
            explicit_sdk_dir: None,
            drives: None,
            base_dirs: vec![sandbox.to_string_lossy().into_owned()],
        };
        assert_eq!(find_sdk_dir_with(&env), None);
        assert_eq!(
            find_sdk_dir_for_variant_with(&env, SdkVariant::Overseas).as_deref(),
            Some(sdk.as_path())
        );
        let _ = std::fs::remove_dir_all(&sandbox);
    }

    #[tokio::test]
    async fn turing_provider_isolates_domestic_and_overseas_caches() {
        let dom_calls = Arc::new(AtomicUsize::new(0));
        let ov_calls = Arc::new(AtomicUsize::new(0));
        let d_ref = Arc::clone(&dom_calls);
        let o_ref = Arc::clone(&ov_calls);
        let provider = TuringTokenProvider::with_variant_fetcher(move |variant| {
            let d = Arc::clone(&d_ref);
            let o = Arc::clone(&o_ref);
            Box::pin(async move {
                match variant {
                    SdkVariant::Domestic => {
                        d.fetch_add(1, Ordering::SeqCst);
                        Some("v3:dom".to_owned())
                    }
                    SdkVariant::Overseas => {
                        o.fetch_add(1, Ordering::SeqCst);
                        Some("v3:ov".to_owned())
                    }
                }
            })
        });

        assert_eq!(provider.get_token().await.as_deref(), Some("v3:dom"));
        assert_eq!(
            provider.get_token_for(SdkVariant::Overseas).await.as_deref(),
            Some("v3:ov")
        );
        assert_eq!(provider.get_token().await.as_deref(), Some("v3:dom"));
        assert_eq!(
            provider.get_token_for(SdkVariant::Overseas).await.as_deref(),
            Some("v3:ov")
        );
        assert_eq!(dom_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ov_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn looks_like_sdk_allows_verified_bare_node_and_rejects_unmarked_node() {
        let sandbox =
            std::env::temp_dir().join(format!("wb2a_bare_node_{}", Uuid::new_v4().simple()));
        let unmarked = sandbox.join("unmarked");
        std::fs::create_dir_all(&unmarked).unwrap();
        std::fs::write(unmarked.join("turing_sdk.node"), "").unwrap();
        std::fs::write(unmarked.join("package.json"), r#"{"name":"unrelated"}"#).unwrap();
        assert!(!looks_like_sdk(&unmarked, true));
        assert!(looks_like_sdk(&unmarked, false));

        let random = sandbox.join("random");
        std::fs::create_dir_all(&random).unwrap();
        std::fs::write(random.join("evil.node"), "").unwrap();
        assert!(!looks_like_sdk(&random, true));
        assert!(!looks_like_sdk(&random, false));

        let valid_bare = sandbox.join("valid-bare");
        std::fs::create_dir_all(valid_bare.join("build").join("Release")).unwrap();
        std::fs::write(valid_bare.join("build").join("Release").join("turing_sdk.node"), "").unwrap();
        std::fs::write(valid_bare.join("package.json"), r#"{"name":"workbuddy-turing-sdk"}"#).unwrap();
        assert!(looks_like_sdk(&valid_bare, true));

        let _ = std::fs::remove_dir_all(&sandbox);
    }

    #[test]
    fn inspect_sdk_variant_rejects_duplicate_keys_conflicts_and_malformed_markers() {
        let sandbox =
            std::env::temp_dir().join(format!("wb2a_var_strict_{}", Uuid::new_v4().simple()));
        let make_sdk = |name: &str| {
            let dir = sandbox.join(name);
            std::fs::create_dir_all(dir.join("build").join("Release")).unwrap();
            std::fs::write(dir.join("index.cjs"), "// ok").unwrap();
            std::fs::write(dir.join("turing_sdk.node"), "bin").unwrap();
            std::fs::write(dir.join("package.json"), r#"{"name":"workbuddy-turing-sdk"}"#).unwrap();
            dir
        };

        let none_sdk = make_sdk("none");
        assert_eq!(inspect_sdk_variant(&none_sdk), SdkVariantStatus::None);

        let bom_ok = make_sdk("bom-ok");
        std::fs::write(
            bom_ok.join("turing-sdk-variant.json"),
            "\u{feff}{\"variant\":\"Domestic\"}",
        )
        .unwrap();
        std::fs::write(
            bom_ok.join("build").join("Release").join("turing-sdk-variant.json"),
            r#"{"variant":"domestic"}"#,
        )
        .unwrap();
        assert_eq!(
            inspect_sdk_variant(&bom_ok),
            SdkVariantStatus::Valid("domestic".to_owned())
        );

        let dup = make_sdk("dup");
        std::fs::write(
            dup.join("turing-sdk-variant.json"),
            r#"{"variant":"domestic","variant":"overseas"}"#,
        )
        .unwrap();
        assert_eq!(inspect_sdk_variant(&dup), SdkVariantStatus::Invalid);

        let conflict = make_sdk("conflict");
        std::fs::write(conflict.join("turing-sdk-variant.json"), r#"{"variant":"domestic"}"#).unwrap();
        std::fs::write(
            conflict.join("build").join("Release").join("turing-sdk-variant.json"),
            r#"{"variant":"overseas"}"#,
        )
        .unwrap();
        assert_eq!(inspect_sdk_variant(&conflict), SdkVariantStatus::Invalid);

        let bad_dir = make_sdk("marker-dir");
        std::fs::create_dir_all(bad_dir.join("turing-sdk-variant.json")).unwrap();
        assert_eq!(inspect_sdk_variant(&bad_dir), SdkVariantStatus::Invalid);

        let empty_env = SdkSearchEnv {
            explicit_sdk_dir: Some(conflict.to_string_lossy().into_owned()),
            drives: None,
            base_dirs: Vec::new(),
        };
        assert_eq!(find_sdk_dir_for_variant_with(&empty_env, SdkVariant::Domestic), None);
        assert_eq!(find_sdk_dir_for_variant_with(&empty_env, SdkVariant::Overseas), None);

        let overseas_sdk = make_sdk("ov-explicit");
        std::fs::write(
            overseas_sdk.join("turing-sdk-variant.json"),
            r#"{"variant":"overseas"}"#,
        )
        .unwrap();
        let ov_env = SdkSearchEnv {
            explicit_sdk_dir: Some(overseas_sdk.to_string_lossy().into_owned()),
            drives: None,
            base_dirs: Vec::new(),
        };
        assert_eq!(find_sdk_dir_for_variant_with(&ov_env, SdkVariant::Domestic), None);
        assert_eq!(
            find_sdk_dir_for_variant_with(&ov_env, SdkVariant::Overseas).as_deref(),
            Some(overseas_sdk.as_path())
        );

        let _ = std::fs::remove_dir_all(&sandbox);
    }

    #[test]
    fn select_minimal_windows_env_strips_secrets_and_node_options() {
        let input = vec![
            ("SystemRoot".to_owned(), "C:\\Windows".to_owned()),
            ("Path".to_owned(), "C:\\Windows\\System32".to_owned()),
            ("USERPROFILE".to_owned(), "C:\\Users\\demo".to_owned()),
            ("WORKBUDDY_TURING_CHANNEL_ID".to_owned(), "109144".to_owned()),
            ("OPENAI_API_KEY".to_owned(), "sk-secret".to_owned()),
            ("NODE_OPTIONS".to_owned(), "--inspect".to_owned()),
            ("ELECTRON_RUN_AS_NODE".to_owned(), "1".to_owned()),
        ];
        let kept = select_minimal_windows_env(input);
        let keys: Vec<&str> = kept.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            vec!["SystemRoot", "Path", "USERPROFILE", "WORKBUDDY_TURING_CHANNEL_ID"]
        );
    }
}

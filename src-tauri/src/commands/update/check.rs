//! 更新检测主流程、版本比对逻辑与检测结果本地缓存

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use super::github::{
    fetch_compare, fetch_latest_release, fetch_target_sha, release_is_newer, SLUG,
};
use super::handoff::working_tree_dirty;
use crate::commands::shared::{atomic_write_file, env_compat, local_app_dir};

pub(super) const DEFAULT_BRANCH: &str = "main";
const REASON_RELEASE_INSTALL: &str = "release-install";
/// 检测结果缓存 TTL：有更新 24h、无更新 10min、失败 1h。
/// 失败重试更勤；「无更新」必须短（见 cache_is_fresh 的文档——键里没有远端 tip，
/// 长缓存会把远端新提交挡在门外，让「检查更新」变成复读旧答案）。
pub(super) const CHECK_TTL_MS: i64 = 24 * 60 * 60 * 1000;
pub(super) const CHECK_CLEAN_TTL_MS: i64 = 10 * 60 * 1000;
pub(super) const CHECK_FAILURE_TTL_MS: i64 = 60 * 60 * 1000;

/// 一条待展示的 commit（弹窗变更列表的一行）
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UpdateCommit {
    pub sha: String,
    pub summary: String,
    pub author: String,
    pub at: i64,
}

/// 更新检测结果（前端契约：检测失败不打断流程，返回 update_available=false + error 描述）
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct AppUpdateInfo {
    /// 是否可自更新（工作区是带 .git 的源码检出且编排脚本存在）
    pub supported: bool,
    /// 不可自更新的原因：not-a-git-checkout / no-handoff-script
    pub reason: Option<String>,
    pub branch: String,
    pub current_sha: String,
    pub target_sha: Option<String>,
    /// 落后多少个 commit；None = 有更新但数量未知（绝不编造数字）
    pub behind: Option<u32>,
    pub update_available: bool,
    /// 工作区可能有未提交改动（更新脚本会先 stash）
    pub dirty: bool,
    pub commits: Vec<UpdateCommit>,
    pub update_root: String,
    pub fetched_at: i64,
    pub error: Option<String>,
    pub message: Option<String>,
    /// NSIS 安装包渠道：最新 Release 的版本（不含前缀 v）。
    pub latest_version: Option<String>,
    /// NSIS 安装包渠道：该 Release 的下载页面。
    pub release_url: Option<String>,
}

// ---------------------------------------------------------------------------
// 本地 git 元数据读取（纯文件操作，不依赖 PATH 上有 git 可执行文件）
// ---------------------------------------------------------------------------

/// 构建时烘焙进的短 sha（由 `build.rs` 注入 `WORKBUDDY2API_BUILD_SHA`）。
///
/// ⚠️ 这是「本 exe 是哪个提交构建的」的唯一真源，**不能**改用工作树 `.git/HEAD`：
/// 本项目源码留在检出目录且更新靠就地重建，工作树 HEAD 会被 pull 推进到最新，
/// 而运行中的 exe 仍是旧提交的产物 —— 读工作树会把「运行的是旧版本」谎报成
/// 「已是最新」（真实踩到：exe 构建于 88b0f7e、工作树已到 d1cb787）。
pub fn build_sha() -> &'static str {
    env!("WORKBUDDY2API_BUILD_SHA")
}

/// 解析 `.git`：普通检出的 `.git` 是目录；worktree 下是内容为 `gitdir: <path>` 的文件。
pub(super) fn resolve_git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let raw = std::fs::read_to_string(&dot_git).ok()?;
    let target = raw.trim().strip_prefix("gitdir:")?.trim().to_string();
    let path = PathBuf::from(&target);
    let path = if path.is_absolute() { path } else { root.join(path) };
    path.is_dir().then_some(path)
}

pub(super) fn is_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 定位源码检出根目录：`WORKBUDDY2API_INSTALL_ROOT`（兼容旧名）优先，
/// 否则从可执行文件所在目录逐级向上找第一个含 `.git` 的目录。
///
/// 本机布局：`<root>/src-tauri/target/release/workbuddy2api.exe` → 上溯 3 级即 `<root>`。
pub(super) fn resolve_install_root() -> Option<PathBuf> {
    if let Some(p) = env_compat("INSTALL_ROOT")
        .map(PathBuf::from)
        .filter(|p| p.join(".git").exists())
    {
        return Some(p);
    }
    let exe = std::env::current_exe().ok()?;
    let mut dir = exe.parent()?.to_path_buf();
    for _ in 0..6 {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        dir = dir.parent()?.to_path_buf();
    }
    None
}

/// 交接脚本路径（相对安装根）。缺失即视为不可自更新。
pub(super) fn handoff_script_path(root: &Path) -> PathBuf {
    root.join("scripts").join("app-update").join("windows.ps1")
}

pub(super) fn update_branch() -> String {
    env_compat("UPDATE_BRANCH")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_BRANCH.to_string())
}

// ---------------------------------------------------------------------------
// GitHub API 载荷解析
// ---------------------------------------------------------------------------

fn install_dir_label() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|p| p.to_string_lossy().to_string()))
        .unwrap_or_default()
}

/// 把 compare 载荷映射成弹窗需要的形状。任何形状异常都返回 None，
/// 让调用方保持诚实的「有更新、数量未知」状态，而不是采信半截答案。
///
/// `ahead_by` = 远端 tip 领先本地 HEAD 的提交数，即 behind；
/// GitHub 按「旧 → 新」返回 commits，这里反转成「新 → 旧」以贴合弹窗展示。
pub(super) fn parse_compare(payload: &serde_json::Value) -> Option<(u32, Vec<UpdateCommit>)> {
    let ahead = payload.get("ahead_by")?.as_u64()?;
    let behind = u32::try_from(ahead).ok()?;

    let mut commits: Vec<UpdateCommit> = payload
        .get("commits")
        .and_then(|c| c.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|entry| {
                    let sha = entry.get("sha")?.as_str()?.to_string();
                    let body = entry.get("commit")?;
                    let message = body.get("message").and_then(|m| m.as_str()).unwrap_or("");
                    let author = body
                        .get("author")
                        .and_then(|a| a.get("name"))
                        .and_then(|n| n.as_str())
                        .unwrap_or("");
                    let at = body
                        .get("committer")
                        .and_then(|c| c.get("date"))
                        .and_then(|d| d.as_str())
                        .and_then(parse_rfc3339_secs)
                        .unwrap_or(0);
                    Some(UpdateCommit {
                        sha,
                        // 只取首行，正文不进展列表
                        summary: message.split('\n').next().unwrap_or("").trim().to_string(),
                        author: author.to_string(),
                        at,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    commits.reverse();

    Some((behind, commits))
}

/// 极简 RFC3339 → Unix 秒。仅需处理 GitHub 固定输出的 `YYYY-MM-DDTHH:MM:SSZ`。
fn parse_rfc3339_secs(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.timestamp())
}

/// 缓存是否仍然有效。缓存以「本地 HEAD + 分支」为键——
/// 一旦应用了更新或切了分支，HEAD 变化即刻失效，TTL 内不会残留假的「有更新」。
///
/// ⚠️ **键里没有远端 tip，这是有意的妥协，但因此 TTL 必须短**：
/// 远端推了新提交而本机 exe 未变时，缓存键照旧命中——「已是最新」的旧结果会被
/// 原样奉还，用户点「检查更新」却根本没发请求（真实踩到：exe=3d094fc、远端已到
/// 514fad9，弹窗仍显示「已是最新」）。因此：
/// - 「有更新」可缓存较久（24h）：用户下一步是点「立即更新」，不会反复实查；
/// - 「无更新」只缓存 10 分钟：它是「不需要动作」的答案，过期代价只是多一次 API；
/// - 失败缓存 1h：失败重试更勤。
///
/// 前端入口点击另传 `force: true` 实时实查，双保险（见 update-check.js onClick）。
pub(super) fn cache_is_fresh(cached: &AppUpdateInfo, current_sha: &str, branch: &str, now: i64) -> bool {
    if cached.current_sha != current_sha || cached.branch != branch {
        return false;
    }
    let ttl = if cached.error.is_some() {
        CHECK_FAILURE_TTL_MS
    } else if cached.update_available {
        CHECK_TTL_MS
    } else {
        CHECK_CLEAN_TTL_MS
    };
    now - cached.fetched_at < ttl
}

/// 依据 tip 比对结果产出最终状态（纯逻辑，便于单测穷举四种组合）。
pub(super) fn decide(
    current_sha: &str,
    target_sha: &str,
    compared: Option<(u32, Vec<UpdateCommit>)>,
) -> (Option<u32>, bool, Vec<UpdateCommit>) {
    if target_sha == current_sha {
        return (Some(0), false, Vec::new());
    }
    // compare 失败（限流 / 本地独有提交导致 404）时保持「有更新、数量未知」
    match compared {
        // tip 不同但本地领先 → 不是落后，不提示更新
        Some((0, _)) => (Some(0), false, Vec::new()),
        Some((behind, commits)) => (Some(behind), true, commits),
        None => (None, true, Vec::new()),
    }
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// 检查 `ancestor` 是否已是 `descendant` 的祖先（纯本地 `.git` 查询，零网络、不做 `git fetch`）。
///
/// 当本地构建自未推送的领先提交时，GitHub `/compare/{current}...{target}` 会返回 404；
/// 只要远端 `target_sha` 已经在本地 `current_sha` 的提交历史中，即可确认当前构建已包含全部远端提交。
pub(super) fn is_commit_ancestor(root: &Path, ancestor: &str, descendant: &str) -> bool {
    if !is_sha(ancestor) || !is_sha(descendant) {
        return false;
    }
    if ancestor.eq_ignore_ascii_case(descendant) {
        return true;
    }
    let mut cmd = std::process::Command::new("git");
    cmd.args(["merge-base", "--is-ancestor", ancestor, descendant])
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    matches!(cmd.output(), Ok(out) if out.status.success())
}

pub(super) fn cache_entry_still_valid(
    root: &Path,
    cached: &AppUpdateInfo,
    current_sha: &str,
    branch: &str,
    now: i64,
) -> bool {
    if !cache_is_fresh(cached, current_sha, branch, now) {
        return false;
    }
    if cached.update_available {
        if let Some(target) = cached.target_sha.as_deref() {
            if target == current_sha || is_commit_ancestor(root, target, current_sha) {
                return false;
            }
        }
    }
    true
}

pub(super) async fn evaluate_source_update<F, Fut>(
    root: &Path,
    current_sha: &str,
    target_sha: &str,
    fetch_compare_fn: F,
) -> (Option<u32>, bool, Vec<UpdateCommit>, Option<String>)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<(u32, Vec<UpdateCommit>)>>,
{
    if target_sha == current_sha {
        return (Some(0), false, Vec::new(), None);
    }
    if is_commit_ancestor(root, target_sha, current_sha) {
        let msg = format!(
            "当前构建 ({}) 本地领先远端 ({})，无需更新",
            short_sha(current_sha),
            short_sha(target_sha)
        );
        return (Some(0), false, Vec::new(), Some(msg));
    }
    let compared = fetch_compare_fn().await;
    let (behind, available, commits) = decide(current_sha, target_sha, compared);
    let message = if !available {
        Some(format!(
            "当前构建 ({}) 本地领先远端 ({})，无需更新",
            short_sha(current_sha),
            short_sha(target_sha)
        ))
    } else {
        None
    };
    (behind, available, commits, message)
}

// ---------------------------------------------------------------------------
// 网络：GitHub API
// ---------------------------------------------------------------------------


/// 无 .git 的安装包走独立渠道：能检测版本、能给出下载页，但不伪装成可自动重建。
pub(super) async fn release_install_info(current_sha: String, now: i64, branch: String) -> AppUpdateInfo {
    let current_version = env!("CARGO_PKG_VERSION");
    match fetch_latest_release().await {
        Ok(release) => {
            let update_available = release_is_newer(&release.version, current_version);
            let message = if update_available {
                format!(
                    "当前为安装包版本 v{current_version}，最新版本 v{}。请打开下载页获取新安装包并覆盖安装；配置与数据保存在 %LOCALAPPDATA%\\workbuddy2api，不会丢失。",
                    release.version
                )
            } else {
                format!("当前已是最新安装包版本（v{current_version}）。")
            };
            AppUpdateInfo {
                supported: false,
                reason: Some(REASON_RELEASE_INSTALL.into()),
                branch,
                current_sha,
                update_available,
                update_root: install_dir_label(),
                fetched_at: now,
                error: None,
                message: Some(message),
                latest_version: Some(release.version),
                release_url: Some(release.html_url),
                ..Default::default()
            }
        }
        Err(error) => AppUpdateInfo {
            supported: false,
            reason: Some(REASON_RELEASE_INSTALL.into()),
            branch,
            current_sha,
            update_root: install_dir_label(),
            fetched_at: now,
            error: Some(error),
            message: Some("无法检查安装包版本更新，请检查网络或代理后重试。".into()),
            ..Default::default()
        },
    }
}

// ---------------------------------------------------------------------------
// 缓存落盘
// ---------------------------------------------------------------------------

fn cache_path() -> PathBuf {
    local_app_dir().join("update-check.json")
}

fn read_cache() -> Option<AppUpdateInfo> {
    let raw = std::fs::read_to_string(cache_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_cache(info: &AppUpdateInfo) {
    if let Ok(raw) = serde_json::to_string_pretty(info) {
        let _ = atomic_write_file(&cache_path(), &raw);
    }
}

// ---------------------------------------------------------------------------
// 命令
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn check_app_update(force: Option<bool>) -> Result<AppUpdateInfo, String> {
    let now = chrono::Utc::now().timestamp_millis();
    let branch = update_branch();
    let current_sha = build_sha().to_string();

    // 前置：必须是带 .git 的源码检出，且编排脚本齐备。无 .git 的 NSIS 安装包
    // 走 Release 渠道：仍然能检查新版本并给出下载页，而不是一句「请重新 clone」。
    let Some(root) = resolve_install_root() else {
        if !force.unwrap_or(false) {
            if let Some(cached) = read_cache() {
                if cached.reason.as_deref() == Some(REASON_RELEASE_INSTALL)
                    && cache_is_fresh(&cached, &current_sha, &branch, now)
                {
                    return Ok(cached);
                }
            }
        }
        let result = release_install_info(current_sha, now, branch).await;
        write_cache(&result);
        return Ok(result);
    };
    let root_str = root.to_string_lossy().to_string();
    // ⚠️ 版本比对必须用「本 exe 构建时的提交」，不能用工作树 HEAD：
    // 源码留在检出目录且更新靠就地重建，工作树会被 pull 推到最新，而运行中的 exe
    // 仍是旧提交的产物 —— 读工作树会把「运行的是旧版本」谎报成「已是最新」。
    let dirty = working_tree_dirty(&root);

    if !handoff_script_path(&root).exists() {
        return Ok(AppUpdateInfo {
            supported: false,
            reason: Some("no-handoff-script".into()),
            branch,
            current_sha,
            dirty,
            update_root: root_str,
            message: Some("缺少更新编排脚本 scripts/app-update/windows.ps1，无法在应用内自更新。".into()),
            fetched_at: now,
            ..Default::default()
        });
    }

    // 缓存命中直接返回（force=true 绕过）
    if !force.unwrap_or(false) {
        if let Some(cached) = read_cache() {
            if cached.supported
                && cache_entry_still_valid(&root, &cached, &current_sha, &branch, now)
            {
                // dirty 随时可变，始终以本次实读为准
                return Ok(AppUpdateInfo {
                    dirty,
                    update_root: root_str,
                    ..cached
                });
            }
        }
    }

    let result = match fetch_target_sha(SLUG, &branch).await {
        Ok(target_sha) => {
            let (behind, update_available, commits, message) = evaluate_source_update(
                &root,
                &current_sha,
                &target_sha,
                || fetch_compare(SLUG, &current_sha, &target_sha),
            )
            .await;
            AppUpdateInfo {
                supported: true,
                reason: None,
                branch: branch.clone(),
                current_sha: current_sha.clone(),
                target_sha: Some(target_sha),
                behind,
                update_available,
                dirty,
                commits,
                update_root: root_str.clone(),
                fetched_at: now,
                error: None,
                message,
                ..Default::default()
            }
        }
        Err(message) => AppUpdateInfo {
            supported: true,
            reason: None,
            branch: branch.clone(),
            current_sha: current_sha.clone(),
            dirty,
            update_root: root_str.clone(),
            fetched_at: now,
            error: Some(message),
            ..Default::default()
        },
    };

    write_cache(&result);
    Ok(result)
}


//! GitHub API 访问、Release 版本解析与 Git/gh Token 探测

use std::time::Duration;

use super::check::{is_sha, parse_compare, UpdateCommit};

pub(super) const SLUG: &str = "3304711297/workbuddy2api";

pub(super) fn branch_tip_api_url(slug: &str, branch: &str) -> String {
    format!("https://api.github.com/repos/{slug}/commits/{branch}")
}

pub(super) fn compare_api_url(slug: &str, base: &str, head: &str) -> String {
    format!("https://api.github.com/repos/{slug}/compare/{base}...{head}")
}

/// NSIS 安装包（无 .git）没有源码可快进、可重编，只能比对官方 Release。
pub(super) fn latest_release_api_url(slug: &str) -> String {
    format!("https://api.github.com/repos/{slug}/releases/latest")
}

#[derive(Clone, Debug)]
pub(super) struct LatestRelease {
    pub(super) version: String,
    pub(super) html_url: String,
}

pub(super) fn parse_latest_release(payload: &serde_json::Value) -> Option<LatestRelease> {
    if payload.get("draft").and_then(|v| v.as_bool()).unwrap_or(false)
        || payload
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    {
        return None;
    }
    let tag = payload.get("tag_name")?.as_str()?.trim();
    let version = tag
        .trim_start_matches(['v', 'V'])
        .trim()
        .to_string();
    let html_url = payload.get("html_url")?.as_str()?.trim().to_string();
    if version.is_empty() || html_url.is_empty() {
        return None;
    }
    Some(LatestRelease { version, html_url })
}

fn version_parts(value: &str) -> Option<(u64, u64, u64)> {
    let mut parts = value.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    Some((major, minor, patch))
}

pub(super) fn release_is_newer(remote: &str, current: &str) -> bool {
    match (version_parts(remote), version_parts(current)) {
        (Some(remote), Some(current)) => remote > current,
        _ => false,
    }
}


pub(super) fn client(use_env_proxy: bool) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent("workbuddy2api-console")
        .timeout(Duration::from_secs(10));
    if !use_env_proxy {
        builder = builder.no_proxy();
    }
    builder.build().map_err(|e| e.to_string())
}

pub(super) fn pick_github_token_env(github_token: Option<&str>, gh_token: Option<&str>) -> Option<String> {
    [github_token, gh_token]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

pub(super) fn parse_git_credential_password(stdout: &str) -> Option<String> {
    stdout.lines().find_map(|line| {
        let val = line.trim_end_matches('\r').strip_prefix("password=")?;
        let trimmed = val.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

fn apply_no_window(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

fn read_gh_cli_token() -> Option<String> {
    let mut cmd = std::process::Command::new("gh");
    cmd.args(["auth", "token"])
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    apply_no_window(&mut cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!token.is_empty()).then_some(token)
}

fn read_git_credential_token() -> Option<String> {
    use std::io::Write;
    let mut cmd = std::process::Command::new("git");
    cmd.args(["credential", "fill"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    apply_no_window(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"protocol=https\nhost=github.com\n\n");
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_git_credential_password(&stdout)
}

/// 自动探测本机 GitHub Token（环境变量 -> `gh auth token` -> `git credential fill`），
/// 避免未认证请求受限于出口 IP 60 次/小时配额而在公共代理下触发 403 限流。
fn resolve_github_token() -> Option<String> {
    let env_gh = std::env::var("GITHUB_TOKEN").ok();
    let env_cli = std::env::var("GH_TOKEN").ok();
    pick_github_token_env(env_gh.as_deref(), env_cli.as_deref())
        .or_else(read_gh_cli_token)
        .or_else(read_git_credential_token)
}

pub(super) fn build_github_request(
    c: &reqwest::Client,
    url: &str,
    accept: Option<&str>,
    token: Option<&str>,
) -> reqwest::RequestBuilder {
    let mut req = c
        .get(url)
        .header("Accept", accept.unwrap_or("application/vnd.github+json"));
    if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.bearer_auth(tok);
    }
    req
}

async fn fetch_github(url: &str, accept: Option<&str>) -> Result<reqwest::Response, String> {
    let token = tokio::task::spawn_blocking(resolve_github_token)
        .await
        .ok()
        .flatten();
    let mut last_err = String::new();
    // 先走标准环境代理（HTTP_PROXY/HTTPS_PROXY），失败再强制直连：
    // 国内直连 api.github.com 常不稳，而代理未开时直连反而可用，两条都试过才算失败。
    for use_env_proxy in [true, false] {
        let c = client(use_env_proxy)?;
        let req = build_github_request(&c, url, accept, token.as_deref());
        match req.send().await {
            Ok(resp) if resp.status().is_success() => return Ok(resp),
            Ok(resp)
                if token.is_some()
                    && resp.status() == reqwest::StatusCode::UNAUTHORIZED =>
            {
                // 本机缓存了失效/过期 token 时回退匿名请求，避免挡死检查更新
                match build_github_request(&c, url, accept, None).send().await {
                    Ok(anon_resp) if anon_resp.status().is_success() => return Ok(anon_resp),
                    Ok(anon_resp) => last_err = format!("HTTP {}", anon_resp.status()),
                    Err(e) => last_err = e.to_string(),
                }
            }
            Ok(resp) => last_err = format!("HTTP {}", resp.status()),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(last_err)
}

/// 把网络失败翻译成一条用户能据此行动（或贴进 issue）的话，
/// 而不是笼统的「无法连接服务器」——隐藏成因会把 GitHub 故障误读成应用缺陷。
pub(super) fn describe_failure(err: &str) -> String {
    if err.contains("403") || err.contains("429") {
        return format!("GitHub API 触发限流（{err}），请稍后重试");
    }
    if let Some(code) = err.strip_prefix("HTTP ") {
        if let Ok(n) = code.parse::<u16>() {
            if n >= 500 {
                return format!("GitHub 服务异常（api.github.com 返回 HTTP {n}），请稍后重试");
            }
            return format!("api.github.com 返回 HTTP {n}");
        }
    }
    let lower = err.to_ascii_lowercase();
    if lower.contains("dns") || lower.contains("failed to lookup") {
        return "api.github.com 域名解析失败，请检查网络或代理设置".into();
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return "api.github.com 10 秒内未响应，请检查网络或代理设置".into();
    }
    format!("api.github.com 请求失败：{err}")
}

pub(super) async fn fetch_target_sha(slug: &str, branch: &str) -> Result<String, String> {
    // application/vnd.github.sha 让响应体只有 40 字节的 SHA，而不是完整 commit JSON
    let resp = fetch_github(
        &branch_tip_api_url(slug, branch),
        Some("application/vnd.github.sha"),
    )
    .await
    .map_err(|e| describe_failure(&e))?;
    let text = resp.text().await.map_err(|e| e.to_string())?;
    let sha = text.trim().to_string();
    if !is_sha(&sha) {
        return Err("GitHub API 未返回有效的 tip SHA".into());
    }
    Ok(sha)
}

pub(super) async fn fetch_compare(slug: &str, base: &str, head: &str) -> Option<(u32, Vec<UpdateCommit>)> {
    let resp = fetch_github(&compare_api_url(slug, base, head), None)
        .await
        .ok()?;
    let payload: serde_json::Value = resp.json().await.ok()?;
    parse_compare(&payload)
}

pub(super) async fn fetch_latest_release() -> Result<LatestRelease, String> {
    #[cfg(test)]
    if let Ok(raw) = std::env::var("WORKBUDDY2API_TEST_LATEST_RELEASE_JSON") {
        let payload: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| format!("测试 Release 载荷不是有效 JSON：{e}"))?;
        return parse_latest_release(&payload)
            .ok_or_else(|| "测试 Release 载荷缺少 tag_name/html_url".to_string());
    }
    let resp = fetch_github(&latest_release_api_url(SLUG), None)
        .await
        .map_err(|e| describe_failure(&e))?;
    let payload: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("latest Release 响应不是有效 JSON：{e}"))?;
    parse_latest_release(&payload)
        .ok_or_else(|| "latest Release 响应缺少 tag_name/html_url".to_string())
}


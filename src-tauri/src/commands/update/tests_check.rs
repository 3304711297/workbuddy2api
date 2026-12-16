use super::*;
use super::check::{
    cache_entry_still_valid, cache_is_fresh, decide, evaluate_source_update, is_commit_ancestor,
    parse_compare, AppUpdateInfo, UpdateCommit, CHECK_CLEAN_TTL_MS, CHECK_FAILURE_TTL_MS,
    CHECK_TTL_MS,
};
use super::github::{
    branch_tip_api_url, build_github_request, client, compare_api_url, latest_release_api_url,
    parse_git_credential_password, parse_latest_release, pick_github_token_env, release_is_newer,
};
use std::path::{Path, PathBuf};

pub(super) fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("wba_update_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 在测试目录里跑一条 git 命令。
///
/// 宿主配置必须隔离：`user.name`/`user.email` 用环境变量直接给定（CI 容器里没有
/// 全局身份，不隔离就 commit 失败），并把 global/system 配置指向空设备（防止
/// 宿主设了 `hooksPath`/`core.fsmonitor` 之类改变本测试所依赖的行为）。
pub(super) fn git_run(root: &Path, args: &[&str]) {
    let null_cfg = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut cmd = std::process::Command::new("git");
    cmd.args(args)
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", null_cfg)
        .env("GIT_CONFIG_SYSTEM", null_cfg)
        .env("GIT_AUTHOR_NAME", "dirty-test")
        .env("GIT_AUTHOR_EMAIL", "dirty-test@example.com")
        .env("GIT_COMMITTER_NAME", "dirty-test")
        .env("GIT_COMMITTER_EMAIL", "dirty-test@example.com")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    let out = cmd
        .output()
        .expect("git 不可用：dirty 判定测试需要真实 git 可执行文件");
    assert!(
        out.status.success(),
        "git {:?} 失败：{}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 建一个真实 git 仓库并完成一次初始提交（默认分支 main）。
pub(super) fn git_init_commit(root: &Path) {
    git_run(root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("file.txt"), "base").unwrap();
    git_run(root, &["add", "-A"]);
    git_run(root, &["commit", "-q", "-m", "base"]);
}

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub(super) const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[test]
fn parse_compare_maps_payload_and_reverses_to_newest_first() {
    let payload: serde_json::Value = serde_json::from_str(
        r#"{
          "ahead_by": 2,
          "commits": [
            {"sha": "1111111111111111111111111111111111111111",
             "commit": {"message": "fix(agents): 旧的一条\n\n正文不该进列表",
                        "author": {"name": "alice"},
                        "committer": {"date": "2026-09-16T10:00:00Z"}}},
            {"sha": "2222222222222222222222222222222222222222",
             "commit": {"message": "feat(ui): 新的一条",
                        "author": {"name": "bob"},
                        "committer": {"date": "2026-09-16T11:00:00Z"}}}
          ]
        }"#,
    )
    .unwrap();
    let (behind, commits) = parse_compare(&payload).unwrap();
    assert_eq!(behind, 2);
    assert_eq!(commits.len(), 2);
    // 反转后最新在前
    assert_eq!(commits[0].sha, "2222222222222222222222222222222222222222");
    assert_eq!(commits[0].summary, "feat(ui): 新的一条");
    assert_eq!(commits[0].author, "bob");
    assert_eq!(commits[1].summary, "fix(agents): 旧的一条");
    assert_eq!(commits[0].at, 1789556400); // 2026-09-16T11:00:00Z
}

#[test]
fn parse_compare_rejects_malformed_payload() {
    // 形状异常必须返回 None（调用方据此保持「数量未知」），不得编造数字
    for raw in [
        r#"{}"#,
        r#"{"ahead_by": "2"}"#,
        r#"{"ahead_by": -1}"#,
        "[]",
        "null",
    ] {
        let payload: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert!(parse_compare(&payload).is_none(), "载荷 {raw} 应被拒绝");
    }
}

#[test]
fn parse_compare_drops_entries_without_sha() {
    let payload: serde_json::Value = serde_json::from_str(
        r#"{"ahead_by":1,"commits":[{"commit":{"message":"no sha"}},
           {"sha":"3333333333333333333333333333333333333333","commit":{"message":"ok"}}]}"#,
    )
    .unwrap();
    let (_, commits) = parse_compare(&payload).unwrap();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].summary, "ok");
}

#[test]
fn decide_reports_no_update_when_tips_match() {
    let (behind, available, commits) = decide(SHA_A, SHA_A, None);
    assert_eq!(behind, Some(0));
    assert!(!available);
    assert!(commits.is_empty());
}

#[test]
fn decide_reports_local_ahead_as_not_behind() {
    // 核心防误报：tip 不同但 ahead_by==0 ⇒ 本地领先，不得提示更新
    let (behind, available, commits) = decide(SHA_A, SHA_B, Some((0, Vec::new())));
    assert_eq!(behind, Some(0));
    assert!(
        !available,
        "本地领先时提示更新会诱导用户覆盖掉自己的提交"
    );
    assert!(commits.is_empty());
}

#[test]
fn decide_reports_behind_with_commit_list() {
    let list = vec![UpdateCommit {
        sha: "c".into(),
        summary: "fix: x".into(),
        author: "a".into(),
        at: 1,
    }];
    let (behind, available, commits) = decide(SHA_A, SHA_B, Some((3, list)));
    assert_eq!(behind, Some(3));
    assert!(available);
    assert_eq!(commits.len(), 1);
}

#[test]
fn decide_keeps_count_unknown_when_compare_fails() {
    // compare 失败（限流 / 本地独有提交 404）：诚实报告「有更新、数量未知」
    let (behind, available, commits) = decide(SHA_A, SHA_B, None);
    assert_eq!(behind, None);
    assert!(available);
    assert!(commits.is_empty());
}

#[test]
fn cache_is_fresh_is_keyed_on_head_and_branch() {
    // 「有更新」结果：TTL 24h
    let available = AppUpdateInfo {
        supported: true,
        branch: "main".into(),
        current_sha: SHA_A.into(),
        update_available: true,
        fetched_at: 1_000_000,
        ..Default::default()
    };
    let now = 1_000_000 + CHECK_TTL_MS - 1;
    assert!(cache_is_fresh(&available, SHA_A, "main", now));

    // HEAD 变化（刚应用完更新）→ 立即失效，不残留「有更新」
    assert!(!cache_is_fresh(&available, SHA_B, "main", now));
    // 分支变化 → 失效
    assert!(!cache_is_fresh(&available, SHA_A, "dev", now));
    // 过期 → 失效
    assert!(!cache_is_fresh(&available, SHA_A, "main", 1_000_000 + CHECK_TTL_MS));
}

#[test]
fn cache_clean_result_expires_sooner_than_available() {
    // ⚠️ 「无更新」必须比「有更新」短得多：缓存键里没有远端 tip，
    // 远端推了新提交而本机 exe 未变时键照旧命中——24h 的「已是最新」
    // 会把远端新提交挡在门外，用户点检查更新等于没查（真实踩到：
    // exe=3d094fc、远端已到 514fad9，弹窗仍显示「已是最新」）。
    let clean = AppUpdateInfo {
        supported: true,
        branch: "main".into(),
        current_sha: SHA_A.into(),
        update_available: false,
        fetched_at: 1_000_000,
        ..Default::default()
    };
    // 10 分钟内有效（省 API），超过即失效（保时效）
    assert!(cache_is_fresh(&clean, SHA_A, "main", 1_000_000 + CHECK_CLEAN_TTL_MS - 1));
    assert!(!cache_is_fresh(
        &clean,
        SHA_A,
        "main",
        1_000_000 + CHECK_CLEAN_TTL_MS
    ));
    // 同一时刻「有更新」仍有效（24h）——它不会骗人：用户下一步就是点更新
    let available = AppUpdateInfo {
        update_available: true,
        ..clean.clone()
    };
    assert!(cache_is_fresh(
        &available,
        SHA_A,
        "main",
        1_000_000 + CHECK_CLEAN_TTL_MS
    ));
}

#[test]
fn cache_failure_entries_expire_sooner() {
    let failed = AppUpdateInfo {
        supported: true,
        branch: "main".into(),
        current_sha: SHA_A.into(),
        fetched_at: 0,
        error: Some("HTTP 429".into()),
        ..Default::default()
    };
    // 失败缓存 1h 后即失效，好让用户重试；「有更新」成功缓存同样时刻仍有效
    assert!(!cache_is_fresh(&failed, SHA_A, "main", CHECK_FAILURE_TTL_MS));
    let good = AppUpdateInfo {
        error: None,
        update_available: true,
        ..failed.clone()
    };
    assert!(cache_is_fresh(&good, SHA_A, "main", CHECK_FAILURE_TTL_MS));
}


#[test]
fn latest_release_api_url_matches_github_convention() {
    assert_eq!(
        latest_release_api_url("o/r"),
        "https://api.github.com/repos/o/r/releases/latest"
    );
}

#[test]
fn release_version_comparison_is_numeric_and_tag_tolerant() {
    assert!(release_is_newer("99.0.0", "0.2.1"));
    assert!(release_is_newer("0.10.0", "0.2.1"));
    assert!(!release_is_newer("0.2.1", "0.2.1"));
    assert!(!release_is_newer("0.0.0", "0.2.1"));
    assert!(!release_is_newer("not-a-version", "0.2.1"));
    let release = parse_latest_release(&serde_json::json!({
        "tag_name": "v1.2.3",
        "html_url": "https://github.com/o/r/releases/tag/v1.2.3",
        "draft": false,
        "prerelease": false
    }))
    .unwrap();
    assert_eq!(release.version, "1.2.3");
}

#[test]
fn api_urls_match_github_conventions() {
    assert_eq!(
        branch_tip_api_url("o/r", "main"),
        "https://api.github.com/repos/o/r/commits/main"
    );
    assert_eq!(
        compare_api_url("o/r", "aaa", "bbb"),
        "https://api.github.com/repos/o/r/compare/aaa...bbb"
    );
}


#[test]
fn build_sha_is_baked_at_compile_time() {
    // build.rs 必须把构建提交注入二进制：这是「本 exe 是哪个提交构建的」唯一真源。
    // 比较与缓存必须使用完整 40 位 SHA；无 git 构建回退 unknown。
    let sha = build_sha();
    assert!(!sha.is_empty(), "WORKBUDDY2API_BUILD_SHA 未注入（build.rs 失效）");
    let ok = sha == "unknown"
        || (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(ok, "构建 sha 形状异常：{sha:?}（应为完整 40 位 sha 或 unknown）");
}

#[test]
fn version_comparison_uses_build_sha_not_worktree_head() {
    // 核心回归：本项目源码留在检出目录，工作树 HEAD 会被 pull 推进到最新，
    // 而运行中的 exe 仍是旧提交的产物。若版本比对读工作树，就会把
    // 「运行的是旧版本」谎报成「已是最新」（真实踩到：exe=88b0f7e / 工作树=d1cb787）。
    //
    // 这里用源码形状锁定：check_app_update 里 current_sha 必须来自 build_sha()，
    // 且不得再出现直接读工作树 HEAD 赋给 current_sha 的写法。
    //
    // ⚠️ 只取测试模块之前的生产代码：include_str! 会把测试模块自身也读进来，
    // 断言里的字符串字面量会命中自己（恒真的假绿）。截断到 #[cfg(test)] 之前。
    let src = concat!(include_str!("check.rs"), "\n", include_str!("github.rs"));
    // 取测试模块起点，不能按第一个 #[cfg(test)] 切：生产代码内部也有
    // cfg(test) 测试注入（Release 载荷注入），那样会把 check_app_update 截掉。
    let production = src
        .find("mod tests {")
        .map(|i| &src[..i])
        .unwrap_or(src);
    let code: String = production
        .split('\n')
        .map(|line| line.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        code.contains("let current_sha = build_sha().to_string()"),
        "current_sha 未取自 build_sha()：读工作树会把「运行的是旧版本」谎报成「已是最新」"
    );
    // 拼出禁用串，避免字面量再次出现在源码里造成自指
    let forbidden = ["let current_sha = read_git", "head"].concat();
    assert!(
        !code.contains(&forbidden),
        "current_sha 又改回读工作树 HEAD —— 会再次谎报「已是最新」"
    );
    // 生产代码里不应再有任何「读工作树 HEAD 做版本判定」的入口
    let head_reader = ["read_git", "_head"].concat();
    assert!(
        !code.contains(&head_reader),
        "生产代码仍保留读工作树 HEAD 的函数：它已无合法用途，留着只会被误用为版本比对"
    );
}

// ── 交接握手判据（2026-09-20 修复：等值比对导致 98.6% 概率误判超时）──────────


/// NSIS 安装目录没有 .git 时，检测必须切换到 Release 渠道，而不是把用户
/// 错误地引导回源码检出。子进程使用复制到临时安装目录的本测试二进制，
/// 因而 current_exe 的祖先目录确实没有 .git；Release 载荷经测试注入，
/// 不在单测里依赖真实 GitHub 网络。
#[test]
fn release_install_without_git_uses_release_channel() {
    const CHILD: &str = "WBA_UPDATE_RELEASE_NO_GIT_CHILD";
    const RAW_RELEASE: &str = "WORKBUDDY2API_TEST_LATEST_RELEASE_JSON";
    const EXPECT_AVAILABLE: &str = "WBA_UPDATE_RELEASE_EXPECT_AVAILABLE";
    const EXPECT_VERSION: &str = "WBA_UPDATE_RELEASE_EXPECT_VERSION";
    const EXPECT_URL: &str = "WBA_UPDATE_RELEASE_EXPECT_URL";

    if std::env::var_os(CHILD).is_some() {
        assert_eq!(
            resolve_install_root(),
            None,
            "测试前提失效：临时 NSIS 安装目录不应被识别成源码检出"
        );
        let info = tauri::async_runtime::block_on(check_app_update(Some(true))).unwrap();
        let value = serde_json::to_value(info).unwrap();
        let expected_available = std::env::var(EXPECT_AVAILABLE).unwrap() == "true";
        assert_eq!(value["supported"], false, "NSIS 只能手动覆盖安装，不能走源码重建");
        assert_eq!(value["reason"], "release-install");
        assert_eq!(value["current_sha"], build_sha());
        assert_eq!(
            value["update_available"], expected_available,
            "Release 检测结果异常：{value}"
        );
        assert_eq!(
            value["latest_version"],
            std::env::var(EXPECT_VERSION).unwrap(),
            "展示的版本必须来自最新 Release 的 tag，不能编造"
        );
        assert_eq!(
            value["release_url"],
            std::env::var(EXPECT_URL).unwrap(),
            "下载入口必须指向该 Release 的 html_url"
        );
        assert_eq!(value["error"], serde_json::Value::Null);
        if expected_available {
            let message = value["message"].as_str().unwrap();
            assert!(message.contains("覆盖安装"), "缺少 NSIS 手动升级步骤：{message}");
            assert!(message.contains("%LOCALAPPDATA%"), "缺少配置保留说明：{message}");
        }
        return;
    }

    // 第二个用例覆盖「远端不更新 ⇒ 不得误报」：若只返回 update_available=true，
    // 安装包用户会被永久诱导重复下载同一个版本。
    for (remote_tag, expected_available) in [("v99.0.0", true), ("v0.0.0", false)] {
        let root = tmp_dir("release_no_git");
        let install_dir = root.join("installed");
        std::fs::create_dir_all(&install_dir).unwrap();
        let current_exe = std::env::current_exe().unwrap();
        let child_exe = install_dir.join(current_exe.file_name().unwrap());
        std::fs::copy(&current_exe, &child_exe).unwrap();

        let body = format!(
            concat!(
                "{{",
                "\"tag_name\":\"{remote_tag}\",",
                "\"html_url\":\"https://github.com/3304711297/workbuddy2api/releases/tag/{remote_tag}\",",
                "\"draft\":false,\"prerelease\":false,",
                "\"assets\":[",
                "{{\"name\":\"workbuddy2api_99.0.0_x64-setup.exe\",\"size\":3475418,",
                "\"browser_download_url\":\"https://github.com/3304711297/workbuddy2api/releases/download/{remote_tag}/workbuddy2api_99.0.0_x64-setup.exe\"}},",
                "{{\"name\":\"SHA256SUMS.txt\",\"size\":100,",
                "\"browser_download_url\":\"https://github.com/3304711297/workbuddy2api/releases/download/{remote_tag}/SHA256SUMS.txt\"}}",
                "]}}"
            ),
            remote_tag = remote_tag
        );
        let expected_version = remote_tag.trim_start_matches('v').to_string();
        let expected_url = format!(
            "https://github.com/3304711297/workbuddy2api/releases/tag/{remote_tag}"
        );

        let output = std::process::Command::new(&child_exe)
            .args([
                "--exact",
                "commands::update::tests::release_install_without_git_uses_release_channel",
                "--nocapture",
                "--test-threads=1",
            ])
            .current_dir(&install_dir)
            .env(CHILD, "1")
            .env(RAW_RELEASE, &body)
            .env(EXPECT_AVAILABLE, expected_available.to_string())
            .env(EXPECT_VERSION, &expected_version)
            .env(EXPECT_URL, &expected_url)
            .env("LOCALAPPDATA", root.join("local-app-data"))
            .env("USERPROFILE", &root)
            .env_remove("WORKBUDDY2API_INSTALL_ROOT")
            .env_remove("C2O_INSTALL_ROOT")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("ALL_PROXY")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("all_proxy")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "无 .git 的 Release 子进程回归失败（tag={remote_tag}）：\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

// ── GitHub Token 自动探测（避免匿名 IP 60 次/小时触发 403 限流）──────────

#[test]
fn parse_git_credential_password_extracts_nonempty_password() {
    let stdout = "protocol=https\r\nhost=github.com\r\nusername=3304711297\r\npassword=gho_test_token_123\r\n\r\n";
    assert_eq!(
        parse_git_credential_password(stdout).as_deref(),
        Some("gho_test_token_123")
    );
    assert_eq!(
        parse_git_credential_password("protocol=https\nhost=github.com\npassword=\n"),
        None
    );
    assert_eq!(
        parse_git_credential_password("protocol=https\nhost=github.com\n"),
        None
    );
}

#[test]
fn read_github_token_from_env_prefers_github_token_then_gh_token() {
    assert_eq!(
        pick_github_token_env(Some("  ghp_primary "), Some("ghp_fallback")).as_deref(),
        Some("ghp_primary")
    );
    assert_eq!(
        pick_github_token_env(Some("   "), Some("gho_fallback")).as_deref(),
        Some("gho_fallback")
    );
    assert_eq!(pick_github_token_env(None, Some("")), None);
    assert_eq!(pick_github_token_env(None, None), None);
}

#[test]
fn build_github_request_attaches_bearer_token_only_when_present() {
    let c = client(false).unwrap();
    let req_with = build_github_request(&c, "https://api.github.com/test", None, Some("ghp_abc"))
        .build()
        .unwrap();
    assert_eq!(
        req_with.headers().get("authorization").and_then(|v| v.to_str().ok()),
        Some("Bearer ghp_abc")
    );
    assert_eq!(
        req_with.headers().get("accept").and_then(|v| v.to_str().ok()),
        Some("application/vnd.github+json")
    );

    let req_without =
        build_github_request(&c, "https://api.github.com/test", Some("application/vnd.github.sha"), None)
            .build()
            .unwrap();
    assert!(req_without.headers().get("authorization").is_none());
    assert_eq!(
        req_without.headers().get("accept").and_then(|v| v.to_str().ok()),
        Some("application/vnd.github.sha")
    );
}

fn git_rev_parse_head(root: &Path) -> String {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn is_commit_ancestor_detects_local_ahead_and_rejects_behind_or_unknown() {
    let root = tmp_dir("ancestor_check");
    git_init_commit(&root);
    let c0 = git_rev_parse_head(&root);

    std::fs::write(root.join("file.txt"), "local-ahead-1").unwrap();
    git_run(&root, &["add", "-A"]);
    git_run(&root, &["commit", "-q", "-m", "local ahead"]);
    let c1 = git_rev_parse_head(&root);

    assert!(
        is_commit_ancestor(&root, &c0, &c1),
        "远端提交 {c0} 是本地提交 {c1} 的祖先，应识别为本地领先"
    );
    assert!(
        !is_commit_ancestor(&root, &c1, &c0),
        "本地落后场景不得误判为祖先"
    );
    assert!(
        !is_commit_ancestor(&root, SHA_B, &c1),
        "本地不存在的远端提交不得判为祖先"
    );
    assert!(
        !is_commit_ancestor(&root, "unknown", &c1),
        "unknown 构建 SHA 应安全降级为 false"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn evaluate_source_update_reports_no_update_when_local_is_ahead_even_if_compare_would_404() {
    let root = tmp_dir("local_ahead_no_404_false_positive");
    git_init_commit(&root);
    let remote_tip = git_rev_parse_head(&root);

    // 本地继续提交（未推送到 GitHub，远端 compare 会返回 404 -> None）
    std::fs::write(root.join("file.txt"), "local-build").unwrap();
    git_run(&root, &["add", "-A"]);
    git_run(&root, &["commit", "-q", "-m", "unpushed local build"]);
    let local_build = git_rev_parse_head(&root);

    let (behind, available, commits, message) =
        tauri::async_runtime::block_on(evaluate_source_update(
            &root,
            &local_build,
            &remote_tip,
            || async { None },
        ));
    assert_eq!(behind, Some(0));
    assert!(
        !available,
        "本地提交领先未推送时不得因远端 compare 404 误报发现新版本"
    );
    assert!(commits.is_empty());
    assert!(
        message.as_deref().unwrap_or("").contains("本地领先"),
        "本地领先时应给出明确说明，实际 message={message:?}"
    );

    // 反向验证：远端出现本地不存在的新提交且 compare 失败时，仍诚实报未知更新
    let (behind2, available2, _, _) =
        tauri::async_runtime::block_on(evaluate_source_update(
            &root,
            &local_build,
            SHA_B,
            || async { None },
        ));
    assert_eq!(behind2, None);
    assert!(available2);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn should_bypass_cached_update_when_target_is_now_local_ancestor() {
    let root = tmp_dir("cache_stale_ahead");
    git_init_commit(&root);
    let remote_tip = git_rev_parse_head(&root);

    std::fs::write(root.join("file.txt"), "local-build").unwrap();
    git_run(&root, &["add", "-A"]);
    git_run(&root, &["commit", "-q", "-m", "local build"]);
    let local_build = git_rev_parse_head(&root);

    let stale_cached = AppUpdateInfo {
        supported: true,
        branch: "main".into(),
        current_sha: local_build.clone(),
        target_sha: Some(remote_tip),
        update_available: true,
        fetched_at: 1_000_000,
        ..Default::default()
    };

    assert!(
        !cache_entry_still_valid(&root, &stale_cached, &local_build, "main", 1_000_500),
        "若缓存宣称有更新但 target_sha 已是当前构建的祖先，不得继续复用陈旧误报缓存"
    );

    let _ = std::fs::remove_dir_all(&root);
}

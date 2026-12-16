use super::check::handoff_script_path;
use super::handoff::{
    path_is_executable, phase_is_handoff_ready_or_later, resolve_powershell, which,
    working_tree_dirty,
};
use super::tests_check::{git_init_commit, git_run, tmp_dir, SHA_B};
use std::path::{Path, PathBuf};

#[test]
fn working_tree_dirty_detects_in_progress_merge() {
    let root = tmp_dir("merge");
    let git = root.join(".git");
    std::fs::create_dir_all(&git).unwrap();
    assert!(!working_tree_dirty(&root));
    std::fs::write(git.join("MERGE_HEAD"), SHA_B).unwrap();
    assert!(working_tree_dirty(&root), "合并中间态必须判为不干净");
    let _ = std::fs::remove_dir_all(&root);
}

/// 干净树（刚提交完）必须判为「不脏」。
///
/// ⚠️ 这条锁定的是一个真实误报（2026-09-20 用户实测）：旧实现拿
/// `.git/index` 的 mtime 与 `.git/HEAD` 比大小，而 **commit 只更新 index、
/// 不更新 HEAD 文件**（HEAD 只在 checkout / 分支切换时才重写）——
/// 于是每次提交之后，`index > HEAD` 恒成立，**干净树被永久误报为「有未提交改动」**，
/// 用户在有可用更新时会看到「检测到工作区有未提交改动」的恐吓文案。
/// 这与该函数文档宣称的「宁可漏报也不误报」正好相反。
#[test]
fn working_tree_dirty_is_false_after_clean_commit() {
    let root = tmp_dir("clean_commit");
    git_init_commit(&root);

    // 前置：确认这个仓库确实是干净的（否则测试自身前提不成立）
    let out = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&root)
        .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" })
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "测试前提不成立：新建仓库在提交后本应是干净的"
    );

    assert!(
        !working_tree_dirty(&root),
        "刚提交完的干净工作树被判为「有未提交改动」——用户在更新弹窗里会看到\
         虚假的恐吓文案（index.mtime 在每次提交后都晚于 HEAD 文件）"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// 有未提交改动时必须判为「脏」（反向锁定，防止修复过度而永远说「干净」）。
#[test]
fn working_tree_dirty_detects_unstaged_and_staged_changes() {
    let root = tmp_dir("dirty_real");
    git_init_commit(&root);

    // ① 未暂存的改动
    std::fs::write(root.join("file.txt"), "modified").unwrap();
    assert!(working_tree_dirty(&root), "未暂存的改动必须判为不干净");

    // ② 已暂存的改动（模拟 git add 之后）
    git_run(&root, &["add", "-A"]);
    assert!(working_tree_dirty(&root), "已暂存的改动必须判为不干净");

    // ③ 未跟踪文件（更新脚本会用 `git stash -u` 一并保存，故也属「不干净」）
    git_run(&root, &["reset", "-q", "--hard"]);
    std::fs::write(root.join("untracked.txt"), "new").unwrap();
    assert!(working_tree_dirty(&root), "未跟踪文件也会被 stash -u 保存，应判为不干净");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn handoff_script_path_is_relative_to_install_root() {
    let root = PathBuf::from("D:\\repo");
    assert!(handoff_script_path(&root)
        .to_string_lossy()
        .replace('/', "\\")
        .ends_with("scripts\\app-update\\windows.ps1"));
}


#[test]
fn state_parsing_tolerates_utf8_bom() {
    // Windows PowerShell 5.1 的 `Set-Content -Encoding UTF8` 会写 BOM，
    // serde_json 遇到 BOM 会直接失败 —— 而 app_update_state 的容错会把
    // 解析失败降级成 None，于是整条进度显示静默失效（用户仍只看到黑屏）。
    // 这里锁定「剥掉 BOM 后必须能解析出各字段」。
    let body = r#"{"phase":"building","message":"正在编译应用","failureKind":"","detail":"","updatedAt":1789573868187,"pid":2976}"#;
    let with_bom = format!("\u{feff}{body}");

    // 不剥 BOM 时确实解析失败（证明这个防御不是多余的）
    assert!(
        serde_json::from_str::<serde_json::Value>(&with_bom).is_err(),
        "serde_json 不再拒绝 BOM？则本防御可移除以简化代码"
    );

    // 剥掉 BOM 后必须成功，且字段取值正确
    let stripped = with_bom.trim_start_matches('\u{feff}');
    let value: serde_json::Value = serde_json::from_str(stripped).unwrap();
    assert_eq!(value.get("phase").unwrap().as_str().unwrap(), "building");
    assert_eq!(
        value.get("message").unwrap().as_str().unwrap(),
        "正在编译应用"
    );
    assert_eq!(value.get("updatedAt").unwrap().as_i64().unwrap(), 1789573868187);
}

#[test]
fn resolve_powershell_falls_back_to_windows_powershell() {
    // 文档承诺「回退 Windows PowerShell 5.1」，实现必须真的做到：
    // pwsh 是独立安装项，干净 Windows 上未必存在；只返回 "pwsh" 会让
    // 那些机器在 spawn 处以「系统找不到指定的文件」失败，用户无从判断原因。
    let resolved = resolve_powershell();
    assert!(!resolved.is_empty(), "解析结果不得为空");

    // 本机（CI 与本机）至少存在系统自带 5.1，因此结果必须指向一个真实文件；
    // 若结果是无路径的 "pwsh"，则必须它在 PATH 上确实存在。
    let path = Path::new(&resolved);
    if path.components().count() > 1 {
        assert!(
            path_is_executable(path),
            "resolve_powershell 返回了带路径但不存在或不可执行的文件：{resolved}"
        );
    } else {
        assert!(
            which(&resolved).is_some(),
            "resolve_powershell 返回了裸命令名 {resolved}，但 PATH 上找不到它"
        );
    }
}

#[test]
fn which_finds_existing_and_rejects_missing() {
    // 纯 PATH 查询：找到的必须是真实文件，找不到的必须返回 None
    if let Some(found) = which("pwsh") {
        assert!(found.is_file(), "which 返回了不存在的路径：{}", found.display());
    }
    assert!(
        which("definitely-not-a-real-exe-9f3a2b").is_none(),
        "which 对不存在的程序返回了 Some"
    );
}


// ── 交接握手判据（2026-09-20 修复：等值比对导致 98.6% 概率误判超时）──────────

#[test]
fn handoff_phase_accepts_ready_and_all_later_stages() {
    // 核心回归：脚本写完 handoff-ready 后立刻写 preparing（实测间隔 ~2ms），
    // 轮询 150ms 一次 —— 等值比对会错过瞬时值。判据必须接受「已到达或更晚」。
    assert!(phase_is_handoff_ready_or_later("handoff-ready"));
    assert!(
        phase_is_handoff_ready_or_later("preparing"),
        "preparing 是 handoff-ready 的紧邻后继，必须判定为已握手（否则误报超时）"
    );
    for later in [
        "fetching",
        "merging",
        "deps",
        "frontend",
        "building",
        "verifying",
        "restarting",
        "done",
        "rolling-back",
        "rolled-back",
    ] {
        assert!(
            phase_is_handoff_ready_or_later(later),
            "{later} 晚于 handoff-ready，视窗必然已就绪，不得判为未握手"
        );
    }
}

#[test]
fn handoff_phase_rejects_pre_handoff_and_failed_states() {
    // failed 有独立分支处理（中止退出而非判定就绪），此处必须为 false，
    // 否则会把「脚本启动即失败」误判成交接成功而照常退出。
    assert!(!phase_is_handoff_ready_or_later("failed"));
    // 握手之前的阶段不应被视为就绪
    assert!(!phase_is_handoff_ready_or_later(""));
    assert!(!phase_is_handoff_ready_or_later("unknown"));
    assert!(!phase_is_handoff_ready_or_later("checking"));
}

#[test]
fn handoff_phase_covers_every_phase_the_script_writes() {
    // 三源一致性：脚本里出现的每个 Write-State -Phase 值，要么在
    // phase_is_handoff_ready_or_later 的白名单内，要么是 failed（独立分支）。
    // 漏一个 → 那个阶段出现时判为「未握手」→ 误报超时（本次 bug 的成因）。
    let script = include_str!("../../../../scripts/app-update/windows.ps1");
    let mut seen = std::collections::BTreeSet::new();
    for line in script.lines() {
        if let Some(pos) = line.find("Write-State -Phase '") {
            let rest = &line[pos + "Write-State -Phase '".len()..];
            if let Some(end) = rest.find('\'') {
                seen.insert(rest[..end].to_string());
            }
        }
    }
    assert!(!seen.is_empty(), "未能从脚本中解析出任何 Phase（提取逻辑或脚本结构变了）");
    for phase in &seen {
        if phase == "failed" {
            continue; // 独立分支：中止退出，不判就绪
        }
        assert!(
            phase_is_handoff_ready_or_later(phase),
            "脚本会写入阶段 `{phase}`，但 phase_is_handoff_ready_or_later 不认识它 → \
             该阶段出现时会被判为「握手未完成」并误报超时。白名单需同步。"
        );
    }
}

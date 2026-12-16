//! 交接式自更新触发（apply_app_update）与 PowerShell 解析

use std::path::{Path, PathBuf};
use super::check::{build_sha, handoff_script_path, resolve_git_dir, resolve_install_root, update_branch};
use super::state::app_update_state;
use crate::commands::shared::{env_compat, local_app_dir};

/// 工作区是否有未提交改动的判定。
///
/// ⚠️ **必须问真实的 git，不能用 mtime 启发式**（2026-09-20 修正）：
/// 旧实现拿 `.git/index` 的 mtime 与 `.git/HEAD` 比大小，理由是「提交或暂存都会先
/// 更新 HEAD/index」——但这半句是错的：**commit 只写 index，HEAD 文件仅作符号引用
/// （`ref: refs/heads/main`），只在 checkout / 切分支时才重写**。于是每次提交后
/// `index > HEAD` 恒成立，**干净树被永久误报为「有未提交改动」**（用户实测：
/// `update-check.json` 报 `dirty: true`，而 `git status --porcelain` 输出为空）。
/// 这与本函数原本宣称的「宁可漏报也不误报」完全相反。
///
/// 改为直接跑 `git status --porcelain`（实测本机 17ms，够快；失败时报「不脏」保持
/// 漏报优先的取向，与 `MERGE_HEAD` 那条同样宁可漏报也不吓唬用户）：
///   · 有输出（含 `??` 未跟踪文件）= 脏 —— 脚本用 `git stash push -u`，未跟踪文件
///     同样会被保存并可能因 pop 冲突而回不来，所以它也算「不干净」；
///   · 空输出 = 干净。
///
/// `GIT_DIR` / `GIT_WORK_TREE` / `GIT_INDEX_FILE` 必须剔除：命令行 git 会继承它们，
/// 一旦被设置就会查询别的仓库（甚至会「成功」返回空结果），属于静默错答案。
pub(super) fn working_tree_dirty(root: &Path) -> bool {
    // 合并/变基中间态：必然「不干净」，且此时 git status 也可能被卡住，先判掉。
    if let Some(git_dir) = resolve_git_dir(root) {
        if git_dir.join("MERGE_HEAD").exists()
            || git_dir.join("rebase-merge").exists()
            || git_dir.join("rebase-apply").exists()
        {
            return true;
        }
    }

    let mut cmd = std::process::Command::new("git");
    cmd.args(["status", "--porcelain"])
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    // Windows 下不弹黑框（GUI 进程调用命令行工具时的常规防御）。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    match cmd.output() {
        Ok(out) if out.status.success() => !String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        // git 不可用 / 非检出 / 执行失败：按「不脏」处理（漏报优先，避免无谓的恐吓文案）。
        _ => false,
    }
}

/// 交接握手判据：状态是否已到达 `handoff-ready` **或任何更晚的阶段**。
///
/// ⚠️ **不可退化为 `phase == "handoff-ready"` 的等值比对**（2026-09-20 修复）：
/// 脚本写完 `handoff-ready` 后立刻写 `preparing`（同一语句块，实测间隔 ~2ms），
/// 而轮询间隔是 150ms —— 等值比对约 98.6% 概率错过那个瞬时值，导致误判握手超时、
/// 拒绝退出，而脚本苦等 180s 后报 `gui-exit-timeout`（用户实测的「更新失败」）。
/// 这些后续阶段只可能在视窗就绪之后出现，判「已到达」与判「等于」语义等价，
/// 但不受轮询间隔与写入速度影响。
pub(super) fn phase_is_handoff_ready_or_later(phase: &str) -> bool {
    matches!(
        phase,
        "handoff-ready"
            | "preparing"
            | "fetching"
            | "merging"
            | "deps"
            | "frontend"
            | "building"
            | "verifying"
            | "restarting"
            | "done"
            | "rolling-back"
            | "rolled-back"
    )
}

/// 退出前停掉反代内核。
///
/// 边车内核（`workbuddy2api-core`）没有父进程退出检测（proxy.rs 的孤儿清理
/// 注释也确认了这点）：GUI 进程消失后它会变孤儿继续监听端口，而更新脚本第 7 步的
/// `Wait-PortReleased` 依赖「端口先消失再出现」来证明新版确实起来了 —— 孤儿占着端口
/// 会让这步 30s 超时并 `Throw-Failure 'port-not-released'` 中止更新。
/// 与托盘「退出」的口径差异（2026-11-09）：托盘退出跑在 Tauri 主线程上，只能
/// fire-and-forget（`proxy::stop_for_exit`，仅发 taskkill 不等待、且不做孤儿探测），
/// 否则窗口会卡住数秒；更新路径则有一个可见的控制台进度窗口，且脚本强依赖
/// 「端口先消失再出现」来证明新版起来了，因此这里仍用同步的 `proxy_stop`
/// 把「内核确实停了」确认下来。
///
/// 失败不阻断退出：清理是尽力而为，脚本侧另有孤儿清理兜底（proxy.rs::climb_to_orphan_root）。
fn stop_proxy_before_exit(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(state) = app.try_state::<crate::ProxyHandle>() {
        if let Err(err) = crate::commands::proxy_stop(state, app.clone(), None) {
            eprintln!("[update] 退出前停止反代失败（不阻断退出）：{err}");
        }
    }
}

/// 发起自动更新：校验前置条件 → 分离进程拉起编排脚本 → 让 GUI 退出。
///
/// 返回后前端应显示「更新程序中」并停止一切交互；GUI 退出由脚本接管，
/// 脚本会在重建完成后重新拉起新 exe（见 `scripts/app-update/windows.ps1`）。
#[tauri::command]
pub fn apply_app_update(app: tauri::AppHandle) -> Result<String, String> {
    let root = resolve_install_root()
        .ok_or_else(|| "当前副本不是源码检出，无法在应用内自更新".to_string())?;
    let script = handoff_script_path(&root);
    if !script.exists() {
        return Err(format!("缺少更新编排脚本：{}", script.display()));
    }

    let branch = update_branch();
    // ⚠️ 端口必须取自配置真源 `load_app_config().port`，与 Hermes 接入检测同一口径
    // （`is_our_proxy_url` 也是这么取的）。**不得**在更新链路上再引入第二个「默认 8787」：
    // 用户把端口配成 9000 时，新版会正常监听 9000，而写死 8787 的健康检查会
    // 探活失败 → 误判 startup-unhealthy → 把正常的新版回滚掉。
    let port = crate::load_app_config().port;
    let log_dir = local_app_dir().join("update");
    std::fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
    let log_path = log_dir.join("app-update.log");
    let state_path = log_dir.join("app-update-state.json");

    // 清掉上一次的状态残留：否则前端可能把上次的 done/failed 当成本次的进度。
    // 脚本随后会立即写入 preparing，此处失败不影响更新流程。
    let _ = std::fs::remove_file(&state_path);

    // 分离启动：经 `cmd start /min` 包装，让脚本拥有一个**可见的最小化控制台**。
    //
    // ⚠️ 为什么不能直接 spawn powershell（2026-09-17 实测踩坑 + 2026-09-20 用户反馈）：
    // ① powershell.exe 是 console-subsystem 程序，`DETACHED_PROCESS` 让它在 console
    //    初始化阶段就死掉，**一行脚本都不执行**（08-09 类故障，Hermes 侧亦有同款记录）。
    // ② 改用 `CREATE_NO_WINDOW` 虽能跑，但**完全隐藏了控制台** —— 用户看不到任何进度，
    //    这也是本次用户反馈「Hermes 能看到进度，你这个看不到」的根因。
    // Hermes 的做法（apps/desktop/electron/updater-process.ts::wrapHandoffForDetachedConsole）：
    //   cmd /d /s /c start "" /min powershell ... -File <script> <args>
    // `start` 给子进程分配自己的（最小化）控制台并彻底脱离 cmd.exe（cmd 立即退出），
    // 既解决 console 初始化问题，又把进度输出呈现给用户。
    // 本机三方式对照实测：cmd start /min → 跑 ✅ 可见窗口 1；CREATE_NEW_CONSOLE → 跑 ✅ 窗口 1；
    //                     CREATE_NO_WINDOW → 跑 ✅ 窗口 0；DETACHED_PROCESS → 不跑 ❌。
    #[cfg(target_os = "windows")]
    {
        let run_id = format!(
            "{:x}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        );
        let shell = resolve_powershell();

        // 参数顺序必须与脚本 param() 声明无关地保持「-File <script> -Name <value>」配对。
        // start 的首个参数是窗口标题，赋予明确标题以防 Windows 默认渲染为 cmd.exe；/min 使其最小化启动。
        let mut cmd = std::process::Command::new("cmd.exe");
        cmd.arg("/d")
            .arg("/s")
            .arg("/c")
            .arg("start")
            .arg("WorkBuddy2API 更新程序")
            .arg("/min")
            .arg(&shell)
            .arg("-NoProfile")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-File")
            .arg(&script)
            .arg("-InstallRoot")
            .arg(&root)
            .arg("-Branch")
            .arg(&branch)
            .arg("-GuiPid")
            .arg(std::process::id().to_string())
            .arg("-LogPath")
            .arg(&log_path)
            .arg("-StatePath")
            .arg(&state_path)
            .arg("-RunId")
            .arg(&run_id)
            // 运行中 exe 的构建提交：脚本据此判断「快进后是否需要重建」。
            // 不能只比工作树 HEAD —— 工作树可能已被 pull 到最新，而跑着的仍是旧产物。
            .arg("-CurrentBuildSha")
            .arg(build_sha())
            // 实际监听端口：健康检查必须探这个端口。写死 8787 会让自定义端口的
            // 用户在新版正常启动时被判 startup-unhealthy 并错误回滚。
            .arg("-Port")
            .arg(port.to_string())
            // 用户是否开着「启动时自动拉起内核」。取配置真源（与前端 settings.js 同一份）。
            // ⚠️ 必须传，不能由脚本猜：关掉自动启动的用户，新 GUI 起来后端口不会监听，
            // 而脚本的启动确认若坚持探活就必然超时 → 把**成功的新版**回滚掉
            // （2026-09-20 用户实测，靠手动从托盘启动内核才躲过）。
            // 传字符串 'true'/'false'：实测 [bool] 参数经 -File 传参在 PowerShell 5.1
            // 与 pwsh 7 上均绑定失败（「无法将 System.String 转换为 System.Boolean」）。
            .arg("-AutoStartProxy")
            .arg(if crate::load_app_config().auto_start_proxy {
                "true"
            } else {
                "false"
            })
            .current_dir(&root)
            .stdin(std::process::Stdio::null())
            // stdout/stderr 交由脚本自己写日志文件，避免句柄继承导致父进程退出被拖住。
            // （脚本的进度输出走 Write-Host → 它自己那个最小化控制台，与这两个管道无关）
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // 刻意**不设置** creation_flags：控制台由 `cmd start` 分配（见上方说明）。
        // 设 CREATE_NO_WINDOW 会把它藏掉，回到「用户看不到进度」的问题。
        cmd.spawn().map_err(|e| format!("无法启动更新程序：{e}"))?;

        // 外部视窗交接握手（Fail-Closed 保护）：严格按本次 run_id 比对，
        // 确认外部微型 Web 视窗已成功启动并就绪（handoff-ready）后，主窗口才退出；
        // 若 8 秒内未收到就绪信号或脚本直接报 failed，则拒绝退出以避免主程序意外消失闪退。
        //
        // ⚠️ **必须用「已进入后续阶段」而非「恰好等于 handoff-ready」做判据**（2026-09-20 修复）：
        // 脚本写完 `handoff-ready` 后会**立刻**写 `preparing`（同一个语句块，实测间隔仅 ~2ms），
        // 而本线程 150ms 才轮询一次 —— 严格等值比对意味着 98.6% 的概率看不见那个瞬时值，
        // 8 秒后误判「握手超时」而拒绝退出，脚本那边则干等 180 秒报 `gui-exit-timeout`。
        // 真实踩到：日志里 handoff-ready 与 preparing 同一秒出现，用户看到「更新失败：等待应用退出超时」。
        // 判据改为「已到达 handoff-ready 或任何更晚的阶段」——那些阶段都只可能在
        // 视窗就绪之后出现，语义等价且不受轮询间隔影响。
        let handle = app.clone();
        let target_run_id = run_id.clone();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
            let mut ready = false;
            while std::time::Instant::now() < deadline {
                if let Ok(Some(state)) = app_update_state() {
                    if state.run_id.as_deref() == Some(&target_run_id) {
                        if phase_is_handoff_ready_or_later(&state.phase) {
                            ready = true;
                            break;
                        } else if state.phase == "failed" {
                            eprintln!("[update] updater 启动即报 failed，中止交接退出");
                            break;
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            if ready {
                // ⚠️ 退出前必须显式停掉反代内核。边车内核没有父进程退出检测：
                // 只 handle.exit(0) 会让它变孤儿继续占着端口，脚本随后的
                // Wait-PortReleased 会判「端口未释放」并中止更新（30s 后报 port-not-released）。
                // 与托盘「退出」同口径（lib.rs 的 "quit" 分支）。
                stop_proxy_before_exit(&app);
                handle.exit(0);
            } else {
                eprintln!("[update] handoff-ready 握手超时或失败，主窗口保持存活");
            }
        });

        Ok(format!("更新程序已启动，日志：{}", log_path.display()))
    }
    #[cfg(not(target_os = "windows"))]
    {
        // 本项目仅支持 Windows 桌面端
        let _ = (app, log_path);
        Err("仅支持 Windows 桌面端应用内自更新".into())
    }
}

/// 解析用于运行更新脚本的 PowerShell 可执行文件。
///
/// 优先级：`WORKBUDDY2API_POWERSHELL` 显式指定 > PATH 上的 pwsh（7+，不受 Store 别名影响）
/// > 系统自带 Windows PowerShell 5.1（`%SystemRoot%\System32\WindowsPowerShell\v1.0\`）。
///
/// ⚠️ 5.1 回退不可省：pwsh 是独立安装项，干净 Windows 上未必存在；
/// 而更新脚本本身已兼容 5.1（无 BOM 写入、避免 5.1 不支持的语法）。
/// 只返回 "pwsh" 会让缺 pwsh 的机器在 `cmd.spawn()` 处以
/// 「无法启动更新程序：系统找不到指定的文件」失败，用户完全无从判断原因。
/// 确定 Windows 下用于执行更新编排脚本的 PowerShell 解析路径。
///
/// 优先级原则（用户明确要求）：
/// 1. 优先调用 PowerShell 7 (`pwsh.exe`)，且尽可能返回绝对路径（防子进程 PATH 缺失或命令定位失败）；
/// 2. 若系统未安装 PowerShell 7，再优雅降级为系统自带的 Windows PowerShell (`powershell.exe` 5.1)。
#[cfg(target_os = "windows")]
pub(super) fn resolve_powershell() -> String {
    // 0. 环境变量 POWERSHELL 显式指定（最高优先级）
    if let Some(p) = env_compat("POWERSHELL").filter(|p| path_is_executable(Path::new(p))) {
        return p;
    }

    // 1. 优先寻找 PowerShell 7 (pwsh)
    // 1a. PATH 上的 pwsh（若找到，返回规范绝对路径）
    if let Some(p) = which("pwsh") {
        return p.to_string_lossy().to_string();
    }
    // 1b. 常见的 PowerShell 7 标准物理安装位置（覆盖未加入用户全局 PATH 的情况）
    let program_files = std::env::var("ProgramFiles").unwrap_or_else(|_| "C:\\Program Files".to_string());
    let local_app_data = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let program_files_x86 = std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| "C:\\Program Files (x86)".to_string());

    let pwsh7_candidates = [
        Path::new(&program_files).join("PowerShell").join("7").join("pwsh.exe"),
        Path::new(&local_app_data).join("Programs").join("PowerShell").join("7").join("pwsh.exe"),
        Path::new(&program_files_x86).join("PowerShell").join("7").join("pwsh.exe"),
        Path::new(&local_app_data).join("Microsoft").join("WindowsApps").join("pwsh.exe"),
    ];
    for candidate in &pwsh7_candidates {
        if path_is_executable(candidate) {
            return candidate.to_string_lossy().to_string();
        }
    }

    // 2. pwsh 7 不存在，降级为普通 Windows PowerShell (5.1)
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    let ps51 = Path::new(&system_root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if path_is_executable(&ps51) {
        return ps51.to_string_lossy().to_string();
    }
    if let Some(p) = which("powershell") {
        return p.to_string_lossy().to_string();
    }

    // 3. 都找不到仍返回 "powershell"，让调用方的 spawn 报错带上原始信息
    "powershell".to_string()
}

/// 在 PATH 中查找可执行文件（仅 Windows）。
///
/// 之所以不用 `std::process::Command::new("pwsh").arg("--version")` 探测：
/// 那会真的启动一个进程（几十到上百毫秒，且可能被 Store 别名弹窗干扰）。
/// 这里只做「PATH 中是否存在该文件」的纯查询。
#[cfg(target_os = "windows")]
pub(super) fn which(exe: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let exts: Vec<String> = std::env::var("PATHEXT")
        .map(|v| v.split(';').map(|s| s.trim().to_string()).collect())
        .unwrap_or_else(|_| vec![".COM".into(), ".EXE".into(), ".BAT".into(), ".CMD".into()]);

    for dir in std::env::split_paths(&path_var) {
        // 先试原名，再按 PATHEXT 补后缀（pwsh.exe / pwsh.cmd 等）
        let direct = dir.join(exe);
        if path_is_executable(&direct) {
            return Some(direct);
        }
        for ext in &exts {
            let candidate = dir.join(format!("{exe}{ext}"));
            if path_is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// 可执行判定：Windows 上不能只用 `is_file()` —— Store 版 pwsh 的
/// `%LOCALAPPDATA%\Microsoft\WindowsApps\pwsh.exe` 是 **AppExecLink 重解析点**，
/// `is_file()` 对它返回 false，导致 which 静默找不到 pwsh → 回退 PS 5.1 →
/// 5.1 按 GBK 读无 BOM UTF-8 脚本 → 解析即死（真实踩到：更新脚本无声闪退、
/// 无日志无状态文件）。判定口径放宽为「metadata 可查询即放行」：
/// 宽松方向的误差只是「选中坏 shell 然后 spawn 失败可见」，
/// 严格方向的误差是「跳过存在的 shell 静默降级」，后者伤害大得多。
#[cfg(target_os = "windows")]
pub(super) fn path_is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok()
}

#[cfg(not(target_os = "windows"))]
pub(super) fn path_is_executable(p: &Path) -> bool {
    p.is_file()
}


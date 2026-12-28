//! 边车二进制解析、反代进程启停、健康检查与局域网 IP 探测

use crate::ProxyHandle;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tauri::{Manager, State};

use super::logs::{
    log_file_path, rotate_all_logs_if_oversized, rotate_proxy_log_if_oversized,
};
use super::orphan::{kill_process_tree_by_pid, orphan_killer, spawn_kill_tree, wait_timeout};
use super::snapshots::snapshot_cli_args;
use crate::commands::shared::{self, env_compat, local_app_dir};

/// 返回边车可执行文件名 `(plain_name, target_triple_name)`。
fn sidecar_binary_names() -> (&'static str, &'static str) {
    #[cfg(target_arch = "aarch64")]
    return (
        "workbuddy2api-core.exe",
        "workbuddy2api-core-aarch64-pc-windows-msvc.exe",
    );
    #[cfg(not(target_arch = "aarch64"))]
    return (
        "workbuddy2api-core.exe",
        "workbuddy2api-core-x86_64-pc-windows-msvc.exe",
    );
}

/// 按既定优先级寻找 `workbuddy2api-core` 边车二进制（不读环境变量，便于单测隔离）：
/// 1. 主程序同目录（NSIS/便携安装包 externalBin 落地位置及 cargo build 同级产出）
/// 2. Tauri `resource_dir`（直接或 `binaries/` 子目录）
/// 3. 主程序向上 ≤6 层祖先目录中的 `binaries/<triple>`、`src-tauri/binaries/<triple>`、`target/{release,debug}/<plain>`
/// 4. 当前工作目录及其 `src-tauri/binaries/<triple>`、`binaries/<triple>`
fn pick_sidecar_binary(
    exe_path: Option<&Path>,
    resource_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    let (plain_name, triple_name) = sidecar_binary_names();
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(exe_dir) = exe_path.and_then(|p| p.parent()) {
        candidates.push(exe_dir.join(plain_name));
        candidates.push(exe_dir.join(triple_name));
    }
    if let Some(res_dir) = resource_dir {
        candidates.push(res_dir.join(plain_name));
        candidates.push(res_dir.join("binaries").join(triple_name));
        candidates.push(res_dir.join("binaries").join(plain_name));
    }
    if let Some(exe_dir) = exe_path.and_then(|p| p.parent()) {
        for anc in exe_dir.ancestors().take(6) {
            candidates.push(anc.join("binaries").join(triple_name));
            candidates.push(anc.join("src-tauri").join("binaries").join(triple_name));
            candidates.push(anc.join("target").join("release").join(plain_name));
            candidates.push(anc.join("target").join("debug").join(plain_name));
        }
    }
    if let Some(dir) = cwd {
        candidates.push(dir.join(plain_name));
        candidates.push(dir.join("src-tauri").join("binaries").join(triple_name));
        candidates.push(dir.join("binaries").join(triple_name));
    }

    candidates.into_iter().find(|p| p.is_file())
}

fn resolve_sidecar_binary(app: &tauri::AppHandle) -> Option<PathBuf> {
    if let Some(explicit) = env_compat("SIDECAR")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
    {
        return Some(explicit);
    }
    let exe_path = std::env::current_exe().ok();
    let res_dir = app.path().resource_dir().ok();
    let cwd = std::env::current_dir().ok();
    pick_sidecar_binary(exe_path.as_deref(), res_dir.as_deref(), cwd.as_deref())
}

fn active_child_port_or_reap(guard: &mut Option<crate::ProxyChild>) -> Result<Option<u16>, String> {
    if let Some(entry) = guard.as_mut() {
        if entry.child.try_wait().map_err(|e| e.to_string())?.is_none() {
            return Ok(Some(entry.port));
        }
        // 旧进程已自行退出：回收陈旧句柄，允许重新启动新内核
        let _ = guard.take();
    }
    Ok(None)
}

#[tauri::command]
pub async fn proxy_start(
    handle: State<'_, ProxyHandle>,
    app: tauri::AppHandle,
    port: Option<u16>,
    desensitize: Option<bool>,
) -> Result<String, String> {
    // 参数缺省（None）时回退到设置值：每次现读磁盘 settings.json，保证与 UI 最新设置一致；
    // 显式传值时行为不变
    let cfg = crate::load_app_config();
    let port = port.unwrap_or(cfg.port);
    let desensitize = desensitize.unwrap_or(cfg.desensitize);

    let sidecar = resolve_sidecar_binary(&app).ok_or_else(|| {
        "未找到 Rust 边车内核 workbuddy2api-core：可执行 node scripts/build-sidecar.mjs 构建。".to_string()
    })?;
    let mut cmd = Command::new(sidecar);
    cmd.arg("--port").arg(port.to_string());
    // 监听地址：默认回环。非回环（如 0.0.0.0）时内核要求必须带 api_key，
    // 否则 exit 1 拒绝启动——此处提前守卫并给出可操作的错误信息，
    // 避免用户只看到「内核启动后立刻退出」而无从判断原因。
    let listen_host = {
        let h = cfg.listen_host.trim();
        if h.is_empty() { "127.0.0.1".to_string() } else { h.to_string() }
    };
    let is_loopback = listen_host == "127.0.0.1" || listen_host == "localhost" || listen_host == "::1";
    // api_key 先算出来，供监听地址守卫与后续参数追加共用
    let api_key = cfg.api_key.trim().to_string();
    if !is_loopback && api_key.is_empty() {
        return Err("非回环监听（如 0.0.0.0）必须先在设置页配置客户端鉴权密钥，\
                    否则服务将无鉴权暴露给网络。内核也会拒绝启动。"
            .to_string());
    }
    cmd.arg("--host").arg(&listen_host);
    if desensitize {
        cmd.arg("--desensitize");
    }
    // 多账号调度：内核会在每次请求时热读 settings.json 决定实际行为，
    // 这里透传参数仅作为「settings.json 不可读时」的启动默认值兜底，
    // 因此始终传递（即便 off），保证行为可预期。
    let rotate_mode = if cfg.rotate_mode.is_empty() { "off".to_string() } else { cfg.rotate_mode.clone() };
    cmd.arg("--rotate-mode").arg(&rotate_mode);
    cmd.arg("--rotate-count").arg(cfg.rotate_count.to_string());
    // 模型清单模式：内核每次 /v1/models 请求热读 settings.json，这里透传仅作启动兜底
    let list_mode = if cfg.model_list_mode.is_empty() { "all".to_string() } else { cfg.model_list_mode.clone() };
    cmd.arg("--model-list-mode").arg(&list_mode);
    // 客户端鉴权：密钥非空时通过环境变量注入（非空守卫见上方）
    // ⚠️ 刻意不走 `cmd.arg("--api-key").arg(&api_key)`：密钥一旦进入子进程 argv，
    // 本机任意有足够权限的进程都能从任务管理器 / wmic / WMI Win32_Process.CommandLine
    // 读到明文（settings.json 已是明文，不该再开第二处暴露面）。
    // 边车 `--api-key` 缺省时读取 env_compat_sidecar("KEY")
    // （即 WORKBUDDY2API_KEY / 旧名 CODEBUDDY2OPENAI_KEY），无需通过 argv 传参。
    if !api_key.is_empty() {
        cmd.env("WORKBUDDY2API_KEY", &api_key);
    }
    // 用量统计：每次聊天请求完成后由边车内核向该文件追加一行 JSONL，供 usage_summary 聚合
    let usage_dir = local_app_dir().join("usage");
    let _ = std::fs::create_dir_all(&usage_dir);
    cmd.arg("--usage-log").arg(usage_dir.join("usage.jsonl"));
    // 请求快照（调试 Tab 数据源）：与用量文件同目录，经 --snapshots-log 注入路径
    cmd.arg("--snapshots-log").arg(usage_dir.join("snapshots.jsonl"));
    // 快照开关/保留条数：GUI 设置 → CLI → 内核 CONFIG（修改后重启内核生效）
    for a in snapshot_cli_args(cfg.snapshots, cfg.snapshots_keep) {
        cmd.arg(a);
    }

    // 结构化日志：内核 _log() 在 log_path 为空时直接丢弃——不传 --log 则丢失
    // 请求摘要/耗时/错误详情等结构化行（日志页只能看到 uvicorn 原始 stdout）。
    // 级别由设置控制（info/debug/trace）；payload 开关需显式开启（会落盘完整正文）。
    let log_file = local_app_dir().join("converter.log");
    cmd.arg("--log").arg(&log_file);
    let log_level = match cfg.log_level.trim() {
        "debug" => "debug",
        "trace" => "trace",
        _ => "info",
    };
    cmd.arg("--log-level").arg(log_level);
    if cfg.log_payloads {
        // 双闸门：内核仍要求 trace 级才实际落盘正文，此处仅表达用户意图
        cmd.arg("--log-payloads");
    }

    // Windows 平台静默模式设置：如果不开启 debug console，则彻底隐藏黑框
    let show_console = if let Some(cfg_state) = app.try_state::<crate::AppConfigState>() {
        cfg_state.0.lock().map(|c| c.show_debug_console).unwrap_or(false)
    } else {
        false
    };

    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        if !show_console {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
    }

    let health_host = if listen_host == "::1" { "::1" } else { "127.0.0.1" };
    let app_bg = app.clone();
    let spawn_outcome = tokio::task::spawn_blocking(move || -> Result<Option<(u32, u64)>, String> {
        let handle = app_bg.state::<ProxyHandle>();
        let mut guard = handle.0.lock().map_err(|e| e.to_string())?;
        if let Some(_actual_port) = active_child_port_or_reap(&mut guard)? {
            return Ok(None); // already-running
        }

        // 启动前识别端口占用者：孤儿内核 / 旧版 Python 后端按进程树清理并等端口释放，
        // 其它无关进程（含仍被存活 GUI 管理的内核）绝不误杀，直接给出可操作错误。
        if let Some(notice) = orphan_killer::clear_port_for_start(port)? {
            eprintln!("[proxy_start] {notice}");
        }

        // 旧进程句柄已在此处关闭（上方 already-running 检查排除了运行中状态），
        // 启动新子进程前做日志轮转：超过阈值的旧日志整体后移（stdout 1MB/保留 1 份、
        // 结构化日志 5MB/保留 3 份），避免无限增长；
        // ⚠️ 必须在 spawn 之前——Windows 上对内核正在写的 converter.log 做 rename 会失败/丢写。
        // rename 失败（文件被占用）静默跳过，不影响本次启动
        rotate_all_logs_if_oversized();

        // 重定向标准输出与错误输出到本地日志文件，供控制台实时查看
        let log_path = log_file_path();
        let pre_spawn_offset = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| format!("无法创建日志文件: {e}"))?;

        let log_err = log_file.try_clone().map_err(|e| e.to_string())?;

        let child = cmd
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .spawn()
            .map_err(|e| format!("启动反代失败: {e}"))?;
        let child_pid = child.id();
        write_runtime_port_hint(port);
        *guard = Some(crate::ProxyChild { child, port });
        Ok(Some((child_pid, pre_spawn_offset)))
    })
    .await
    .map_err(|e| format!("启动反代后台任务异常: {e}"))??;

    let Some((child_pid, pre_spawn_offset)) = spawn_outcome else {
        let actual_port = handle
            .0
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.port))
            .unwrap_or(port);
        return Ok(format!("already-running(port {actual_port})"));
    };

    // 启动确认：子进程存活 + 端口监听者就是刚拉起的子进程 + /health 正常。
    // 失败时仅在子进程仍未退出时结束它，并只读取本次 spawn 之后新增的脱敏日志尾部。
    if let Err(failure) = confirm_kernel_started(&handle, health_host, port, child_pid).await {
        let reason = match failure {
            ConfirmFailure::Exited(r) => r,
            ConfirmFailure::TimedOut(r) => {
                let app_abort = app.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let h = app_abort.state::<ProxyHandle>();
                    abort_started_child(&h, child_pid);
                })
                .await;
                r
            }
        };
        clear_runtime_port_hint();
        let tail = read_log_tail_since(&log_file_path(), pre_spawn_offset, 4096);
        let err = start_failure_message(&reason, tail.as_deref());
        eprintln!("[proxy_start] {err}");
        return Err(err);
    }

    // 广播服务状态变更事件
    use tauri::Emitter;
    let _ = app.emit("proxy-status-changed", serde_json::json!({ "running": true, "port": port }));

    Ok(format!("started(port {port})"))
}

/// 局域网 IPv4 探测（对标 EasyCLIProxyAPI 的 get_lan_ipv4）：
/// 通过向公网地址发一个「不会真正发包」的 UDP connect 让内核选出默认出口网卡，
/// 从而拿到本机在局域网中的地址，用于向用户展示可连接的地址（如 http://192.168.x.x:8787）。
/// connect 不产生流量，也不依赖外网可达性——只为让路由表选择出口接口。
/// 失败时返回 None（前端优雅降级，不显示地址行）。
#[tauri::command]
pub fn lan_ipv4() -> Option<String> {
    let sock = match std::net::UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(_) => return None,
    };
    // 8.8.8.8:80 仅作路由查询用（UDP connect 不握手、不发包）
    if sock.connect("8.8.8.8:80").is_err() {
        return None;
    }
    sock.local_addr().ok().map(|a| a.ip().to_string())
}

fn runtime_port_hint_path() -> PathBuf {
    local_app_dir().join("proxy.port")
}

fn write_runtime_port_hint_to(path: &Path, port: u16) {
    if port == 0 {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, port.to_string());
}

fn read_runtime_port_hint_from(path: &Path) -> Option<u16> {
    let raw = std::fs::read_to_string(path).ok()?;
    let port = raw.trim().parse::<u16>().ok()?;
    (port > 0).then_some(port)
}

fn clear_runtime_port_hint_at(path: &Path) {
    let _ = std::fs::remove_file(path);
}

fn write_runtime_port_hint(port: u16) {
    write_runtime_port_hint_to(&runtime_port_hint_path(), port);
}

fn read_runtime_port_hint() -> Option<u16> {
    read_runtime_port_hint_from(&runtime_port_hint_path())
}

fn clear_runtime_port_hint() {
    clear_runtime_port_hint_at(&runtime_port_hint_path());
}

fn dedup_candidate_ports(candidates: &[Option<u16>]) -> Vec<u16> {
    let mut ports = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if let Some(p) = candidate.filter(|p| *p > 0) {
            if !ports.contains(&p) {
                ports.push(p);
            }
        }
    }
    ports
}

fn reap_exited_child_and_collect_ports(
    guard: &mut Option<crate::ProxyChild>,
    explicit: Option<u16>,
    hint: Option<u16>,
    cfg_port: u16,
) -> Result<(bool, Vec<u16>), String> {
    let mut had_exited_child = false;
    let mut exited_port = None;
    if let Some(entry) = guard.as_mut() {
        if let Ok(Some(_)) = entry.child.try_wait() {
            had_exited_child = true;
            exited_port = Some(entry.port);
            let _ = guard.take();
        } else {
            return Ok((false, Vec::new()));
        }
    }
    let ports = dedup_candidate_ports(&[explicit, exited_port, hint, Some(cfg_port)]);
    Ok((had_exited_child, ports))
}

#[tauri::command]
pub fn proxy_stop(
    handle: State<'_, ProxyHandle>,
    app: tauri::AppHandle,
    port: Option<u16>,
) -> Result<String, String> {
    let mut guard = handle.0.lock().map_err(|e| e.to_string())?;
    let cfg_port = crate::load_app_config().port;
    let (had_exited_child, candidate_ports) = reap_exited_child_and_collect_ports(
        &mut guard,
        port,
        read_runtime_port_hint(),
        cfg_port,
    )?;

    if let Some(entry) = guard.as_mut() {
        let child = &mut entry.child;
        let pid = child.id();

        // 进程仍在运行，执行精确进程树查杀
        let kill_result = kill_process_tree_by_pid(pid);

        // 有界等待确认退出（最多 600ms），绝不无限阻塞 child.wait()
        let mut exited = wait_timeout(child, std::time::Duration::from_millis(600));

        // 安全 Fallback：若 taskkill 失败或未在时限内退出，触发原生 child.kill() 二次确认
        if !exited {
            eprintln!("[proxy_stop] taskkill 未能确认退出 (PID {pid})，触发 fallback child.kill()");
            let _ = child.kill();
            exited = wait_timeout(child, std::time::Duration::from_millis(300));
        }

        if exited {
            // 确认已终止，安全回收句柄与端口提示
            let _ = guard.take();
            clear_runtime_port_hint();
            rotate_proxy_log_if_oversized();
            use tauri::Emitter;
            let _ = app.emit("proxy-status-changed", serde_json::json!({ "running": false }));
            Ok("stopped".into())
        } else {
            // 进程仍在存活：保持状态自洽，保留 child 句柄在 guard 中避免失控，并抛出明确错误
            let err = match kill_result {
                Err(e) => format!("停止反代进程 (PID {pid}) 失败: {e}"),
                Ok(_) => format!("停止反代进程 (PID {pid}) 超时，进程仍未退出"),
            };
            eprintln!("[proxy_stop] {err}");
            Err(err)
        }
    } else {
        // 无活跃直接子进程（ProxyHandle 为空，或直接子进程已提前退出但可能遗留脱离后代进程）：
        // 按「显式候选 → 已退出子进程端口 → proxy.port 运行提示 → 配置端口」顺序探测并清理孤儿监听者。
        for candidate_port in candidate_ports {
            match orphan_killer::find_and_kill_orphan(candidate_port) {
                Ok(Some(pid)) => {
                    clear_runtime_port_hint();
                    rotate_proxy_log_if_oversized();
                    use tauri::Emitter;
                    let _ = app.emit("proxy-status-changed", serde_json::json!({ "running": false }));
                    return Ok(format!("已清理残留的孤儿内核进程（PID {pid}）"));
                }
                Ok(None) => continue,
                Err(e) => return Err(e),
            }
        }
        clear_runtime_port_hint();
        if had_exited_child {
            rotate_proxy_log_if_oversized();
        }
        use tauri::Emitter;
        let _ = app.emit("proxy-status-changed", serde_json::json!({ "running": false }));
        Ok(if had_exited_child { "stopped" } else { "not-running" }.into())
    }
}

/// 退出路径专用的轻量停止：只回收**本进程持有的**内核句柄，不做孤儿探测，也不等待。
///
/// ⚠️ 为什么不能直接复用 `proxy_stop`（2026-11-09 修复「托盘退出卡好几秒」）：
/// 托盘「退出」与「关闭窗口即退出」都跑在 Tauri 主线程上（`on_menu_event` /
/// `on_window_event`），任何同步等待都会直接表现为「窗口卡住 N 秒才消失」。
/// 而 `proxy_stop` 在 `ProxyHandle` 为空时会调 `orphan_killer::find_and_kill_orphan`，
/// 其第一步是起一个 PowerShell 跑 `Get-NetTCPConnection`——本机实测 powershell
/// 冷启动 1035ms + 该 cmdlet 844ms ≈ **1.7s/次**；若端口上真有孤儿，
/// `climb_to_orphan_root` 每层再加 1.2s（最多 8 层），之后还有 10 轮
/// 「查询 + 500ms 睡眠」等端口释放，最坏 20s+。
///
/// 那套探测是「停止」按钮该付的代价（用户愿意等、且需要知道结果），退出路径不该付：
/// 本 GUI 没持有句柄 = 没有需要回收的东西，孤儿留给用户下次点「停止」清理。
///
/// 有句柄时只拉起 `taskkill /F /T`（实测 33ms）并**立即返回**：taskkill 是独立进程，
/// 本进程随后退出不会中断它，内核会在几十毫秒内被它带走。刻意不用 `.output()`——
/// 退出路径上多等 600ms，用户感知到的就是「点了退出没反应」。
pub fn stop_for_exit(handle: &ProxyHandle) {
    let Ok(mut guard) = handle.0.lock() else {
        return; // 锁中毒（持锁线程已 panic）：已无法安全操作子进程，交给 OS 收尾
    };
    let Some(entry) = guard.as_mut() else {
        return; // 本 GUI 从未启动过内核：无句柄可回收，跳过孤儿探测
    };
    let child = &mut entry.child;
    if matches!(child.try_wait(), Ok(Some(_))) {
        let _ = guard.take(); // 早已自行退出，只回收句柄
        return;
    }

    let pid = child.id();
    if let Err(err) = spawn_kill_tree(pid) {
        // 极罕见：taskkill 拉不起来。退回原生 kill（同为同步调用，但无等待）
        eprintln!("[stop_for_exit] taskkill 启动失败，退回 child.kill(): {err}");
        let _ = child.kill();
    }
}

#[tauri::command]
pub async fn proxy_restart(
    handle: State<'_, ProxyHandle>,
    app: tauri::AppHandle,
    port: Option<u16>,
    desensitize: Option<bool>,
    stop_port: Option<u16>,
) -> Result<String, String> {
    let app_stop = app.clone();
    tokio::task::spawn_blocking(move || {
        let h = app_stop.state::<ProxyHandle>();
        proxy_stop(h, app_stop.clone(), stop_port)
    })
    .await
    .map_err(|e| format!("停止反代后台任务异常: {e}"))??;
    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    proxy_start(handle, app, port, desensitize).await
}

/// 启动确认超时（毫秒）：子进程存活、端口监听者归属、`/health` 三项都通过才算启动成功。
/// 放宽至 8s 兼容冷启动/杀软首扫场景，避免误杀健康内核。
const START_CONFIRM_TIMEOUT_MS: u64 = 8000;
const START_CONFIRM_POLL_INTERVAL_MS: u64 = 100;

enum ConfirmFailure {
    Exited(String),
    TimedOut(String),
}

fn read_log_tail_since(path: &Path, start_offset: u64, max_bytes: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= start_offset {
        return None;
    }
    let delta = (len - start_offset) as usize;
    let to_read = delta.min(max_bytes);
    let seek_pos = len - to_read as u64;
    file.seek(SeekFrom::Start(seek_pos)).ok()?;
    let mut buf = vec![0u8; to_read];
    let n = file.read(&mut buf).ok()?;
    if n == 0 {
        return None;
    }
    let raw = String::from_utf8_lossy(&buf[..n]);
    Some(wb2a_kernel::storage::sanitize_log_text(&raw))
}

/// 轮询确认刚拉起的内核真正就绪：
/// 1. 子进程仍存活（未因 `os error 10048` 等端口占用立即退出）；
/// 2. 端口监听者 PID 就是刚拉起的子进程；
/// 3. `/health` 返回正常（正式构建同时核验内核身份字段）。
async fn confirm_kernel_started(
    handle: &ProxyHandle,
    host: &str,
    port: u16,
    pid: u32,
) -> Result<(), ConfirmFailure> {
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(START_CONFIRM_TIMEOUT_MS);
    let mut last_reason: String;
    loop {
        {
            let mut guard = handle
                .0
                .lock()
                .map_err(|e| ConfirmFailure::TimedOut(e.to_string()))?;
            match guard.as_mut() {
                Some(entry) if entry.child.id() == pid => match entry.child.try_wait() {
                    Ok(Some(status)) => {
                        let _ = guard.take();
                        return Err(ConfirmFailure::Exited(format!("内核进程已退出（{status}）")));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        return Err(ConfirmFailure::TimedOut(format!("读取内核进程状态失败: {e}")));
                    }
                },
                _ => {
                    return Err(ConfirmFailure::Exited(
                        "启动确认期间内核句柄已被回收".to_string(),
                    ));
                }
            }
        }

        match orphan_killer::find_listener_pid(port) {
            Ok(Some(listener)) if listener == pid => {
                match fetch_health_host(host, port, std::time::Duration::from_millis(800)).await {
                    Ok(payload) => {
                        if !cfg!(debug_assertions) {
                            let expected_sha = env!("WORKBUDDY2API_BUILD_SHA");
                            let actual_sha = payload
                                .get("build_sha")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let actual_ver = payload
                                .get("version")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if actual_ver != env!("CARGO_PKG_VERSION")
                                || (expected_sha != "unknown" && actual_sha != expected_sha)
                            {
                                return Err(ConfirmFailure::TimedOut(format!(
                                    "启动的内核版本与当前 GUI 不一致（期望 {}@{}，实际 {}@{}）",
                                    env!("CARGO_PKG_VERSION"),
                                    expected_sha,
                                    actual_ver,
                                    actual_sha
                                )));
                            }
                        }
                        return Ok(());
                    }
                    Err(e) => last_reason = format!("健康检查未通过: {e}"),
                }
            }
            Ok(Some(other)) => {
                last_reason = format!("端口 {port} 的监听者不是刚启动的内核（PID {other}）");
            }
            Ok(None) => last_reason = format!("端口 {port} 尚未开始监听"),
            Err(e) => last_reason = e,
        }

        if std::time::Instant::now() >= deadline {
            return Err(ConfirmFailure::TimedOut(format!(
                "等待内核就绪超时（{}ms，{last_reason}）",
                START_CONFIRM_TIMEOUT_MS
            )));
        }
        tokio::time::sleep(std::time::Duration::from_millis(
            START_CONFIRM_POLL_INTERVAL_MS,
        ))
        .await;
    }
}

/// 启动确认失败后的收尾：先持锁核实句柄归属 PID 未变再终止，仅确认退出才回收句柄。
fn abort_started_child(handle: &ProxyHandle, pid: u32) {
    let Ok(mut guard) = handle.0.lock() else {
        return;
    };
    let same = guard.as_ref().map(|entry| entry.child.id()) == Some(pid);
    if !same {
        return;
    }
    let already_exited = guard
        .as_mut()
        .and_then(|entry| entry.child.try_wait().ok().flatten())
        .is_some();
    if already_exited {
        let _ = guard.take();
        return;
    }
    let kill_ok = kill_process_tree_by_pid(pid).is_ok();
    let exited = if let Some(entry) = guard.as_mut() {
        wait_timeout(&mut entry.child, std::time::Duration::from_millis(500))
    } else {
        false
    };
    if exited || (kill_ok && guard.as_mut().is_some_and(|e| matches!(e.child.try_wait(), Ok(Some(_))))) {
        let _ = guard.take();
    }
}

/// 把启动确认失败原因与 `proxy_stdout.log` 尾部拼成可诊断的错误信息。
fn start_failure_message(reason: &str, log_tail: Option<&str>) -> String {
    match log_tail.map(str::trim).filter(|tail| !tail.is_empty()) {
        Some(tail) => {
            let lines: Vec<&str> = tail.lines().collect();
            let start = lines.len().saturating_sub(20);
            format!(
                "内核启动确认失败: {reason}；proxy_stdout.log 尾部:\n{}",
                lines[start..].join("\n")
            )
        }
        None => format!("内核启动确认失败: {reason}（proxy_stdout.log 无输出）"),
    }
}

/// GUI 当前构建期望的内核身份：与内核 `/health` 的 `kernel/version/build_sha` 逐项比对，
/// 缺字段或任一项不一致即判定为陈旧后端。
#[tauri::command]
pub fn proxy_kernel_identity() -> serde_json::Value {
    serde_json::json!({
        "kernel": wb2a_kernel::KERNEL_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "build_sha": env!("WORKBUDDY2API_BUILD_SHA"),
    })
}

fn validate_health_response(status: u16, body_text: &str) -> Result<serde_json::Value, String> {
    if !(200..300).contains(&status) {
        return Err(format!("健康检查返回异常 HTTP 状态: {status}"));
    }
    let payload: serde_json::Value =
        serde_json::from_str(body_text).map_err(|e| format!("健康检查响应非合法 JSON: {e}"))?;
    if payload.get("status").and_then(|s| s.as_str()) != Some("ok") {
        return Err("目标端口响应缺少 status=\"ok\"，非本反代服务".to_string());
    }
    Ok(payload)
}

async fn fetch_health_host(
    host: &str,
    port: u16,
    timeout: std::time::Duration,
) -> Result<serde_json::Value, String> {
    let url = if host == "::1" {
        format!("http://[::1]:{port}/health")
    } else {
        format!("http://127.0.0.1:{port}/health")
    };
    // 本机环回直连，绕过环境代理：否则 ALL_PROXY 指向 3067 时，
    // Karing 未连节点会让健康检查挂起，误报「内核未启动」
    let fut = async {
        let resp = shared::local_client(10)
            .get(&url)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let body_text = resp.text().await.map_err(|e| e.to_string())?;
        validate_health_response(status, &body_text)
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| "健康检查请求超时".to_string())?
}

async fn fetch_health(
    port: u16,
    timeout: std::time::Duration,
) -> Result<serde_json::Value, String> {
    let cfg = crate::load_app_config();
    let host = if cfg.listen_host.trim() == "::1" { "::1" } else { "127.0.0.1" };
    fetch_health_host(host, port, timeout).await
}

#[tauri::command]
pub async fn proxy_health(port: u16) -> Result<serde_json::Value, String> {
    fetch_health(port, std::time::Duration::from_secs(10)).await
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;

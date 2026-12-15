// Tauri v2 主进程：生命周期、多账号管理、系统托盘与关闭策略控制
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Child;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Mutex;
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager, State, WindowEvent,
};

pub mod commands;

pub struct ProxyChild {
    pub child: Child,
    pub port: u16,
}

pub struct ProxyHandle(pub Mutex<Option<ProxyChild>>);

/// 进程内「首次开窗」门控：只有进程启动后第一次打开主窗口能拿到 `true`。
///
/// 存在意义：`auto_start_proxy` 只应在应用首次启动时生效。用户把窗口关到托盘、
/// 在托盘里手动停掉内核后再点开界面时，前端必须**不得**把内核重新拉起
/// （否则「停止」永远无效）。托盘重建窗口属于同一进程内的第二次开窗，必须返回 false。
pub struct InitialStartupGate(std::sync::atomic::AtomicBool);

impl InitialStartupGate {
    pub fn new() -> Self {
        Self(std::sync::atomic::AtomicBool::new(true))
    }

    /// 原子地取走首次启动权：首个调用者得 `true`，其余一律 `false`。
    pub fn claim(&self) -> bool {
        self.0.swap(false, std::sync::atomic::Ordering::SeqCst)
    }
}

impl Default for InitialStartupGate {
    fn default() -> Self {
        Self::new()
    }
}

#[tauri::command]
fn claim_initial_startup(state: State<'_, InitialStartupGate>) -> bool {
    state.claim()
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CloseAction {
    Quit,       // 关闭窗口退出程序并停止服务
    #[default]
    HideToTray, // 关闭窗口不停用服务，隐藏至系统托盘后台运行
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "snake_case")]
pub struct AppConfig {
    pub close_action: CloseAction,
    pub auto_start_proxy: bool,
    pub show_debug_console: bool,
    /// 反代监听端口；serde default 保证旧 settings.json 缺字段时反序列化兼容
    #[serde(default = "default_proxy_port")]
    pub port: u16,
    /// 是否对上游响应做脱敏处理；serde default 保证旧 settings.json 缺字段时反序列化兼容
    #[serde(default = "default_desensitize")]
    pub desensitize: bool,
    /// 多账号轮换模式：off | failover | roundrobin
    #[serde(default = "default_rotate_mode")]
    pub rotate_mode: String,
    /// 轮询请求阈值（默认 1）
    #[serde(default = "default_rotate_count")]
    pub rotate_count: u32,
    /// /v1/models 清单模式：all（全量带可用性标记）| available（剔除不可用）；默认 all 兼容旧版
    #[serde(default = "default_model_list_mode")]
    pub model_list_mode: String,
    /// 客户端鉴权密钥（可选）：非空时内核要求所有请求携带 Bearer/x-api-key；
    /// serde default 保证旧 settings.json 缺字段时反序列化兼容（空串 = 不鉴权，回环默认）
    #[serde(default)]
    pub api_key: String,
    /// 内核结构化日志级别：info（默认，仅请求摘要与耗时）| debug（含错误详情）| trace（完整请求体，自动脱敏）
    #[serde(default = "default_log_level")]
    pub log_level: String,
    /// 是否落盘完整 Prompt / 响应正文（危险：仅在 trace 级生效，默认关闭）
    #[serde(default)]
    pub log_payloads: bool,
    /// 反代监听地址：默认 127.0.0.1（仅本机）；设为 0.0.0.0 可让局域网内其它设备访问
    /// （高危：内核要求必须同时配置 api_key，否则拒绝启动）
    #[serde(default = "default_listen_host")]
    pub listen_host: String,
    /// 请求快照开关（调试 Tab 数据源）：默认开启；关闭后内核不再落盘（设置页有关闭项）
    #[serde(default = "default_snapshots")]
    pub snapshots: bool,
    /// 快照保留条数（默认 200，超 2*keep 轮转保留 keep 条）
    #[serde(default = "default_snapshots_keep")]
    pub snapshots_keep: u32,
}

fn default_listen_host() -> String {
    // 安全默认：仅回环监听，绝不默认暴露到网络
    "127.0.0.1".to_string()
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_proxy_port() -> u16 {
    8787
}

fn default_desensitize() -> bool {
    true
}

fn default_rotate_mode() -> String {
    "off".to_string()
}

fn default_rotate_count() -> u32 {
    1
}

fn default_model_list_mode() -> String {
    "all".to_string()
}

fn default_snapshots() -> bool {
    true
}

fn default_snapshots_keep() -> u32 {
    200
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            close_action: CloseAction::HideToTray,
            auto_start_proxy: false,
            show_debug_console: false, // 默认为静默不显示窗口
            port: default_proxy_port(),
            desensitize: default_desensitize(),
            rotate_mode: default_rotate_mode(),
            rotate_count: default_rotate_count(),
            model_list_mode: default_model_list_mode(),
            api_key: String::new(), // 默认不鉴权（回环监听场景）
            log_level: default_log_level(),
            log_payloads: false, // 默认不落盘 Prompt 正文（隐私敏感）
            listen_host: default_listen_host(),
            snapshots: default_snapshots(),
            snapshots_keep: default_snapshots_keep(),
        }
    }
}

pub struct AppConfigState(pub Mutex<AppConfig>);

// ---------------------------------------------------------------------------
// 窗口尺寸记忆（对标上游 MainWindowSizeState 的简化版）
// 独立存储于 window.json，避免与 AppConfig 契约纠缠；记录的是逻辑尺寸
// ---------------------------------------------------------------------------

/// 主窗口尺寸状态：采用单后台 Worker + 通知 Channel 模型做 500ms 去抖。
/// 关键保证：
/// 1. `latest` Mutex 是落盘尺寸的唯一真源；
/// 2. Channel 仅传递通知信号 `()`，绝不由信道队列决定最终尺寸；
/// 3. 高频 resize 导致 channel 满丢弃通知时，静默期满后落盘的仍 100% 必定是最后一次 update() 的尺寸。
pub struct WindowSizeState {
    tx: SyncSender<()>,
    latest: std::sync::Arc<Mutex<(f64, f64)>>,
    save_lock: std::sync::Arc<Mutex<()>>,
}

impl Default for WindowSizeState {
    fn default() -> Self {
        Self::new(500)
    }
}

impl WindowSizeState {
    pub fn new(debounce_ms: u64) -> Self {
        // 容量为 64 的同步信道仅传递信号 ()，配合 try_send 确保极高频事件不会阻塞 UI
        let (tx, rx) = sync_channel::<()>(64);
        let latest = std::sync::Arc::new(Mutex::new((0.0, 0.0)));
        let save_lock = std::sync::Arc::new(Mutex::new(()));
        let latest_worker = latest.clone();
        let save_lock_worker = save_lock.clone();

        std::thread::Builder::new()
            .name("window-resize-debouncer".into())
            .spawn(move || {
                run_resize_worker_serialized_with_sink(
                    rx,
                    latest_worker,
                    save_lock_worker,
                    std::time::Duration::from_millis(debounce_ms),
                    save_window_size,
                );
            })
            .expect("failed to spawn window-resize-debouncer");

        Self {
            tx,
            latest,
            save_lock,
        }
    }

    pub fn update(&self, width: f64, height: f64) {
        // 先写唯一真源 latest
        if let Ok(mut l) = self.latest.lock() {
            *l = (width, height);
        }
        // 仅触发通知；即使队列满丢弃通知，由于已有通知处于等待中，静默期后必读 latest 最新尺寸
        let _ = self.tx.try_send(());
    }

    pub fn get_latest(&self) -> (f64, f64) {
        self.latest.lock().map(|v| *v).unwrap_or((0.0, 0.0))
    }
}

pub(crate) fn run_resize_worker_serialized_with_sink<F>(
    rx: Receiver<()>,
    latest: std::sync::Arc<Mutex<(f64, f64)>>,
    save_lock: std::sync::Arc<Mutex<()>>,
    debounce_duration: std::time::Duration,
    sink: F,
) where
    F: Fn(f64, f64),
{
    let flush_latest = || {
        let _guard = save_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = latest.lock().map(|v| *v).unwrap_or((0.0, 0.0));
        sink(w, h);
    };
    while let Ok(()) = rx.recv() {
        loop {
            match rx.recv_timeout(debounce_duration) {
                Ok(()) => {
                    // 防抖窗口内收到新事件通知，重置倒计时继续等待静默
                }
                Err(RecvTimeoutError::Timeout) => {
                    // 静默期满，先获取写入串行锁再读 latest 落盘，防止与同期同步 flush 乱序覆盖
                    flush_latest();
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    // Sender 释放（程序退出），串行读取最新真实尺寸落盘并安全退出 worker
                    flush_latest();
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn run_resize_worker_with_sink<F>(
    rx: Receiver<()>,
    latest: std::sync::Arc<Mutex<(f64, f64)>>,
    debounce_duration: std::time::Duration,
    sink: F,
) where
    F: Fn(f64, f64),
{
    let local_lock = std::sync::Arc::new(Mutex::new(()));
    run_resize_worker_serialized_with_sink(rx, latest, local_lock, debounce_duration, sink);
}

static WINDOW_SIZE_FILE_LOCK: Mutex<()> = Mutex::new(());

fn window_state_path() -> PathBuf {
    // 复用 commands 的路径工具：%LOCALAPPDATA%\workbuddy2api
    commands::local_app_dir().join("window.json")
}

pub(crate) fn write_window_size_to_path_serialized(path: &PathBuf, width: f64, height: f64) {
    if width < 200.0 || height < 200.0 {
        return;
    }
    let _guard = WINDOW_SIZE_FILE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = path.with_extension("json.tmp");
    let payload = serde_json::json!({ "width": width, "height": height });
    if let Ok(raw) = serde_json::to_string_pretty(&payload) {
        if std::fs::write(&tmp, raw).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

fn save_window_size(width: f64, height: f64) {
    let path = window_state_path();
    write_window_size_to_path_serialized(&path, width, height);
}

/// 读取记忆的窗口逻辑尺寸；值 ≥ 400×300 才返回，读取失败静默跳过
fn load_window_size() -> Option<(f64, f64)> {
    let raw = std::fs::read_to_string(window_state_path()).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let w = val.get("width").and_then(|v| v.as_f64())?;
    let h = val.get("height").and_then(|v| v.as_f64())?;
    if w >= 400.0 && h >= 300.0 {
        Some((w, h))
    } else {
        None
    }
}

/// 事件去抖：向单一后台 worker 投递最新尺寸，500ms 内无新事件才最终落盘
fn track_window_resize(app: &tauri::AppHandle, logical_w: f64, logical_h: f64) {
    if let Some(state) = app.try_state::<WindowSizeState>() {
        state.update(logical_w, logical_h);
    }
}

pub(crate) fn flush_latest_locked_with_sink<F: FnOnce(f64, f64)>(
    latest: &Mutex<(f64, f64)>,
    save_lock: &Mutex<()>,
    sink: F,
) {
    let _guard = save_lock.lock().unwrap_or_else(|e| e.into_inner());
    let (w, h) = latest.lock().map(|v| *v).unwrap_or((0.0, 0.0));
    // 从未记录过尺寸（latest 仍是初值 0×0）时不得写盘，否则会用 0×0 覆盖既有记忆
    if w > 0.0 && h > 0.0 {
        sink(w, h);
    }
}

/// 立即把 latest 中的最新逻辑尺寸落盘（跳过 500ms 去抖）。
///
/// 存在意义：窗口关闭/销毁时距离最后一次 resize 往往不足 500ms，去抖 worker
/// 还没写盘窗口就没了 —— 记忆尺寸会永久丢失。关闭路径必须同步 flush 一次。
pub(crate) fn flush_window_size_with_sink<F: FnOnce(f64, f64)>(
    state: &WindowSizeState,
    sink: F,
) {
    flush_latest_locked_with_sink(&state.latest, &state.save_lock, sink);
}

fn flush_window_size_now(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<WindowSizeState>() {
        flush_window_size_with_sink(&state, save_window_size);
    }
}

/// 主窗口是否需要重建：窗口已不存在（已销毁到托盘）时才重建。
fn should_recreate_main_window(window_exists: bool) -> bool {
    !window_exists
}

/// 是否拦截 `ExitRequested`。
///
/// - `code == None`：最后一个窗口被销毁触发的自然退出请求。HideToTray 下必须拦截
///   （保活 Rust 主进程 + 托盘 + 内核）；但 `close_action=Quit` 的关窗路径必须放行，
///   否则「关闭窗口即退出」失效。
/// - `code == Some(_)`：显式 `app.exit(n)`（托盘「退出」、更新交接），必须放行。
fn should_prevent_exit(code: Option<i32>, quit_requested: bool) -> bool {
    code.is_none() && !quit_requested
}

/// 关窗时是否走「直接退出」语义（由 `close_action` 决定）。
pub struct ExitIntent(std::sync::atomic::AtomicBool);

impl ExitIntent {
    pub fn new() -> Self {
        Self(std::sync::atomic::AtomicBool::new(false))
    }
    pub fn mark_quit(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn is_quit(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Default for ExitIntent {
    fn default() -> Self {
        Self::new()
    }
}

/// 显示主窗口；窗口已被销毁（HideToTray）时按 tauri.conf.json 的 "main" 配置重建，
/// 并套用记忆的逻辑尺寸。托盘菜单 / 单实例回调 / 托盘左键三处入口共用此助手。
pub fn show_or_recreate_main_window(app: &tauri::AppHandle) {
    if !should_recreate_main_window(app.get_webview_window("main").is_some()) {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
        return;
    }

    let Some(cfg) = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == "main")
        .cloned()
    else {
        return;
    };

    match tauri::WebviewWindowBuilder::from_config(app, &cfg) {
        Ok(builder) => match builder.build() {
            Ok(window) => {
                if let Some((w, h)) = load_window_size() {
                    let _ = window.set_size(tauri::LogicalSize::new(w, h));
                }
                let _ = window.show();
                let _ = window.set_focus();
            }
            Err(e) => {
                eprintln!("重建主窗口失败: {e}");
            }
        },
        Err(e) => {
            eprintln!("读取主窗口配置失败: {e}");
        }
    }
}

fn config_file_path() -> PathBuf {
    // 复用 commands 的路径工具：LOCALAPPDATA 环境变量优先，避免硬编码用户目录
    let dir = commands::local_app_dir();
    dir.join("settings.json")
}

pub fn load_app_config() -> AppConfig {
    let p = config_file_path();
    if p.exists() {
        // 经 BOM 剥除读取：用户用记事本 / PowerShell 5.1 手改过的 settings.json 常带 UTF-8 BOM，
        // serde_json 遇到即解析失败 → 回退默认值 → 用户随手一保存就把整对象抹回默认
        if let Ok(raw) = commands::shared::read_text_strip_bom(&p) {
            if let Ok(cfg) = serde_json::from_str::<AppConfig>(&raw) {
                return cfg;
            }
        }
    }
    AppConfig::default()
}

pub fn save_app_config(cfg: &AppConfig) -> Result<(), String> {
    let p = config_file_path();
    let raw = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    commands::shared::atomic_write_secret_file(&p, &raw).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn get_app_settings(state: State<'_, AppConfigState>) -> Result<AppConfig, String> {
    let guard = state.0.lock().map_err(|e| e.to_string())?;
    Ok(guard.clone())
}

pub(crate) fn save_app_settings_with_writer<F>(
    settings: AppConfig,
    state_lock: &std::sync::Mutex<AppConfig>,
    writer: F,
) -> Result<String, String>
where
    F: FnOnce(&AppConfig) -> Result<(), String>,
{
    // 关键一致性保证：先获取互斥锁，在持锁保护下执行写盘与内存同步，
    // 彻底串行化并发保存请求；写盘若失败直接返回 Err，内存严格保持原值
    let mut guard = state_lock.lock().map_err(|e| e.to_string())?;
    writer(&settings)?;
    *guard = settings;
    Ok("设置已成功保存".into())
}

#[tauri::command]
fn save_app_settings(
    settings: AppConfig,
    state: State<'_, AppConfigState>,
) -> Result<String, String> {
    save_app_settings_with_writer(settings, &state.0, save_app_config)
}

pub(crate) fn spawn_tray_proxy_action<F>(
    thread_name: &str,
    action_lock: std::sync::Arc<Mutex<()>>,
    action: F,
) where
    F: FnOnce() + Send + 'static,
{
    let _ = std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let _guard = action_lock.lock().unwrap_or_else(|e| e.into_inner());
            action();
        });
}

fn run_tray_restart_sequence<FStop, FSleep, FStart>(
    stop_fn: FStop,
    sleep_fn: FSleep,
    start_fn: FStart,
) -> Result<String, String>
where
    FStop: FnOnce() -> Result<String, String>,
    FSleep: FnOnce(),
    FStart: FnOnce() -> Result<String, String>,
{
    stop_fn()?;
    sleep_fn();
    start_fn()
}

pub fn update_tray_status<R: tauri::Runtime>(
    proxy_handle: &ProxyHandle,
    status_item: &MenuItem<R>,
    toggle_item: &MenuItem<R>,
) {
    let mut is_running = false;
    if let Ok(mut guard) = proxy_handle.0.lock() {
        if let Some(entry) = guard.as_mut() {
            if entry.child.try_wait().map(|s| s.is_none()).unwrap_or(false) {
                is_running = true;
            }
        }
    }

    if is_running {
        let _ = status_item.set_text("内核状态：运行中");
        let _ = toggle_item.set_text("停止内核");
    } else {
        let _ = status_item.set_text("内核状态：已停止");
        let _ = toggle_item.set_text("启动内核");
    }
}

pub fn run_app() {
    let initial_config = load_app_config();

    tauri::Builder::default()
        // 单实例锁必须最先注册：第二次启动进程会把参数转发给首个实例后自动退出，
        // 此回调在首个实例内触发，把已存在的主窗口带到前台
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // 窗口可能已被销毁到托盘：必须走「显示或重建」统一入口
            show_or_recreate_main_window(app);
        }))
        .plugin(tauri_plugin_shell::init())
        .manage(ProxyHandle(Mutex::new(None)))
        .manage(AppConfigState(Mutex::new(initial_config)))
        .manage(WindowSizeState::default())
        .manage(InitialStartupGate::new())
        .manage(ExitIntent::new())
        .setup(|app| {
            // 系统托盘右键菜单（完全对齐代理内核标准交互）
            let open_item = MenuItem::with_id(app, "open", "打开主界面", true, None::<&str>)?;
            let sep1 = PredefinedMenuItem::separator(app)?;
            let status_item = MenuItem::with_id(app, "status", "内核状态：已停止", false, None::<&str>)?;
            let toggle_item = MenuItem::with_id(app, "toggle_core", "启动内核", true, None::<&str>)?;
            let restart_item = MenuItem::with_id(app, "restart_core", "重启内核", true, None::<&str>)?;
            let sep2 = PredefinedMenuItem::separator(app)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;

            let menu = Menu::with_items(
                app,
                &[
                    &open_item,
                    &sep1,
                    &status_item,
                    &toggle_item,
                    &restart_item,
                    &sep2,
                    &quit_item,
                ],
            )?;

            let status_item_menu = status_item.clone();
            let toggle_item_menu = toggle_item.clone();

            let status_item_click = status_item.clone();
            let toggle_item_click = toggle_item.clone();

            let tray_action_lock = std::sync::Arc::new(Mutex::new(()));

            let _tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().cloned().expect("应用图标缺失"))
                .tooltip("WorkBuddy2API 桌面控制台")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app_handle, event| {
                    let proxy_opt = app_handle.try_state::<ProxyHandle>();
                    match event.id().as_ref() {
                        "open" => {
                            // 窗口可能已被销毁到托盘：必须走「显示或重建」统一入口
                            show_or_recreate_main_window(app_handle);
                        }
                        "toggle_core" => {
                            let app_handle = app_handle.clone();
                            let status_item = status_item_menu.clone();
                            let toggle_item = toggle_item_menu.clone();
                            spawn_tray_proxy_action(
                                "tray-toggle-core",
                                tray_action_lock.clone(),
                                move || {
                                    if let Some(handle) = app_handle.try_state::<ProxyHandle>() {
                                        let mut is_running = false;
                                        if let Ok(mut guard) = handle.0.lock() {
                                            if let Some(entry) = guard.as_mut() {
                                                if entry
                                                    .child
                                                    .try_wait()
                                                    .map(|s| s.is_none())
                                                    .unwrap_or(false)
                                                {
                                                    is_running = true;
                                                }
                                            }
                                        }
                                        if is_running {
                                            let _ = commands::proxy_stop(
                                                handle.clone(),
                                                app_handle.clone(),
                                                None,
                                            );
                                        } else {
                                            // 每次触发时从磁盘现读 settings.json，确保托盘与 UI 最新设置一致（不用启动时缓存）
                                            let cfg = load_app_config();
                                            let _ = commands::proxy_start(
                                                handle.clone(),
                                                app_handle.clone(),
                                                Some(cfg.port),
                                                Some(cfg.desensitize),
                                            );
                                        }
                                        update_tray_status(&handle, &status_item, &toggle_item);
                                    }
                                },
                            );
                        }
                        "restart_core" => {
                            let app_handle = app_handle.clone();
                            let status_item = status_item_menu.clone();
                            let toggle_item = toggle_item_menu.clone();
                            spawn_tray_proxy_action(
                                "tray-restart-core",
                                tray_action_lock.clone(),
                                move || {
                                    if let Some(handle) = app_handle.try_state::<ProxyHandle>() {
                                        // 每次触发时从磁盘现读 settings.json，确保托盘与 UI 最新设置一致（不用启动时缓存）
                                        let cfg = load_app_config();
                                        let stop_handle = handle.clone();
                                        let stop_app = app_handle.clone();
                                        let start_handle = handle.clone();
                                        let start_app = app_handle.clone();
                                        if let Err(err) = run_tray_restart_sequence(
                                            || commands::proxy_stop(stop_handle, stop_app, None),
                                            || std::thread::sleep(std::time::Duration::from_millis(350)),
                                            || {
                                                commands::proxy_start(
                                                    start_handle,
                                                    start_app,
                                                    Some(cfg.port),
                                                    Some(cfg.desensitize),
                                                )
                                            },
                                        ) {
                                            eprintln!("[tray-restart-core] restart aborted: {err}");
                                        }
                                        update_tray_status(&handle, &status_item, &toggle_item);
                                    }
                                },
                            );
                        }
                        "quit" => {
                            // ⚠️ 退出路径全程非阻塞（on_menu_event 在主线程执行，
                            // 任何同步等待都表现为「窗口卡住几秒才消失」）：只对
                            // **本进程持有的**内核发 taskkill 后立即返回，不走带孤儿
                            // 探测的完整 proxy_stop（句柄为空时它会起 PowerShell 查
                            // 端口，本机实测 1.7s/次，端口有孤儿时更久）。
                            if let Some(handle) = proxy_opt {
                                commands::stop_for_exit(&handle);
                            }
                            app_handle.exit(0);
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(move |tray, event| {
                    let app_handle = tray.app_handle();
                    // 每次触发托盘事件时刷新状态项
                    if let Some(handle) = app_handle.try_state::<ProxyHandle>() {
                        update_tray_status(&handle, &status_item_click, &toggle_item_click);
                    }

                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        // 可见 → 销毁（destroy 绕过 CloseRequested，不会触发 close_action=Quit 的退出语义，
                        // 也不会受 close_action 配置影响）；不可见/已销毁 → 显示或重建。
                        let visible = app_handle
                            .get_webview_window("main")
                            .and_then(|w| w.is_visible().ok())
                            .unwrap_or(false);
                        if visible {
                            flush_window_size_now(app_handle);
                            if let Some(window) = app_handle.get_webview_window("main") {
                                let _ = window.destroy();
                            }
                        } else {
                            show_or_recreate_main_window(app_handle);
                        }
                    }
                })
                .build(app)?;

            // 窗口在 setup 前已按 tauri.conf.json 创建，此处恢复上次记忆的逻辑尺寸
            // （≥ 400×300 才生效；读取失败/无记录时保持配置默认值，静默跳过）
            if let Some(window) = app.get_webview_window("main") {
                if let Some((w, h)) = load_window_size() {
                    let _ = window.set_size(tauri::LogicalSize::new(w, h));
                }
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            // —— 主窗口尺寸记忆：逻辑尺寸 = 物理尺寸 ÷ 缩放系数，500ms 去抖后写 window.json ——
            if window.label() == "main" {
                let (phys, scale) = match event {
                    WindowEvent::Resized(size) => (
                        (size.width as f64, size.height as f64),
                        window.scale_factor().unwrap_or(1.0),
                    ),
                    // DPI 变化（跨显示器拖动）时用新物理尺寸 + 新缩放系数换算
                    WindowEvent::ScaleFactorChanged {
                        scale_factor,
                        new_inner_size,
                        ..
                    } => (
                        (
                            new_inner_size.width as f64,
                            new_inner_size.height as f64,
                        ),
                        *scale_factor,
                    ),
                    _ => ((0.0, 0.0), 0.0),
                };
                if scale > 0.0 && phys.0 > 0.0 && phys.1 > 0.0 {
                    track_window_resize(window.app_handle(), phys.0 / scale, phys.1 / scale);
                }
            }

            if let WindowEvent::CloseRequested { .. } = event {
                let app = window.app_handle();
                // 关闭前同步落盘最新逻辑尺寸：去抖 worker 可能还没到 500ms 静默期，
                // 窗口销毁后记忆尺寸会永久丢失（Review Focus #4）
                flush_window_size_now(app);

                let config = if let Some(st) = app.try_state::<AppConfigState>() {
                    st.0.lock().map(|c| c.clone()).unwrap_or_default()
                } else {
                    AppConfig::default()
                };

                match config.close_action {
                    CloseAction::HideToTray => {
                        // 放行关闭：窗口与 WebView2 进程被销毁，后台内存/显存全部释放；
                        // Rust 主进程、托盘与内核由 run 回调里的 ExitRequested.prevent_exit 保活。
                    }
                    CloseAction::Quit => {
                        // 关闭窗口即退出：同样不能阻塞主线程，理由见托盘 "quit" 分支
                        if let Some(handle) = app.try_state::<ProxyHandle>() {
                            commands::stop_for_exit(&handle);
                        }
                        // 标记退出意图：run 回调里不得 prevent_exit，否则「关窗即退出」失效
                        if let Some(intent) = app.try_state::<ExitIntent>() {
                            intent.mark_quit();
                        }
                        // 允许正常关闭与退出
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_app_settings,
            save_app_settings,
            claim_initial_startup,
            // 登录与授权
            commands::auth_begin,
            commands::auth_poll,
            // 多账号管理
            commands::accounts_list,
            commands::accounts_switch,
            commands::accounts_delete,
            commands::accounts_refresh_token,
            // 配额与积分
            commands::usage_query,
            // 模型全量获取与配置
            commands::models_fetch_all,
            commands::model_save_config,
            // Agent 状态检测与手动接入引导
            commands::agent_detect,
            commands::hermes_endpoint_guide,
            commands::zcode_guide,
            commands::zcode_remove,
            // 反代控制与测试
            commands::proxy_start,
            commands::proxy_get_logs,
            commands::proxy_clear_logs,
            commands::proxy_stop,
            commands::proxy_restart,
            commands::proxy_health,
            commands::proxy_rate_limit,
            commands::proxy_checkin_claim,
            commands::proxy_checkin_status,
            commands::proxy_test_chat,
            // 日志目录打开（前端 invoke）
            commands::open_logs_dir,
            // 用量统计聚合与版本更新检查（前端 invoke）
            commands::usage_summary,
            commands::usage_events,
            commands::snapshots_list,
            commands::snapshots_clear,
            commands::snapshot_replay,
            commands::lan_ipv4,
            commands::check_app_update,
            commands::apply_app_update,
            commands::app_update_state,
            commands::app_update_resume
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
                let quit_requested = app
                    .try_state::<ExitIntent>()
                    .map(|i| i.is_quit())
                    .unwrap_or(false);
                if should_prevent_exit(code, quit_requested) {
                    // 最后一个窗口被销毁（HideToTray）触发的自然退出请求：拦截它，
                    // 让 Rust 主进程 + 托盘 + 内核继续存活；托盘可重建窗口。
                    // ⚠️ prevent_exit 必须在回调同步路径上调用（异步调用会 panic）。
                    api.prevent_exit();
                }
            }
        });
}

#[cfg(test)]
mod window_lifecycle_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn initial_startup_gate_returns_true_only_once() {
        let gate = InitialStartupGate::new();
        assert!(gate.claim(), "进程内首次开窗必须返回 true");
        assert!(!gate.claim(), "第二次（托盘重开）必须返回 false");
        assert!(!gate.claim(), "后续所有开窗都必须返回 false");
    }

    #[test]
    fn initial_startup_gate_is_atomic_across_threads() {
        let gate = Arc::new(InitialStartupGate::new());
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let g = gate.clone();
                std::thread::spawn(move || g.claim())
            })
            .collect();
        let winners = handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .filter(|v| *v)
            .count();
        assert_eq!(winners, 1, "并发开窗也只允许一个线程拿到首次启动权");
    }

    #[test]
    fn recreate_decision_matches_window_existence() {
        assert!(should_recreate_main_window(false), "窗口不存在时必须重建");
        assert!(
            !should_recreate_main_window(true),
            "窗口已存在时必须复用，不得重复创建"
        );
    }

    #[test]
    fn flush_window_size_writes_latest_logical_size() {
        let state = WindowSizeState::new(30);
        state.update(1024.0, 768.0);
        let calls = Arc::new(Mutex::new(Vec::<(f64, f64)>::new()));
        let sink = calls.clone();
        flush_window_size_with_sink(&state, move |w, h| {
            sink.lock().unwrap().push((w, h));
        });
        assert_eq!(calls.lock().unwrap().as_slice(), &[(1024.0, 768.0)]);
    }

    #[test]
    fn flush_window_size_skips_uninitialized_state() {
        let state = WindowSizeState::new(30);
        let calls = Arc::new(Mutex::new(Vec::<(f64, f64)>::new()));
        let sink = calls.clone();
        flush_window_size_with_sink(&state, move |w, h| {
            sink.lock().unwrap().push((w, h));
        });
        assert!(
            calls.lock().unwrap().is_empty(),
            "从未记录过尺寸时不得写盘（避免用 0×0 覆盖记忆尺寸）"
        );
    }

    #[test]
    fn exit_gate_prevents_only_window_driven_exit() {
        // 最后一个窗口被销毁（HideToTray）触发的自然退出请求：必须拦截，保活托盘与内核
        assert!(
            should_prevent_exit(None, false),
            "窗口关闭触发的 ExitRequested(code=None) 必须 prevent_exit"
        );
        // close_action=Quit 的关窗路径：必须放行，否则「关闭窗口即退出」失效
        assert!(
            !should_prevent_exit(None, true),
            "Quit 关窗路径必须放行退出"
        );
        // 托盘「退出」与更新器 app.exit(0)：带显式退出码，必须放行
        assert!(
            !should_prevent_exit(Some(0), false),
            "显式 app.exit(0) 必须放行（更新交接链路依赖它）"
        );
        assert!(
            !should_prevent_exit(Some(0), true),
            "显式退出码优先于关窗标记"
        );
    }
}

#[cfg(test)]
mod window_resize_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn test_resize_worker_single_debounce() {
        let (tx, rx) = sync_channel::<()>(16);
        let latest = Arc::new(Mutex::new((0.0, 0.0)));
        let latest_clone = latest.clone();
        let sink_calls = Arc::new(Mutex::new(Vec::<(f64, f64)>::new()));
        let sink_calls_clone = sink_calls.clone();

        let handle = std::thread::spawn(move || {
            run_resize_worker_with_sink(
                rx,
                latest_clone,
                std::time::Duration::from_millis(50),
                move |w, h| {
                    sink_calls_clone.lock().unwrap().push((w, h));
                },
            );
        });

        *latest.lock().unwrap() = (800.0, 600.0);
        tx.send(()).unwrap();
        // 睡眠大于 50ms 静默窗口，触发落盘
        std::thread::sleep(std::time::Duration::from_millis(80));

        drop(tx);
        handle.join().unwrap();

        let calls = sink_calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "单次 resize 在静默后应恰好触发一次落盘");
        assert_eq!(calls[0], (800.0, 600.0));
    }

    #[test]
    fn test_resize_worker_continuous_rapid_resizes() {
        let (tx, rx) = sync_channel::<()>(64);
        let latest = Arc::new(Mutex::new((0.0, 0.0)));
        let latest_clone = latest.clone();
        let sink_calls = Arc::new(Mutex::new(Vec::<(f64, f64)>::new()));
        let sink_calls_clone = sink_calls.clone();

        let handle = std::thread::spawn(move || {
            run_resize_worker_with_sink(
                rx,
                latest_clone,
                std::time::Duration::from_millis(50),
                move |w, h| {
                    sink_calls_clone.lock().unwrap().push((w, h));
                },
            );
        });

        // 模拟连续快速拖拽：发送 30 次，每次间隔 5ms（均远小于 50ms debounce 窗口）
        for i in 1..=30 {
            *latest.lock().unwrap() = (100.0 + i as f64, 200.0 + i as f64);
            let _ = tx.try_send(());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // 停止拖动，等待 80ms 触发静默期落盘
        std::thread::sleep(std::time::Duration::from_millis(80));

        drop(tx);
        handle.join().unwrap();

        let calls = sink_calls.lock().unwrap();
        // 连续快速拖拽期间不应触发中间写入，最终落盘应恰好 1 次且等于最后一次尺寸
        assert_eq!(calls.len(), 1, "高频连续拖拽在静默期结束前不应多次落盘");
        assert_eq!(calls[0], (130.0, 230.0), "落盘尺寸必须为拖拽序列的最终尺寸");
    }

    #[test]
    fn test_resize_worker_channel_overflow_latest_source_of_truth() {
        // 关键压力测试：故意使用极小容量信道（capacity = 1），高频发送 100 次事件
        // 大量通知信号会被 try_send 丢弃，但 Worker 在静默期满后必须严格从 latest 读取最终尺寸
        let (tx, rx) = sync_channel::<()>(1);
        let latest = Arc::new(Mutex::new((0.0, 0.0)));
        let latest_clone = latest.clone();
        let sink_calls = Arc::new(Mutex::new(Vec::<(f64, f64)>::new()));
        let sink_calls_clone = sink_calls.clone();

        let handle = std::thread::spawn(move || {
            run_resize_worker_with_sink(
                rx,
                latest_clone,
                std::time::Duration::from_millis(50),
                move |w, h| {
                    sink_calls_clone.lock().unwrap().push((w, h));
                },
            );
        });

        // 连续密集更新 100 次，最后一次尺寸为 (999.0, 888.0)
        let mut dropped_signals = 0;
        for i in 1..=100 {
            *latest.lock().unwrap() = (100.0 + i as f64, 200.0 + i as f64);
            if tx.try_send(()).is_err() {
                dropped_signals += 1;
            }
        }
        // 确保确有信号因队列满被丢弃，构成压力测试场景
        assert!(dropped_signals > 0, "capacity=1 下应有事件通知被丢弃");

        // 最后一次显式更新最终尺寸
        *latest.lock().unwrap() = (999.0, 888.0);
        let _ = tx.try_send(());

        // 停止操作，等待 80ms 超越 50ms 静默窗口期
        std::thread::sleep(std::time::Duration::from_millis(80));

        drop(tx);
        handle.join().unwrap();

        let calls = sink_calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "静默期结束后必须恰好触发 1 次最终落盘");
        assert_eq!(
            calls[0],
            (999.0, 888.0),
            "无论通知队列丢弃多少次信号，最终落盘必须严格等于 latest 的最后一次尺寸"
        );
    }

    #[test]
    fn test_window_size_state_api() {
        let state = WindowSizeState::new(30);
        state.update(1024.0, 768.0);
        assert_eq!(state.get_latest(), (1024.0, 768.0));
    }

    #[test]
    fn test_window_size_serialized_worker_and_concurrent_file_writes() {
        // 1. 验证 Worker 持有 save_lock 时读取 latest 严格串行化，不发生乱序回写
        let (tx, rx) = sync_channel::<()>(16);
        let latest = Arc::new(Mutex::new((800.0, 600.0)));
        let save_lock = Arc::new(Mutex::new(()));
        let writes = Arc::new(Mutex::new(Vec::<(f64, f64)>::new()));

        let l_worker = latest.clone();
        let lock_worker = save_lock.clone();
        let w_worker = writes.clone();
        let worker = std::thread::spawn(move || {
            run_resize_worker_serialized_with_sink(
                rx,
                l_worker,
                lock_worker,
                std::time::Duration::from_millis(30),
                move |w, h| {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                    w_worker.lock().unwrap().push((w, h));
                },
            );
        });

        tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(40));
        // 模拟关窗路径在 worker 写盘窗口期内更新为新尺寸并用同一把 save_lock flush
        *latest.lock().unwrap() = (1280.0, 820.0);
        let w_flush = writes.clone();
        flush_latest_locked_with_sink(&latest, &save_lock, move |w, h| {
            w_flush.lock().unwrap().push((w, h));
        });

        drop(tx);
        worker.join().unwrap();
        let recorded = writes.lock().unwrap();
        assert_eq!(
            *recorded.last().unwrap(),
            (1280.0, 820.0),
            "最终落盘必须稳定收敛为最新尺寸，绝不被旧快照覆盖"
        );

        // 2. 验证 write_window_size_to_path_serialized 多线程写同一路径不丢盘、不损坏 JSON
        let tmp_dir = std::env::temp_dir().join(format!(
            "wb2a_winsize_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let target = tmp_dir.join("window.json");

        let mut threads = Vec::new();
        for i in 0..8 {
            let p = target.clone();
            threads.push(std::thread::spawn(move || {
                for j in 0..10 {
                    write_window_size_to_path_serialized(
                        &p,
                        800.0 + (i * 10 + j) as f64,
                        600.0 + j as f64,
                    );
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        let raw = std::fs::read_to_string(&target).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(parsed.get("width").and_then(|v| v.as_f64()).unwrap() >= 800.0);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_spawn_tray_proxy_action_is_nonblocking_and_serialized() {
        let lock = Arc::new(Mutex::new(()));
        let order = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (started1_tx, started1_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let t0 = std::time::Instant::now();
        let o1 = order.clone();
        spawn_tray_proxy_action("test-tray-1", lock.clone(), move || {
            let _ = started1_tx.send(());
            std::thread::sleep(std::time::Duration::from_millis(80));
            o1.lock().unwrap().push(1);
        });
        let elapsed_dispatch = t0.elapsed();
        assert!(
            elapsed_dispatch < std::time::Duration::from_millis(40),
            "托盘事件派发必须立即返回，不得阻塞主线程（实际耗时 {:?}）",
            elapsed_dispatch
        );
        // 等任务 1 确实拿到锁进入临界区后再派发任务 2，消除线程调度顺序竞态
        started1_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();

        let o2 = order.clone();
        spawn_tray_proxy_action("test-tray-2", lock, move || {
            o2.lock().unwrap().push(2);
            let _ = done_tx.send(());
        });

        done_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        assert_eq!(*order.lock().unwrap(), vec![1, 2]);
    }

    #[test]
    fn test_save_app_settings_failure_retains_memory() {
        let initial_cfg = AppConfig {
            port: 8787,
            ..AppConfig::default()
        };
        let lock = Mutex::new(initial_cfg);

        let new_cfg = AppConfig {
            port: 9999,
            ..AppConfig::default()
        };

        // 模拟磁盘写入失败
        let res = save_app_settings_with_writer(new_cfg, &lock, |_| Err("模拟磁盘不可写".into()));
        assert!(res.is_err());
        assert_eq!(res.unwrap_err(), "模拟磁盘不可写");

        // 核心断言：写盘失败时内存绝对不被污染，严格保持原配置
        let current = lock.lock().unwrap();
        assert_eq!(current.port, 8787);
    }

    #[test]
    fn test_save_app_settings_success_updates_memory() {
        let initial_cfg = AppConfig {
            port: 8787,
            ..AppConfig::default()
        };
        let lock = Mutex::new(initial_cfg);

        let new_cfg = AppConfig {
            port: 9090,
            ..AppConfig::default()
        };

        let written = Arc::new(Mutex::new(Vec::<u16>::new()));
        let written_clone = written.clone();
        let res = save_app_settings_with_writer(new_cfg.clone(), &lock, |c| {
            written_clone.lock().unwrap().push(c.port);
            Ok(())
        });

        assert!(res.is_ok());
        assert_eq!(res.unwrap(), "设置已成功保存");
        assert_eq!(*written.lock().unwrap(), vec![9090]);

        // 内存成功更新为新配置
        let current = lock.lock().unwrap();
        assert_eq!(current.port, 9090);
    }

    #[test]
    fn test_save_app_settings_concurrent_serialization() {
        let initial_cfg = AppConfig {
            port: 8787,
            ..AppConfig::default()
        };
        let lock = Arc::new(Mutex::new(initial_cfg));
        let disk_log = Arc::new(Mutex::new(Vec::<u16>::new()));

        let mut handles = Vec::new();
        for port in [9001, 9002, 9003, 9004] {
            let lock_clone = lock.clone();
            let disk_log_clone = disk_log.clone();
            handles.push(std::thread::spawn(move || {
                let cfg = AppConfig {
                    port,
                    ..AppConfig::default()
                };
                let _ = save_app_settings_with_writer(cfg, &lock_clone, |c| {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    disk_log_clone.lock().unwrap().push(c.port);
                    Ok(())
                });
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let disk = disk_log.lock().unwrap();
        assert_eq!(disk.len(), 4);
        let final_disk_port = *disk.last().unwrap();

        // 核心并发断言：持锁串行化后，内存最终值必须严格等于最后一次写入磁盘的值，绝不产生分叉
        let memory_port = lock.lock().unwrap().port;
        assert_eq!(
            memory_port, final_disk_port,
            "并发写盘后内存必须与磁盘最后落盘记录严格一致"
        );
    }

    #[test]
    fn tray_restart_aborts_before_start_if_stop_fails() {
        let mut slept = false;
        let mut started = false;
        let res = run_tray_restart_sequence(
            || Err("stop failed".to_string()),
            || slept = true,
            || {
                started = true;
                Ok("started(port 8787)".to_string())
            },
        );
        assert!(res.is_err());
        assert!(!slept, "proxy_stop 失败时不应继续休眠并执行后续启动");
        assert!(!started, "proxy_stop 失败时绝不能继续调用 proxy_start");
    }

    #[test]
    fn tray_restart_runs_stop_sleep_start_when_stop_succeeds() {
        let order = std::cell::RefCell::new(Vec::new());
        let res = run_tray_restart_sequence(
            || {
                order.borrow_mut().push("stop");
                Ok("stopped".to_string())
            },
            || order.borrow_mut().push("sleep"),
            || {
                order.borrow_mut().push("start");
                Ok("started(port 8787)".to_string())
            },
        );
        assert_eq!(res.unwrap(), "started(port 8787)");
        assert_eq!(*order.borrow(), vec!["stop", "sleep", "start"]);
    }

    #[test]
    fn app_config_legacy_json_ignores_removed_kernel_engine_field() {
        let legacy = r#"{"close_action":"hide_to_tray","auto_start_proxy":false,"show_debug_console":false}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.port, 8787);

        let py = r#"{"close_action":"hide_to_tray","auto_start_proxy":false,"show_debug_console":false,"kernel_engine":"python"}"#;
        let py_cfg: AppConfig = serde_json::from_str(py).unwrap();
        assert_eq!(py_cfg.close_action, CloseAction::HideToTray);
        assert_eq!(py_cfg.port, 8787);
    }
}

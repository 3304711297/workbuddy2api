// Tauri v2 主进程：生命周期、多账号管理、系统托盘与关闭策略控制
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Child;
use std::sync::Mutex;
use tauri::{
    Emitter, Manager, State, WindowEvent,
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
    /// 客户端启动后自动执行一次全账号一键签到（默认关闭，需用户在设置页显式开启）
    #[serde(default = "default_auto_checkin_on_start")]
    pub auto_checkin_on_start: bool,
    /// 登录 Windows 后自动启动本程序（写入当前用户 Run 启动项，默认关闭）
    #[serde(default)]
    pub start_on_boot: bool,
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
    /// 是否向国际版（workbuddy.ai）账号发送本机 Turing SDK 的 X-Device-Token（默认关闭，防国内变体错配与跨号关联）
    #[serde(default)]
    pub device_token_intl: bool,
    /// 低频会话保活心跳（POST /v2/plugin/auth/sessions/heartbeat，默认关闭，即时生效）
    #[serde(default)]
    pub session_heartbeat: bool,
    /// 为受 DeepSeek-V4.1-Flash-1214 短 system 乱码影响的模型自动补长 system（默认关闭，即时生效）
    #[serde(default)]
    pub deepseek_pad_system: bool,
    /// 按区域持久化严格锁定账号（键为 "cn" / "global"，值为 UID；启用后绝不换号）
    #[serde(default)]
    pub pinned_accounts: std::collections::BTreeMap<String, String>,
    /// 每日 Token 总量护栏（0 = 不限制；即时生效）
    #[serde(default)]
    pub daily_token_limit: u64,
    /// 保留积分护栏（0 = 不限制；即时生效）
    #[serde(default)]
    pub reserve_credits: u64,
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

fn default_auto_checkin_on_start() -> bool {
    false
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            close_action: CloseAction::HideToTray,
            auto_start_proxy: false,
            auto_checkin_on_start: default_auto_checkin_on_start(),
            start_on_boot: false,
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
            device_token_intl: false,
            session_heartbeat: false,
            deepseek_pad_system: false,
            pinned_accounts: std::collections::BTreeMap::new(),
            daily_token_limit: 0,
            reserve_credits: 0,
        }
    }
}

pub struct AppConfigState(pub Mutex<AppConfig>);
mod tray;
mod window_state;

pub use self::window_state::{show_or_recreate_main_window, ExitIntent, WindowSizeState};
use self::tray::setup_system_tray;
use self::window_state::{
    flush_window_size_now, load_window_size, should_prevent_exit, track_window_resize,
};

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

#[cfg(test)]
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

pub(crate) fn save_app_settings_with_sync<F, S>(
    settings: AppConfig,
    state_lock: &std::sync::Mutex<AppConfig>,
    writer: F,
    sync_autostart: S,
) -> Result<String, String>
where
    F: FnOnce(&AppConfig) -> Result<(), String>,
    S: Fn(bool) -> Result<(), String>,
{
    // 持锁串行化：仅在 start_on_boot 实际变化时同步系统启动项；
    // 若写盘失败则尽力回滚注册表，确保配置、内存与系统启动项一致，且无关设置不被注册表阻塞。
    let mut guard = state_lock.lock().map_err(|e| e.to_string())?;
    let prev_boot = guard.start_on_boot;
    let boot_changed = prev_boot != settings.start_on_boot;
    if boot_changed {
        sync_autostart(settings.start_on_boot)?;
    }
    if let Err(err) = writer(&settings) {
        if boot_changed {
            let _ = sync_autostart(prev_boot);
        }
        return Err(err);
    }
    *guard = settings;
    Ok("设置已成功保存".into())
}

#[tauri::command]
fn save_app_settings(
    settings: AppConfig,
    state: State<'_, AppConfigState>,
) -> Result<String, String> {
    save_app_settings_with_sync(
        settings,
        &state.0,
        save_app_config,
        commands::apply_start_on_boot,
    )
}

pub fn run_app() {
    let initial_config = load_app_config();
    let launched_from_autostart = std::env::args().any(|a| a == commands::AUTOSTART_ARG);
    let initial_start_on_boot = initial_config.start_on_boot;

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
        .setup(move |app| {
            setup_system_tray(app)?;

            // 仅当配置已开启自启时后台校正路径（防止移动 exe 后陈旧），并在锁下复读当前值避免覆盖用户刚切换的状态。
            if initial_start_on_boot {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    let should_sync = handle
                        .try_state::<AppConfigState>()
                        .and_then(|st| st.0.lock().ok().map(|c| c.start_on_boot))
                        .unwrap_or(false);
                    if !should_sync {
                        return;
                    }
                    if let Err(err) = commands::apply_start_on_boot(true) {
                        let _ = handle.emit("autostart-sync-error", err);
                    }
                });
            }

            // 窗口在 setup 前已按 tauri.conf.json 创建，此处恢复上次记忆的逻辑尺寸
            // （≥ 400×300 才生效；读取失败/无记录时保持配置默认值，静默跳过）
            if let Some(window) = app.get_webview_window("main") {
                if let Some((w, h)) = load_window_size() {
                    let _ = window.set_size(tauri::LogicalSize::new(w, h));
                }
                // 开机自启拉起时静默藏到托盘（保留 WebView 以驱动 app.boot 的 auto_start_proxy）
                if launched_from_autostart {
                    let _ = window.hide();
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
            commands::auth_retry_persist,
            // 多账号管理
            commands::accounts_list,
            commands::accounts_switch,
            commands::accounts_delete,
            commands::accounts_refresh_token,
            commands::accounts_import_desktop,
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
            commands::proxy_kernel_identity,
            commands::proxy_rate_limit,
            commands::proxy_checkin_claim,
            commands::proxy_checkin_claim_all,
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
mod settings_tests {
    use super::*;
    use std::sync::Arc;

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
    fn app_config_legacy_json_ignores_removed_kernel_engine_field() {
        let legacy = r#"{"close_action":"hide_to_tray","auto_start_proxy":false,"show_debug_console":false}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.port, 8787);

        let py = r#"{"close_action":"hide_to_tray","auto_start_proxy":false,"show_debug_console":false,"kernel_engine":"python"}"#;
        let py_cfg: AppConfig = serde_json::from_str(py).unwrap();
        assert_eq!(py_cfg.close_action, CloseAction::HideToTray);
        assert_eq!(py_cfg.port, 8787);
    }

    #[test]
    fn save_app_settings_skips_unchanged_autostart_and_rolls_back_on_write_error() {
        use std::sync::{Arc, Mutex as StdMutex};
        let lock = StdMutex::new(AppConfig::default());
        let calls: Arc<StdMutex<Vec<bool>>> = Arc::new(StdMutex::new(Vec::new()));

        // 修改无关字段时不得调用注册表同步
        let calls_c = Arc::clone(&calls);
        let unchanged = AppConfig {
            port: 9000,
            ..AppConfig::default()
        };
        save_app_settings_with_sync(unchanged, &lock, |_| Ok(()), |v| {
            calls_c.lock().unwrap().push(v);
            Ok(())
        })
        .unwrap();
        assert!(calls.lock().unwrap().is_empty());

        // 切换 start_on_boot 后写盘失败必须回滚注册表且不篡改内存状态
        let calls_c = Arc::clone(&calls);
        let next = AppConfig {
            start_on_boot: true,
            port: 9001,
            ..AppConfig::default()
        };
        let err = save_app_settings_with_sync(
            next,
            &lock,
            |_| Err("disk full".into()),
            |v| {
                calls_c.lock().unwrap().push(v);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.contains("disk full"));
        assert_eq!(*calls.lock().unwrap(), vec![true, false]);
        assert!(!lock.lock().unwrap().start_on_boot);
        assert_eq!(lock.lock().unwrap().port, 9000);
    }
}

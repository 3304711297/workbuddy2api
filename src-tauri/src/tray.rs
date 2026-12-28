//! 系统托盘菜单状态同步、后台防重入控制动作与左键显隐窗口事件处理

use std::sync::Mutex;
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager,
};

use crate::window_state::{flush_window_size_now, show_or_recreate_main_window};
use crate::{commands, load_app_config, ProxyHandle};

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

pub(crate) fn run_tray_restart_sequence<FStop, FSleep, FStart>(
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
pub(crate) fn setup_system_tray(app: &tauri::App) -> tauri::Result<()> {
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
                                        let _ = tauri::async_runtime::block_on(
                                            commands::proxy_start(
                                                handle.clone(),
                                                app_handle.clone(),
                                                Some(cfg.port),
                                                Some(cfg.desensitize),
                                            ),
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
                                            tauri::async_runtime::block_on(
                                                commands::proxy_start(
                                                    start_handle,
                                                    start_app,
                                                    Some(cfg.port),
                                                    Some(cfg.desensitize),
                                                ),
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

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
}

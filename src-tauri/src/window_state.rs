//! 主窗口逻辑尺寸持久化（500ms 去抖序列化写盘）与托盘最小化/退出意图门控

use std::path::PathBuf;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Mutex;
use tauri::Manager;

use crate::commands;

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
pub(crate) fn load_window_size() -> Option<(f64, f64)> {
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
pub(crate) fn track_window_resize(app: &tauri::AppHandle, logical_w: f64, logical_h: f64) {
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

pub(crate) fn flush_window_size_now(app: &tauri::AppHandle) {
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
pub(crate) fn should_prevent_exit(code: Option<i32>, quit_requested: bool) -> bool {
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

#[cfg(test)]
mod window_lifecycle_tests {
    use super::*;
    use crate::InitialStartupGate;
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
}

//! WorkBuddy2API Safe Rust reverse proxy sidecar entrypoint (`workbuddy2api-core`).

#![forbid(unsafe_code)]

use clap::Parser;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;
use wb2a_kernel::auth::{find_auth_file, BackgroundTokenRefresher, CredentialManager};
use wb2a_kernel::media::DEFAULT_MAX_IMAGE_BYTES;
use wb2a_kernel::middleware::is_loopback_host;
use wb2a_kernel::models::ModelRegistry;
use wb2a_kernel::pacer::RequestPacer;
use wb2a_kernel::rotator::{AccountRotator, RateLimitStore};
use wb2a_kernel::server::{build_app_router, AppState, KernelConfig};
use wb2a_kernel::storage::{KernelPaths, LogLevel, StorageService};
use wb2a_kernel::turing::TuringTokenProvider;
use wb2a_kernel::upstream_prep::{build_streaming_http_client, KernelUpstreamConfig};
#[cfg(target_os = "windows")]
use wb2a_types::fs_util::local_appdata;
#[cfg(not(target_os = "windows"))]
use wb2a_types::fs_util::user_home;
use wb2a_types::fs_util::{env_compat_sidecar, env_nonempty, local_app_dir};

#[derive(Parser, Debug)]
#[command(
    name = "workbuddy2api-core",
    about = "WorkBuddy2API — CodeBuddy/WorkBuddy OpenAI + Anthropic + Responses sidecar kernel"
)]
struct Cli {
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 8787)]
    port: u16,
    #[arg(long)]
    api_key: Option<String>,
    #[arg(long, default_value_t = false)]
    unsafe_expose: bool,
    #[arg(long, value_name = "PATH")]
    log: Option<PathBuf>,
    #[arg(long, value_parser = ["info", "debug", "trace"])]
    log_level: Option<String>,
    #[arg(long, default_value_t = false)]
    log_payloads: bool,
    #[arg(long, value_name = "PATH")]
    usage_log: Option<PathBuf>,
    #[arg(long, value_name = "PATH")]
    snapshots_log: Option<PathBuf>,
    #[arg(long, overrides_with = "no_snapshots")]
    snapshots: bool,
    #[arg(long, default_value_t = false)]
    no_snapshots: bool,
    #[arg(long, value_name = "N")]
    snapshots_keep: Option<usize>,
    #[arg(long, default_value_t = false)]
    desensitize: bool,
    /// Enable reading Windows host desktop credentials under `/mnt/c/Users/<current_unix_user>` in WSL.
    #[arg(long, default_value_t = false)]
    wsl: bool,
    /// In WSL, scan all non-system `/mnt/c/Users/*` profiles instead of only the current Linux username (use when Windows username differs from Linux username).
    #[arg(long, default_value_t = false)]
    scan_all_users: bool,
    #[arg(long, overrides_with = "no_repair_stream_tools")]
    repair_stream_tools: bool,
    #[arg(long, default_value_t = false)]
    no_repair_stream_tools: bool,
    #[arg(long, value_parser = ["off", "failover", "roundrobin"])]
    rotate_mode: Option<String>,
    #[arg(long)]
    rotate_count: Option<usize>,
    #[arg(long, value_parser = ["all", "available"])]
    model_list_mode: Option<String>,
    #[arg(long, overrides_with = "no_optimize_context")]
    optimize_context: bool,
    #[arg(long, default_value_t = false)]
    no_optimize_context: bool,
    #[arg(long, default_value_t = false)]
    skip_check: bool,
    /// Optional upstream HTTP base override for A/B parity testing and local mocks.
    #[arg(long, hide = true)]
    upstream_base: Option<String>,
}

fn env_bool_true(suffix: &str, default: bool) -> bool {
    match env_compat_sidecar(suffix) {
        None => default,
        Some(v) => matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"),
    }
}

fn env_bool_not_false(suffix: &str, default: bool) -> bool {
    match env_compat_sidecar(suffix) {
        None => default,
        Some(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"),
    }
}

fn env_f64(suffix: &str, default: f64) -> f64 {
    env_compat_sidecar(suffix)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(default)
}

fn env_usize(suffix: &str, default: usize) -> usize {
    env_compat_sidecar(suffix)
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(default)
}

#[allow(dead_code)]
fn is_wsl_env(
    proc_version_text: Option<&str>,
    wsl_distro: Option<&str>,
    wsl_interop: Option<&str>,
) -> bool {
    if wsl_distro.is_some_and(|s| !s.trim().is_empty())
        || wsl_interop.is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    proc_version_text.is_some_and(|text| {
        let lower = text.to_ascii_lowercase();
        lower.contains("microsoft") || lower.contains("wsl")
    })
}

#[allow(dead_code)]
fn is_wsl() -> bool {
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
    #[cfg(target_os = "linux")]
    {
        let proc_ver = std::fs::read_to_string("/proc/version").ok();
        let distro = env_nonempty("WSL_DISTRO_NAME");
        let interop = env_nonempty("WSL_INTEROP");
        is_wsl_env(proc_ver.as_deref(), distro.as_deref(), interop.as_deref())
    }
}

#[allow(dead_code)]
fn collect_wsl_win_local_appdata(
    users_root: &Path,
    current_user: Option<&str>,
    scan_all_users: bool,
) -> Vec<PathBuf> {
    let mut results = Vec::new();
    if !users_root.is_dir() {
        return results;
    }

    // 1. 优先尝试与当前用户名同名的 Windows 用户目录（默认安全策略）
    if let Some(user) = current_user.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = users_root.join(user).join("AppData").join("Local");
        if candidate.is_dir() {
            results.push(candidate);
        }
    }

    // 2. 遍历 /mnt/c/Users：仅在显式开启 --scan-all-users / SCAN_ALL_USERS 时执行
    if scan_all_users {
        const IGNORE: [&str; 5] = ["public", "default", "default user", "all users", "desktop.ini"];
        if let Ok(entries) = std::fs::read_dir(users_root) {
            for ent in entries.flatten() {
                let name = ent.file_name();
                let name_str = name.to_string_lossy();
                let lower = name_str.to_ascii_lowercase();
                if name_str.starts_with('.') || IGNORE.contains(&lower.as_str()) {
                    continue;
                }
                let local = ent.path().join("AppData").join("Local");
                if local.is_dir() && !results.contains(&local) {
                    results.push(local);
                }
            }
        }
    }

    results
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn current_unix_username() -> Option<String> {
    env_nonempty("USER")
        .or_else(|| env_nonempty("LOGNAME"))
        .or_else(|| {
            user_home()
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .filter(|s| !s.trim().is_empty())
}

fn resolve_auth_dirs(wsl_flag: bool, scan_all_users: bool) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(target_os = "macos")]
    {
        dirs.push(
            user_home()
                .join("Library")
                .join("Application Support")
                .join("CodeBuddyExtension")
                .join("Data")
                .join("Public")
                .join("auth"),
        );
    }
    #[cfg(target_os = "windows")]
    {
        dirs.push(
            local_appdata()
                .join("CodeBuddyExtension")
                .join("Data")
                .join("Public")
                .join("auth"),
        );
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let xdg = env_nonempty("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| user_home().join(".local").join("share"));
        dirs.push(
            xdg.join("CodeBuddyExtension")
                .join("Data")
                .join("Public")
                .join("auth"),
        );
        if wsl_flag || is_wsl() {
            let cur_user = current_unix_username();
            for win_local in collect_wsl_win_local_appdata(
                Path::new("/mnt/c/Users"),
                cur_user.as_deref(),
                scan_all_users,
            ) {
                let candidate = win_local
                    .join("CodeBuddyExtension")
                    .join("Data")
                    .join("Public")
                    .join("auth");
                if candidate.is_dir() && !dirs.contains(&candidate) {
                    dirs.push(candidate);
                }
            }
        }
    }
    let _ = (wsl_flag, scan_all_users);
    dirs
}

fn parse_log_level(raw: &str) -> LogLevel {
    match raw.trim().to_ascii_lowercase().as_str() {
        "debug" => LogLevel::Debug,
        "trace" => LogLevel::Trace,
        _ => LogLevel::Info,
    }
}

fn run_preflight(
    storage: &StorageService,
    cred: &CredentialManager,
    legacy: Option<&PathBuf>,
    wsl_single_user_only: bool,
) {
    eprintln!("==== 预检 ====");
    eprintln!("平台      : {}", std::env::consts::OS);
    eprintln!("内核      : workbuddy2api-core (Rust)");
    eprintln!(
        "登录文件  : {}",
        legacy
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(未找到 .info，将以 accounts.json 为真源)".to_owned())
    );
    match cred.peek_active_session() {
        Ok(sess) => {
            let nick = sess
                .pointer("/account/nickname")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let ent = sess
                .pointer("/account/enterpriseName")
                .and_then(Value::as_str)
                .unwrap_or("?");
            eprintln!("账号      : {nick} / {ent}");
        }
        Err(e) => {
            eprintln!("\n[警告] 未找到可用登录凭据。请在桌面端完成登录（CodeBuddy/WorkBuddy）。");
            eprintln!("[警告] 读取凭据失败：{e}");
            if wsl_single_user_only {
                eprintln!(
                    "[提示] WSL 默认仅扫描与当前 Linux 同名的 Windows 用户目录；若 Windows 与 Linux 用户名不一致，请显式加 --scan-all-users（或设置 WORKBUDDY2API_SCAN_ALL_USERS=1）。"
                );
            }
        }
    }
    let _ = storage;
    eprintln!("================");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            let _ = sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args = Cli::parse();
    let api_key = args
        .api_key
        .or_else(|| env_compat_sidecar("KEY"))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    if !is_loopback_host(&args.host) {
        if api_key.is_none() && !args.unsafe_expose {
            eprintln!(
                "\n[安全拒绝] 服务绑定至非回环地址 (http://{}:{}) 时，必须配置 --api-key（或环境变量 WORKBUDDY2API_KEY）进行访问鉴权。\n若在受信任的隔离网络环境中确实需要无鉴权暴露，请显式指定 --unsafe-expose 启动参数。\n",
                args.host, args.port
            );
            std::process::exit(1);
        } else if api_key.is_none() && args.unsafe_expose {
            eprintln!(
                "\n[安全警告] ⚠️ 服务已通过 --unsafe-expose 以无鉴权方式暴露至网络 (http://{}:{})！网络内任意客户端均可直接消耗您的账号额度。\n",
                args.host, args.port
            );
        }
    }

    let app_dir = local_app_dir();
    let legacy_dir = app_dir
        .parent()
        .map(|p| p.join("codebuddy2openai"))
        .unwrap_or_else(|| app_dir.join("codebuddy2openai"));
    let snapshots_enabled = if args.snapshots {
        true
    } else if args.no_snapshots {
        false
    } else {
        env_bool_true("SNAPSHOTS", true)
    };
    let snapshots_keep = args
        .snapshots_keep
        .unwrap_or_else(|| env_usize("SNAPSHOTS_KEEP", 200))
        .max(10);

    let log_level_str = args
        .log_level
        .or_else(|| env_compat_sidecar("LOG_LEVEL"))
        .unwrap_or_else(|| "info".to_owned());
    let log_payloads = args.log_payloads || env_bool_true("LOG_PAYLOADS", false);
    let scan_all_users = args.scan_all_users || env_bool_true("SCAN_ALL_USERS", false);

    let paths = KernelPaths {
        app_dir: app_dir.clone(),
        legacy_app_dir: legacy_dir.is_dir().then_some(legacy_dir),
        auth_dirs: resolve_auth_dirs(args.wsl, scan_all_users),
        usage_log: args
            .usage_log
            .or_else(|| env_compat_sidecar("USAGE_LOG").map(PathBuf::from)),
        snapshots_log: args
            .snapshots_log
            .or_else(|| env_compat_sidecar("SNAPSHOTS_LOG").map(PathBuf::from)),
        log_path: args
            .log
            .or_else(|| env_compat_sidecar("LOG").map(PathBuf::from)),
        log_level: parse_log_level(&log_level_str),
        log_payloads,
        snapshots_enabled,
        snapshots_keep,
    };

    let upstream_override = args
        .upstream_base
        .or_else(|| env_compat_sidecar("UPSTREAM_BASE"));
    let ua_override = env_compat_sidecar("USER_AGENT");

    let storage = Arc::new(StorageService::new(paths.clone()));
    let turing = Arc::new(TuringTokenProvider::new());
    let legacy_auth = find_auth_file(&paths);
    let mut cred_inst = CredentialManager::new(
        Arc::clone(&storage),
        turing,
        legacy_auth.clone(),
    );
    if let Some(ref up) = upstream_override {
        cred_inst = cred_inst.with_test_overrides(None, Some(up.clone()), ua_override.clone());
    } else if ua_override.is_some() {
        cred_inst = cred_inst.with_test_overrides(None, None, ua_override.clone());
    }
    let cred = Arc::new(cred_inst);

    let wsl_single_user_only = !scan_all_users && (args.wsl || is_wsl());
    if !args.skip_check {
        run_preflight(&storage, &cred, legacy_auth.as_ref(), wsl_single_user_only);
    }

    let max_body_mb = env_f64("MAX_BODY_MB", 16.0);
    let max_body_bytes = (max_body_mb * 1024.0 * 1024.0) as usize;
    let max_image_mb = env_f64("MAX_IMAGE_MB", 8.0);
    let max_image_bytes = if (max_image_mb - 8.0).abs() < f64::EPSILON {
        DEFAULT_MAX_IMAGE_BYTES
    } else {
        (max_image_mb * 1024.0 * 1024.0) as usize
    };
    let max_concurrency = env_usize("MAX_CONCURRENCY", 5).max(1);
    let min_interval_ms = env_compat_sidecar("MIN_INTERVAL_MS")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(50.0);
    let read_timeout_secs = env_f64("STREAM_READ_TIMEOUT", 300.0);

    let repair_stream_tools = if args.repair_stream_tools {
        true
    } else if args.no_repair_stream_tools {
        false
    } else {
        env_bool_true("REPAIR_STREAM_TOOLS", false)
    };
    let optimize_context = if args.optimize_context {
        true
    } else if args.no_optimize_context {
        false
    } else {
        env_bool_true("OPTIMIZE_CONTEXT", false)
    };
    let rotate_mode = args
        .rotate_mode
        .or_else(|| env_compat_sidecar("ROTATE_MODE"))
        .unwrap_or_else(|| "off".to_owned())
        .to_ascii_lowercase();
    let rotate_count = args
        .rotate_count
        .unwrap_or_else(|| env_usize("ROTATE_COUNT", 1))
        .max(1);
    let model_list_mode = args
        .model_list_mode
        .or_else(|| env_compat_sidecar("MODEL_LIST_MODE"))
        .unwrap_or_else(|| "all".to_owned())
        .to_ascii_lowercase();

    let strip_empty_delta = env_nonempty("WORKBUDDY_STRIP_EMPTY_DELTA")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or_else(|| env_bool_not_false("STRIP_EMPTY_DELTA", true));
    let coalesce_reasoning = env_nonempty("WORKBUDDY_COALESCE_REASONING")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or_else(|| env_bool_not_false("COALESCE_REASONING", true));
    let failover_jitter = env_bool_not_false("FAILOVER_JITTER", true);
    let allowed_origins_raw = env_compat_sidecar("ALLOWED_ORIGINS").unwrap_or_default();

    let kernel_cfg = KernelConfig {
        host: args.host.clone(),
        port: args.port,
        api_key: api_key.clone(),
        model_list_mode,
        max_body_mb,
        max_body_bytes,
        rotate_mode: rotate_mode.clone(),
        rotate_count,
        allowed_origins_raw,
        upstream_override: upstream_override.clone(),
        ua_override: ua_override.clone(),
        upstream: KernelUpstreamConfig {
            upstream_override: upstream_override.clone(),
            ua_override,
            max_image_bytes,
            desensitize: args.desensitize,
            strip_empty_delta,
            coalesce_reasoning,
            failover_jitter,
            repair_stream_tools,
            optimize_context,
            read_timeout_secs,
        },
    };

    let store = Arc::new(RateLimitStore::new());
    let rotator = Arc::new(AccountRotator::new(
        Some(Arc::clone(&cred)),
        Some(Arc::clone(&storage)),
        store,
        &rotate_mode,
        rotate_count,
    ));
    let mut models_reg = ModelRegistry::new(Arc::clone(&storage), Arc::clone(&cred));
    if let Some(ref up) = upstream_override {
        let ep = format!("{}/v2/enterprises/personal/models", up.trim_end_matches('/'));
        models_reg = models_reg.with_endpoint_overrides(ep.clone(), ep);
    }
    let models = Arc::new(models_reg);
    let pacer = Arc::new(RequestPacer::new(max_concurrency, min_interval_ms, true));
    let http = build_streaming_http_client(read_timeout_secs);

    let state = AppState::new(
        kernel_cfg,
        http,
        Arc::clone(&storage),
        Arc::clone(&cred),
        rotator,
        models,
        pacer,
    );
    let refresher = BackgroundTokenRefresher::start(
        Arc::clone(&cred),
        Duration::from_secs(120),
        300.0,
    );

    let bind_addr = format!("{}:{}", args.host, args.port);
    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("绑定监听地址 {bind_addr} 失败: {e}");
            std::process::exit(1);
        }
    };
    let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(args.port);

    eprintln!(
        "\n✅ 监听 http://{}:{actual_port}（Rust Sidecar，直连后端，原生 function calling）",
        args.host
    );
    eprintln!("   GET  /v1/models");
    eprintln!("   POST /v1/chat/completions   (原生 tools/tool_calls，支持流式)");
    eprintln!("   POST /v1/messages           (Anthropic Messages 协议，支持 Claude Code 等)");
    eprintln!("   POST /v1/responses          (OpenAI Responses API 协议，支持 Codex CLI)");
    eprintln!("   GET  /health");
    eprintln!("   GET  /api/usage_summary");
    eprintln!("   GET  /api/rate_limit");
    if api_key.is_some() {
        eprintln!("   鉴权已启用（API key 已设置）");
    }
    storage.write_log(LogLevel::Info, "==== converter 启动 (rust) ====");

    let router = build_app_router(state);
    if let Err(e) = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        eprintln!("HTTP 服务异常退出: {e}");
    }
    refresher.stop().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wsl_detection_requires_microsoft_or_wsl_signature_not_bare_proc_version() {
        assert!(!is_wsl_env(
            Some("Linux version 6.8.0-45-generic (buildd@lcy02-amd64-044)"),
            None,
            None,
        ));
        assert!(is_wsl_env(
            Some("Linux version 5.15.146.1-microsoft-standard-WSL2"),
            None,
            None,
        ));
        assert!(is_wsl_env(Some("custom WSL kernel"), None, None));
        assert!(is_wsl_env(None, Some("Ubuntu"), None));
        assert!(is_wsl_env(None, None, Some("/run/WSL/123_interop")));
        assert!(!is_wsl_env(None, Some(""), Some("")));
    }

    #[test]
    fn wsl_user_dirs_respect_scan_all_users_flag() {
        let dir = std::env::temp_dir().join(format!("wb2a_sidecar_wsl_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let c_users = dir.join("Users");
        for name in ["alice", "bob", "Public", "Default", "Default User", "All Users", ".hidden"] {
            std::fs::create_dir_all(c_users.join(name).join("AppData").join("Local")).unwrap();
        }
        let alice_local = c_users.join("alice").join("AppData").join("Local");
        let bob_local = c_users.join("bob").join("AppData").join("Local");

        assert_eq!(
            collect_wsl_win_local_appdata(&c_users, Some("alice"), false),
            vec![alice_local.clone()]
        );
        assert!(collect_wsl_win_local_appdata(&c_users, None, false).is_empty());

        let all = collect_wsl_win_local_appdata(&c_users, Some("alice"), true);
        assert_eq!(all.first(), Some(&alice_local));
        assert!(all.contains(&bob_local));
        assert_eq!(all.len(), 2, "must ignore system/hidden dirs and avoid duplicates: {all:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Process-level black-box CLI & HTTP contracts for the compiled `workbuddy2api-core` binary.

use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use uuid::Uuid;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_workbuddy2api-core")
}

struct TempAppDir(PathBuf);

impl TempAppDir {
    fn new(prefix: &str) -> Self {
        let root = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(root.join("workbuddy2api")).expect("create temp app dir");
        Self(root)
    }

    fn app_dir(&self) -> PathBuf {
        self.0.join("workbuddy2api")
    }
}

impl Drop for TempAppDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard {
    child: Child,
    port: u16,
    stderr_lines: Arc<Mutex<Vec<String>>>,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn isolated_cmd(temp_root: &TempAppDir) -> Command {
    let mut cmd = Command::new(bin_path());
    for (k, _) in std::env::vars_os() {
        let ks = k.to_string_lossy();
        if ks.starts_with("WORKBUDDY2API_") || ks.starts_with("CODEBUDDY2OPENAI_") {
            cmd.env_remove(k);
        }
    }
    for k in ["LOCALAPPDATA", "APPDATA", "USERPROFILE", "HOME"] {
        cmd.env(k, &temp_root.0);
    }
    cmd
}

async fn spawn_sidecar(
    temp_root: &TempAppDir,
    upstream_base: Option<&str>,
    extra_args: &[&str],
    env_overrides: &[(&str, &str)],
) -> ChildGuard {
    let mut cmd = isolated_cmd(temp_root);
    cmd.args(["--host", "127.0.0.1", "--port", "0", "--skip-check"]);
    if let Some(up) = upstream_base {
        cmd.args(["--upstream-base", up]);
    }
    cmd.args(extra_args);
    for (k, v) in env_overrides {
        cmd.env(k, v);
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn workbuddy2api-core");
    let stderr = child.stderr.take().expect("stderr pipe");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);

    let (tx, rx) = std::sync::mpsc::channel::<u16>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stderr);
        let mut sent = false;
        for line in reader.lines().map_while(Result::ok) {
            if !sent {
                if let Some(idx) = line.find("127.0.0.1:") {
                    let rest = &line[idx + "127.0.0.1:".len()..];
                    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if let Ok(port) = digits.parse::<u16>() {
                        if port > 0 {
                            let _ = tx.send(port);
                            sent = true;
                        }
                    }
                }
            }
            if let Ok(mut guard) = captured_bg.lock() {
                guard.push(line);
            }
        }
    });

    let port = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("sidecar printed bound port");
    let guard = ChildGuard {
        child,
        port,
        stderr_lines: captured,
    };

    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let url = format!("http://127.0.0.1:{}/health", guard.port);
    loop {
        if let Ok(r) = client.get(&url).send().await {
            if r.status().is_success() {
                break;
            }
        }
        if Instant::now() >= deadline {
            panic!("sidecar did not become healthy; stderr: {:?}", guard.stderr_lines.lock().unwrap());
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    guard
}

#[test]
fn non_loopback_bind_without_key_fails_closed() {
    let dir = TempAppDir::new("wb2a-cli-fail");
    let out = isolated_cmd(&dir)
        .args(["--host", "0.0.0.0", "--port", "0", "--skip-check"])
        .output()
        .expect("run workbuddy2api-core");
    assert!(!out.status.success(), "expected non-zero exit without key");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unsafe-expose") || stderr.contains("api-key"),
        "expected actionable security error, got: {stderr}"
    );
}

#[tokio::test]
async fn secret_precedence_cli_overrides_inherited_env_and_env_beats_open() {
    let dir = TempAppDir::new("wb2a-cli-auth");
    let client = reqwest::Client::new();

    // 1. No CLI --api-key -> inherits WORKBUDDY2API_KEY from environment
    let proc1 = spawn_sidecar(&dir, None, &[], &[("WORKBUDDY2API_KEY", "env-secret-1")]).await;
    let base1 = format!("http://127.0.0.1:{}", proc1.port);

    let health: Value = client.get(format!("{base1}/health")).send().await.unwrap().json().await.unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["authenticated"], false);
    assert_eq!(health["kernel"], "workbuddy2api-core");
    assert!(health["version"].as_str().map(|s| !s.is_empty()).unwrap_or(false));
    assert!(health["build_sha"].as_str().map(|s| !s.is_empty()).unwrap_or(false));

    assert_eq!(client.get(format!("{base1}/v1/models")).send().await.unwrap().status(), 401);
    assert_eq!(
        client
            .get(format!("{base1}/v1/models"))
            .header("authorization", "Bearer env-secret-1")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    drop(proc1);

    // 2. Explicit --api-key overrides inherited WORKBUDDY2API_KEY
    let proc2 = spawn_sidecar(
        &dir,
        None,
        &["--api-key", "cli-wins"],
        &[("WORKBUDDY2API_KEY", "env-loses")],
    )
    .await;
    let base2 = format!("http://127.0.0.1:{}", proc2.port);

    assert_eq!(
        client
            .get(format!("{base2}/v1/models"))
            .header("authorization", "Bearer env-loses")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .get(format!("{base2}/v1/models"))
            .header("authorization", "Bearer cli-wins")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}

#[tokio::test]
async fn models_endpoint_honours_all_available_fallback_and_utf8_bom() {
    let mock = Router::new()
        .route(
            "/v2/enterprises/personal/models",
            get(|| async {
                Json(json!({
                    "code": 0,
                    "data": {
                        "models": [
                            {"id": "gpt-6-astra", "name": "gpt-6-astra"},
                            {"id": "deepseek-v4-pro", "name": "deepseek-v4-pro"}
                        ]
                    }
                }))
            }),
        )
        .route(
            "/v3/config",
            post(|| async { Json(json!({"code": 0, "data": {"models": []}})) }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_h = tokio::spawn(async move {
        let _ = axum::serve(listener, mock).await;
    });
    let mock_base = format!("http://{mock_addr}");

    let dir = TempAppDir::new("wb2a-cli-models");
    let app_dir = dir.app_dir();
    let future_exp = 4_102_444_800_000_i64;
    std::fs::write(
        app_dir.join("accounts.json"),
        json!({
            "active_uid": "uid-a",
            "accounts": {
                "uid-a": {
                    "auth": {"accessToken": "tok-ok", "expiresAt": future_exp},
                    "account": {"uid": "uid-a", "nickname": "A"}
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    // Write UTF-8 BOM availability & settings files
    let write_bom = |name: &str, v: Value| {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(v.to_string().as_bytes());
        std::fs::write(app_dir.join(name), bytes).unwrap();
    };
    write_bom(
        "model_availability.json",
        json!({
            "accounts": {
                "uid-a": {
                    "gpt-6-astra": {"source": "runtime-11102", "firstSeenMs": 1, "lastSeenMs": 1}
                }
            }
        }),
    );
    write_bom("settings.json", json!({"model_list_mode": "all"}));

    let client = reqwest::Client::new();

    // 1. mode = all
    let p_all = spawn_sidecar(&dir, Some(&mock_base), &["--model-list-mode", "all"], &[]).await;
    let body_all: Value = client
        .get(format!("http://127.0.0.1:{}/v1/models", p_all.port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let data_all = body_all["data"].as_array().unwrap();
    assert_eq!(
        data_all.iter().find(|m| m["id"] == "gpt-6-astra").unwrap()["availability"],
        "unavailable"
    );
    assert_eq!(
        data_all.iter().find(|m| m["id"] == "deepseek-v4-pro").unwrap()["availability"],
        "available"
    );
    drop(p_all);

    // 2. mode = available filters unavailable model
    write_bom("settings.json", json!({"model_list_mode": "available"}));
    let p_avail = spawn_sidecar(&dir, Some(&mock_base), &["--model-list-mode", "available"], &[]).await;
    let body_avail: Value = client
        .get(format!("http://127.0.0.1:{}/v1/models", p_avail.port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<&str> = body_avail["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(!ids.contains(&"gpt-6-astra"));
    assert!(ids.contains(&"deepseek-v4-pro"));
    drop(p_avail);

    // 3. bogus mode in settings.json falls back cleanly to all
    write_bom("settings.json", json!({"model_list_mode": "bogus"}));
    let p_bogus = spawn_sidecar(&dir, Some(&mock_base), &[], &[]).await;
    let body_bogus: Value = client
        .get(format!("http://127.0.0.1:{}/v1/models", p_bogus.port))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        body_bogus["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "gpt-6-astra")
            .unwrap()["availability"],
        "unavailable"
    );
    mock_h.abort();
}

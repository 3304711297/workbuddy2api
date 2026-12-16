//! 请求快照列表、清理与本机回放命令

use std::path::PathBuf;

use super::checkin::configured_api_key;
use crate::commands::shared::{self, local_app_dir};

// ---------------------------------------------------------------------------
// 请求快照（snapshots_list / snapshots_clear）：调试 Tab 数据源
// ---------------------------------------------------------------------------

/// 快照文件路径：%LOCALAPPDATA%\workbuddy2api\usage\snapshots.jsonl
///（proxy_start 以 --snapshots-log 传给边车，与用量文件同目录）
fn snapshots_log_path() -> PathBuf {
    local_app_dir().join("usage").join("snapshots.jsonl")
}

/// 快照开关的 CLI 参数组装（纯函数，便于单测）：GUI 设置 → 内核 flag。
/// 开 → --snapshots；关 → --no-snapshots；keep 原值透传（内核侧钳制下限）。
pub(super) fn snapshot_cli_args(snapshots: bool, keep: u32) -> Vec<String> {
    let mut v = Vec::with_capacity(3);
    v.push(if snapshots { "--snapshots" } else { "--no-snapshots" }.to_string());
    v.push("--snapshots-keep".to_string());
    v.push(keep.to_string());
    v
}

/// 组装快照查询响应（纯函数，便于单测）：坏行跳过，最新在前，limit 上限 500。
fn query_snapshots(text: &str, limit: usize) -> serde_json::Value {
    let limit = limit.clamp(1, 500);
    let valid: Vec<serde_json::Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l.trim()).ok())
        .collect();
    let total = valid.len();
    let items: Vec<&serde_json::Value> = valid.iter().rev().take(limit).collect();
    serde_json::json!({ "snapshots": items, "total": total })
}

#[tauri::command]
pub fn snapshots_list(limit: Option<usize>) -> Result<serde_json::Value, String> {
    let text = std::fs::read_to_string(snapshots_log_path()).unwrap_or_default();
    Ok(query_snapshots(&text, limit.unwrap_or(100)))
}

#[tauri::command]
pub fn snapshots_clear() -> Result<String, String> {
    let p = snapshots_log_path();
    if p.exists() {
        std::fs::write(&p, "").map_err(|e| e.to_string())?;
    }
    Ok("快照已清空".into())
}

/// 从快照记录提取重放目标（纯函数，便于单测）：
/// endpoint 必须为本机 /v1/ 绝对路径（防快照文件被篡改后打到站外），req 必须为对象。
/// 拒绝 .. / query / 反斜杠 / 双斜杠等非规范形态（/v1/../api 这类规范化后会逃出 /v1/）。
fn extract_replay_target(rec: &serde_json::Value) -> Result<(String, serde_json::Value), String> {
    let ep = rec
        .get("endpoint")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !ep.starts_with("/v1/") {
        return Err("快照缺少合法 endpoint，无法重放".into());
    }
    if ep.contains("..") || ep.contains('?') || ep.contains('#') || ep.contains('\\') || ep.contains("//") {
        return Err("快照 endpoint 非规范路径，拒绝重放".into());
    }
    let body = rec
        .get("req")
        .cloned()
        .filter(|v| v.is_object())
        .ok_or_else(|| "快照缺少请求体，无法重放".to_string())?;
    Ok((ep, body))
}

#[tauri::command]
pub async fn snapshot_replay(
    id: String,
    port: u16,
    api_key: Option<String>,
) -> Result<serde_json::Value, String> {
    let text = std::fs::read_to_string(snapshots_log_path()).unwrap_or_default();
    let rec: serde_json::Value = text
        .lines()
        .filter_map(|l| serde_json::from_str(l.trim()).ok())
        .find(|v: &serde_json::Value| {
            v.get("id").and_then(|x| x.as_str()) == Some(id.as_str())
        })
        .ok_or_else(|| "未找到该快照（可能已被轮转清理）".to_string())?;
    let (ep, body) = extract_replay_target(&rec)?;
    // 与 proxy_test_chat 同源：绕过环境代理打本机内核，120s 总超时
    let url = format!("http://127.0.0.1:{port}{ep}");
    let client = shared::local_client(120);
    let mut req = client.post(&url).json(&body);
    let effective_key = api_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(configured_api_key);
    if let Some(k) = effective_key {
        req = req.header("Authorization", format!("Bearer {k}"));
    }
    let start = std::time::Instant::now();
    let resp = req.send().await.map_err(|e| format!("重放请求发送失败: {e}"))?;
    let status = resp.status().as_u16();
    let body_text = resp.text().await.unwrap_or_default();
    let excerpt: String = body_text.chars().take(4000).collect();
    Ok(serde_json::json!({
        "status": status,
        "excerpt": excerpt,
        "latency_ms": start.elapsed().as_millis() as u64,
    }))
}

#[cfg(test)]
mod test_snapshot_query_tests {
    use super::*;

    #[test]
    fn snapshots_list_newest_first_and_tolerates_bad_lines() {
        let text = "{\"id\":\"a\",\"ts\":1}\nNOT_JSON\n{\"id\":\"b\",\"ts\":2}\n";
        let v = query_snapshots(text, 10);
        assert_eq!(v["total"], 2);
        assert_eq!(v["snapshots"][0]["id"], "b");
        assert_eq!(v["snapshots"][1]["id"], "a");
    }

    #[test]
    fn snapshots_list_respects_limit() {
        let text = "{\"id\":\"a\"}\n{\"id\":\"b\"}\n{\"id\":\"c\"}\n";
        let v = query_snapshots(text, 2);
        assert_eq!(v["total"], 3);
        assert_eq!(v["snapshots"].as_array().unwrap().len(), 2);
        assert_eq!(v["snapshots"][0]["id"], "c");
    }

    #[test]
    fn snapshots_list_empty_input() {
        let v = query_snapshots("", 100);
        assert_eq!(v["total"], 0);
        assert_eq!(v["snapshots"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn replay_request_extraction_needs_endpoint_and_req() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"id":"x","endpoint":"/v1/chat/completions","req":{"model":"m"}}"#).unwrap();
        let (ep, body) = extract_replay_target(&v).unwrap();
        assert_eq!(ep, "/v1/chat/completions");
        assert_eq!(body["model"], "m");
        let bad: serde_json::Value = serde_json::from_str(r#"{"id":"y"}"#).unwrap();
        assert!(extract_replay_target(&bad).is_err());
        let bad_ep: serde_json::Value = serde_json::from_str(
            r#"{"id":"z","endpoint":"http://evil/x","req":{"a":1}}"#).unwrap();
        assert!(extract_replay_target(&bad_ep).is_err());
    }

    #[test]
    fn replay_rejects_traversal_and_non_absolute_paths() {
        for ep in [
            "/v1/../api/rate_limit",
            "/v1/chat/../messages",
            "v1/chat/completions",
            "//evil/v1/chat/completions",
            "/v1/chat/completions?x=1",
        ] {
            let v: serde_json::Value = serde_json::from_str(&format!(
                "{{\"id\":\"t\",\"endpoint\":\"{ep}\",\"req\":{{\"a\":1}}}}"
            ))
            .unwrap();
            assert!(extract_replay_target(&v).is_err(), "应拒绝: {ep}");
        }
        for ep in ["/v1/chat/completions", "/v1/messages", "/v1/responses"] {
            let v: serde_json::Value = serde_json::from_str(&format!(
                "{{\"id\":\"t\",\"endpoint\":\"{ep}\",\"req\":{{\"a\":1}}}}"
            ))
            .unwrap();
            assert!(extract_replay_target(&v).is_ok(), "应放行: {ep}");
        }
    }

    #[test]
    fn snapshot_cli_args_mirror_gui_settings() {
        // GUI 关 → 必须传 --no-snapshots；GUI 开 → --snapshots；keep 原值透传
        assert_eq!(snapshot_cli_args(false, 200),
                   vec!["--no-snapshots".to_string(), "--snapshots-keep".to_string(), "200".to_string()]);
        assert_eq!(snapshot_cli_args(true, 500),
                   vec!["--snapshots".to_string(), "--snapshots-keep".to_string(), "500".to_string()]);
    }
}

//! 模型连通性探测探针（支持 OpenAI / Anthropic / Responses 三协议 SSE 探测）

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use super::checkin::{authorize, classify_status, configured_api_key, ForwardFailure};
use crate::commands::shared;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TestChatResult {
    pub success: bool,
    pub model: String,
    pub response: String,
    pub latency_ms: u64,
    /// 首字时延（毫秒）：请求发出到第一个非空 delta.content 的耗时；None 序列化为 null 表示未测得
    pub ttft_ms: Option<u64>,
    pub error: Option<String>,
    /// 本次测试实际使用的协议：chat | messages | responses
    #[serde(default)]
    pub protocol: String,
    /// 本次测试目标区域：cn | intl
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// 实际承接本次探测的账号 UID（优先取内核响应头 X-WorkBuddy-Active-Account）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_uid: Option<String>,
    /// 实际承接本次探测的账号显示名
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
}

// ---------------------------------------------------------------------------
// 连通性测试探针（纯函数，便于单测；proxy_test_chat 调用）
// ---------------------------------------------------------------------------

fn resolve_probe_model(model: Option<&str>) -> Result<String, String> {
    let trimmed = model.unwrap_or_default().trim();
    if trimmed.is_empty() {
        return Err("请先展开并选择要探测的模型".to_string());
    }
    Ok(trimmed.to_string())
}

fn lookup_account_label(
    state: Option<&shared::AccountsState>,
    uid: Option<&str>,
) -> Option<String> {
    let uid = uid?;
    if let Some(sess) = state.and_then(|s| s.accounts.get(uid)) {
        Some(shared::account_display_label(uid, sess))
    } else {
        Some(uid.chars().take(8).collect())
    }
}

fn verify_probe_response_region(
    state: Option<&shared::AccountsState>,
    expected: Option<(shared::AccountRegion, &str)>,
    active_header_uid: Option<&str>,
    is_success_status: bool,
) -> (Option<String>, Option<String>, Option<String>) {
    let actual_uid = active_header_uid;
    let actual_label = lookup_account_label(state, actual_uid);

    if let Some((want_region, _)) = expected {
        let Some(hdr_uid) = active_header_uid else {
            if is_success_status {
                let msg = format!(
                    "响应缺少 X-WorkBuddy-Active-Account 身份头，{}区域未验证",
                    want_region.label(),
                );
                return (None, None, Some(msg));
            }
            return (None, None, None);
        };
        let Some(st) = state else {
            let msg = format!(
                "无法读取本地账号库以核验身份头（{}），{}区域未验证",
                hdr_uid.chars().take(8).collect::<String>(),
                want_region.label(),
            );
            return (Some(hdr_uid.to_string()), actual_label, Some(msg));
        };
        let Some(sess) = st.accounts.get(hdr_uid) else {
            let disp = actual_label
                .clone()
                .unwrap_or_else(|| hdr_uid.chars().take(8).collect());
            let msg = format!(
                "响应身份头 X-WorkBuddy-Active-Account 指向未知账号（{}），{}区域未验证",
                disp,
                want_region.label(),
            );
            return (Some(hdr_uid.to_string()), actual_label, Some(msg));
        };
        let actual_region = shared::account_region_of(sess.get("auth"));
        if actual_region != want_region {
            let disp = actual_label
                .clone()
                .unwrap_or_else(|| hdr_uid.chars().take(8).collect());
            let msg = format!(
                "请求区域为{}，但内核实际回退到了{}账号（{}），可能目标账号正在冷却或受限，未计为{}连通通过",
                want_region.label(),
                actual_region.label(),
                disp,
                want_region.label(),
            );
            return (Some(hdr_uid.to_string()), actual_label, Some(msg));
        }
    }

    (actual_uid.map(str::to_string), actual_label, None)
}

fn expected_sse_end_marker(proto: &str) -> &'static str {
    match proto {
        "messages" => "message_stop",
        "responses" => "response.completed",
        _ => "[DONE]",
    }
}

/// 协议归一：chat（默认）| messages（Anthropic）| responses（Codex）
fn test_chat_proto(protocol: Option<&str>) -> &'static str {
    match protocol {
        Some("messages") => "messages",
        Some("responses") => "responses",
        _ => "chat",
    }
}

/// 各协议的探测 URL。chat 必须用完整路由 /v1/chat/completions——
/// 内核只有这三个路由，/v1/chat 不存在（曾致 GUI 连通性测试 404 {"detail":"Not Found"}）。
fn test_chat_url(port: u16, proto: &str) -> String {
    let path = match proto {
        "chat" => "chat/completions",
        other => other,
    };
    format!("http://127.0.0.1:{port}/v1/{path}")
}

/// 各协议的探测请求体形态不同，但都在服务端被转换为同一 Chat 语义后再回译为对应协议：
///   chat      -> OpenAI chat/completions
///   messages  -> Anthropic Messages（max_tokens 必填）
///   responses -> OpenAI Responses（input 数组）
fn test_chat_payload(model: &str, proto: &str) -> serde_json::Value {
    // 探测预算 512：glm-5.3-flash 等模型默认带 reasoning（实测约 60~120 token，
    // 见 converter.log 22:26:31 finish=length tokens=119），100 预算会被思考吃满
    // 导致正文为空，被误判为「未返回有效结果」。512 给正文留足空间，也让思考档
    // 差异（低/中档）不会饿死正文。上游对 glm 的关闭信号不敏感（实测无效），
    // 因此不加关思考参数伪装。
    match proto {
        "messages" => serde_json::json!({
            "model": model,
            "max_tokens": 512,
            "messages": [
                {"role": "user", "content": "Ping: 请仅回答 PONG"}
            ],
            "stream": true,
        }),
        "responses" => serde_json::json!({
            "model": model,
            "input": "Ping: 请仅回答 PONG",
            "max_output_tokens": 512,
            "stream": true,
        }),
        _ => serde_json::json!({
            "model": model,
            "messages": [
                {"role": "user", "content": "Ping: 请仅回答 PONG"}
            ],
            "max_tokens": 512,
            "stream": true,
            "chat_template_kwargs": {"enable_thinking": false}
        }),
    }
}

async fn execute_probe_request(
    url: &str,
    target_model: &str,
    proto: &str,
    expected: Option<(shared::AccountRegion, &str)>,
    accounts_state: Option<&shared::AccountsState>,
) -> Result<TestChatResult, String> {
    let start = std::time::Instant::now();
    let region_str = expected.map(|(r, _)| r.as_str().to_string());

    // 30s 总超时：reqwest 客户端级 timeout 覆盖「发起连接 → 响应体读取完毕」全过程，
    // 流式读取中途挂起同样会在 30s 处触发 Err，无需单独的读超时
    // 同时绕过环境代理，避免本机请求被送去 3067 而受 Karing 节点状态牵连
    let client = shared::local_client(30);
    let payload = test_chat_payload(target_model, proto);

    let mut req = authorize(client.post(url).json(&payload), configured_api_key().as_deref());
    if let Some((_, uid)) = expected {
        req = req.header("X-WorkBuddy-Account", uid);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return Ok(TestChatResult {
                success: false,
                model: target_model.to_string(),
                response: String::new(),
                latency_ms: start.elapsed().as_millis() as u64,
                ttft_ms: None,
                error: Some(e.to_string()),
                protocol: proto.to_string(),
                region: region_str,
                account_uid: None,
                account_label: None,
            });
        }
    };

    let active_header_uid = resp
        .headers()
        .get("x-workbuddy-active-account")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let status = resp.status();
    let (account_uid, account_label, region_mismatch) = verify_probe_response_region(
        accounts_state,
        expected,
        active_header_uid.as_deref(),
        status.is_success(),
    );

    if let Some(mismatch_msg) = region_mismatch {
        let detail = if !status.is_success() {
            format!("{mismatch_msg}（上游返回 HTTP {status}）")
        } else {
            mismatch_msg
        };
        return Ok(TestChatResult {
            success: false,
            model: target_model.to_string(),
            response: String::new(),
            latency_ms: start.elapsed().as_millis() as u64,
            ttft_ms: None,
            error: Some(detail),
            protocol: proto.to_string(),
            region: region_str,
            account_uid,
            account_label,
        });
    }

    // 非 2xx：按原有「错误体提取」思路取响应体前 300 字符作为错误信息，整体判失败
    if !status.is_success() {
        let body_text = resp.text().await.unwrap_or_default();
        let snippet: String = body_text.chars().take(300).collect();
        // 401/403 额外点明「核对密钥」，这是用户唯一能采取的动作
        let hint = match classify_status(status.as_u16()) {
            Some(ForwardFailure::Unauthorized) => {
                "\n提示：客户端密钥校验失败，请在「服务设置」核对密钥（或清空后重启内核）"
            }
            _ => "",
        };
        return Ok(TestChatResult {
            success: false,
            model: target_model.to_string(),
            response: String::new(),
            latency_ms: start.elapsed().as_millis() as u64,
            ttft_ms: None,
            error: Some(format!("HTTP {status}: {snippet}{hint}")),
            protocol: proto.to_string(),
            region: region_str,
            account_uid,
            account_label,
        });
    }

    // 逐块读取 SSE：按行解析 event:/data: 帧，必须收到协议完成标记才判成功。
    const MAX_SUMMARY_CHARS: usize = 4096;
    let mut stream = std::pin::pin!(resp.bytes_stream());
    let mut buf: Vec<u8> = Vec::new();
    let mut response_acc = String::new();
    let mut response_chars = 0usize;
    let mut ttft_ms: Option<u64> = None;
    let mut stream_err: Option<String> = None;
    let mut current_event = String::new();
    let mut completed = false;
    let mut aborted = false;

    while !completed && !aborted {
        let chunk = match stream.as_mut().next().await {
            Some(Ok(c)) => c,
            // 网络错误/30s 超时：中断读取，走失败路径（ttft 未测得则返回 None）
            Some(Err(e)) => {
                stream_err = Some(e.to_string());
                break;
            }
            // 流自然 EOF：结束读取，稍后严格校验 completed 标记
            None => break,
        };
        buf.extend_from_slice(&chunk);

        // 只解析完整行：末尾不完整的行留待下一个 chunk 拼接，避免 UTF-8 多字节字符被截断
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let line = line.trim();
            // 空行是 SSE 事件边界，重置 current_event
            if line.is_empty() {
                current_event.clear();
                continue;
            }
            // 跳过注释行（':' 开头）
            if line.starts_with(':') {
                continue;
            }
            if let Some(ev) = line.strip_prefix("event:") {
                current_event = ev.trim().to_string();
                continue;
            }
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim(); // 兼容 "data:{...}" 与 "data: {...}" 两种写法
            if proto == "chat" && data == "[DONE]" {
                completed = true;
                break;
            }
            // 单帧 JSON 解析异常只跳过该帧，不判整体失败（仍要求最终收到完成标记）
            let Ok(val) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };
            let ev_type = val
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or(current_event.as_str());

            match proto {
                "messages" => {
                    if current_event == "error" || ev_type == "error" {
                        let msg = val
                            .pointer("/error/message")
                            .and_then(|v| v.as_str())
                            .unwrap_or("上游流式响应返回错误事件");
                        stream_err = Some(msg.to_string());
                        aborted = true;
                        break;
                    }
                    if current_event == "message_stop" || ev_type == "message_stop" {
                        completed = true;
                        break;
                    }
                }
                "responses" => {
                    if matches!(current_event.as_str(), "response.failed" | "response.incomplete" | "error")
                        || matches!(ev_type, "response.failed" | "response.incomplete" | "error")
                    {
                        let msg = val
                            .pointer("/response/error/message")
                            .or_else(|| val.pointer("/error/message"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("Responses 流式响应未正常完成");
                        stream_err = Some(msg.to_string());
                        aborted = true;
                        break;
                    }
                    if current_event == "response.completed" || ev_type == "response.completed" {
                        completed = true;
                        break;
                    }
                }
                _ => {
                    if let Some(err_val) = val.get("error").filter(|v| !v.is_null()) {
                        let msg = err_val
                            .get("message")
                            .and_then(|v| v.as_str())
                            .unwrap_or("上游流式响应返回错误帧");
                        stream_err = Some(msg.to_string());
                        aborted = true;
                        break;
                    }
                }
            }

            // 按协议解析文本增量：
            //   chat      -> choices[0].delta.content
            //   messages  -> content_block_delta.delta.text（Anthropic）
            //   responses -> response.output_text.delta（Codex Responses 语义事件）
            let delta = match proto {
                "messages" => val
                    .pointer("/delta/text")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                "responses" => {
                    if ev_type == "response.output_text.delta" {
                        val.get("delta").and_then(|v| v.as_str()).unwrap_or("")
                    } else {
                        ""
                    }
                }
                _ => val
                    .pointer("/choices/0/delta/content")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
            };
            if delta.is_empty() {
                continue;
            }
            if ttft_ms.is_none() {
                ttft_ms = Some(start.elapsed().as_millis() as u64);
            }
            if response_chars < MAX_SUMMARY_CHARS {
                let remain = MAX_SUMMARY_CHARS - response_chars;
                let take: String = delta.chars().take(remain).collect();
                response_chars += take.chars().count();
                response_acc.push_str(&take);
            }
        }
    }

    let latency_ms = start.elapsed().as_millis() as u64;

    if let Some(err) = stream_err {
        return Ok(TestChatResult {
            success: false,
            model: target_model.to_string(),
            response: String::new(),
            latency_ms,
            ttft_ms: None,
            error: Some(err),
            protocol: proto.to_string(),
            region: region_str,
            account_uid,
            account_label,
        });
    }

    if !completed {
        return Ok(TestChatResult {
            success: false,
            model: target_model.to_string(),
            response: String::new(),
            latency_ms,
            ttft_ms: None,
            error: Some(format!(
                "流式响应未收到协议完成标记（{}），连接已提前结束",
                expected_sse_end_marker(proto)
            )),
            protocol: proto.to_string(),
            region: region_str,
            account_uid,
            account_label,
        });
    }

    if response_acc.is_empty() {
        return Ok(TestChatResult {
            success: false,
            model: target_model.to_string(),
            response: String::new(),
            latency_ms,
            ttft_ms: None,
            error: Some("模型未返回有效文本内容".to_string()),
            protocol: proto.to_string(),
            region: region_str,
            account_uid,
            account_label,
        });
    }

    Ok(TestChatResult {
        success: true,
        model: target_model.to_string(),
        response: response_acc,
        latency_ms,
        ttft_ms,
        error: None,
        protocol: proto.to_string(),
        region: region_str,
        account_uid,
        account_label,
    })
}

#[tauri::command]
pub async fn proxy_test_chat(
    port: u16,
    model: Option<String>,
    protocol: Option<String>,
    region: Option<String>,
) -> Result<TestChatResult, String> {
    let target_model = resolve_probe_model(model.as_deref())?;
    let proto = test_chat_proto(protocol.as_deref());
    let url = test_chat_url(port, proto);

    let parsed_region = match region.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(shared::AccountRegion::parse(raw)?),
        None => None,
    };

    let accounts_state = shared::load_accounts_state().ok();
    let expected = match parsed_region {
        Some(r) => {
            let st = match accounts_state.as_ref() {
                Some(s) => s,
                None => {
                    return Ok(TestChatResult {
                        success: false,
                        model: target_model,
                        response: String::new(),
                        latency_ms: 0,
                        ttft_ms: None,
                        error: Some(format!(
                            "当前没有可用的{}账号，请先授权登录或导入{}账号",
                            r.label(),
                            r.label()
                        )),
                        protocol: proto.to_string(),
                        region: Some(r.as_str().to_string()),
                        account_uid: None,
                        account_label: None,
                    });
                }
            };
            let now_ms = chrono::Utc::now().timestamp_millis();
            match shared::select_account_for_region(st, r, now_ms) {
                Some((uid, _)) => Some((r, uid)),
                None => {
                    return Ok(TestChatResult {
                        success: false,
                        model: target_model,
                        response: String::new(),
                        latency_ms: 0,
                        ttft_ms: None,
                        error: Some(format!(
                            "当前没有可用的{}账号，请先授权登录或导入{}账号",
                            r.label(),
                            r.label()
                        )),
                        protocol: proto.to_string(),
                        region: Some(r.as_str().to_string()),
                        account_uid: None,
                        account_label: None,
                    });
                }
            }
        }
        None => None,
    };

    execute_probe_request(
        &url,
        &target_model,
        proto,
        expected.as_ref().map(|(r, u)| (*r, u.as_str())),
        accounts_state.as_ref(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_probe_url_uses_full_chat_completions_path() {
        // 回归：chat 协议曾拼成 /v1/chat —— 内核无此路由，必 404 {"detail":"Not Found"}
        assert_eq!(
            test_chat_url(8787, "chat"),
            "http://127.0.0.1:8787/v1/chat/completions"
        );
        assert_eq!(test_chat_url(8787, "messages"), "http://127.0.0.1:8787/v1/messages");
        assert_eq!(test_chat_url(8787, "responses"), "http://127.0.0.1:8787/v1/responses");
    }

    #[test]
    fn chat_probe_proto_normalization() {
        assert_eq!(test_chat_proto(None), "chat");
        assert_eq!(test_chat_proto(Some("chat")), "chat");
        assert_eq!(test_chat_proto(Some("messages")), "messages");
        assert_eq!(test_chat_proto(Some("responses")), "responses");
        assert_eq!(test_chat_proto(Some("bogus")), "chat");
    }

    #[test]
    fn chat_probe_payload_budget_leaves_room_for_reasoning() {
        // glm-5.3-flash 等模型默认带 reasoning：100 token 预算会被思考吃满导致正文为空
        // （converter.log 实测 22:26:31 finish=length tokens=119）。三协议探测统一给 512。
        for proto in ["chat", "messages", "responses"] {
            let p = test_chat_payload("glm-5.3-flash", proto);
            let budget = match proto {
                "responses" => p.get("max_output_tokens").and_then(|v| v.as_u64()),
                _ => p.get("max_tokens").and_then(|v| v.as_u64()),
            };
            assert_eq!(budget, Some(512), "协议 {proto} 的探测预算应为 512");
        }
    }

    #[test]
    fn chat_probe_model_is_injected() {
        assert_eq!(
            test_chat_payload("my-model", "responses").get("model").and_then(|v| v.as_str()),
            Some("my-model")
        );
        assert_eq!(
            test_chat_payload("my-model", "chat").get("model").and_then(|v| v.as_str()),
            Some("my-model")
        );
    }

    #[test]
    fn chat_probe_rejects_empty_model() {
        assert!(resolve_probe_model(None).is_err());
        assert!(resolve_probe_model(Some("")).is_err());
        assert!(resolve_probe_model(Some("   ")).is_err());
        assert_eq!(resolve_probe_model(Some("  deepseek-v4.1-flash  ")).unwrap(), "deepseek-v4.1-flash");
    }

    #[test]
    fn chat_probe_sends_account_header_and_blocks_cross_region_fallback() {
        use std::io::{Read, Write};
        use super::shared::{AccountRegion, AccountsState};
        use std::collections::HashMap;

        fn spawn_sse_mock(active_header: Option<&'static str>, body: &'static str) -> (String, std::sync::mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let _ = tx.send(req);
                    let hdr = active_header
                        .map(|u| format!("X-WorkBuddy-Active-Account: {u}\r\n"))
                        .unwrap_or_default();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            });
            (format!("http://{addr}/v1/chat/completions"), rx, handle)
        }

        let mut accounts = HashMap::new();
        accounts.insert(
            "uid-cn".to_string(),
            serde_json::json!({"account": {"nickname": "CN号"}, "auth": {"domain": "www.codebuddy.cn"}}),
        );
        accounts.insert(
            "uid-intl".to_string(),
            serde_json::json!({"account": {"nickname": "Intl号"}, "auth": {"realm": "global", "domain": "www.workbuddy.ai"}}),
        );
        let st = AccountsState { active_uid: "uid-cn".to_string(), accounts };

        // 1. 国际版探测命中预期账号：透传 X-WorkBuddy-Account 且返回 region=intl / account_label=Intl号
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"PONG\"}}]}\n\ndata: [DONE]\n\n";
        let (ok_url, ok_rx, h1) = spawn_sse_mock(Some("uid-intl"), sse);
        let ok_res = tauri::async_runtime::block_on(execute_probe_request(
            &ok_url,
            "deepseek-v4.1-flash",
            "chat",
            Some((AccountRegion::Intl, "uid-intl")),
            Some(&st),
        ))
        .unwrap();
        let captured = ok_rx.recv().unwrap().to_ascii_lowercase();
        let _ = h1.join();
        assert!(captured.contains("x-workbuddy-account: uid-intl"), "应携带目标账号头: {captured}");
        assert!(ok_res.success);
        assert_eq!(ok_res.response, "PONG");
        assert_eq!(ok_res.region.as_deref(), Some("intl"));
        assert_eq!(ok_res.account_uid.as_deref(), Some("uid-intl"));
        assert_eq!(ok_res.account_label.as_deref(), Some("Intl号"));

        // 2. 内核 Fail-Open 回退到了国内账号：必须判失败并点出跨区域回退，不能假绿
        let (fb_url, _fb_rx, h2) = spawn_sse_mock(Some("uid-cn"), sse);
        let fb_res = tauri::async_runtime::block_on(execute_probe_request(
            &fb_url,
            "deepseek-v4.1-flash",
            "chat",
            Some((AccountRegion::Intl, "uid-intl")),
            Some(&st),
        ))
        .unwrap();
        let _ = h2.join();
        assert!(!fb_res.success, "跨区域回退绝不能报成功");
        let err = fb_res.error.unwrap_or_default();
        assert!(err.contains("国际版") && err.contains("国内版"), "应明确说明跨区域回退: {err}");
        assert_eq!(fb_res.region.as_deref(), Some("intl"));
        assert_eq!(fb_res.account_uid.as_deref(), Some("uid-cn"));

        // 3. 缺失 X-WorkBuddy-Active-Account：必须返回区域未验证，禁止用预期 UID 假绿
        let (missing_url, _m_rx, h3) = spawn_sse_mock(None, sse);
        let missing_res = tauri::async_runtime::block_on(execute_probe_request(
            &missing_url,
            "deepseek-v4.1-flash",
            "chat",
            Some((AccountRegion::Intl, "uid-intl")),
            Some(&st),
        ))
        .unwrap();
        let _ = h3.join();
        assert!(!missing_res.success, "缺失身份头时不得认定区域验证通过");
        assert!(missing_res.account_uid.is_none(), "不得把预期 UID 伪造成实际 UID");
        let missing_err = missing_res.error.unwrap_or_default();
        assert!(missing_err.contains("未验证"), "应提示区域未验证: {missing_err}");

        // 4. 身份头指向未知 UID：无法核实归属区域，必须 fail-closed
        let (unk_url, _u_rx, h4) = spawn_sse_mock(Some("uid-unknown"), sse);
        let unk_res = tauri::async_runtime::block_on(execute_probe_request(
            &unk_url,
            "deepseek-v4.1-flash",
            "chat",
            Some((AccountRegion::Intl, "uid-intl")),
            Some(&st),
        ))
        .unwrap();
        let _ = h4.join();
        assert!(!unk_res.success, "未知 UID 不得认定区域验证通过");
        let unk_err = unk_res.error.unwrap_or_default();
        assert!(unk_err.contains("未知账号") && unk_err.contains("未验证"), "应说明未知账号且未验证: {unk_err}");
    }

    #[test]
    fn chat_probe_rejects_natural_eof_and_verifies_protocol_completion_markers() {
        use std::io::{Read, Write};

        fn spawn_proto_mock(body: &'static str) -> (String, std::thread::JoinHandle<()>) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            });
            (format!("http://{addr}"), handle)
        }

        // Chat: 部分正文后自然 EOF（无 [DONE]）必须判失败
        let (chat_eof_url, h1) = spawn_proto_mock("data: {\"choices\":[{\"delta\":{\"content\":\"PO\"}}]}\n\n");
        let chat_eof = tauri::async_runtime::block_on(execute_probe_request(&chat_eof_url, "m", "chat", None, None)).unwrap();
        let _ = h1.join();
        assert!(!chat_eof.success, "chat 自然 EOF 无 [DONE] 不得判成功");
        assert!(chat_eof.error.unwrap_or_default().contains("[DONE]"));

        // Messages: 无 message_stop 判失败；有 message_stop 判成功；有 event: error 判失败
        let (msg_eof_url, h2) = spawn_proto_mock("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"PONG\"}}\n\n");
        let msg_eof = tauri::async_runtime::block_on(execute_probe_request(&msg_eof_url, "m", "messages", None, None)).unwrap();
        let _ = h2.join();
        assert!(!msg_eof.success, "messages 自然 EOF 无 message_stop 不得判成功");

        let (msg_ok_url, h3) = spawn_proto_mock("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"PONG\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
        let msg_ok = tauri::async_runtime::block_on(execute_probe_request(&msg_ok_url, "m", "messages", None, None)).unwrap();
        let _ = h3.join();
        assert!(msg_ok.success && msg_ok.response == "PONG");

        let (msg_err_url, h4) = spawn_proto_mock("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"PO\"}}\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"upstream reset\"}}\n\n");
        let msg_err = tauri::async_runtime::block_on(execute_probe_request(&msg_err_url, "m", "messages", None, None)).unwrap();
        let _ = h4.join();
        assert!(!msg_err.success, "messages 收到 error 事件必须判失败");

        // Responses: 无 response.completed 判失败；有 response.completed 判成功；response.failed 判失败
        let (resp_eof_url, h5) = spawn_proto_mock("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"PONG\"}\n\n");
        let resp_eof = tauri::async_runtime::block_on(execute_probe_request(&resp_eof_url, "m", "responses", None, None)).unwrap();
        let _ = h5.join();
        assert!(!resp_eof.success, "responses 自然 EOF 无 response.completed 不得判成功");

        let (resp_ok_url, h6) = spawn_proto_mock("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"PONG\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n");
        let resp_ok = tauri::async_runtime::block_on(execute_probe_request(&resp_ok_url, "m", "responses", None, None)).unwrap();
        let _ = h6.join();
        assert!(resp_ok.success && resp_ok.response == "PONG");

        let (resp_fail_url, h7) = spawn_proto_mock("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"PO\"}\n\nevent: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"message\":\"truncated\"}}}\n\n");
        let resp_fail = tauri::async_runtime::block_on(execute_probe_request(&resp_fail_url, "m", "responses", None, None)).unwrap();
        let _ = h7.join();
        assert!(!resp_fail.success, "responses 收到 response.failed 必须判失败");
    }
}

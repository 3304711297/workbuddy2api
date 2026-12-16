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
}

// ---------------------------------------------------------------------------
// 连通性测试探针（纯函数，便于单测；proxy_test_chat 调用）
// ---------------------------------------------------------------------------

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

#[tauri::command]
pub async fn proxy_test_chat(
    port: u16,
    model: Option<String>,
    protocol: Option<String>,
) -> Result<TestChatResult, String> {
    let target_model = model.unwrap_or_else(|| "glm-5.3-flash".into());
    let proto = test_chat_proto(protocol.as_deref());
    let url = test_chat_url(port, proto);
    let start = std::time::Instant::now();

    // 30s 总超时：reqwest 客户端级 timeout 覆盖「发起连接 → 响应体读取完毕」全过程，
    // 流式读取中途挂起同样会在 30s 处触发 Err，无需单独的读超时
    // 同时绕过环境代理，避免本机请求被送去 3067 而受 Karing 节点状态牵连
    let client = shared::local_client(30);

    let payload = test_chat_payload(&target_model, proto);

    let req = authorize(client.post(&url).json(&payload), configured_api_key().as_deref());
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return Ok(TestChatResult {
                success: false,
                model: target_model,
                response: String::new(),
                latency_ms: start.elapsed().as_millis() as u64,
                ttft_ms: None,
                error: Some(e.to_string()),
                protocol: proto.to_string(),
            });
        }
    };

    // 非 2xx：按原有「错误体提取」思路取响应体前 300 字符作为错误信息，整体判失败
    if !resp.status().is_success() {
        let status = resp.status();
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
            model: target_model,
            response: String::new(),
            latency_ms: start.elapsed().as_millis() as u64,
            ttft_ms: None,
            error: Some(format!("HTTP {status}: {snippet}{hint}")),
            protocol: proto.to_string(),
        });
    }

    // 逐块读取 SSE：按行解析 data: 帧。响应摘要截断上限，防止异常上游撑爆内存
    const MAX_SUMMARY_CHARS: usize = 4096;
    let mut stream = std::pin::pin!(resp.bytes_stream());
    let mut buf: Vec<u8> = Vec::new();
    let mut response_acc = String::new();
    let mut ttft_ms: Option<u64> = None;
    let mut stream_err: Option<String> = None;
    let mut done = false;

    while !done {
        let chunk = match stream.as_mut().next().await {
            Some(Ok(c)) => c,
            // 网络错误/30s 超时：中断读取，走失败路径（ttft 未测得则返回 None）
            Some(Err(e)) => {
                stream_err = Some(e.to_string());
                break;
            }
            // 流自然结束（服务器关闭连接，可能未发 [DONE]）同样视为完成
            None => break,
        };
        buf.extend_from_slice(&chunk);

        // 只解析完整行：末尾不完整的行留待下一个 chunk 拼接，避免 UTF-8 多字节字符被截断
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let line = line.trim();
            // 跳过空行（SSE 事件分隔）与注释行（':' 开头）
            if line.is_empty() || line.starts_with(':') {
                continue;
            }
            // "data:" 前缀行为数据帧；event:/id:/retry: 等其他字段行忽略
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim(); // 兼容 "data:{...}" 与 "data: {...}" 两种写法
            if data == "[DONE]" {
                done = true;
                break;
            }
            // 单帧 JSON 解析异常只跳过该帧，不判整体失败
            let Ok(val) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };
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
                    if val.get("type").and_then(|v| v.as_str()) == Some("response.output_text.delta") {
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
            response_acc.push_str(delta);
            if response_acc.chars().count() >= MAX_SUMMARY_CHARS {
                done = true;
                break;
            }
        }
    }

    let latency_ms = start.elapsed().as_millis() as u64;

    // 失败路径：与原行为一致，success:false + 错误信息、response 置空、ttft_ms 返回 None
    if let Some(err) = stream_err {
        return Ok(TestChatResult {
            success: false,
            model: target_model,
            response: String::new(),
            latency_ms,
            ttft_ms: None,
            error: Some(err),
            protocol: proto.to_string(),
        });
    }

    Ok(TestChatResult {
        success: !response_acc.is_empty(),
        model: target_model,
        response: response_acc,
        latency_ms,
        ttft_ms,
        error: None,
        protocol: proto.to_string(),
    })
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
}

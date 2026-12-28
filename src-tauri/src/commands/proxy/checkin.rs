//! 本机内核转发的鉴权、错误分级与限流/签到端点

use crate::commands::shared;

// ---------------------------------------------------------------------------
// 本机内核转发的鉴权与失败分级（2026-09-16 审计修复）
//
// proxy_rate_limit / proxy_checkin_claim / proxy_checkin_status / proxy_test_chat
// 都向 127.0.0.1:{port} 转发，而内核 _check_auth 在 api_key 非空时对所有端点强制
// 校验。这四个命令此前一律不带 Authorization，导致用户一旦配置客户端密钥（或开启
// 局域网访问——该开关强制要求先有密钥），连通性测试 401、限流卡片静默消失、签到
// 全失效：等于惩罚做了安全配置的用户。以下两个纯函数被四处共用。
// ---------------------------------------------------------------------------

/// 归一化客户端密钥：去首尾空白；空串视为「未配置」（与内核 `_check_auth` 的
/// 「key 为空则直接放行」语义一致，故此时不发送 Authorization 头）。
pub(super) fn api_key_of(raw: &str) -> Option<String> {
    let k = raw.trim();
    if k.is_empty() {
        None
    } else {
        Some(k.to_string())
    }
}

/// 解析转发命令应携带的客户端密钥（每次现读）。
///
/// 优先级必须与内核真源一致：**GUI 显式配置 > 继承环境变量 > 无鉴权**。
/// 内核的 `api_key` 取自 `env_compat_sidecar("KEY")`（即 `WORKBUDDY2API_KEY`，回退
/// `CODEBUDDY2OPENAI_KEY`），而 `proxy_start` 仅在 GUI 密钥非空时才注入该环境变量、
/// 否则**不清除**父进程的 —— 所以「GUI 里没填密钥、但父进程设了环境变量」时内核
/// 会启用鉴权。只读 GUI 配置会让转发命令在该路径下 401（与本次修复的缺陷同源）。
///
/// ⚠️ 环境变量旧名以边车内核 `env_compat_sidecar` 为准（`CODEBUDDY2OPENAI_KEY`，
/// `crates/wb2a-types/src/fs_util.rs`）。shared.rs 的 `env_compat` 用的是 Go 时代
/// 遗留的 `C2O_` 前缀，与内核不一致，此处不采用（避免又一处静默偏差）。
pub(super) fn resolve_api_key(gui_key: &str, env_key: Option<String>) -> Option<String> {
    api_key_of(gui_key).or_else(|| env_key.and_then(|v| api_key_of(&v)))
}

/// 从磁盘配置 + 环境变量读取客户端密钥（与内核 `--api-key` 的解析口径对齐）。
pub(super) fn configured_api_key() -> Option<String> {
    let env_key = std::env::var("WORKBUDDY2API_KEY")
        .ok()
        .or_else(|| std::env::var("CODEBUDDY2OPENAI_KEY").ok());
    resolve_api_key(&crate::load_app_config().api_key, env_key)
}

/// 按配置给转发请求附加 `Authorization: Bearer ***
pub(super) fn authorize(req: reqwest::RequestBuilder, key: Option<&str>) -> reqwest::RequestBuilder {
    match key {
        Some(k) => req.header("Authorization", format!("Bearer {k}")),
        None => req,
    }
}

/// HTTP 失败响应的分级：区分「要用户动作」（密钥不符）与「可优雅降级」（老版内核
/// 无该端点）——旧实现把 401 与 404 一起吞成 Ok(None)，用户只看到功能消失，
/// 无从判断该核对密钥还是该升级内核。连接层失败（内核未运行）不经此枚举，
/// 由调用方直接按「不可用」降级。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ForwardFailure {
    /// HTTP 401/403：客户端密钥不匹配
    Unauthorized,
    /// HTTP 404：老版内核无此端点
    NotFound,
    /// 其它非 2xx
    Other(u16),
}

/// 是否为失败响应。**2xx 一律是成功** —— 调用方用 `if let Some(msg) = forward_failure_message(..)`
/// 判定失败，故这里必须把成功挡在外面，否则 HTTP 200 会被当成错误抛给前端
/// （曾致签到完全不可用：toast「签到请求失败: 内核返回 HTTP 200」）。
pub(super) fn is_failure_status(code: u16) -> bool {
    !(200..300).contains(&code)
}

/// 失败分级：仅对失败响应返回 `Some`，成功响应返回 `None`。
pub(super) fn classify_status(code: u16) -> Option<ForwardFailure> {
    if !is_failure_status(code) {
        return None;
    }
    Some(match code {
        401 | 403 => ForwardFailure::Unauthorized,
        404 => ForwardFailure::NotFound,
        other => ForwardFailure::Other(other),
    })
}

/// 状态码 → 给用户的可操作提示。**成功状态返回 `None`**（表示「无需报错」）。
pub(super) fn forward_failure_message(code: u16) -> Option<String> {
    match classify_status(code)? {
        ForwardFailure::Unauthorized => Some(
            "客户端密钥校验失败（HTTP 401）：请在「服务设置」核对该密钥，或清空后重试"
                .to_string(),
        ),
        ForwardFailure::Other(code) => Some(format!("内核返回 HTTP {code}")),
        // 404 属老版内核无该端点：由调用方按「不可用」降级（安静返回 Ok(None)）
        ForwardFailure::NotFound => None,
    }
}

fn extract_json_nonempty_str(val: Option<&serde_json::Value>) -> Option<String> {
    val.and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 从内核非 2xx 响应体中提取真实错误原因（401/403 始终保留客户端密钥核对提示；
/// 503/502 等优先解包 JSON `error`/`detail`/`msg`，避免一律吞成「内核返回 HTTP 503」）。
pub(super) fn extract_forward_error_message(code: u16, body_text: &str) -> String {
    if classify_status(code) == Some(ForwardFailure::Unauthorized) {
        return forward_failure_message(code)
            .unwrap_or_else(|| format!("内核返回 HTTP {code}"));
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(body_text) {
        for ptr in [
            "/error",
            "/error/message",
            "/detail",
            "/detail/error/message",
            "/detail/message",
            "/msg",
            "/message",
        ] {
            if let Some(msg) = extract_json_nonempty_str(val.pointer(ptr)) {
                return msg;
            }
        }
    }
    let trimmed = body_text.trim();
    if !trimmed.is_empty() && !trimmed.to_lowercase().contains("<html") {
        let snippet: String = trimmed.chars().take(200).collect();
        return format!("内核返回 HTTP {code}: {snippet}");
    }
    forward_failure_message(code).unwrap_or_else(|| format!("内核返回 HTTP {code}"))
}

pub(super) async fn read_forward_failure(resp: reqwest::Response) -> String {
    let code = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    extract_forward_error_message(code, &body)
}

/// 拉取反代自曝的上游频率限制状态（GET /api/rate_limit，code 6004 冷却与滚动用量）。
/// 老版内核无该端点时返回 Ok(null)，由前端按「数据不可用」优雅降级。
#[tauri::command]
pub async fn proxy_rate_limit(port: u16) -> Result<Option<serde_json::Value>, String> {
    let url = format!("http://127.0.0.1:{port}/api/rate_limit");
    let req = authorize(shared::local_client(8).get(&url), configured_api_key().as_deref());
    let resp = req.send().await;
    match resp {
        Ok(r) if r.status() == reqwest::StatusCode::OK => {
            let v: serde_json::Value = r.json().await.map_err(|e| e.to_string())?;
            Ok(Some(v))
        }
        // 404 = 老版内核（无此端点）→ 按「数据不可用」优雅降级。
        Ok(r) if classify_status(r.status().as_u16()) == Some(ForwardFailure::NotFound) => Ok(None),
        // ⚠️ 401 不能并进上面的降级：密钥不符时静默隐藏整张限流卡，用户只看到功能消失、
        // 无从得知该去核对密钥（旧实现即如此，等于惩罚配置了鉴权的用户）。
        Ok(r) => Err(read_forward_failure(r).await),
        Err(_) => Ok(None), // 连接层失败：内核未运行 → 按「不可用」降级
    }
}

/// 每日签到：转发 POST /api/checkin/claim 到本地反代内核（绕开 CSP connect-src 限制）。
/// 内核负责注入 X-Device-Token（与桌面端一致），这里只做透明转发。
#[tauri::command]
pub async fn proxy_checkin_claim(port: u16) -> Result<serde_json::Value, String> {
    let url = format!("http://127.0.0.1:{port}/api/checkin/claim");
    let req = authorize(shared::local_client(20).post(&url), configured_api_key().as_deref());
    let resp = req.send().await.map_err(|e| e.to_string())?;
    // 仅失败响应才报错；成功（2xx）直接解析 JSON（曾因把 200 也判为失败导致签到不可用）
    if is_failure_status(resp.status().as_u16()) {
        return Err(read_forward_failure(resp).await);
    }
    resp.json().await.map_err(|e| e.to_string())
}

/// 每日签到状态查询：转发 GET /api/checkin/status 到本地反代内核（绕开 CSP connect-src 限制）。
/// 内核返回 {ok, data:{today_checked_in, active, end_time, ...}}；失败时 ok=false + error。
#[tauri::command]
pub async fn proxy_checkin_status(port: u16) -> Result<serde_json::Value, String> {
    let url = format!("http://127.0.0.1:{port}/api/checkin/status");
    let req = authorize(shared::local_client(20).get(&url), configured_api_key().as_deref());
    let resp = req.send().await.map_err(|e| e.to_string())?;
    if is_failure_status(resp.status().as_u16()) {
        return Err(read_forward_failure(resp).await);
    }
    resp.json().await.map_err(|e| e.to_string())
}

/// 一键为全部账号签到：转发 POST /api/checkin/claim_all 到本地反代内核。
/// 多账号逐个请求上游可能耗时较长，使用 120s 客户端超时。
#[tauri::command]
pub async fn proxy_checkin_claim_all(port: u16) -> Result<serde_json::Value, String> {
    let url = format!("http://127.0.0.1:{port}/api/checkin/claim_all");
    let req = authorize(shared::local_client(120).post(&url), configured_api_key().as_deref());
    let resp = req.send().await.map_err(|e| e.to_string())?;
    if is_failure_status(resp.status().as_u16()) {
        return Err(read_forward_failure(resp).await);
    }
    resp.json().await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarded_requests_carry_authorization_when_key_configured() {
        // 回归（2026-09-16 审计）：proxy_rate_limit / proxy_checkin_* / proxy_test_chat
        // 向本机内核转发时不带 Authorization，而内核 _check_auth 在密钥非空时强制校验
        // → 用户配置客户端密钥（或开启局域网）后连通性测试 401、限流卡片静默消失。
        // 密钥归一化：去空白；空串/纯空白 = 未配置（此时不发 Authorization，回环默认放行）。
        assert_eq!(api_key_of("  abc123  ").as_deref(), Some("abc123"));
        assert_eq!(api_key_of(""), None);
        assert_eq!(api_key_of("   "), None);
        assert_eq!(api_key_of("\t\n"), None);
    }

    #[test]
    fn success_status_is_never_classified_as_failure() {
        // 回归：曾把「任何 HTTP 码」都塞进 ForwardFailure（一个纯失败枚举），调用方再
        // `if let Some(msg) = forward_failure_message(...) { return Err(msg) }` —— 于是
        // HTTP 200 也被判成失败，签到直接不可用（前端 toast「签到请求失败: 内核返回 HTTP 200」）。
        // 2xx 一律不得产生失败分级/失败文案。
        for code in [200u16, 201, 202, 204, 299] {
            assert!(
                !is_failure_status(code),
                "HTTP {code} 是成功状态，不得被判为失败"
            );
            assert_eq!(
                forward_failure_message(code),
                None,
                "HTTP {code} 不得产生失败文案（会当成 Err 抛给前端）"
            );
        }
    }

    #[test]
    fn failure_statuses_still_classified_and_actionable() {
        // 反向保障：真正的失败仍要能被识别，且 401 给出可操作提示
        for code in [400u16, 401, 403, 404, 500, 502, 503] {
            assert!(is_failure_status(code), "HTTP {code} 应被判为失败");
        }
        // 401 的文案必须点明「密钥」与去哪个界面处理，否则用户无从下手
        let m401 = forward_failure_message(401).expect("401 应给出可操作提示");
        assert!(m401.contains("密钥"), "401 文案应提到密钥：{m401}");
        assert!(m401.contains("服务设置"), "401 文案应指明去「服务设置」：{m401}");
        let m500 = forward_failure_message(500).expect("500 应有提示");
        assert!(m500.contains("500"), "500 文案应含状态码：{m500}");
    }

    #[test]
    fn api_key_resolution_matches_documented_precedence() {
        // 密钥优先级（AGENTS.md 明示且有既有测试锁定）：GUI 显式配置 > 继承环境变量 > 无鉴权。
        // 内核真源是 WORKBUDDY2API_KEY（`--api-key` 缺省时读取 env_compat_sidecar("KEY")），
        // 且 GUI 在密钥为空时**不清除**父进程环境变量 → 「GUI 里没填密钥却要求鉴权」是既有语义。
        // 若只读 GUI 配置，这条路径下转发命令仍会 401 —— 与已修复的同类缺陷同源。
        // GUI 配置胜出（即便环境也设了）
        assert_eq!(
            resolve_api_key("gui-key", Some("env-key".to_string())).as_deref(),
            Some("gui-key")
        );
        // GUI 留空 → 回退继承的环境变量（含项目改名前的旧名）
        assert_eq!(
            resolve_api_key("", Some("env-key".to_string())).as_deref(),
            Some("env-key")
        );
        assert_eq!(resolve_api_key("   ", Some("env-key".to_string())).as_deref(), Some("env-key"));
        // 两者皆空 → 不鉴权（回环默认放行）
        assert_eq!(resolve_api_key("", None), None);
        assert_eq!(resolve_api_key("  ", Some("  ".to_string())), None);
    }

    #[test]
    fn forward_failure_distinguishes_auth_from_missing_endpoint() {
        // 401 与 404 语义不同：前者要提示用户核对密钥，后者是「老版内核无此端点」优雅降级。
        // 旧实现把两者一起吞成 Ok(None)，用户只看到功能消失而无法判断该做什么。
        assert_eq!(classify_status(401), Some(ForwardFailure::Unauthorized));
        assert_eq!(classify_status(403), Some(ForwardFailure::Unauthorized));
        assert_eq!(classify_status(404), Some(ForwardFailure::NotFound));
        assert_eq!(classify_status(500), Some(ForwardFailure::Other(500)));
        // 成功状态不得产生失败分级（否则会被当成 Err 抛给前端）
        assert_eq!(classify_status(200), None);
    }

    #[test]
    fn extract_forward_error_message_unwraps_kernel_503_json_instead_of_opaque_status() {
        // 回归：内核 503 JSON 带了清晰 `error` 文案（如上游 401/revoked），Rust 端不能吞掉正文只报「内核返回 HTTP 503」
        let extracted = extract_forward_error_message(
            503,
            r#"{"ok":false,"error":"账号登录态已失效，自动刷新失败（kind=revoked），请重新网页授权登录","auth_invalid":true}"#,
        );
        assert!(extracted.contains("kind=revoked"));
        assert!(extracted.contains("重新网页授权登录"));
        assert!(!extracted.contains("内核返回 HTTP 503"));

        // detail / nested error.message 也应正确解包
        assert_eq!(
            extract_forward_error_message(502, r#"{"detail":{"error":{"message":"bad upstream"}}}"#),
            "bad upstream"
        );
        // 客户端 API Key 401 必须保留「服务设置 / 密钥」提示，不得被通用 JSON 覆盖
        let m401 = extract_forward_error_message(401, r#"{"detail":{"error":{"message":"invalid api key"}}}"#);
        assert!(m401.contains("密钥") && m401.contains("服务设置"));
        // 空响应或纯 HTML 回退到「内核返回 HTTP {code}」
        assert_eq!(extract_forward_error_message(503, ""), "内核返回 HTTP 503");
        assert_eq!(
            extract_forward_error_message(503, "<html><body>503 Service Unavailable</body></html>"),
            "内核返回 HTTP 503"
        );
    }
}

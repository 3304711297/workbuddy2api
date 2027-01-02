//! Shared upstream request preparation, URL routing, pacer syncing, and RAII probe guard.

use crate::auth::user_agent_for;
use crate::media::{inline_remote_images, DEFAULT_MAX_IMAGE_BYTES};
use crate::pacer::RequestPacer;
use crate::rotator::RateLimitStore;
use crate::storage::{truncate_text, StorageService};
use reqwest::header::HeaderMap;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
use wb2a_protocol::anthropic::req::strip_anthropic_sidecar;
use wb2a_protocol::chat::{
    ensure_deepseek_system_padding, ensure_intl_system, harden_tools_schema,
    normalize_message_content, repack_tool_result_blocks,
};
use wb2a_protocol::desensitize::desensitize_body;
use wb2a_protocol::thinking::{backfill_reasoning_content, inject_thinking};
use wb2a_types::accounts::{is_intl_domain, UPSTREAM_BASE_CN, UPSTREAM_BASE_INTL};
use wb2a_types::models::{normalize_model_name, MODEL_MAP, PASSTHROUGH_BODY_KEYS};

pub const UPSTREAM_CHAT_PATH: &str = "/v2/chat/completions";
pub const BLANK_REFUSAL_MAX_CHARS: usize = 200;
pub const BLANK_REFUSAL_MAX_RETRIES: usize = 1;
pub const NON_SSE_PROBE_MAX_CHARS: usize = 32768;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ProtocolKind {
    OpenAi,
    Anthropic,
    Responses,
}

#[derive(Clone, Debug)]
pub struct KernelUpstreamConfig {
    pub upstream_override: Option<String>,
    pub ua_override: Option<String>,
    pub max_image_bytes: usize,
    pub desensitize: bool,
    pub strip_empty_delta: bool,
    pub coalesce_reasoning: bool,
    pub failover_jitter: bool,
    pub repair_stream_tools: bool,
    pub optimize_context: bool,
    pub read_timeout_secs: f64,
}

impl Default for KernelUpstreamConfig {
    fn default() -> Self {
        Self {
            upstream_override: None,
            ua_override: None,
            max_image_bytes: DEFAULT_MAX_IMAGE_BYTES,
            desensitize: true,
            strip_empty_delta: true,
            coalesce_reasoning: true,
            failover_jitter: true,
            repair_stream_tools: true,
            optimize_context: false,
            read_timeout_secs: 300.0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PreparedRequest {
    pub body: Value,
    pub model_name: String,
    pub mapped_model: String,
    pub has_tools: bool,
    pub is_fast_mode: bool,
    pub tool_names: Vec<String>,
}

pub fn direct_http_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().no_proxy()
}

pub fn build_direct_http_client(timeout: Duration) -> reqwest::Client {
    direct_http_client_builder()
        .timeout(timeout)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

pub fn build_streaming_http_client(read_timeout_secs: f64) -> reqwest::Client {
    let read_secs = if read_timeout_secs.is_finite() && read_timeout_secs >= 1.0 {
        read_timeout_secs
    } else {
        300.0
    };
    direct_http_client_builder()
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs_f64(read_secs))
        .pool_max_idle_per_host(32)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

pub fn short_rid() -> String {
    let hex = Uuid::new_v4().simple().to_string();
    hex.chars().take(8).collect()
}

pub fn map_model(model_name: &str) -> String {
    MODEL_MAP
        .iter()
        .find(|(k, _)| *k == model_name)
        .map(|(_, v)| (*v).to_owned())
        .unwrap_or_else(|| model_name.to_owned())
}

pub fn detect_fast_mode(payload: &Value, raw_body: Option<&Value>) -> bool {
    let st = payload.get("service_tier").and_then(Value::as_str);
    if matches!(st, Some("priority" | "fast")) {
        return true;
    }
    if payload.get("speed").and_then(Value::as_str) == Some("fast") {
        return true;
    }
    if payload.get("fast_mode").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if let Some(raw) = raw_body {
        if raw.get("speed").and_then(Value::as_str) == Some("fast") {
            return true;
        }
    }
    false
}

pub fn apply_custom_model_settings(
    body: &mut Value,
    storage: &StorageService,
    model_name: &str,
    mapped_model: &str,
) {
    let user_settings = storage.load_model_settings(false);
    let Some(custom_cfg) = user_settings
        .get(model_name)
        .or_else(|| user_settings.get(mapped_model))
        .and_then(Value::as_object)
    else {
        return;
    };
    let Some(obj) = body.as_object_mut() else {
        return;
    };

    if let Some(effort) = custom_cfg
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if effort == "disable" {
            obj.remove("reasoning_effort");
            obj.insert("chat_template_kwargs".into(), json!({ "enable_thinking": false }));
        } else {
            obj.insert("reasoning_effort".into(), Value::String(effort.to_owned()));
            if !obj.contains_key("chat_template_kwargs") {
                obj.insert("chat_template_kwargs".into(), json!({ "enable_thinking": true }));
            }
        }
    }

    if let Some(ctx) = custom_cfg.get("context_window").and_then(Value::as_i64) {
        if !custom_cfg["context_window"].is_boolean() && ctx > 0 && !obj.contains_key("max_tokens") {
            obj.insert("max_tokens".into(), json!(ctx.min(64000)));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn prepare_outbound_body(
    payload: &Value,
    raw_body: Option<&Value>,
    requested_model_raw: Option<&str>,
    out_limit: Option<i64>,
    strip_sidecar: bool,
    cfg: &KernelUpstreamConfig,
    storage: &StorageService,
) -> PreparedRequest {
    let mut map = Map::new();
    if let Some(src) = payload.as_object() {
        for key in PASSTHROUGH_BODY_KEYS {
            if let Some(val) = src.get(*key) {
                map.insert((*key).to_owned(), val.clone());
            }
        }
    }
    if let Some(limit) = out_limit {
        map.insert("max_tokens".into(), json!(limit));
    }

    let tool_names: Vec<String> = map
        .get("tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    t.as_object()?
                        .get("function")?
                        .as_object()?
                        .get("name")?
                        .as_str()
                        .map(ToOwned::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    let has_tools = map
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());

    if let Some(tools) = map.get("tools").filter(|t| t.as_array().is_some_and(|a| !a.is_empty())) {
        let hardened = harden_tools_schema(tools);
        map.insert("tools".into(), hardened);
    }

    if let Some(msgs) = map.get_mut("messages") {
        let ua = user_agent_for(None, cfg.ua_override.as_deref());
        inline_remote_images(msgs, cfg.max_image_bytes, &ua, Some(storage)).await;
        if strip_sidecar {
            *msgs = strip_anthropic_sidecar(msgs);
        }
        if let Some(arr) = msgs.as_array_mut() {
            repack_tool_result_blocks(arr);
            normalize_message_content(arr);
        }
    }

    map.insert("stream".into(), Value::Bool(true));
    if !map.contains_key("stream_options") {
        map.insert("stream_options".into(), json!({ "include_usage": true }));
    }

    let mut body = Value::Object(map);
    if cfg.desensitize {
        body = desensitize_body(&body, &["system", "assistant"]);
    }

    let model_name = normalize_model_name(requested_model_raw);
    let mut mapped_model = map_model(&model_name);
    let is_fast_mode = detect_fast_mode(payload, raw_body);
    if is_fast_mode && matches!(mapped_model.as_str(), "auto" | "default" | "default-model") {
        mapped_model = "fast-model".to_owned();
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("model".into(), Value::String(mapped_model.clone()));
    }

    inject_thinking(&mut body);
    backfill_reasoning_content(&mut body);
    apply_custom_model_settings(&mut body, storage, &model_name, &mapped_model);
    let pad_deepseek = storage
        .load_app_settings(false)
        .get("deepseek_pad_system")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if pad_deepseek {
        ensure_deepseek_system_padding(&mut body, &mapped_model);
    }

    PreparedRequest {
        body,
        model_name,
        mapped_model,
        has_tools,
        is_fast_mode,
        tool_names,
    }
}

pub fn resolve_upstream_url(upstream_override: Option<&str>, headers: &HeaderMap) -> String {
    if let Some(ov) = upstream_override.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(parsed) = url::Url::parse(ov) {
            if parsed.path().is_empty() || parsed.path() == "/" {
                return format!("{}{}", ov.trim_end_matches('/'), UPSTREAM_CHAT_PATH);
            }
        }
        return ov.to_owned();
    }
    let domain = headers
        .get("x-domain")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let base = if is_intl_domain(domain) {
        UPSTREAM_BASE_INTL
    } else {
        UPSTREAM_BASE_CN
    };
    format!("{base}{UPSTREAM_CHAT_PATH}")
}

pub fn ensure_intl_system_for_headers(body: &mut Value, headers: &HeaderMap) {
    let domain = headers
        .get("x-domain")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    ensure_intl_system(body, domain);
}

/// Derive a deterministic UUID-shaped `X-Conversation-ID` from the first `user` message.
/// Stateless (no unbounded session map) so multi-turn conversations stay sticky across restarts.
pub fn derive_conversation_id(body: &Value) -> Option<String> {
    let msgs = body.get("messages").and_then(Value::as_array)?;
    let first_user = msgs
        .iter()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))?;
    let content = first_user.get("content")?;
    let sig_input = match content {
        Value::String(s) => s.trim().to_owned(),
        Value::Array(parts) => {
            let mut buf = String::new();
            for p in parts {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    buf.push_str(t.trim());
                } else if let Some(tp) = p.get("type").and_then(Value::as_str) {
                    let digest = wb2a_atrest::sha256_bytes(p.to_string().as_bytes());
                    buf.push_str(&format!("[{tp}:{:02x}{:02x}{:02x}{:02x}]", digest[0], digest[1], digest[2], digest[3]));
                }
            }
            buf
        }
        other => other.to_string(),
    };
    if sig_input.is_empty() {
        return None;
    }
    let d = wb2a_atrest::sha256_bytes(format!("wb2a-conv:{sig_input}").as_bytes());
    Some(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        d[0], d[1], d[2], d[3],
        d[4], d[5],
        d[6] & 0x0f, d[7],
        (d[8] & 0x3f) | 0x80, d[9],
        d[10], d[11], d[12], d[13], d[14], d[15]
    ))
}

/// Ensure outbound headers carry `x-conversation-id` when absent (guards against gray `11-128`).
pub fn ensure_conversation_id_header(headers: &mut HeaderMap, body: &Value) {
    if headers.contains_key("x-conversation-id") {
        return;
    }
    if let Some(cid) = derive_conversation_id(body) {
        if let Ok(hv) = reqwest::header::HeaderValue::from_str(&cid) {
            headers.insert(reqwest::header::HeaderName::from_static("x-conversation-id"), hv);
        }
    }
}

pub fn last_user_text(messages: &[Value]) -> String {
    for msg in messages.iter().rev() {
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(content) = msg.get("content") else {
            return String::new();
        };
        if let Some(s) = content.as_str() {
            return s.to_owned();
        }
        if let Some(arr) = content.as_array() {
            for blk in arr {
                if blk.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(t) = blk.get("text").and_then(Value::as_str) {
                        return t.to_owned();
                    }
                }
            }
            return String::new();
        }
        return content.to_string();
    }
    String::new()
}

pub fn snapshot_excerpt(collected: &Value) -> Option<String> {
    if let Some(choices) = collected.get("choices").and_then(Value::as_array) {
        if let Some(msg) = choices.first().and_then(|c| c.get("message")).and_then(Value::as_object) {
            let text = msg
                .get("content")
                .or_else(|| msg.get("reasoning_content"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !text.is_empty() {
                return Some(truncate_text(text, 4000));
            }
        }
    }
    Some(truncate_text(&collected.to_string(), 4000))
}

pub fn sync_pacer_from_settings(pacer: &RequestPacer, storage: &StorageService) {
    let disk = storage.load_app_settings(false);
    let iv = disk.get("pacer_min_interval_ms").and_then(|v| {
        if v.is_boolean() {
            None
        } else {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                .filter(|f| f.is_finite())
                .map(|f| f.max(0.0))
        }
    });
    let bm = match disk.get("pacer_by_model") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        _ => true,
    };
    pacer.sync_limits(iv, Some(bm));
}

/// RAII probe release guard: guarantees Half-Open probe slot release on completion, error, or task drop.
pub struct ProbeGuard {
    store: Arc<RateLimitStore>,
    model: String,
    probe_uid: Option<String>,
}

impl ProbeGuard {
    pub fn new(store: Arc<RateLimitStore>, model: String, uid: &str, acquired: bool) -> Self {
        Self {
            store,
            model,
            probe_uid: acquired.then(|| uid.to_owned()),
        }
    }
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if let Some(ref uid) = self.probe_uid {
            self.store.release_probe(uid, &self.model);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::KernelPaths;

    #[tokio::test]
    async fn prepare_outbound_body_drops_unsupported_responses_and_cli_keys() {
        let dir = std::env::temp_dir().join(format!("wb2a_prep_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let storage = StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        });
        let payload = json!({
            "model": "gpt-5",
            "messages": [{ "role": "user", "content": "hi" }],
            "store": true,
            "prompt_cache_retention": "24h",
            "extra_vars": { "trace": "t1" },
            "verbosity": "low",
            "reasoning_summary": "concise"
        });
        let prep = prepare_outbound_body(
            &payload,
            Some(&payload),
            Some("gpt-5"),
            Some(512),
            false,
            &KernelUpstreamConfig::default(),
            &storage,
        )
        .await;
        let obj = prep.body.as_object().unwrap();
        assert!(!obj.contains_key("store"));
        assert!(!obj.contains_key("prompt_cache_retention"));
        assert!(!obj.contains_key("extra_vars"));
        assert_eq!(obj.get("verbosity").and_then(Value::as_str), Some("low"));
        assert_eq!(obj.get("reasoning_summary").and_then(Value::as_str), Some("concise"));
        assert_eq!(obj.get("max_tokens").and_then(Value::as_i64), Some(512));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn prepare_outbound_body_normalizes_null_missing_and_empty_array_content() {
        let dir = std::env::temp_dir().join(format!("wb2a_norm_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let storage = StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        });
        let payload = json!({
            "model": "glm-5.3",
            "messages": [
                { "role": "user", "content": null },
                { "role": "assistant" },
                { "role": "user", "content": [] },
                { "role": "user", "content": [{ "type": "text", "text": "keep" }] }
            ]
        });
        let prep = prepare_outbound_body(
            &payload,
            Some(&payload),
            Some("glm-5.3"),
            None,
            false,
            &KernelUpstreamConfig::default(),
            &storage,
        )
        .await;
        let msgs = prep.body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["content"], json!(""));
        assert_eq!(msgs[1]["content"], json!(""));
        assert_eq!(msgs[2]["content"], json!(""));
        assert_eq!(msgs[3]["content"], json!([{ "type": "text", "text": "keep" }]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn prepare_outbound_body_pads_deepseek_only_when_toggle_enabled_and_skips_intl_fallback() {
        let dir = std::env::temp_dir().join(format!("wb2a_dspad_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let storage = StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        });
        let payload = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [{ "role": "user", "content": "Hi" }]
        });

        // Default (settings.json missing -> disabled)
        let off = prepare_outbound_body(
            &payload,
            Some(&payload),
            Some("deepseek-v4.1-flash"),
            None,
            false,
            &KernelUpstreamConfig::default(),
            &storage,
        )
        .await;
        assert_eq!(off.body["messages"].as_array().unwrap().len(), 1);

        // Hot-reload enabled
        std::fs::write(dir.join("settings.json"), r#"{"deepseek_pad_system":true}"#).unwrap();
        let mut on = prepare_outbound_body(
            &payload,
            Some(&payload),
            Some("deepseek-v4.1-flash"),
            None,
            false,
            &KernelUpstreamConfig::default(),
            &storage,
        )
        .await;
        let mut intl_headers = HeaderMap::new();
        intl_headers.insert("x-domain", "www.workbuddy.ai".parse().unwrap());
        ensure_intl_system_for_headers(&mut on.body, &intl_headers);
        let msgs = on.body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], json!("system"));
        assert_eq!(
            msgs[0]["content"],
            json!(wb2a_protocol::chat::DEEPSEEK_SYSTEM_PAD)
        );
        assert_eq!(msgs[1]["content"], json!("Hi"));

        // Unaffected model stays untouched even when toggle is enabled
        let pro_payload = json!({
            "model": "deepseek-v4-pro",
            "messages": [{ "role": "user", "content": "Hi" }]
        });
        let pro = prepare_outbound_body(
            &pro_payload,
            Some(&pro_payload),
            Some("deepseek-v4-pro"),
            None,
            false,
            &KernelUpstreamConfig::default(),
            &storage,
        )
        .await;
        assert_eq!(pro.body["messages"].as_array().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn derive_conversation_id_is_deterministic_and_multimodal_stable() {
        let b1 = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "hello world" }
            ]
        });
        let b2 = json!({
            "messages": [
                { "role": "user", "content": "hello world" },
                { "role": "assistant", "content": "hi" },
                { "role": "user", "content": "follow up" }
            ]
        });
        let c1 = derive_conversation_id(&b1).expect("cid");
        let c2 = derive_conversation_id(&b2).expect("cid");
        assert_eq!(c1, c2, "same first user turn must share conversation id");
        assert_eq!(c1.len(), 36);
        assert_eq!(c1.chars().nth(14), Some('4'));

        let mut hdrs = HeaderMap::new();
        ensure_conversation_id_header(&mut hdrs, &b1);
        assert_eq!(hdrs.get("x-conversation-id").unwrap().to_str().unwrap(), c1);

        let custom = HeaderMap::from_iter([(
            reqwest::header::HeaderName::from_static("x-conversation-id"),
            reqwest::header::HeaderValue::from_static("client-supplied-id"),
        )]);
        let mut h2 = custom.clone();
        ensure_conversation_id_header(&mut h2, &b1);
        assert_eq!(h2.get("x-conversation-id").unwrap(), "client-supplied-id");

        let img = json!({
            "messages": [{
                "role": "user",
                "content": [{ "type": "image_url", "image_url": { "url": "data:image/png;base64,AA==" } }]
            }]
        });
        let img_cid = derive_conversation_id(&img).expect("multimodal cid");
        assert_eq!(img_cid.len(), 36);
    }
}

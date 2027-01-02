//! Credential header synthesis, auth readiness checks, and refresh diagnostics.

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use std::path::{Path, PathBuf};
use wb2a_types::accounts::{is_intl_domain, upstream_base_for, UPSTREAM_BASE_INTL};
use wb2a_types::fs_util::{env_compat_sidecar, read_text_strip_bom};

use crate::storage::{now_epoch_ms, sanitize_log_text, truncate_text, KernelPaths};

const DEFAULT_DOMAIN: &str = "www.codebuddy.cn";
const INTL_DOMAIN: &str = "www.workbuddy.ai";
const DEFAULT_UA_CN: &str = "CLI/2.185.0 CodeBuddy/2.185.0";
const DEFAULT_UA_INTL: &str = "WorkBuddy/5.13.4 WorkBuddy AI/5.13.4 CLI/2.185.0";

pub fn user_agent_for(domain: Option<&str>, ua_override: Option<&str>) -> String {
    if let Some(ov) = ua_override.map(str::trim).filter(|s| !s.is_empty()) {
        return ov.to_owned();
    }
    if let Some(env_ua) = env_compat_sidecar("USER_AGENT") {
        let trimmed = env_ua.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if domain.is_some_and(is_intl_domain) {
        DEFAULT_UA_INTL.to_owned()
    } else {
        DEFAULT_UA_CN.to_owned()
    }
}

/// Whether `X-Device-Token` should be sent for the account's realm.
/// CN accounts always attempt to attach the device token; Intl accounts require explicit opt-in.
pub fn should_send_device_token(auth: &Value, device_token_intl: bool) -> bool {
    if upstream_base_for(auth) == UPSTREAM_BASE_INTL {
        device_token_intl
    } else {
        true
    }
}

/// Select the matching Turing SDK variant for the account's domain (never mix domestic/overseas).
pub fn sdk_variant_for(auth: &Value) -> crate::turing::SdkVariant {
    if upstream_base_for(auth) == UPSTREAM_BASE_INTL {
        crate::turing::SdkVariant::Overseas
    } else {
        crate::turing::SdkVariant::Domestic
    }
}

/// Build the full upstream request header map for CN/Global accounts.
pub fn build_upstream_headers(
    auth: &Value,
    account: &Value,
    ua_override: Option<&str>,
    device_token: Option<&str>,
) -> HeaderMap {
    let base = upstream_base_for(auth);
    let intl = base == UPSTREAM_BASE_INTL;
    let domain = auth
        .get("domain")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(if intl { INTL_DOMAIN } else { DEFAULT_DOMAIN });
    let ua = user_agent_for(Some(domain), ua_override);
    let access_tok = auth.get("accessToken").and_then(Value::as_str).unwrap_or("");
    let uid = account.get("uid").and_then(Value::as_str).unwrap_or("");
    let ent = account.get("enterpriseId").and_then(Value::as_str).unwrap_or("");

    let mut map = HeaderMap::new();
    let insert = |m: &mut HeaderMap, k: &'static str, v: &str| {
        if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            m.insert(hn, hv);
        }
    };
    insert(&mut map, "content-type", "application/json");
    insert(&mut map, "accept", "application/json");
    insert(&mut map, "authorization", &format!("Bearer {access_tok}"));
    insert(&mut map, "x-user-id", uid);
    insert(&mut map, "x-domain", domain);
    insert(&mut map, "user-agent", &ua);
    if intl {
        let conv_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().simple().to_string();
        let msg_id = uuid::Uuid::new_v4().simple().to_string();
        insert(&mut map, "x-no-enterprise-id", "1");
        insert(&mut map, "origin", UPSTREAM_BASE_INTL);
        insert(&mut map, "referer", &format!("{UPSTREAM_BASE_INTL}/"));
        // workbuddy.ai channel verification requires this minimal 3-header pair (otherwise 400/11128).
        insert(&mut map, "x-conversation-id", &conv_id);
        insert(&mut map, "x-conversation-request-id", &turn_id);
        insert(&mut map, "x-conversation-message-id", &msg_id);
    } else {
        insert(&mut map, "x-enterprise-id", ent);
        insert(&mut map, "x-tenant-id", ent);
    }
    if let Some(dev_tok) = device_token.filter(|s| !s.is_empty()) {
        insert(&mut map, "x-device-token", dev_tok);
    }
    map
}

/// Build token-refresh request headers, adding `x-refresh-token` and `x-auth-refresh-source`.
pub fn build_refresh_headers(
    auth: &Value,
    account: &Value,
    refresh_token: &str,
    ua_override: Option<&str>,
    device_token: Option<&str>,
) -> HeaderMap {
    let mut headers = build_upstream_headers(auth, account, ua_override, device_token);
    if let Ok(hv) = HeaderValue::from_str(refresh_token) {
        headers.insert("x-refresh-token", hv);
    }
    headers.insert("x-auth-refresh-source", HeaderValue::from_static("plugin"));
    headers
}

pub fn auth_is_expired(auth: &Value) -> bool {
    let expires_at = auth.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
    (now_epoch_ms() as f64) >= (expires_at - 60_000.0)
}

pub fn auth_still_valid_now(auth: &Value) -> bool {
    let Some(map) = auth.as_object() else {
        return false;
    };
    let has_tok = map
        .get("token")
        .or_else(|| map.get("accessToken"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if !has_tok {
        return false;
    }
    let exp_ms = map.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
    exp_ms > (now_epoch_ms() as f64)
}

pub fn credential_readiness(session: &Value) -> u8 {
    let Some(auth) = session.get("auth").filter(|v| v.as_object().is_some_and(|m| !m.is_empty())) else {
        return 1;
    };
    if session_has_encrypted_envelope(session) {
        return 2;
    }
    if auth.get("invalidReason").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
        return 2;
    }
    let has_tok = auth
        .get("token")
        .or_else(|| auth.get("accessToken"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if has_tok && !auth_is_expired(auth) {
        return 0;
    }
    let has_rt = auth
        .get("refreshToken")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if has_rt {
        let ref_exp = auth
            .get("refreshExpiresAt")
            .or_else(|| auth.get("refresh_expires_at"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if ref_exp > 0.0 && (now_epoch_ms() as f64) >= ref_exp {
            return 2;
        }
        return 1;
    }
    2
}

/// Returns `true` when any auth secret field is still an undecrypted `$wbEncrypted` envelope.
pub fn session_has_encrypted_envelope(session: &Value) -> bool {
    let Some(auth) = session.get("auth").and_then(Value::as_object) else {
        return false;
    };
    ["accessToken", "token", "refreshToken"]
        .iter()
        .any(|k| auth.get(*k).is_some_and(wb2a_atrest::is_envelope))
}

/// Unified validation rule for both manual (Tauri) and background (kernel) token refreshes.
/// Requires HTTP 2xx, `code == 0`, JSON object `data`, and non-empty `accessToken`/`token`.
pub fn validate_refresh_response(
    status: u16,
    body: &Value,
) -> Result<&serde_json::Map<String, Value>, &'static str> {
    if !(200..300).contains(&status) {
        return Err("刷新响应 HTTP 状态非 2xx");
    }
    if body.get("code").and_then(Value::as_i64) != Some(0) {
        return Err("刷新响应业务码非 0");
    }
    let Some(data_obj) = body.get("data").and_then(Value::as_object) else {
        return Err("刷新响应缺少有效 data 对象");
    };
    let has_token = data_obj
        .get("accessToken")
        .or_else(|| data_obj.get("token"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_token {
        return Err("刷新响应缺少有效 accessToken");
    }
    Ok(data_obj)
}

pub fn is_valid_auth_json(path: &Path) -> bool {
    let Ok(raw) = read_text_strip_bom(path) else {
        return false;
    };
    let trimmed = raw.trim();
    if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
        return false;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    map.contains_key("auth") || map.contains_key("accessToken") || map.contains_key("token")
}

pub fn find_auth_file(paths: &KernelPaths) -> Option<PathBuf> {
    for d in &paths.auth_dirs {
        if !d.is_dir() {
            continue;
        }
        let desktop_info = d.join("workbuddy-desktop.info");
        if desktop_info.is_file() && is_valid_auth_json(&desktop_info) {
            return Some(desktop_info);
        }
        if let Ok(entries) = std::fs::read_dir(d) {
            let mut info_files: Vec<(std::time::SystemTime, PathBuf)> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("info"))
                .map(|p| {
                    let mtime = std::fs::metadata(&p)
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::UNIX_EPOCH);
                    (mtime, p)
                })
                .collect();
            // Newest valid backup first; tie-break deterministically by path ascending.
            info_files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            for (_, f) in info_files {
                let name = f.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if name.starts_with('.') || name.starts_with('_') || name.ends_with(".tmp") || name.ends_with(".bak") {
                    continue;
                }
                if is_valid_auth_json(&f) {
                    return Some(f);
                }
            }
        }
    }
    None
}

pub(super) fn session_token_fp(sess: &Value) -> (String, String) {
    let Some(auth) = sess.get("auth").and_then(Value::as_object) else {
        return (String::new(), String::new());
    };
    let at_val = auth.get("accessToken").or_else(|| auth.get("token"));
    let rt_val = auth.get("refreshToken");
    let fmt = |v: Option<&Value>| match v {
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
        None => String::new(),
    };
    (fmt(at_val), fmt(rt_val))
}

pub(super) fn refresh_dead_kind(data: &Value) -> &'static str {
    let text = match data {
        Value::String(s) => s.to_ascii_lowercase(),
        other => serde_json::to_string(other).unwrap_or_default().to_ascii_lowercase(),
    };
    for (needle, kind) in [
        ("revoked", "revoked"),
        ("expired", "expired"),
        ("invalid_grant", "invalid_grant"),
        ("12153", "12153"),
        ("<html", "gateway_html"),
    ] {
        if text.contains(needle) {
            return kind;
        }
    }
    if data.is_string() { "non_json" } else { "unknown" }
}

pub(super) fn is_definitive_refresh_dead(status: u16, data: &Value) -> bool {
    if status >= 500 {
        return false;
    }
    let Some(map) = data.as_object() else {
        return false;
    };
    if map.get("code").and_then(Value::as_i64) == Some(0) && map.get("data").is_some() {
        return false;
    }
    let kind = refresh_dead_kind(data);
    matches!(kind, "revoked" | "expired" | "invalid_grant" | "12153") || status == 401
}

pub(super) fn is_refresh_failure_fatal(status: u16, kind: &str) -> bool {
    status < 500
        && (matches!(status, 400 | 401 | 403)
            || matches!(kind, "revoked" | "expired" | "invalid_grant" | "12153"))
}

pub fn format_www_authenticate_suffix(headers: &HeaderMap) -> String {
    let Some(raw) = headers
        .get(reqwest::header::WWW_AUTHENTICATE)
        .and_then(|v| v.to_str().ok())
    else {
        return String::new();
    };
    let normalized = raw.replace('\r', " ");
    let cleaned = truncate_text(&normalized, 160);
    if cleaned.is_empty() {
        String::new()
    } else {
        format!(" (WWW-Authenticate: {cleaned})")
    }
}

pub(super) fn refresh_failure_detail(status: u16, data: &Value) -> String {
    let kind = refresh_dead_kind(data);
    if let Some(map) = data.as_object() {
        let code = map.get("code").map(|v| v.to_string()).unwrap_or_else(|| "None".into());
        let msg = map
            .get("msg")
            .and_then(Value::as_str)
            .map(|s| truncate_text(&sanitize_log_text(s), 160))
            .unwrap_or_else(|| truncate_text(&sanitize_log_text(&data.to_string()), 160));
        format!("HTTP {status}，code={code}，kind={kind}：{msg}")
    } else {
        let shape = if data.is_string() { "非 JSON 响应" } else { "响应不是 JSON 对象" };
        let raw = truncate_text(&sanitize_log_text(&data.to_string()), 120);
        format!("HTTP {status}，kind={kind}（{shape}）：{raw}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};
    use uuid::Uuid;

    #[test]
    fn find_auth_file_prefers_desktop_info_and_sorts_backups_by_newest_mtime() {
        let dir = std::env::temp_dir().join(format!("wb2a_auth_info_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let older = dir.join("aaa-older.info");
        let newer = dir.join("zzz-newer.info");
        std::fs::write(&older, r#"{"accessToken":"old"}"#).unwrap();
        std::fs::write(&newer, r#"{"accessToken":"new"}"#).unwrap();

        let t_old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t_new = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_001_000);
        std::fs::File::options().write(true).open(&older).unwrap().set_modified(t_old).unwrap();
        std::fs::File::options().write(true).open(&newer).unwrap().set_modified(t_new).unwrap();

        let paths = KernelPaths {
            auth_dirs: vec![dir.clone()],
            ..Default::default()
        };
        assert_eq!(find_auth_file(&paths).as_deref(), Some(newer.as_path()));

        let primary = dir.join("workbuddy-desktop.info");
        std::fs::write(&primary, r#"{"accessToken":"primary"}"#).unwrap();
        std::fs::File::options().write(true).open(&primary).unwrap().set_modified(t_old).unwrap();
        assert_eq!(find_auth_file(&paths).as_deref(), Some(primary.as_path()));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

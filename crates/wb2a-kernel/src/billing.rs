//! Upstream billing quota summary client (`GET /api/usage_summary`).

use crate::auth::{user_agent_for, CredentialManager};
use crate::storage::StorageService;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde_json::{json, Map, Value};
use std::time::Duration;
use wb2a_types::accounts::upstream_base_for;
use wb2a_types::fs_util::{acquire_cross_process_file_lock, read_text_strip_bom};
use wb2a_types::is_credit_unit;

pub const BILLING_SUMMARY_PATH: &str = "/billing/meter/get-user-resource-summary";

fn json_float(v: Option<&Value>) -> f64 {
    let Some(val) = v else {
        return 0.0;
    };
    let parsed = match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    };
    parsed.filter(|f| f.is_finite()).map(|f| f.max(0.0)).unwrap_or(0.0)
}

fn json_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// Aggregate Tencent billing summary `data` payload with explicit balance flag and expiry buckets.
pub fn parse_usage_payload(data: &Value) -> Value {
    let mut total = 0.0_f64;
    let mut remain = 0.0_f64;
    let mut used = 0.0_f64;
    let mut has_explicit_balance = false;
    let mut packages = Vec::new();
    let mut within_3d = 0.0_f64;
    let mut within_7d = 0.0_f64;
    let mut within_30d = 0.0_f64;
    let mut beyond_30d = 0.0_f64;
    let mut no_expiry = 0.0_f64;
    let now_secs = chrono::Utc::now().timestamp();

    if let Some(arr) = data.get("Packages").and_then(Value::as_array) {
        for p in arr {
            let Some(p_obj) = p.as_object() else {
                continue;
            };
            let unit_raw = p_obj
                .get("CapacityUnit")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| p_obj.get("OriginUnit").and_then(Value::as_str));
            if !is_credit_unit(unit_raw) {
                continue;
            }
            let pt = json_float(p_obj.get("CycleTotalCapacity"));
            let pr_raw = p_obj
                .get("CycleRemainCapacity")
                .or_else(|| p_obj.get("RemainCapacity"));
            if pr_raw.is_some_and(|v| {
                matches!(v, Value::Number(_) | Value::String(_))
                    && !v.as_str().is_some_and(|s| s.trim().is_empty())
            }) {
                has_explicit_balance = true;
            }
            let pr = json_float(pr_raw);
            let pu = json_float(p_obj.get("CycleUsedCapacity"));
            total += pt;
            remain += pr;
            used += pu;
            let code = p_obj
                .get("PackageCode")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("");
            let unit = unit_raw
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("credits");
            let exp_val = p_obj
                .get("ExpiredTime")
                .or_else(|| p_obj.get("ExpireTime"))
                .or_else(|| p_obj.get("EndTime"))
                .or_else(|| p_obj.get("expire_at"));
            let exp_secs = exp_val
                .map(crate::rotator::parse_expiry_timestamp)
                .unwrap_or(0);
            let expire_day = if exp_secs > 0 {
                chrono::DateTime::from_timestamp(exp_secs, 0)
                    .map(|dt| {
                        let utc8 = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
                        dt.with_timezone(&utc8).format("%Y-%m-%d").to_string()
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if pr > 0.0 {
                if exp_secs <= 0 {
                    no_expiry += pr;
                } else {
                    let days = (exp_secs - now_secs) as f64 / 86_400.0;
                    if days <= 3.0 {
                        within_3d += pr;
                    } else if days <= 7.0 {
                        within_7d += pr;
                    } else if days <= 30.0 {
                        within_30d += pr;
                    } else {
                        beyond_30d += pr;
                    }
                }
            }
            let mut pkg = json!({
                "code": code,
                "total": pt,
                "remain": pr,
                "used": pu,
                "unit": unit,
            });
            if exp_secs > 0 {
                if let Some(m) = pkg.as_object_mut() {
                    m.insert("expire_at".into(), json!(exp_secs));
                    m.insert("expire_day".into(), json!(expire_day));
                }
            }
            packages.push(pkg);
        }
    }

    json!({
        "total": total,
        "remain": remain,
        "used": used,
        "has_explicit_balance": has_explicit_balance,
        "is_paid_user": json_truthy(data.get("IsPaidUser")),
        "packages": packages,
        "expiry_buckets": {
            "within_3d": within_3d,
            "within_7d": within_7d,
            "within_30d": within_30d,
            "beyond_30d": beyond_30d,
            "no_expiry": no_expiry,
        },
    })
}

/// Query upstream billing resource summary; returns `{total, remain, used, is_paid_user, packages}` or `{error}`.
pub async fn fetch_billing_usage(
    client: &reqwest::Client,
    base_override: Option<&str>,
    access_token: &str,
    uid: &str,
    auth: Option<&Value>,
    ua_override: Option<&str>,
) -> Value {
    let auth_val = auth.unwrap_or(&Value::Null);
    let domain = auth_val.get("domain").and_then(Value::as_str);
    let ua = user_agent_for(domain, ua_override);

    let mut headers = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {access_token}")) {
        headers.insert(AUTHORIZATION, hv);
    }
    if let Ok(hv) = HeaderValue::from_str(uid) {
        headers.insert("x-user-id", hv);
    }
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Ok(hv) = HeaderValue::from_str(&ua) {
        headers.insert(USER_AGENT, hv);
    }

    let base = base_override
        .map(|s| s.trim_end_matches('/'))
        .unwrap_or_else(|| upstream_base_for(auth_val));
    let url = format!("{base}{BILLING_SUMMARY_PATH}");

    let resp = match client
        .post(&url)
        .timeout(Duration::from_secs(15))
        .headers(headers)
        .json(&json!({}))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return json!({ "error": format!("计费接口网络失败: {e}") }),
    };

    let status = resp.status().as_u16();
    if resp.status().is_redirection() {
        return json!({ "error": format!("计费接口返回意外重定向 HTTP {status}（已拒绝跟随）") });
    }
    if status == 401 {
        return json!({
            "error": "计费接口 HTTP 401（账号授权已失效，请刷新 Token 或重新网页授权登录）"
        });
    }
    if status != 200 {
        return json!({ "error": format!("计费接口 HTTP {status}") });
    }

    let body: Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => return json!({ "error": "计费接口响应非 JSON" }),
    };

    let code_ok = body.get("code").and_then(Value::as_i64) == Some(0);
    if !code_ok {
        let msg = body
            .get("msg")
            .filter(|v| json_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| body.clone());
        let msg_str = match msg {
            Value::String(s) => s,
            other => other.to_string(),
        };
        return json!({ "error": format!("积分查询失败: {msg_str}") });
    }

    let Some(data) = body.get("data").filter(|v| v.is_object()) else {
        return json!({ "error": "积分响应缺少 data 字段" });
    };
    parse_usage_payload(data)
}

fn load_active_session_fallback(storage: &StorageService) -> Result<(String, Value), String> {
    let acc_path = storage.paths().accounts_file();
    if !acc_path.is_file() {
        return Err(format!("accounts.json 不存在: {}", acc_path.display()));
    }
    let _flock = acquire_cross_process_file_lock(&acc_path)
        .map_err(|e| format!("锁定活跃账号失败: {e}"))?;
    let raw = read_text_strip_bom(&acc_path).map_err(|e| format!("读取活跃账号失败: {e}"))?;
    let cfg: Value = serde_json::from_str(&raw).map_err(|e| format!("accounts.json 解析失败: {e}"))?;
    let active_uid = cfg
        .get("active_uid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let sess = cfg
        .get("accounts")
        .and_then(Value::as_object)
        .and_then(|m| m.get(&active_uid))
        .cloned()
        .ok_or_else(|| format!("读取活跃账号失败: 缺少账号 {active_uid}"))?;
    Ok((active_uid, sess))
}

/// Build the full `GET /api/usage_summary` JSON body; errors always degrade to `{"error": ...}`.
pub async fn get_usage_summary(
    client: &reqwest::Client,
    cred: Option<&CredentialManager>,
    storage: &StorageService,
    base_override: Option<&str>,
    ua_override: Option<&str>,
) -> Value {
    let mut token = String::new();
    let mut uid = String::new();
    let mut nickname = String::new();
    let mut auth = Value::Object(Map::new());

    if let Some(c) = cred {
        let session = match c.get_active_session().await {
            Ok(s) => s,
            Err(e) => return json!({ "error": format!("读取活跃凭据失败: {e}") }),
        };
        auth = session.get("auth").cloned().unwrap_or_else(|| json!({}));
        let account = session.get("account").cloned().unwrap_or_else(|| json!({}));
        token = auth
            .get("accessToken")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        uid = account
            .get("uid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        nickname = account
            .get("nickname")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
    }

    if token.is_empty() {
        let (fallback_uid, sess) = match load_active_session_fallback(storage) {
            Ok(v) => v,
            Err(msg) => return json!({ "error": msg }),
        };
        auth = sess.get("auth").cloned().unwrap_or_else(|| json!({}));
        let account = sess.get("account").cloned().unwrap_or_else(|| json!({}));
        token = auth
            .get("accessToken")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if token.is_empty() {
            return json!({
                "error": "活跃账号缺少 accessToken（请在桌面控制台重新授权或刷新 Token）"
            });
        }
        if uid.is_empty() {
            uid = account
                .get("uid")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&fallback_uid)
                .to_owned();
        }
        nickname = account
            .get("nickname")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
    }

    let summary = fetch_billing_usage(client, base_override, &token, &uid, Some(&auth), ua_override).await;
    if summary.get("error").is_some() {
        return summary;
    }

    let mut out = Map::new();
    out.insert("uid".into(), Value::String(uid));
    out.insert("nickname".into(), Value::String(nickname));
    if let Some(map) = summary.as_object() {
        for (k, v) in map {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

/// Low-frequency probe of ONLY accounts currently in `credit_exhausted` cooldown.
/// Clears `credit_exhausted` cooldowns (never touching rate-limit or 11140 restriction holds)
/// strictly when the upstream explicitly returns balance > 0.
pub async fn recover_credit_exhausted_accounts(
    cred: &CredentialManager,
    store: &crate::rotator::RateLimitStore,
    base_override: Option<&str>,
    ua_override: Option<&str>,
    spacing: Duration,
) -> usize {
    let uids = store.credit_exhausted_uids();
    if uids.is_empty() {
        return 0;
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let (_, accounts) = cred.read_all_accounts(false);
    let mut recovered = 0usize;
    for (idx, uid) in uids.iter().enumerate() {
        if idx > 0 && !spacing.is_zero() {
            tokio::time::sleep(spacing).await;
        }
        let Some(sess) = accounts.get(uid) else {
            continue;
        };
        let auth = sess.get("auth").unwrap_or(&Value::Null);
        let token = auth
            .get("accessToken")
            .or_else(|| auth.get("token"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if token.is_empty() {
            continue;
        }
        let summary = fetch_billing_usage(&client, base_override, token, uid, Some(auth), ua_override).await;
        if summary.get("error").is_some() {
            continue;
        }
        let explicit = summary.get("has_explicit_balance").and_then(Value::as_bool) == Some(true);
        let remain = summary.get("remain").and_then(Value::as_f64).unwrap_or(0.0);
        if explicit {
            store.set_cached_balance(uid, remain);
        }
        if explicit && remain > 0.0 {
            let cleared = store.clear_credit_exhausted_for_uid(uid);
            if cleared > 0 {
                recovered += 1;
            }
        }
    }
    recovered
}

pub struct BackgroundBalanceRecovery {
    cancel: tokio_util::sync::CancellationToken,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl BackgroundBalanceRecovery {
    pub fn start(
        cred: std::sync::Arc<CredentialManager>,
        store: std::sync::Arc<crate::rotator::RateLimitStore>,
        base_override: Option<String>,
        ua_override: Option<String>,
        interval: Duration,
    ) -> Self {
        let cancel = tokio_util::sync::CancellationToken::new();
        let token = cancel.clone();
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = tokio::time::sleep(interval) => {
                        let _ = recover_credit_exhausted_accounts(
                            &cred,
                            &store,
                            base_override.as_deref(),
                            ua_override.as_deref(),
                            Duration::from_millis(800),
                        )
                        .await;
                    }
                }
            }
        });
        Self {
            cancel,
            handle: Some(handle),
        }
    }

    pub async fn stop(mut self) {
        self.cancel.cancel();
        if let Some(h) = self.handle.take() {
            let _ = h.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::CredentialManager;
    use crate::storage::KernelPaths;
    use crate::turing::TuringTokenProvider;
    use axum::routing::post;
    use axum::{http::StatusCode, Json, Router};
    use std::sync::Arc;
    use uuid::Uuid;

    #[test]
    fn parse_usage_payload_handles_string_numbers_and_invalid_values() {
        let payload = json!({
            "IsPaidUser": true,
            "Packages": [
                {
                    "PackageCode": "pkg-a",
                    "CycleTotalCapacity": "1000.5",
                    "CycleRemainCapacity": "600.25",
                    "CycleUsedCapacity": "400.25",
                    "CapacityUnit": "credits"
                },
                {
                    "PackageCode": "pkg-b",
                    "CycleTotalCapacity": "bad",
                    "CycleRemainCapacity": 50,
                    "CycleUsedCapacity": null
                },
                "ignore-non-object"
            ]
        });
        let parsed = parse_usage_payload(&payload);
        assert_eq!(parsed["is_paid_user"], true);
        assert!((parsed["total"].as_f64().unwrap() - 1000.5).abs() < 1e-6);
        assert!((parsed["remain"].as_f64().unwrap() - 650.25).abs() < 1e-6);
        assert!((parsed["used"].as_f64().unwrap() - 400.25).abs() < 1e-6);
        assert_eq!(parsed["packages"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["packages"][1]["unit"], "credits");
    }

    #[test]
    fn parse_usage_payload_excludes_non_credit_resource_point_packages() {
        let payload = json!({
            "IsPaidUser": true,
            "Packages": [
                {
                    "PackageCode": "PKG-CREDITS",
                    "CycleTotalCapacity": "500",
                    "CycleRemainCapacity": "124",
                    "CycleUsedCapacity": "376",
                    "CapacityUnit": "credits"
                },
                {
                    "PackageCode": "PKG-POINT",
                    "CycleTotalCapacity": 15000,
                    "CycleRemainCapacity": 15000,
                    "CycleUsedCapacity": 0,
                    "CapacityUnit": "point"
                },
                {
                    "PackageCode": "PKG-LEGACY-EMPTY-UNIT",
                    "CycleTotalCapacity": 100,
                    "CycleRemainCapacity": 80,
                    "CycleUsedCapacity": 20,
                    "CapacityUnit": "  "
                },
                {
                    "PackageCode": "PKG-ORIGIN-POINT",
                    "CycleTotalCapacity": 999,
                    "CycleRemainCapacity": 999,
                    "CycleUsedCapacity": 0,
                    "CapacityUnit": " ",
                    "OriginUnit": "point"
                },
                {
                    "PackageCode": "PKG-NEGATIVE-CLAMP",
                    "CycleTotalCapacity": -50,
                    "CycleRemainCapacity": -10,
                    "CycleUsedCapacity": -5,
                    "OriginUnit": "credits"
                }
            ]
        });
        let parsed = parse_usage_payload(&payload);
        assert!((parsed["total"].as_f64().unwrap() - 600.0).abs() < 1e-6);
        assert!((parsed["remain"].as_f64().unwrap() - 204.0).abs() < 1e-6);
        assert!((parsed["used"].as_f64().unwrap() - 396.0).abs() < 1e-6);
        let pkgs = parsed["packages"].as_array().unwrap();
        assert_eq!(pkgs.len(), 3);
        assert_eq!(pkgs[0]["code"], "PKG-CREDITS");
        assert_eq!(pkgs[1]["code"], "PKG-LEGACY-EMPTY-UNIT");
        assert_eq!(pkgs[1]["unit"], "credits");
        assert_eq!(pkgs[2]["code"], "PKG-NEGATIVE-CLAMP");
        assert_eq!(pkgs[2]["total"], 0.0);
        assert_eq!(pkgs[2]["remain"], 0.0);
        assert_eq!(pkgs[2]["used"], 0.0);
    }

    #[tokio::test]
    async fn usage_summary_queries_upstream_and_surfaces_401_gracefully() {
        let dir = std::env::temp_dir().join(format!("wb2a_bill_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = Router::new().route(
            BILLING_SUMMARY_PATH,
            post(|headers: axum::http::HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer bad-tok" {
                    return (StatusCode::UNAUTHORIZED, Json(json!({ "code": 401 })));
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "code": 0,
                        "data": {
                            "IsPaidUser": false,
                            "Packages": [{
                                "PackageCode": "daily",
                                "CycleTotalCapacity": "500",
                                "CycleRemainCapacity": "450",
                                "CycleUsedCapacity": "50"
                            }]
                        }
                    })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let now_ms = chrono::Utc::now().timestamp_millis() + 3_600_000;
        let acc = json!({
            "active_uid": "u1",
            "accounts": {
                "u1": {
                    "auth": { "accessToken": "good-tok", "expiresAt": now_ms },
                    "account": { "uid": "u1", "nickname": "Bob" }
                }
            }
        });
        std::fs::write(dir.join("accounts.json"), acc.to_string()).unwrap();

        let storage = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = CredentialManager::new(Arc::clone(&storage), turing, None);
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        let ok = get_usage_summary(&client, Some(&cred), &storage, Some(&base), None).await;
        assert_eq!(ok["uid"], "u1");
        assert_eq!(ok["nickname"], "Bob");
        assert_eq!(ok["remain"], 450.0);

        let unauth = fetch_billing_usage(&client, Some(&base), "bad-tok", "u1", None, None).await;
        assert!(unauth["error"].as_str().unwrap().contains("401"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_usage_payload_tracks_explicit_balance_and_expiry_buckets() {
        let missing = parse_usage_payload(&json!({
            "Packages": [{ "PackageCode": "p0", "CapacityUnit": "credits", "CycleTotalCapacity": 100 }]
        }));
        assert_eq!(missing["has_explicit_balance"], false);

        let now = chrono::Utc::now().timestamp();
        let parsed = parse_usage_payload(&json!({
            "Packages": [
                { "PackageCode": "p1", "CapacityUnit": "credits", "CycleTotalCapacity": 100, "CycleRemainCapacity": 0, "ExpiredTime": now + 86_400 },
                { "PackageCode": "p2", "CapacityUnit": "credits", "CycleTotalCapacity": 50, "CycleRemainCapacity": 20, "ExpiredTime": now + 2 * 86_400 },
                { "PackageCode": "p3", "CapacityUnit": "credits", "CycleTotalCapacity": 50, "CycleRemainCapacity": 30, "ExpiredTime": now + 5 * 86_400 },
                { "PackageCode": "p4", "CapacityUnit": "credits", "CycleTotalCapacity": 50, "CycleRemainCapacity": 40, "ExpiredTime": now + 15 * 86_400 },
                { "PackageCode": "p5", "CapacityUnit": "credits", "CycleTotalCapacity": 50, "CycleRemainCapacity": 50, "ExpiredTime": now + 60 * 86_400 },
                { "PackageCode": "p6", "CapacityUnit": "credits", "CycleTotalCapacity": 50, "CycleRemainCapacity": 10 }
            ]
        }));
        assert_eq!(parsed["has_explicit_balance"], true);
        assert_eq!(parsed["expiry_buckets"]["within_3d"], 20.0);
        assert_eq!(parsed["expiry_buckets"]["within_7d"], 30.0);
        assert_eq!(parsed["expiry_buckets"]["within_30d"], 40.0);
        assert_eq!(parsed["expiry_buckets"]["beyond_30d"], 50.0);
        assert_eq!(parsed["expiry_buckets"]["no_expiry"], 10.0);
        assert!(parsed["packages"][1]["expire_day"].as_str().is_some_and(|s| s.len() == 10));
    }

    #[tokio::test]
    async fn recover_credit_exhausted_accounts_unfreezes_only_when_explicit_balance_positive() {
        use axum::{routing::post, Json, Router};
        use crate::rotator::RateLimitStore;

        let dir = std::env::temp_dir().join(format!("wb2a_balrec_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let now_ms = chrono::Utc::now().timestamp_millis() + 3_600_000;
        std::fs::write(
            dir.join("accounts.json"),
            json!({
                "active_uid": "u_ok",
                "accounts": {
                    "u_ok": {
                        "auth": { "accessToken": "tok-ok", "expiresAt": now_ms },
                        "account": { "uid": "u_ok" }
                    },
                    "u_zero": {
                        "auth": { "accessToken": "tok-zero", "expiresAt": now_ms },
                        "account": { "uid": "u_zero" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let app = Router::new().route(
            BILLING_SUMMARY_PATH,
            post(|headers: reqwest::header::HeaderMap| async move {
                let tok = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
                let rem = if tok == "Bearer tok-ok" { 100 } else { 0 };
                Json(json!({
                    "code": 0,
                    "data": {
                        "Packages": [{ "PackageCode": "pkg", "CapacityUnit": "credits", "CycleTotalCapacity": 100, "CycleRemainCapacity": rem }]
                    }
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let storage = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = CredentialManager::new(Arc::clone(&storage), turing, None);
        let store = RateLimitStore::new();
        store.record_rate_limit("m1", r#"{"code":14018,"msg":"credits exhausted"}"#, Some("u_ok"), Some(403), "OK");
        store.record_rate_limit("m2", r#"{"code":6004,"msg":"rate limit"}"#, Some("u_ok"), Some(429), "OK");
        store.record_rate_limit("m1", r#"{"code":14018,"msg":"credits exhausted"}"#, Some("u_zero"), Some(403), "Zero");

        let recovered = recover_credit_exhausted_accounts(
            &cred,
            &store,
            Some(&format!("http://{addr}")),
            None,
            Duration::from_millis(0),
        )
        .await;
        assert_eq!(recovered, 1);
        assert!(!store.is_account_cooldown("u_ok", "m1"));
        assert!(store.is_account_cooldown("u_ok", "m2"), "soft rate-limit must remain intact");
        assert!(store.is_account_cooldown("u_zero", "m1"), "zero balance must stay cooled");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

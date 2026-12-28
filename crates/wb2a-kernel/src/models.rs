//! Remote model discovery, context window merging, and `/v1/models` list rendering.

use crate::auth::{user_agent_for, CredentialManager};
use crate::storage::StorageService;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wb2a_types::accounts::upstream_base_for;
use wb2a_types::models::{DEFAULT_MODELS, MODEL_MAP};

const WORKBUDDY_MODELS_URL: &str = "https://www.codebuddy.ai/v3/config";
const MODELS_CACHE_TTL: Duration = Duration::from_secs(60);
const CATALOG_PROBE_MAX_ACCOUNTS: usize = 5;

#[derive(Debug, Default)]
struct CachedModelsEntry {
    models: Vec<String>,
    expires_at: Option<Instant>,
}

#[derive(Debug, Default)]
struct RegistryState {
    by_uid: HashMap<String, CachedModelsEntry>,
    windows: HashMap<String, u64>,
}

pub struct ModelRegistry {
    storage: Arc<StorageService>,
    cred: Arc<CredentialManager>,
    client: reqwest::Client,
    state: Mutex<RegistryState>,
    endpoint_overrides: Option<(String, String)>,
}

impl ModelRegistry {
    pub fn new(storage: Arc<StorageService>, cred: Arc<CredentialManager>) -> Self {
        let client = crate::upstream_prep::build_direct_http_client(Duration::from_secs(10));
        Self {
            storage,
            cred,
            client,
            state: Mutex::new(RegistryState::default()),
            endpoint_overrides: None,
        }
    }

    pub fn with_endpoint_overrides(mut self, primary_url: String, secondary_url: String) -> Self {
        self.endpoint_overrides = Some((primary_url, secondary_url));
        self
    }

    pub fn normalize_list_mode(val: Option<&str>) -> &'static str {
        match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("available") => "available",
            _ => "all",
        }
    }

    pub fn merge_model_ids(
        static_models: &[&str],
        dynamic_models: &[String],
        custom_models: &[String],
    ) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for &m in static_models {
            if !m.is_empty() && seen.insert(m.to_owned()) {
                out.push(m.to_owned());
            }
        }
        for m in dynamic_models {
            if !m.is_empty() && seen.insert(m.clone()) {
                out.push(m.clone());
            }
        }
        for m in custom_models {
            if !m.is_empty() && seen.insert(m.clone()) {
                out.push(m.clone());
            }
        }
        out
    }

    fn extract_max_window(model_obj: &serde_json::Map<String, Value>) -> Option<u64> {
        let mut best: Option<u64> = None;
        let mut record = |v: Option<&Value>| {
            if let Some(n) = v.and_then(Value::as_u64).filter(|&n| n > 0) {
                best = Some(best.map_or(n, |cur| cur.max(n)));
            }
        };
        if let Some(cw) = model_obj.get("contextWindow").and_then(Value::as_object) {
            if let Some(sl) = cw.get("supportedLengths").and_then(Value::as_array) {
                for item in sl {
                    record(Some(item));
                }
            }
            record(cw.get("maxLength"));
            record(cw.get("defaultLength"));
        }
        record(model_obj.get("maxInputTokens"));
        record(model_obj.get("maxAllowedSize"));
        best
    }

    async fn fetch_source(&self, label: &str, url: &str, token: &str, uid: &str, ua: &str) -> (Vec<String>, HashMap<String, u64>) {
        let effective_ua = if url.contains("codebuddy.ai") || label.eq_ignore_ascii_case("WorkBuddy") {
            "WorkBuddy/2.0.0"
        } else {
            ua
        };
        let mut req = self
            .client
            .get(url)
            .header("X-User-Id", uid)
            .header("User-Agent", effective_ua);
        if !token.is_empty() {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        let Ok(resp) = req.send().await else {
            return (Vec::new(), HashMap::new());
        };
        if resp.status().as_u16() != 200 {
            return (Vec::new(), HashMap::new());
        }
        let Ok(body) = resp.json::<Value>().await else {
            return (Vec::new(), HashMap::new());
        };
        if body.get("code").and_then(Value::as_i64) != Some(0) {
            return (Vec::new(), HashMap::new());
        }
        let Some(raw_models) = body
            .get("data")
            .and_then(|d| d.get("models"))
            .and_then(Value::as_array)
        else {
            return (Vec::new(), HashMap::new());
        };
        let mut models = Vec::new();
        let mut windows = HashMap::new();
        for item in raw_models {
            let Some(obj) = item.as_object() else { continue };
            let Some(mid) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            if mid == "hunyuan-image-v3.0" {
                continue;
            }
            models.push(mid.to_owned());
            if let Some(w) = Self::extract_max_window(obj) {
                windows.insert(mid.to_owned(), w);
            }
        }
        (models, windows)
    }

    pub async fn fetch_remote_models(&self) -> Vec<String> {
        let mut active_uid = String::new();
        let mut active_auth = Value::Null;
        let mut active_token = String::new();
        if let Ok(sess) = self.cred.get_active_session().await {
            active_auth = sess.get("auth").cloned().unwrap_or(Value::Null);
            active_token = active_auth
                .get("accessToken")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            active_uid = sess
                .get("account")
                .and_then(|a| a.get("uid"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
        }
        let cache_key = if active_uid.trim().is_empty() {
            "default".to_owned()
        } else {
            active_uid.trim().to_owned()
        };
        let cached_models = {
            let guard = self.state.lock();
            if let Some(entry) = guard.by_uid.get(&cache_key) {
                if !entry.models.is_empty()
                    && entry.expires_at.is_some_and(|exp| Instant::now() < exp)
                {
                    return entry.models.clone();
                }
                entry.models.clone()
            } else {
                Vec::new()
            }
        };

        let mut candidates: Vec<(String, Value, String)> = Vec::new();
        if !active_token.is_empty() || self.endpoint_overrides.is_some() {
            candidates.push((active_uid.clone(), active_auth, active_token));
        }
        let mut others: Vec<(String, Value)> = self.cred.list_all_accounts();
        others.sort_by(|a, b| a.0.cmp(&b.0));
        for (uid, sess) in others {
            if candidates.len() >= CATALOG_PROBE_MAX_ACCOUNTS {
                break;
            }
            if uid == active_uid {
                continue;
            }
            if sess.get("disabled").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let auth = sess.get("auth").cloned().unwrap_or(Value::Null);
            let token = auth
                .get("accessToken")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if token.is_empty() && self.endpoint_overrides.is_none() {
                continue;
            }
            let eff_uid = sess
                .get("account")
                .and_then(|a| a.get("uid"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&uid)
                .to_owned();
            candidates.push((eff_uid, auth, token));
        }

        if candidates.is_empty() {
            return cached_models;
        }
        for (uid, auth, token) in candidates {
            let ua = user_agent_for(auth.get("domain").and_then(Value::as_str), None);
            let (ep1, ep2) = match &self.endpoint_overrides {
                Some((a, b)) => (a.clone(), b.clone()),
                None => (
                    format!("{}/v2/enterprises/personal/models", upstream_base_for(&auth)),
                    WORKBUDDY_MODELS_URL.to_owned(),
                ),
            };
            let (r1, r2) = tokio::join!(
                self.fetch_source("CodeBuddy", &ep1, &token, &uid, &ua),
                self.fetch_source("WorkBuddy", &ep2, &token, &uid, &ua),
            );
            let mut combined = Vec::new();
            let mut seen = HashSet::new();
            for mid in r1.0.into_iter().chain(r2.0) {
                if seen.insert(mid.clone()) {
                    combined.push(mid);
                }
            }
            if !combined.is_empty() {
                let mut guard = self.state.lock();
                for (mid, w) in r1.1.into_iter().chain(r2.1) {
                    let entry = guard.windows.entry(mid).or_insert(0);
                    *entry = (*entry).max(w);
                }
                guard.by_uid.insert(
                    cache_key,
                    CachedModelsEntry {
                        models: combined.clone(),
                        expires_at: Some(Instant::now() + MODELS_CACHE_TTL),
                    },
                );
                return combined;
            }
        }
        cached_models
    }

    pub fn reported_context_length(&self, model_id: &str) -> Option<u64> {
        self.state
            .lock()
            .windows
            .get(model_id)
            .copied()
            .filter(|&w| w > 0)
    }

    pub async fn build_list_response(&self, default_list_mode: &str, anthropic_mode: bool) -> Value {
        let dynamic = self.fetch_remote_models().await;
        let model_settings = self.storage.load_model_settings(false);
        let custom: Vec<String> = model_settings.keys().cloned().collect();
        let all_models: Vec<String> = Self::merge_model_ids(DEFAULT_MODELS, &dynamic, &custom)
            .into_iter()
            .filter(|m| {
                let mapped = MODEL_MAP
                    .iter()
                    .find(|(k, _)| *k == m.as_str())
                    .map(|(_, v)| *v)
                    .unwrap_or(m.as_str());
                mapped == m.as_str()
            })
            .collect();

        let app_settings = self.storage.load_app_settings(false);
        let mode_raw = app_settings
            .get("model_list_mode")
            .and_then(Value::as_str)
            .unwrap_or(default_list_mode);
        let list_mode = Self::normalize_list_mode(Some(mode_raw));
        let active_uid = self.cred.get_active_uid();
        let unavailable = self.storage.effective_unavailable(&active_uid);

        let mut data = Vec::new();
        for m in all_models {
            let is_unavail = unavailable.contains(&m);
            if list_mode == "available" && is_unavail {
                continue;
            }
            let mut item = json!({
                "id": m,
                "object": "model",
                "created": 1_700_000_000i64,
                "owned_by": "codebuddy",
                "availability": if is_unavail { "unavailable" } else { "available" },
            });
            if let Some(ctx) = self.reported_context_length(&m) {
                if let Some(map) = item.as_object_mut() {
                    map.insert("context_length".into(), Value::from(ctx));
                }
            }
            data.push(item);
        }

        if anthropic_mode {
            let anth_data: Vec<Value> = data
                .iter()
                .map(|item| {
                    let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                    json!({
                        "type": "model",
                        "id": id,
                        "display_name": id,
                        "created_at": "2025-01-01T00:00:00Z",
                    })
                })
                .collect();
            let first_id = anth_data.first().and_then(|v| v.get("id")).cloned().unwrap_or(Value::Null);
            let last_id = anth_data.last().and_then(|v| v.get("id")).cloned().unwrap_or(Value::Null);
            json!({
                "data": anth_data,
                "has_more": false,
                "first_id": first_id,
                "last_id": last_id,
            })
        } else {
            json!({ "object": "list", "data": data })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::KernelPaths;
    use crate::turing::TuringTokenProvider;
    use axum::{routing::get, Json, Router};
    use uuid::Uuid;

    #[tokio::test]
    async fn fetches_models_merges_context_windows_and_respects_available_mode() {
        let dir = std::env::temp_dir().join(format!("wb2a_mod_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("accounts.json"),
            json!({
                "active_uid": "u1",
                "accounts": {
                    "u1": {
                        "auth": {"accessToken": "tok", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "u1"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let app = Router::new()
            .route(
                "/models",
                get(|| async {
                    Json(json!({
                        "code": 0,
                        "data": {
                            "models": [
                                {"id": "hunyuan-image-v3.0", "maxInputTokens": 128000},
                                {"id": "deepseek-v4-pro", "contextWindow": {"supportedLengths": [128000, 1000000]}}
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/v3/config",
                get(|| async {
                    Json(json!({
                        "code": 0,
                        "data": {
                            "models": [
                                {"id": "cloud-only-x", "maxAllowedSize": 256000}
                            ]
                        }
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = Arc::new(CredentialManager::new(Arc::clone(&stor), turing, None));
        let reg = ModelRegistry::new(stor, cred)
            .with_endpoint_overrides(format!("http://{addr}/models"), format!("http://{addr}/v3/config"));

        let list = reg.build_list_response("available", false).await;
        let data = list["data"].as_array().expect("data list");
        assert!(!data.iter().any(|m| m["id"] == "hunyuan-image-v3.0"));
        assert!(!data.iter().any(|m| m["id"] == "gpt-5.4"));
        let ds = data.iter().find(|m| m["id"] == "deepseek-v4-pro").unwrap();
        assert_eq!(ds["context_length"], 1_000_000);
        let anth = reg.build_list_response("available", true).await;
        assert_eq!(anth["has_more"], false);
        assert!(anth["data"].as_array().unwrap().iter().any(|m| m["id"] == "cloud-only-x"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn catalog_probe_fails_over_to_next_healthy_account_when_active_returns_401() {
        let dir = std::env::temp_dir().join(format!("wb2a_mod_fo_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("accounts.json"),
            json!({
                "active_uid": "u1",
                "accounts": {
                    "u1": {
                        "auth": {"accessToken": "dead-tok", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "u1"}
                    },
                    "u1_disabled": {
                        "disabled": true,
                        "auth": {"accessToken": "disabled-tok", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "u1_disabled"}
                    },
                    "u2": {
                        "auth": {"accessToken": "good-tok", "expiresAt": 9_999_999_999_999i64},
                        "account": {"uid": "u2"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let hit_disabled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hit_disabled_srv = Arc::clone(&hit_disabled);
        let app = Router::new().route(
            "/models",
            get(move |headers: axum::http::HeaderMap| {
                let hit_disabled_srv = Arc::clone(&hit_disabled_srv);
                async move {
                    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
                    if auth == "Bearer disabled-tok" {
                        hit_disabled_srv.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    if auth != "Bearer good-tok" {
                        return (
                            axum::http::StatusCode::UNAUTHORIZED,
                            Json(json!({"code": 40001, "message": "unauthorized"})),
                        );
                    }
                    (
                        axum::http::StatusCode::OK,
                        Json(json!({"code": 0, "data": {"models": [{"id": "failover-model-ok"}]}})),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let stor = Arc::new(StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        }));
        let turing = Arc::new(TuringTokenProvider::with_fetcher(|| Box::pin(async { None })));
        let cred = Arc::new(CredentialManager::new(Arc::clone(&stor), turing, None));
        let reg = ModelRegistry::new(stor, cred).with_endpoint_overrides(
            format!("http://{addr}/models"),
            format!("http://{addr}/models"),
        );

        let models = reg.fetch_remote_models().await;
        assert!(
            !hit_disabled.load(std::sync::atomic::Ordering::SeqCst),
            "disabled account must be skipped during catalog probe failover"
        );
        assert!(
            models.iter().any(|m| m == "failover-model-ok"),
            "expected catalog failover to u2, got {models:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

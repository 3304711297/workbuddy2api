//! Management, health, model listing, quota, rate-limit, and check-in HTTP handlers.

use crate::auth::user_agent_for;
use crate::billing::get_usage_summary;
use crate::checkin::{claim_checkin, claim_checkin_all, get_checkin_status};
use crate::middleware::{auth_error_response, check_auth};
use crate::server::{has_any_credentials, AppState};
use axum::extract::{Query, State};
use axum::http::header::HeaderMap;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, FixedOffset, Local, SecondsFormat, TimeZone, Timelike, Utc};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use wb2a_protocol::desensitize::scan_messages;

fn format_local_mmdd_hms(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.format("%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

fn format_local_ymd(secs: i64) -> String {
    Local
        .timestamp_opt(secs, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn format_utc_iso(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Micros, true))
        .unwrap_or_default()
}

pub async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    let authenticated = state.cred.peek_active_session().is_ok();
    Json(json!({
        "status": "ok",
        "authenticated": authenticated,
        "kernel": crate::KERNEL_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "build_sha": env!("WORKBUDDY2API_BUILD_SHA"),
    }))
}

pub async fn list_models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !check_auth(&headers, state.config.api_key.as_deref()) {
        state.storage.record_auth_denied("/v1/models", "invalid_api_key");
        return auth_error_response(false).into_response();
    }
    let anthropic_mode = headers.contains_key("anthropic-version") || query.contains_key("beta");
    let body = state
        .models
        .build_list_response(&state.config.model_list_mode, anthropic_mode)
        .await;
    Json(body).into_response()
}

pub async fn api_usage_summary(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&headers, state.config.api_key.as_deref()) {
        return auth_error_response(false).into_response();
    }
    let cred_opt = has_any_credentials(&state.cred).then_some(state.cred.as_ref());
    let summary = get_usage_summary(
        &state.ctx.http,
        cred_opt,
        &state.storage,
        state.config.upstream_override.as_deref(),
        state.config.ua_override.as_deref(),
    )
    .await;
    if summary.get("error").is_none()
        && summary.get("has_explicit_balance").and_then(Value::as_bool) == Some(true)
    {
        if let (Some(uid), Some(remain)) = (
            summary.get("uid").and_then(Value::as_str),
            summary.get("remain").and_then(Value::as_f64),
        ) {
            state.rotator.store().set_cached_balance(uid, remain);
        }
    }
    Json(summary).into_response()
}

pub async fn api_desensitize_check(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&headers, state.config.api_key.as_deref()) {
        return auth_error_response(false).into_response();
    }
    if body.len() > state.config.max_body_bytes {
        return crate::middleware::body_limit_413_response(
            "/api/desensitize_check",
            body.len(),
            state.config.max_body_bytes,
            state.config.max_body_mb,
        );
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "detail": { "error": { "message": format!("bad json: {e}"), "type": "invalid_request_error" } }
                })),
            )
                .into_response();
        }
    };
    let Some(messages) = payload.get("messages").and_then(Value::as_array) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "detail": { "error": { "message": "messages must be a list", "type": "invalid_request_error" } }
            })),
        )
            .into_response();
    };
    let results = scan_messages(messages, &["system", "assistant"]);
    Json(json!({ "poisoned": !results.is_empty(), "results": results })).into_response()
}

pub async fn api_snapshots(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !check_auth(&headers, state.config.api_key.as_deref()) {
        return auth_error_response(false).into_response();
    }
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    let (snapshots, total) = state.storage.read_recent_snapshots(limit);
    Json(json!({ "snapshots": snapshots, "total": total })).into_response()
}

pub async fn api_rate_limit(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&headers, state.config.api_key.as_deref()) {
        return auth_error_response(false).into_response();
    }
    let snap = state.rotator.store().snapshot();
    let now_ms = Utc::now().timestamp_millis();

    let mut curr_active_uid = state.cred.get_active_uid();
    if curr_active_uid.is_empty() {
        if let Ok(sess) = state.cred.peek_active_session() {
            curr_active_uid = sess
                .pointer("/account/uid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
        }
    }

    let mut active_cooldowns_map = HashMap::new();
    if !curr_active_uid.is_empty() {
        for ((u, m), ent) in &snap.account_cooldowns {
            if u == &curr_active_uid && ent.reset_at_ms > now_ms {
                active_cooldowns_map.insert(m.clone(), ent.clone());
            }
        }
    }

    let mut all_models = snap.models_order.clone();
    let mut seen: HashSet<String> = all_models.iter().cloned().collect();
    for m in active_cooldowns_map.keys() {
        if seen.insert(m.clone()) {
            all_models.push(m.clone());
        }
    }

    let mut models_out = Map::new();
    for model in all_models {
        let (entry, is_active_limited) = if let Some(ent) = active_cooldowns_map.get(&model) {
            (ent.clone(), true)
        } else if let Some(ent) = snap.model_states.get(&model) {
            let rem_tmp = (ent.reset_at_ms - now_ms).max(0) / 1000;
            let active_lim = if rem_tmp > 0 {
                if !curr_active_uid.is_empty() {
                    ent.uid == curr_active_uid
                } else {
                    true
                }
            } else {
                false
            };
            (ent.clone(), active_lim)
        } else {
            continue;
        };

        let remaining = (entry.reset_at_ms - now_ms).max(0) / 1000;
        let lim_nick = if !entry.nickname.is_empty() {
            entry.nickname.clone()
        } else if !entry.uid.is_empty() {
            state.rotator.nickname_for(&entry.uid)
        } else {
            String::new()
        };

        models_out.insert(
            model,
            json!({
                "state": if remaining > 0 { "limited" } else { "expired" },
                "resetAt": format_utc_iso(entry.reset_at_ms),
                "resetLocal": entry.reset_local,
                "remainingSec": remaining,
                "message": entry.message,
                "lastSeenLocal": format_local_mmdd_hms(entry.last_seen_ms),
                "limitedUid": entry.uid,
                "limitedNickname": lim_nick,
                "isActiveAccountLimited": is_active_limited,
            }),
        );
    }

    let mut cooldown_accounts = Vec::new();
    for ((u, m), ent) in &snap.account_cooldowns {
        let rem = (ent.reset_at_ms - now_ms).max(0) / 1000;
        if rem > 0 {
            let nick = if !ent.nickname.is_empty() {
                ent.nickname.clone()
            } else {
                state.rotator.nickname_for(u)
            };
            cooldown_accounts.push(json!({
                "uid": u,
                "model": m,
                "nickname": nick,
                "resetAt": format_utc_iso(ent.reset_at_ms),
                "resetLocal": ent.reset_local,
                "remainingSec": rem,
            }));
        }
    }

    let mut rolling_usage = Map::new();
    for m in snap.model_states.keys() {
        rolling_usage.insert(
            m.clone(),
            state.storage.rolling_usage(m).unwrap_or(Value::Null),
        );
    }

    let nickname = state
        .cred
        .peek_active_session()
        .ok()
        .and_then(|s| s.pointer("/account/nickname").and_then(Value::as_str).map(ToOwned::to_owned))
        .unwrap_or_default();

    let tz8 = FixedOffset::east_opt(8 * 3600).expect("valid UTC+8 offset");
    let now_dt = Utc::now().with_timezone(&tz8);
    let is_night_free = now_dt.hour() >= 23 || now_dt.hour() < 8;

    let (mode, rotate_count, hot_configured) = state
        .rotator
        .sync_config(&state.config.rotate_mode, state.config.rotate_count);
    let all_accs = state.rotator.get_all_accounts();
    let now_sec = Utc::now().timestamp();
    let mut soonest_exp = 0i64;
    for (u, _) in &all_accs {
        let exp = state.rotator.get_account_expire_at(u);
        if exp > now_sec && (soonest_exp == 0 || exp < soonest_exp) {
            soonest_exp = exp;
        }
    }
    let soonest_day = if soonest_exp > 0 {
        Some(format_local_ymd(soonest_exp))
    } else {
        None
    };

    let mut fallbacks_out = Map::new();
    for (req, ev) in &snap.fallbacks {
        fallbacks_out.insert(
            req.clone(),
            json!({
                "actual": ev.actual,
                "reason": ev.reason,
                "count": ev.count,
                "lastLocal": format_local_mmdd_hms(ev.last_ms),
            }),
        );
    }

    Json(json!({
        "models": models_out,
        "accountCooldowns": cooldown_accounts,
        "rollingUsage": rolling_usage,
        "nightFree": is_night_free,
        "nightWindow": {
            "active": is_night_free,
            "start": "23:00",
            "end": "08:00",
            "desc": "指定模型 23:00–次日08:00 免积分",
            "scope": "specific_models",
        },
        "nickname": nickname,
        "serverTime": now_dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        "rotation": {
            "mode": mode,
            "rotate_count": rotate_count,
            "accounts_count": all_accs.len(),
            "soonest_expire_day": soonest_day,
            "active_uid": curr_active_uid,
            "config_source": if hot_configured { "hot" } else { "default" },
        },
        "fallbacks": fallbacks_out,
        "server": {
            "maxBodyMb": state.config.max_body_mb,
            "userAgent": user_agent_for(None, state.config.ua_override.as_deref()),
            "protocols": ["chat", "messages", "responses"],
        },
    }))
    .into_response()
}

pub async fn api_checkin_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&headers, state.config.api_key.as_deref()) {
        return auth_error_response(false).into_response();
    }
    let cred_opt = has_any_credentials(&state.cred).then_some(state.cred.as_ref());
    let (code, body) = get_checkin_status(
        &state.ctx.http,
        cred_opt,
        &state.storage,
        state.config.upstream_override.as_deref(),
    )
    .await;
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(body)).into_response()
}

pub async fn api_checkin_claim(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&headers, state.config.api_key.as_deref()) {
        return auth_error_response(false).into_response();
    }
    let cred_opt = has_any_credentials(&state.cred).then_some(state.cred.as_ref());
    let (code, body) = claim_checkin(
        &state.ctx.http,
        cred_opt,
        &state.storage,
        state.config.upstream_override.as_deref(),
    )
    .await;
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(body)).into_response()
}

pub async fn api_checkin_claim_all(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&headers, state.config.api_key.as_deref()) {
        return auth_error_response(false).into_response();
    }
    let cred_opt = has_any_credentials(&state.cred).then_some(state.cred.as_ref());
    let (code, body) = claim_checkin_all(
        &state.ctx.http,
        cred_opt,
        &state.storage,
        state.config.upstream_override.as_deref(),
    )
    .await;
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(body)).into_response()
}

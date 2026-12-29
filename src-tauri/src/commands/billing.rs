//! 配额与积分查询、模型元数据获取与配置命令

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

use super::shared::{load_accounts_state, local_app_dir, read_text_strip_bom};

// ---------------------------------------------------------------------------
// 积分与模型数据模型
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelBadge {
    pub text: String,
    pub color: String,
    pub kind: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ModelMetaItem {
    pub id: String,
    pub name: String,
    pub credits: String,
    /// 国内版计费倍率（仅国内版或双端模型存在时填充）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits_cn: Option<String>,
    /// 国际版计费倍率（仅国际版或双端模型存在时填充）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits_intl: Option<String>,
    /// 国内版模型标签（用于在双端模型倍率拆行时隔离夜间优惠，避免串区误标）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags_cn: Option<Vec<String>>,
    /// 国际版模型标签（用于在双端模型倍率拆行时隔离夜间优惠，避免串区误标）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags_intl: Option<Vec<String>>,
    /// 客户端默认上下文窗口（上游 `contextWindow.defaultLength` 优先，缺失时回退硬上限）。
    /// ⚠️ 刻意**不**取 `maxInputTokens`：那是硬上限，把它当默认窗口会替客户端虚报窗口
    /// （实测 12 个模型把客户端默认 300000 谎报成 1000000）。
    pub max_input_tokens: i64,
    pub max_output_tokens: i64,
    /// 上游硬上限（`maxInputTokens` / `maxAllowedSize`），缺失为 None。
    /// 与 `max_input_tokens` 并存以便 UI 同时展示「默认窗口 / 硬上限」。
    #[serde(default)]
    pub upstream_max_input_tokens: Option<i64>,
    pub supports_reasoning: bool,
    pub can_disable_thinking: bool,
    pub supported_efforts: Vec<String>,
    pub default_effort: String,
    pub description: String,
    pub tags: Vec<String>,
    #[serde(default)]
    pub badges: Vec<ModelBadge>,
    // 用户自定义覆盖项
    pub custom_context_window: Option<i64>,
    pub custom_reasoning_effort: Option<String>,
    // 档位矩阵来源：upstream=上游下发 / catalog=内置覆盖表兜底
    pub efforts_source: String,
    // 可用性：available | unavailable（运行时学习 + GPT_FALLBACK_MAP 预标记）
    #[serde(default = "default_availability")]
    pub availability: String,
}

fn default_availability() -> String {
    "available".to_string()
}

// ---------------------------------------------------------------------------
// 模型条目字段解析（纯函数，便于单测）
// ---------------------------------------------------------------------------

/// 描述文本长度上限：上游描述偶有超长（部分模型带整段宣传文案），
/// 截断到 512 个**字符**（非字节，避免在多字节字符中间切开）。
const DESCRIPTION_MAX_CHARS: usize = 512;

/// 内置兜底窗口：上游两个字段都缺失时使用（既有行为，勿改）。
const FALLBACK_CONTEXT_WINDOW: i64 = 200_000;

/// 从模型条目取上游硬上限：`maxInputTokens` 优先，回退 `maxAllowedSize`。
/// 每一档都要求正数（上游偶发下发 0 / 负数占位）——0 不是有效窗口，应继续回退，
/// 否则控制台会出现「/ 0k」这类无意义展示。
fn upstream_hard_limit(m: &serde_json::Value) -> Option<i64> {
    fn positive(v: Option<i64>) -> Option<i64> {
        v.filter(|x| *x > 0)
    }
    positive(m.get("maxInputTokens").and_then(|v| v.as_i64()))
        .or_else(|| positive(m.get("maxAllowedSize").and_then(|v| v.as_i64())))
}

/// 从模型条目取最高可用窗口：
/// 取 supportedLengths 数组、maxLength、defaultLength、maxInputTokens、maxAllowedSize 的最大值。
/// 确保 12 个 1M 档模型对客户端报出真实 1,000,000 窗口，避免早早被压缩。
fn upstream_highest_available_window(m: &serde_json::Value) -> Option<i64> {
    let mut max_val: Option<i64> = None;
    let mut check = |v: Option<i64>| {
        if let Some(x) = v.filter(|n| *n > 0) {
            max_val = Some(max_val.map_or(x, |curr| curr.max(x)));
        }
    };

    if let Some(cw) = m.get("contextWindow").and_then(|v| v.as_object()) {
        if let Some(arr) = cw.get("supportedLengths").and_then(|v| v.as_array()) {
            for item in arr {
                check(item.as_i64());
            }
        }
        check(cw.get("maxLength").and_then(|v| v.as_i64()));
        check(cw.get("defaultLength").and_then(|v| v.as_i64()));
    }
    check(m.get("maxInputTokens").and_then(|v| v.as_i64()));
    check(m.get("maxAllowedSize").and_then(|v| v.as_i64()));

    max_val
}

/// 组装对外字段：`(max_input_tokens, upstream_max_input_tokens)`。
/// max_input_tokens 取最高可用上下文窗口。
fn resolve_context_windows(m: &serde_json::Value) -> (i64, Option<i64>) {
    let hard = upstream_hard_limit(m);
    let highest = upstream_highest_available_window(m).unwrap_or(FALLBACK_CONTEXT_WINDOW);
    (highest, hard)
}

/// 是否应从控制台模型表中剔除该条目：
/// ① 无 id（脏数据）；② 上游显式标记 `disabled === true`；
/// ③ 历史遗留的名字黑名单（`hunyuan-image-v3.0`，上游曾以未置 disabled 的形态下发）。
fn is_model_entry_dropped(m: &serde_json::Value) -> bool {
    let id = m.get("id").and_then(|v| v.as_str()).unwrap_or_default();
    if id.is_empty() || id == "hunyuan-image-v3.0" {
        return true;
    }
    m.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false)
}

/// 描述截断（按字符，避免切开多字节字符）。
fn truncate_description(raw: &str) -> String {
    if raw.chars().count() <= DESCRIPTION_MAX_CHARS {
        return raw.to_string();
    }
    raw.chars().take(DESCRIPTION_MAX_CHARS).collect()
}

/// 已知模型的完整思考档位矩阵（兜底覆盖表）。
///
/// **为什么需要**：上游 `/v2/enterprises/personal/models` 对部分模型只下发扁平
/// `reasoning: {"effort": "high"}`（无 `supportedEfforts` / `canDisableThinking`），
/// 而官方客户端另一路 `/v3/config` 下发的是完整矩阵。若只按上游扁平值渲染，
/// 控制台会把 `deepseek-v4.1-flash` 等模型误显示为「仅 high、不可关闭思考」。
///
/// **口径**：上游下发了**非子集**矩阵就以上游为准（`efforts_source=upstream`）；
/// 上游只给了本表的严格子集（半截矩阵）→ 按本表补全（`efforts_source=merged`）；
/// 上游完全没给 → 落到本表（`efforts_source=catalog`）。本表由 2026-09-11 官方
/// 客户端两处实测提取（`cloud_product_config_cache` 与客户端基线 `product.json`），
/// 来源逐项标注在 `tests/test_model_effort_matrix.py` 的 `CATALOG_SOURCES`。
struct EffortCatalog {
    id: &'static str,
    efforts: &'static [&'static str],
    default_effort: &'static str,
    can_disable_thinking: bool,
}

const EFFORT_CATALOG: &[EffortCatalog] = &[
    EffortCatalog { id: "deepseek-v4.1-flash", efforts: &["low", "high", "max"], default_effort: "high", can_disable_thinking: true },
    EffortCatalog { id: "deepseek-v4-pro", efforts: &["low", "high", "xhigh"], default_effort: "high", can_disable_thinking: true },
    EffortCatalog { id: "deepseek-v4-flash", efforts: &["high", "xhigh"], default_effort: "high", can_disable_thinking: true },
    EffortCatalog { id: "glm-5.3", efforts: &["low", "high", "max"], default_effort: "high", can_disable_thinking: true },
    EffortCatalog { id: "glm-5.3-flash", efforts: &["low", "high", "max"], default_effort: "high", can_disable_thinking: true },
    EffortCatalog { id: "glm-5.2", efforts: &["high", "xhigh"], default_effort: "high", can_disable_thinking: true },
    EffortCatalog { id: "hy3", efforts: &["low", "high"], default_effort: "high", can_disable_thinking: false },
    EffortCatalog { id: "hy3-x", efforts: &["low", "high"], default_effort: "high", can_disable_thinking: false },
    EffortCatalog { id: "hy4-preview", efforts: &["high"], default_effort: "high", can_disable_thinking: false },
    EffortCatalog { id: "gpt-6-astra", efforts: &["low", "medium", "high", "xhigh", "max"], default_effort: "high", can_disable_thinking: true },
];

fn lookup_effort_catalog(model_id: &str) -> Option<&'static EffortCatalog> {
    EFFORT_CATALOG.iter().find(|c| c.id == model_id)
}

/// 解析思考档位矩阵，返回 `(档位列表, 来源标记)`。
///
/// 判定顺序：
/// 1. 上游下发了**非子集**矩阵 → `upstream`（上游权威，含上游新增的未知档位）
/// 2. 上游只下发了覆盖表的**严格子集** → 判为半截矩阵，按覆盖表补全 → `merged`
///    （防上游偶发丢档位把已确认的能力压回去；控制台选项仅作显式覆盖用）
/// 3. 上游完全没下发 → 覆盖表 → `catalog`
/// 4. 覆盖表也没有 → 退回扁平 `effort` 字段 → `upstream`
fn resolve_reasoning_matrix(
    upstream_efforts: Vec<String>,
    flat_effort: Option<&str>,
    catalog: Option<&EffortCatalog>,
) -> (Vec<String>, String) {
    if !upstream_efforts.is_empty() {
        if let Some(c) = catalog {
            let all_known = upstream_efforts.iter().all(|e| c.efforts.contains(&e.as_str()));
            if all_known && c.efforts.len() > upstream_efforts.len() {
                let full = c.efforts.iter().map(|s| s.to_string()).collect();
                return (full, "merged".to_string());
            }
        }
        return (upstream_efforts, "upstream".to_string());
    }

    if let Some(c) = catalog {
        return (c.efforts.iter().map(|s| s.to_string()).collect(), "catalog".to_string());
    }

    if let Some(ef) = flat_effort {
        return (vec![ef.to_string()], "upstream".to_string());
    }

    (Vec::new(), "upstream".to_string())
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct UsageSummary {
    pub uid: String,
    pub nickname: String,
    pub total: f64,
    pub remain: f64,
    pub used: f64,
    pub is_paid_user: bool,
    pub packages: Vec<UsagePackage>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct UsagePackage {
    pub code: String,
    pub total: f64,
    pub remain: f64,
    pub used: f64,
    pub unit: String,
}

// ---------------------------------------------------------------------------
// 模型个性化配置存取
// ---------------------------------------------------------------------------

fn model_settings_db_path() -> PathBuf {
    local_app_dir().join("model_settings.json")
}

pub fn load_model_settings() -> HashMap<String, serde_json::Value> {
    let p = model_settings_db_path();
    if p.exists() {
        if let Ok(raw) = read_text_strip_bom(&p) {
            if let Ok(m) = serde_json::from_str::<HashMap<String, serde_json::Value>>(&raw) {
                return m;
            }
        }
    }
    HashMap::new()
}

pub fn save_model_settings(settings: &HashMap<String, serde_json::Value>) -> Result<(), String> {
    let p = model_settings_db_path();
    let raw = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    super::shared::atomic_write_file(&p, &raw).map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 模型可用性：预标记（GPT_FALLBACK_MAP 键 = 需海外套餐）+ 运行时学习证据
// ---------------------------------------------------------------------------

/// GPT_FALLBACK_MAP 键（与 wb2a-types::GPT_FALLBACK_MAP 同步维护）：需海外套餐授权的 GPT 模型。
const GPT_PREMARKED: &[&str] = &[
    "gpt-6-astra",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-5.5",
    "gpt-5.4",
    "gpt-5.3-codex",
];

fn availability_db_path() -> PathBuf {
    local_app_dir().join("model_availability.json")
}

/// 有效不可用集合 = GPT_FALLBACK_MAP 预标记 + 活跃账号的运行时证据
/// （runtime-200 覆盖预标记；runtime-11102 追加）。
fn load_unavailable_models(active_uid: &str) -> std::collections::HashSet<String> {
    let mut unavailable: std::collections::HashSet<String> = GPT_PREMARKED
        .iter()
        .map(|s| s.to_string())
        .collect();
    let p = availability_db_path();
    if !p.exists() {
        return unavailable;
    }
    let raw = match read_text_strip_bom(&p) {
        Ok(r) => r,
        Err(_) => return unavailable,
    };
    let Ok(root) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return unavailable;
    };
    let Some(entry) = root
        .pointer("/accounts")
        .and_then(|v| v.as_object())
        .and_then(|m| m.get(active_uid))
        .and_then(|v| v.as_object())
    else {
        return unavailable;
    };
    for (model, rec) in entry {
        if let Some(src) = rec.get("source").and_then(|v| v.as_str()) {
            match src {
                "runtime-11102" => {
                    unavailable.insert(model.clone());
                }
                "runtime-200" => {
                    unavailable.remove(model);
                }
                _ => {}
            }
        }
    }
    unavailable
}

pub fn parse_model_tags_and_badges(raw_tags: Option<&Vec<serde_json::Value>>, source_tag: &str) -> (Vec<String>, Vec<ModelBadge>) {
    let mut tags = Vec::new();
    tags.push(source_tag.to_string());
    let mut badges: Vec<ModelBadge> = Vec::new();

    if let Some(arr) = raw_tags {
        for t in arr {
            if let Some(ts) = t.as_str() {
                let ts_trimmed = ts.trim();
                if ts_trimmed.is_empty() || ts_trimmed.to_lowercase() == "craft" {
                    continue;
                }
                if ts_trimmed.starts_with("badge:") {
                    let parts: Vec<&str> = ts_trimmed.splitn(3, ':').collect();
                    if parts.len() >= 2 {
                        let badge_text = parts[1].trim();
                        let raw_color = if parts.len() >= 3 { parts[2].trim() } else { "" };
                        let is_valid_hex = raw_color.starts_with('#')
                            && raw_color.len() == 7
                            && raw_color[1..].chars().all(|c| c.is_ascii_hexdigit());

                        let kind = if badge_text.contains("限时免费") {
                            "limited_free"
                        } else if badge_text.contains("夜间免费") {
                            "night_free"
                        } else if badge_text.contains("夜间折扣") {
                            "night_discount"
                        } else if badge_text.contains("优惠") {
                            "exclusive"
                        } else {
                            "general"
                        };

                        let color = if is_valid_hex {
                            raw_color.to_uppercase()
                        } else {
                            match kind {
                                "night_free" | "night_discount" => "#1E90FF".to_string(),
                                "limited_free" | "exclusive" => "#FF0000".to_string(),
                                _ => "#3B82F6".to_string(),
                            }
                        };

                        if !badge_text.is_empty() {
                            if !tags.contains(&badge_text.to_string()) && badge_text != source_tag {
                                tags.push(badge_text.to_string());
                            }
                            if !badges.iter().any(|b| b.text == badge_text) {
                                badges.push(ModelBadge {
                                    text: badge_text.to_string(),
                                    color,
                                    kind: kind.to_string(),
                                });
                            }
                        }
                    }
                } else if (ts_trimmed == "CodeBuddy"
                    || ts_trimmed == "WorkBuddy"
                    || ts_trimmed == "双端"
                    || (ts.to_lowercase() != "craft" && ts_trimmed.to_lowercase() != "craft"))
                    && ts_trimmed != source_tag
                    && !tags.contains(&ts_trimmed.to_string())
                {
                    tags.push(ts_trimmed.to_string());
                }
            }
        }
    }
    (tags, badges)
}

// ---------------------------------------------------------------------------
// 模型全量获取与配置
// ---------------------------------------------------------------------------

fn parse_models_endpoint_payload(
    label: &str,
    status: u16,
    raw_text: &str,
) -> Result<Vec<serde_json::Value>, String> {
    if status == 401 {
        return Err(format!("{label} 鉴权失效（HTTP 401），请刷新 Token 或重新网页授权登录"));
    }
    if !(200..300).contains(&status) {
        return Err(format!("{label} 返回 HTTP {status}"));
    }
    let body: serde_json::Value = serde_json::from_str(raw_text)
        .map_err(|e| format!("{label} 响应 JSON 解析失败: {e}"))?;
    if let Some(code) = body.get("code").and_then(|v| v.as_i64()) {
        if code != 0 {
            let detail = body.get("msg").and_then(|v| v.as_str()).unwrap_or("未知错误");
            return Err(format!("{label} 接口错误 (code={code}): {detail}"));
        }
    }
    body.pointer("/data/models")
        .and_then(|v| v.as_array())
        .cloned()
        .ok_or_else(|| format!("{label} 响应缺少 data.models 列表"))
}

async fn read_models_endpoint_result(
    label: &str,
    res: Result<reqwest::Response, reqwest::Error>,
) -> Result<Vec<serde_json::Value>, String> {
    let resp = res.map_err(|e| format!("{label} 请求失败: {e}"))?;
    let status = resp.status().as_u16();
    let raw_text = resp
        .text()
        .await
        .map_err(|e| format!("{label} 读取响应失败: {e}"))?;
    parse_models_endpoint_payload(label, status, &raw_text)
}

fn combine_dual_endpoint_models(
    cb_res: Result<Vec<serde_json::Value>, String>,
    wb_res: Result<Vec<serde_json::Value>, String>,
) -> Result<(Vec<serde_json::Value>, Vec<serde_json::Value>), String> {
    match (cb_res, wb_res) {
        (Ok(cb), Ok(wb)) => Ok((cb, wb)),
        (Ok(cb), Err(wb_err)) => {
            if !cb.is_empty() {
                Ok((cb, Vec::new()))
            } else {
                Err(wb_err)
            }
        }
        (Err(cb_err), Ok(wb)) => {
            if !wb.is_empty() {
                Ok((Vec::new(), wb))
            } else {
                Err(cb_err)
            }
        }
        (Err(cb_err), Err(wb_err)) => {
            Err(format!("获取模型列表失败：{cb_err}；{wb_err}"))
        }
    }
}

fn models_url_for_auth(auth: &serde_json::Value) -> String {
    // 国内站走 /v2/enterprises/personal/models，国际站走 /v3/config；
    // 禁止跨区探测必然 404/401 的端点（避免模型来源被误标为单端）。
    let base = super::shared::upstream_base_for(auth);
    if base == wb2a_types::UPSTREAM_BASE_INTL {
        format!("{base}/v3/config")
    } else {
        format!("{base}/v2/enterprises/personal/models")
    }
}

fn resolve_region_source_tag(in_cn: bool, in_intl: bool) -> &'static str {
    if in_cn && in_intl {
        "双端"
    } else if in_intl {
        "国际版"
    } else {
        "国内版"
    }
}

async fn fetch_models_single_url(
    client: &reqwest::Client,
    label: &str,
    url: &str,
    token: &str,
    acct_uid: &str,
) -> Result<Vec<serde_json::Value>, String> {
    let res = client
        .get(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("X-User-Id", acct_uid)
        .header("User-Agent", "WorkBuddy/2.0.0")
        .send()
        .await;
    read_models_endpoint_result(label, res).await
}

async fn fetch_dual_region_models(
    client: &reqwest::Client,
    cn: (&str, &str, &str),
    intl: (&str, &str, &str),
) -> Result<(Vec<serde_json::Value>, Vec<serde_json::Value>), String> {
    let (cn_parsed, intl_parsed) = futures_util::join!(
        fetch_models_single_url(client, "国内版", cn.0, cn.1, cn.2),
        fetch_models_single_url(client, "国际版", intl.0, intl.1, intl.2),
    );
    combine_dual_endpoint_models(cn_parsed, intl_parsed)
}

fn extract_model_request_target(
    session: &mut serde_json::Value,
) -> Result<(String, String, String), String> {
    super::shared::ensure_session_decrypted(session)?;
    let auth = session.get("auth").ok_or("auth 数据不存在")?;
    let account = session.get("account").ok_or("account 数据不存在")?;
    let token = auth
        .get("accessToken")
        .and_then(|v| v.as_str())
        .ok_or("缺少 accessToken")?
        .to_string();
    let acct_uid = account
        .get("uid")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    Ok((models_url_for_auth(auth), token, acct_uid))
}

struct RegionModelsInput<'a> {
    models: Vec<serde_json::Value>,
    unavailable: Option<&'a std::collections::HashSet<String>>,
}

fn extract_model_credits(m: &serde_json::Value) -> String {
    match m.get("credits") {
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                "—".to_string()
            } else {
                trimmed.to_string()
            }
        }
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => "—".to_string(),
    }
}

fn build_model_meta_items(
    cn: RegionModelsInput<'_>,
    intl: RegionModelsInput<'_>,
    active_region: super::shared::AccountRegion,
    custom_settings: &HashMap<String, serde_json::Value>,
    fallback_unavailable: &std::collections::HashSet<String>,
) -> Vec<ModelMetaItem> {
    let cn_models: Vec<serde_json::Value> = cn
        .models
        .into_iter()
        .filter(|m| !is_model_entry_dropped(m))
        .collect();
    let intl_models: Vec<serde_json::Value> = intl
        .models
        .into_iter()
        .filter(|m| !is_model_entry_dropped(m))
        .collect();

    let cn_id_set: std::collections::HashSet<String> = cn_models
        .iter()
        .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect();
    let intl_id_set: std::collections::HashSet<String> = intl_models
        .iter()
        .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect();
    let cn_credits_map: HashMap<String, String> = cn_models
        .iter()
        .filter_map(|m| {
            let id = m.get("id").and_then(|v| v.as_str())?.to_string();
            Some((id, extract_model_credits(m)))
        })
        .collect();
    let intl_credits_map: HashMap<String, String> = intl_models
        .iter()
        .filter_map(|m| {
            let id = m.get("id").and_then(|v| v.as_str())?.to_string();
            Some((id, extract_model_credits(m)))
        })
        .collect();
    let cn_tags_map: HashMap<String, Vec<serde_json::Value>> = cn_models
        .iter()
        .filter_map(|m| {
            let id = m.get("id").and_then(|v| v.as_str())?.to_string();
            let tags = m.get("tags").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            Some((id, tags))
        })
        .collect();
    let intl_tags_map: HashMap<String, Vec<serde_json::Value>> = intl_models
        .iter()
        .filter_map(|m| {
            let id = m.get("id").and_then(|v| v.as_str())?.to_string();
            let tags = m.get("tags").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            Some((id, tags))
        })
        .collect();

    // 合并双区域列表：当前活跃区域优先提供元数据（主倍率/窗口/思考档位），另一区域补充独有模型，
    // 同 ID 模型同时保留 credits_cn / credits_intl 供前端并排展示双端倍率差异，并集融合 tags 与 badges。
    let mut ordered_ids = Vec::new();
    let mut primary_map = std::collections::HashMap::new();
    let mut raw_tags_map: std::collections::HashMap<String, Vec<serde_json::Value>> =
        std::collections::HashMap::new();

    let iter_ordered = if active_region == super::shared::AccountRegion::Intl {
        intl_models.into_iter().chain(cn_models)
    } else {
        cn_models.into_iter().chain(intl_models)
    };

    for m in iter_ordered {
        let id = m.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if id.is_empty() {
            continue;
        }
        if !primary_map.contains_key(&id) {
            ordered_ids.push(id.clone());
            primary_map.insert(id.clone(), m.clone());
        }
        if let Some(arr) = m.get("tags").and_then(|v| v.as_array()) {
            raw_tags_map.entry(id).or_default().extend(arr.iter().cloned());
        }
    }

    let mut list = Vec::new();
    for id in ordered_ids {
        let m = match primary_map.get(&id) {
            Some(v) => v,
            None => continue,
        };

        let in_cn = cn_id_set.contains(&id);
        let in_intl = intl_id_set.contains(&id);

        let name = m.get("name").and_then(|v| v.as_str()).unwrap_or(&id).to_string();
        let credits = extract_model_credits(m);
        let credits_cn = cn_credits_map.get(&id).cloned();
        let credits_intl = intl_credits_map.get(&id).cloned();
        // 上下文窗口两个字段并存：
        //   max_input_tokens           = 客户端默认窗口（contextWindow.defaultLength 优先）
        //   upstream_max_input_tokens  = 上游硬上限（maxInputTokens / maxAllowedSize）
        let (max_input, upstream_max_input) = resolve_context_windows(m);
        let max_output = m.get("maxOutputTokens").and_then(|v| v.as_i64()).unwrap_or(32000);

        let reasoning_obj = m.get("reasoning");
        let supports_reasoning = m.get("supportsReasoning").and_then(|v| v.as_bool()).unwrap_or(false);
        let catalog = lookup_effort_catalog(&id);

        let upstream_can_disable = reasoning_obj
            .and_then(|r| r.get("canDisableThinking"))
            .and_then(|v| v.as_bool());
        let can_disable_thinking = upstream_can_disable.unwrap_or_else(|| {
            catalog
                .map(|c| c.can_disable_thinking)
                .unwrap_or_else(|| !m.get("onlyReasoning").and_then(|v| v.as_bool()).unwrap_or(false))
        });

        let mut upstream_efforts = Vec::new();
        if let Some(arr) = reasoning_obj.and_then(|r| r.get("supportedEfforts")).and_then(|v| v.as_array()) {
            for ef in arr {
                if let Some(s) = ef.as_str() {
                    upstream_efforts.push(s.to_string());
                }
            }
        }
        let flat_effort = reasoning_obj
            .and_then(|r| r.get("effort"))
            .and_then(|v| v.as_str());

        let (supported_efforts, efforts_source) =
            resolve_reasoning_matrix(upstream_efforts, flat_effort, catalog);

        let default_effort = reasoning_obj
            .and_then(|r| r.get("defaultEffort"))
            .or_else(|| reasoning_obj.and_then(|r| r.get("effort")))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| catalog.map(|c| c.default_effort.to_string()))
            .unwrap_or_else(|| "auto".to_string());

        let desc = truncate_description(
            m.get("descriptionZh")
                .and_then(|v| v.as_str())
                .or_else(|| m.get("descriptionEn").and_then(|v| v.as_str()))
                .unwrap_or(""),
        );

        let source_tag = resolve_region_source_tag(in_cn, in_intl);
        let (tags, badges) = parse_model_tags_and_badges(raw_tags_map.get(&id), source_tag);
        let tags_cn = in_cn.then(|| parse_model_tags_and_badges(cn_tags_map.get(&id), "国内版").0);
        let tags_intl = in_intl.then(|| parse_model_tags_and_badges(intl_tags_map.get(&id), "国际版").0);

        let mut custom_effort = None;
        if let Some(cfg) = custom_settings.get(&id) {
            custom_effort = cfg.get("reasoning_effort").and_then(|v| v.as_str()).map(|s| s.to_string());
        }

        let unavail_set = if in_cn && !in_intl {
            cn.unavailable.unwrap_or(fallback_unavailable)
        } else if in_intl && !in_cn {
            intl.unavailable.unwrap_or(fallback_unavailable)
        } else if active_region == super::shared::AccountRegion::Intl {
            intl.unavailable.or(cn.unavailable).unwrap_or(fallback_unavailable)
        } else {
            cn.unavailable.or(intl.unavailable).unwrap_or(fallback_unavailable)
        };

        list.push(ModelMetaItem {
            id: id.clone(),
            name,
            credits,
            credits_cn,
            credits_intl,
            tags_cn,
            tags_intl,
            max_input_tokens: max_input,
            max_output_tokens: max_output,
            upstream_max_input_tokens: upstream_max_input,
            supports_reasoning,
            can_disable_thinking,
            supported_efforts,
            default_effort,
            description: desc,
            tags,
            badges,
            custom_context_window: None,
            custom_reasoning_effort: custom_effort,
            efforts_source,
            availability: if unavail_set.contains(&id) {
                "unavailable".to_string()
            } else {
                "available".to_string()
            },
        });
    }

    list
}

type SelectedAccount = (String, serde_json::Value);

fn select_dual_region_accounts(
    st: &super::shared::AccountsState,
    now_ms: i64,
) -> Result<(Option<SelectedAccount>, Option<SelectedAccount>), String> {
    let cn_acct =
        super::shared::select_account_for_region(st, super::shared::AccountRegion::Cn, now_ms);
    let intl_acct =
        super::shared::select_account_for_region(st, super::shared::AccountRegion::Intl, now_ms);
    if cn_acct.is_none() && intl_acct.is_none() {
        if st.accounts.is_empty() {
            return Err("当前未登录任何账号".to_string());
        }
        return Err("当前没有可用的账号（所有账号均已禁用、授权失效或凭据无法解密）".to_string());
    }
    Ok((cn_acct, intl_acct))
}

#[tauri::command]
pub async fn models_fetch_all(region: Option<String>) -> Result<Vec<ModelMetaItem>, String> {
    use super::shared::AccountRegion;

    let st = load_accounts_state()?;
    let explicit_region = match region.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(AccountRegion::parse(raw)?),
        None => None,
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    // 上游出口按账号区域选（国际版 token 打国内站会被边缘 401，且 v2 models 在国际站为 404），绕过环境代理避免节点故障
    let client = super::shared::upstream_client(30);
    let custom_settings = load_model_settings();

    if let Some(r) = explicit_region {
        let (target_uid, mut session) = super::shared::select_account_for_region(&st, r, now_ms)
            .ok_or_else(|| {
                format!(
                    "当前没有可用的{}账号，请先授权登录或导入{}账号",
                    r.label(),
                    r.label()
                )
            })?;
        let (url, token, acct_uid) = extract_model_request_target(&mut session)?;
        let list = fetch_models_single_url(&client, r.label(), &url, &token, &acct_uid).await?;
        let unavail = load_unavailable_models(&target_uid);
        let (cn, intl) = match r {
            AccountRegion::Cn => (
                RegionModelsInput { models: list, unavailable: Some(&unavail) },
                RegionModelsInput { models: Vec::new(), unavailable: None },
            ),
            AccountRegion::Intl => (
                RegionModelsInput { models: Vec::new(), unavailable: None },
                RegionModelsInput { models: list, unavailable: Some(&unavail) },
            ),
        };
        return Ok(build_model_meta_items(cn, intl, r, &custom_settings, &unavail));
    }

    let (cn_acct, intl_acct) = select_dual_region_accounts(&st, now_ms)?;

    let active_region = super::shared::account_region_of(
        st.accounts.get(&st.active_uid).and_then(|s| s.get("auth")),
    );
    let fallback_unavail = load_unavailable_models(&st.active_uid);
    let cn_uid = cn_acct.as_ref().map(|(u, _)| u.clone());
    let intl_uid = intl_acct.as_ref().map(|(u, _)| u.clone());

    let (cn_models, intl_models) = match (cn_acct, intl_acct) {
        (Some((_, mut cn_sess)), Some((_, mut intl_sess))) => {
            let cn_target = extract_model_request_target(&mut cn_sess);
            let intl_target = extract_model_request_target(&mut intl_sess);
            match (cn_target, intl_target) {
                (Ok((cn_url, ct, cu)), Ok((intl_url, it, iu))) => {
                    fetch_dual_region_models(&client, (&cn_url, &ct, &cu), (&intl_url, &it, &iu))
                        .await?
                }
                (Ok((cn_url, ct, cu)), Err(ie)) => {
                    let cn_res =
                        fetch_models_single_url(&client, "国内版", &cn_url, &ct, &cu).await;
                    combine_dual_endpoint_models(cn_res, Err(ie))?
                }
                (Err(ce), Ok((intl_url, it, iu))) => {
                    let intl_res =
                        fetch_models_single_url(&client, "国际版", &intl_url, &it, &iu).await;
                    combine_dual_endpoint_models(Err(ce), intl_res)?
                }
                (Err(ce), Err(ie)) => {
                    return Err(format!("获取模型列表失败：{ce}；{ie}"));
                }
            }
        }
        (Some((_, mut cn_sess)), None) => {
            let (url, token, acct_uid) = extract_model_request_target(&mut cn_sess)?;
            let list = fetch_models_single_url(&client, "国内版", &url, &token, &acct_uid).await?;
            (list, Vec::new())
        }
        (None, Some((_, mut intl_sess))) => {
            let (url, token, acct_uid) = extract_model_request_target(&mut intl_sess)?;
            let list = fetch_models_single_url(&client, "国际版", &url, &token, &acct_uid).await?;
            (Vec::new(), list)
        }
        (None, None) => return Err("当前未登录任何账号".to_string()),
    };

    let cn_unavail = cn_uid.as_deref().map(load_unavailable_models);
    let intl_unavail = intl_uid.as_deref().map(load_unavailable_models);
    Ok(build_model_meta_items(
        RegionModelsInput {
            models: cn_models,
            unavailable: cn_unavail.as_ref(),
        },
        RegionModelsInput {
            models: intl_models,
            unavailable: intl_unavail.as_ref(),
        },
        active_region,
        &custom_settings,
        &fallback_unavail,
    ))
}

#[tauri::command]
pub fn model_save_config(model_id: String, _context_window: Option<i64>, reasoning_effort: Option<String>) -> Result<String, String> {
    let mut settings = load_model_settings();
    let entry = settings.entry(model_id.clone()).or_insert_with(|| serde_json::json!({}));
    if let Some(obj) = entry.as_object_mut() {
        // 上下文手改功能已废除：始终移除 context_window，不再保存手改窗口
        obj.remove("context_window");

        if let Some(ref re) = reasoning_effort {
            if re == "default" || re.is_empty() {
                obj.remove("reasoning_effort");
            } else {
                obj.insert("reasoning_effort".into(), serde_json::json!(re));
            }
        } else {
            obj.remove("reasoning_effort");
        }
    }

    save_model_settings(&settings)?;
    Ok(format!("模型 {model_id} 配置已保存"))
}

// ---------------------------------------------------------------------------
// 积分查询 (Usage & Quota)
// ---------------------------------------------------------------------------

fn parse_usage_query_response(status: u16, raw_text: &str) -> Result<serde_json::Value, String> {
    if status == 401 {
        return Err("积分查询鉴权失效（HTTP 401），请刷新 Token 或重新网页授权登录".to_string());
    }
    let body: serde_json::Value = serde_json::from_str(raw_text).map_err(|e| {
        if !(200..300).contains(&status) {
            format!("积分接口返回 HTTP {status}")
        } else {
            e.to_string()
        }
    })?;
    if body.get("code").and_then(|v| v.as_i64()) != Some(0) {
        return Err(format!("积分查询失败: {}", body.get("msg").unwrap_or(&body)));
    }
    if !(200..300).contains(&status) {
        return Err(format!("积分接口返回 HTTP {status}"));
    }
    Ok(body)
}

pub(crate) fn parse_usage_summary_from_data(
    uid: String,
    nickname: String,
    data: &serde_json::Value,
) -> UsageSummary {
    let parsed = wb2a_kernel::billing::parse_usage_payload(data);
    let packages = parsed
        .get("packages")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|p| UsagePackage {
                    code: p
                        .get("code")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    total: p.get("total").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    remain: p.get("remain").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    used: p.get("used").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    unit: p
                        .get("unit")
                        .and_then(|v| v.as_str())
                        .unwrap_or("credits")
                        .to_string(),
                })
                .collect()
        })
        .unwrap_or_default();

    UsageSummary {
        uid,
        nickname,
        total: parsed.get("total").and_then(|v| v.as_f64()).unwrap_or(0.0),
        remain: parsed.get("remain").and_then(|v| v.as_f64()).unwrap_or(0.0),
        used: parsed.get("used").and_then(|v| v.as_f64()).unwrap_or(0.0),
        is_paid_user: parsed
            .get("is_paid_user")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        packages,
    }
}

#[tauri::command]
pub async fn usage_query(uid: Option<String>) -> Result<UsageSummary, String> {
    let st = load_accounts_state()?;
    let target_uid = uid.unwrap_or_else(|| st.active_uid.clone());
    let mut session = st
        .accounts
        .get(&target_uid)
        .cloned()
        .ok_or_else(|| "当前未登录任何账号".to_string())?;
    super::shared::ensure_session_decrypted(&mut session)?;

    let auth = session.get("auth").ok_or("auth 数据不存在")?;
    let account = session.get("account").ok_or("account 数据不存在")?;
    let token = auth.get("accessToken").and_then(|v| v.as_str()).ok_or("缺少 accessToken")?;
    let acct_uid = account.get("uid").and_then(|v| v.as_str()).unwrap_or_default();
    let nickname = account.get("nickname").and_then(|v| v.as_str()).unwrap_or("—").to_string();

    // 上游出口按账号区域选（国际版 token 打国内站会被边缘 401），绕过环境代理避免节点故障
    let client = super::shared::upstream_client(30);
    let resp = client
        .post(format!("{}/billing/meter/get-user-resource-summary", super::shared::upstream_base_for(auth)))
        .header("Authorization", format!("Bearer {token}"))
        .header("X-User-Id", acct_uid)
        .header("Content-Type", "application/json")
        .header("User-Agent", "workbuddy2api/2.0")
        .body("{}")
        .send()
        .await
        .map_err(|e| format!("积分接口连接失败: {e}"))?;

    let status = resp.status().as_u16();
    let raw_text = resp.text().await.map_err(|e| format!("读取积分响应失败: {e}"))?;
    let body = parse_usage_query_response(status, &raw_text)?;
    let data = body.get("data").ok_or("积分响应缺少 data 字段")?;

    Ok(parse_usage_summary_from_data(target_uid, nickname, data))
}


// ---------------------------------------------------------------------------
// 单元测试：思考档位矩阵解析口径
// ---------------------------------------------------------------------------

#[cfg(test)]
mod model_entry_parsing_tests {
    use super::*;

    fn entry(json: &str) -> serde_json::Value {
        serde_json::from_str(json).unwrap()
    }

    /// 核心回归：上报给客户端的窗口必须是最高可用（supportedLengths / maxLength / maxInputTokens / maxAllowedSize 最大值），
    /// 确保 12 个 1M 档模型对客户端报出真实 1,000,000 窗口，避免早早被压缩。
    #[test]
    fn default_window_resolves_to_highest_available() {
        let m = entry(r#"{"id":"a","maxInputTokens":1000000,
                         "contextWindow":{"defaultLength":300000,"supportedLengths":[300000,1000000]}}"#);
        let (ctx, hard) = resolve_context_windows(&m);
        assert_eq!(ctx, 1_000_000, "必须取最高可用作为默认窗口");
        assert_eq!(hard, Some(1_000_000), "硬上限应保留在独立字段");

        let m_max = entry(r#"{"id":"a","maxInputTokens":1000000,
                             "contextWindow":{"defaultLength":300000,"maxLength":1000000}}"#);
        let (ctx_max, _) = resolve_context_windows(&m_max);
        assert_eq!(ctx_max, 1_000_000, "maxLength 存在时也应计入最高可用");

        // 若只有 defaultLength 且无其他更高候选，取 defaultLength
        let m_only_dl = entry(r#"{"id":"a","contextWindow":{"defaultLength":300000}}"#);
        let (ctx_dl, _) = resolve_context_windows(&m_only_dl);
        assert_eq!(ctx_dl, 300_000, "仅有 defaultLength 时取该值");
    }

    /// `contextWindow.defaultLength` 缺失 → 回退 `maxInputTokens`（兼容老条目）。
    #[test]
    fn default_window_falls_back_to_hard_limit_when_default_missing() {
        let m = entry(r#"{"id":"a","maxInputTokens":1000000}"#);
        let (ctx, hard) = resolve_context_windows(&m);
        assert_eq!(ctx, 1_000_000);
        assert_eq!(hard, Some(1_000_000));

        // contextWindow 存在但 defaultLength 缺失/非法（0/负数/非整数）同样回退
        for json in [
            r#"{"id":"a","maxInputTokens":64000,"contextWindow":{}}"#,
            r#"{"id":"a","maxInputTokens":64000,"contextWindow":{"defaultLength":0}}"#,
            r#"{"id":"a","maxInputTokens":64000,"contextWindow":{"defaultLength":-5}}"#,
            r#"{"id":"a","maxInputTokens":64000,"contextWindow":{"defaultLength":"300000"}}"#,
            r#"{"id":"a","maxInputTokens":64000,"contextWindow":null}"#,
        ] {
            let (ctx, _) = resolve_context_windows(&entry(json));
            assert_eq!(ctx, 64_000, "非法/缺失的 defaultLength 应回退硬上限：{json}");
        }
    }

    /// 硬上限取值口径保持既有：`maxInputTokens` 优先，回退 `maxAllowedSize`；非正数视为缺失。
    #[test]
    fn hard_limit_prefers_max_input_tokens_then_max_allowed_size() {
        assert_eq!(upstream_hard_limit(&entry(r#"{"maxInputTokens":10,"maxAllowedSize":20}"#)), Some(10));
        assert_eq!(upstream_hard_limit(&entry(r#"{"maxAllowedSize":20}"#)), Some(20));
        assert_eq!(upstream_hard_limit(&entry(r#"{"maxInputTokens":0,"maxAllowedSize":20}"#)), Some(20));
        assert_eq!(upstream_hard_limit(&entry(r#"{"maxInputTokens":-1}"#)), None);
        assert_eq!(upstream_hard_limit(&entry(r#"{}"#)), None);
    }

    /// 两个字段都缺失 → 内置兜底 200000（既有行为，勿改）。
    #[test]
    fn missing_windows_fall_back_to_builtin_default() {
        let (ctx, hard) = resolve_context_windows(&entry(r#"{"id":"a"}"#));
        assert_eq!(ctx, FALLBACK_CONTEXT_WINDOW);
        assert_eq!(ctx, 200_000);
        assert_eq!(hard, None);
    }

    /// 剔除口径：无 id / `disabled === true` / 历史黑名单。
    #[test]
    fn drop_rules_cover_disabled_and_legacy_blacklist() {
        assert!(is_model_entry_dropped(&entry(r#"{"id":""}"#)));
        assert!(is_model_entry_dropped(&entry(r#"{}"#)));
        assert!(is_model_entry_dropped(&entry(r#"{"id":"hunyuan-image-v3.0"}"#)));
        assert!(is_model_entry_dropped(&entry(r#"{"id":"x","disabled":true}"#)));
        // disabled 非 true（false / 缺失 / 非布尔）不剔除
        assert!(!is_model_entry_dropped(&entry(r#"{"id":"x"}"#)));
        assert!(!is_model_entry_dropped(&entry(r#"{"id":"x","disabled":false}"#)));
        assert!(!is_model_entry_dropped(&entry(r#"{"id":"x","disabled":"true"}"#)));
    }

    /// 描述截断到 512 字符；短文本原样保留；多字节字符不得被切开。
    #[test]
    fn description_is_truncated_to_512_chars_on_char_boundary() {
        let short = "短描述";
        assert_eq!(truncate_description(short), short);

        let exactly = "a".repeat(DESCRIPTION_MAX_CHARS);
        assert_eq!(truncate_description(&exactly), exactly);

        let long = "a".repeat(DESCRIPTION_MAX_CHARS + 100);
        assert_eq!(truncate_description(&long).chars().count(), DESCRIPTION_MAX_CHARS);
        assert_eq!(truncate_description(&long), exactly);

        // 全中文（每字符 3 字节）：按字符截断，结果仍是合法 UTF-8 且长度正确
        let cn = "中".repeat(DESCRIPTION_MAX_CHARS + 10);
        let got = truncate_description(&cn);
        assert_eq!(got.chars().count(), DESCRIPTION_MAX_CHARS);
        assert_eq!(got, "中".repeat(DESCRIPTION_MAX_CHARS));
    }
}

#[cfg(test)]
mod reasoning_matrix_tests {
    use super::*;

    fn cat(id: &str) -> Option<&'static EffortCatalog> {
        lookup_effort_catalog(id)
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// 上游下发完整矩阵（含覆盖表未知的档位）→ 以上游为准，不判为半截。
    #[test]
    fn upstream_superset_wins() {
        let (efforts, source) = resolve_reasoning_matrix(
            s(&["low", "high", "max", "ultra"]), None, cat("deepseek-v4.1-flash"));
        assert_eq!(efforts, s(&["low", "high", "max", "ultra"]));
        assert_eq!(source, "upstream");
    }

    /// 上游档位与覆盖表等长且完全相同 → 上游（非半截）。
    #[test]
    fn upstream_equal_matrix_stays_upstream() {
        let (efforts, source) = resolve_reasoning_matrix(
            s(&["low", "high", "max"]), None, cat("deepseek-v4.1-flash"));
        assert_eq!(efforts, s(&["low", "high", "max"]));
        assert_eq!(source, "upstream");
    }

    /// 上游只给覆盖表的严格子集 → 判为半截矩阵，按覆盖表补全。
    #[test]
    fn upstream_subset_merges_to_catalog() {
        let (efforts, source) = resolve_reasoning_matrix(
            s(&["high"]), None, cat("deepseek-v4.1-flash"));
        assert_eq!(efforts, s(&["low", "high", "max"]));
        assert_eq!(source, "merged");
    }

    /// 上游子集但含覆盖表未知档位 → 不是子集，以上游为准（不丢未知档位）。
    #[test]
    fn upstream_subset_with_unknown_effort_wins() {
        let (efforts, source) = resolve_reasoning_matrix(
            s(&["high", "turbo"]), None, cat("deepseek-v4.1-flash"));
        assert_eq!(efforts, s(&["high", "turbo"]));
        assert_eq!(source, "upstream");
    }

    /// 上游完全没下发 → 覆盖表。
    #[test]
    fn no_upstream_matrix_falls_back_to_catalog() {
        let (efforts, source) = resolve_reasoning_matrix(
            Vec::new(), None, cat("deepseek-v4.1-flash"));
        assert_eq!(efforts, s(&["low", "high", "max"]));
        assert_eq!(source, "catalog");
    }

    /// 上游没下发、覆盖表也没有 → 退回扁平 effort 字段。
    #[test]
    fn no_upstream_no_catalog_uses_flat_effort() {
        let (efforts, source) = resolve_reasoning_matrix(
            Vec::new(), Some("high"), None);
        assert_eq!(efforts, s(&["high"]));
        assert_eq!(source, "upstream");
    }

    /// 三处都空 → 空矩阵，不 panic。
    #[test]
    fn all_empty_yields_empty_matrix() {
        let (efforts, source) = resolve_reasoning_matrix(Vec::new(), None, None);
        assert!(efforts.is_empty());
        assert_eq!(source, "upstream");
    }

    /// 覆盖表与官方实测矩阵逐项一致（防止 Rust 侧与测试注释漂移）。
    #[test]
    fn catalog_entries_are_present_and_shaped() {
        for id in ["deepseek-v4.1-flash", "deepseek-v4-pro", "deepseek-v4-flash",
                   "glm-5.3", "glm-5.3-flash", "glm-5.2",
                   "hy3", "hy3-x", "hy4-preview", "gpt-6-astra"] {
            let c = cat(id).unwrap_or_else(|| panic!("覆盖表缺少 {id}"));
            assert!(!c.efforts.is_empty(), "{id} 档位为空");
            assert!(c.efforts.contains(&c.default_effort),
                "{id} 默认档 {} 不在档位列表里", c.default_effort);
        }
    }

    /// onlyReasoning 的模型不得开放关闭思考。
    #[test]
    fn only_reasoning_models_deny_disable() {
        for id in ["hy3", "hy3-x", "hy4-preview"] {
            assert!(!cat(id).unwrap().can_disable_thinking,
                "{id} 是 onlyReasoning 模型，不应允许关闭思考");
        }
    }

    /// 标签与 badge 解析测试
    #[test]
    fn test_parse_model_tags_and_badges() {
        let raw = vec![
            serde_json::Value::String("  craft  ".to_string()),
            serde_json::Value::String("badge:限时免费:#FF0000".to_string()),
            serde_json::Value::String("badge:夜间免费:#1E90FF".to_string()),
            serde_json::Value::String("badge:夜间免费:#1E90FF".to_string()), // 重复项应被自动去重
            serde_json::Value::String("badge:夜间折扣:#1E90FF".to_string()),
            serde_json::Value::String("badge:独家优惠:#FF0000".to_string()),
            serde_json::Value::String("badge:未知活动:invalid-color".to_string()),
        ];
        let (tags, badges) = parse_model_tags_and_badges(Some(&raw), "双端");
        assert_eq!(tags, vec!["双端", "限时免费", "夜间免费", "夜间折扣", "独家优惠", "未知活动"]);
        assert_eq!(badges.len(), 5);
        assert_eq!(badges[0], ModelBadge {
            text: "限时免费".to_string(),
            color: "#FF0000".to_string(),
            kind: "limited_free".to_string(),
        });
        assert_eq!(badges[1], ModelBadge {
            text: "夜间免费".to_string(),
            color: "#1E90FF".to_string(),
            kind: "night_free".to_string(),
        });
        assert_eq!(badges[2], ModelBadge {
            text: "夜间折扣".to_string(),
            color: "#1E90FF".to_string(),
            kind: "night_discount".to_string(),
        });
        assert_eq!(badges[3], ModelBadge {
            text: "独家优惠".to_string(),
            color: "#FF0000".to_string(),
            kind: "exclusive".to_string(),
        });
        assert_eq!(badges[4], ModelBadge {
            text: "未知活动".to_string(),
            color: "#3B82F6".to_string(),
            kind: "general".to_string(),
        });
    }

    #[test]
    fn test_merge_models_union_tags_and_badges() {
        // 模拟 CodeBuddy 有 tags A，WorkBuddy 有 tags B，双端融合必须保留两端 badge 与 tag
        let cb_tags = vec![serde_json::Value::String("badge:夜间免费:#1E90FF".to_string())];
        let wb_tags = vec![serde_json::Value::String("badge:夜间折扣:#1E90FF".to_string())];
        let mut combined = cb_tags;
        combined.extend(wb_tags);
        let (tags, badges) = parse_model_tags_and_badges(Some(&combined), "双端");
        assert_eq!(tags, vec!["双端", "夜间免费", "夜间折扣"]);
        assert_eq!(badges.len(), 2);
        assert_eq!(badges[0].kind, "night_free");
        assert_eq!(badges[1].kind, "night_discount");
    }

    #[test]
    fn usage_query_response_surfaces_401_html_cleanly() {
        let err = parse_usage_query_response(
            401,
            "<html><head><title>401 Authorization Required</title></head></html>",
        )
        .unwrap_err();
        assert!(err.contains("401"));
        assert!(err.contains("授权") || err.contains("登录"));
    }

    #[test]
    fn gpt_premarked_matches_wb2a_types_registry() {
        assert_eq!(GPT_PREMARKED, wb2a_types::GPT_PREMARKED);
    }

    fn spawn_single_http_response(status_line: &str, body: &str) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn models_fetch_surfaces_real_http_errors_and_allows_partial_merge() {
        let client = super::super::shared::upstream_client(10);

        // 1. 双端 401 / 502：必须暴露真实 HTTP 状态与鉴权提示，而不是吞成泛化错误
        let (cb_401, h1) = spawn_single_http_response("401 Unauthorized", r#"{"code":401,"msg":"bad token"}"#);
        let (wb_502, h2) = spawn_single_http_response("502 Bad Gateway", "bad gateway");
        let err = tauri::async_runtime::block_on(fetch_dual_region_models(
            &client,
            (&cb_401, "cn-tok", "cn-u1"),
            (&wb_502, "intl-tok", "intl-u1"),
        ))
        .unwrap_err();
        let _ = h1.join();
        let _ = h2.join();
        assert!(err.contains("401") && err.contains("鉴权"), "应透传 401 鉴权提示: {err}");
        assert!(err.contains("502"), "应透传另一端 502 状态: {err}");

        // 2. 一端失败 + 另一端可用：保留可用端结果（部分合并）
        let (cb_500, h3) = spawn_single_http_response("500 Internal Server Error", "{}");
        let (wb_ok, h4) = spawn_single_http_response("200 OK", r#"{"code":0,"data":{"models":[{"id":"wb-only"}]}}"#);
        let (cb_list, wb_list) = tauri::async_runtime::block_on(fetch_dual_region_models(
            &client,
            (&cb_500, "cn-tok", "cn-u1"),
            (&wb_ok, "intl-tok", "intl-u1"),
        ))
        .expect("单端可用时不应整体报错");
        let _ = h3.join();
        let _ = h4.join();
        assert!(cb_list.is_empty());
        assert_eq!(wb_list.len(), 1);
        assert_eq!(wb_list[0]["id"], "wb-only");

        // 3. 双端均正常返回 200 空列表：返回 Ok(([], [])) 而非报错
        let (cb_empty, h5) = spawn_single_http_response("200 OK", r#"{"code":0,"data":{"models":[]}}"#);
        let (wb_empty, h6) = spawn_single_http_response("200 OK", r#"{"code":0,"data":{"models":[]}}"#);
        let (c0, w0) = tauri::async_runtime::block_on(fetch_dual_region_models(
            &client,
            (&cb_empty, "cn-tok", "cn-u1"),
            (&wb_empty, "intl-tok", "intl-u1"),
        ))
        .expect("双端 200 空列表不应误报网络失败");
        let _ = h5.join();
        let _ = h6.join();
        assert!(c0.is_empty() && w0.is_empty());

        // 4. code != 0 / 非法 JSON / 连接拒绝均给出明确错误信息
        assert!(parse_models_endpoint_payload("国内版", 200, r#"{"code":11128,"msg":"denied"}"#)
            .unwrap_err()
            .contains("denied"));
        assert!(parse_models_endpoint_payload("国际版", 200, "not-json")
            .unwrap_err()
            .contains("JSON"));
        let unused_port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let closed_url = format!("http://127.0.0.1:{unused_port}");
        let net_err = tauri::async_runtime::block_on(fetch_dual_region_models(
            &client,
            (&closed_url, "cn-tok", "cn-u1"),
            (&closed_url, "intl-tok", "intl-u1"),
        ))
        .unwrap_err();
        assert!(net_err.contains("请求失败"), "网络故障应透传连接失败信息: {net_err}");

        // 5. 一端返回 200 空列表 + 另一端失败（502）：空列表不能遮蔽另一端真实错误
        let (cb_e5, h7) = spawn_single_http_response("200 OK", r#"{"code":0,"data":{"models":[]}}"#);
        let (wb_502b, h8) = spawn_single_http_response("502 Bad Gateway", "bad gateway");
        let half_empty_err = tauri::async_runtime::block_on(fetch_dual_region_models(
            &client,
            (&cb_e5, "cn-tok", "cn-u1"),
            (&wb_502b, "intl-tok", "intl-u1"),
        ))
        .unwrap_err();
        let _ = h7.join();
        let _ = h8.join();
        assert!(half_empty_err.contains("502"), "空列表端不应吞掉另一端 502: {half_empty_err}");

        let (cb_502b, h9) = spawn_single_http_response("502 Bad Gateway", "bad gateway");
        let (wb_e5, h10) = spawn_single_http_response("200 OK", r#"{"code":0,"data":{"models":[]}}"#);
        let half_empty_err2 = tauri::async_runtime::block_on(fetch_dual_region_models(
            &client,
            (&cb_502b, "cn-tok", "cn-u1"),
            (&wb_e5, "intl-tok", "intl-u1"),
        ))
        .unwrap_err();
        let _ = h9.join();
        let _ = h10.join();
        assert!(half_empty_err2.contains("502"), "空列表端不应吞掉另一端 502: {half_empty_err2}");
    }

    #[test]
    fn usage_summary_excludes_non_credit_packages_and_parses_numeric_capacities() {
        let data = serde_json::json!({
            "IsPaidUser": true,
            "Packages": [
                {
                    "PackageCode": "CREDIT-1",
                    "CapacityUnit": "CREDITS",
                    "CycleTotalCapacity": 1000,
                    "CycleRemainCapacity": 750.5,
                    "CycleUsedCapacity": "249.5"
                },
                {
                    "PackageCode": "LEGACY-EMPTY",
                    "CapacityUnit": "   ",
                    "CycleTotalCapacity": "200",
                    "CycleRemainCapacity": "150",
                    "CycleUsedCapacity": "50"
                },
                {
                    "PackageCode": "SINGULAR-CREDIT",
                    "CapacityUnit": " credit ",
                    "CycleTotalCapacity": "100",
                    "CycleRemainCapacity": "60",
                    "CycleUsedCapacity": "40"
                },
                {
                    "PackageCode": "RESOURCE-POINT",
                    "CapacityUnit": "point",
                    "CycleTotalCapacity": "10000",
                    "CycleRemainCapacity": "9999",
                    "CycleUsedCapacity": "1"
                },
                {
                    "PackageCode": "RAW-TOKENS",
                    "CapacityUnit": "tokens",
                    "CycleTotalCapacity": 500000,
                    "CycleRemainCapacity": 400000,
                    "CycleUsedCapacity": 100000
                }
            ]
        });

        let summary = parse_usage_summary_from_data("u1".into(), "alice".into(), &data);
        assert_eq!(summary.uid, "u1");
        assert_eq!(summary.nickname, "alice");
        assert!(summary.is_paid_user);
        assert!((summary.total - 1300.0).abs() < 1e-6);
        assert!((summary.remain - 960.5).abs() < 1e-6);
        assert!((summary.used - 339.5).abs() < 1e-6);
        assert_eq!(summary.packages.len(), 3);
        assert_eq!(summary.packages[0].code, "CREDIT-1");
        assert_eq!(summary.packages[1].unit, "credits");
        assert_eq!(summary.packages[2].unit, "credit");
    }

    #[test]
    fn models_url_for_auth_routes_cn_and_intl_without_cross_region_noise() {
        let cn_auth = serde_json::json!({"domain": "www.codebuddy.cn"});
        let intl_auth = serde_json::json!({"realm": "global", "domain": "www.workbuddy.ai"});

        assert_eq!(
            models_url_for_auth(&cn_auth),
            "https://copilot.tencent.com/v2/enterprises/personal/models"
        );
        assert_eq!(
            models_url_for_auth(&intl_auth),
            "https://www.workbuddy.ai/v3/config"
        );
    }

    #[test]
    fn merge_dual_region_models_labels_cn_intl_dual_and_scoped_availability() {
        use super::super::shared::AccountRegion;
        use std::collections::HashSet;

        assert_eq!(resolve_region_source_tag(true, false), "国内版");
        assert_eq!(resolve_region_source_tag(false, true), "国际版");
        assert_eq!(resolve_region_source_tag(true, true), "双端");

        let cn_models = vec![
            serde_json::json!({"id": "shared", "credits": "1x", "tags": ["badge:夜间免费:#1E90FF"]}),
            serde_json::json!({"id": "cn-only", "credits": "0.5x"}),
            serde_json::json!({"id": "intl-only-dropped-cn", "disabled": true}),
        ];
        let intl_models = vec![
            serde_json::json!({"id": "shared", "credits": "2x", "tags": ["badge:夜间折扣:#1E90FF"]}),
            serde_json::json!({"id": "intl-only", "credits": "3x"}),
            serde_json::json!({"id": "intl-only-dropped-cn", "credits": "1x"}),
        ];

        let mut cn_unavail = HashSet::new();
        cn_unavail.insert("cn-only".to_string());
        let mut intl_unavail = HashSet::new();
        intl_unavail.insert("shared".to_string());
        let fallback_unavail = HashSet::new();
        let custom_settings = HashMap::new();

        let items = build_model_meta_items(
            RegionModelsInput { models: cn_models, unavailable: Some(&cn_unavail) },
            RegionModelsInput { models: intl_models, unavailable: Some(&intl_unavail) },
            AccountRegion::Intl,
            &custom_settings,
            &fallback_unavail,
        );

        let by_id: HashMap<&str, &ModelMetaItem> = items.iter().map(|m| (m.id.as_str(), m)).collect();
        assert_eq!(by_id.len(), 4);

        let shared = by_id["shared"];
        assert_eq!(shared.credits, "2x", "活跃区域（国际版）元数据应优先");
        assert_eq!(shared.credits_cn.as_deref(), Some("1x"), "双端模型必须同时保留国内版倍率");
        assert_eq!(shared.credits_intl.as_deref(), Some("2x"), "双端模型必须同时保留国际版倍率");
        assert_eq!(shared.tags_cn.as_deref(), Some(&["国内版".to_string(), "夜间免费".to_string()][..]));
        assert_eq!(shared.tags_intl.as_deref(), Some(&["国际版".to_string(), "夜间折扣".to_string()][..]));
        assert_eq!(shared.tags, vec!["双端", "夜间折扣", "夜间免费"]);
        assert_eq!(shared.availability, "unavailable", "双端模型应跟随活跃区域账号可用性");

        let cn_only = by_id["cn-only"];
        assert_eq!(cn_only.credits_cn.as_deref(), Some("0.5x"));
        assert_eq!(cn_only.credits_intl, None);
        assert_eq!(cn_only.tags_cn.as_deref(), Some(&["国内版".to_string()][..]));
        assert_eq!(cn_only.tags_intl, None);
        assert_eq!(cn_only.tags, vec!["国内版"]);
        assert_eq!(cn_only.availability, "unavailable", "国内独有模型应检查国内账号可用性");

        let intl_only = by_id["intl-only"];
        assert_eq!(intl_only.credits_cn, None);
        assert_eq!(intl_only.credits_intl.as_deref(), Some("3x"));
        assert_eq!(intl_only.tags_cn, None);
        assert_eq!(intl_only.tags_intl.as_deref(), Some(&["国际版".to_string()][..]));
        assert_eq!(intl_only.tags, vec!["国际版"]);
        assert_eq!(intl_only.availability, "available");

        let dropped_in_cn = by_id["intl-only-dropped-cn"];
        assert_eq!(dropped_in_cn.tags, vec!["国际版"], "一端 disabled 的条目不应被计入双端");
    }

    #[test]
    fn select_dual_region_accounts_never_bypasses_eligibility_for_active_uid() {
        let now_ms = 1_700_000_000_000i64;
        let valid_exp = now_ms + 3_600_000;

        let empty_st = super::super::shared::AccountsState {
            active_uid: String::new(),
            accounts: HashMap::new(),
        };
        assert!(select_dual_region_accounts(&empty_st, now_ms)
            .unwrap_err()
            .contains("未登录"));

        let mut ineligible = HashMap::new();
        ineligible.insert(
            "active-disabled".to_string(),
            serde_json::json!({
                "disabled": true,
                "auth": {"accessToken": "tok-d", "domain": "www.codebuddy.cn", "expiresAt": valid_exp}
            }),
        );
        ineligible.insert(
            "other-invalid".to_string(),
            serde_json::json!({
                "auth": {
                    "accessToken": "tok-i",
                    "realm": "global",
                    "domain": "www.workbuddy.ai",
                    "invalidReason": "  revoked  ",
                    "expiresAt": valid_exp
                }
            }),
        );
        let ineligible_st = super::super::shared::AccountsState {
            active_uid: "active-disabled".to_string(),
            accounts: ineligible,
        };
        let err = select_dual_region_accounts(&ineligible_st, now_ms).unwrap_err();
        assert!(
            err.contains("没有可用的账号"),
            "无合格账号时不得回退使用被禁用的 active_uid: {err}"
        );

        let mut active_invalid_map = HashMap::new();
        active_invalid_map.insert(
            "active-invalid".to_string(),
            serde_json::json!({
                "auth": {
                    "accessToken": "tok-bad",
                    "domain": "www.codebuddy.cn",
                    "invalidReason": "revoked",
                    "expiresAt": valid_exp
                }
            }),
        );
        let active_invalid_st = super::super::shared::AccountsState {
            active_uid: "active-invalid".to_string(),
            accounts: active_invalid_map,
        };
        assert!(
            select_dual_region_accounts(&active_invalid_st, now_ms).is_err(),
            "无合格账号时不得回退使用 invalidReason 的 active_uid"
        );

        let mut mixed = HashMap::new();
        mixed.insert(
            "active-disabled".to_string(),
            serde_json::json!({
                "disabled": true,
                "auth": {"accessToken": "tok-d", "domain": "www.codebuddy.cn", "expiresAt": valid_exp}
            }),
        );
        mixed.insert(
            "cn-ok".to_string(),
            serde_json::json!({
                "auth": {"accessToken": "tok-ok", "domain": "www.codebuddy.cn", "expiresAt": valid_exp}
            }),
        );
        let mixed_st = super::super::shared::AccountsState {
            active_uid: "active-disabled".to_string(),
            accounts: mixed,
        };
        let (cn, intl) = select_dual_region_accounts(&mixed_st, now_ms).unwrap();
        assert_eq!(cn.map(|(u, _)| u), Some("cn-ok".to_string()));
        assert!(intl.is_none());
    }
}

//! 用量统计聚合（usage_summary / usage_events）与 mtime/长度缓存

use serde::Deserialize;
use std::path::{Path, PathBuf};

use super::super::shared::local_app_dir;

// ---------------------------------------------------------------------------
// 用量统计（usage_summary）：聚合边车内核每请求写出的 JSONL 用量文件
// ---------------------------------------------------------------------------

/// 用量统计文件路径：%LOCALAPPDATA%\workbuddy2api\usage\usage.jsonl（proxy_start 传给边车）
fn usage_log_path() -> PathBuf {
    local_app_dir().join("usage").join("usage.jsonl")
}

/// 单行用量记录（与 `wb2a-kernel::storage::record_usage` 的 JSONL 字段一一对应）
#[derive(Deserialize, Debug, Default, Clone)]
struct UsageRecord {
    ts: i64,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    model: String,
    #[serde(default)]
    input_tokens: Option<i64>,
    #[serde(default)]
    output_tokens: Option<i64>,
    #[serde(default)]
    latency_ms: i64,
    #[serde(default)]
    ttft_ms: Option<i64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    retry_count: i64,
    #[serde(default)]
    retry_reason: Option<String>,
    #[serde(default)]
    requested_model: Option<String>,
    #[serde(default)]
    actual_model: Option<String>,
    #[serde(default)]
    fallback_reason: Option<String>,
}

/// 用量明细查询入参（缺省字段即不过滤；page 从 1 起）
#[derive(Debug, Default, Deserialize)]
struct UsageQuery {
    #[serde(default)]
    model: Option<String>,
    /// "ok" | "failed"（其他值按不过滤处理）
    #[serde(default)]
    status: Option<String>,
    /// 起始 epoch 毫秒（含）
    #[serde(default)]
    since_ms: Option<i64>,
    #[serde(default)]
    page: Option<usize>,
    #[serde(default)]
    page_size: Option<usize>,
}

// ——— 用量明细纯函数（TDD：测试见 usage_tests） ———

/// 按 model / status / since_ms 过滤。
/// model 为大小写不敏感子串匹配（便于搜 "terra" 这类片段）；空白串视为不过滤。
/// status 仅识别 "ok" / "failed"，其他值忽略。
fn filter_usage_records<'a>(records: &'a [UsageRecord], q: &UsageQuery) -> Vec<&'a UsageRecord> {
    let needle = q
        .model
        .as_deref()
        .map(|m| m.trim().to_lowercase())
        .filter(|m| !m.is_empty());
    let status = q
        .status
        .as_deref()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| s == "ok" || s == "failed");
    records
        .iter()
        .filter(|r| {
            if let Some(n) = &needle {
                if !r.model.to_lowercase().contains(n.as_str()) {
                    return false;
                }
            }
            match status.as_deref() {
                Some("ok") if !r.ok => return false,
                Some("failed") if r.ok => return false,
                _ => {}
            }
            if let Some(since) = q.since_ms {
                if r.ts < since {
                    return false;
                }
            }
            true
        })
        .collect()
}

/// 分页：返回 (当页条目, 总数, 总页数)。
/// page 从 1 起，0 或越界页收敛为空列表；page_size 为 0 时按 1 处理；
/// 空输入时 total_pages 仍为 1，避免前端除零。
fn paginate_usage_refs<'a>(
    items: &[&'a UsageRecord],
    page: usize,
    page_size: usize,
) -> (Vec<&'a UsageRecord>, usize, usize) {
    let total = items.len();
    let page_size = page_size.max(1);
    let total_pages = total.div_ceil(page_size).max(1);
    let page = page.max(1);
    let start = (page - 1).saturating_mul(page_size);
    let slice = if start < total {
        &items[start..(start + page_size).min(total)]
    } else {
        &[]
    };
    (slice.to_vec(), total, total_pages)
}

/// 按模型分组统计：requests 降序（并列保持首次出现顺序）。
/// 空模型名归入 "(未知)"；avg_latency_ms 为该组算术均值。
fn group_usage_by_model(records: &[UsageRecord]) -> Vec<serde_json::Value> {
    type Agg = (i64, i64, i64, i64, i64, i64); // requests, ok, failed, in, out, latency_sum
    let mut agg: std::collections::HashMap<String, Agg> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for r in records {
        let key = if r.model.is_empty() { "(未知)".to_string() } else { r.model.clone() };
        if !agg.contains_key(&key) {
            order.push(key.clone());
        }
        let e = agg.entry(key).or_insert((0, 0, 0, 0, 0, 0));
        e.0 += 1;
        if r.ok { e.1 += 1 } else { e.2 += 1 }
        e.3 += r.input_tokens.unwrap_or(0);
        e.4 += r.output_tokens.unwrap_or(0);
        e.5 += r.latency_ms;
    }
    let groups: Vec<serde_json::Value> = order
        .into_iter()
        .map(|k| {
            let (req, ok, failed, tin, tout, lat) = agg[&k];
            serde_json::json!({
                "model": k,
                "requests": req,
                "ok": ok,
                "failed": failed,
                "input_tokens": tin,
                "output_tokens": tout,
                "avg_latency_ms": if req > 0 { lat / req } else { 0 },
            })
        })
        .collect();
    let mut indexed: Vec<(usize, serde_json::Value)> = groups.into_iter().enumerate().collect();
    indexed.sort_by(|a, b| {
        let ra = b.1["requests"].as_i64().unwrap_or(0);
        let rb = a.1["requests"].as_i64().unwrap_or(0);
        ra.cmp(&rb).then(a.0.cmp(&b.0)) // 并列时按首次出现顺序
    });
    indexed.into_iter().map(|(_, v)| v).collect()
}

/// 组装用量明细查询响应：过滤 → 最新在前 → 分页 → 附加按模型分组分析。
/// 分析基于**过滤后全集**（不受分页影响），使前端筛选与分组口径一致。
fn query_usage_events(records: &[UsageRecord], q: &UsageQuery) -> serde_json::Value {
    let mut filtered: Vec<&UsageRecord> = filter_usage_records(records, q);
    filtered.sort_by_key(|a| std::cmp::Reverse(a.ts)); // 最新在前
    let page = q.page.unwrap_or(1).max(1);
    let page_size = q.page_size.unwrap_or(50).max(1); // 默认 50/页（对齐 EasyCLIProxyAPI）
    let (items, total, total_pages) = paginate_usage_refs(&filtered, page, page_size);
    let items_json: Vec<serde_json::Value> = items
        .iter()
        .map(|r| {
            serde_json::json!({
                "ts": r.ts,
                "model": r.model,
                "ok": r.ok,
                "input_tokens": r.input_tokens,
                "output_tokens": r.output_tokens,
                "latency_ms": r.latency_ms,
                "ttft_ms": r.ttft_ms,
                "error": r.error,
                "retry_count": r.retry_count,
                "retry_reason": r.retry_reason,
                "requested_model": r.requested_model,
                "actual_model": r.actual_model,
                "fallback_reason": r.fallback_reason,
            })
        })
        .collect();
    let filtered_owned: Vec<UsageRecord> = filtered.iter().map(|r| (*r).clone()).collect();
    serde_json::json!({
        "items": items_json,
        "total": total,
        "page": page,
        "page_size": page_size,
        "total_pages": total_pages,
        "analysis": { "models": group_usage_by_model(&filtered_owned) },
    })
}

/// 读取用量文件字节内容；超过 10MB 时只读末尾 10MB 并丢弃首个不完整行（避免解析半行）。
fn read_usage_tail_from_file(f: &mut std::fs::File, len: u64) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    const MAX: u64 = 10 * 1024 * 1024;
    let mut buf = Vec::with_capacity(len.min(MAX) as usize);
    if len > MAX {
        if f.seek(SeekFrom::End(-(MAX as i64))).is_err() || f.read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        // 从下一个换行符起取（起点极可能落在某行中间）
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            buf.drain(..=pos);
        } else {
            buf.clear();
        }
    } else if f.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    buf
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UsageFileSig {
    path: PathBuf,
    modified_ns: u128,
    len: u64,
}

#[derive(Default)]
struct UsageRecordsCache {
    sig: Option<UsageFileSig>,
    records: std::sync::Arc<Vec<UsageRecord>>,
    #[cfg(test)]
    parse_count: usize,
}

fn usage_records_cache() -> &'static std::sync::Mutex<UsageRecordsCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<UsageRecordsCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(UsageRecordsCache::default()))
}

fn usage_file_sig(path: &Path, meta: &std::fs::Metadata) -> UsageFileSig {
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    UsageFileSig {
        path: path.to_path_buf(),
        modified_ns,
        len: meta.len(),
    }
}

fn load_usage_records_cached(
    cache: &std::sync::Mutex<UsageRecordsCache>,
    path: &Path,
) -> std::sync::Arc<Vec<UsageRecord>> {
    let Ok(mut f) = std::fs::File::open(path) else {
        if let Ok(mut guard) = cache.lock() {
            guard.sig = None;
            guard.records = std::sync::Arc::new(Vec::new());
        }
        return std::sync::Arc::new(Vec::new());
    };
    let Ok(meta) = f.metadata() else {
        return std::sync::Arc::new(Vec::new());
    };
    let sig = usage_file_sig(path, &meta);
    if let Ok(guard) = cache.lock() {
        if guard.sig.as_ref() == Some(&sig) {
            return std::sync::Arc::clone(&guard.records);
        }
    }

    let bytes = read_usage_tail_from_file(&mut f, meta.len());
    let text = String::from_utf8_lossy(&bytes);
    let records: Vec<UsageRecord> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l.trim()).ok())
        .collect();
    let arc = std::sync::Arc::new(records);
    if let Ok(mut guard) = cache.lock() {
        guard.sig = Some(sig);
        guard.records = std::sync::Arc::clone(&arc);
        #[cfg(test)]
        {
            guard.parse_count += 1;
        }
    }
    arc
}

const MIN_GEN_WINDOW_MS: i64 = 200;
const MAX_PLAUSIBLE_TPS: f64 = 600.0;
const MAX_TTFB_GEN_RATIO: i64 = 20;

/// 生成窗口（latency - ttft）可信度守卫：
/// 长 TTFB + 短窗口攒批回吐会除出幻数，退回端到端 latency_ms 保留样本。
fn tps_duration_ms(output_tokens: i64, latency_ms: i64, ttft_ms: i64) -> i64 {
    if output_tokens >= 0 && ttft_ms >= 0 && latency_ms > ttft_ms {
        let gen_ms = latency_ms.saturating_sub(ttft_ms);
        if gen_ms >= MIN_GEN_WINDOW_MS {
            let rate = output_tokens as f64 * 1000.0 / gen_ms as f64;
            let ratio_ok = (ttft_ms as i128) <= (MAX_TTFB_GEN_RATIO as i128) * (gen_ms as i128);
            if ratio_ok && rate <= MAX_PLAUSIBLE_TPS {
                return gen_ms;
            }
        }
    }
    latency_ms
}

/// 计算已排序切片的线性分位（0.0..=1.0）；空切片返回 None。
fn percentile_sorted(sorted: &[i64], q: f64) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted.get(idx.min(sorted.len() - 1)).copied()
}

/// 聚合用量记录（纯函数，便于单测）：
/// - today 按「本地今日零点」epoch 毫秒（local_midnight_ms）切分；
/// - hourly 按 UTC 整点分桶（前端按本地时区渲染标签），固定最近 48 个含空桶；
/// - TPS = Σ输出tokens×1000 / Σ有效时长，生成窗口过短或疑似攒批回吐时退回端到端 latency_ms；
/// - 同步输出 input_missing / output_missing（区分缺失与真实 0）及 P50/P95 延迟（样本 >= 5）。
fn aggregate_usage(records: &[UsageRecord], now_utc_ms: i64, local_midnight_ms: i64) -> serde_json::Value {
    let (mut t_req, mut t_ok, mut t_fail, mut t_in, mut t_out) = (0i64, 0i64, 0i64, 0i64, 0i64);
    let (mut d_req, mut d_ok, mut d_fail, mut d_in, mut d_out) = (0i64, 0i64, 0i64, 0i64, 0i64);
    let (mut t_in_missing, mut t_out_missing) = (0i64, 0i64);
    let (mut d_in_missing, mut d_out_missing) = (0i64, 0i64);
    let mut lat_sum = 0i64;
    let mut latencies: Vec<i64> = Vec::new();
    let mut tps_out_sum = 0i64;
    let mut tps_dur_sum = 0i64;
    let mut tps_samples = 0i64;

    const HOUR_MS: i64 = 3_600_000;
    let cur_bucket = now_utc_ms.div_euclid(HOUR_MS);
    let mut buckets = vec![0i64; 48];          // 每桶请求数
    let mut bucket_out = vec![0i64; 48];       // 每桶输出 tokens
    let mut bucket_ok = vec![0i64; 48];        // 每桶成功数（统计卡随范围裁剪所需）
    let mut bucket_fail = vec![0i64; 48];      // 每桶失败数
    let mut bucket_in = vec![0i64; 48];        // 每桶输入 tokens

    for r in records {
        t_req += 1;
        if r.ok { t_ok += 1 } else { t_fail += 1 }
        if r.input_tokens.is_none() { t_in_missing += 1; }
        if r.output_tokens.is_none() { t_out_missing += 1; }
        let i = r.input_tokens.unwrap_or(0);
        let o = r.output_tokens.unwrap_or(0);
        t_in += i;
        t_out += o;
        lat_sum += r.latency_ms;
        if r.latency_ms > 0 {
            latencies.push(r.latency_ms);
        }
        if let Some(ttft) = r.ttft_ms.filter(|&t| r.ok && r.latency_ms > t && r.output_tokens.is_some()) {
            let dur = tps_duration_ms(o, r.latency_ms, ttft);
            if dur > 0 {
                tps_out_sum += o;
                tps_dur_sum += dur;
                tps_samples += 1;
            }
        }
        if r.ts >= local_midnight_ms {
            d_req += 1;
            if r.ok { d_ok += 1 } else { d_fail += 1 }
            if r.input_tokens.is_none() { d_in_missing += 1; }
            if r.output_tokens.is_none() { d_out_missing += 1; }
            d_in += i;
            d_out += o;
        }
        // 最近 48 个整点桶内的记录才进趋势图
        let bucket = r.ts.div_euclid(HOUR_MS);
        if bucket > cur_bucket - 48 && bucket <= cur_bucket {
            let idx = (bucket - (cur_bucket - 47)) as usize;
            buckets[idx] += 1;
            bucket_out[idx] += o;
            if r.ok { bucket_ok[idx] += 1 } else { bucket_fail[idx] += 1 }
            bucket_in[idx] += i;
        }
    }

    let hourly: Vec<serde_json::Value> = (0..48)
        .map(|i| {
            serde_json::json!({
                "ts": (cur_bucket - 47 + i) * HOUR_MS,
                "requests": buckets[i as usize],
                "ok": bucket_ok[i as usize],
                "failed": bucket_fail[i as usize],
                "input_tokens": bucket_in[i as usize],
                "output_tokens": bucket_out[i as usize],
            })
        })
        .collect();

    let tps = if tps_dur_sum > 0 { tps_out_sum as f64 * 1000.0 / tps_dur_sum as f64 } else { 0.0 };
    let avg_latency = if t_req > 0 { lat_sum / t_req } else { 0 };
    let (p50_latency, p95_latency) = if latencies.len() >= 5 {
        latencies.sort_unstable();
        (percentile_sorted(&latencies, 0.50), percentile_sorted(&latencies, 0.95))
    } else {
        (None, None)
    };

    serde_json::json!({
        "today": {
            "requests": d_req, "ok": d_ok, "failed": d_fail,
            "input_tokens": d_in, "output_tokens": d_out,
            "input_missing": d_in_missing, "output_missing": d_out_missing,
        },
        "overall": {
            "requests": t_req, "ok": t_ok, "failed": t_fail,
            "input_tokens": t_in, "output_tokens": t_out,
            "input_missing": t_in_missing, "output_missing": t_out_missing,
            "avg_latency_ms": avg_latency,
            "p50_latency_ms": p50_latency,
            "p95_latency_ms": p95_latency,
            "tps": tps, "tps_samples": tps_samples,
        },
        "hourly": hourly,
    })
}

#[tauri::command]
pub fn usage_summary() -> Result<serde_json::Value, String> {
    let records = load_usage_records_cached(usage_records_cache(), &usage_log_path());
    let now_utc_ms = chrono::Utc::now().timestamp_millis();
    // 本地今日零点的 epoch 毫秒（用 naive 日期重建本地时间，避免直接减 offset 的歧义）
    let local_midnight_ms = {
        use chrono::{Datelike, Local, TimeZone};
        let d = Local::now().date_naive();
        Local::with_ymd_and_hms(&Local, d.year(), d.month(), d.day(), 0, 0, 0)
            .single()
            .map(|t| t.timestamp_millis())
            .unwrap_or(0)
    };
    Ok(aggregate_usage(&records, now_utc_ms, local_midnight_ms))
}

/// 用量明细查询命令（对标 EasyCLIProxyAPI 的 get_usage_events）：
/// 支持模型子串 / 状态 / 起始时间过滤 + 分页 + 按模型分组分析。
/// 复用 usage.jsonl 内存签名缓存（超 10MB 只取尾部），与 usage_summary 同源。
#[tauri::command]
pub fn usage_events(
    model: Option<String>,
    status: Option<String>,
    since_ms: Option<i64>,
    page: Option<usize>,
    page_size: Option<usize>,
) -> Result<serde_json::Value, String> {
    let records = load_usage_records_cached(usage_records_cache(), &usage_log_path());
    let q = UsageQuery { model, status, since_ms, page, page_size };
    Ok(query_usage_events(&records, &q))
}

#[cfg(test)]
#[path = "usage_tests.rs"]
mod usage_tests;

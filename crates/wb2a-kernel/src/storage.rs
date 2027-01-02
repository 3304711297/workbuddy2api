//! Persistence, hot-reload caches, usage JSONL + ring buffer, and atomic snapshot rotation.

use chrono::{Duration as ChronoDuration, Local, TimeZone, Utc};
use parking_lot::Mutex;
use regex::{Captures, Regex};
use serde_json::{json, Map, Value};
use std::collections::{HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;
use uuid::Uuid;
use wb2a_types::fs_util::{atomic_write_file, atomic_write_secret_file, read_text_strip_bom};
use wb2a_types::models::GPT_PREMARKED;

const USAGE_RING_MAX: usize = 50_000;
pub const USAGE_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const USAGE_LOG_KEEP_BYTES: usize = 5 * 1024 * 1024;
pub const USAGE_LOG_RETENTION_DAYS: i64 = 30;
const SNAPSHOT_BODY_MAX_CHARS: usize = 32_768;
const AVAILABILITY_THROTTLE_MS: i64 = 300_000;

static RE_BEARER: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(Bearer\s+)[A-Za-z0-9_\-\.+/=]{8,}").ok());

static RE_SENSITIVE_KEYS: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)("?(?:accessToken|refreshToken|token|api[_-]?key|password|atRestSecretKey)"?\s*[:=]\s*["']?)[^"'\s,{}]+(["']?)"#,
    )
    .ok()
});

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum LogLevel {
    #[default]
    Info = 1,
    Debug = 2,
    Trace = 3,
}

#[derive(Debug, Clone, Default)]
pub struct KernelPaths {
    pub app_dir: PathBuf,
    pub legacy_app_dir: Option<PathBuf>,
    pub auth_dirs: Vec<PathBuf>,
    pub usage_log: Option<PathBuf>,
    pub snapshots_log: Option<PathBuf>,
    pub log_path: Option<PathBuf>,
    pub log_level: LogLevel,
    pub log_payloads: bool,
    pub snapshots_enabled: bool,
    pub snapshots_keep: usize,
}

impl KernelPaths {
    pub fn resolve_existing_file(&self, filename: &str) -> PathBuf {
        let primary = self.app_dir.join(filename);
        if primary.is_file() {
            return primary;
        }
        if let Some(ref legacy) = self.legacy_app_dir {
            let fallback = legacy.join(filename);
            if fallback.is_file() {
                return fallback;
            }
        }
        primary
    }

    pub fn accounts_file(&self) -> PathBuf {
        self.resolve_existing_file("accounts.json")
    }

    pub fn app_settings_file(&self) -> PathBuf {
        self.app_dir.join("settings.json")
    }

    pub fn model_settings_file(&self) -> PathBuf {
        self.resolve_existing_file("model_settings.json")
    }

    pub fn availability_file(&self) -> PathBuf {
        self.app_dir.join("model_availability.json")
    }
}

#[derive(Debug, Clone)]
pub struct SnapshotContext {
    pub endpoint: String,
    pub request_body: Value,
}

#[derive(Debug, Clone, Default)]
pub struct UsageWriteParams {
    pub model: String,
    pub ok: bool,
    pub started_at_secs: f64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub ttft_ms: Option<i64>,
    pub error: Option<String>,
    pub retry_count: u32,
    pub retry_reason: Option<String>,
    pub requested_model: Option<String>,
    pub fallback_reason: Option<String>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub snapshot_resp: Option<String>,
}

#[derive(Debug, Clone)]
struct UsageRingItem {
    ts: i64,
    model: String,
    ok: bool,
    tokens: u64,
    error: Option<String>,
}

#[derive(Debug, Default)]
struct UsageRingState {
    ring: VecDeque<UsageRingItem>,
    source: String,
    pos: u64,
}

#[derive(Debug, Clone, Default)]
struct CachedJsonMap {
    sig: Option<(u128, u64)>,
    loaded: bool,
    data: Map<String, Value>,
}

#[derive(Debug, Default)]
struct SnapState {
    line_count: Option<usize>,
}

pub fn now_epoch_ms() -> i64 {
    Utc::now().timestamp_millis()
}

pub fn now_epoch_secs_f64() -> f64 {
    (now_epoch_ms() as f64) / 1000.0
}

pub fn file_sig(path: &Path) -> Option<(u128, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((modified, meta.len()))
}

pub fn sanitize_log_text(text: &str) -> String {
    let masked_bearer = match RE_BEARER.as_ref() {
        Some(re) => re.replace_all(text, |c: &Captures| format!("{}***", &c[1])),
        None => text.into(),
    };
    match RE_SENSITIVE_KEYS.as_ref() {
        Some(re) => re
            .replace_all(&masked_bearer, |c: &Captures| format!("{}***{}", &c[1], &c[2]))
            .into_owned(),
        None => masked_bearer.into_owned(),
    }
}

pub fn truncate_text(s: &str, max_chars: usize) -> String {
    let cleaned = s.replace('\n', " ");
    let trimmed = cleaned.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn load_cached_map(cache: &Mutex<CachedJsonMap>, path: &Path, force: bool) -> Map<String, Value> {
    let mut guard = cache.lock();
    let Some(sig) = file_sig(path) else {
        guard.sig = None;
        guard.loaded = false;
        guard.data.clear();
        return Map::new();
    };
    if !force && guard.loaded && guard.sig == Some(sig) {
        return guard.data.clone();
    }
    if let Ok(raw) = read_text_strip_bom(path) {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
            guard.data = map;
            guard.sig = Some(sig);
            guard.loaded = true;
        }
    }
    guard.data.clone()
}

pub struct StorageService {
    paths: KernelPaths,
    usage_max_bytes: u64,
    usage_keep_bytes: usize,
    usage_retention_days: i64,
    settings_cache: Mutex<CachedJsonMap>,
    model_settings_cache: Mutex<CachedJsonMap>,
    availability_cache: Mutex<CachedJsonMap>,
    usage_state: Mutex<UsageRingState>,
    snap_state: Mutex<SnapState>,
    log_lock: Mutex<()>,
    checkin_all_in_flight: std::sync::atomic::AtomicBool,
}

pub struct CheckinAllGuard<'a> {
    flag: &'a std::sync::atomic::AtomicBool,
}

impl Drop for CheckinAllGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, std::sync::atomic::Ordering::Release);
    }
}

impl StorageService {
    pub fn new(paths: KernelPaths) -> Self {
        Self {
            paths,
            usage_max_bytes: USAGE_LOG_MAX_BYTES,
            usage_keep_bytes: USAGE_LOG_KEEP_BYTES,
            usage_retention_days: USAGE_LOG_RETENTION_DAYS,
            settings_cache: Mutex::new(CachedJsonMap::default()),
            model_settings_cache: Mutex::new(CachedJsonMap::default()),
            availability_cache: Mutex::new(CachedJsonMap::default()),
            usage_state: Mutex::new(UsageRingState::default()),
            snap_state: Mutex::new(SnapState::default()),
            log_lock: Mutex::new(()),
            checkin_all_in_flight: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn try_acquire_checkin_all(&self) -> Option<CheckinAllGuard<'_>> {
        self.checkin_all_in_flight
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .ok()
            .map(|_| CheckinAllGuard {
                flag: &self.checkin_all_in_flight,
            })
    }

    pub fn with_usage_limits(
        mut self,
        max_bytes: u64,
        keep_bytes: usize,
        retention_days: i64,
    ) -> Self {
        self.usage_max_bytes = max_bytes;
        self.usage_keep_bytes = keep_bytes;
        self.usage_retention_days = retention_days;
        self
    }

    pub fn paths(&self) -> &KernelPaths {
        &self.paths
    }

    pub fn write_log(&self, level: LogLevel, msg: &str) {
        let Some(ref path) = self.paths.log_path else {
            return;
        };
        if level > self.paths.log_level {
            return;
        }
        let lvl_tag = match level {
            LogLevel::Info => "INFO",
            LogLevel::Debug => "DEBUG",
            LogLevel::Trace => "TRACE",
        };
        let clean = sanitize_log_text(msg);
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
        let line = format!("[{ts}] [{lvl_tag}] {clean}\n");
        let _guard = self.log_lock.lock();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = f.write_all(line.as_bytes());
        }
    }

    pub fn write_payload_log(&self, msg: &str) {
        if self.paths.log_payloads {
            self.write_log(LogLevel::Trace, msg);
        }
    }

    pub fn load_app_settings(&self, force: bool) -> Map<String, Value> {
        let p = self.paths.app_settings_file();
        load_cached_map(&self.settings_cache, &p, force)
    }

    pub fn load_model_settings(&self, force: bool) -> Map<String, Value> {
        let p = self.paths.model_settings_file();
        load_cached_map(&self.model_settings_cache, &p, force)
    }

    fn sync_usage_ring_locked(state: &mut UsageRingState, path: &Path) {
        let path_str = path.to_string_lossy().into_owned();
        if state.source != path_str {
            state.ring.clear();
            state.pos = 0;
            state.source = path_str;
        }
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        let size = meta.len();
        let start = if size >= state.pos { state.pos } else { 0 };
        if start == size {
            return;
        }
        if start == 0 {
            state.ring.clear();
        }
        let Ok(mut f) = OpenOptions::new().read(true).open(path) else {
            state.pos = 0;
            return;
        };
        if f.seek(SeekFrom::Start(start)).is_err() {
            state.pos = 0;
            return;
        }
        let mut reader = BufReader::new(f);
        let mut line = String::new();
        loop {
            line.clear();
            let Ok(n) = reader.read_line(&mut line) else {
                state.pos = 0;
                return;
            };
            if n == 0 {
                break;
            }
            let cleaned = line.trim_start_matches('\u{feff}').trim();
            if cleaned.is_empty() {
                continue;
            }
            if let Ok(rec) = serde_json::from_str::<Value>(cleaned) {
                if let Some(ts) = rec.get("ts").and_then(Value::as_i64) {
                    if ts > 0 {
                        let in_tok = rec.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                        let out_tok = rec.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                        let model = rec
                            .get("model")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let ok = rec.get("ok").and_then(Value::as_bool).unwrap_or(false);
                        let err = rec.get("error").and_then(Value::as_str).map(ToOwned::to_owned);
                        if state.ring.len() >= USAGE_RING_MAX {
                            state.ring.pop_front();
                        }
                        state.ring.push_back(UsageRingItem {
                            ts,
                            model,
                            ok,
                            tokens: in_tok.saturating_add(out_tok),
                            error: err,
                        });
                    }
                }
            }
        }
        if let Ok(pos) = reader.stream_position() {
            state.pos = pos;
        }
    }

    fn read_usage_tail_for_compaction(path: &Path, max_read_bytes: u64) -> Option<String> {
        use std::io::Read;
        let mut f = OpenOptions::new().read(true).open(path).ok()?;
        let len = f.metadata().ok()?.len();
        let cap = max_read_bytes.max(1024);
        let mut buf = Vec::with_capacity(len.min(cap) as usize);
        if len > cap {
            if f.seek(SeekFrom::End(-(cap as i64))).is_err() || f.read_to_end(&mut buf).is_err() {
                return None;
            }
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                buf.drain(..=pos);
            } else {
                buf.clear();
            }
        } else if f.read_to_end(&mut buf).is_err() {
            return None;
        }
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    fn compact_usage_log_locked(
        state: &mut UsageRingState,
        path: &Path,
        max_bytes: u64,
        keep_bytes: usize,
        retention_days: i64,
        now_ms: i64,
    ) {
        let read_window = max_bytes
            .max(keep_bytes as u64)
            .saturating_mul(2)
            .max(16 * 1024 * 1024);
        let Some(raw) = Self::read_usage_tail_for_compaction(path, read_window) else {
            return;
        };
        let cutoff_ms = if retention_days > 0 {
            now_ms.saturating_sub(retention_days.saturating_mul(86_400_000))
        } else {
            i64::MIN
        };

        let mut surviving: Vec<&str> = Vec::new();
        let mut dropped_for_rollup: Vec<Value> = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim_start_matches('\u{feff}').trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let ts = val.get("ts").and_then(Value::as_i64).unwrap_or(0);
            if ts >= cutoff_ms {
                surviving.push(trimmed);
            } else {
                dropped_for_rollup.push(val);
            }
        }

        let target_keep = keep_bytes.max(1);
        let mut kept_rev: Vec<&str> = Vec::new();
        let mut total_bytes = 0usize;
        let mut byte_dropped_start = surviving.len();
        for (idx, &ln) in surviving.iter().enumerate().rev() {
            let line_bytes = ln.len() + 1;
            if !kept_rev.is_empty() && total_bytes + line_bytes > target_keep {
                break;
            }
            total_bytes += line_bytes;
            kept_rev.push(ln);
            byte_dropped_start = idx;
        }
        for &ln in &surviving[..byte_dropped_start] {
            if let Ok(val) = serde_json::from_str::<Value>(ln) {
                dropped_for_rollup.push(val);
            }
        }
        if !dropped_for_rollup.is_empty() {
            let summary_path = path.with_file_name("daily_summary.json");
            Self::merge_daily_summary(&summary_path, &dropped_for_rollup);
        }
        kept_rev.reverse();
        let mut compacted = kept_rev.join("\n");
        if !compacted.is_empty() {
            compacted.push('\n');
        }

        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let archive_path = path.with_file_name(format!("{name}.1"));
            let _ = std::fs::copy(path, &archive_path);
        }

        if atomic_write_secret_file(path, &compacted).is_ok() {
            state.pos = compacted.len() as u64;
        }
    }

    fn merge_daily_summary(summary_path: &Path, rows: &[Value]) {
        let mut root: Map<String, Value> = if summary_path.is_file() {
            read_text_strip_bom(summary_path)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default()
        } else {
            Map::new()
        };
        for r in rows {
            let ts = r.get("ts").and_then(Value::as_i64).unwrap_or(0);
            let day = Local
                .timestamp_millis_opt(ts)
                .single()
                .map(|dt| dt.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| "unknown".to_owned());
            let entry = root.entry(day).or_insert_with(|| {
                json!({
                    "requests": 0u64,
                    "ok": 0u64,
                    "failed": 0u64,
                    "input_tokens": 0u64,
                    "output_tokens": 0u64,
                    "input_missing": 0u64,
                    "output_missing": 0u64,
                })
            });
            if let Some(m) = entry.as_object_mut() {
                let inc = |obj: &mut Map<String, Value>, k: &str, v: u64| {
                    let prev = obj.get(k).and_then(Value::as_u64).unwrap_or(0);
                    obj.insert(k.to_owned(), json!(prev.saturating_add(v)));
                };
                inc(m, "requests", 1);
                if r.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                    inc(m, "ok", 1);
                } else {
                    inc(m, "failed", 1);
                }
                match r.get("input_tokens").and_then(Value::as_u64) {
                    Some(v) => inc(m, "input_tokens", v),
                    None => inc(m, "input_missing", 1),
                }
                match r.get("output_tokens").and_then(Value::as_u64) {
                    Some(v) => inc(m, "output_tokens", v),
                    None => inc(m, "output_missing", 1),
                }
            }
        }
        if let Ok(text) = serde_json::to_string_pretty(&Value::Object(root)) {
            let _ = atomic_write_secret_file(summary_path, &text);
        }
    }

    /// Append an authentication rejection audit entry to `usage/denied.jsonl` (never logs keys).
    pub fn record_auth_denied(&self, path: &str, reason: &str) {
        let base_dir = self
            .paths
            .usage_log
            .as_ref()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| self.paths.app_dir.join("usage"));
        let denied_path = base_dir.join("denied.jsonl");
        let _ = std::fs::create_dir_all(&base_dir);
        let rec = json!({
            "ts": now_epoch_ms(),
            "path": truncate_text(path, 128),
            "reason": truncate_text(reason, 64),
        });
        let Ok(line) = serde_json::to_string(&rec) else {
            return;
        };
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&denied_path) {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
        const DENIED_MAX: u64 = 2 * 1024 * 1024;
        const DENIED_KEEP: u64 = 1024 * 1024;
        if std::fs::metadata(&denied_path).is_ok_and(|m| m.len() > DENIED_MAX) {
            if let Some(raw) = Self::read_usage_tail_for_compaction(&denied_path, DENIED_KEEP) {
                let start = raw.find('\n').map_or(0, |i| i + 1);
                let _ = atomic_write_secret_file(&denied_path, &raw[start..]);
            }
        }
    }

    /// Sum total tokens recorded today (local midnight onwards) for the daily token quota guard.
    pub fn today_tokens_used(&self) -> u64 {
        let Some(ref path) = self.paths.usage_log else {
            return 0;
        };
        let mut state = self.usage_state.lock();
        if path.exists() {
            Self::sync_usage_ring_locked(&mut state, path);
        }
        let today = Local::now().date_naive();
        let midnight_ms = today
            .and_hms_opt(0, 0, 0)
            .and_then(|dt| Local.from_local_datetime(&dt).earliest())
            .map(|ldt| ldt.timestamp_millis())
            .unwrap_or(0);
        state
            .ring
            .iter()
            .filter(|item| item.ts >= midnight_ms)
            .fold(0u64, |acc, item| acc.saturating_add(item.tokens))
    }

    pub fn record_usage(&self, params: UsageWriteParams, snap_ctx: Option<&SnapshotContext>) {
        if let Some(ctx) = snap_ctx {
            let _ = self.record_snapshot(
                &ctx.endpoint,
                &params.model,
                params.ok,
                params.started_at_secs,
                Some(&ctx.request_body),
                params.snapshot_resp.as_deref(),
                params.error.as_deref(),
                false,
            );
        }
        let Some(ref path) = self.paths.usage_log else {
            return;
        };
        let now_ms = now_epoch_ms();
        let latency_ms = if params.started_at_secs > 0.0 {
            ((now_epoch_secs_f64() - params.started_at_secs).max(0.0) * 1000.0) as i64
        } else {
            0
        };
        let error_str = params.error.as_deref().map(|e| truncate_text(e, 200));
        let retry_reason = params.retry_reason.as_deref().map(|r| truncate_text(r, 100));

        let mut rec = json!({
            "ts": now_ms,
            "model": params.model,
            "ok": params.ok,
            "input_tokens": params.input_tokens,
            "output_tokens": params.output_tokens,
            "latency_ms": latency_ms,
            "ttft_ms": params.ttft_ms,
            "error": error_str,
            "retry_count": params.retry_count,
            "retry_reason": retry_reason,
        });
        if let Some(map) = rec.as_object_mut() {
            if let Some(ref req_m) = params.requested_model {
                if !req_m.is_empty() && req_m != &params.model {
                    map.insert("requested_model".into(), Value::String(req_m.clone()));
                    map.insert("actual_model".into(), Value::String(params.model.clone()));
                    if let Some(ref reason) = params.fallback_reason {
                        if !reason.is_empty() {
                            map.insert("fallback_reason".into(), Value::String(reason.clone()));
                        }
                    }
                }
            }
            if let Some(cr) = params.cache_read_tokens {
                map.insert("cache_read_tokens".into(), Value::from(cr));
            }
            if let Some(cw) = params.cache_write_tokens {
                map.insert("cache_write_tokens".into(), Value::from(cw));
            }
        }
        let Ok(line) = serde_json::to_string(&rec) else {
            return;
        };

        let mut state = self.usage_state.lock();
        Self::sync_usage_ring_locked(&mut state, path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            if writeln!(f, "{line}").is_ok() {
                let _ = f.flush();
            }
        }
        if state.ring.len() >= USAGE_RING_MAX {
            state.ring.pop_front();
        }
        state.ring.push_back(UsageRingItem {
            ts: now_ms,
            model: params.model,
            ok: params.ok,
            tokens: params.input_tokens.unwrap_or(0).saturating_add(params.output_tokens.unwrap_or(0)),
            error: error_str,
        });
        if let Ok(meta) = std::fs::metadata(path) {
            state.pos = meta.len();
            if self.usage_max_bytes > 0 && meta.len() > self.usage_max_bytes {
                Self::compact_usage_log_locked(
                    &mut state,
                    path,
                    self.usage_max_bytes,
                    self.usage_keep_bytes,
                    self.usage_retention_days,
                    now_ms,
                );
            }
        }
    }

    pub fn rolling_usage(&self, model: &str) -> Option<Value> {
        let path = self.paths.usage_log.as_ref()?;
        let items: Vec<UsageRingItem> = {
            let mut state = self.usage_state.lock();
            if path.exists() {
                Self::sync_usage_ring_locked(&mut state, path);
            }
            if state.source == path.to_string_lossy().as_ref() {
                state.ring.iter().cloned().collect()
            } else {
                Vec::new()
            }
        };

        let now_ms = now_epoch_ms();
        let utc8 = ChronoDuration::hours(8);
        let now_utc8 = Utc::now() + utc8;
        let today_start_ms = now_utc8
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .map(|dt| (dt - utc8).and_utc().timestamp_millis())
            .unwrap_or(0);
        let hour = now_utc8.format("%H").to_string().parse::<u32>().unwrap_or(12);
        let is_night_free = !(8..23).contains(&hour);

        let mut reqs_today = 0u64;
        let mut tok_today = 0u64;
        let mut err_today = 0u64;
        let mut reqs5 = 0u64;
        let mut reqs24 = 0u64;
        let mut tok5 = 0u64;
        let mut tok24 = 0u64;
        let mut err5 = 0u64;
        let mut last429: Option<i64> = None;

        for item in items {
            let age_ms = now_ms.saturating_sub(item.ts);
            if item.ts <= 0 || item.model != model || age_ms > 24 * 3600 * 1000 {
                continue;
            }
            if item.ok {
                reqs24 += 1;
                tok24 = tok24.saturating_add(item.tokens);
                if age_ms <= 5 * 3600 * 1000 {
                    reqs5 += 1;
                    tok5 = tok5.saturating_add(item.tokens);
                }
                if item.ts >= today_start_ms {
                    reqs_today += 1;
                    tok_today = tok_today.saturating_add(item.tokens);
                }
            } else if item.error.as_deref() == Some("HTTP 429") {
                if age_ms <= 5 * 3600 * 1000 {
                    err5 += 1;
                }
                if item.ts >= today_start_ms {
                    err_today += 1;
                }
                if last429.is_none_or(|prev| item.ts > prev) {
                    last429 = Some(item.ts);
                }
            }
        }

        let last429_local = last429.and_then(|ts| {
            Local
                .timestamp_millis_opt(ts)
                .single()
                .map(|dt| dt.format("%m-%d %H:%M:%S").to_string())
        });

        Some(json!({
            "reqsToday": reqs_today,
            "tokensToday": tok_today,
            "err429_today": err_today,
            "reqs5h": reqs5,
            "reqs24h": reqs24,
            "tokens5h": tok5,
            "tokens24h": tok24,
            "err429_5h": err5,
            "last429Local": last429_local,
            "nightFree": is_night_free,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_snapshot(
        &self,
        endpoint: &str,
        model: &str,
        ok: bool,
        started_at_secs: f64,
        request_body: Option<&Value>,
        response_excerpt: Option<&str>,
        error: Option<&str>,
        replay: bool,
    ) -> Option<String> {
        if !self.paths.snapshots_enabled {
            return None;
        }
        let path = self.paths.snapshots_log.as_ref()?;
        let sid: String = Uuid::new_v4().simple().to_string().chars().take(12).collect();
        let default_req = json!({});
        let raw_body = serde_json::to_string(request_body.unwrap_or(&default_req))
            .unwrap_or_else(|_| "{}".into());
        let masked = sanitize_log_text(&raw_body);
        let masked_trunc = if masked.chars().count() > SNAPSHOT_BODY_MAX_CHARS {
            let mut s: String = masked.chars().take(SNAPSHOT_BODY_MAX_CHARS).collect();
            s.push_str("…[truncated]");
            s
        } else {
            masked
        };
        let req_val = serde_json::from_str::<Value>(&masked_trunc)
            .unwrap_or_else(|_| json!({ "_raw": masked_trunc.chars().take(SNAPSHOT_BODY_MAX_CHARS).collect::<String>() }));

        let now_ms = now_epoch_ms();
        let latency_ms = if started_at_secs > 0.0 {
            ((now_epoch_secs_f64() - started_at_secs).max(0.0) * 1000.0) as i64
        } else {
            0
        };
        let rec = json!({
            "id": sid,
            "ts": now_ms,
            "endpoint": endpoint,
            "model": model,
            "ok": ok,
            "latency_ms": latency_ms,
            "req": req_val,
            "resp": response_excerpt.map(|r| truncate_text(r, 4000)),
            "error": error.map(|e| truncate_text(e, 500)),
            "replay": replay,
        });
        let line = serde_json::to_string(&rec).ok()?;
        let keep = self.paths.snapshots_keep.max(1);

        let mut snap_guard = self.snap_state.lock();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{line}");
        }
        let count = match snap_guard.line_count {
            Some(c) => c + 1,
            None => std::fs::read_to_string(path)
                .map(|t| t.lines().count())
                .unwrap_or(1),
        };
        snap_guard.line_count = Some(count);
        if count > 2 * keep {
            if let Ok(text) = read_text_strip_bom(path) {
                let all_lines: Vec<&str> = text.lines().collect();
                if all_lines.len() > 2 * keep {
                    let tail = &all_lines[all_lines.len() - keep..];
                    let mut out = tail.join("\n");
                    out.push('\n');
                    if atomic_write_secret_file(path, &out).is_ok() {
                        snap_guard.line_count = Some(tail.len());
                    }
                } else {
                    snap_guard.line_count = Some(all_lines.len());
                }
            }
        }
        Some(sid)
    }

    pub fn read_recent_snapshots(&self, limit: usize) -> (Vec<Value>, usize) {
        let Some(ref path) = self.paths.snapshots_log else {
            return (Vec::new(), 0);
        };
        let Ok(raw) = read_text_strip_bom(path) else {
            return (Vec::new(), 0);
        };
        let clamped = limit.clamp(1, 500);
        let parsed: Vec<Value> = raw
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
            .collect();
        let start = parsed.len().saturating_sub(clamped);
        let mut recent = parsed[start..].to_vec();
        recent.reverse();
        let total = recent.len();
        (recent, total)
    }

    fn update_availability_entry(&self, model: &str, source: &str, uid: &str) {
        let uid_key = if uid.trim().is_empty() { "default" } else { uid.trim() };
        let now_ms = now_epoch_ms();
        let p = self.paths.availability_file();
        let mut guard = self.availability_cache.lock();

        if !guard.loaded {
            if let Some(sig) = file_sig(&p) {
                if let Ok(raw) = read_text_strip_bom(&p) {
                    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                        guard.data = map;
                        guard.sig = Some(sig);
                        guard.loaded = true;
                    }
                }
            }
        }

        let accounts_val = guard
            .data
            .entry("accounts".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !accounts_val.is_object() {
            *accounts_val = Value::Object(Map::new());
        }
        let Some(accounts_map) = accounts_val.as_object_mut() else {
            return;
        };
        let entry_val = accounts_map
            .entry(uid_key.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry_val.is_object() {
            *entry_val = Value::Object(Map::new());
        }
        let Some(entry_map) = entry_val.as_object_mut() else {
            return;
        };

        let first_seen = entry_map
            .get(model)
            .and_then(|v| v.as_object())
            .and_then(|m| m.get("firstSeenMs"))
            .and_then(Value::as_i64)
            .filter(|&v| v > 0)
            .unwrap_or(now_ms);

        if let Some(prev) = entry_map.get_mut(model).and_then(Value::as_object_mut) {
            let same_src = prev.get("source").and_then(Value::as_str) == Some(source);
            let last_seen = prev.get("lastSeenMs").and_then(Value::as_i64).unwrap_or(0);
            if same_src && (now_ms - last_seen) < AVAILABILITY_THROTTLE_MS {
                prev.insert("lastSeenMs".into(), Value::from(now_ms));
                guard.loaded = true;
                return;
            }
        }

        entry_map.insert(
            model.to_owned(),
            json!({
                "source": source,
                "firstSeenMs": first_seen,
                "lastSeenMs": now_ms,
            }),
        );
        guard.loaded = true;

        if let Ok(serialized) = serde_json::to_string_pretty(&guard.data) {
            if atomic_write_file(&p, &serialized).is_ok() {
                guard.sig = file_sig(&p);
            }
        }
    }

    pub fn mark_model_unavailable(&self, model: &str, uid: &str) {
        self.update_availability_entry(model, "runtime-11102", uid);
    }

    pub fn mark_model_available(&self, model: &str, uid: &str) {
        self.update_availability_entry(model, "runtime-200", uid);
    }

    pub fn effective_unavailable(&self, uid: &str) -> HashSet<String> {
        let mut unavailable: HashSet<String> = GPT_PREMARKED.iter().map(|s| (*s).to_owned()).collect();
        let uid_key = if uid.trim().is_empty() { "default" } else { uid.trim() };
        let data = load_cached_map(&self.availability_cache, &self.paths.availability_file(), false);
        let Some(entry) = data
            .get("accounts")
            .and_then(Value::as_object)
            .and_then(|a| a.get(uid_key))
            .and_then(Value::as_object)
        else {
            return unavailable;
        };
        for (model, rec) in entry {
            match rec.get("source").and_then(Value::as_str) {
                Some("runtime-11102") => {
                    unavailable.insert(model.clone());
                }
                Some("runtime-200") => {
                    unavailable.remove(model);
                }
                _ => {}
            }
        }
        unavailable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn settings_and_model_settings_tolerate_bom_and_hot_reload_on_file_change() {
        let dir = std::env::temp_dir().join(format!("wb2a_stor_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            "\u{feff}{\"port\": 9001, \"model_list_mode\": \"available\"}",
        )
        .unwrap();
        std::fs::write(
            dir.join("model_settings.json"),
            "\u{feff}{\"custom-x\": {\"reasoning_effort\": \"high\"}}",
        )
        .unwrap();

        let stor = StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            ..Default::default()
        });
        let s1 = stor.load_app_settings(false);
        assert_eq!(s1.get("port").and_then(Value::as_i64), Some(9001));
        assert!(stor.load_model_settings(false).contains_key("custom-x"));

        std::fs::write(dir.join("settings.json"), "{\"port\": 9002}").unwrap();
        let s2 = stor.load_app_settings(false);
        assert_eq!(s2.get("port").and_then(Value::as_i64), Some(9002));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_snapshot_rotation_and_availability_work() {
        let dir = std::env::temp_dir().join(format!("wb2a_stor_u_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let usage_path = dir.join("usage.jsonl");
        let snap_path = dir.join("snapshots.jsonl");
        let stor = StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            usage_log: Some(usage_path),
            snapshots_log: Some(snap_path),
            snapshots_enabled: true,
            snapshots_keep: 2,
            ..Default::default()
        });

        let snap_ctx = SnapshotContext {
            endpoint: "/v1/chat/completions".into(),
            request_body: serde_json::json!({"headers": "Bearer supersecret12345"}),
        };
        for i in 0..6 {
            stor.record_usage(
                UsageWriteParams {
                    model: "glm-5.3".into(),
                    ok: true,
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    snapshot_resp: Some(format!("reply-{i}")),
                    ..Default::default()
                },
                Some(&snap_ctx),
            );
        }
        let rolling = stor.rolling_usage("glm-5.3").expect("rolling usage present");
        assert_eq!(rolling.get("reqsToday").and_then(Value::as_u64), Some(6));
        assert_eq!(rolling.get("tokensToday").and_then(Value::as_u64), Some(90));

        let (snaps, _) = stor.read_recent_snapshots(10);
        assert!(snaps.len() <= 4);
        assert_eq!(snaps[0].get("resp").and_then(Value::as_str), Some("reply-5"));
        let dumped = serde_json::to_string(&snaps[0]).unwrap();
        assert!(!dumped.contains("supersecret12345"));

        assert!(stor.effective_unavailable("u1").contains("gpt-5.4"));
        stor.mark_model_available("gpt-5.4", "u1");
        assert!(!stor.effective_unavailable("u1").contains("gpt-5.4"));
        stor.mark_model_unavailable("glm-5.3", "u1");
        assert!(stor.effective_unavailable("u1").contains("glm-5.3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_log_rotates_and_prunes_stale_records_within_size_cap() {
        let dir = std::env::temp_dir().join(format!("wb2a_stor_rot_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let usage_path = dir.join("usage.jsonl");
        let now_ms = now_epoch_ms();
        let old_ts = now_ms - 45 * 86_400_000;
        let recent_ts = now_ms - 3_600_000;

        let mut seed = String::new();
        for i in 0..8 {
            seed.push_str(&format!(
                "{{\"ts\":{old_ts},\"model\":\"old-model-{i}\",\"ok\":true,\"input_tokens\":10,\"output_tokens\":5,\"latency_ms\":100}}\n"
            ));
        }
        for i in 0..4 {
            seed.push_str(&format!(
                "{{\"ts\":{recent_ts},\"model\":\"recent-model-{i}\",\"ok\":true,\"input_tokens\":10,\"output_tokens\":5,\"latency_ms\":100}}\n"
            ));
        }
        std::fs::write(&usage_path, seed).unwrap();

        let stor = StorageService::new(KernelPaths {
            app_dir: dir.clone(),
            usage_log: Some(usage_path.clone()),
            ..Default::default()
        })
        .with_usage_limits(600, 350, 30);

        stor.record_usage(
            UsageWriteParams {
                model: "fresh-model".into(),
                ok: true,
                input_tokens: Some(12),
                output_tokens: Some(8),
                ..Default::default()
            },
            None,
        );

        let content = std::fs::read_to_string(&usage_path).unwrap();
        assert!(
            content.len() <= 350,
            "usage.jsonl must compact below keep_bytes (350), got {} bytes",
            content.len()
        );
        assert!(!content.contains("old-model-"), "records older than retention_days must be pruned");
        assert!(content.contains("fresh-model"), "newest record must be retained");
        for line in content.lines() {
            assert!(
                serde_json::from_str::<Value>(line).is_ok(),
                "compaction must preserve valid JSONL lines: {line}"
            );
        }
        assert!(
            dir.join("usage.jsonl.1").exists(),
            "single rolling archive usage.jsonl.1 should be written"
        );
        assert!(
            !dir.join("usage.jsonl.2").exists(),
            "archive count must stay bounded to 1 generation"
        );
        let summary_path = dir.join("daily_summary.json");
        assert!(summary_path.is_file(), "compaction must roll up dropped rows into daily_summary.json");
        let summary_val: Value = serde_json::from_str(&std::fs::read_to_string(&summary_path).unwrap()).unwrap();
        let total_rolled: u64 = summary_val
            .as_object()
            .unwrap()
            .values()
            .map(|d| d["requests"].as_u64().unwrap_or(0))
            .sum();
        assert!(total_rolled > 0);

        stor.record_auth_denied("/v1/chat/completions", "invalid_api_key");
        let denied_txt = std::fs::read_to_string(dir.join("denied.jsonl")).unwrap();
        assert!(denied_txt.contains("\"invalid_api_key\""));
        assert!(stor.today_tokens_used() >= 20);

        let rolling = stor.rolling_usage("fresh-model").unwrap();
        assert_eq!(rolling["reqsToday"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! JSONL usage and snapshot telemetry record types (`usage.jsonl` / `snapshots.jsonl`).

use serde::{Deserialize, Serialize};

/// Return whether a billing package `CapacityUnit` represents credits
/// (accepts absent/empty/`credit`/`credits`; excludes e.g. `"point"` resource packs).
pub fn is_credit_unit(unit: Option<&str>) -> bool {
    match unit {
        None => true,
        Some(raw) => {
            let u = raw.trim();
            u.is_empty() || u.eq_ignore_ascii_case("credits") || u.eq_ignore_ascii_case("credit")
        }
    }
}

/// One line in `usage/usage.jsonl`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct UsageRecord {
    pub ts: i64,
    pub model: String,
    pub ok: bool,
    pub latency_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
}

/// One line in `usage/snapshots.jsonl`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct SnapshotRecord {
    pub id: String,
    pub ts: i64,
    pub endpoint: String,
    pub model: String,
    pub ok: bool,
    pub latency_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resp_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub replay: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_record_roundtrip_preserves_optional_fields() {
        let rec = UsageRecord {
            ts: 1_796_000_000_000,
            model: "glm-5.3-flash".into(),
            ok: true,
            latency_ms: 42,
            input_tokens: Some(12),
            output_tokens: Some(8),
            ttft_ms: Some(15),
            cache_read_tokens: Some(4),
            ..Default::default()
        };
        let raw = serde_json::to_string(&rec).unwrap();
        assert!(!raw.contains("\"error\":"));
        let decoded: UsageRecord = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded, rec);
    }

    #[test]
    fn is_credit_unit_accepts_credit_variants_and_rejects_point_packs() {
        assert!(is_credit_unit(None));
        assert!(is_credit_unit(Some("")));
        assert!(is_credit_unit(Some("   ")));
        assert!(is_credit_unit(Some("credit")));
        assert!(is_credit_unit(Some("credits")));
        assert!(is_credit_unit(Some(" Credits ")));
        assert!(!is_credit_unit(Some("point")));
        assert!(!is_credit_unit(Some("POINT")));
        assert!(!is_credit_unit(Some("points")));
        assert!(!is_credit_unit(Some("tokens")));
    }
}

use serde_json::{json, Map, Value};

/// Convert a JSON value into an integer token count if valid (`bool` and `Null` rejected).
pub fn usage_int(v: Option<&Value>) -> Option<i64> {
    let val = v?;
    match val {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).ok()
            } else {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f as i64)
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Extract the first valid non-negative `u64` from candidate JSON values
/// (rejecting booleans, null, negatives, NaN/Inf, and non-digit strings).
pub fn pick_nonneg_int(values: &[Option<&Value>]) -> Option<u64> {
    for opt in values {
        let Some(val) = opt else { continue };
        match val {
            Value::Null | Value::Bool(_) => continue,
            Value::Number(n) => {
                if let Some(u) = n.as_u64() {
                    return Some(u);
                }
                if let Some(i) = n.as_i64() {
                    if i >= 0 {
                        return Some(i as u64);
                    }
                    continue;
                }
                if let Some(f) = n.as_f64() {
                    if f.is_finite() && f >= 0.0 && f <= (u64::MAX as f64) {
                        return Some(f as u64);
                    }
                    continue;
                }
            }
            Value::String(s) => {
                let t = s.trim();
                if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(u) = t.parse::<u64>() {
                        return Some(u);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn pick_cache_count(candidates: &[Option<&Value>]) -> Option<i64> {
    let mut zero_seen = false;
    for raw in candidates {
        if matches!(raw, Some(Value::Bool(_))) {
            continue;
        }
        let Some(val) = usage_int(*raw) else {
            continue;
        };
        if val < 0 {
            continue;
        }
        if val > 0 {
            return Some(val);
        }
        zero_seen = true;
    }
    if zero_seen {
        Some(0)
    } else {
        None
    }
}

/// Extract `(cache_read, cache_write)` token counts from heterogeneous upstream `usage` schemas.
pub fn usage_cache_counts(usage: Option<&Value>) -> (Option<i64>, Option<i64>) {
    let Some(u) = usage.and_then(Value::as_object) else {
        return (None, None);
    };
    let details = u.get("prompt_tokens_details").and_then(Value::as_object);
    let in_details = u.get("input_tokens_details").and_then(Value::as_object);

    let read = pick_cache_count(&[
        u.get("prompt_cache_hit_tokens"),
        details.and_then(|d| d.get("cached_tokens")),
        in_details.and_then(|d| d.get("cached_tokens")),
        u.get("cache_read_input_tokens"),
        u.get("cache_read_tokens"),
        u.get("cached_tokens"),
        u.get("cache"),
    ]);

    let write = pick_cache_count(&[
        u.get("prompt_cache_write_tokens"),
        u.get("cache_creation_input_tokens"),
        u.get("cache_write_tokens"),
        u.get("cache_creation_tokens"),
        details.and_then(|d| d.get("cache_write_tokens")),
        in_details.and_then(|d| d.get("cache_write_tokens")),
    ]);

    (read, write)
}

/// Convert OpenAI usage into Anthropic usage (`input_tokens` excludes cache read/write).
pub fn translate_usage_to_anthropic(
    raw_usage: Option<&Value>,
    output_tokens_override: Option<u64>,
) -> Value {
    let u = raw_usage.and_then(Value::as_object);
    let (cache_read, cache_write) = usage_cache_counts(raw_usage);

    let raw_in = u
        .and_then(|m| m.get("prompt_tokens").filter(|v| !v.is_null()).or_else(|| m.get("input_tokens")))
        .and_then(|v| usage_int(Some(v)))
        .unwrap_or(0);

    let raw_out = output_tokens_override.unwrap_or_else(|| {
        u.and_then(|m| {
            m.get("completion_tokens")
                .filter(|v| !v.is_null())
                .or_else(|| m.get("output_tokens"))
        })
        .and_then(|v| usage_int(Some(v)))
        .unwrap_or(0)
        .max(0) as u64
    });

    let plain_in = (raw_in - cache_read.unwrap_or(0) - cache_write.unwrap_or(0)).max(0);
    let mut out = Map::new();
    out.insert("input_tokens".into(), json!(plain_in));
    out.insert("output_tokens".into(), json!(raw_out));
    if let Some(cr) = cache_read {
        out.insert("cache_read_input_tokens".into(), json!(cr));
    }
    if let Some(cw) = cache_write {
        out.insert("cache_creation_input_tokens".into(), json!(cw));
    }
    Value::Object(out)
}

/// Convert Chat usage into OpenAI Responses usage object (attaching cached & reasoning details if observed).
pub fn build_responses_usage(raw_usage: Option<&Value>) -> Option<Value> {
    let u = raw_usage?.as_object()?;
    if u.is_empty() {
        return None;
    }

    let in_tokens = pick_nonneg_int(&[u.get("prompt_tokens"), u.get("input_tokens")]).unwrap_or(0);
    let out_tokens = pick_nonneg_int(&[u.get("completion_tokens"), u.get("output_tokens")]).unwrap_or(0);
    let tot_tokens = pick_nonneg_int(&[u.get("total_tokens")]).unwrap_or(0);

    let mut usage = Map::new();
    usage.insert("input_tokens".into(), json!(in_tokens));
    usage.insert("output_tokens".into(), json!(out_tokens));
    usage.insert("total_tokens".into(), json!(tot_tokens));

    let (cache_read, _) = usage_cache_counts(raw_usage);
    if let Some(cr) = cache_read {
        usage.insert("input_tokens_details".into(), json!({ "cached_tokens": cr }));
    }

    let comp_details = u.get("completion_tokens_details").and_then(Value::as_object);
    let out_details = u.get("output_tokens_details").and_then(Value::as_object);
    let comp_rt = comp_details.and_then(|d| pick_nonneg_int(&[d.get("reasoning_tokens")]));
    let out_rt = out_details.and_then(|d| pick_nonneg_int(&[d.get("reasoning_tokens")]));
    let top_rt = pick_nonneg_int(&[u.get("reasoning_tokens")]);
    let alias_rt = pick_nonneg_int(&[u.get("completion_thinking_tokens")]);

    let mut reasoning_val = comp_rt.or(out_rt).or(top_rt);
    if matches!(reasoning_val, None | Some(0)) {
        if let Some(a) = alias_rt.filter(|&v| v > 0) {
            reasoning_val = Some(a);
        }
    }
    if let Some(rv) = reasoning_val {
        usage.insert("output_tokens_details".into(), json!({ "reasoning_tokens": rv }));
    }

    Some(Value::Object(usage))
}

/// Check whether the outbound body requested usage in the terminal chunk (defaults to `true`).
pub fn usage_requested(body: &Value) -> bool {
    let Some(opts) = body.get("stream_options").and_then(Value::as_object) else {
        return true;
    };
    match opts.get("include_usage") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        _ => true,
    }
}

/// Return true if `usage` carries at least one valid integer count among standard token keys.
pub fn has_usage_payload(usage: Option<&Value>) -> bool {
    let Some(u) = usage.and_then(Value::as_object) else {
        return false;
    };
    if u.is_empty() {
        return false;
    }
    ["total_tokens", "prompt_tokens", "completion_tokens"]
        .iter()
        .any(|k| usage_int(u.get(*k)).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_cache_counts_prefers_positive_detailed_fields_and_preserves_none() {
        let u1 = json!({
            "prompt_tokens": 100,
            "completion_tokens": 25,
            "prompt_cache_hit_tokens": 0,
            "prompt_tokens_details": { "cached_tokens": 60, "cache_write_tokens": 12 }
        });
        assert_eq!(usage_cache_counts(Some(&u1)), (Some(60), Some(12)));

        let u_zero = json!({ "prompt_tokens": 10, "cached_tokens": 0 });
        assert_eq!(usage_cache_counts(Some(&u_zero)), (Some(0), None));

        let u_absent = json!({ "prompt_tokens": 10, "completion_tokens": 5 });
        assert_eq!(usage_cache_counts(Some(&u_absent)), (None, None));
    }

    #[test]
    fn translate_usage_to_anthropic_subtracts_cache_and_omits_absent_keys() {
        let raw = json!({
            "prompt_tokens": 100,
            "completion_tokens": 30,
            "prompt_tokens_details": { "cached_tokens": 40 },
            "cache_creation_input_tokens": 10
        });
        let out = translate_usage_to_anthropic(Some(&raw), Some(42));
        assert_eq!(out["input_tokens"], 50);
        assert_eq!(out["output_tokens"], 42);
        assert_eq!(out["cache_read_input_tokens"], 40);
        assert_eq!(out["cache_creation_input_tokens"], 10);

        let no_cache = translate_usage_to_anthropic(
            Some(&json!({ "prompt_tokens": 20, "completion_tokens": 5 })),
            None,
        );
        assert_eq!(no_cache, json!({ "input_tokens": 20, "output_tokens": 5 }));
    }

    #[test]
    fn build_responses_usage_rejects_bool_nan_and_maps_reasoning_tokens() {
        let raw = json!({
            "prompt_tokens": 120,
            "completion_tokens": 45,
            "total_tokens": 165,
            "prompt_tokens_details": { "cached_tokens": 80 },
            "completion_tokens_details": { "reasoning_tokens": 15 }
        });
        let res = build_responses_usage(Some(&raw)).unwrap();
        assert_eq!(res["input_tokens"], 120);
        assert_eq!(res["input_tokens_details"]["cached_tokens"], 80);
        assert_eq!(res["output_tokens_details"]["reasoning_tokens"], 15);
        assert_eq!(
            pick_nonneg_int(&[Some(&json!(true)), Some(&json!(-5)), Some(&json!("42"))]),
            Some(42)
        );
    }
}

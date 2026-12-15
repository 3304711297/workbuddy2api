use crate::responses::projection_rules::{
    content_to_text, tool_output_inline_summary, truncate_text, HISTORY_PREFIX,
    MAX_HISTORY_ITEMS, MAX_HISTORY_SUMMARY_CHARS, MAX_SYSTEM_GUIDANCE_CHARS, MAX_TAIL_CHARS,
    MAX_TAIL_MESSAGES,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub(crate) fn message_cost(msg: &Value) -> usize {
    let mut cost = content_to_text(msg.get("content")).chars().count();
    if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs {
            let Some(fn_obj) = tc.get("function").and_then(Value::as_object) else {
                continue;
            };
            cost += fn_obj
                .get("name")
                .and_then(Value::as_str)
                .map_or(0, |s| s.chars().count());
            cost += match fn_obj.get("arguments") {
                Some(Value::String(s)) => s.chars().count(),
                Some(other) if !other.is_null() => other.to_string().chars().count(),
                _ => 0,
            };
        }
    }
    cost
}

pub(crate) fn messages_size(messages: &[Value]) -> usize {
    messages
        .iter()
        .filter(|m| m.is_object())
        .map(|m| {
            message_cost(m)
                + m.get("role")
                    .and_then(Value::as_str)
                    .map_or(0, |s| s.chars().count())
        })
        .sum()
}

pub(crate) fn choose_tail_start(messages: &[Value]) -> usize {
    if messages.is_empty() {
        return 0;
    }
    let mut start = messages.len() - 1;
    let mut total_chars = 0usize;
    for (kept, idx) in (0..messages.len()).rev().enumerate() {
        let cost = message_cost(&messages[idx]);
        if kept > 0 && (kept >= MAX_TAIL_MESSAGES || total_chars + cost > MAX_TAIL_CHARS) {
            break;
        }
        start = idx;
        total_chars += cost;
    }
    start
}

pub(crate) fn expand_tail_for_tool_context(messages: &[Value], start: usize) -> usize {
    if start == 0 || messages.is_empty() {
        return start;
    }
    let mut needed: HashSet<String> = messages[start..]
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
        .filter_map(|m| m.get("tool_call_id").and_then(Value::as_str).filter(|s| !s.is_empty()))
        .map(ToString::to_string)
        .collect();
    if needed.is_empty() {
        return start;
    }
    let mut expanded = start;
    for idx in (0..start).rev() {
        let msg = &messages[idx];
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let ids: HashSet<String> = msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|tc| tc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()))
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if ids.iter().any(|id| needed.contains(id)) {
            expanded = idx;
            for id in ids {
                needed.remove(&id);
            }
            if needed.is_empty() {
                break;
            }
        }
    }
    expanded
}

pub(crate) fn build_history_summary(omitted: &[Value], names: &HashMap<String, String>) -> String {
    let mut lines = Vec::new();
    let mut total_chars = 0usize;
    let mut summarized = 0usize;
    for msg in omitted {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        let text = content_to_text(msg.get("content"));
        let line = match role {
            "user" => format!("User asked: {}", truncate_text(&text, 220)),
            "assistant" => {
                let tnames: Vec<&str> = msg
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|tc| tc.pointer("/function/name").and_then(Value::as_str).filter(|s| !s.is_empty()))
                            .collect()
                    })
                    .unwrap_or_default();
                let preview: String = tnames.into_iter().take(4).collect::<Vec<_>>().join(", ");
                if !text.is_empty() && !preview.is_empty() {
                    format!("Assistant replied: {} Then called tools: {preview}.", truncate_text(&text, 160))
                } else if !preview.is_empty() {
                    format!("Assistant called tools: {preview}.")
                } else if !text.is_empty() {
                    format!("Assistant replied: {}", truncate_text(&text, 180))
                } else {
                    String::new()
                }
            }
            "tool" => {
                let tid = msg.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
                let tname = names.get(tid).map(String::as_str).unwrap_or("tool");
                format!("Tool {tname} returned: {}", tool_output_inline_summary(&text))
            }
            "system" => format!("System guidance: {}", truncate_text(&text, 180)),
            _ => String::new(),
        };
        if line.is_empty() {
            continue;
        }
        let line_len = line.chars().count();
        if summarized >= MAX_HISTORY_ITEMS || total_chars + line_len > MAX_HISTORY_SUMMARY_CHARS {
            break;
        }
        lines.push(format!("- {line}"));
        total_chars += line_len;
        summarized += 1;
    }
    let remaining = omitted.len().saturating_sub(summarized);
    if remaining > 0 {
        lines.push(format!("- {remaining} earlier messages or tool results were further condensed."));
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("{HISTORY_PREFIX}\n{}", lines.join("\n"))
    }
}

pub(crate) fn merge_guidance_messages(messages: &[String]) -> String {
    let mut merged = Vec::new();
    let mut total = 0usize;
    for m in messages.iter().take(2) {
        let trimmed = m.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut piece = trimmed.to_string();
        if total + piece.chars().count() > MAX_SYSTEM_GUIDANCE_CHARS {
            piece = truncate_text(&piece, MAX_SYSTEM_GUIDANCE_CHARS.saturating_sub(total));
        }
        total += piece.chars().count();
        merged.push(piece);
        if total >= MAX_SYSTEM_GUIDANCE_CHARS {
            break;
        }
    }
    match merged.len() {
        0 => String::new(),
        1 => merged.into_iter().next().unwrap_or_default(),
        _ => format!("Additional instructions:\n{}", merged.join("\n\n")),
    }
}

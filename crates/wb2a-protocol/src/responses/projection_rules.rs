use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

pub const AGENTIC_TOOL_NAMES: &[&str] = &[
    "exec_command",
    "write_stdin",
    "update_plan",
    "request_user_input",
    "view_image",
    "get_goal",
    "create_goal",
    "update_goal",
    "apply_patch",
    "tool_search_tool",
];

pub const HARNESS_USER_MARKERS: &[&str] = &[
    "# AGENTS.md instructions",
    "<environment_context>",
    "<permissions instructions>",
    "<collaboration_mode>",
    "<skills_instructions>",
    "<system-reminder>",
    "# claudeMd",
];

pub const HARNESS_SYSTEM_MARKERS: &[&str] = &[
    "You are a coding agent running in the Codex CLI",
    "Within this context, Codex refers to",
    "# AGENTS.md spec",
    "<permissions instructions>",
    "<collaboration_mode>",
    "<skills_instructions>",
    "The following deferred tools are now available via ToolSearch.",
    "### Available skills",
    "## request_user_input availability",
    "You are Claude Code",
];

pub const BASE_SYSTEM_PROMPT: &str = "You are a coding assistant serving an OpenAI-compatible CLI. Be precise, concise, safe, and action-oriented. Use available tools when needed, follow repository instructions and durable user context, and continue from the preserved recent context. If earlier history was condensed, rely on the preserved recent messages and rerun tools when exact old details are required.";

pub const HISTORY_PREFIX: &str = "Earlier conversation summary (condensed):";

pub const MAX_SYSTEM_GUIDANCE_CHARS: usize = 1200;
pub const MAX_USER_CHARS: usize = 3200;
pub const MAX_ASSISTANT_CHARS: usize = 1800;
pub const MAX_TOOL_OUTPUT_CHARS: usize = 1600;
pub const MAX_TOOL_ARGS_CHARS: usize = 900;
pub const MAX_HISTORY_SUMMARY_CHARS: usize = 2200;
pub const MAX_HISTORY_ITEMS: usize = 10;
pub const MAX_TAIL_MESSAGES: usize = 8;
pub const MAX_TAIL_CHARS: usize = 7000;

pub const SCHEMA_KEEP_KEYS: &[&str] = &[
    "type",
    "properties",
    "required",
    "items",
    "enum",
    "oneOf",
    "anyOf",
    "allOf",
    "additionalProperties",
    "format",
    "minimum",
    "maximum",
    "minItems",
    "maxItems",
    "minLength",
    "maxLength",
    "nullable",
];

static HARNESS_BLOCK_REGEXES: OnceLock<Vec<Regex>> = OnceLock::new();

fn harness_block_regexes() -> &'static Vec<Regex> {
    HARNESS_BLOCK_REGEXES.get_or_init(|| {
        vec![
            Regex::new(r"(?is)<environment_context\b[^>]*>.*?</environment_context>").expect("rx 1"),
            Regex::new(r"(?is)<permissions instructions\b[^>]*>.*?</permissions instructions>").expect("rx 2"),
            Regex::new(r"(?is)<collaboration_mode\b[^>]*>.*?</collaboration_mode>").expect("rx 3"),
            Regex::new(r"(?is)<skills_instructions\b[^>]*>.*?</skills_instructions>").expect("rx 4"),
            Regex::new(r"(?is)<system-reminder\b[^>]*>.*?</system-reminder>").expect("rx 5"),
        ]
    })
}

pub fn content_to_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut out = String::new();
            for blk in arr {
                match blk {
                    Value::String(s) => out.push_str(s),
                    Value::Object(obj) => {
                        if let Some(t) = obj.get("text").and_then(Value::as_str) {
                            out.push_str(t);
                        } else if let Some(o) = obj.get("output").and_then(Value::as_str) {
                            out.push_str(o);
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        other => other.to_string(),
    }
}

pub fn looks_like_harness_user(text: &str) -> bool {
    HARNESS_USER_MARKERS.iter().any(|m| text.contains(m))
}

pub fn looks_like_harness_system(text: &str) -> bool {
    HARNESS_SYSTEM_MARKERS.iter().any(|m| text.contains(m))
}

/// Remove harness boilerplate blocks while keeping genuine instructions on remaining lines.
pub fn strip_harness_blocks(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut cur = text.to_string();
    for rx in harness_block_regexes() {
        cur = rx.replace_all(&cur, "\n").into_owned();
    }
    let mut prefixes: Vec<String> = vec![
        "# agents.md instructions".into(),
        "# agents.md spec".into(),
        "# claudemd".into(),
    ];
    for m in HARNESS_USER_MARKERS.iter().chain(HARNESS_SYSTEM_MARKERS.iter()) {
        prefixes.push(m.trim().to_ascii_lowercase());
    }
    let kept: Vec<&str> = cur
        .lines()
        .filter(|line| {
            let low = line.trim().to_ascii_lowercase();
            !prefixes.iter().any(|p| low.starts_with(p.as_str()))
        })
        .collect();
    kept.join("\n").trim().to_string()
}

pub fn truncate_text(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let total_chars = trimmed.chars().count();
    if total_chars <= limit {
        return trimmed.to_string();
    }
    let keep = limit.saturating_sub(24);
    let head: String = trimmed.chars().take(keep).collect();
    let trimmed_head = head.trim_end();
    format!("{trimmed_head} ... [truncated {} chars]", total_chars - keep)
}

pub fn summarize_free_text(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let total_chars = trimmed.chars().count();
    if total_chars <= limit {
        return trimmed.to_string();
    }
    let head_len = limit / 2;
    let tail_len = limit / 3;
    let head: String = trimmed.chars().take(head_len).collect();
    let tail: String = if tail_len == 0 {
        String::new()
    } else {
        trimmed
            .chars()
            .skip(total_chars.saturating_sub(tail_len))
            .collect()
    };
    let head_t = head.trim_end();
    let tail_t = tail.trim_start();
    let omitted = total_chars
        .saturating_sub(head_t.chars().count())
        .saturating_sub(tail_t.chars().count());
    format!("{head_t}\n... [{omitted} chars omitted] ...\n{tail_t}")
}

pub fn summarize_tool_output(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let newline_count = trimmed.bytes().filter(|&b| b == b'\n').count();
    if trimmed.chars().count() <= MAX_TOOL_OUTPUT_CHARS && newline_count <= 24 {
        return trimmed.to_string();
    }

    let lines: Vec<&str> = trimmed.lines().collect();
    let exit_line = lines
        .iter()
        .map(|l| l.trim())
        .find(|l| l.contains("Process exited with code"))
        .unwrap_or("");
    let useful: Vec<&str> = lines
        .iter()
        .map(|l| l.trim_end())
        .filter(|s| {
            *s != "Output:"
                && !s.starts_with("Chunk ID:")
                && !s.starts_with("Wall time:")
                && !s.starts_with("Original token count:")
                && !s.starts_with("Process exited with code")
        })
        .collect();

    let head = &useful[..useful.len().min(10)];
    let tail = if useful.len() > 16 {
        &useful[useful.len() - 6..]
    } else {
        &[]
    };
    let omitted = useful.len().saturating_sub(head.len() + tail.len());

    let mut parts: Vec<String> = Vec::new();
    if !exit_line.is_empty() {
        parts.push(exit_line.to_string());
    }
    if !head.is_empty() {
        parts.push("Key output:".to_string());
        for h in head {
            parts.push((*h).to_string());
        }
    }
    if omitted > 0 {
        parts.push(format!("... [omitted {omitted} lines] ..."));
    }
    if !tail.is_empty() {
        parts.push("Recent tail:".to_string());
        for t in tail {
            parts.push((*t).to_string());
        }
    }
    let summary = parts
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    let target = if summary.is_empty() { trimmed } else { summary.as_str() };
    truncate_text(target, MAX_TOOL_OUTPUT_CHARS)
}

pub fn tool_output_inline_summary(text: &str) -> String {
    let summarized = summarize_tool_output(text).replace('\n', " | ");
    truncate_text(&summarized, 220)
}

fn shrink_json_value(value: &Value, depth: usize, key: &str) -> Value {
    if depth >= 4 {
        return Value::String("<omitted>".to_string());
    }
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            let total = map.len();
            for (idx, (k, v)) in map.iter().enumerate() {
                if idx >= 12 {
                    out.insert("_omitted_keys".into(), Value::from(total - idx));
                    break;
                }
                out.insert(k.clone(), shrink_json_value(v, depth + 1, k));
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            let mut trimmed: Vec<Value> = arr
                .iter()
                .take(6)
                .map(|v| shrink_json_value(v, depth + 1, key))
                .collect();
            if arr.len() > 6 {
                trimmed.push(Value::String(format!("<omitted {} items>", arr.len() - 6)));
            }
            Value::Array(trimmed)
        }
        Value::String(s) => {
            let limit = if matches!(key, "cmd" | "chars" | "patch" | "content" | "text" | "question") {
                240
            } else {
                120
            };
            Value::String(truncate_text(s, limit))
        }
        other => other.clone(),
    }
}

pub fn summarize_tool_arguments(name: &str, arguments: Option<&Value>) -> String {
    let Some(val) = arguments else {
        return String::new();
    };
    let Value::String(arg_str) = val else {
        return serde_json::to_string(val).unwrap_or_else(|_| {
            serde_json::json!({ "summary": truncate_text(&val.to_string(), 240) }).to_string()
        });
    };
    if arg_str.chars().count() <= MAX_TOOL_ARGS_CHARS {
        return arg_str.clone();
    }
    if name == "apply_patch" {
        return serde_json::json!({
            "summary": "Large apply_patch payload omitted; a patch was prepared or applied in a previous step."
        })
        .to_string();
    }
    match serde_json::from_str::<Value>(arg_str) {
        Ok(parsed) => {
            let shrunk = shrink_json_value(&parsed, 0, "");
            serde_json::to_string(&shrunk).unwrap_or_else(|_| "{}".into())
        }
        Err(_) => serde_json::json!({ "summary": truncate_text(arg_str, 320) }).to_string(),
    }
}

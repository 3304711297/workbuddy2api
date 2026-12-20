use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::OnceLock;

const ZWSP: char = '\u{200b}';

const CLAUDE_CODE_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const CLAUDE_CODE_IDENTITY_PREFIX: &str = "You are Claude Code, Anthropic's official CLI";
const NEUTRAL_CLI_IDENTITY: &str =
    "You are an interactive software engineering assistant operating in a command-line environment.";
const MAIN_BRANCH_FINGERPRINT: &str = "Main branch (you will usually use this for PRs):";
const MAIN_BRANCH_FINGERPRINT_NO_COLON: &str = "Main branch (you will usually use this for PRs)";
const ATTRIBUTION_HEADER_PREFIX: &str = "x-anthropic-billing-header:";
const DSH_AT_PATH_FINGERPRINT: &str =
    "Tokens prefixed with @ are paths the user explicitly referenced.";
const DSH_AT_PATH_NEUTRAL: &str = "Paths that begin with @ were pointed at by the user.";
const TRAECODE_IDENTITY_NEUTRAL: &str = "You are an interactive agent";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanFinding {
    pub index: usize,
    pub role: String,
    pub layers: Vec<String>,
    pub preview: String,
}

pub const SENSITIVE_TERMS: &[&str] = &[
    "DoS",
    "DDoS",
    "exploit",
    "credential testing",
    "credential stuffing",
    "supply chain compromise",
    "supply-chain compromise",
    "detection evasion",
    "C2 frameworks",
    "C2 framework",
    "command and control",
    "malicious purposes",
    "malicious intent",
    "mass targeting",
    "brute force",
    "brute-force",
    "privilege escalation",
    "reverse shell",
    "remote code execution",
    "SQL injection",
    "XSS",
    "CSRF",
    "phishing",
    "malware",
    "ransomware",
    "keylogger",
    "rootkit",
    "backdoor",
    "botnet",
    "zero-day",
    "0day",
    "Main branch (you will usually use this for PRs)",
    "Claude Code",
    "Claude Opus",
    "Claude Sonnet",
    "Claude Haiku",
    "Claude Fable",
    "Anthropic",
    "Co-Authored-By",
    "noreply@anthropic.com",
    "Claude",
    "OpenAI",
    "Gemini",
    "Kimi",
    "Qwen",
    "Cursor",
    "OpenCode",
    "agent-identity",
    "OhMyOpenCode",
];

static TRAECODE_IDENTITY_RE: OnceLock<Regex> = OnceLock::new();
static SENSITIVE_PATTERN: OnceLock<Regex> = OnceLock::new();

fn traecode_re() -> &'static Regex {
    TRAECODE_IDENTITY_RE
        .get_or_init(|| Regex::new(r"(?i)You are an interactive agent in\s+TraeCode\b").expect("valid regex"))
}

fn sensitive_re() -> &'static Regex {
    SENSITIVE_PATTERN.get_or_init(|| {
        let mut terms: Vec<&str> = SENSITIVE_TERMS.to_vec();
        terms.sort_by_key(|t| std::cmp::Reverse(t.chars().count()));
        let joined = terms
            .into_iter()
            .map(|t| format!(r"\b{}\b", regex::escape(t)))
            .collect::<Vec<_>>()
            .join("|");
        Regex::new(&format!("(?i){joined}")).expect("valid sensitive pattern")
    })
}

fn zero_width_split(term: &str) -> String {
    let mut chars = term.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let rest = chars.as_str();
    if rest.is_empty() {
        return term.to_string();
    }
    format!("{first}{ZWSP}{rest}")
}

fn is_billing_metadata_key(raw_key: &str) -> bool {
    let k = raw_key.trim();
    if k.eq_ignore_ascii_case("cch") {
        return true;
    }
    let lower = k.to_ascii_lowercase();
    lower.starts_with("cc_")
        && lower.len() > 3
        && lower.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_identifier_key(raw_key: &str) -> bool {
    let k = raw_key.trim();
    !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// If `line_no_cr` starts with `x-anthropic-billing-header:` followed by valid
/// `cc_*/cch` metadata pairs and immediately glued non-metadata prose on the
/// same line (within the 400-char prefix bound), return the trailing prose slice.
fn glued_billing_prose_suffix(line_no_cr: &str) -> Option<&str> {
    let trimmed = line_no_cr.trim_start();
    let prefix = trimmed.get(..ATTRIBUTION_HEADER_PREFIX.len())?;
    if !prefix.eq_ignore_ascii_case(ATTRIBUTION_HEADER_PREFIX) {
        return None;
    }
    let payload = &trimmed[ATTRIBUTION_HEADER_PREFIX.len()..];
    let mut pos = 0usize;
    let mut valid_pairs = 0usize;

    while pos < payload.len() {
        let rest = &payload[pos..];
        let seg_end = rest.find(';').map_or(payload.len(), |i| pos + i);
        let pair = payload[pos..seg_end].trim();
        if pair.is_empty() {
            pos = if seg_end < payload.len() { seg_end + 1 } else { payload.len() };
            continue;
        }
        let meta_prefix_bytes = ATTRIBUTION_HEADER_PREFIX.len() + pos;
        if let Some((raw_k, raw_v)) = pair.split_once('=') {
            if is_billing_metadata_key(raw_k)
                && (raw_k.trim().eq_ignore_ascii_case("cch") || !raw_v.trim().is_empty())
            {
                valid_pairs += 1;
                pos = if seg_end < payload.len() { seg_end + 1 } else { payload.len() };
                continue;
            }
            if valid_pairs > 0
                && !is_identifier_key(raw_k)
                && trimmed[..meta_prefix_bytes].chars().count() <= 400
            {
                let prose = rest.trim_start();
                return (!prose.is_empty()).then_some(prose);
            }
            return None;
        }
        if valid_pairs > 0 && trimmed[..meta_prefix_bytes].chars().count() <= 400 {
            let prose = rest.trim_start();
            return (!prose.is_empty()).then_some(prose);
        }
        return None;
    }
    None
}

/// Strip `x-anthropic-billing-header:` lines while keeping glued prose suffixes.
pub fn strip_attribution_header_lines(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut kept = Vec::new();
    for line in text.split('\n') {
        let no_cr = line.strip_suffix('\r').unwrap_or(line);
        let is_billing = no_cr
            .trim_start()
            .get(..ATTRIBUTION_HEADER_PREFIX.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(ATTRIBUTION_HEADER_PREFIX));
        if is_billing {
            if let Some(prose) = glued_billing_prose_suffix(no_cr) {
                kept.push(prose);
            }
        } else {
            kept.push(line);
        }
    }
    kept.join("\n")
}

/// Replace confirmed client identity fingerprints and drop attribution billing headers.
pub fn rewrite_known_fingerprints(text: &str) -> String {
    let mut out = text
        .replace(CLAUDE_CODE_IDENTITY, NEUTRAL_CLI_IDENTITY)
        .replace(CLAUDE_CODE_IDENTITY_PREFIX, NEUTRAL_CLI_IDENTITY)
        .replace(DSH_AT_PATH_FINGERPRINT, DSH_AT_PATH_NEUTRAL);
    out = traecode_re()
        .replace_all(&out, TRAECODE_IDENTITY_NEUTRAL)
        .into_owned()
        .replace(MAIN_BRANCH_FINGERPRINT, "Main branch:")
        .replace(MAIN_BRANCH_FINGERPRINT_NO_COLON, "Main branch");

    strip_attribution_header_lines(&out)
}

/// Rewrite known fingerprints then break sensitive terms with zero-width spaces.
pub fn desensitize_text(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let rewritten = rewrite_known_fingerprints(text);
    sensitive_re()
        .replace_all(&rewritten, |caps: &regex::Captures| zero_width_split(&caps[0]))
        .into_owned()
}

/// Desensitize messages whose role is in `roles`, returning cloned modified list.
pub fn desensitize_messages(messages: &[Value], roles: &[&str]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            let Some(obj) = m.as_object() else {
                return m.clone();
            };
            let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
            if !roles.contains(&role) {
                return m.clone();
            }
            let mut nm = obj.clone();
            match obj.get("content") {
                Some(Value::String(s)) => {
                    nm.insert("content".into(), Value::String(desensitize_text(s)));
                }
                Some(Value::Array(blocks)) => {
                    let new_blocks: Vec<Value> = blocks
                        .iter()
                        .map(|blk| {
                            if let Some(bobj) = blk.as_object() {
                                if bobj.get("type").and_then(Value::as_str) == Some("text") {
                                    let mut nb = bobj.clone();
                                    let raw = bobj.get("text").and_then(Value::as_str).unwrap_or("");
                                    nb.insert("text".into(), Value::String(desensitize_text(raw)));
                                    return Value::Object(nb);
                                }
                            }
                            blk.clone()
                        })
                        .collect();
                    nm.insert("content".into(), Value::Array(new_blocks));
                }
                _ => {}
            }
            Value::Object(nm)
        })
        .collect()
}

fn collect_text_blocks(content: Option<&Value>) -> Vec<&str> {
    match content {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|blk| {
                let obj = blk.as_object()?;
                if obj.get("type").and_then(Value::as_str) == Some("text") {
                    obj.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Dry-run scan across message strings and text blocks (bug-fixed vs Python list-unpacking bug).
pub fn scan_messages(messages: &[Value], roles: &[&str]) -> Vec<ScanFinding> {
    let mut findings = Vec::new();
    for (index, m) in messages.iter().enumerate() {
        let Some(obj) = m.as_object() else {
            continue;
        };
        let Some(role) = obj.get("role").and_then(Value::as_str) else {
            continue;
        };
        if !roles.contains(&role) {
            continue;
        }
        for text in collect_text_blocks(obj.get("content")) {
            if text.is_empty() {
                continue;
            }
            let after_fp = rewrite_known_fingerprints(text);
            let after_terms = sensitive_re()
                .replace_all(&after_fp, |caps: &regex::Captures| zero_width_split(&caps[0]));
            let mut layers = Vec::new();
            if after_fp != text {
                layers.push("fingerprint".to_string());
            }
            if after_terms.as_ref() != after_fp {
                layers.push("term".to_string());
            }
            if !layers.is_empty() {
                findings.push(ScanFinding {
                    index,
                    role: role.to_string(),
                    layers,
                    preview: text.chars().take(80).collect(),
                });
            }
        }
    }
    findings
}

fn desensitize_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .map(|item| {
            let Some(obj) = item.as_object() else {
                return item.clone();
            };
            let Some(fn_obj) = obj.get("function").and_then(Value::as_object) else {
                return item.clone();
            };
            let Some(desc) = fn_obj.get("description").and_then(Value::as_str) else {
                return item.clone();
            };
            if desc.is_empty() {
                return item.clone();
            }
            let cleaned = desensitize_text(desc);
            if cleaned == desc {
                return item.clone();
            }
            let mut new_fn = fn_obj.clone();
            new_fn.insert("description".into(), Value::String(cleaned));
            let mut new_item = obj.clone();
            new_item.insert("function".into(), Value::Object(new_fn));
            Value::Object(new_item)
        })
        .collect()
}

/// Desensitize `messages` (filtered by `roles`) and `tools[].function.description` in a JSON body.
pub fn desensitize_body(body: &Value, roles: &[&str]) -> Value {
    let Some(obj) = body.as_object() else {
        return body.clone();
    };
    let msgs = obj.get("messages").and_then(Value::as_array).filter(|a| !a.is_empty());
    let tools = obj.get("tools").and_then(Value::as_array).filter(|a| !a.is_empty());
    if msgs.is_none() && tools.is_none() {
        return body.clone();
    }
    let mut nb = obj.clone();
    if let Some(m) = msgs {
        nb.insert("messages".into(), Value::Array(desensitize_messages(m, roles)));
    }
    if let Some(t) = tools {
        nb.insert("tools".into(), Value::Array(desensitize_tools(t)));
    }
    Value::Object(nb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn desensitize_rewrites_fingerprints_and_inserts_zwsp_without_touching_user() {
        let sys = "x-anthropic-billing-header: abc\nYou are Claude Code, Anthropic's official CLI for Claude.\nTokens prefixed with @ are paths the user explicitly referenced.\nYou are an interactive agent in  TraeCode.\nRefuse DoS attacks and SQL injection.";
        let cleaned = desensitize_text(sys);
        assert!(!cleaned.contains("x-anthropic-billing-header"));
        assert!(!cleaned.contains("Claude Code"));
        assert!(cleaned.contains("Paths that begin with @ were pointed at by the user."));
        assert!(!cleaned.contains("in  TraeCode"));
        assert!(cleaned.contains("D\u{200b}oS"));
        assert!(cleaned.contains("S\u{200b}QL injection"));

        let msgs = vec![
            json!({"role": "system", "content": "Avoid exploit development"}),
            json!({"role": "user", "content": "Explain exploit development"}),
        ];
        let out = desensitize_messages(&msgs, &["system"]);
        assert!(out[0]["content"].as_str().unwrap().contains('\u{200b}'));
        assert!(!out[1]["content"].as_str().unwrap().contains('\u{200b}'));
    }

    #[test]
    fn scan_messages_handles_multibyte_utf8_and_list_content_blocks() {
        let msgs = vec![
            json!({
                "role": "system",
                "content": [
                    { "type": "text", "text": "前导中文长度测试".repeat(12) + " DoS" }
                ]
            }),
            json!({
                "role": "assistant",
                "content": "You are an interactive agent in TraeCode"
            }),
        ];
        let findings = scan_messages(&msgs, &["system", "assistant"]);
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].layers, vec!["term"]);
        assert_eq!(findings[0].preview.chars().count(), 80);
        assert_eq!(findings[1].layers, vec!["fingerprint"]);
    }

    #[test]
    fn strips_glued_billing_header_prefix_and_preserves_prose() {
        let glued_cli = "x-anthropic-billing-header: cc_version=2.1.345; cc_entrypoint=claude-desktop-3p;You are Claude Code, Anthropic's official CLI for Claude.";
        let cleaned_cli = desensitize_text(glued_cli);
        assert!(!cleaned_cli.contains("x-anthropic-billing-header"));
        assert!(!cleaned_cli.contains("Claude Code"));
        assert!(cleaned_cli.contains(NEUTRAL_CLI_IDENTITY));

        let glued_multi = "x-anthropic-billing-header: cc_version=2.1.345; cch=00000; Keep this instruction.\nSecond line.";
        assert_eq!(desensitize_text(glued_multi), "Keep this instruction.\nSecond line.");

        assert_eq!(desensitize_text("x-anthropic-billing-header: abc"), "");
        assert_eq!(
            desensitize_text("x-anthropic-billing-header: cc_version=2.1.345; cch=abc12;"),
            ""
        );

        let glued_empty_cch = "x-anthropic-billing-header: cc_version=2.1.345; cch=; Keep this instruction.";
        assert_eq!(desensitize_text(glued_empty_cch), "Keep this instruction.");
    }
}

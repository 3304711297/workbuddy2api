use crate::desensitize::strip_attribution_header_lines;
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

const TOTAL_TOKENS_COUNTDOWN: &str =
    r"<total_tokens>\s*-?[\d,._]+\s*tokens?\s+left\s*</total_tokens>";

static CLIENT_USAGE_HINTS: OnceLock<[Regex; 4]> = OnceLock::new();

fn usage_hint_regexes() -> &'static [Regex; 4] {
    CLIENT_USAGE_HINTS.get_or_init(|| {
        [
            Regex::new(r"(?i)<system-reminder>\s*Token usage:[^<]*</system-reminder>")
                .expect("valid regex 1"),
            Regex::new(r"(?i)Token usage:\s*-?\d+\s*/\s*-?\d+\s*;\s*-?\d+\s+remaining")
                .expect("valid regex 2"),
            Regex::new(&format!(
                r"(?i)<system-reminder>\s*{TOTAL_TOKENS_COUNTDOWN}\s*</system-reminder>"
            ))
            .expect("valid regex 3"),
            Regex::new(&format!(r"(?i){TOTAL_TOKENS_COUNTDOWN}")).expect("valid regex 4"),
        ]
    })
}

/// Strip Claude Code client-side token countdown hints, preserving adjacent real text.
pub fn strip_client_usage_hints(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut cur = text.to_string();
    for rx in usage_hint_regexes() {
        cur = rx.replace_all(&cur, "").into_owned();
    }
    cur.trim().to_string()
}

/// Strip `x-anthropic-billing-header:` lines and client usage hints.
pub fn strip_attribution(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    strip_client_usage_hints(&strip_attribution_header_lines(text))
}

/// Extract sanitized `system` prompt text from string or text-block array.
pub fn extract_system_prompt(system_raw: Option<&Value>) -> Option<String> {
    let raw = system_raw?;
    match raw {
        Value::String(s) => {
            let cleaned = strip_attribution(s);
            (!cleaned.is_empty()).then_some(cleaned)
        }
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                match item {
                    Value::String(s) => {
                        let cleaned = strip_attribution(s);
                        if !cleaned.is_empty() {
                            parts.push(cleaned);
                        }
                    }
                    Value::Object(obj)
                        if obj.get("type").and_then(Value::as_str) == Some("text") =>
                    {
                        let text = obj.get("text").and_then(Value::as_str).unwrap_or("");
                        let cleaned = strip_attribution(text);
                        if !cleaned.is_empty() {
                            parts.push(cleaned);
                        }
                    }
                    _ => {}
                }
            }
            let joined = parts.join("\n\n").trim().to_string();
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_attribution_preserves_glued_prose_and_drops_pure_headers() {
        let glued = "x-anthropic-billing-header: cc_version=2.1.345; cc_entrypoint=claude-desktop-3p;Keep this instruction.";
        assert_eq!(strip_attribution(glued), "Keep this instruction.");

        let multi = "x-anthropic-billing-header: foo\nYou help users.";
        assert_eq!(strip_attribution(multi), "You help users.");

        let pure_meta = "x-anthropic-billing-header: cc_version=2.1.345; cch=deadbeef;";
        assert_eq!(strip_attribution(pure_meta), "");
    }
}

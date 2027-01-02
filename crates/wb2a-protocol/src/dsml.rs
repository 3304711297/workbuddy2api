//! Repair DeepSeek native `<｜｜DSML｜｜ calls>` tool-call markup leaked as plain text.
//!
//! Ported from MIT-licensed `linguo2625469/workbuddy2api-panel` (`internal/upstream/dsml.go`,
//! also carried in `renp666/workbuddy2api-ui-me` patch `0016-dsml-markup-repair.patch`).
//!
//! Design invariant: never swallow bytes. Any unclosed block, block exceeding 256 KiB,
//! interleaved prose, malformed parameter, disallowed tool name, or non-`stop` completion
//! is emitted verbatim.

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

const MARKUP_PIPE: &str = "\u{FF5C}\u{FF5C}";
const MARKUP_MAX_BLOCK_BYTES: usize = 256 * 1024;

static MARKUP_OPEN: LazyLock<String> =
    LazyLock::new(|| format!("<{MARKUP_PIPE}DSML{MARKUP_PIPE} calls>"));
static MARKUP_CLOSE: LazyLock<String> =
    LazyLock::new(|| format!("</{MARKUP_PIPE}DSML{MARKUP_PIPE} calls>"));
static MARKUP_INVOKE_CLOSE: LazyLock<String> =
    LazyLock::new(|| format!("</{MARKUP_PIPE}DSML{MARKUP_PIPE} invoke>"));
static MARKUP_PARAM_CLOSE: LazyLock<String> =
    LazyLock::new(|| format!("</{MARKUP_PIPE}DSML{MARKUP_PIPE} parameter>"));

static MARKUP_INVOKE_RE: LazyLock<Regex> = LazyLock::new(|| {
    let prefix = regex::escape(&format!("<{MARKUP_PIPE}DSML{MARKUP_PIPE}"));
    Regex::new(&format!(r#"{prefix}\s+invoke\s+name="([^"]*)"\s*>"#))
        .expect("valid DSML invoke regex")
});
static MARKUP_PARAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    let prefix = regex::escape(&format!("<{MARKUP_PIPE}DSML{MARKUP_PIPE}"));
    Regex::new(&format!(
        r#"{prefix}\s+parameter\s+name="([^"]*)"(?:\s+string="(true|false)")?\s*>"#
    ))
    .expect("valid DSML parameter regex")
});
static MARKUP_TOOL_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_.:-]{0,63}$").expect("valid tool name regex")
});

/// A recovered tool invocation parsed from DSML text markup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DsmlCall {
    pub name: String,
    pub arguments: String,
}

/// Extract declared and historical tool names usable for strict DSML validation.
pub fn tool_name_allowlist(body: &Value) -> HashSet<String> {
    let mut names = HashSet::new();
    let Some(obj) = body.as_object() else {
        return names;
    };

    if let Some(tools) = obj.get("tools").and_then(Value::as_array) {
        for t in tools {
            let Some(tobj) = t.as_object() else {
                continue;
            };
            if let Some(n) = tobj
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                names.insert(n.to_owned());
            } else if let Some(n) = tobj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                names.insert(n.to_owned());
            }
        }
    }

    if let Some(funcs) = obj.get("functions").and_then(Value::as_array) {
        for f in funcs {
            if let Some(n) = f.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                names.insert(n.to_owned());
            }
        }
    }

    if let Some(msgs) = obj.get("messages").and_then(Value::as_array) {
        for m in msgs {
            let Some(mobj) = m.as_object() else {
                continue;
            };
            if let Some(tcs) = mobj.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    if let Some(n) = tc
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        names.insert(n.to_owned());
                    }
                }
            }
            if let Some(n) = m
                .pointer("/function_call/name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                names.insert(n.to_owned());
            }
        }
    }

    names
}

fn parse_markup_params(body: &str) -> Option<String> {
    let mut args = Map::new();
    let mut pos = 0usize;
    let param_close = MARKUP_PARAM_CLOSE.as_str();

    while let Some(caps) = MARKUP_PARAM_RE.captures(&body[pos..]) {
        let m = caps.get(0)?;
        if !body[pos..pos + m.start()].trim().is_empty() {
            return None;
        }
        let name = caps.get(1)?.as_str();
        let is_string = caps.get(2).is_some_and(|v| v.as_str() == "true");
        let val_start = pos + m.end();
        let end_rel = body[val_start..].find(param_close)?;
        let raw = &body[val_start..val_start + end_rel];
        pos = val_start + end_rel + param_close.len();

        let val = if is_string {
            Value::String(raw.to_owned())
        } else if let Ok(parsed) = serde_json::from_str::<Value>(raw.trim()) {
            parsed
        } else {
            Value::String(raw.to_owned())
        };
        args.insert(name.to_owned(), val);
    }

    if !body[pos..].trim().is_empty() {
        return None;
    }
    serde_json::to_string(&Value::Object(args)).ok()
}

fn parse_markup_block(inner: &str, allowed: &HashSet<String>) -> Option<Vec<DsmlCall>> {
    let strict = !allowed.is_empty();
    let mut out = Vec::new();
    let mut pos = 0usize;
    let invoke_close = MARKUP_INVOKE_CLOSE.as_str();

    while let Some(caps) = MARKUP_INVOKE_RE.captures(&inner[pos..]) {
        let m = caps.get(0)?;
        if !inner[pos..pos + m.start()].trim().is_empty() {
            return None;
        }
        let name = caps.get(1)?.as_str();
        let body_start = pos + m.end();
        let end_rel = inner[body_start..].find(invoke_close)?;
        let body = &inner[body_start..body_start + end_rel];
        pos = body_start + end_rel + invoke_close.len();

        let arguments = parse_markup_params(body)?;
        if strict {
            if !allowed.contains(name) {
                return None;
            }
        } else if !MARKUP_TOOL_NAME_RE.is_match(name) {
            return None;
        }
        out.push(DsmlCall {
            name: name.to_owned(),
            arguments,
        });
    }

    if out.is_empty() || !inner[pos..].trim().is_empty() {
        return None;
    }
    Some(out)
}

fn markup_start_candidate(s: &str, open: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'<' {
            continue;
        }
        let rest = &s[idx..];
        if rest.len() >= open.len() {
            if rest.starts_with(open) {
                return Some(idx);
            }
        } else if open.starts_with(rest) {
            return Some(idx);
        }
    }
    None
}

/// Stateful streaming/non-streaming DSML markup repair machine.
#[derive(Debug, Clone)]
pub struct DsmlRepair {
    allowed: HashSet<String>,
    allow_unknown: bool,
    hold: String,
    in_block: bool,
    seen: usize,
    rejected: usize,
    converted: usize,
}

impl DsmlRepair {
    pub fn new(allowed: HashSet<String>, allow_unknown: bool) -> Self {
        Self {
            allowed,
            allow_unknown,
            hold: String::new(),
            in_block: false,
            seen: 0,
            rejected: 0,
            converted: 0,
        }
    }

    pub fn enabled(&self) -> bool {
        !self.allowed.is_empty() || self.allow_unknown
    }

    pub fn seen(&self) -> usize {
        self.seen
    }

    pub fn rejected(&self) -> usize {
        self.rejected
    }

    pub fn converted(&self) -> usize {
        self.converted
    }

    pub fn reset(&mut self) {
        self.hold.clear();
        self.in_block = false;
        self.seen = 0;
        self.rejected = 0;
        self.converted = 0;
    }

    /// Feed a text delta, returning `(emitted_plain_text, recovered_calls)`.
    pub fn feed(&mut self, text: &str) -> (String, Vec<DsmlCall>) {
        if !self.enabled() || (text.is_empty() && self.hold.is_empty()) {
            return (text.to_owned(), Vec::new());
        }
        let open = MARKUP_OPEN.as_str();
        let close = MARKUP_CLOSE.as_str();

        let mut combined = String::with_capacity(self.hold.len() + text.len());
        combined.push_str(&self.hold);
        combined.push_str(text);
        self.hold.clear();

        let mut s = combined.as_str();
        let mut emit = String::new();
        let mut calls = Vec::new();

        loop {
            if !self.in_block {
                let Some(idx) = markup_start_candidate(s, open) else {
                    emit.push_str(s);
                    break;
                };
                if s.len() - idx < open.len() {
                    emit.push_str(&s[..idx]);
                    self.hold.push_str(&s[idx..]);
                    break;
                }
                emit.push_str(&s[..idx]);
                s = &s[idx + open.len()..];
                self.in_block = true;
                continue;
            }

            let Some(end_idx) = s.find(close) else {
                if s.len() > MARKUP_MAX_BLOCK_BYTES {
                    emit.push_str(open);
                    emit.push_str(s);
                    self.in_block = false;
                    break;
                }
                self.hold.push_str(s);
                break;
            };

            let inner = &s[..end_idx];
            s = &s[end_idx + close.len()..];
            self.in_block = false;
            self.seen += 1;

            if let Some(got) = parse_markup_block(inner, &self.allowed) {
                self.converted += got.len();
                calls.extend(got);
            } else {
                self.rejected += 1;
                emit.push_str(open);
                emit.push_str(inner);
                emit.push_str(close);
            }
        }

        (emit, calls)
    }

    /// Flush any buffered tail bytes verbatim at EOF (never drops unclosed blocks).
    pub fn flush(&mut self) -> String {
        if !self.enabled() {
            return String::new();
        }
        let mut out = if self.in_block {
            let mut s = String::with_capacity(MARKUP_OPEN.len() + self.hold.len());
            s.push_str(MARKUP_OPEN.as_str());
            s.push_str(&self.hold);
            s
        } else {
            std::mem::take(&mut self.hold)
        };
        if self.in_block {
            self.hold.clear();
            self.in_block = false;
        }
        if out.is_empty() {
            out = String::new();
        }
        out
    }
}

/// Repair DSML tool-call markup inside a collected OpenAI `chat.completion` object.
/// Only acts when `finish_reason == "stop"` and no structured `tool_calls` exist.
/// Returns the number of recovered tool calls.
pub fn repair_completion_dsml(
    completion: &mut Value,
    allowed: &HashSet<String>,
    allow_unknown: bool,
) -> usize {
    if allowed.is_empty() && !allow_unknown {
        return 0;
    }
    let Some(choice) = completion
        .get_mut("choices")
        .and_then(Value::as_array_mut)
        .and_then(|arr| arr.first_mut())
        .and_then(Value::as_object_mut)
    else {
        return 0;
    };
    if choice.get("finish_reason").and_then(Value::as_str) != Some("stop") {
        return 0;
    }
    let Some(msg) = choice.get_mut("message").and_then(Value::as_object_mut) else {
        return 0;
    };
    if msg
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return 0;
    }
    let Some(content) = msg.get("content").and_then(Value::as_str).map(ToOwned::to_owned) else {
        return 0;
    };
    if !content.contains(MARKUP_PIPE) {
        return 0;
    }

    let mut repair = DsmlRepair::new(allowed.clone(), allow_unknown);
    let (emitted, calls) = repair.feed(&content);
    let tail = repair.flush();
    if calls.is_empty() {
        return 0;
    }

    let remain = format!("{emitted}{tail}");
    let tool_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, c)| {
            json!({
                "id": format!("call_dsml_{i}"),
                "type": "function",
                "function": {
                    "name": c.name,
                    "arguments": c.arguments,
                }
            })
        })
        .collect();
    let count = tool_calls.len();
    msg.insert(
        "content".into(),
        if remain.trim().is_empty() {
            Value::Null
        } else {
            Value::String(remain)
        },
    );
    msg.insert("tool_calls".into(), Value::Array(tool_calls));
    choice.insert("finish_reason".into(), Value::String("tool_calls".to_owned()));
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dsml_block(inner: &str) -> String {
        format!("<{MARKUP_PIPE}DSML{MARKUP_PIPE} calls>{inner}</{MARKUP_PIPE}DSML{MARKUP_PIPE} calls>")
    }

    fn dsml_invoke(name: &str, params: &str) -> String {
        format!(
            "<{MARKUP_PIPE}DSML{MARKUP_PIPE} invoke name=\"{name}\">{params}</{MARKUP_PIPE}DSML{MARKUP_PIPE} invoke>"
        )
    }

    fn dsml_param(name: &str, is_string: Option<bool>, val: &str) -> String {
        let attr = match is_string {
            Some(true) => " string=\"true\"",
            Some(false) => " string=\"false\"",
            None => "",
        };
        format!(
            "<{MARKUP_PIPE}DSML{MARKUP_PIPE} parameter name=\"{name}\"{attr}>{val}</{MARKUP_PIPE}DSML{MARKUP_PIPE} parameter>"
        )
    }

    #[test]
    fn repairs_strict_and_weak_modes_and_preserves_escaping() {
        let raw = format!(
            "prefix\n{}",
            dsml_block(&dsml_invoke(
                "exec_command",
                &format!(
                    "{}{}",
                    dsml_param("cmd", Some(true), "echo \"hi\"\nline2"),
                    dsml_param("timeout", Some(false), "30")
                )
            ))
        );

        let allow: HashSet<String> = ["exec_command".to_owned()].into_iter().collect();
        let mut r = DsmlRepair::new(allow, false);
        let (txt, calls) = r.feed(&raw);
        assert_eq!(txt, "prefix\n");
        assert_eq!(r.flush(), "");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "exec_command");
        let parsed: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(parsed, json!({ "cmd": "echo \"hi\"\nline2", "timeout": 30 }));

        // Strict mode rejects undeclared tool names and emits verbatim
        let other: HashSet<String> = ["read_file".to_owned()].into_iter().collect();
        let mut r_strict = DsmlRepair::new(other, false);
        let (t2, c2) = r_strict.feed(&raw);
        assert!(c2.is_empty());
        assert_eq!(format!("{t2}{}", r_strict.flush()), raw);
        assert_eq!(r_strict.rejected(), 1);

        // Weak mode accepts valid identifier when allowlist empty, rejects invalid name
        let mut r_weak = DsmlRepair::new(HashSet::new(), true);
        let (_, c3) = r_weak.feed(&raw);
        assert_eq!(c3.len(), 1);

        let bad_name = dsml_block(&dsml_invoke("<tool name>", ""));
        let mut r_bad = DsmlRepair::new(HashSet::new(), true);
        let (tb, cb) = r_bad.feed(&bad_name);
        assert!(cb.is_empty());
        assert_eq!(format!("{tb}{}", r_bad.flush()), bad_name);
    }

    #[test]
    fn never_swallows_bytes_across_splits_unclosed_prose_or_overflow() {
        let block = dsml_block(&dsml_invoke(
            "ls",
            &dsml_param("path", Some(true), "src"),
        ));
        let full = format!("hi {block} bye");
        let mut r = DsmlRepair::new(HashSet::new(), true);
        let mut out = String::new();
        let mut calls = Vec::new();
        for ch in full.chars() {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            let (e, c) = r.feed(s);
            out.push_str(&e);
            calls.extend(c);
        }
        out.push_str(&r.flush());
        assert_eq!(out, "hi  bye");
        assert_eq!(calls.len(), 1);

        // Unclosed block flushes verbatim
        let unclosed = format!("start <{MARKUP_PIPE}DSML{MARKUP_PIPE} calls>partial");
        let mut ru = DsmlRepair::new(HashSet::new(), true);
        let (eu, cu) = ru.feed(&unclosed);
        assert!(cu.is_empty());
        assert_eq!(format!("{eu}{}", ru.flush()), unclosed);

        // Interleaved prose rejects block verbatim
        let prosed = dsml_block(&format!("oops {}", dsml_invoke("ls", "")));
        let mut rp = DsmlRepair::new(HashSet::new(), true);
        let (ep, cp) = rp.feed(&prosed);
        assert!(cp.is_empty());
        assert_eq!(format!("{ep}{}", rp.flush()), prosed);

        // Overflow (>256 KiB unclosed) dumps verbatim
        let big = format!("<{MARKUP_PIPE}DSML{MARKUP_PIPE} calls>{}", "a".repeat(MARKUP_MAX_BLOCK_BYTES + 10));
        let mut ro = DsmlRepair::new(HashSet::new(), true);
        let (eo, co) = ro.feed(&big);
        assert!(co.is_empty());
        assert_eq!(format!("{eo}{}", ro.flush()), big);
    }

    #[test]
    fn repair_completion_dsml_checks_stop_and_existing_tool_calls() {
        let content = dsml_block(&dsml_invoke("get_weather", &dsml_param("city", Some(true), "Tokyo")));
        let mut ok_comp = json!({
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": content },
                "finish_reason": "stop"
            }]
        });
        assert_eq!(repair_completion_dsml(&mut ok_comp, &HashSet::new(), true), 1);
        assert_eq!(ok_comp["choices"][0]["finish_reason"], "tool_calls");
        assert!(ok_comp["choices"][0]["message"]["content"].is_null());
        assert_eq!(
            ok_comp["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "get_weather"
        );

        // Truncated (finish_reason=length) must stay untouched
        let mut len_comp = json!({
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": content },
                "finish_reason": "length"
            }]
        });
        assert_eq!(repair_completion_dsml(&mut len_comp, &HashSet::new(), true), 0);
        assert_eq!(len_comp["choices"][0]["finish_reason"], "length");

        // Existing structured tool_calls must not be overwritten
        let mut existing = json!({
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": content,
                    "tool_calls": [{ "id": "real_1", "type": "function", "function": { "name": "x", "arguments": "{}" } }]
                },
                "finish_reason": "stop"
            }]
        });
        assert_eq!(repair_completion_dsml(&mut existing, &HashSet::new(), true), 0);
        assert_eq!(existing["choices"][0]["message"]["tool_calls"][0]["id"], "real_1");
    }

    #[test]
    fn tool_name_allowlist_collects_tools_functions_and_history() {
        let req = json!({
            "tools": [
                { "type": "function", "function": { "name": "fn_a" } },
                { "name": "fn_b" }
            ],
            "functions": [{ "name": "fn_c" }],
            "messages": [
                { "role": "assistant", "tool_calls": [{ "function": { "name": "fn_d" } }] },
                { "role": "assistant", "function_call": { "name": "fn_e" } }
            ]
        });
        let got = tool_name_allowlist(&req);
        for name in ["fn_a", "fn_b", "fn_c", "fn_d", "fn_e"] {
            assert!(got.contains(name), "missing {name}");
        }
    }
}

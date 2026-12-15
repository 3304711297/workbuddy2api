//! Cross-language golden parity assertions comparing Rust wb2a-protocol outputs
//! directly against fixture outputs generated from Python modules.

use serde_json::{json, Value};
use wb2a_protocol::anthropic::{strip_anthropic_sidecar, translate_anthropic_request};
use wb2a_protocol::desensitize::desensitize_body;
use wb2a_protocol::responses::project_responses_chat_body;
use wb2a_protocol::thinking::{backfill_reasoning_content, inject_thinking};

fn parse_tool_call_args(v: &Value) -> Value {
    let mut clone = v.clone();
    if let Some(msgs) = clone.get_mut("messages").and_then(Value::as_array_mut) {
        for m in msgs {
            if let Some(tcs) = m.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for tc in tcs {
                    if let Some(fn_obj) = tc.get_mut("function").and_then(Value::as_object_mut) {
                        if let Some(Value::String(s)) = fn_obj.get("arguments") {
                            if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                                fn_obj.insert("arguments".into(), parsed);
                            }
                        }
                    }
                }
            }
        }
    }
    clone
}

#[test]
fn desensitize_matches_python_golden_fixture() {
    let input = json!({
        "messages": [
            { "role": "system", "content": "You are Claude Code, Anthropic's official CLI for Claude.\nAvoid SQL injection and exploit." },
            { "role": "user", "content": "SQL injection question" }
        ],
        "tools": [{ "type": "function", "function": { "name": "t", "description": "Prevents DoS attacks" } }]
    });
    let expected = json!({
        "messages": [
            { "role": "system", "content": "You are an interactive software engineering assistant operating in a command-line environment.\nAvoid S\u{200b}QL injection and e\u{200b}xploit." },
            { "role": "user", "content": "SQL injection question" }
        ],
        "tools": [{ "type": "function", "function": { "name": "t", "description": "Prevents D\u{200b}oS attacks" } }]
    });
    assert_eq!(desensitize_body(&input, &["system", "assistant"]), expected);
}

#[test]
fn thinking_injection_and_backfill_matches_python_golden_fixture() {
    let mut body = json!({
        "model": "deepseek-r1",
        "messages": [
            { "role": "assistant", "content": "step1" },
            { "role": "user", "content": "next" }
        ]
    });
    inject_thinking(&mut body);
    backfill_reasoning_content(&mut body);
    let expected = json!({
        "model": "deepseek-r1",
        "messages": [
            { "role": "assistant", "content": "step1", "reasoning_content": "", "reasoning": " " },
            { "role": "user", "content": "next" }
        ],
        "thinking": { "type": "enabled" },
        "reasoning_effort": "high"
    });
    assert_eq!(body, expected);
}

#[test]
fn anthropic_request_translation_matches_python_golden_fixture() {
    let input = json!({
        "model": "claude-sonnet-4-5",
        "system": [{ "type": "text", "text": "x-anthropic-billing-header: abc\nHelp me." }],
        "messages": [
            { "role": "user", "content": "hi" },
            { "role": "assistant", "content": [
                { "type": "thinking", "thinking": "plan", "signature": "s1" },
                { "type": "tool_use", "id": "tu_1", "name": "read", "input": { "path": "a.rs" } }
            ] },
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "tu_1", "content": [
                    { "type": "text", "text": "line1" },
                    { "type": "text", "text": "line2" }
                ] }
            ] }
        ],
        "tools": [{
            "name": "read",
            "description": "Read file",
            "input_schema": { "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }
        }],
        "tool_choice": { "type": "tool", "name": "read" },
        "thinking": { "type": "enabled", "budget_tokens": 5000 },
        "stream": true
    });
    let expected = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            { "role": "system", "content": "Help me." },
            { "role": "user", "content": "hi" },
            {
                "role": "assistant",
                "content": Value::Null,
                "tool_calls": [{
                    "id": "tu_1",
                    "type": "function",
                    "function": { "name": "read", "arguments": "{\"path\":\"a.rs\"}" }
                }],
                "reasoning_content": "plan"
            },
            { "role": "tool", "tool_call_id": "tu_1", "content": "line1\nline2" }
        ],
        "tools": [{
            "type": "function",
            "function": {
                "name": "read",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] },
                "description": "Read file"
            }
        }],
        "tool_choice": { "type": "function", "function": { "name": "read" } },
        "chat_template_kwargs": { "enable_thinking": true },
        "thinking_budget": 5000,
        "reasoning_effort": "high",
        "stream": true
    });
    let actual = strip_anthropic_sidecar(&translate_anthropic_request(&input).unwrap());
    assert_eq!(parse_tool_call_args(&actual), parse_tool_call_args(&expected));
}

#[test]
fn responses_projection_matches_python_golden_fixture() {
    let input = json!({
        "model": "gpt-5",
        "messages": [
            { "role": "system", "content": "You are a coding agent running in the Codex CLI.\nRepo rule: stay clean." },
            { "role": "user", "content": "# AGENTS.md instructions\n<environment_context>win</environment_context>\nFix main.rs" }
        ],
        "tools": [{
            "type": "function",
            "function": {
                "name": "exec_command",
                "description": "run",
                "parameters": {
                    "type": "object",
                    "properties": { "cmd": { "type": "string", "description": "cmd desc" } },
                    "required": ["cmd"]
                }
            }
        }]
    });
    let expected = json!({
        "model": "gpt-5",
        "messages": [
            { "role": "system", "content": "You are a coding assistant serving an OpenAI-compatible CLI. Be precise, concise, safe, and action-oriented. Use available tools when needed, follow repository instructions and durable user context, and continue from the preserved recent context. If earlier history was condensed, rely on the preserved recent messages and rerun tools when exact old details are required." },
            { "role": "system", "content": "Repo rule: stay clean." },
            { "role": "user", "content": "Fix main.rs" }
        ],
        "tools": [{
            "type": "function",
            "function": {
                "name": "exec_command",
                "description": "run",
                "parameters": { "type": "object", "properties": { "cmd": { "type": "string" } }, "required": ["cmd"] }
            }
        }]
    });
    let (actual, stats) = project_responses_chat_body(&input);
    assert_eq!(actual, expected);
    assert_eq!(stats.mode, "aggressive");
    assert_eq!(stats.preserved_guidance_messages, 1);
    assert_eq!(stats.original_messages, 2);
    assert_eq!(stats.projected_messages, 3);
}

use crate::responses::projection_rules::{
    content_to_text, looks_like_harness_system, looks_like_harness_user, strip_harness_blocks,
    summarize_free_text, summarize_tool_arguments, summarize_tool_output, truncate_text,
    AGENTIC_TOOL_NAMES, BASE_SYSTEM_PROMPT, MAX_ASSISTANT_CHARS, MAX_SYSTEM_GUIDANCE_CHARS,
    MAX_USER_CHARS, SCHEMA_KEEP_KEYS,
};
use crate::responses::projection_tail::{
    build_history_summary, choose_tail_start, expand_tail_for_tool_context, merge_guidance_messages,
    messages_size,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionStats {
    pub mode: String,
    pub aggressive: bool,
    pub original_tools: usize,
    pub projected_tools: usize,
    pub original_tool_chars: usize,
    pub projected_tool_chars: usize,
    pub original_messages: usize,
    pub projected_messages: usize,
    pub original_message_chars: usize,
    pub projected_message_chars: usize,
    pub dropped_harness_messages: usize,
    pub preserved_guidance_messages: usize,
    pub summarized_history_messages: usize,
    pub anchor_user_preserved: bool,
    pub tail_messages: usize,
}

fn tool_name(tool: &Value) -> &str {
    tool.get("function")
        .unwrap_or(tool)
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn tools_size(tools: &[Value]) -> usize {
    serde_json::to_string(tools).map(|s| s.chars().count()).unwrap_or(0)
}

fn looks_like_agentic_cli(messages: &[Value], tools: &[Value]) -> bool {
    for tool in tools {
        let name = tool_name(tool);
        if !name.is_empty() && AGENTIC_TOOL_NAMES.contains(&name) {
            return true;
        }
    }
    for msg in messages {
        if !msg.is_object() {
            continue;
        }
        let text = content_to_text(msg.get("content"));
        if looks_like_harness_user(&text) || looks_like_harness_system(&text) {
            return true;
        }
    }
    false
}

fn project_schema(schema: &Value, depth: usize) -> Value {
    if depth >= 6 {
        return json!({ "type": "object" });
    }
    match schema {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if !SCHEMA_KEEP_KEYS.contains(&k.as_str()) {
                    continue;
                }
                match k.as_str() {
                    "properties" => {
                        if let Some(props) = v.as_object() {
                            let new_props: Map<String, Value> = props
                                .iter()
                                .map(|(p, ps)| (p.clone(), project_schema(ps, depth + 1)))
                                .collect();
                            out.insert("properties".into(), Value::Object(new_props));
                        }
                    }
                    "items" => {
                        out.insert("items".into(), project_schema(v, depth + 1));
                    }
                    "oneOf" | "anyOf" | "allOf" => {
                        if let Some(arr) = v.as_array() {
                            out.insert(
                                k.clone(),
                                Value::Array(arr.iter().take(6).map(|i| project_schema(i, depth + 1)).collect()),
                            );
                        }
                    }
                    "additionalProperties" if v.is_object() => {
                        out.insert("additionalProperties".into(), project_schema(v, depth + 1));
                    }
                    _ => {
                        out.insert(k.clone(), v.clone());
                    }
                }
            }
            if out.is_empty() {
                json!({ "type": "object" })
            } else {
                Value::Object(out)
            }
        }
        Value::Array(arr) => {
            Value::Array(arr.iter().take(6).map(|i| project_schema(i, depth + 1)).collect())
        }
        other => other.clone(),
    }
}

fn project_tools(tools: &[Value]) -> (Vec<Value>, usize, usize) {
    let orig_chars = tools_size(tools);
    let mut projected = Vec::new();
    for tool in tools {
        let Some(obj) = tool.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("function") {
            continue;
        }
        let fn_obj = obj.get("function").and_then(Value::as_object).unwrap_or(obj);
        let Some(name) = fn_obj.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let mut pfn = Map::new();
        pfn.insert("name".into(), json!(name));
        if let Some(desc) = fn_obj.get("description") {
            match desc {
                Value::String(s) => {
                    pfn.insert("description".into(), json!(truncate_text(s, 500)));
                }
                v if !v.is_null() => {
                    pfn.insert("description".into(), json!(v.to_string()));
                }
                _ => {}
            }
        }
        if let Some(params) = fn_obj.get("parameters") {
            pfn.insert("parameters".into(), project_schema(params, 0));
        }
        if let Some(strict) = fn_obj.get("strict") {
            pfn.insert("strict".into(), strict.clone());
        }
        projected.push(json!({ "type": "function", "function": pfn }));
    }
    let proj_chars = tools_size(&projected);
    (projected, orig_chars, proj_chars)
}

fn project_tool_call(tc: &Value) -> Option<Value> {
    let obj = tc.as_object()?;
    let fn_obj = obj.get("function").and_then(Value::as_object);
    let name = fn_obj.and_then(|f| f.get("name")).and_then(Value::as_str).unwrap_or("");
    let args = fn_obj.and_then(|f| f.get("arguments"));
    Some(json!({
        "id": obj.get("id").cloned().unwrap_or(Value::Null),
        "type": obj.get("type").and_then(Value::as_str).unwrap_or("function"),
        "function": {
            "name": name,
            "arguments": summarize_tool_arguments(name, args)
        }
    }))
}

fn project_conversation_message(msg: &Value, conservative: bool) -> Option<Value> {
    let obj = msg.as_object()?;
    let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
    let mut out = obj.clone();
    let text = content_to_text(obj.get("content"));

    match role {
        "system" => {
            out.insert("content".into(), json!(truncate_text(&text, MAX_SYSTEM_GUIDANCE_CHARS)));
            Some(Value::Object(out))
        }
        "user" => {
            out.insert("content".into(), json!(truncate_text(&text, MAX_USER_CHARS)));
            Some(Value::Object(out))
        }
        "assistant" => {
            out.insert("content".into(), json!(summarize_free_text(&text, MAX_ASSISTANT_CHARS)));
            let tool_calls: Vec<Value> = obj
                .get("tool_calls")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(project_tool_call).collect())
                .unwrap_or_default();
            if !tool_calls.is_empty() {
                out.insert("tool_calls".into(), Value::Array(tool_calls));
            } else {
                out.remove("tool_calls");
            }
            Some(Value::Object(out))
        }
        "tool" => {
            out.insert("content".into(), json!(summarize_tool_output(&text)));
            Some(Value::Object(out))
        }
        _ if conservative => {
            out.insert("content".into(), json!(truncate_text(&text, MAX_ASSISTANT_CHARS)));
            Some(Value::Object(out))
        }
        _ => None,
    }
}

fn project_messages_conservative(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .filter_map(|m| project_conversation_message(m, true))
        .collect()
}

/// Project a Chat body derived from `/v1/responses` into minimal semantic closure for upstream.
pub fn project_responses_chat_body(body: &Value) -> (Value, ProjectionStats) {
    let Some(body_obj) = body.as_object() else {
        return (body.clone(), ProjectionStats::default());
    };
    let mut projected = body_obj.clone();
    let messages: Vec<Value> = body_obj
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tools: Vec<Value> = body_obj
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let (projected_tools, orig_tool_chars, proj_tool_chars) = project_tools(&tools);
    let projected_tools_len = projected_tools.len();
    if !projected_tools.is_empty() {
        projected.insert("tools".into(), Value::Array(projected_tools));
    } else if projected.contains_key("tools") {
        projected.insert("tools".into(), json!([]));
    }

    let orig_msg_chars = messages_size(&messages);
    let aggressive = looks_like_agentic_cli(&messages, &tools);

    if !aggressive {
        let proj_msgs = project_messages_conservative(&messages);
        let proj_len = proj_msgs.len();
        let proj_chars = messages_size(&proj_msgs);
        projected.insert("messages".into(), Value::Array(proj_msgs));
        return (
            Value::Object(projected),
            ProjectionStats {
                mode: "conservative".into(),
                aggressive: false,
                original_tools: tools.len(),
                projected_tools: projected_tools_len,
                original_tool_chars: orig_tool_chars,
                projected_tool_chars: proj_tool_chars,
                original_messages: messages.len(),
                projected_messages: proj_len,
                original_message_chars: orig_msg_chars,
                projected_message_chars: proj_chars,
                ..ProjectionStats::default()
            },
        );
    }

    let mut tool_names: HashMap<String, String> = HashMap::new();
    for msg in &messages {
        if msg.get("role").and_then(Value::as_str) == Some("assistant") {
            if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    if let (Some(id), Some(name)) = (
                        tc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()),
                        tc.pointer("/function/name").and_then(Value::as_str).filter(|s| !s.is_empty()),
                    ) {
                        tool_names.insert(id.to_string(), name.to_string());
                    }
                }
            }
        }
    }

    let mut preserved_guidance = Vec::new();
    let mut conversation = Vec::new();
    let mut dropped_harness = 0usize;

    for msg in &messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
        let text = content_to_text(obj.get("content"));

        if role == "system" {
            let final_text = if looks_like_harness_system(&text) {
                let residue = strip_harness_blocks(&text);
                if residue.is_empty() {
                    dropped_harness += 1;
                    continue;
                }
                residue
            } else {
                text
            };
            let g = truncate_text(&final_text, MAX_SYSTEM_GUIDANCE_CHARS);
            if !g.is_empty() {
                preserved_guidance.push(g);
            }
            continue;
        }

        let mut patched = msg.clone();
        if role == "user" && looks_like_harness_user(&text) {
            let residue = strip_harness_blocks(&text);
            if residue.is_empty() {
                dropped_harness += 1;
                continue;
            }
            if let Some(m) = patched.as_object_mut() {
                m.insert("content".into(), Value::String(residue));
            }
        }

        if let Some(p) = project_conversation_message(&patched, false) {
            conversation.push(p);
        }
    }

    if conversation.is_empty() {
        conversation = project_messages_conservative(&messages);
    }

    let tail_start = expand_tail_for_tool_context(&conversation, choose_tail_start(&conversation));
    let latest_user_idx = conversation
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"));
    let anchor_user = latest_user_idx
        .filter(|&idx| idx < tail_start)
        .map(|idx| conversation[idx].clone());

    let omitted: Vec<Value> = conversation
        .iter()
        .enumerate()
        .take(tail_start)
        .filter(|(idx, _)| latest_user_idx != Some(*idx) || anchor_user.is_none())
        .map(|(_, m)| m.clone())
        .collect();

    let mut final_messages = vec![json!({ "role": "system", "content": BASE_SYSTEM_PROMPT })];
    let guidance_msg = merge_guidance_messages(&preserved_guidance);
    if !guidance_msg.is_empty() {
        final_messages.push(json!({ "role": "system", "content": guidance_msg }));
    }
    let summary_msg = build_history_summary(&omitted, &tool_names);
    if !summary_msg.is_empty() {
        final_messages.push(json!({ "role": "system", "content": summary_msg }));
    }
    if let Some(anchor) = anchor_user.clone() {
        final_messages.push(anchor);
    }
    final_messages.extend_from_slice(&conversation[tail_start..]);

    let final_len = final_messages.len();
    let final_chars = messages_size(&final_messages);
    projected.insert("messages".into(), Value::Array(final_messages));

    (
        Value::Object(projected),
        ProjectionStats {
            mode: "aggressive".into(),
            aggressive: true,
            original_tools: tools.len(),
            projected_tools: projected_tools_len,
            original_tool_chars: orig_tool_chars,
            projected_tool_chars: proj_tool_chars,
            original_messages: messages.len(),
            projected_messages: final_len,
            original_message_chars: orig_msg_chars,
            projected_message_chars: final_chars,
            dropped_harness_messages: dropped_harness,
            preserved_guidance_messages: preserved_guidance.len(),
            summarized_history_messages: omitted.len(),
            anchor_user_preserved: anchor_user.is_some(),
            tail_messages: conversation[tail_start..].len(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conservative_keeps_description_and_aggressive_condenses_harness() {
        let conservative_body = json!({
            "model": "deepseek-v4-pro",
            "messages": [
                { "role": "system", "content": "Plain helper" },
                { "role": "user", "content": "Hello" }
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "calc",
                    "description": "Simple calc",
                    "parameters": {
                        "type": "object",
                        "properties": { "x": { "type": "number", "description": "stripped param desc" } },
                        "required": ["x"]
                    }
                }
            }]
        });
        let (proj, stats) = project_responses_chat_body(&conservative_body);
        assert_eq!(stats.mode, "conservative");
        assert!(!stats.aggressive);
        assert_eq!(proj["tools"][0]["function"]["description"], "Simple calc");
        assert!(proj["tools"][0]["function"]["parameters"]["properties"]["x"].get("description").is_none());

        let agg_body = json!({
            "messages": [
                { "role": "system", "content": "You are a coding agent running in the Codex CLI.\n# AGENTS.md spec" },
                { "role": "system", "content": "Repository rule: keep UTF-8 safe." },
                { "role": "user", "content": "# AGENTS.md instructions\n<environment_context>ok</environment_context>\nFix bug 中文长文本" }
            ],
            "tools": [{ "type": "function", "function": { "name": "exec_command" } }]
        });
        let (proj_agg, stats_agg) = project_responses_chat_body(&agg_body);
        assert_eq!(stats_agg.mode, "aggressive");
        assert!(stats_agg.aggressive);
        assert!(stats_agg.dropped_harness_messages >= 1);
        assert_eq!(proj_agg["messages"][0]["role"], "system");
        assert_eq!(proj_agg["messages"].as_array().unwrap().last().unwrap()["content"], "Fix bug 中文长文本");
    }
}

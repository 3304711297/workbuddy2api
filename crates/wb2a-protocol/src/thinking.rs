use serde_json::{json, Value};

/// Check if model name starts with `deepseek` (case-insensitive, whitespace trimmed).
pub fn is_deepseek_model(model: Option<&str>) -> bool {
    model
        .map(str::trim)
        .is_some_and(|s| s.to_ascii_lowercase().starts_with("deepseek"))
}

fn is_disabled_word(s: &str) -> bool {
    matches!(s.trim().to_ascii_lowercase().as_str(), "disable" | "disabled" | "none" | "off")
}

/// Inject default DeepSeek thinking configuration while strictly preserving explicit disabled intent.
pub fn inject_thinking(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let model = obj.get("model").and_then(Value::as_str);
    if !is_deepseek_model(model) {
        return;
    }

    let thinking_disabled = obj
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| matches!(t.trim().to_ascii_lowercase().as_str(), "disabled" | "none" | "off"));
    let effort_disabled = obj
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .is_some_and(is_disabled_word);
    let enable_thinking_false = obj
        .get("chat_template_kwargs")
        .and_then(|c| c.get("enable_thinking"))
        .and_then(Value::as_bool)
        == Some(false);

    if thinking_disabled || effort_disabled || enable_thinking_false {
        obj.insert("thinking".into(), json!({ "type": "disabled" }));
        obj.remove("reasoning_effort");
        if let Some(kwargs) = obj.get_mut("chat_template_kwargs").and_then(Value::as_object_mut) {
            kwargs.insert("enable_thinking".into(), Value::Bool(false));
        }
        return;
    }

    if obj.get("thinking").is_none_or(Value::is_null) {
        obj.insert("thinking".into(), json!({ "type": "enabled" }));
    }

    let effort_missing = obj
        .get("reasoning_effort")
        .is_none_or(|v| v.is_null() || v.as_str().is_some_and(str::is_empty));
    if effort_missing {
        obj.insert("reasoning_effort".into(), json!("high"));
    }
}

/// Return true if thinking mode is effectively enabled for a DeepSeek model.
pub fn is_thinking_enabled(body: &Value) -> bool {
    let Some(obj) = body.as_object() else {
        return false;
    };
    if !is_deepseek_model(obj.get("model").and_then(Value::as_str)) {
        return false;
    }

    let thinking_type = obj
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(thinking_type.as_str(), "disabled" | "none" | "off") {
        return false;
    }

    let effort = obj
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(effort.as_str(), "disable" | "disabled" | "none" | "off") {
        return false;
    }

    if obj
        .get("chat_template_kwargs")
        .and_then(|c| c.get("enable_thinking"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return false;
    }

    matches!(thinking_type.as_str(), "enabled" | "true") || !effort.is_empty()
}

/// Backfill `reasoning_content` and mirror non-empty `reasoning` across assistant turns.
pub fn backfill_reasoning_content(body: &mut Value) {
    let thinking_on = is_thinking_enabled(body);
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };

    let has_reasoning = messages.iter().any(|msg| {
        let Some(obj) = msg.as_object() else {
            return false;
        };
        if obj.get("role").and_then(Value::as_str) != Some("assistant") {
            return false;
        }
        obj.get("reasoning").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
            || obj.contains_key("reasoning_content")
    });

    if !thinking_on && !has_reasoning {
        return;
    }

    for msg in messages.iter_mut() {
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        // Leave malformed non-string non-null `reasoning` untouched so upstream still rejects it (11101).
        if obj
            .get("reasoning")
            .is_some_and(|v| !v.is_null() && !v.is_string())
        {
            continue;
        }

        let rc = match obj.get("reasoning_content").and_then(Value::as_str) {
            Some(existing) => existing.to_string(),
            None => {
                let legacy = obj
                    .get("reasoning")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                obj.insert("reasoning_content".into(), Value::String(legacy.clone()));
                legacy
            }
        };

        let has_nonempty_reasoning = obj
            .get("reasoning")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !has_nonempty_reasoning {
            let mirror = if rc.is_empty() { " " } else { rc.as_str() };
            obj.insert("reasoning".into(), Value::String(mirror.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inject_thinking_handles_default_enabled_and_preserves_explicit_disabled() {
        let mut enabled = json!({ "model": "deepseek-v3.2", "messages": [] });
        inject_thinking(&mut enabled);
        assert_eq!(enabled["thinking"], json!({ "type": "enabled" }));
        assert_eq!(enabled["reasoning_effort"], "high");

        let mut disabled = json!({
            "model": "DeepSeek-R1",
            "thinking": { "type": "disabled" },
            "reasoning_effort": "high",
            "chat_template_kwargs": { "enable_thinking": true }
        });
        inject_thinking(&mut disabled);
        assert_eq!(disabled["thinking"], json!({ "type": "disabled" }));
        assert!(disabled.get("reasoning_effort").is_none());
        assert_eq!(disabled["chat_template_kwargs"]["enable_thinking"], false);
    }

    #[test]
    fn backfill_reasoning_content_mirrors_and_fills_space_placeholder_on_thinking_turn() {
        let mut body = json!({
            "model": "deepseek-chat",
            "thinking": { "type": "enabled" },
            "messages": [
                { "role": "assistant", "content": "hi" },
                { "role": "assistant", "content": "step2", "reasoning_content": "thought" }
            ]
        });
        inject_thinking(&mut body);
        backfill_reasoning_content(&mut body);
        assert_eq!(body["messages"][0]["reasoning_content"], "");
        assert_eq!(body["messages"][0]["reasoning"], " ");
        assert_eq!(body["messages"][1]["reasoning"], "thought");
    }

    #[test]
    fn backfill_reasoning_content_preserves_non_string_reasoning() {
        let mut body = json!({
            "model": "kimi-k3.2-flash",
            "messages": [
                { "role": "assistant", "content": "ok", "reasoning": {}, "reasoning_content": "rc" },
                { "role": "assistant", "content": "num", "reasoning": 123 },
                { "role": "assistant", "content": "step2", "reasoning_content": "thought" }
            ]
        });
        backfill_reasoning_content(&mut body);
        assert_eq!(body["messages"][0]["reasoning"], json!({}));
        assert_eq!(body["messages"][0]["reasoning_content"], "rc");
        assert_eq!(body["messages"][1]["reasoning"], 123);
        assert!(body["messages"][1].get("reasoning_content").is_none());
        assert_eq!(body["messages"][2]["reasoning"], "thought");
    }
}

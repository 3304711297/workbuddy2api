//! Model registries, alias maps, fallback targets, and passthrough body keys.

/// Pre-marked overseas GPT models matching `GPT_FALLBACK_MAP` and `billing.rs::GPT_PREMARKED`.
pub const GPT_PREMARKED: &[&str] = &[
    "gpt-6-astra",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-5.5",
    "gpt-5.4",
    "gpt-5.3-codex",
];

/// Fallback target mapping when an account is unauthorized (`11102`) for an overseas GPT model.
pub const GPT_FALLBACK_MAP: &[(&str, &str)] = &[
    ("gpt-6-astra", "deepseek-v4-pro"),
    ("gpt-5.6-sol", "deepseek-v4-pro"),
    ("gpt-5.6-terra", "glm-5.3"),
    ("gpt-5.6-luna", "fast-model"),
    ("gpt-5.5", "deepseek-v4-pro"),
    ("gpt-5.4", "deepseek-v4-pro"),
    ("gpt-5.3-codex", "deepseek-v4-pro"),
];

/// Client-facing model aliases mapped to canonical upstream model IDs (16 entries).
pub const MODEL_MAP: &[(&str, &str)] = &[
    ("hy4", "hy4-preview"),
    ("hy4-preview", "hy4-preview"),
    ("hy4-preview-agent", "hy4-preview"),
    ("hunyuan-4", "hy4-preview"),
    ("hy3", "hy3-x"),
    ("hy3-preview", "hy3-x"),
    ("hy3-preview-agent", "hy3-x"),
    ("kimi-k3", "kimi-k3-1"),
    ("minimax-m3", "minimax-m3"),
    ("gpt-4o", "gpt-5.6-luna"),
    ("gpt-4o-mini", "fast-model"),
    ("gpt-4", "deepseek-v4-pro"),
    ("gpt-4-turbo", "deepseek-v4-pro"),
    ("chatgpt-4o-latest", "gpt-5.6-sol"),
    ("o1", "deepseek-v4-pro"),
    ("o3-mini", "deepseek-v4-pro"),
];

/// Static fallback model catalog (38 models).
pub const DEFAULT_MODELS: &[&str] = &[
    "auto",
    "gpt-6-astra",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-5.5",
    "gpt-5.4",
    "gpt-5.3-codex",
    "gemini-3.5-flash",
    "hy4-preview",
    "hy4-preview-x",
    "hy3",
    "hy3-x",
    "glm-5.3",
    "glm-5.3-flash",
    "glm-5.2",
    "glm-5.1",
    "glm-5.0",
    "glm-5v-turbo",
    "glm-4.7",
    "glm-4.6",
    "glm-4.6v",
    "minimax-m3",
    "minimax-m2.5",
    "kimi-k3-1",
    "kimi-k3",
    "kimi-k2.7",
    "kimi-k2.6",
    "kimi-k2.5",
    "kimi-k2-thinking",
    "deepseek-v4.1-flash",
    "deepseek-v4-pro",
    "deepseek-v4-flash",
    "deepseek-v3-2-volc",
    "hunyuan-2.0-thinking",
    "hunyuan-chat",
    "fast-model",
    "default",
];

/// Whitelisted top-level request keys forwarded to the upstream chat endpoint (22 entries).
pub const PASSTHROUGH_BODY_KEYS: &[&str] = &[
    "model",
    "messages",
    "tools",
    "tool_choice",
    "temperature",
    "max_tokens",
    "top_p",
    "stream",
    "stream_options",
    "stop",
    "presence_penalty",
    "frequency_penalty",
    "n",
    "response_format",
    "seed",
    "user",
    "reasoning_effort",
    "verbosity",
    "reasoning_summary",
    "chat_template_kwargs",
    "service_tier",
    "thinking",
];

/// Normalize empty/whitespace/missing model names to `"auto"`, preserving non-empty strings verbatim.
pub fn normalize_model_name(name: Option<&str>) -> String {
    match name {
        Some(s) if !s.trim().is_empty() => s.to_owned(),
        _ => "auto".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_python_registry_counts_and_keys() {
        assert_eq!(GPT_PREMARKED.len(), 7);
        assert_eq!(GPT_FALLBACK_MAP.len(), 7);
        for (i, key) in GPT_PREMARKED.iter().enumerate() {
            assert_eq!(*key, GPT_FALLBACK_MAP[i].0);
        }
        assert_eq!(MODEL_MAP.len(), 16);
        assert_eq!(DEFAULT_MODELS.len(), 38);
        assert_eq!(PASSTHROUGH_BODY_KEYS.len(), 22);
        assert!(PASSTHROUGH_BODY_KEYS.contains(&"thinking"));
    }

    #[test]
    fn normalize_model_name_handles_empty_whitespace_and_verbatim_nonempty() {
        assert_eq!(normalize_model_name(None), "auto");
        assert_eq!(normalize_model_name(Some("")), "auto");
        assert_eq!(normalize_model_name(Some("   \t\n")), "auto");
        assert_eq!(normalize_model_name(Some("glm-5.3")), "glm-5.3");
        assert_eq!(normalize_model_name(Some(" glm-5.3 ")), " glm-5.3 ");
    }
}

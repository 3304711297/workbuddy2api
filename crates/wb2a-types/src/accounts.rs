//! Account state structures (`accounts.json`) and CN/Global upstream routing rules.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Domestic upstream base URL.
pub const UPSTREAM_BASE_CN: &str = "https://copilot.tencent.com";
/// International upstream base URL.
pub const UPSTREAM_BASE_INTL: &str = "https://www.workbuddy.ai";

/// Multi-account storage persisted in `%LOCALAPPDATA%/workbuddy2api/accounts.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct AccountsState {
    #[serde(default)]
    pub active_uid: String,
    #[serde(default)]
    pub accounts: HashMap<String, serde_json::Value>,
}

/// Return `true` when `domain` belongs to the international `workbuddy.ai` or `codebuddy.ai` family.
pub fn is_intl_domain(domain: &str) -> bool {
    let host = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let host = host.split(':').next().unwrap_or("");
    ["workbuddy.ai", "codebuddy.ai"].iter().any(|base| {
        host == *base
            || host
                .strip_suffix(base)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

/// Choose upstream base URL from account `auth` metadata (`realm` takes precedence over `domain`).
pub fn upstream_base_for(auth: &serde_json::Value) -> &'static str {
    let realm = auth
        .get("realm")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !realm.is_empty() {
        return if realm == "global" {
            UPSTREAM_BASE_INTL
        } else {
            UPSTREAM_BASE_CN
        };
    }
    match auth.get("domain").and_then(|v| v.as_str()) {
        Some(d) if is_intl_domain(d) => UPSTREAM_BASE_INTL,
        _ => UPSTREAM_BASE_CN,
    }
}

/// Return `true` when an account session is marked disabled (`disabled === true`).
pub fn is_session_disabled(session: &serde_json::Value) -> bool {
    session.get("disabled").and_then(|v| v.as_bool()) == Some(true)
}

/// Return `true` when an account session carries a non-blank `auth.invalidReason`.
pub fn has_invalid_reason(session: &serde_json::Value) -> bool {
    session
        .get("auth")
        .and_then(|a| a.get("invalidReason"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
}

/// Shared base eligibility check for model catalog probing across kernel and desktop:
/// rejects disabled accounts and accounts stamped with a non-blank `auth.invalidReason`.
pub fn is_account_session_eligible(session: &serde_json::Value) -> bool {
    !is_session_disabled(session) && !has_invalid_reason(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_session_eligibility_rejects_disabled_and_non_blank_invalid_reason() {
        assert!(is_account_session_eligible(&serde_json::json!({
            "auth": {"accessToken": "tok"}
        })));
        assert!(is_account_session_eligible(&serde_json::json!({
            "disabled": false,
            "auth": {"accessToken": "tok", "invalidReason": "   "}
        })));
        assert!(is_account_session_eligible(&serde_json::json!({
            "disabled": "true",
            "auth": {"accessToken": "tok"}
        })));
        assert!(!is_account_session_eligible(&serde_json::json!({
            "disabled": true,
            "auth": {"accessToken": "tok"}
        })));
        assert!(!is_account_session_eligible(&serde_json::json!({
            "auth": {"accessToken": "tok", "invalidReason": "revoked"}
        })));
        assert!(!is_account_session_eligible(&serde_json::json!({
            "auth": {"accessToken": "tok", "invalidReason": "  token expired  "}
        })));
    }

    #[test]
    fn upstream_base_follows_realm_then_domain_and_defaults_cn() {
        assert_eq!(
            upstream_base_for(&serde_json::json!({"realm": "global"})),
            UPSTREAM_BASE_INTL
        );
        assert_eq!(
            upstream_base_for(&serde_json::json!({"realm": "cn", "domain": "www.workbuddy.ai"})),
            UPSTREAM_BASE_CN
        );
        assert_eq!(
            upstream_base_for(&serde_json::json!({"domain": "www.workbuddy.ai"})),
            UPSTREAM_BASE_INTL
        );
        assert_eq!(
            upstream_base_for(&serde_json::json!({"domain": "sub.codebuddy.ai:443"})),
            UPSTREAM_BASE_INTL
        );
        assert_eq!(
            upstream_base_for(&serde_json::json!({"domain": "www.codebuddy.cn"})),
            UPSTREAM_BASE_CN
        );
        assert_eq!(upstream_base_for(&serde_json::json!({})), UPSTREAM_BASE_CN);
    }
}

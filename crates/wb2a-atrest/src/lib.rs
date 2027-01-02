//! AES-256-GCM at-rest decryption for WorkBuddy `$wbEncrypted` credential envelopes.

#![forbid(unsafe_code)]

pub mod envelope;
pub mod key_resolver;

use serde_json::Value;
use thiserror::Error;

pub use envelope::{
    aad, decrypt_field, derive_key_id, gcm_open, is_envelope, open_envelope, parse_envelope,
    seal_frame, Framing, ENVELOPE_KEY, SCHEME, SUITE,
};
pub use key_resolver::{
    desktop_candidates, desktop_candidates_from_env, find_desktop_exe, forget_key, key_from_env,
    key_from_secret_text, resolve_key, ENV_DRIVES, ENV_EXE, ENV_KEY,
};

/// Compute a SHA-256 digest without requiring downstream crates to re-declare `sha2`.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(data);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// First 8 bytes of SHA-256 encoded as 16 lowercase hex chars (for non-reversible fingerprints).
pub fn sha256_hex8(data: &[u8]) -> String {
    let digest = sha256_bytes(data);
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

/// Actionable error raised when decrypting at-rest credentials fails.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AtRestError {
    #[error("{0}")]
    Message(String),
}

const TOKEN_FIELDS: &[&str] = &["accessToken", "refreshToken", "token"];
const SOFT_FIELDS: &[&str] = &["nickname", "phoneNumber"];

fn has_encrypted_field(obj: &Value, fields: &[&str]) -> bool {
    let Some(map) = obj.as_object() else {
        return false;
    };
    fields
        .iter()
        .any(|f| map.get(*f).is_some_and(is_envelope))
}

fn decrypt_holder_fields(
    obj: &mut Value,
    fields: &[&str],
    key: &[u8; 32],
    fail_closed: bool,
) -> Result<(), AtRestError> {
    let Some(map) = obj.as_object_mut() else {
        return Ok(());
    };
    for &field in fields {
        let Some(val) = map.get(field) else {
            continue;
        };
        if !is_envelope(val) {
            continue;
        }
        match decrypt_field(key, val, Framing::Field) {
            Ok(plain) => {
                map.insert(field.to_string(), plain);
            }
            Err(err) if fail_closed => return Err(err),
            Err(_) => {
                map.insert(field.to_string(), Value::String(String::new()));
            }
        }
    }
    Ok(())
}

fn clear_soft_envelopes(obj: &mut Value) {
    let Some(map) = obj.as_object_mut() else {
        return;
    };
    for &field in SOFT_FIELDS {
        if map.get(field).is_some_and(is_envelope) {
            map.insert(field.to_string(), Value::String(String::new()));
        }
    }
}

/// Decrypt `$wbEncrypted` secret fields inside a session JSON object in place.
///
/// - Token fields (`auth`/`top-level`: `accessToken`, `refreshToken`, `token`) fail closed (`Err`).
/// - Soft fields (`account`/`user`: `nickname`, `phoneNumber`) degrade to `""`.
/// - Plaintext sessions return `Ok(())` without resolving any key.
pub fn decrypt_session_secrets(
    session: &mut Value,
    key_override: Option<&[u8; 32]>,
) -> Result<(), AtRestError> {
    if !session.is_object() {
        return Ok(());
    }

    let has_tokens = session
        .get("auth")
        .is_some_and(|a| has_encrypted_field(a, TOKEN_FIELDS))
        || has_encrypted_field(session, TOKEN_FIELDS);
    let has_soft = session
        .get("account")
        .is_some_and(|a| has_encrypted_field(a, SOFT_FIELDS))
        || session
            .get("user")
            .is_some_and(|u| has_encrypted_field(u, SOFT_FIELDS));

    if !has_tokens && !has_soft {
        return Ok(());
    }

    let key = match key_override {
        Some(k) => *k,
        None => match resolve_key(false) {
            Ok(k) => k,
            Err(err) => {
                if has_tokens {
                    return Err(err);
                }
                if let Some(acc) = session.get_mut("account") {
                    clear_soft_envelopes(acc);
                }
                if let Some(usr) = session.get_mut("user") {
                    clear_soft_envelopes(usr);
                }
                return Ok(());
            }
        },
    };

    if has_tokens {
        if let Some(auth) = session.get_mut("auth") {
            decrypt_holder_fields(auth, TOKEN_FIELDS, &key, true)?;
        }
        decrypt_holder_fields(session, TOKEN_FIELDS, &key, true)?;
    }

    if has_soft {
        if let Some(acc) = session.get_mut("account") {
            let _ = decrypt_holder_fields(acc, SOFT_FIELDS, &key, false);
        }
        if let Some(usr) = session.get_mut("user") {
            let _ = decrypt_holder_fields(usr, SOFT_FIELDS, &key, false);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use sha2::{Digest, Sha256};

    fn test_secret_b64() -> String {
        let raw: Vec<u8> = (0..32u8).collect();
        base64::engine::general_purpose::STANDARD.encode(raw)
    }

    fn test_key() -> [u8; 32] {
        let secret = test_secret_b64();
        let digest = Sha256::digest(secret.as_bytes());
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    #[test]
    fn decrypt_session_secrets_leaves_plaintext_untouched_without_key() {
        let mut sess = serde_json::json!({
            "auth": { "accessToken": "plain-1", "refreshToken": "plain-2" },
            "account": { "nickname": "nick" }
        });
        decrypt_session_secrets(&mut sess, None).unwrap();
        assert_eq!(sess["auth"]["accessToken"], "plain-1");
        assert_eq!(sess["account"]["nickname"], "nick");
    }

    #[test]
    fn decrypt_session_secrets_opens_tokens_and_utf8_nickname() {
        let key = test_key();
        let mut sess = serde_json::json!({
            "auth": {
                "accessToken": seal_frame(&key, b"access-plain", Framing::Field).unwrap(),
                "refreshToken": seal_frame(&key, b"refresh-plain", Framing::Field).unwrap(),
                "expiresAt": 1796355013900_i64
            },
            "account": {
                "uid": "u-1",
                "nickname": seal_frame(&key, "晚街".as_bytes(), Framing::Field).unwrap()
            }
        });
        decrypt_session_secrets(&mut sess, Some(&key)).unwrap();
        assert_eq!(sess["auth"]["accessToken"], "access-plain");
        assert_eq!(sess["auth"]["refreshToken"], "refresh-plain");
        assert_eq!(sess["account"]["nickname"], "晚街");
        assert_eq!(sess["auth"]["expiresAt"], 1796355013900_i64);
    }

    #[test]
    fn decrypt_session_secrets_degrades_soft_field_on_key_error_but_fails_on_token() {
        let key = test_key();
        let bad_key = [0xAAu8; 32];

        let mut soft_only = serde_json::json!({
            "auth": {},
            "account": {
                "uid": "u-1",
                "nickname": seal_frame(&key, b"secret-nick", Framing::Field).unwrap()
            }
        });
        decrypt_session_secrets(&mut soft_only, Some(&bad_key)).unwrap();
        assert_eq!(soft_only["account"]["nickname"], "");

        let mut with_token = serde_json::json!({
            "auth": {
                "accessToken": seal_frame(&key, b"tok", Framing::Field).unwrap()
            },
            "account": {}
        });
        assert!(decrypt_session_secrets(&mut with_token, Some(&bad_key)).is_err());
    }
}

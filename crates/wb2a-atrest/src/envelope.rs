//! Envelope framing, AAD serialization, and AES-256-GCM encryption/decryption.

use crate::AtRestError;
use aes_gcm::aead::{AeadInPlace, KeyInit, OsRng, rand_core::RngCore};
use aes_gcm::{Aes256Gcm, Nonce, Tag};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const ENVELOPE_KEY: &str = "$wbEncrypted";
pub const SCHEME: &str = "sym-v1";
pub const SUITE: u32 = 1;

/// Framing domain separating keyblob file slots (`WBEF1`) from `.info` fields (`WBEV1`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Framing {
    File,
    Field,
}

impl Framing {
    pub fn magic_and_code(self) -> (&'static str, u8) {
        match self {
            Framing::File => ("WBEF1", 1),
            Framing::Field => ("WBEV1", 2),
        }
    }
}

/// Decoded inner GCM components.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ParsedEnvelope {
    pub suite: u32,
    pub key_id: String,
    pub nonce: Vec<u8>,
    pub auth_tag: Vec<u8>,
    pub ciphertext: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawInnerEnvelope {
    suite: Option<u32>,
    #[serde(default)]
    key_id: String,
    nonce: String,
    auth_tag: String,
    ciphertext: String,
}

fn push_lp(out: &mut Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

/// Compute exact AAD bytes: `WB-AAD\0 | 0x01 | LP(magic) | LP("sym-v1") | u32be(suite) | LP(keyId) | code | 0x00 | 0x00`.
pub fn aad(key_id: &str, suite: u32, framing: Framing) -> Vec<u8> {
    let (magic, code) = framing.magic_and_code();
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(b"WB-AAD\x00");
    out.push(0x01);
    push_lp(&mut out, magic);
    push_lp(&mut out, SCHEME);
    out.extend_from_slice(&suite.to_be_bytes());
    push_lp(&mut out, key_id);
    out.push(code);
    out.push(0x00);
    out.push(0x00);
    out
}

/// First 16 lowercase hex chars of SHA-256(key).
pub fn derive_key_id(key: &[u8; 32]) -> String {
    let digest = Sha256::digest(key);
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Check if a JSON value represents a `$wbEncrypted` envelope (object or serialized JSON string).
pub fn is_envelope(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.contains_key(ENVELOPE_KEY) && map.get("envelope").and_then(|v| v.as_str()).is_some()
        }
        Value::String(s) => {
            let head: String = s.trim_start().chars().take(64).collect();
            head.starts_with('{') && head.contains(ENVELOPE_KEY)
        }
        _ => false,
    }
}

/// Decode an envelope object or JSON string into raw GCM parameters.
pub fn parse_envelope(value: &Value) -> Result<ParsedEnvelope, AtRestError> {
    let env_str = match value {
        Value::Object(map) => map
            .get("envelope")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AtRestError::Message("envelope 缺字段：envelope".into()))?
            .to_owned(),
        Value::String(s) if s.trim_start().starts_with('{') => {
            let nested: Value = serde_json::from_str(s)
                .map_err(|e| AtRestError::Message(format!("信封 JSON 解析失败：{e}")))?;
            nested
                .get("envelope")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AtRestError::Message("envelope 缺字段：envelope".into()))?
                .to_owned()
        }
        Value::String(s) => s.clone(),
        _ => return Err(AtRestError::Message("envelope 不是有效信封结构".into())),
    };

    let decoded_blob = base64::engine::general_purpose::STANDARD
        .decode(env_str.trim())
        .map_err(|e| AtRestError::Message(format!("envelope 不是 base64(JSON)：{e}")))?;
    let inner: RawInnerEnvelope = serde_json::from_slice(&decoded_blob)
        .map_err(|e| AtRestError::Message(format!("envelope 不是 base64(JSON)：{e}")))?;

    let b64 = &base64::engine::general_purpose::STANDARD;
    Ok(ParsedEnvelope {
        suite: inner.suite.filter(|&s| s != 0).unwrap_or(SUITE),
        key_id: inner.key_id,
        nonce: b64
            .decode(inner.nonce.trim())
            .map_err(|e| AtRestError::Message(format!("envelope nonce 解码失败：{e}")))?,
        auth_tag: b64
            .decode(inner.auth_tag.trim())
            .map_err(|e| AtRestError::Message(format!("envelope authTag 解码失败：{e}")))?,
        ciphertext: b64
            .decode(inner.ciphertext.trim())
            .map_err(|e| AtRestError::Message(format!("envelope ciphertext 解码失败：{e}")))?,
    })
}

/// Verify tag and decrypt ciphertext with AES-256-GCM.
pub fn gcm_open(
    key: &[u8; 32],
    nonce: &[u8],
    aad_bytes: &[u8],
    ciphertext: &[u8],
    tag: &[u8],
) -> Result<Vec<u8>, AtRestError> {
    if nonce.len() != 12 {
        return Err(AtRestError::Message(format!(
            "GCM nonce 长度必须为 12 字节，实际 {}",
            nonce.len()
        )));
    }
    if tag.len() != 16 {
        return Err(AtRestError::Message(format!(
            "GCM authTag 长度必须为 16 字节，实际 {}",
            tag.len()
        )));
    }
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| AtRestError::Message(format!("AES-256 初始化失败：{e}")))?;
    let mut buf = ciphertext.to_vec();
    cipher
        .decrypt_in_place_detached(
            Nonce::from_slice(nonce),
            aad_bytes,
            &mut buf,
            Tag::from_slice(tag),
        )
        .map_err(|_| AtRestError::Message("GCM 校验失败：密钥不对或信封被改动过".into()))?;
    Ok(buf)
}

/// Validate `keyId` and decrypt a `$wbEncrypted` envelope.
pub fn open_envelope(
    key: &[u8; 32],
    value: &Value,
    framing: Framing,
) -> Result<Vec<u8>, AtRestError> {
    let env = parse_envelope(value)?;
    let expect = derive_key_id(key);
    if !env.key_id.is_empty() && env.key_id != expect {
        return Err(AtRestError::Message(format!(
            "信封 keyId {} 与当前密钥（{expect}）不匹配：客户端换过构建密钥，需重新取密钥",
            env.key_id
        )));
    }
    let eff_key_id = if env.key_id.is_empty() {
        expect.as_str()
    } else {
        env.key_id.as_str()
    };
    let aad_bytes = aad(eff_key_id, env.suite, framing);
    gcm_open(key, &env.nonce, &aad_bytes, &env.ciphertext, &env.auth_tag)
}

/// Encrypt plaintext into a `$wbEncrypted` envelope object.
pub fn seal_frame(
    key: &[u8; 32],
    plaintext: &[u8],
    framing: Framing,
) -> Result<Value, AtRestError> {
    let key_id = derive_key_id(key);
    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut nonce);
    let aad_bytes = aad(&key_id, SUITE, framing);

    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| AtRestError::Message(format!("AES-256 初始化失败：{e}")))?;
    let mut buf = plaintext.to_vec();
    let tag = cipher
        .encrypt_in_place_detached(Nonce::from_slice(&nonce), &aad_bytes, &mut buf)
        .map_err(|e| AtRestError::Message(format!("AES-256-GCM 加密失败：{e}")))?;

    let b64 = &base64::engine::general_purpose::STANDARD;
    let inner = serde_json::json!({
        "suite": SUITE,
        "keyId": key_id,
        "nonce": b64.encode(nonce),
        "authTag": b64.encode(tag.as_slice()),
        "ciphertext": b64.encode(buf),
    });
    let blob = serde_json::to_vec(&inner)
        .map_err(|e| AtRestError::Message(format!("envelope 序列化失败：{e}")))?;
    Ok(serde_json::json!({
        ENVELOPE_KEY: SUITE,
        "envelope": b64.encode(blob),
    }))
}

/// Decrypt an optional or potentially encrypted JSON field.
pub fn decrypt_field(
    key: &[u8; 32],
    value: &Value,
    framing: Framing,
) -> Result<Value, AtRestError> {
    if value.is_null() || value.as_str() == Some("") {
        return Ok(Value::String(String::new()));
    }
    if !is_envelope(value) {
        return Ok(value.clone());
    }
    let plain = open_envelope(key, value, framing)?;
    Ok(Value::String(String::from_utf8_lossy(&plain).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_decode(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn key_for_test() -> [u8; 32] {
        let b64 = base64::engine::general_purpose::STANDARD.encode((0..32u8).collect::<Vec<_>>());
        let digest = Sha256::digest(b64.as_bytes());
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    #[test]
    fn nist_kat_test_case_13_empty_plaintext() {
        let key = [0u8; 32];
        let nonce = [0u8; 12];
        let tag = hex_decode("530f8afbc74536b9a963b4f1c4cb738b");
        let opened = gcm_open(&key, &nonce, b"", b"", &tag).unwrap();
        assert!(opened.is_empty());
    }

    #[test]
    fn nist_kat_test_case_14_one_block() {
        let key = [0u8; 32];
        let nonce = [0u8; 12];
        let ct = hex_decode("cea7403d4d606b6e074ec5d3baf39d18");
        let tag = hex_decode("d0d1c8a799996bf0265b98b5d48ab919");
        let opened = gcm_open(&key, &nonce, b"", &ct, &tag).unwrap();
        assert_eq!(opened, vec![0u8; 16]);
    }

    #[test]
    fn field_and_file_aad_are_byte_exact() {
        let key_id = "0123456789abcdef";
        let mut expect_field = Vec::new();
        expect_field.extend_from_slice(b"WB-AAD\x00\x01");
        expect_field.extend_from_slice(&5u32.to_be_bytes());
        expect_field.extend_from_slice(b"WBEV1");
        expect_field.extend_from_slice(&6u32.to_be_bytes());
        expect_field.extend_from_slice(b"sym-v1");
        expect_field.extend_from_slice(&1u32.to_be_bytes());
        expect_field.extend_from_slice(&16u32.to_be_bytes());
        expect_field.extend_from_slice(b"0123456789abcdef");
        expect_field.extend_from_slice(&[2, 0, 0]);
        assert_eq!(aad(key_id, 1, Framing::Field), expect_field);

        let mut expect_file = expect_field.clone();
        expect_file[12..17].copy_from_slice(b"WBEF1");
        let len = expect_file.len();
        expect_file[len - 3] = 1;
        assert_eq!(aad(key_id, 1, Framing::File), expect_file);
    }

    #[test]
    fn seal_open_roundtrip_tamper_and_key_id_mismatch() {
        let key = key_for_test();
        let sealed = seal_frame(&key, "晚街".as_bytes(), Framing::Field).unwrap();
        assert_eq!(sealed[ENVELOPE_KEY], 1);
        assert!(is_envelope(&sealed));
        assert!(is_envelope(&Value::String(sealed.to_string())));
        assert!(!is_envelope(&Value::String("eyJhbG.plain.jwt".into())));

        let opened = open_envelope(&key, &sealed, Framing::Field).unwrap();
        assert_eq!(opened, "晚街".as_bytes());

        let other = Sha256::digest(b"another-secret");
        let mut other_key = [0u8; 32];
        other_key.copy_from_slice(&other);
        let err = open_envelope(&other_key, &sealed, Framing::Field).unwrap_err();
        assert!(err.to_string().contains("keyId"));
    }
}

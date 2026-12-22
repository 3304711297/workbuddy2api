use serde_json::{json, Map, Value};

const SCHEMA_NUMERIC_KEYS: &[&str] = &[
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "minProperties",
    "maxProperties",
];
const SCHEMA_BOOLEAN_KEYS: &[&str] = &["uniqueItems", "deprecated", "readOnly", "writeOnly"];
const SCHEMA_STRING_KEYS: &[&str] = &["description", "title", "format"];

fn parse_hex4(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 4 || !bytes[..4].iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let s = std::str::from_utf8(&bytes[..4]).ok()?;
    u32::from_str_radix(s, 16).ok()
}

/// Detect ECMA-262 / PCRE constructs rejected by Go RE2 (lookarounds, backrefs, atomic/conditional groups).
fn has_re2_unsupported_pattern(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut i = 0usize;
    let mut in_class = false;
    let mut class_start = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            let Some(&nxt) = bytes.get(i + 1) else {
                return false;
            };
            if nxt == b'Q' {
                let Some(rel) = pattern[i + 2..].find("\\E") else {
                    return false;
                };
                i += 2 + rel + 2;
                continue;
            }
            if !in_class
                && (matches!(nxt, b'1'..=b'9' | b'G' | b'Z' | b'R' | b'h' | b'K')
                    || (nxt == b'k' && bytes.get(i + 2) == Some(&b'<')))
            {
                return true;
            }
            if in_class {
                class_start = false;
            }
            i += 2;
            continue;
        }
        if in_class {
            if b == b']' && !class_start {
                in_class = false;
            }
            class_start = false;
            i += 1;
            continue;
        }
        if b == b'[' {
            in_class = true;
            class_start = true;
            i += 1;
            if bytes.get(i) == Some(&b'^') {
                i += 1;
            }
            continue;
        }
        if b == b'(' && bytes.get(i + 1) == Some(&b'?') {
            match bytes.get(i + 2) {
                Some(b'=' | b'!' | b'>' | b'(' | b'#' | b'x') => return true,
                Some(b'P') if bytes.get(i + 3) == Some(&b'=') => return true,
                Some(b'<') if matches!(bytes.get(i + 3), Some(b'=' | b'!')) => return true,
                _ => {}
            }
        }
        i += 1;
    }
    false
}

/// Convert JSON Schema `\uXXXX` / surrogate-pair escapes into Go RE2 `\x{...}` syntax,
/// preserving `\\` and `\Q...\E` literals, and return `None` when RE2 rejects the pattern.
fn normalize_schema_pattern(pattern: &str) -> Option<String> {
    let bytes = pattern.as_bytes();
    let mut out = String::with_capacity(pattern.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if let Some(&nxt) = bytes.get(i + 1) {
                if nxt == b'\\' {
                    out.push_str("\\\\");
                    i += 2;
                    continue;
                }
                if nxt == b'Q' {
                    if let Some(rel) = pattern[i + 2..].find("\\E") {
                        out.push_str(&pattern[i..i + 2 + rel + 2]);
                        i += 2 + rel + 2;
                        continue;
                    }
                    out.push_str(&pattern[i..]);
                    break;
                }
                if nxt == b'u' {
                    if let Some(hi) = bytes.get(i + 2..i + 6).and_then(parse_hex4) {
                        if (0xD800..=0xDBFF).contains(&hi)
                            && bytes.get(i + 6..i + 8) == Some(b"\\u")
                        {
                            if let Some(lo) = bytes.get(i + 8..i + 12).and_then(parse_hex4) {
                                if (0xDC00..=0xDFFF).contains(&lo) {
                                    let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                                    out.push_str(&format!("\\x{{{cp:X}}}"));
                                    i += 12;
                                    continue;
                                }
                            }
                        }
                        out.push_str("\\x{");
                        out.push_str(&pattern[i + 2..i + 6]);
                        out.push('}');
                        i += 6;
                        continue;
                    }
                }
            }
        }
        let ch = pattern[i..].chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }
    if has_re2_unsupported_pattern(&out) {
        None
    } else {
        Some(out)
    }
}

fn coerce_schema_number(value: &Value) -> Option<Value> {
    if value.is_boolean() || value.is_null() {
        return None;
    }
    if let Some(n) = value.as_number() {
        return Some(Value::Number(n.clone()));
    }
    if let Some(s) = value.as_str() {
        let trimmed = s.trim();
        if let Ok(i) = trimmed.parse::<i64>() {
            return Some(json!(i));
        }
        if let Ok(f) = trimmed.parse::<f64>() {
            if f.is_finite() {
                if f.fract() == 0.0 && f >= (i64::MIN as f64) && f <= (i64::MAX as f64) {
                    return Some(json!(f as i64));
                }
                return serde_json::Number::from_f64(f).map(Value::Number);
            }
        }
    }
    None
}

fn coerce_schema_bool(value: &Value) -> Option<bool> {
    if let Some(b) = value.as_bool() {
        return Some(b);
    }
    if let Some(s) = value.as_str() {
        match s.trim().to_ascii_lowercase().as_str() {
            "true" => return Some(true),
            "false" => return Some(false),
            _ => {}
        }
    }
    None
}

fn value_display_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Recursively normalize JSON Schema keyword types immutably without mutating input.
pub fn harden_schema_keywords(schema: &Value) -> Value {
    let Some(map) = schema.as_object() else {
        return schema.clone();
    };
    let mut s = map.clone();

    if let Some(Value::Object(props)) = s.get("properties").cloned() {
        let new_props: Map<String, Value> = props
            .into_iter()
            .map(|(k, v)| (k, if v.is_object() { harden_schema_keywords(&v) } else { v }))
            .collect();
        s.insert("properties".into(), Value::Object(new_props));
    }

    for def_key in ["$defs", "definitions"] {
        if let Some(Value::Object(defs)) = s.get(def_key).cloned() {
            let new_defs: Map<String, Value> = defs
                .into_iter()
                .map(|(k, v)| (k, if v.is_object() { harden_schema_keywords(&v) } else { v }))
                .collect();
            s.insert(def_key.into(), Value::Object(new_defs));
        }
    }

    match s.get("items").cloned() {
        Some(Value::Object(ref obj)) => {
            s.insert("items".into(), harden_schema_keywords(&Value::Object(obj.clone())));
        }
        Some(Value::Array(arr)) => {
            let new_arr: Vec<Value> = arr
                .into_iter()
                .map(|v| if v.is_object() { harden_schema_keywords(&v) } else { v })
                .collect();
            s.insert("items".into(), Value::Array(new_arr));
        }
        _ => {}
    }

    for comb in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(arr)) = s.get(comb).cloned() {
            let new_arr: Vec<Value> = arr
                .into_iter()
                .map(|v| if v.is_object() { harden_schema_keywords(&v) } else { v })
                .collect();
            s.insert(comb.into(), Value::Array(new_arr));
        }
    }

    for key in SCHEMA_NUMERIC_KEYS {
        if let Some(val) = s.get(*key).cloned() {
            match coerce_schema_number(&val) {
                Some(num) => {
                    s.insert((*key).into(), num);
                }
                None => {
                    s.remove(*key);
                }
            }
        }
    }

    for key in SCHEMA_BOOLEAN_KEYS {
        if let Some(val) = s.get(*key).cloned() {
            match coerce_schema_bool(&val) {
                Some(flag) => {
                    s.insert((*key).into(), Value::Bool(flag));
                }
                None => {
                    s.remove(*key);
                }
            }
        }
    }

    for key in SCHEMA_STRING_KEYS {
        if let Some(val) = s.get(*key).cloned() {
            if val.is_null() {
                s.remove(*key);
            } else if !val.is_string() {
                s.insert((*key).into(), Value::String(value_display_string(&val)));
            }
        }
    }

    if let Some(val) = s.get("pattern").cloned() {
        match val.as_str().and_then(normalize_schema_pattern) {
            Some(normalized) => {
                s.insert("pattern".into(), Value::String(normalized));
            }
            None => {
                s.remove("pattern");
            }
        }
    }

    if let Some(extra) = s.get("additionalProperties").cloned() {
        if extra.is_object() {
            s.insert("additionalProperties".into(), harden_schema_keywords(&extra));
        } else if let Some(flag) = coerce_schema_bool(&extra) {
            s.insert("additionalProperties".into(), Value::Bool(flag));
        } else {
            s.remove("additionalProperties");
        }
    }

    for list_key in ["enum", "examples"] {
        if let Some(val) = s.get(list_key) {
            if !val.is_array() {
                s.remove(list_key);
            }
        }
    }

    s.retain(|_, v| !v.is_null());
    Value::Object(s)
}

/// Apply `harden_schema_keywords` across a `tools` array without mutating input.
pub fn harden_tools_schema(tools: &Value) -> Value {
    let Some(arr) = tools.as_array() else {
        return tools.clone();
    };
    let out: Vec<Value> = arr
        .iter()
        .map(|t| {
            let Some(t_obj) = t.as_object() else {
                return t.clone();
            };
            let mut t_copy = t_obj.clone();
            if let Some(fn_obj) = t_copy.get("function").and_then(Value::as_object) {
                let mut fn_copy = fn_obj.clone();
                if let Some(desc) = fn_copy.get("description").cloned() {
                    if desc.is_null() {
                        fn_copy.remove("description");
                    } else if !desc.is_string() {
                        fn_copy.insert("description".into(), Value::String(value_display_string(&desc)));
                    }
                }
                if let Some(params) = fn_copy.get("parameters").filter(|p| p.is_object()) {
                    fn_copy.insert("parameters".into(), harden_schema_keywords(params));
                }
                t_copy.insert("function".into(), Value::Object(fn_copy));
            }
            Value::Object(t_copy)
        })
        .collect();
    Value::Array(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harden_schema_keywords_coerces_types_immutably() {
        let raw = json!({
            "type": "object",
            "properties": {
                "count": { "type": "integer", "minimum": "1", "maximum": "bad", "uniqueItems": "true" }
            },
            "additionalProperties": "false",
            "enum": "not-a-list"
        });
        let hardened = harden_schema_keywords(&raw);
        assert_eq!(hardened["properties"]["count"]["minimum"], 1);
        assert!(hardened["properties"]["count"].get("maximum").is_none());
        assert_eq!(hardened["properties"]["count"]["uniqueItems"], true);
        assert_eq!(hardened["additionalProperties"], false);
        assert!(hardened.get("enum").is_none());
        assert_eq!(raw["properties"]["count"]["minimum"], "1");
    }

    #[test]
    fn harden_schema_keywords_normalizes_and_filters_re2_incompatible_patterns() {
        let raw = json!({
            "type": "object",
            "properties": {
                "nul": { "type": "string", "pattern": "^[^\\u0000]*$", "default": "\\u00E9" },
                "escaped": { "type": "string", "pattern": "\\\\u0041\\u0042" },
                "quoted": { "type": "string", "pattern": "\\Q\\u0041\\E\\u0042" },
                "quotedLookahead": { "type": "string", "pattern": "\\Q(?=a)\\1\\E" },
                "astral": { "type": "string", "pattern": "^\\uD83D\\uDE00$" },
                "astralLower": { "type": "string", "pattern": "^\\ud83d\\ude00$" },
                "loneSurrogate": { "type": "string", "pattern": "^\\uD83D$" },
                "inClass": { "type": "string", "pattern": "^[(?!\\1]+$" },
                "bracketFirst": { "type": "string", "pattern": "[^](?!]+" },
                "bracketFirstPlain": { "type": "string", "pattern": "[](?!]+" },
                "namedGroup": { "type": "string", "pattern": "(?P<id>[a-z]+)" },
                "lookahead": { "type": "string", "pattern": "^/(?!/)(?:[^\\u0000-\\u0020\\u007f\\\\#%]|%[0-9a-fA-F]{2})*(?![\\s\\S])" },
                "posLookahead": { "type": "string", "pattern": "(?=a)a" },
                "posLookbehind": { "type": "string", "pattern": "(?<=a)b" },
                "negLookbehind": { "type": "string", "pattern": "(?<!a)b" },
                "atomic": { "type": "string", "pattern": "(?>ab)c" },
                "conditional": { "type": "string", "pattern": "(?(1)a|b)" },
                "backref": { "type": "string", "pattern": "(\\w+)\\s+\\1" },
                "namedBackref": { "type": "string", "pattern": "(?<x>a)\\k<x>" },
                "classEscapedThenLookahead": { "type": "string", "pattern": "[\\a](?=b)" },
                "pcreComment": { "type": "string", "pattern": "(?#comment)abc" },
                "inlineFlagX": { "type": "string", "pattern": "(?x)a b" },
                "pyNamedBackref": { "type": "string", "pattern": "(?P<id>a)(?P=id)" },
                "anchorG": { "type": "string", "pattern": "\\Ga" },
                "anchorZ": { "type": "string", "pattern": "a\\Z" },
                "lineBreakR": { "type": "string", "pattern": "a\\Rb" },
                "horizWs": { "type": "string", "pattern": "a\\hb" },
                "resetMatchK": { "type": "string", "pattern": "a\\Kb" },
                "escapesInClass": { "type": "string", "pattern": "[\\G\\Z\\R\\h\\K]+$" },
                "badNum": { "type": "string", "pattern": 123 },
                "badNull": { "type": "string", "pattern": null }
            }
        });
        let props = harden_schema_keywords(&raw)["properties"].clone();
        assert_eq!(props["nul"]["pattern"], "^[^\\x{0000}]*$");
        assert_eq!(props["nul"]["default"], "\\u00E9");
        assert_eq!(props["escaped"]["pattern"], "\\\\u0041\\x{0042}");
        assert_eq!(props["quoted"]["pattern"], "\\Q\\u0041\\E\\x{0042}");
        assert_eq!(props["quotedLookahead"]["pattern"], "\\Q(?=a)\\1\\E");
        assert_eq!(props["astral"]["pattern"], "^\\x{1F600}$");
        assert_eq!(props["astralLower"]["pattern"], "^\\x{1F600}$");
        assert_eq!(props["loneSurrogate"]["pattern"], "^\\x{D83D}$");
        assert_eq!(props["inClass"]["pattern"], "^[(?!\\1]+$");
        assert_eq!(props["bracketFirst"]["pattern"], "[^](?!]+");
        assert_eq!(props["bracketFirstPlain"]["pattern"], "[](?!]+");
        assert_eq!(props["namedGroup"]["pattern"], "(?P<id>[a-z]+)");
        assert_eq!(props["escapesInClass"]["pattern"], "[\\G\\Z\\R\\h\\K]+$");
        for dropped in [
            "lookahead",
            "posLookahead",
            "posLookbehind",
            "negLookbehind",
            "atomic",
            "conditional",
            "backref",
            "namedBackref",
            "classEscapedThenLookahead",
            "pcreComment",
            "inlineFlagX",
            "pyNamedBackref",
            "anchorG",
            "anchorZ",
            "lineBreakR",
            "horizWs",
            "resetMatchK",
            "badNum",
            "badNull",
        ] {
            assert!(
                props[dropped].get("pattern").is_none(),
                "expected {dropped}.pattern to be removed, got {:?}",
                props[dropped].get("pattern")
            );
        }
        // Original input remains unmutated
        assert_eq!(raw["properties"]["astral"]["pattern"], "^\\uD83D\\uDE00$");
        assert!(raw["properties"]["lookahead"]["pattern"].is_string());
    }
}

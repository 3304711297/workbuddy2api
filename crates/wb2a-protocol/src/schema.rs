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
const SCHEMA_STRING_KEYS: &[&str] = &["description", "title", "format", "pattern"];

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
}

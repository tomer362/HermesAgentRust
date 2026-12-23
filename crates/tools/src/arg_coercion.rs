//! Schema-guided coercion of model-emitted tool arguments.
//!
//! Bounded port of upstream `tools/arg_coercion.py` at pinned commit
//! `403e21026342e4fb5856fee10926213e10b9e678`: string-typed numbers/booleans/JSON containers are
//! repaired against the tool's JSON Schema, nested JSON strings are normalized recursively with
//! local `$ref` resolution, and the original value is kept whenever a repair is not unambiguous.

use std::collections::HashSet;

use serde_json::{Number, Value};

const MAX_REF_HOPS: usize = 16;

/// Coerce `args` (an object) against a tool definition (`{"function": {"parameters": ...}}`) or
/// a bare parameters schema object.
pub fn coerce_args_against_definition(args: &Value, definition: &Value) -> Value {
    let parameters = definition
        .get("function")
        .and_then(|function| function.get("parameters"))
        .or_else(|| {
            (definition.get("type").and_then(Value::as_str) == Some("object")
                && definition.get("properties").is_some())
            .then_some(definition)
        });
    match parameters {
        Some(parameters) => coerce_args_with_schema(args, parameters),
        None => args.clone(),
    }
}

/// Coerce `args` against the given parameters schema (`{"type":"object","properties":...}`).
pub fn coerce_args_with_schema(args: &Value, parameters: &Value) -> Value {
    let Some(arguments) = args.as_object() else {
        return args.clone();
    };
    let Some(properties) = parameters.get("properties").and_then(Value::as_object) else {
        return args.clone();
    };
    let mut out = arguments.clone();
    let root = parameters;
    for (key, value) in arguments {
        let Some(property) = properties.get(key) else {
            continue;
        };
        let property = resolve_schema(property, root);
        let expected = property.get("type");
        let is_container = value.is_array();
        if expected.and_then(Value::as_str) == Some("array") && !value.is_null() && !is_container {
            if let Some(text) = value.as_str() {
                let coerced = coerce_value(text, expected.unwrap_or(&Value::Null), Some(property));
                if coerced != *value {
                    let normalized = normalize_json_strings_for_schema(&coerced, property, root);
                    out.insert(key.clone(), normalized);
                    continue;
                }
            }
            let wrapped = Value::Array(vec![value.clone()]);
            let normalized = normalize_json_strings_for_schema(&wrapped, property, root);
            out.insert(key.clone(), normalized);
            continue;
        }
        if !value.is_string() {
            if (expected.and_then(Value::as_str) == Some("array") && value.is_array())
                || (expected.and_then(Value::as_str) == Some("object") && value.is_object())
            {
                out.insert(
                    key.clone(),
                    normalize_json_strings_for_schema(value, property, root),
                );
            }
            continue;
        }
        if expected.is_none() && !schema_allows_null(Some(property)) {
            continue;
        }
        let text = value.as_str().unwrap_or_default();
        let coerced = coerce_value(text, expected.unwrap_or(&Value::Null), Some(property));
        if coerced != *value {
            let replaced = if coerced.is_array() || coerced.is_object() {
                normalize_json_strings_for_schema(&coerced, property, root)
            } else {
                coerced
            };
            out.insert(key.clone(), replaced);
        }
    }
    Value::Object(out)
}

/// True when `schema` permits JSON type `kind` through `type` or any `anyOf`/`oneOf`/`allOf`.
pub fn schema_accepts_kind(schema: &Value, kind: &str, root: Option<&Value>) -> bool {
    schema_accepts_kind_inner(schema, kind, root.unwrap_or(schema), &mut HashSet::new())
}

fn schema_accepts_kind_inner(
    schema: &Value,
    kind: &str,
    root: &Value,
    seen: &mut HashSet<usize>,
) -> bool {
    if !schema.is_object() {
        return false;
    }
    let id = schema as *const Value as usize;
    if !seen.insert(id) {
        return false;
    }
    let schema = resolve_schema(schema, root);
    match schema.get("type") {
        Some(Value::String(value)) if value == kind => return true,
        Some(Value::Array(values)) if values.iter().any(|value| value.as_str() == Some(kind)) => {
            return true;
        }
        _ => {}
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = schema.get(key).and_then(Value::as_array)
            && branches.iter().any(|branch| {
                let mut branch_seen = seen.clone();
                schema_accepts_kind_inner(branch, kind, root, &mut branch_seen)
            })
        {
            return true;
        }
    }
    false
}

/// Recursively parse JSON-encoded strings where the schema expects an array/object.
pub fn normalize_json_strings_for_schema(value: &Value, schema: &Value, root: &Value) -> Value {
    if !schema.is_object() {
        return value.clone();
    }
    let schema = resolve_schema(schema, root);
    if let Some(text) = value.as_str() {
        let trimmed = text.trim();
        let expects_array = schema_accepts_kind(schema, "array", Some(root));
        let expects_object = schema_accepts_kind(schema, "object", Some(root));
        if !((expects_array && trimmed.starts_with('['))
            || (expects_object && trimmed.starts_with('{')))
        {
            return value.clone();
        }
        let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
            return value.clone();
        };
        if !((parsed.is_array() && expects_array) || (parsed.is_object() && expects_object)) {
            return value.clone();
        }
        return normalize_json_strings_for_schema(&parsed, schema, root);
    }
    if let Some(items) = value.as_array() {
        let Some(item_schema) = schema.get("items").filter(|schema| schema.is_object()) else {
            return value.clone();
        };
        let out: Vec<Value> = items
            .iter()
            .map(|item| normalize_json_strings_for_schema(item, item_schema, root))
            .collect();
        return Value::Array(out);
    }
    if let Some(object) = value.as_object() {
        let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
            return value.clone();
        };
        let mut out = object.clone();
        for (key, property) in properties {
            if let Some(existing) = object.get(key)
                && property.is_object()
            {
                out.insert(
                    key.clone(),
                    normalize_json_strings_for_schema(existing, property, root),
                );
            }
        }
        return Value::Object(out);
    }
    value.clone()
}

/// Coerce one scalar/container string to `expected_type` (String or Array of types).
pub fn coerce_value(value: &str, expected_type: &Value, schema: Option<&Value>) -> Value {
    if schema_allows_null(schema) && value.trim().eq_ignore_ascii_case("null") {
        return Value::Null;
    }
    if let Some(types) = expected_type.as_array() {
        for kind in types {
            let coerced = coerce_value(value, kind, schema);
            if coerced != Value::String(value.to_owned()) {
                return coerced;
            }
        }
        return Value::String(value.to_owned());
    }
    let expected = expected_type.as_str().unwrap_or_default();
    match expected {
        "integer" => coerce_number(value, true),
        "number" => coerce_number(value, false),
        "boolean" => coerce_boolean(value),
        "array" => coerce_json(value, true),
        "object" => coerce_json(value, false),
        "null" if value.trim().eq_ignore_ascii_case("null") => Value::Null,
        _ => Value::String(value.to_owned()),
    }
}

pub fn coerce_number(value: &str, integer_only: bool) -> Value {
    let Ok(parsed) = value.trim().parse::<f64>() else {
        return Value::String(value.to_owned());
    };
    if !parsed.is_finite() {
        return Value::String(value.to_owned());
    }
    if parsed.fract() == 0.0 {
        if parsed >= i64::MIN as f64 && parsed <= i64::MAX as f64 {
            return Value::Number(Number::from(parsed as i64));
        }
        return Value::String(value.to_owned());
    }
    if integer_only {
        return Value::String(value.to_owned());
    }
    Number::from_f64(parsed).map_or_else(|| Value::String(value.to_owned()), Value::Number)
}

pub fn coerce_boolean(value: &str) -> Value {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => Value::String(value.to_owned()),
    }
}

fn coerce_json(value: &str, array: bool) -> Value {
    let Ok(parsed) = serde_json::from_str::<Value>(value) else {
        return Value::String(value.to_owned());
    };
    if (array && parsed.is_array()) || (!array && parsed.is_object()) {
        parsed
    } else {
        Value::String(value.to_owned())
    }
}

pub fn schema_allows_null(schema: Option<&Value>) -> bool {
    let Some(schema) = schema else {
        return false;
    };
    match schema.get("type") {
        Some(Value::String(kind)) if kind == "null" => return true,
        Some(Value::Array(kinds)) if kinds.iter().any(|kind| kind.as_str() == Some("null")) => {
            return true;
        }
        _ => {}
    }
    if schema.get("nullable").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    ["anyOf", "oneOf"].iter().any(|key| {
        schema
            .get(*key)
            .and_then(Value::as_array)
            .is_some_and(|variants| {
                variants
                    .iter()
                    .any(|variant| variant.get("type").and_then(Value::as_str) == Some("null"))
            })
    })
}

/// Resolve a local JSON-pointer `$ref` chain. Unresolved, external or cyclic refs return the
/// original node (fail-open, never network/file reads).
pub fn resolve_schema<'a>(schema: &'a Value, root: &'a Value) -> &'a Value {
    let mut current = schema;
    let mut seen = HashSet::new();
    for _ in 0..MAX_REF_HOPS {
        let Some(reference) = current.get("$ref").and_then(Value::as_str) else {
            return current;
        };
        if !seen.insert(reference.to_owned()) {
            return current;
        }
        let Some(target) = resolve_pointer(root, reference) else {
            return current;
        };
        current = target;
    }
    current
}

fn resolve_pointer<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix("#/")?;
    let mut node = root;
    for raw in pointer.split('/') {
        let decoded = percent_decode(raw)?;
        let token = unescape_pointer_token(&decoded)?;
        node = match node {
            Value::Object(map) => map.get(&token)?,
            Value::Array(items) => items.get(token.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(node)
}

fn unescape_pointer_token(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' {
            match chars.next()? {
                '0' => out.push('~'),
                '1' => out.push('/'),
                _ => return None,
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
            let value = u8::from_str_radix(hex, 16).ok()?;
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

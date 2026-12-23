//! Argument-name and schema validation in front of tool handlers.
//!
//! Bounded port of upstream `tools/arg_validation.py` and the schema checks from
//! `tools/deferral.py`: built-in tools refuse missing required arguments before the handler
//! runs and flag unknown arguments in `_warning`; third-party schemas that close the object
//! (`additionalProperties: false`) refuse unknown keys; `validate_against_schema` provides the
//! bounded JSON-Schema type/required/enum check used for deferred calls.

use serde_json::{Value, json};

use crate::arg_coercion::resolve_schema;
use crate::registry::ToolEntry;

const OPEN_ROOT_KEYWORDS: [&str; 5] = ["anyOf", "oneOf", "allOf", "$ref", "patternProperties"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValidationOutcome {
    /// Plain friendly error message; the dispatcher wraps it in `{"error": ...}`.
    pub refusal: Option<String>,
    pub unknown: Vec<String>,
    pub valid: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaFailure {
    pub path: String,
    pub constraint: String,
    pub message: String,
}

/// Extract the `parameters` object from a full provider definition or bare function schema.
pub fn parameters_from_definition(definition: &Value) -> Option<&Value> {
    definition
        .get("function")
        .and_then(|function| function.get("parameters"))
        .or_else(|| {
            (definition.get("type").and_then(Value::as_str) == Some("object")
                && definition.get("properties").is_some())
            .then_some(definition)
        })
        .filter(|parameters| parameters.is_object())
}

fn open_root(params: &Value) -> bool {
    OPEN_ROOT_KEYWORDS
        .iter()
        .any(|keyword| params.get(*keyword).is_some_and(|value| !value.is_null()))
}

fn closed_schema_refusal(
    name: &str,
    entry: Option<&ToolEntry>,
    params: &Value,
    args: &Value,
) -> Option<String> {
    if entry.is_some() {
        // Built-ins keep the warn-and-run contract (checked below); closed refusal is for MCP/plugins.
        return None;
    }
    // Third-party tools only: a closed schema is the server's own promise about its keys.
    if params.get("additionalProperties").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    let properties = params
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let arguments = args.as_object()?;
    let unknown: Vec<&String> = arguments
        .keys()
        .filter(|key| !properties.contains_key(*key))
        .collect();
    if unknown.is_empty() {
        return None;
    }
    let names = unknown
        .iter()
        .map(|name| name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let valid = if properties.is_empty() {
        "none".to_owned()
    } else {
        properties.keys().cloned().collect::<Vec<_>>().join(", ")
    };
    let unwrap = if arguments.contains_key("arguments") {
        " Do not wrap the arguments in an \"arguments\" field (that shape is only for tool_call); pass each one at the top level."
    } else {
        ""
    };
    Some(format!(
        "{names}: not a parameter of {name}. The tool was NOT invoked. Valid parameters: {valid}.{unwrap}"
    ))
}

fn missing_and_unknown(
    entry: &ToolEntry,
    params: &Value,
    args: &serde_json::Map<String, Value>,
) -> (Vec<String>, Vec<String>) {
    let properties = params
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let unknown: Vec<String> = args
        .keys()
        .filter(|key| {
            !properties.contains_key(*key) && !entry.compat_args.iter().any(|compat| compat == key)
        })
        .cloned()
        .collect();
    if args
        .keys()
        .any(|key| entry.compat_args.iter().any(|compat| compat == key))
        || entry.name.starts_with("kanban_")
    {
        // Kanban handlers own their required-key checks (upstream sets self_checked_args to
        // each tool's required list so worker-context defaults can satisfy `task_id`).
        return (Vec::new(), unknown);
    }
    let missing: Vec<String> = params
        .get("required")
        .and_then(Value::as_array)
        .map(|required| {
            required
                .iter()
                .filter_map(Value::as_str)
                .filter(|key| {
                    !args.contains_key(*key)
                        && !entry.self_checked_args.iter().any(|checked| checked == key)
                })
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    (missing, unknown)
}

fn with_choices(key: &str, properties: &serde_json::Map<String, Value>) -> String {
    match properties
        .get(key)
        .and_then(|spec| spec.get("enum"))
        .and_then(Value::as_array)
    {
        Some(choices) if !choices.is_empty() => format!(
            "{key} (one of: {})",
            choices
                .iter()
                .map(|choice| match choice {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => key.to_owned(),
    }
}

/// Check one call's argument names. `entry` is `Some` only for built-in registry tools.
pub fn check_tool_args(
    name: &str,
    entry: Option<&ToolEntry>,
    params: &Value,
    args: &Value,
) -> ValidationOutcome {
    if let Some(refusal) = closed_schema_refusal(name, entry, params, args) {
        return ValidationOutcome {
            refusal: Some(refusal),
            unknown: Vec::new(),
            valid: String::new(),
        };
    }
    let Some(entry) = entry else {
        return ValidationOutcome::default();
    };
    let properties = params
        .get("properties")
        .and_then(Value::as_object)
        .filter(|properties| !properties.is_empty());
    let Some(properties) = properties else {
        return ValidationOutcome::default();
    };
    if params.get("additionalProperties").and_then(Value::as_bool) == Some(true)
        || open_root(params)
    {
        return ValidationOutcome::default();
    }
    let Some(arguments) = args.as_object() else {
        return ValidationOutcome::default();
    };
    let (missing, unknown) = missing_and_unknown(entry, params, arguments);
    let valid = properties.keys().cloned().collect::<Vec<_>>().join(", ");
    if !missing.is_empty() {
        let labels = missing
            .iter()
            .map(|key| with_choices(key, properties))
            .collect::<Vec<_>>()
            .join(", ");
        return ValidationOutcome {
            refusal: Some(format!(
                "{name} is missing required argument(s): {labels}. The tool was NOT invoked. Valid parameters: {valid}."
            )),
            unknown: Vec::new(),
            valid,
        };
    }
    ValidationOutcome {
        refusal: None,
        unknown,
        valid,
    }
}

/// Append `_warning` to a JSON-object result naming unknown arguments; other results unchanged.
pub fn flag_unknown_args(result: String, name: &str, unknown: &[String], valid: &str) -> String {
    if unknown.is_empty() {
        return result;
    }
    let Ok(Value::Object(mut payload)) = serde_json::from_str::<Value>(&result) else {
        return result;
    };
    let warning = format!(
        "{}: not a parameter of {name} and was probably ignored. Valid parameters: {valid}.",
        unknown.join(", ")
    );
    match payload.get("_warning") {
        Some(Value::String(previous)) if previous.contains(&warning) => return result,
        Some(Value::String(previous)) => {
            let combined = format!("{previous}\n{warning}");
            payload.insert("_warning".to_owned(), Value::String(combined));
        }
        Some(Value::Null) | None => {
            payload.insert("_warning".to_owned(), Value::String(warning));
        }
        // A structured warning is the tool's own; leave it untouched.
        Some(_) => return result,
    }
    Value::Object(payload).to_string()
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn type_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        _ => true,
    }
}

fn failure(path: &str, constraint: &str, message: impl Into<String>) -> SchemaFailure {
    SchemaFailure {
        path: path.to_owned(),
        constraint: constraint.to_owned(),
        message: message.into(),
    }
}

fn display_path(base: &str, part: &str) -> String {
    if part
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && part
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        format!("{base}.{part}")
    } else {
        let encoded = serde_json::to_string(part).unwrap_or_else(|_| format!("{part:?}"));
        format!("{base}[{encoded}]")
    }
}

/// Bounded JSON-Schema validation (type/required/enum/const/additionalProperties/items and
/// anyOf/oneOf/allOf) used after coercion for deferred calls. Returns the first error.
pub fn validate_against_schema(
    schema: &Value,
    root: &Value,
    value: &Value,
    path: &str,
) -> Result<(), SchemaFailure> {
    let schema = resolve_schema(schema, root);
    if !schema.is_object() {
        return Ok(());
    }
    if let Some(expected) = schema.get("const")
        && value != expected
    {
        return Err(failure(
            path,
            "const",
            format!("{value} was expected to be {expected}"),
        ));
    }
    if let Some(choices) = schema.get("enum").and_then(Value::as_array)
        && !choices.contains(value)
    {
        let allowed = choices
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(failure(
            path,
            "enum",
            format!("{value} is not one of {allowed}"),
        ));
    }
    if let Some(expected) = schema.get("type")
        && schema.get("nullable").and_then(Value::as_bool) != Some(true)
    {
        let matched = match expected {
            Value::String(kind) => type_matches(kind, value),
            Value::Array(kinds) => kinds
                .iter()
                .filter_map(Value::as_str)
                .any(|kind| type_matches(kind, value) || (kind == "number" && value.is_number())),
            _ => true,
        };
        if !matched {
            let expected_text = match expected {
                Value::String(kind) => kind.clone(),
                Value::Array(kinds) => kinds
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" or "),
                other => other.to_string(),
            };
            return Err(failure(
                path,
                "type",
                format!(
                    "{} is not of type {expected_text} (got {})",
                    value,
                    json_kind(value)
                ),
            ));
        }
    }
    if let Some(branches) = schema.get("allOf").and_then(Value::as_array) {
        for branch in branches {
            validate_against_schema(branch, root, value, path)?;
        }
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema.get(key).and_then(Value::as_array) {
            let matches = branches
                .iter()
                .filter(|branch| validate_against_schema(branch, root, value, path).is_ok())
                .count();
            let valid = if key == "oneOf" {
                matches == 1
            } else {
                matches >= 1
            };
            if !valid {
                let detail = branches
                    .iter()
                    .find_map(|branch| validate_against_schema(branch, root, value, path).err())
                    .map(|error| error.message)
                    .unwrap_or_else(|| "no branch matched".to_owned());
                return Err(failure(path, key, detail));
            }
        }
    }
    if let Some(object) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    return Err(failure(
                        path,
                        "required",
                        format!("'{key}' is a required property"),
                    ));
                }
            }
        }
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (key, child) in object {
                if let Some(property) = properties.get(key) {
                    validate_against_schema(property, root, child, &display_path(path, key))?;
                }
            }
        }
        if schema.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
            let properties = schema
                .get("properties")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(extra) = object.keys().find(|key| !properties.contains_key(*key)) {
                return Err(failure(
                    path,
                    "additionalProperties",
                    format!("Additional properties are not allowed ('{extra}' was unexpected)"),
                ));
            }
        }
    }
    if let Some(items) = value.as_array() {
        if let Some(minimum) = schema.get("minItems").and_then(Value::as_u64)
            && items.len() < minimum as usize
        {
            return Err(failure(
                path,
                "minItems",
                format!("{} is too short (minimum {minimum} items)", items.len()),
            ));
        }
        if let Some(maximum) = schema.get("maxItems").and_then(Value::as_u64)
            && items.len() > maximum as usize
        {
            return Err(failure(
                path,
                "maxItems",
                format!("{} is too long (maximum {maximum} items)", items.len()),
            ));
        }
        if let Some(item_schema) = schema.get("items") {
            for (index, item) in items.iter().enumerate() {
                let child_path = format!("{path}[{index}]");
                validate_against_schema(item_schema, root, item, &child_path)?;
            }
        }
    }
    Ok(())
}

/// Convenience wrapper returning a JSON error string for a failed schema validation.
pub fn schema_failure_json(name: &str, failure: &SchemaFailure) -> String {
    json!({
        "error": format!(
            "tool_call to '{name}' failed argument validation at {} ({}): {}. The tool was NOT invoked.",
            failure.path, failure.constraint, failure.message
        ),
        "path": failure.path,
        "constraint": failure.constraint,
    })
    .to_string()
}

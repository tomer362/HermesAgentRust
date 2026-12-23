//! Dotted-path reads and comment-preserving edits of a profile `config.yaml`.
//!
//! Mirrors the pinned upstream `hermes_cli.config` helpers (`_split_key_path`,
//! `_get_nested`, `_set_nested`, `_unset_nested`, `_coerce_config_set_value`) and the
//! `DEFAULT_CONFIG` merge that `hermes config get` reads. The text editor keeps comments
//! and key order: it edits only the addressed block lines instead of re-emitting the
//! document. Shapes it cannot edit safely (flow-style roots, aliases, list creation) fail
//! closed and leave the file unchanged.

use std::sync::OnceLock;

use anyhow::{Context, Result, bail, ensure};
use saphyr::{Scalar, Yaml};
use serde_json::{Map, Number, Value};

use crate::yaml::{document_for, scalar};

/// The bundled upstream `DEFAULT_CONFIG` and `OPTIONAL_ENV_VARS`, generated from
/// `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`.
const DEFAULTS: &str = include_str!("defaults.json");

#[derive(Debug, serde::Deserialize)]
struct DefaultsFile {
    config: Value,
    optional_env: Value,
}

fn defaults_file() -> &'static DefaultsFile {
    static DEFAULTS_FILE: OnceLock<DefaultsFile> = OnceLock::new();
    DEFAULTS_FILE.get_or_init(|| {
        serde_json::from_str(DEFAULTS)
            .expect("the generated upstream defaults table must be valid JSON")
    })
}

/// Upstream's shipped configuration defaults (`DEFAULT_CONFIG`).
pub fn defaults() -> &'static Value {
    &defaults_file().config
}

/// Upstream's optional environment-variable catalog (`OPTIONAL_ENV_VARS`).
pub fn optional_env() -> &'static Value {
    &defaults_file().optional_env
}

/// Split a dotted config-key path, honouring backslash-escaped dots. Empty segments are
/// refused (upstream exits before writing anything).
pub fn split_key_path(key: &str) -> Result<Vec<String>> {
    ensure!(
        key == key.trim() && !key.is_empty(),
        "Invalid config key: {key:?} (empty or surrounding whitespace)."
    );
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut chars = key.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'.') {
            chars.next();
            current.push('.');
        } else if ch == '.' {
            parts.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    parts.push(current);
    ensure!(
        !parts.iter().any(String::is_empty),
        "Invalid config key: {key:?} — contains an empty path segment (leading, trailing, or doubled '.')."
    );
    Ok(parts)
}

/// Parse `config.yaml` into a JSON value. An absent/empty document is an empty mapping;
/// a non-mapping root, alias or bad scalar is refused.
pub fn parse_document(text: &str) -> Result<Value> {
    let Some(root) = document_for(text).context("parse profile config")? else {
        return Ok(Value::Object(Map::new()));
    };
    let value = yaml_to_json(&root)?;
    ensure!(
        value.is_object(),
        "top-level YAML must be a mapping, got {}",
        type_name(&value)
    );
    Ok(value)
}

fn yaml_to_json(node: &Yaml<'_>) -> Result<Value> {
    match node {
        Yaml::Value(value) => scalar_to_json(value),
        Yaml::Representation(_, _, _) => {
            let Some(value) = scalar(node) else {
                bail!("config contains a scalar that cannot be resolved");
            };
            scalar_to_json(&value)
        }
        Yaml::Sequence(items) => items
            .iter()
            .map(yaml_to_json)
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        Yaml::Mapping(mapping) => {
            let mut object = Map::new();
            for (key, value) in mapping.iter() {
                let key = match key {
                    Yaml::Value(Scalar::String(text))
                    | Yaml::Representation(text, _, None)
                    | Yaml::Representation(text, _, Some(_)) => text.to_string(),
                    _ => bail!("config mapping keys must be scalar strings"),
                };
                object.insert(key, yaml_to_json(value)?);
            }
            Ok(Value::Object(object))
        }
        Yaml::Tagged(_, inner) => yaml_to_json(inner),
        Yaml::Alias(_) => bail!("config aliases are not supported for editing"),
        Yaml::BadValue => bail!("config contains an unresolvable scalar"),
    }
}

fn scalar_to_json(value: &Scalar<'_>) -> Result<Value> {
    Ok(match value {
        Scalar::Null => Value::Null,
        Scalar::Boolean(value) => Value::Bool(*value),
        Scalar::Integer(value) => Value::Number(Number::from(*value)),
        Scalar::FloatingPoint(value) => {
            let number = Number::from_f64(value.into_inner())
                .context("config contains a non-finite float")?;
            Value::Number(number)
        }
        Scalar::String(text) => Value::String(text.to_string()),
    })
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "list",
        Value::Object(_) => "mapping",
    }
}

/// `DEFAULT_CONFIG` deep-merged with the raw profile document (raw values win), canonicalized,
/// `${VAR}` / `${env:VAR}` references expanded, then the administrator-managed overlay applied.
pub fn merged_config(raw: &str) -> Result<Value> {
    let mut merged = defaults().clone();
    let user = parse_document(raw)?;
    deep_merge(&mut merged, user);
    canonicalize_config(&mut merged);
    // Upstream `load_config` expands `${VAR}` / `${env:VAR}` after the merge. Editing paths write
    // raw text, so the template survives a later save.
    let mut expanded = crate::credentials::expand_env_refs(&merged, crate::credentials::get);
    crate::managed::apply_managed_overlay(&mut expanded);
    Ok(expanded)
}

/// Like [`merged_config`], then resolve profile vault secret references (`${vault:NAME}` /
/// `${secret:NAME}`) fail-closed. Used by runtime and diagnostic readers; editing paths still
/// use [`merged_config`] so templates survive a save.
pub fn merged_config_for_profile(root: &std::path::Path, raw: &str) -> Result<Value> {
    let mut expanded = merged_config(raw)?;
    crate::secret_refs::resolve_value_for_profile(Some(root), &mut expanded)
        .map_err(anyhow::Error::new)?;
    Ok(expanded)
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn canonicalize_config(config: &mut Value) {
    // Legacy root `max_turns` moves under `agent` unless `agent.max_turns` is already set.
    if let Some(Value::Object(map)) = Some(&mut *config)
        && let Some(legacy) = map.remove("max_turns")
    {
        let agent = map
            .entry("agent".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        match agent {
            Value::Object(agent) => {
                agent.entry("max_turns".to_owned()).or_insert(legacy);
            }
            Value::Null => {
                let mut agent_map = Map::new();
                agent_map.insert("max_turns".to_owned(), legacy);
                *agent = Value::Object(agent_map);
            }
            _ => {}
        }
    }
    normalize_root_model_keys(config);
}

/// Upstream `_normalize_root_model_keys`: canonicalize the `model` section at the load/save
/// chokepoint (root provider/base_url/context_length relocation, `api_base` alias, dict-valued
/// model ids flattened, `model.model`/`model.name` aliases, provider identity as string).
pub(crate) fn normalize_root_model_keys(config: &mut Value) {
    let Some(root) = config.as_object() else {
        return;
    };
    let model_in = root.get("model").cloned();
    let model_provider_non_string = model_in
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|model| model.get("provider"))
        .is_some_and(|provider| !provider.is_string() && !provider.is_null());
    let needs_model_work = model_provider_non_string
        || model_in
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(|model| {
                is_truthy(model.get("api_base").unwrap_or(&Value::Null))
                    || is_truthy(model.get("model").unwrap_or(&Value::Null))
                    || is_truthy(model.get("name").unwrap_or(&Value::Null))
                    || ["default", "model", "name"]
                        .iter()
                        .any(|key| model.get(*key).is_some_and(Value::is_object))
            });
    let has_root = ["provider", "base_url", "context_length", "api_base"]
        .iter()
        .any(|key| root.get(*key).is_some_and(is_truthy));
    if !has_root && !needs_model_work {
        return;
    }
    let Some(root) = config.as_object_mut() else {
        return;
    };
    let mut model = match model_in {
        Some(Value::Object(map)) => map,
        Some(Value::String(text)) if !text.is_empty() => {
            let mut map = Map::new();
            map.insert("default".to_owned(), Value::String(text));
            map
        }
        _ => Map::new(),
    };
    for key in ["default", "model", "name"] {
        if let Some(Value::Object(nested)) = model.get(key).cloned() {
            let nested_model = nested
                .get("model")
                .filter(|value| is_truthy(value))
                .or_else(|| nested.get("default").filter(|value| is_truthy(value)));
            let model_text = match nested_model {
                Some(Value::String(text)) => text.trim().to_owned(),
                Some(other) => py_str(other).trim().to_owned(),
                None => String::new(),
            };
            let nested_provider = nested
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            model.insert(key.to_owned(), Value::String(model_text));
            if !nested_provider.is_empty() {
                let outer = model
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                if outer.is_empty() || outer == "auto" {
                    model.insert("provider".to_owned(), Value::String(nested_provider));
                }
            }
        }
    }
    for key in ["provider", "base_url", "context_length"] {
        if let Some(root_val) = root.get(key).filter(|value| is_truthy(value)).cloned()
            && !model.get(key).is_some_and(is_truthy)
        {
            model.insert(key.to_owned(), root_val);
        }
        root.remove(key);
    }
    if let Some(provider) = model
        .get("provider")
        .filter(|value| !value.is_null())
        .cloned()
    {
        let coerced = match provider {
            Value::String(text) => text.trim().to_owned(),
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => if flag { "True" } else { "False" }.to_owned(),
            _ => String::new(),
        };
        model.insert("provider".to_owned(), Value::String(coerced));
    }
    let alias_candidates = [
        root.get("api_base").cloned(),
        model.get("api_base").cloned(),
    ];
    for alias in alias_candidates.into_iter().flatten() {
        if is_truthy(&alias) && !model.get("base_url").is_some_and(is_truthy) {
            model.insert("base_url".to_owned(), alias);
        }
    }
    root.remove("api_base");
    model.remove("api_base");
    let alias = model
        .get("model")
        .filter(|value| is_truthy(value))
        .cloned()
        .or_else(|| model.get("name").filter(|value| is_truthy(value)).cloned());
    if !model.get("default").is_some_and(is_truthy)
        && let Some(alias) = alias
    {
        model.insert("default".to_owned(), alias);
    }
    if model.get("default").is_some_and(is_truthy) {
        model.remove("model");
        model.remove("name");
    }
    if !model.is_empty() {
        root.insert("model".to_owned(), Value::Object(model));
    }
}

fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

pub(crate) fn deep_merge(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            for (key, value) in overlay {
                match base.get_mut(&key) {
                    Some(slot) => deep_merge(slot, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        // An empty section (`terminal:` with no value) parses as YAML null. Treating that as an
        // override replaces the whole default mapping and crashes consumers (#58277 upstream).
        (Value::Object(_), Value::Null) => {}
        (slot, value) => *slot = value,
    }
}

/// Upstream `_greedy_literal_match`: prefer an existing literal dotted key over splitting.
fn greedy_literal(object: &Map<String, Value>, parts: &[String]) -> Option<(String, usize)> {
    for consumed in (1..=parts.len()).rev() {
        let candidate = parts[..consumed].join(".");
        if object.contains_key(&candidate) {
            return Some((candidate, consumed));
        }
    }
    None
}

/// Read a dotted path from a parsed config; `None` when any hop is missing or a scalar is
/// hit before the path is consumed.
pub fn get_path<'a>(config: &'a Value, key: &str) -> Result<Option<&'a Value>> {
    let parts = split_key_path(key)?;
    let mut current = config;
    let mut index = 0;
    while index < parts.len() {
        let remaining = &parts[index..];
        match current {
            Value::Object(object) => {
                let Some((literal, consumed)) = greedy_literal(object, remaining) else {
                    return Ok(None);
                };
                current = &object[&literal];
                index += consumed;
            }
            Value::Array(items) => {
                let Ok(position) = remaining[0].parse::<usize>() else {
                    return Ok(None);
                };
                let Some(item) = items.get(position) else {
                    return Ok(None);
                };
                current = item;
                index += 1;
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(current))
}

/// Set a dotted path in a parsed config tree (used to verify text edits and by tests).
/// Intermediate mappings are created; numeric segments address existing list items only.
pub fn set_path(config: &mut Value, key: &str, value: Value) -> Result<()> {
    let parts = split_key_path(key)?;
    set_in_value(config, &parts, value)
}

fn set_in_value(current: &mut Value, parts: &[String], value: Value) -> Result<()> {
    if parts.is_empty() {
        *current = value;
        return Ok(());
    }
    match current {
        Value::Object(object) => {
            if let Some((literal, consumed)) = greedy_literal(object, parts) {
                if consumed == parts.len() {
                    object.insert(literal, value);
                    return Ok(());
                }
                if !matches!(
                    object.get(&literal),
                    Some(Value::Object(_) | Value::Array(_))
                ) {
                    object.insert(literal.clone(), Value::Object(Map::new()));
                }
                return set_in_value(
                    object.get_mut(&literal).expect("slot exists"),
                    &parts[consumed..],
                    value,
                );
            }
            let part = &parts[0];
            if parts.len() == 1 {
                object.insert(part.clone(), value);
                return Ok(());
            }
            if let Some(shadowed) = object
                .keys()
                .find(|existing| existing.starts_with(&format!("{part}.")))
            {
                bail!(
                    "Refusing to create nested key {part:?} in {:?}: the mapping already contains a literal key {shadowed:?} that contains a dot. Escape its dots with a backslash if that was intended.",
                    parts.join(".")
                );
            }
            let child = object
                .entry(part.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            set_in_value(child, &parts[1..], value)
        }
        Value::Array(items) => {
            let position = parts[0]
                .parse::<usize>()
                .with_context(|| format!("list index {:?} is not numeric", parts[0]))?;
            let item = items
                .get_mut(position)
                .with_context(|| format!("list index {position} does not exist"))?;
            set_in_value(item, &parts[1..], value)
        }
        _ => bail!(
            "Cannot navigate into {} at key {:?}",
            type_name(current),
            parts.join(".")
        ),
    }
}

/// Remove a dotted path from a parsed config tree; `true` if it existed.
pub fn unset_path(config: &mut Value, key: &str) -> Result<bool> {
    let parts = split_key_path(key)?;
    unset_in_value(config, &parts)
}

fn unset_in_value(current: &mut Value, parts: &[String]) -> Result<bool> {
    if parts.is_empty() {
        return Ok(false);
    }
    match current {
        Value::Object(object) => {
            if let Some((literal, consumed)) = greedy_literal(object, parts) {
                if consumed == parts.len() {
                    return Ok(object.remove(&literal).is_some());
                }
                let Some(child) = object.get_mut(&literal) else {
                    return Ok(false);
                };
                return unset_in_value(child, &parts[consumed..]);
            }
            Ok(false)
        }
        Value::Array(items) => {
            let Ok(position) = parts[0].parse::<usize>() else {
                return Ok(false);
            };
            let Some(item) = items.get_mut(position) else {
                return Ok(false);
            };
            unset_in_value(item, &parts[1..])
        }
        _ => Ok(false),
    }
}

/// Upstream `_coerce_config_set_value`: string-typed schema keys stay strings, scalar words
/// become bool/null, clean numerics become numbers, and structured literals parse as YAML.
/// `expected` is the schema/default type of the addressed key, when known.
pub fn coerce_set_value(key: &str, input: &str, expected: Option<&Value>) -> Result<Value> {
    let string_typed = expected.is_some_and(|value| value.is_string());
    let structured_model = key == "model" && looks_structured(input);
    if string_typed && !structured_model {
        return Ok(Value::String(input.to_owned()));
    }
    let stripped = input.trim();
    let lower = stripped.to_ascii_lowercase();
    if let Some(word) = scalar_word(&lower) {
        return Ok(word);
    }
    if expected.is_some_and(|value| value.is_boolean())
        && let Some(word) = quoted_bool(stripped)
    {
        return Ok(Value::Bool(word));
    }
    if let Some(number) = coerce_int(stripped) {
        return Ok(Value::Number(Number::from(number)));
    }
    if let Some(number) = coerce_float(stripped) {
        return Ok(Value::Number(
            Number::from_f64(number).expect("finite float"),
        ));
    }
    if !looks_structured(input) {
        return Ok(Value::String(input.to_owned()));
    }
    let parsed = parse_document_literal(input).with_context(|| {
        format!(
            "Value for {key:?} looks like a list/mapping but is not valid YAML/JSON — nothing was written."
        )
    })?;
    match parsed {
        Value::Array(_) | Value::Object(_) => Ok(parsed),
        _ => Ok(Value::String(input.to_owned())),
    }
}

fn scalar_word(lower: &str) -> Option<Value> {
    Some(match lower {
        "true" | "yes" | "on" => Value::Bool(true),
        "false" | "no" | "off" => Value::Bool(false),
        "null" | "none" | "~" => Value::Null,
        _ => return None,
    })
}

fn quoted_bool(stripped: &str) -> Option<bool> {
    if stripped.len() < 2 {
        return None;
    }
    let quote = stripped.chars().next()?;
    if !matches!(quote, '\'' | '"') || !stripped.ends_with(quote) {
        return None;
    }
    match stripped[1..stripped.len() - 1]
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "true" | "yes" | "on" => Some(true),
        "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn coerce_int(stripped: &str) -> Option<i64> {
    stripped.parse::<i64>().ok()
}

fn coerce_float(stripped: &str) -> Option<f64> {
    let value = stripped.parse::<f64>().ok()?;
    if !value.is_finite() {
        return None;
    }
    // Decimal-looking identifiers more precise than a binary float stay strings.
    if rust_decimal_round_trips(stripped, value) {
        Some(value)
    } else {
        None
    }
}

fn rust_decimal_round_trips(text: &str, value: f64) -> bool {
    // Python compares Decimal(value) with Decimal(str(float)). Rust's shortest float
    // rendering is that `str(float)`; normalise trailing decimal zeros so `1.50` still
    // coerces while a more precise identifier such as a long numeric client id stays text.
    let rendered = format!("{value}");
    let mut normalized = text.replace('_', "");
    if let Some(dot) = normalized.find('.') {
        let trimmed = normalized.trim_end_matches('0').trim_end_matches('.');
        if trimmed.len() > dot {
            normalized = trimmed.to_owned();
        }
    }
    rendered == normalized
}

fn looks_structured(input: &str) -> bool {
    let stripped = input.trim_start();
    if stripped.starts_with('[') || stripped.starts_with('{') {
        return true;
    }
    if !input.contains('\n') {
        return false;
    }
    input.lines().any(|line| {
        let item = line.trim();
        if item == "-" || item.starts_with("- ") {
            return true;
        }
        if let Some((head, _)) = item.split_once(": ")
            && !head.is_empty()
            && !head.contains(' ')
            && !head.starts_with('#')
        {
            return true;
        }
        item.ends_with(':')
            && !item[..item.len() - 1].contains(' ')
            && !item[..item.len() - 1].is_empty()
    })
}

fn parse_document_literal(input: &str) -> Result<Value> {
    let Some(root) = document_for(input).context("parse YAML/JSON literal")? else {
        return Ok(Value::Null);
    };
    yaml_to_json(&root)
}

/// Render a value as upstream `config get` does: JSON with `--json`, otherwise YAML for
/// containers and a plain scalar for leaves.
pub fn render_value(value: &Value, as_json: bool) -> String {
    if as_json {
        return serde_json::to_string(value).expect("JSON value serializes");
    }
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Array(_) | Value::Object(_) => render_block(value, 0).join("\n"),
    }
}

/// Render a container as a YAML block (no document marker).
fn render_block(value: &Value, indent: usize) -> Vec<String> {
    let spaces = " ".repeat(indent);
    match value {
        Value::Object(object) => {
            if object.is_empty() {
                return vec![format!("{spaces}{{}}")];
            }
            let mut lines = Vec::new();
            for (key, value) in object {
                let key = yaml_scalar(&Value::String(key.clone()));
                if is_empty_container(value) {
                    lines.push(format!("{spaces}{key}: {}", inline_container(value)));
                } else if is_scalar(value) {
                    lines.push(format!("{spaces}{key}: {}", yaml_scalar(value)));
                } else {
                    lines.push(format!("{spaces}{key}:"));
                    lines.extend(render_block(value, indent + 2));
                }
            }
            lines
        }
        Value::Array(items) => {
            if items.is_empty() {
                return vec![format!("{spaces}[]")];
            }
            let mut lines = Vec::new();
            for item in items {
                if is_empty_container(item) {
                    lines.push(format!("{spaces}- {}", inline_container(item)));
                } else if is_scalar(item) {
                    lines.push(format!("{spaces}- {}", yaml_scalar(item)));
                } else {
                    lines.push(format!("{spaces}-"));
                    lines.extend(render_block(item, indent + 2));
                }
            }
            lines
        }
        _ => vec![format!("{spaces}{}", yaml_scalar(value))],
    }
}

fn is_scalar(value: &Value) -> bool {
    !matches!(value, Value::Array(_) | Value::Object(_))
}

fn is_empty_container(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.is_empty(),
        Value::Object(object) => object.is_empty(),
        _ => false,
    }
}

fn inline_container(value: &Value) -> &'static str {
    match value {
        Value::Array(_) => "[]",
        Value::Object(_) => "{}",
        _ => "",
    }
}

/// A YAML scalar representation that round-trips through the parser.
fn yaml_scalar(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(text) => {
            if plain_safe(text) {
                text.clone()
            } else {
                serde_json::to_string(text).expect("string serializes")
            }
        }
        _ => unreachable!("containers render as blocks"),
    }
}

fn plain_safe(text: &str) -> bool {
    if text.is_empty()
        || text != text.trim()
        || text.contains('\n')
        || text.contains('\r')
        || text.contains('\t')
        || text.contains(": ")
        || text.contains(" #")
    {
        return false;
    }
    let first = text.chars().next().expect("non-empty");
    if matches!(
        first,
        '-' | '?'
            | ':'
            | ','
            | '['
            | ']'
            | '{'
            | '}'
            | '#'
            | '&'
            | '*'
            | '!'
            | '|'
            | '>'
            | '\''
            | '"'
            | '%'
            | '@'
            | '`'
    ) {
        return false;
    }
    !matches!(
        text.to_ascii_lowercase().as_str(),
        "null" | "none" | "~" | "true" | "false" | "yes" | "no" | "on" | "off"
    ) && text.parse::<f64>().is_err()
}

/// One editable mapping key line (list items expose their inline mapping key too).
#[derive(Debug, Clone)]
struct KeyLine {
    /// Indentation of the key itself (for `- key: value`, after the dash).
    indent: usize,
    /// The original key spelling, including quotes.
    key: String,
    /// Parsed key text.
    name: String,
    /// The value after the colon, trimmed; empty means a nested block follows.
    value: String,
    /// Inline comment including `#`.
    comment: Option<String>,
    /// Indentation of the list item when this key sits on a `- ` line.
    item_indent: Option<usize>,
}

fn parse_key_line(line: &str) -> Option<KeyLine> {
    let indent = line.len() - line.trim_start().len();
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let (item_indent, content, content_indent) = if trimmed.starts_with('-')
        && (trimmed.len() == 1 || trimmed.as_bytes().get(1) == Some(&b' '))
    {
        let after = &trimmed[1..];
        let after = after.trim_start();
        if after.is_empty() {
            return None;
        }
        let skipped = trimmed.len() - 1 - after.len();
        (Some(indent), after, indent + 1 + skipped)
    } else {
        (None, trimmed, indent)
    };
    let colon = key_colon(content)?;
    let raw_key = content[..colon].trim_end();
    if raw_key.is_empty() {
        return None;
    }
    let name = unquote(raw_key);
    let rest = content[colon + 1..].trim_start();
    let (value, comment) = split_comment(rest);
    Some(KeyLine {
        indent: content_indent,
        key: raw_key.to_owned(),
        name,
        value: value.trim_end().to_owned(),
        comment,
        item_indent,
    })
}

fn key_colon(text: &str) -> Option<usize> {
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    // `chars` is indexed by character; the returned position is a byte offset into `text`.
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    for (index, (position, ch)) in chars.iter().copied().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if double => escaped = true,
            '"' if !single => double = !double,
            '\'' if !double => single = !single,
            ':' if !single && !double => {
                let next = chars.get(index + 1).map(|(_, ch)| *ch);
                if next.is_none() || next.is_some_and(|ch| ch == ' ' || ch == '\t' || ch == '#') {
                    return Some(position);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_comment(rest: &str) -> (String, Option<String>) {
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    // `chars` is indexed by character; slicing `rest` uses the byte offsets it carries.
    let chars: Vec<(usize, char)> = rest.char_indices().collect();
    for (index, (_, ch)) in chars.iter().copied().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if double => escaped = true,
            '"' if !single => double = !double,
            '\'' if !double => single = !single,
            '#' if !single && !double => {
                let preceded = index == 0 || chars[index - 1].1.is_whitespace();
                if preceded {
                    let mut start = index;
                    while start > 0 && chars[start - 1].1.is_whitespace() {
                        start -= 1;
                    }
                    let start = chars[start].0;
                    return (rest[..start].to_owned(), Some(rest[start..].to_owned()));
                }
            }
            _ => {}
        }
    }
    (rest.to_owned(), None)
}

fn unquote(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        serde_json::from_str(raw).unwrap_or_else(|_| raw[1..raw.len() - 1].to_owned())
    } else if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        raw[1..raw.len() - 1].replace("''", "'")
    } else {
        raw.to_owned()
    }
}

/// The end of the block introduced by the line at `start`, at indentation `indent`.
fn block_end(lines: &[String], start: usize, indent: usize) -> usize {
    let mut end = start + 1;
    while end < lines.len() {
        let line = &lines[end];
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            end += 1;
            continue;
        }
        let line_indent = line.len() - trimmed.len();
        if line_indent <= indent {
            break;
        }
        end += 1;
    }
    end
}

fn first_child_indent(lines: &[String], start: usize, end: usize, parent: usize) -> usize {
    lines[start..end]
        .iter()
        .find_map(|line| {
            let trimmed = line.trim_start();
            (!trimmed.is_empty() && !trimmed.starts_with('#')).then_some(line.len() - trimmed.len())
        })
        .unwrap_or(parent + 2)
}

/// Set `value` at `parts` inside the block `[start, end)` whose keys sit at `indent`.
/// Returns the number of inserted lines (0 for in-place edits).
fn set_in_block(
    lines: &mut Vec<String>,
    start: usize,
    end: usize,
    indent: usize,
    parts: &[String],
    value: &Value,
    force: bool,
) -> Result<usize> {
    if parts.is_empty() {
        bail!("empty config path");
    }
    // A list container is recognised by dash-prefixed lines at this indentation.
    if lines[start..end]
        .iter()
        .any(|line| is_list_item_at(line, indent))
    {
        return set_in_list(lines, start, end, indent, parts, value, force);
    }
    if let Some((index, key_line)) = find_key(lines, start, end, indent, parts) {
        let consumed = key_line.consumed;
        if consumed == parts.len() {
            return replace_leaf(lines, index, &key_line.line, value, force);
        }
        if !key_line.line.value.is_empty() {
            bail!(
                "Cannot navigate into scalar {:?} at key {:?}",
                key_line.line.name,
                parts.join(".")
            );
        }
        let child_end = block_end(lines, index, indent);
        let child_indent = first_child_indent(lines, index + 1, child_end, indent);
        return set_in_block(
            lines,
            index + 1,
            child_end,
            child_indent,
            &parts[consumed..],
            value,
            force,
        );
    }
    // No existing key: create the remaining mapping chain at the end of this block.
    let part = &parts[0];
    if let Some(shadowed) = lines[start..end]
        .iter()
        .filter_map(|line| parse_key_line(line))
        .find(|line| line.indent == indent && line.name.starts_with(&format!("{part}.")))
    {
        bail!(
            "Refusing to create nested key {part:?} in {:?}: the mapping already contains a literal key {:?} that contains a dot. Escape its dots with a backslash if that was intended.",
            parts.join("."),
            shadowed.name
        );
    }
    let mut created = Vec::new();
    build_mapping(&mut created, indent, parts, value);
    let count = created.len();
    lines.splice(end..end, created);
    Ok(count)
}

fn set_in_list(
    lines: &mut Vec<String>,
    start: usize,
    end: usize,
    indent: usize,
    parts: &[String],
    value: &Value,
    force: bool,
) -> Result<usize> {
    let position = parts[0].parse::<usize>().with_context(|| {
        format!(
            "Cannot navigate into list at {:?}: segment {:?} is not a numeric index",
            parts.join("."),
            parts[0]
        )
    })?;
    let items: Vec<usize> = (start..end)
        .filter(|&index| is_list_item_at(&lines[index], indent))
        .collect();
    let Some(&item) = items.get(position) else {
        bail!("list index {position} does not exist; lists are never grown");
    };
    let item_end = block_end(lines, item, indent);
    let parsed = parse_key_line(&lines[item]);
    if parts.len() == 1 {
        return replace_list_item(lines, item, item_end, parsed.as_ref(), value, force);
    }
    if let Some(line) = parsed.as_ref()
        && line.name == parts[1]
    {
        if parts.len() == 2 {
            return replace_item_key(lines, item, line, value, force);
        }
        if !line.value.is_empty() {
            bail!(
                "Cannot navigate into scalar {:?} at key {:?}",
                line.name,
                parts.join(".")
            );
        }
        let child_end = block_end(lines, item, line.indent);
        let child_indent = first_child_indent(lines, item + 1, child_end, line.indent);
        return set_in_block(
            lines,
            item + 1,
            child_end,
            child_indent,
            &parts[2..],
            value,
            force,
        );
    }
    let child_indent = parsed.as_ref().map_or_else(
        || first_child_indent(lines, item + 1, item_end, indent),
        |line| line.indent,
    );
    set_in_block(
        lines,
        item + 1,
        item_end,
        child_indent,
        &parts[1..],
        value,
        force,
    )
}

/// Replace the inline key of a `- key: value` list item, keeping the dash prefix.
fn replace_item_key(
    lines: &mut Vec<String>,
    index: usize,
    line: &KeyLine,
    value: &Value,
    force: bool,
) -> Result<usize> {
    let dash_indent = line.item_indent.expect("list item key");
    let spaces = " ".repeat(dash_indent);
    let prefix = format!("{spaces}- ");
    let comment = line.comment.clone().unwrap_or_default();
    if is_scalar(value) {
        if line.value.is_empty() && block_end(lines, index, line.indent) > index + 1 && !force {
            bail!(
                "Cannot set {:?} to a scalar \u{2014} it is a configuration section. Use a dotted leaf key or --force to replace the whole section.",
                line.name
            );
        }
        let mut removed = 0;
        if line.value.is_empty() {
            let end = block_end(lines, index, line.indent);
            removed = end - (index + 1);
            lines.drain(index + 1..end);
        }
        lines[index] = format!("{prefix}{}: {}{comment}", line.key, yaml_scalar(value));
        Ok(removed)
    } else {
        let mut removed = 0;
        if line.value.is_empty() {
            let end = block_end(lines, index, line.indent);
            removed = end - (index + 1);
            lines.drain(index + 1..end);
        }
        if is_empty_container(value) {
            lines[index] = format!("{prefix}{}: {}{comment}", line.key, inline_container(value));
            return Ok(removed);
        }
        lines[index] = format!("{prefix}{}:{comment}", line.key);
        let block = render_block(value, line.indent + 2);
        let count = block.len();
        lines.splice(index + 1..index + 1, block);
        Ok(removed + count)
    }
}

fn is_list_item_at(line: &str, indent: usize) -> bool {
    let trimmed = line.trim_start();
    line.len() - trimmed.len() == indent
        && trimmed.starts_with('-')
        && (trimmed.len() == 1 || trimmed.as_bytes().get(1) == Some(&b' '))
}

struct FoundKey {
    consumed: usize,
    line: KeyLine,
}

fn find_key(
    lines: &[String],
    start: usize,
    end: usize,
    indent: usize,
    parts: &[String],
) -> Option<(usize, FoundKey)> {
    for consumed in (1..=parts.len()).rev() {
        let candidate = parts[..consumed].join(".");
        for (offset, source) in lines[start..end].iter().enumerate() {
            if let Some(line) = parse_key_line(source)
                && line.indent == indent
                && line.item_indent.is_none()
                && line.name == candidate
            {
                return Some((start + offset, FoundKey { consumed, line }));
            }
        }
    }
    None
}

fn replace_leaf(
    lines: &mut Vec<String>,
    index: usize,
    line: &KeyLine,
    value: &Value,
    force: bool,
) -> Result<usize> {
    let indent = line.indent;
    let spaces = " ".repeat(indent);
    let comment = line.comment.clone().unwrap_or_default();
    if is_scalar(value) {
        if line.value.is_empty() && block_end(lines, index, indent) > index + 1 && !force {
            bail!(
                "Cannot set {:?} to a scalar — it is a configuration section. Use a dotted leaf key or --force to replace the whole section.",
                line.name
            );
        }
        let mut removed = 0;
        if line.value.is_empty() {
            let end = block_end(lines, index, indent);
            removed = end - (index + 1);
            lines.drain(index + 1..end);
        }
        lines[index] = format!("{spaces}{}: {}{comment}", line.key, yaml_scalar(value));
        Ok(removed)
    } else {
        let mut removed = 0;
        if line.value.is_empty() {
            let end = block_end(lines, index, indent);
            removed = end - (index + 1);
            lines.drain(index + 1..end);
        }
        lines[index] = format!("{spaces}{}:{comment}", line.key);
        if !is_empty_container(value) {
            let block = render_block(value, indent + 2);
            let count = block.len();
            lines.splice(index + 1..index + 1, block);
            Ok(removed + count)
        } else {
            lines[index] = format!("{spaces}{}: {}{comment}", line.key, inline_container(value));
            Ok(removed)
        }
    }
}

fn replace_list_item(
    lines: &mut Vec<String>,
    index: usize,
    end: usize,
    parsed: Option<&KeyLine>,
    value: &Value,
    force: bool,
) -> Result<usize> {
    let indent = lines[index].len() - lines[index].trim_start().len();
    let spaces = " ".repeat(indent);
    if parsed.is_some() && is_scalar(value) && !force {
        bail!("Cannot replace a list item mapping with a scalar; pass --force");
    }
    let removed = end.saturating_sub(index + 1);
    lines.drain(index + 1..end);
    if is_scalar(value) {
        lines[index] = format!("{spaces}- {}", yaml_scalar(value));
    } else {
        lines[index] = format!("{spaces}-");
        lines.splice(index + 1..index + 1, render_block(value, indent + 2));
    }
    Ok(removed)
}

fn build_mapping(lines: &mut Vec<String>, indent: usize, parts: &[String], value: &Value) {
    let last = parts.len() - 1;
    for (depth, part) in parts.iter().enumerate() {
        let current = indent + depth * 2;
        let spaces = " ".repeat(current);
        if depth == last {
            if is_scalar(value) {
                lines.push(format!(
                    "{spaces}{}: {}",
                    yaml_scalar(&Value::String(part.clone())),
                    yaml_scalar(value)
                ));
            } else if is_empty_container(value) {
                lines.push(format!(
                    "{spaces}{}: {}",
                    yaml_scalar(&Value::String(part.clone())),
                    inline_container(value)
                ));
            } else {
                lines.push(format!(
                    "{spaces}{}:",
                    yaml_scalar(&Value::String(part.clone()))
                ));
                lines.extend(render_block(value, current + 2));
            }
        } else {
            lines.push(format!(
                "{spaces}{}:",
                yaml_scalar(&Value::String(part.clone()))
            ));
        }
    }
}

/// Set a value in config text, preserving comments and key order. The edited text is
/// re-parsed and the effective value checked before it is returned.
pub fn set_text(text: &str, key: &str, value: &Value, force: bool) -> Result<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    // An empty flow root (`{}`) has no keys or comments to preserve, so replace it with a block
    // root. Any other flow root cannot be edited safely and is refused.
    if let Some(index) = lines.iter().position(|line| {
        let trimmed = line.trim_start();
        !trimmed.is_empty() && !trimmed.starts_with('#') && trimmed.starts_with('{')
    }) {
        ensure!(
            lines[index].trim() == "{}"
                && lines.iter().enumerate().all(|(other, line)| other == index
                    || line.trim().is_empty()
                    || line.trim_start().starts_with('#')),
            "config.yaml has a flow-style root mapping that cannot be edited safely"
        );
        lines.remove(index);
    }
    let parts = split_key_path(key)?;
    let end = lines.len();
    set_in_block(&mut lines, 0, end, 0, &parts, value, force)?;
    let mut updated = lines.join("\n");
    updated.push('\n');
    let parsed = parse_document(&updated)?;
    ensure!(
        get_path(&parsed, key)?.is_some_and(|found| found == value),
        "{key} would not read back as the requested value; config.yaml left unchanged"
    );
    Ok(updated)
}

/// Remove a dotted path from config text; `None` when the key was not present.
pub fn unset_text(text: &str, key: &str) -> Result<Option<String>> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let parts = split_key_path(key)?;
    let end = lines.len();
    let Some(removed) = unset_in_block(&mut lines, 0, end, 0, &parts)? else {
        return Ok(None);
    };
    if !removed {
        return Ok(None);
    }
    let mut updated = lines.join("\n");
    updated.push('\n');
    let parsed = parse_document(&updated)?;
    ensure!(
        get_path(&parsed, key)?.is_none(),
        "{key} would still read back after the edit; config.yaml left unchanged"
    );
    Ok(Some(updated))
}

/// Remove the inline key of a `- key: value` item. When the item has nested mapping keys,
/// promote the first one onto the dash line so the item stays valid YAML.
fn remove_item_key(lines: &mut Vec<String>, index: usize, line: &KeyLine) -> Result<Option<bool>> {
    let dash_indent = line.item_indent.expect("list item key");
    let end = block_end(lines, index, dash_indent);
    if end == index + 1 {
        lines.remove(index);
        return Ok(Some(true));
    }
    let child_indent = first_child_indent(lines, index + 1, end, dash_indent);
    let Some(first) = lines[index + 1..end]
        .iter()
        .position(|source| {
            parse_key_line(source)
                .is_some_and(|child| child.indent == child_indent && child.item_indent.is_none())
        })
        .map(|offset| index + 1 + offset)
    else {
        bail!(
            "Cannot unset {:?} from a list item whose remaining content is not a mapping",
            line.name
        );
    };
    let promoted = lines[first].trim_start().to_owned();
    lines.remove(index);
    lines[first - 1] = format!("{}- {promoted}", " ".repeat(dash_indent));
    Ok(Some(true))
}

fn unset_in_block(
    lines: &mut Vec<String>,
    start: usize,
    end: usize,
    indent: usize,
    parts: &[String],
) -> Result<Option<bool>> {
    if parts.is_empty() {
        return Ok(None);
    }
    if lines[start..end]
        .iter()
        .any(|line| is_list_item_at(line, indent))
    {
        let position = parts[0].parse::<usize>().ok();
        let items: Vec<usize> = (start..end)
            .filter(|&index| is_list_item_at(&lines[index], indent))
            .collect();
        let Some(item) = position.and_then(|position| items.get(position).copied()) else {
            return Ok(None);
        };
        if parts.len() == 1 {
            let item_end = block_end(lines, item, indent);
            lines.drain(item..item_end);
            return Ok(Some(true));
        }
        let parsed = parse_key_line(&lines[item]);
        if let Some(line) = parsed.as_ref()
            && line.name == parts[1]
        {
            if parts.len() == 2 {
                return remove_item_key(lines, item, line);
            }
            if !line.value.is_empty() {
                return Ok(None);
            }
            let child_end = block_end(lines, item, line.indent);
            let child_indent = first_child_indent(lines, item + 1, child_end, line.indent);
            return unset_in_block(lines, item + 1, child_end, child_indent, &parts[2..]);
        }
        let child_end = block_end(lines, item, indent);
        let child_indent = parsed.as_ref().map_or_else(
            || first_child_indent(lines, item + 1, child_end, indent),
            |line| line.indent,
        );
        return unset_in_block(lines, item + 1, child_end, child_indent, &parts[1..]);
    }
    let Some((index, found)) = find_key(lines, start, end, indent, parts) else {
        return Ok(None);
    };
    if found.consumed == parts.len() {
        let end = block_end(lines, index, indent);
        lines.drain(index..end);
        return Ok(Some(true));
    }
    if !found.line.value.is_empty() {
        return Ok(None);
    }
    let child_end = block_end(lines, index, indent);
    let child_indent = first_child_indent(lines, index + 1, child_end, indent);
    unset_in_block(
        lines,
        index + 1,
        child_end,
        child_indent,
        &parts[found.consumed..],
    )
}

/// Whether a config key is a credential-shaped environment setting.
pub fn is_env_key(key: &str) -> bool {
    !key.contains('.')
        && key
            .chars()
            .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
        && key.chars().next().is_some_and(|ch| ch.is_ascii_uppercase())
}

/// Mask a credential-shaped leaf for display (`hermes config get` without `--raw`).
pub fn mask_secret(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(*ch, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}'))
        .collect();
    if cleaned.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() < 12 {
        return "***".to_owned();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

/// Upstream `_is_secret_config_key`: whether the last path segment names a credential.
pub fn is_secret_key(key: &str) -> bool {
    const SECRETS: [&str; 9] = [
        "api_key",
        "token",
        "secret",
        "client_secret",
        "password",
        "passwd",
        "authorization",
        "private_key",
        "bearer",
    ];
    const SUFFIXES: [&str; 6] = [
        "_api_key",
        "_token",
        "_secret",
        "_password",
        "_key",
        "_access_key",
    ];
    const NON_SECRET: [&str; 6] = ["_url", "_host", "_user", "_id", "_domain", "_scheme"];
    let leaf = key
        .rsplit('.')
        .next()
        .unwrap_or(key)
        .to_ascii_lowercase()
        .replace('-', "_");
    if is_env_key(key) && !NON_SECRET.iter().any(|suffix| leaf.ends_with(suffix)) {
        return true;
    }
    SECRETS.contains(&leaf.as_str()) || SUFFIXES.iter().any(|suffix| leaf.ends_with(suffix))
}

/// Recursively mask credential-shaped values for display.
pub fn mask_value(value: &Value, depth: usize) -> Value {
    if depth > 20 {
        return value.clone();
    }
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, value)| {
                    let masked = if is_secret_key(key) {
                        match value {
                            Value::String(text) => Value::String(mask_secret(text)),
                            Value::Number(number) => {
                                Value::String(mask_secret(&number.to_string()))
                            }
                            _ => mask_value(value, depth + 1),
                        }
                    } else {
                        mask_value(value, depth + 1)
                    };
                    (key.clone(), masked)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| mask_value(item, depth + 1))
                .collect(),
        ),
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMENTED: &str = "# TOP COMMENT\n_config_version: 12\nmodel:\n  provider: test   # pinned\n  default: some-model\nplugins:\n  # list rationale\n  enabled:\n    - alpha  # demo\napprovals:\n  mode: \"off\"   # quoted\nhooks:\n  pre_tool_call:\n    - command: /bin/echo\n      timeout: 10\n";

    fn assert_comments(text: &str) {
        for comment in [
            "# TOP COMMENT",
            "# pinned",
            "# list rationale",
            "# demo",
            "# quoted",
        ] {
            assert!(text.contains(comment), "lost {comment}: {text}");
        }
    }

    #[test]
    fn bundled_defaults_agree_with_the_typed_schema() {
        // `defaults.json` (read by `hermes config`) and `schema_sections.rs` (read by the
        // runtime) are both generated from upstream `DEFAULT_CONFIG`; they must not drift.
        // The schema models free-form maps as `Value` with a `Null` default, so empty maps
        // compare as null, and the two non-empty free-form defaults the schema does not carry
        // are cleared (a known schema gap, not a disagreement).
        fn empty_maps_to_null(value: &mut Value) {
            match value {
                Value::Object(map) if map.is_empty() => *value = Value::Null,
                Value::Object(map) => map.values_mut().for_each(empty_maps_to_null),
                Value::Array(items) => items.iter_mut().for_each(empty_maps_to_null),
                _ => {}
            }
        }
        let mut upstream = defaults().clone();
        for key in [
            "moa.presets",
            "monitoring.gateway_health_export.resource_attributes",
        ] {
            assert!(get_path(&upstream, key).unwrap().is_some(), "{key} moved");
            set_path(&mut upstream, key, Value::Null).unwrap();
        }
        empty_maps_to_null(&mut upstream);
        let rendered = serde_json::to_string(&upstream).unwrap();
        let parsed = crate::schema::Config::parse(&rendered).unwrap();
        assert!(
            parsed == crate::schema::Config::default(),
            "defaults.json and schema_sections.rs disagree on a typed default"
        );
    }

    #[test]
    fn non_ascii_keys_values_and_comments_are_edited_in_place() {
        let text = "display:\n  persona: \"héllo wörld\"   # naïve comment\n  título: café # ok\n";
        let updated = set_text(
            text,
            "display.persona",
            &Value::String("ünïcode".into()),
            false,
        )
        .unwrap();
        assert!(
            updated.contains("persona: ünïcode   # naïve comment"),
            "{updated}"
        );
        let updated = set_text(&updated, "display.título", &Value::Bool(true), false).unwrap();
        assert!(updated.contains("título: true # ok"), "{updated}");
        let parsed = parse_document(&updated).unwrap();
        assert_eq!(
            get_path(&parsed, "display.persona").unwrap(),
            Some(&Value::String("ünïcode".into()))
        );
    }

    #[test]
    fn split_path_honours_escaped_dots_and_rejects_empty_segments() {
        assert_eq!(
            split_key_path("providers.p.models.grok-4\\.6.context_length").unwrap(),
            vec!["providers", "p", "models", "grok-4.6", "context_length"]
        );
        for bad in ["agent.", ".agent", "agent..max_turns", "  "] {
            assert!(split_key_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn set_edits_nested_keys_and_preserves_comments_and_order() {
        let updated = set_text(COMMENTED, "streaming.enabled", &Value::Bool(true), false).unwrap();
        assert_comments(&updated);
        let data = parse_document(&updated).unwrap();
        assert_eq!(
            get_path(&data, "streaming.enabled").unwrap(),
            Some(&Value::Bool(true))
        );
        let order: Vec<&str> = updated
            .lines()
            .filter_map(|line| line.split_once(':').map(|(key, _)| key.trim()))
            .filter(|key| {
                ["_config_version", "model", "plugins", "approvals", "hooks"].contains(key)
            })
            .collect();
        assert_eq!(
            order,
            ["_config_version", "model", "plugins", "approvals", "hooks"]
        );
    }

    #[test]
    fn set_updates_an_existing_nested_leaf_and_keeps_its_comment() {
        let updated = set_text(
            COMMENTED,
            "model.provider",
            &Value::String("auto".into()),
            false,
        )
        .unwrap();
        assert!(updated.contains("provider: auto   # pinned"), "{updated}");
        assert_comments(&updated);
    }

    #[test]
    fn set_reads_real_dotted_keys_and_refuses_phantom_siblings() {
        let source =
            "providers:\n  myprov:\n    models:\n      grok-4.6:\n        context_length: 500000\n";
        let updated = set_text(
            source,
            "providers.myprov.models.grok-4.6.supports_vision",
            &Value::Bool(true),
            false,
        )
        .unwrap();
        let data = parse_document(&updated).unwrap();
        assert_eq!(
            get_path(&data, "providers.myprov.models.grok-4.6.supports_vision").unwrap(),
            Some(&Value::Bool(true))
        );
        assert!(
            get_path(&data, "providers.myprov.models.grok-4")
                .unwrap()
                .is_none()
        );
        assert!(
            set_text(
                source,
                "providers.myprov.models.grok-4.7.context_length",
                &Value::Number(128000.into()),
                false
            )
            .is_err()
        );
    }

    #[test]
    fn set_replaces_lists_and_mappings_and_round_trips() {
        let list = parse_document_literal("[\"clarify\", \"file\", \"web\"]").unwrap();
        let updated = set_text(COMMENTED, "platform_toolsets.line", &list, false).unwrap();
        assert_comments(&updated);
        let data = parse_document(&updated).unwrap();
        assert_eq!(
            get_path(&data, "platform_toolsets.line").unwrap(),
            Some(&list)
        );

        let mapping = parse_document_literal("{\"terminal\": \"off\"}").unwrap();
        let updated = set_text(COMMENTED, "mcp_servers.demo.env", &mapping, false).unwrap();
        let data = parse_document(&updated).unwrap();
        assert_eq!(
            get_path(&data, "mcp_servers.demo.env").unwrap(),
            Some(&mapping)
        );
    }

    #[test]
    fn list_item_keys_are_set_and_promoted_on_unset() {
        let source = "custom_providers:\n  - name: Local Ollama\n    models:\n      qwen3.5:4b:\n        context_length: 16384\n";
        let updated = set_text(
            source,
            "custom_providers.0.name",
            &Value::String("Renamed".into()),
            false,
        )
        .unwrap();
        assert!(updated.contains("  - name: Renamed"), "{updated}");
        let data = parse_document(&updated).unwrap();
        assert_eq!(
            get_path(&data, "custom_providers.0.name").unwrap(),
            Some(&Value::String("Renamed".into()))
        );

        let updated = set_text(
            source,
            "custom_providers.0.models.qwen3.5:4b.context_length",
            &Value::Number(65536.into()),
            false,
        )
        .unwrap();
        let data = parse_document(&updated).unwrap();
        assert_eq!(
            get_path(&data, "custom_providers.0.models.qwen3.5:4b.context_length").unwrap(),
            Some(&Value::Number(65536.into()))
        );

        let updated = unset_text(source, "custom_providers.0.name")
            .unwrap()
            .unwrap();
        let data = parse_document(&updated).unwrap();
        assert!(
            get_path(&data, "custom_providers.0.name")
                .unwrap()
                .is_none()
        );
        assert!(
            get_path(&data, "custom_providers.0.models.qwen3.5:4b.context_length")
                .unwrap()
                .is_some()
        );
        assert!(updated.contains("  - models:"), "{updated}");
    }

    #[test]
    fn unset_removes_nested_leaves_and_keeps_comments() {
        let updated = unset_text(COMMENTED, "model.default").unwrap().unwrap();
        assert_comments(&updated);
        let data = parse_document(&updated).unwrap();
        assert!(get_path(&data, "model.default").unwrap().is_none());
        assert_eq!(
            get_path(&data, "model.provider").unwrap(),
            Some(&Value::String("test".into()))
        );
        assert!(unset_text(COMMENTED, "model.missing").unwrap().is_none());
    }

    #[test]
    fn coercion_follows_upstream_rules() {
        assert_eq!(
            coerce_set_value("agent.max_turns", " 42 ", None).unwrap(),
            Value::Number(42.into())
        );
        assert_eq!(
            coerce_set_value("agent.run_budget_seconds", "~", None).unwrap(),
            Value::Null
        );
        assert_eq!(
            coerce_set_value(
                "approvals.mode",
                "off",
                Some(&Value::String("manual".into()))
            )
            .unwrap(),
            Value::String("off".into())
        );
        assert_eq!(
            coerce_set_value(
                "approvals.mode",
                "-5",
                Some(&Value::String("manual".into()))
            )
            .unwrap(),
            Value::String("-5".into())
        );
        assert_eq!(
            coerce_set_value(
                "mcp_servers.example.oauth.client_id",
                "123456789012.98765432109876",
                None
            )
            .unwrap(),
            Value::String("123456789012.98765432109876".into())
        );
    }

    #[test]
    fn merged_config_uses_upstream_defaults_and_user_overrides() {
        let merged = merged_config("model:\n  default: mine\nagent:\n  max_turns: 7\n").unwrap();
        assert_eq!(
            get_path(&merged, "model.default").unwrap(),
            Some(&Value::String("mine".into()))
        );
        assert_eq!(
            get_path(&merged, "agent.max_turns").unwrap(),
            Some(&Value::Number(7.into()))
        );
        assert_eq!(
            get_path(&merged, "terminal.backend").unwrap(),
            Some(&Value::String("local".into()))
        );
    }

    #[test]
    fn an_empty_section_keeps_its_defaults_and_set_replaces_an_empty_flow_root() {
        let merged = merged_config("terminal:\nagent:\n  max_turns: 7\n").unwrap();
        assert_eq!(
            get_path(&merged, "terminal.backend").unwrap(),
            Some(&Value::String("local".into()))
        );
        let edited = set_text("{}\n", "model.default", &Value::String("m".into()), false).unwrap();
        assert!(
            edited.contains("model:") && !edited.contains("{}"),
            "{edited}"
        );
        assert!(
            set_text(
                "{a: 1}\n",
                "model.default",
                &Value::String("m".into()),
                false
            )
            .is_err()
        );
    }

    #[test]
    fn secret_keys_are_masked_unless_raw() {
        assert!(is_secret_key("model.api_key"));
        assert!(!is_secret_key("model.default"));
        assert!(is_secret_key("OPENROUTER_API_KEY"));
        assert_eq!(mask_secret("sk-or-v1-abcdefghijklmnop"), "sk-o...mnop");
        let masked = mask_value(
            &serde_json::json!({"api_key": "sk-or-v1-abcdefghijklmnop", "model": "x"}),
            0,
        );
        assert_eq!(masked["api_key"], "sk-o...mnop");
        assert_eq!(masked["model"], "x");
    }
}

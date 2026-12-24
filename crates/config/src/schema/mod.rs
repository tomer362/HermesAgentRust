//! Typed `config.yaml` schema modelled on upstream `hermes_cli/config.py`.
//!
//! Precedence matches upstream's `load_config`: built-in defaults
//! (`DEFAULT_CONFIG`), then `config.yaml` deep-merged over them, then
//! `${VAR}` / `${env:VAR}` references in string values expanded from the
//! caller-supplied environment (the process environment is never read or
//! mutated here). Unknown keys are ignored, and a value of the wrong type
//! falls back to the default instead of failing, as upstream's consumers do.
//!
//! The section structs live in [`crate::schema_sections`] and are generated
//! from upstream's `DEFAULT_CONFIG` plus the keys that only appear in
//! `cli-config.yaml.example`.

use std::collections::BTreeMap;
use std::io;

use saphyr::{Scalar, Yaml};

pub use crate::schema_sections::{Config, KEYS};
use crate::yaml::{document_for, scalar};

/// A loosely typed YAML value, used for free-form maps and unmodelled leaves.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum Value {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Seq(Vec<Value>),
    Map(BTreeMap<String, Value>),
}

impl Value {
    pub fn as_map(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Self::Map(map) => Some(map),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(text) => Some(text),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_map()?.get(key)
    }

    pub fn is_empty_map(&self) -> bool {
        matches!(self, Self::Map(map) if map.is_empty())
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Bool(flag) => serde_json::Value::Bool(*flag),
            Self::Int(number) => serde_json::Value::Number((*number).into()),
            Self::Float(number) => serde_json::Number::from_f64(*number)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            Self::Str(text) => serde_json::Value::String(text.clone()),
            Self::Seq(items) => serde_json::Value::Array(items.iter().map(Self::to_json).collect()),
            Self::Map(map) => serde_json::Value::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), value.to_json()))
                    .collect(),
            ),
        }
    }

    pub(crate) fn from_json(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(flag) => Self::Bool(*flag),
            serde_json::Value::Number(number) => number
                .as_i64()
                .map(Self::Int)
                .or_else(|| number.as_f64().map(Self::Float))
                .unwrap_or(Self::Null),
            serde_json::Value::String(text) => Self::Str(text.clone()),
            serde_json::Value::Array(items) => {
                Self::Seq(items.iter().map(Self::from_json).collect())
            }
            serde_json::Value::Object(map) => Self::Map(
                map.iter()
                    .map(|(key, value)| (key.clone(), Self::from_json(value)))
                    .collect(),
            ),
        }
    }

    fn from_yaml(node: &Yaml<'_>) -> Self {
        if let Some(items) = node.as_sequence() {
            return Self::Seq(items.iter().map(Self::from_yaml).collect());
        }
        if let Some(map) = node.as_mapping() {
            return Self::Map(
                map.iter()
                    .filter_map(|(key, value)| {
                        let key = match scalar(key)? {
                            Scalar::String(text) => text.to_string(),
                            Scalar::Integer(number) => number.to_string(),
                            Scalar::Boolean(flag) => flag.to_string(),
                            _ => return None,
                        };
                        Some((key, Self::from_yaml(value)))
                    })
                    .collect(),
            );
        }
        match scalar(node) {
            Some(Scalar::Boolean(flag)) => Self::Bool(flag),
            Some(Scalar::Integer(number)) => Self::Int(number),
            Some(Scalar::FloatingPoint(number)) => Self::Float(f64::from(number)),
            Some(Scalar::String(text)) => Self::Str(text.to_string()),
            _ => Self::Null,
        }
    }

    fn expand_env(&mut self, env: &dyn Fn(&str) -> Option<String>) {
        match self {
            Self::Str(text) => *text = expand_refs(text, env),
            Self::Seq(items) => items.iter_mut().for_each(|item| item.expand_env(env)),
            Self::Map(map) => map.values_mut().for_each(|item| item.expand_env(env)),
            _ => {}
        }
    }
}

/// Upstream `_ENV_REF_RE`: `${NAME}` and `${env:NAME}`; anything that does not
/// resolve is left verbatim so callers can detect it.
fn expand_refs(text: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let inner = after[..end].trim();
        let name = match inner.strip_prefix("env:") {
            Some(name) => Some(name.trim()),
            None if starts_with_source_prefix(inner) => None,
            None => Some(inner),
        };
        match name.filter(|name| !name.is_empty()).and_then(env) {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[start..start + 2 + end + 1]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// A non-`env` secret source such as `bitwarden:FOO` (upstream `_is_non_env_secret_ref`).
fn starts_with_source_prefix(inner: &str) -> bool {
    let Some((prefix, _)) = inner.split_once(':') else {
        return false;
    };
    let mut chars = prefix.chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
}

/// Conversion from a [`Value`] node; `None` means "absent or wrong type, use the default".
pub trait FromValue: Sized {
    fn from_value(value: &Value) -> Option<Self>;
}

impl FromValue for Value {
    fn from_value(value: &Value) -> Option<Self> {
        Some(value.clone())
    }
}

impl FromValue for bool {
    fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Bool(flag) => Some(*flag),
            _ => None,
        }
    }
}

impl FromValue for i64 {
    fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Int(number) => Some(*number),
            _ => None,
        }
    }
}

impl FromValue for f64 {
    fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Float(number) => Some(*number),
            Value::Int(number) => Some(*number as f64),
            _ => None,
        }
    }
}

impl FromValue for String {
    fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Str(text) => Some(text.clone()),
            _ => None,
        }
    }
}

impl FromValue for Vec<String> {
    fn from_value(value: &Value) -> Option<Self> {
        let Value::Seq(items) = value else {
            return None;
        };
        Some(
            items
                .iter()
                .filter_map(|item| match item {
                    Value::Str(text) => Some(text.clone()),
                    Value::Int(number) => Some(number.to_string()),
                    _ => None,
                })
                .collect(),
        )
    }
}

impl<T: FromValue> FromValue for Option<T> {
    fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Null => Some(None),
            other => T::from_value(other).map(Some),
        }
    }
}

/// Declare a config section: struct, `Default` (upstream defaults) and a tolerant `FromValue`.
macro_rules! section {
    ($(#[$meta:meta])* $name:ident { $($field:ident : $ty:ty = $default:expr),* $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq)]
        pub struct $name { $(pub $field: $ty,)* }

        impl Default for $name {
            fn default() -> Self {
                Self { $($field: $default,)* }
            }
        }

        impl $crate::schema::FromValue for $name {
            fn from_value(value: &$crate::schema::Value) -> Option<Self> {
                let map = value.as_map()?;
                let defaults = Self::default();
                Some(Self {
                    $($field: map
                        .get(stringify!($field).trim_start_matches("r#"))
                        .and_then(<$ty as $crate::schema::FromValue>::from_value)
                        .unwrap_or(defaults.$field),)*
                })
            }
        }
    };
}
pub(crate) use section;

impl Config {
    /// Parse `config.yaml` text with no environment available (`${VAR}` stays verbatim).
    pub fn parse(document: &str) -> io::Result<Self> {
        Self::parse_with_env(document, &|_| None)
    }

    /// Parse `config.yaml` text; `env` resolves `${VAR}` / `${env:VAR}` references, and the
    /// administrator-managed overlay is applied last (managed values expand against the process
    /// environment only).
    pub fn parse_with_env(
        document: &str,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> io::Result<Self> {
        let user = match document_for(document)? {
            Some(root) => match Value::from_yaml(&root) {
                map @ Value::Map(_) => map,
                _ => Value::Map(BTreeMap::new()),
            },
            None => Value::Map(BTreeMap::new()),
        };
        let mut merged = normalize(user);
        merged.expand_env(env);
        let mut json = merged.to_json();
        crate::managed::apply_managed_overlay(&mut json);
        Ok(Self::from_value(&Value::from_json(&json)).unwrap_or_default())
    }
}

/// Upstream's canonicalisation: a bare-string `model` is the default model name, and a
/// legacy root `max_turns` moves under `agent` unless `agent.max_turns` is already set.
fn normalize(mut root: Value) -> Value {
    let Value::Map(map) = &mut root else {
        return root;
    };
    if let Some(Value::Str(name)) = map.get("model") {
        let default = Value::Map(BTreeMap::from([(
            "default".to_owned(),
            Value::Str(name.clone()),
        )]));
        map.insert("model".to_owned(), default);
    }
    let Some(legacy) = map.remove("max_turns") else {
        return root;
    };
    let agent = map
        .entry("agent".to_owned())
        .or_insert_with(|| Value::Map(BTreeMap::new()));
    if let Value::Map(agent) = agent {
        agent.entry("max_turns".to_owned()).or_insert(legacy);
    } else if matches!(agent, Value::Null) {
        *agent = Value::Map(BTreeMap::from([("max_turns".to_owned(), legacy)]));
    }
    root
}

section! {
    /// The `model` section. Upstream accepts a bare string (the default model name) or a mapping.
    ModelSection {
        default: String = String::new(),
        provider: String = String::new(),
        base_url: String = String::new(),
        api_key: String = String::new(),
        context_length: Option<i64> = None,
        default_headers: Value = Value::Null,
        extra_headers: Value = Value::Null,
        ollama_num_ctx: Option<i64> = None,
        session_affinity_header: String = String::new(),
        streaming: Option<bool> = None,
        max_tokens: Option<i64> = None,
        persist_switch_by_default: bool = false,
        providers: Value = Value::Null,
        entra: Value = Value::Null,
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        key_env: Option<String> = None,
        api_key_env: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

#[cfg(test)]
mod tests;

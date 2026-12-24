//! Bounded `browser_exec` helper-script parser, expression evaluator, workspace session
//! manifest, and native screenshot preparation.
//!
//! Mirrors the bounded parts of upstream `tools/browser_use_cli.py`: the line-oriented helper
//! surface stays intentionally small (no embedded Python), but supports allowlisted `import`
//! statements, simple variable assignments/expressions, per-session target persistence across
//! processes via a workspace manifest, and screenshot downscaling/base64 attachment using the
//! crate's pure-Rust image codec.

use std::collections::HashMap;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::image_codec;

pub const SESSION_MANIFEST_NAME: &str = ".hermes-session.json";
pub const DEFAULT_SCREENSHOT_MAX_DIMENSION: u32 = 1456;
pub const DEFAULT_SCREENSHOT_DATA_URL_BUDGET: usize = 1_400_000;

/// Pure stdlib imports accepted as bounded no-ops in the helper interpreter. Unknown modules are
/// refused with an actionable error rather than silently ignored.
const ALLOWED_IMPORTS: &[&str] = &[
    "json",
    "math",
    "re",
    "time",
    "datetime",
    "base64",
    "hashlib",
    "urllib.parse",
    "collections",
    "itertools",
    "typing",
];

#[derive(Clone, Debug, PartialEq)]
pub enum Arg {
    Value(Value),
    Keyword(String, Value),
}

/// A helper call `name(args)` at the top level of a line.
pub fn parse_call(statement: &str) -> Option<(String, &str)> {
    let open = statement.find('(')?;
    let name = statement[..open].trim();
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let rest = statement[open + 1..].trim_end();
    let inner = rest.strip_suffix(')')?;
    Some((name.to_owned(), inner))
}

/// A top-level simple assignment `name = expression` (rejecting `==` and comparisons).
pub fn split_assignment(line: &str) -> Option<(&str, &str)> {
    let (name, rest) = split_top_level_once(line, '=')?;
    let name = name.trim();
    if name.is_empty()
        || !name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let rhs = rest.trim();
    if rhs.starts_with('=') || rhs.is_empty() {
        return None;
    }
    Some((name, rhs))
}

fn split_top_level_once(text: &str, delimiter: char) -> Option<(&str, &str)> {
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut depth = 0i32;
    for (index, character) in text.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if quote.is_some() && character == '\\' {
            escape = true;
            continue;
        }
        if let Some(active) = quote {
            if character == active {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' | '`' => quote = Some(character),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            _ if character == delimiter && depth == 0 => {
                return Some((&text[..index], &text[index + character.len_utf8()..]));
            }
            _ => {}
        }
    }
    None
}

/// Split a comma-separated argument list at top level (quotes/brackets aware).
pub fn split_arguments(raw: &str) -> Vec<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut depth = 0i32;
    for character in raw.chars() {
        if escape {
            current.push(character);
            escape = false;
            continue;
        }
        if quote.is_some() && character == '\\' {
            current.push(character);
            escape = true;
            continue;
        }
        if let Some(active) = quote {
            current.push(character);
            if character == active {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' | '`' => {
                quote = Some(if character == '`' { '"' } else { character });
                current.push(character);
            }
            '(' | '[' | '{' => {
                depth += 1;
                current.push(character);
            }
            ')' | ']' | '}' => {
                depth -= 1;
                current.push(character);
            }
            ',' if depth == 0 => parts.push(std::mem::take(&mut current)),
            _ => current.push(character),
        }
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    parts
}

pub fn parse_args(raw: &str) -> Result<Vec<Arg>, String> {
    parse_args_with_vars(raw, &HashMap::new())
}

pub fn parse_args_with_vars(raw: &str, vars: &HashMap<String, Value>) -> Result<Vec<Arg>, String> {
    split_arguments(raw)
        .into_iter()
        .map(|part| {
            let part = part.trim();
            let keyword = part
                .split_once('=')
                .filter(|(key, _)| {
                    let key = key.trim();
                    !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                })
                .filter(|(_, value)| !value.starts_with('='));
            if let Some((key, value)) = keyword {
                return Ok(Arg::Keyword(
                    key.trim().to_owned(),
                    parse_value_with_vars(value.trim(), vars)?,
                ));
            }
            Ok(Arg::Value(parse_value_with_vars(part, vars)?))
        })
        .collect()
}

pub fn parse_value(raw: &str) -> Result<Value, String> {
    parse_value_with_vars(raw, &HashMap::new())
}

pub fn parse_value_with_vars(raw: &str, vars: &HashMap<String, Value>) -> Result<Value, String> {
    evaluate_expression(raw, vars)
}

/// Bounded expression evaluator: literals, variables, `len`/`str`/`int`, and top-level
/// `+ - * / %` arithmetic/string concatenation. Anything Python-specific beyond this fails with
/// a clear bounded-interpreter error.
pub fn evaluate_expression(raw: &str, vars: &HashMap<String, Value>) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Empty expression".to_owned());
    }
    for precedence in [&["+", "-"][..], &["*", "/", "%"][..]] {
        if let Some((left, op, right)) = split_lowest_binary(trimmed, &precedence) {
            let left = evaluate_expression(left, vars)?;
            let right = evaluate_expression(right, vars)?;
            return apply_binary(&left, op, &right);
        }
    }
    if let Some(inner) = strip_call(trimmed, "len") {
        let value = evaluate_expression(inner, vars)?;
        let len = match value {
            Value::String(text) => text.chars().count(),
            Value::Array(items) => items.len(),
            Value::Object(map) => map.len(),
            other => {
                return Err(format!(
                    "len() expects a string, list or dict, got {}",
                    type_name(&other)
                ));
            }
        };
        return Ok(json!(len));
    }
    if let Some(inner) = strip_call(trimmed, "str") {
        let value = evaluate_expression(inner, vars)?;
        return Ok(Value::String(match value {
            Value::String(text) => text,
            other => other.to_string(),
        }));
    }
    if let Some(inner) = strip_call(trimmed, "int") {
        let value = evaluate_expression(inner, vars)?;
        let parsed = match value {
            Value::Number(number) => number
                .as_i64()
                .or_else(|| number.as_f64().map(|f| f as i64)),
            Value::String(text) => text.trim().parse::<i64>().ok(),
            Value::Bool(flag) => Some(i64::from(flag)),
            _ => None,
        };
        return parsed
            .map(|number| json!(number))
            .ok_or_else(|| "int() could not convert value".to_owned());
    }
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('`') && trimmed.ends_with('`')))
    {
        let quote = trimmed.chars().next().unwrap_or('"');
        let inner = &trimmed[1..trimmed.len() - 1];
        if quote == '"' {
            return serde_json::from_str::<String>(trimmed)
                .map(Value::String)
                .map_err(|_| "Invalid double-quoted string argument".to_owned());
        }
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(character) = chars.next() {
            if character == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(character);
            }
        }
        return Ok(Value::String(out));
    }
    match trimmed {
        "true" | "True" => return Ok(Value::Bool(true)),
        "false" | "False" => return Ok(Value::Bool(false)),
        "None" | "null" | "nil" => return Ok(Value::Null),
        _ => {}
    }
    if let Ok(number) = trimmed.parse::<i64>() {
        return Ok(json!(number));
    }
    if let Ok(number) = trimmed.parse::<f64>() {
        return Ok(json!(number));
    }
    if let Some(value) = vars.get(trimmed) {
        return Ok(value.clone());
    }
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        let normalized = trimmed.replace('\'', "\"");
        if let Ok(value) = serde_json::from_str::<Value>(&normalized) {
            return Ok(value);
        }
    }
    Err(format!(
        "Unsupported argument literal/expression: {trimmed}. Bounded helpers accept literals, variables, len/str/int and + - * / %."
    ))
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "None",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn strip_call<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let rest = text.trim().strip_prefix(name)?.trim_start();
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    Some(inner.trim())
}

/// Find the rightmost top-level binary operator (left-associative) in `operators`.
fn split_lowest_binary<'a>(
    text: &'a str,
    operators: &[&str],
) -> Option<(&'a str, &'a str, &'a str)> {
    let bytes = text.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escape = false;
    let mut depth = 0i32;
    let mut found: Option<(usize, usize)> = None;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if escape {
            escape = false;
            index += 1;
            continue;
        }
        if quote.is_some() && byte == b'\\' {
            escape = true;
            index += 1;
            continue;
        }
        if let Some(active) = quote {
            if byte == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' | b'`' => quote = Some(byte),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ if depth == 0 => {
                for operator in operators {
                    let op = operator.as_bytes();
                    if bytes[index..].starts_with(op) {
                        // Ignore unary signs at the start or after another operator/open bracket.
                        let previous = text[..index].trim_end().chars().last();
                        let unary = matches!(
                            previous,
                            None | Some('(' | '[' | '{' | ',' | '+' | '-' | '*' | '/' | '%')
                        );
                        let doubled = (operator == &"*" || operator == &"/")
                            && bytes.get(index + 1) == Some(&op[0]);
                        if !unary && !doubled {
                            found = Some((index, index + op.len()));
                        }
                    }
                }
            }
            _ => {}
        }
        index += 1;
    }
    found.map(|(start, end)| (&text[..start], &text[start..end], &text[end..]))
}

fn apply_binary(left: &Value, op: &str, right: &Value) -> Result<Value, String> {
    if op == "+" && (left.is_string() || right.is_string()) {
        let text = |value: &Value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        return Ok(Value::String(format!("{}{}", text(left), text(right))));
    }
    if op == "+"
        && let (Some(a), Some(b)) = (left.as_i64(), right.as_i64())
    {
        return Ok(json!(a + b));
    }
    let number = |value: &Value| value.as_f64();
    let (Some(a), Some(b)) = (number(left), number(right)) else {
        return Err(format!(
            "operator {op} expects numbers (or strings for +), got {} and {}",
            type_name(left),
            type_name(right)
        ));
    };
    let result = match op {
        "+" => a + b,
        "-" => a - b,
        "*" => a * b,
        "/" => {
            if b == 0.0 {
                return Err("division by zero".to_owned());
            }
            a / b
        }
        "%" => {
            if b == 0.0 {
                return Err("division by zero".to_owned());
            }
            a % b
        }
        _ => return Err(format!("unsupported operator {op}")),
    };
    if result.fract() == 0.0 && result.abs() <= i64::MAX as f64 {
        return Ok(json!(result as i64));
    }
    Ok(json!(result))
}

pub fn string_arg(args: &[Arg], index: usize, error: &str) -> Result<String, String> {
    match args.get(index) {
        Some(Arg::Value(Value::String(text))) => Ok(text.clone()),
        _ => Err(error.to_owned()),
    }
}

pub fn number_arg(args: &[Arg], index: usize, error: &str) -> Result<f64, String> {
    match args.get(index) {
        Some(Arg::Value(Value::Number(number))) => number.as_f64().ok_or_else(|| error.to_owned()),
        _ => Err(error.to_owned()),
    }
}

/// Handle a bounded `import`/`from ... import` statement. Allowed modules are accepted as
/// no-ops (the bounded helper runtime does not execute Python); anything else is refused.
pub fn handle_import(line: &str) -> Result<bool, String> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("import ") {
        let modules = rest
            .split(',')
            .filter_map(|part| part.trim().split_whitespace().next())
            .filter(|module| !module.is_empty());
        let mut saw_any = false;
        for module in modules {
            saw_any = true;
            check_import_allowed(module)?;
        }
        if !saw_any {
            return Err("import requires a module name".to_owned());
        }
        return Ok(true);
    }
    if let Some(rest) = trimmed.strip_prefix("from ") {
        let Some((module, names)) = split_top_level_once(rest, ' ') else {
            return Err("from-import requires `from module import name`".to_owned());
        };
        let module = module.trim();
        check_import_allowed(module)?;
        if !names.trim_start().starts_with("import ") {
            return Err("from-import requires `from module import name`".to_owned());
        }
        return Ok(true);
    }
    Ok(false)
}

fn check_import_allowed(module: &str) -> Result<(), String> {
    let base = module.split('.').next().unwrap_or(module);
    if ALLOWED_IMPORTS
        .iter()
        .any(|allowed| *allowed == module || *allowed == base)
    {
        Ok(())
    } else {
        Err(format!(
            "Unsupported import {module:?} in browser_exec helper script. Allowed modules: {}",
            ALLOWED_IMPORTS.join(", ")
        ))
    }
}

/// Workspace manifest persisting the active CDP target across `Browser` instances/processes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionManifest {
    pub session: String,
    pub target_id: String,
}

pub fn load_session_target(workspace: &Path) -> Option<String> {
    let text = std::fs::read_to_string(workspace.join(SESSION_MANIFEST_NAME)).ok()?;
    let manifest: SessionManifest = serde_json::from_str(&text).ok()?;
    (!manifest.target_id.trim().is_empty()).then_some(manifest.target_id)
}

pub fn save_session_target(workspace: &Path, session: &str, target_id: &str) -> Result<(), String> {
    std::fs::create_dir_all(workspace).map_err(|error| error.to_string())?;
    let manifest = SessionManifest {
        session: session.to_owned(),
        target_id: target_id.to_owned(),
    };
    let rendered = serde_json::to_string_pretty(&manifest).map_err(|error| error.to_string())?;
    let temporary = workspace.join(format!("{SESSION_MANIFEST_NAME}.tmp"));
    let final_path = workspace.join(SESSION_MANIFEST_NAME);
    std::fs::write(&temporary, rendered).map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, &final_path).map_err(|error| error.to_string())
}

/// Result of preparing a screenshot for storage and optional native attachment.
#[derive(Clone, Debug)]
pub struct ScreenshotPrep {
    pub bytes: Vec<u8>,
    pub resized: bool,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub data_url: Option<String>,
}

/// Decode/resize an image through the crate's pure-Rust codec. Undecodable bytes pass through
/// unchanged without failing the helper; `attach` only emits a data URL when decoding succeeded.
pub fn prepare_screenshot(
    bytes: &[u8],
    attach: bool,
    max_dimension: Option<u32>,
) -> ScreenshotPrep {
    let max_dimension = max_dimension
        .map(|value| value.clamp(64, 8192))
        .unwrap_or(DEFAULT_SCREENSHOT_MAX_DIMENSION);
    let Ok((original, _)) = image_codec::decode_image(bytes) else {
        return ScreenshotPrep {
            bytes: bytes.to_vec(),
            resized: false,
            width: None,
            height: None,
            data_url: None,
        };
    };
    let mut current = match original.thumbnail(max_dimension) {
        Ok(image) => image,
        Err(_) => original.clone(),
    };
    let mut encoded = match image_codec::encode_png(&current) {
        Ok(bytes) => bytes,
        Err(_) => bytes.to_vec(),
    };
    for _ in 0..5 {
        if (encoded.len() * 4) / 3 + 100 <= DEFAULT_SCREENSHOT_DATA_URL_BUDGET {
            break;
        }
        let width = (current.width() / 2).max(1);
        let height = (current.height() / 2).max(1);
        match current.resize(width, height).and_then(|image| {
            let bytes = image_codec::encode_png(&image)?;
            Ok((image, bytes))
        }) {
            Ok((image, next)) => {
                current = image;
                encoded = next;
            }
            Err(_) => break,
        }
    }
    let resized = current.width() != original.width() || current.height() != original.height();
    let data_url = attach.then(|| format!("data:image/png;base64,{}", BASE64.encode(&encoded)));
    ScreenshotPrep {
        bytes: encoded,
        resized,
        width: Some(current.width()),
        height: Some(current.height()),
        data_url,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_supports_variables_expressions_and_bounded_imports() {
        let mut vars = HashMap::new();
        vars.insert("base".to_owned(), json!("https://example.com"));
        let args =
            parse_args_with_vars("base + \"/a,b\", count=len(base), n=1 + 2 * 3", &vars).unwrap();
        assert_eq!(
            string_arg(&args, 0, "x").unwrap(),
            "https://example.com/a,b"
        );
        match &args[1] {
            Arg::Keyword(key, value) if key == "count" => assert_eq!(value, &json!(19)),
            other => panic!("unexpected {other:?}"),
        }
        match &args[2] {
            Arg::Keyword(key, value) if key == "n" => assert_eq!(value, &json!(7)),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            split_assignment("target = \"abc\""),
            Some(("target", "\"abc\""))
        );
        assert!(split_assignment("a == b").is_none());
        assert!(handle_import("import json").unwrap());
        assert!(handle_import("from urllib.parse import urlparse").unwrap());
        assert!(handle_import("import socket").is_err());
    }

    #[test]
    fn session_manifest_roundtrips_and_screenshot_resize_attaches() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        save_session_target(&workspace, "s1", "target-1").unwrap();
        assert_eq!(load_session_target(&workspace).as_deref(), Some("target-1"));
        let manifest: SessionManifest = serde_json::from_str(
            &std::fs::read_to_string(workspace.join(SESSION_MANIFEST_NAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest.session, "s1");

        let wide = image_codec::RgbaImage::solid(200, 100, [10, 20, 30, 255]).unwrap();
        let png = image_codec::encode_png(&wide).unwrap();
        let prep = prepare_screenshot(&png, true, Some(64));
        assert!(prep.resized);
        assert_eq!((prep.width, prep.height), (Some(64), Some(32)));
        assert!(
            prep.data_url
                .as_deref()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        let passthrough = prepare_screenshot(b"not-a-png", true, Some(64));
        assert_eq!(passthrough.bytes, b"not-a-png");
        assert!(passthrough.data_url.is_none());
    }
}

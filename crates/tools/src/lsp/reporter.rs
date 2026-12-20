//! Format LSP diagnostics for tool output, ported from
//! `agent/lsp/reporter.py` and `agent/compression_marker.py::elide`.

use serde_json::Value;

pub const SEVERITY_NAMES: [(i64, &str); 4] = [(1, "ERROR"), (2, "WARN"), (3, "INFO"), (4, "HINT")];
pub const DEFAULT_SEVERITY: i64 = 1;
pub const MAX_PER_FILE: usize = 20;
pub const MAX_TOTAL_CHARS: usize = 4000;
pub const MAX_MESSAGE_CHARS: usize = 300;
pub const MAX_CODE_CHARS: usize = 80;
pub const MAX_SOURCE_CHARS: usize = 80;

const COMPRESSION_MARKER_PREFIX: &str = "⟪HERMES-CONTEXT-COMPRESSION:";
const ELISION_MARKER_TEMPLATE: &str = "⟪HERMES-CONTEXT-COMPRESSION: {omitted} of {total} chars omitted here by Hermes's context compressor.⟫";

fn grouped_integer(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The elision marker (first sentence of the compression marker).
pub fn elision_marker(omitted: usize, total: usize) -> String {
    ELISION_MARKER_TEMPLATE
        .replace("{omitted}", &grouped_integer(omitted))
        .replace("{total}", &grouped_integer(total))
}

/// Upstream `elide`: cap to `limit` chars (Unicode scalar values, as Python
/// `len(str)` does), keeping a non-imitable marker with counts.
pub fn truncate(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_owned();
    }
    let marker_at_full = elision_marker(total, total);
    let marker_len = marker_at_full.chars().count();
    if limit <= marker_len {
        return marker_at_full;
    }
    let head_len = limit - marker_len;
    let kept: String = text.chars().take(head_len).collect();
    let kept = kept.trim_end();
    let kept_len = kept.chars().count();
    format!("{kept}{}", elision_marker(total - kept_len, total))
}

fn value_to_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(other) => other.to_string(),
    }
}

fn sanitize_field(value: Option<&Value>, limit: usize) -> String {
    let raw = value_to_text(value).replace(['\r', '\n'], " ");
    let cleaned: String = raw
        .chars()
        .filter(|ch| *ch == ' ' || !ch.is_control())
        .collect();
    let trimmed = cleaned.trim();
    let capped: String = trimmed.chars().take(limit).collect();
    capped
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_attribute(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

fn severity(diag: &Value) -> i64 {
    match diag.get("severity").and_then(Value::as_i64) {
        Some(0) | None => 1,
        Some(value) => value,
    }
}

fn start_position(diag: &Value) -> (i64, i64) {
    let start = diag
        .get("range")
        .and_then(|range| range.get("start"))
        .and_then(Value::as_object);
    let line = start
        .and_then(|object| object.get("line"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let character = start
        .and_then(|object| object.get("character"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    (line + 1, character + 1)
}

/// One-line representation of a single diagnostic (fields sanitized).
pub fn format_diagnostic(diag: &Value) -> String {
    let severity = severity(diag);
    let name = SEVERITY_NAMES
        .iter()
        .find_map(|(code, label)| (*code == severity).then_some(*label))
        .unwrap_or("ERROR");
    let (line, column) = start_position(diag);
    let message = sanitize_field(diag.get("message"), MAX_MESSAGE_CHARS);
    let code = sanitize_field(diag.get("code"), MAX_CODE_CHARS);
    let source = sanitize_field(diag.get("source"), MAX_SOURCE_CHARS);
    let code_part = if code.is_empty() {
        String::new()
    } else {
        format!(" [{code}]")
    };
    let source_part = if source.is_empty() {
        String::new()
    } else {
        format!(" ({source})")
    };
    format!("{name} [{line}:{column}] {message}{code_part}{source_part}")
}

/// Build a `<diagnostics file=...>` block; empty when nothing passes the
/// severity filter.
pub fn report_for_file(file_path: &str, diagnostics: &[Value]) -> String {
    let filtered: Vec<&Value> = diagnostics
        .iter()
        .filter(|diag| severity(diag) == DEFAULT_SEVERITY)
        .collect();
    if filtered.is_empty() {
        return String::new();
    }
    let mut body = filtered
        .iter()
        .take(MAX_PER_FILE)
        .map(|diag| format_diagnostic(diag))
        .collect::<Vec<_>>()
        .join("\n");
    if filtered.len() > MAX_PER_FILE {
        body.push_str(&format!("\n... and {} more", filtered.len() - MAX_PER_FILE));
    }
    let safe_path = escape_attribute(file_path);
    format!("<diagnostics file=\"{safe_path}\">\n{body}\n</diagnostics>")
}

/// Header + report, capped at `MAX_TOTAL_CHARS`.
pub fn format_lsp_block(file_path: &str, diagnostics: &[Value], header: &str) -> String {
    let block = report_for_file(file_path, diagnostics);
    if block.is_empty() {
        return String::new();
    }
    truncate(&format!("{header}{block}"), MAX_TOTAL_CHARS)
}

#[allow(dead_code)]
pub fn marker_prefix() -> &'static str {
    COMPRESSION_MARKER_PREFIX
}

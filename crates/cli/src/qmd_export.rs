//! Markdown/QMD session export (`sessions export --format md|qmd`).
//!
//! Ports `hermes_cli/session_export_md.py`: YAML frontmatter, a titled message transcript and an
//! export-verification section whose SHA256 covers the body with the digest line set to `pending`.
//! `md` and `qmd` share one renderer and differ only in the `format:` field and the file extension,
//! as upstream. `verify` re-checks that digest and the identity lines so
//! `sessions export --delete-after-verified` deletes only a verified file. Compression-lineage
//! exports are not ported (the Rust store keeps no compression lineage).

use hermes_contracts::Message;
use hermes_sqlite::SessionExportMetadata;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::save_transcript::redact_value;

const EXPORTER_VERSION: &str = "hermes sessions export (md/qmd) v1";
const SHA_PLACEHOLDER: &str = "__SHA256_PLACEHOLDER__";

/// Upstream `_iso_timestamp`: UTC, microseconds only when non-zero, `Z` suffix; empty when unset.
fn iso(stamp: Option<f64>) -> String {
    let Some(stamp) = stamp.filter(|stamp| stamp.is_finite()) else {
        return String::new();
    };
    let micros = (stamp.fract() * 1_000_000.0).round() as i64;
    let (seconds, micros) = if micros >= 1_000_000 {
        (stamp.floor() as i64 + 1, 0)
    } else {
        (stamp.floor() as i64, micros)
    };
    let Some(instant) = chrono::DateTime::from_timestamp(seconds, 0) else {
        return stamp.to_string();
    };
    let base = instant.format("%Y-%m-%dT%H:%M:%S");
    if micros == 0 {
        format!("{base}Z")
    } else {
        format!("{base}.{micros:06}Z")
    }
}

fn frontmatter_line(key: &str, value: Value) -> String {
    let shown = match value {
        Value::String(text) => serde_json::to_string(&text).unwrap_or_default(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(&value).unwrap_or_default(),
        Value::Null => "null".to_owned(),
    };
    format!("{key}: {shown}")
}

fn json_block(value: &Value) -> String {
    format!(
        "```json\n{}\n```",
        serde_json::to_string_pretty(value).unwrap_or_default()
    )
}

/// One message as `(role, tool name, content, tool_calls)`, with the tool name of a tool result
/// recovered from the call that produced it.
struct Row {
    role: &'static str,
    name: Option<String>,
    content: Option<String>,
    tool_calls: Option<Value>,
}

fn rows(messages: &[Message]) -> Vec<Row> {
    let mut call_names = std::collections::HashMap::new();
    let mut rows = Vec::new();
    for message in messages {
        match message {
            Message::User { content } => rows.push(Row {
                role: "user",
                name: None,
                content: Some(content.clone()),
                tool_calls: None,
            }),
            Message::Assistant { content, .. } => rows.push(Row {
                role: "assistant",
                name: None,
                content: Some(content.clone()),
                tool_calls: None,
            }),
            Message::AssistantToolCalls { calls, content, .. } => {
                for call in calls {
                    call_names.insert(call.id.clone(), call.name.clone());
                }
                let wire = calls
                    .iter()
                    .map(|call| {
                        json!({
                            "id": call.id,
                            "type": "function",
                            "function": {
                                "name": call.name,
                                "arguments": serde_json::to_string(&call.arguments).unwrap_or_default(),
                            },
                        })
                    })
                    .collect::<Vec<_>>();
                rows.push(Row {
                    role: "assistant",
                    name: None,
                    content: content.clone(),
                    tool_calls: Some(Value::Array(wire)),
                });
            }
            Message::Tool {
                tool_call_id,
                content,
                ..
            } => rows.push(Row {
                role: "tool",
                name: call_names.get(tool_call_id).cloned(),
                content: Some(content.clone()),
                tool_calls: None,
            }),
        }
    }
    rows
}

/// Upstream `_render_messages`.
fn render_messages(rows: &[Row], redact: bool) -> String {
    if rows.is_empty() {
        return "## Messages\n\n_No messages in this session._\n".to_owned();
    }
    let mut parts = vec!["## Messages\n".to_owned()];
    for row in rows {
        let label = match (row.role, row.name.as_deref()) {
            ("tool", Some(name)) if !name.is_empty() => format!("Tool \u{2014} {name}"),
            (role, _) => {
                let mut chars = role.chars();
                chars
                    .next()
                    .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                    .unwrap_or_default()
            }
        };
        parts.push(format!("### {label}\n"));
        if let Some(content) = row.content.as_deref() {
            let text = redact_text(content.to_owned(), redact);
            let rendered = text.trim_end();
            if !rendered.is_empty() {
                parts.push(format!("{rendered}\n"));
            }
        }
        if let Some(calls) = &row.tool_calls {
            let mut calls = calls.clone();
            if redact {
                redact_value(&mut calls);
            }
            parts.push(format!("\n\n## Tool calls\n\n{}\n", json_block(&calls)));
        }
        parts.push(String::new());
    }
    parts.join("\n").trim_end().to_owned() + "\n"
}

/// Verify a rendered export against its digest marker and identity lines.
pub fn verify(text: &str, session_id: &str, message_count: usize) -> Result<(), String> {
    let prefix = "- SHA256 of exported body: `";
    let start = text.find(prefix).ok_or("sha256 marker missing")? + prefix.len();
    let end = text[start..].find('`').ok_or("sha256 marker malformed")? + start;
    let recorded = &text[start..end];
    if !text.contains(&format!("- Session id: `{session_id}`")) {
        return Err("session id mismatch".to_owned());
    }
    if !text.contains(&format!("- Exported messages: `{message_count}`")) {
        return Err("message count mismatch".to_owned());
    }
    let pending = format!("{}{}{}", &text[..start], "pending", &text[end..]);
    let digest = Sha256::digest(pending.as_bytes());
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    if hex != recorded {
        return Err("sha256 mismatch".to_owned());
    }
    Ok(())
}

/// Redact one metadata string with the native redactor when `--redact` is on.
fn redact_text(text: String, redact: bool) -> String {
    if !redact {
        return text;
    }
    let mut value = Value::String(text);
    redact_value(&mut value);
    value.as_str().unwrap_or_default().to_owned()
}

/// Render one session as Markdown/QMD with frontmatter and a verification digest (`fmt` is `md`
/// or `qmd`).
pub fn render(
    messages: &[Message],
    session_id: &str,
    metadata: Option<&SessionExportMetadata>,
    redact: bool,
    fmt: &str,
) -> String {
    let stored_count = metadata.map(|metadata| metadata.message_count as usize);
    let metadata_or_default = metadata.cloned().unwrap_or_default();
    let metadata = &metadata_or_default;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    let exported_at = iso(Some(now));
    let session_id = redact_text(session_id.to_owned(), redact);
    let title_field = metadata
        .title
        .clone()
        .filter(|title| !title.is_empty())
        .map(|value| redact_text(value, redact));
    let title = title_field.clone().unwrap_or_else(|| session_id.clone());
    let source = metadata
        .source
        .clone()
        .filter(|value| !value.is_empty())
        .map(|value| redact_text(value, redact));
    let model = metadata
        .model
        .clone()
        .map(|value| redact_text(value, redact));
    let provider = metadata
        .provider
        .clone()
        .map(|value| redact_text(value, redact));
    let cwd = metadata
        .cwd
        .clone()
        .filter(|value| !value.is_empty())
        .map(|value| redact_text(value, redact));
    let rows = rows(messages);
    let exported_count = rows.len();
    let fields = [
        ("session_id", Value::String(session_id.clone())),
        (
            "title",
            title_field.map(Value::String).unwrap_or(Value::Null),
        ),
        (
            "source",
            source.clone().map(Value::String).unwrap_or(Value::Null),
        ),
        ("created_at", Value::String(iso(metadata.started_at))),
        (
            "updated_at",
            Value::String(iso(metadata.last_active.or(metadata.ended_at))),
        ),
        ("ended_at", Value::String(iso(metadata.ended_at))),
        ("model", model.map(Value::String).unwrap_or(Value::Null)),
        (
            "provider",
            provider.map(Value::String).unwrap_or(Value::Null),
        ),
        ("cwd", cwd.clone().map(Value::String).unwrap_or(Value::Null)),
        ("archived", Value::Bool(metadata.archived)),
        ("message_count", json!(exported_count)),
        ("tool_call_count", json!(metadata.tool_call_count)),
        ("format", Value::String(fmt.to_owned())),
        ("exported_at", Value::String(exported_at.clone())),
        ("exporter", Value::String(EXPORTER_VERSION.to_owned())),
    ];
    let mut frontmatter = vec!["---".to_owned()];
    for (key, value) in fields {
        frontmatter.push(frontmatter_line(key, value));
    }
    frontmatter.push("---".to_owned());
    frontmatter.push(String::new());
    let source_db_count = stored_count.unwrap_or(exported_count);
    let mut parts = vec![
        frontmatter.join("\n"),
        format!("# {title}\n"),
        format!("Session ID: `{session_id}`\n"),
    ];
    if let Some(source) = &source {
        parts.push(format!("Source: `{source}`\n"));
    }
    if let Some(cwd) = &cwd {
        parts.push(format!("Working directory: `{cwd}`\n"));
    }
    parts.push(render_messages(&rows, redact));
    parts.push("## Export verification\n".to_owned());
    parts.push(format!("- Session id: `{session_id}`"));
    parts.push(format!("- Exported messages: `{exported_count}`"));
    parts.push(format!(
        "- Source DB message count at export: `{source_db_count}`"
    ));
    parts.push(format!("- Exported at: `{exported_at}`"));
    parts.push(format!("- SHA256 of exported body: `{SHA_PLACEHOLDER}`"));
    let body = parts.join("\n").trim_end().to_owned() + "\n";
    let pending = body.replace(SHA_PLACEHOLDER, "pending");
    let digest = Sha256::digest(pending.as_bytes());
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    body.replace(SHA_PLACEHOLDER, &hex)
}

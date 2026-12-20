//! Explicit `/save` export for the current interactive session.
//!
//! Mirrors `hermes_cli/session_export.py` (`SAVE_USAGE`, `normalize_save_format`,
//! `render_session_for_save`), `session_export_md.py` (`redact_session_data`, Markdown metadata)
//! and `session_export_html.py` for the session snapshot.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, TimeZone, Utc};
use hermes_contracts::SessionId;
use hermes_runtime::Session;
use serde_json::{Map, Value, json};

const USAGE: &str = "/save — export the current session to a file\nUsage: /save <format> [filename] [redact]\n\nFormats:\n  json    full session snapshot (canonical export shape)\n  md      readable Markdown transcript\n  html    standalone single-file HTML page (shareable, no dependencies)\n\nOptions:\n  filename   optional output name/path (default: auto-named;\n             CLI saves under ~/.hermes/sessions/saved/)\n  redact     scrub API keys, tokens, and credentials before writing\n\nExamples:\n  /save json\n  /save html\n  /save md notes.md\n  /save html session.html redact";
const MAX_MESSAGES: usize = 10_000;
const MAX_EXPORT_BYTES: usize = 16 * 1024 * 1024;

pub fn usage() -> &'static str {
    USAGE
}

pub enum SaveResult {
    Usage,
    InvalidFormat(String),
    Empty,
    Saved(PathBuf),
}

pub async fn save(
    session: &dyn Session,
    root: &Path,
    args: &str,
    current_model: Option<&str>,
    current_provider: Option<&str>,
) -> Result<SaveResult> {
    let mut parts: Vec<&str> = args.split_whitespace().collect();
    if parts.is_empty() {
        return Ok(SaveResult::Usage);
    }
    let redact = parts
        .last()
        .is_some_and(|part| matches!(part.to_ascii_lowercase().as_str(), "redact" | "--redact"));
    if redact {
        parts.pop();
    }
    if parts.is_empty() || parts.len() > 2 {
        return Ok(SaveResult::Usage);
    }
    let token = parts[0].to_ascii_lowercase();
    let format = match token.as_str() {
        "json" | "snapshot" => "json",
        "md" | "markdown" => "md",
        "html" => "html",
        other => {
            return Ok(SaveResult::InvalidFormat(format!(
                "Unknown format '{other}' — expected one of: json, md, html"
            )));
        }
    };
    let metadata = hermes_sqlite::session_export_metadata(root.to_path_buf(), session.id().clone())
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let stored_rows =
        hermes_sqlite::session_export_messages(root.to_path_buf(), session.id().clone())
            .await
            .unwrap_or_default();
    let fallback_messages = if stored_rows.is_empty() {
        session.load().await.map_err(anyhow::Error::from_boxed)?
    } else {
        Vec::new()
    };
    if stored_rows.is_empty() && fallback_messages.is_empty() {
        return Ok(SaveResult::Empty);
    }
    ensure!(
        stored_rows.len() + fallback_messages.len() <= MAX_MESSAGES,
        "transcript has {} messages; /save is limited to {MAX_MESSAGES}",
        stored_rows.len() + fallback_messages.len()
    );
    let mut snapshot = build_snapshot(
        session.id(),
        &metadata,
        &stored_rows,
        &fallback_messages,
        current_model,
        current_provider,
    );
    let content = render(&mut snapshot, format, redact)?;
    ensure!(
        content.len() <= MAX_EXPORT_BYTES,
        "rendered export exceeds the 16 MiB /save limit"
    );
    let (path, create_parent) = if let Some(name) = parts.get(1) {
        let path = PathBuf::from(name);
        if path.as_os_str().is_empty() || path.file_name().is_none() {
            bail!("invalid output path");
        }
        (path, false)
    } else {
        let dir = root.join("sessions/saved");
        (default_path(&dir, session.id().as_str(), format), true)
    };
    let bytes = content.into_bytes();
    let write_path = path.clone();
    tokio::task::spawn_blocking(move || {
        if create_parent && let Some(parent) = write_path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        write_new(&write_path, &bytes)
    })
    .await
    .context("join transcript export writer")??;
    Ok(SaveResult::Saved(path))
}

fn build_snapshot(
    id: &SessionId,
    metadata: &hermes_sqlite::SessionExportMetadata,
    rows: &[hermes_sqlite::SessionExportMessage],
    fallback: &[hermes_contracts::Message],
    current_model: Option<&str>,
    current_provider: Option<&str>,
) -> Value {
    type TimingRow = (Option<i64>, Option<f64>, Value);
    let (messages, timing_rows): (Vec<Value>, Vec<TimingRow>) = if !rows.is_empty() {
        let parsed: Vec<TimingRow> = rows
            .iter()
            .filter_map(|row| {
                let value: Value = serde_json::from_str(&row.payload).ok()?;
                Some((Some(row.sequence), row.timestamp, value))
            })
            .collect();
        (
            parsed.iter().map(|(_, _, value)| value.clone()).collect(),
            parsed,
        )
    } else {
        let parsed: Vec<TimingRow> = fallback
            .iter()
            .enumerate()
            .filter_map(|(index, message)| {
                let value = serde_json::to_value(message).ok()?;
                Some((Some(index as i64 + 1), None, value))
            })
            .collect();
        (
            parsed.iter().map(|(_, _, value)| value.clone()).collect(),
            parsed,
        )
    };
    let report = timings(&timing_rows);
    let model = metadata
        .model
        .clone()
        .or_else(|| current_model.map(str::to_owned));
    let provider = metadata
        .provider
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| current_provider.map(str::to_owned));
    let message_count = metadata.message_count.max(messages.len() as u64);
    let tool_call_count = if metadata.tool_call_count > 0 {
        metadata.tool_call_count
    } else {
        tool_call_total(&messages)
    };
    let source = metadata
        .source
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "cli".to_owned());
    let last_active = metadata.last_active;
    json!({
        "id": id.as_str(),
        "source": source,
        "parent_session_id": metadata.parent_session_id,
        "model": model,
        "model_config": metadata.model_config,
        "system_prompt": metadata.system_prompt,
        "provider": provider,
        "billing_provider": metadata
            .provider
            .clone()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| current_provider.map(str::to_owned)),
        "billing_base_url": metadata.billing_base_url,
        "billing_mode": metadata.billing_mode,
        "cwd": metadata.cwd,
        "git_branch": metadata.git_branch,
        "git_repo_root": metadata.git_repo_root,
        "title": metadata.title,
        "started_at": metadata.started_at,
        "ended_at": metadata.ended_at,
        "last_active": last_active,
        "last_activity_at": last_active,
        "end_reason": metadata.end_reason,
        "archived": metadata.archived,
        "auto_archived": metadata.auto_archived,
        "pinned": metadata.pinned,
        "rewind_count": metadata.rewind_count,
        "message_count": message_count,
        "tool_call_count": tool_call_count,
        "input_tokens": metadata.input_tokens,
        "output_tokens": metadata.output_tokens,
        "cache_read_tokens": metadata.cache_read_tokens,
        "cache_write_tokens": metadata.cache_write_tokens,
        "reasoning_tokens": metadata.reasoning_tokens,
        "api_call_count": metadata.api_call_count,
        "estimated_cost_usd": metadata.estimated_cost_usd,
        "actual_cost_usd": metadata.actual_cost_usd,
        "cost_status": metadata.cost_status,
        "cost_source": metadata.cost_source,
        "pricing_version": metadata.pricing_version,
        "messages": messages,
        "timings": report,
    })
}

fn tool_call_total(messages: &[Value]) -> u64 {
    messages
        .iter()
        .map(|message| {
            message
                .get("calls")
                .or_else(|| message.get("tool_calls"))
                .and_then(Value::as_array)
                .map_or(0, |calls| calls.len() as u64)
        })
        .sum()
}

fn coerce_epoch(value: Option<f64>) -> Option<f64> {
    let value = value?;
    (value.is_finite() && (0.0..=4_200_000_000.0).contains(&value)).then_some(value)
}

fn iso(ts: f64) -> String {
    let seconds = ts.trunc() as i64;
    let nanos = ((ts.fract().abs() * 1_000_000_000.0) as u32).min(999_999_999);
    Utc.timestamp_opt(seconds, nanos)
        .single()
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

fn timings(rows: &[(Option<i64>, Option<f64>, Value)]) -> Value {
    let mut role_counts = Map::new();
    let mut tool_calls_emitted = 0u64;
    let mut timestamped: Vec<(i64, f64, String, Option<Value>)> = Vec::new();
    for (index, (id, timestamp, message)) in rows.iter().enumerate() {
        let raw_role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let role = match raw_role {
            "assistant_tool_calls" => "assistant",
            other => other,
        };
        let entry = role_counts
            .entry(role.to_owned())
            .or_insert_with(|| Value::from(0u64));
        *entry = Value::from(entry.as_u64().unwrap_or(0) + 1);
        let calls = message.get("calls").or_else(|| message.get("tool_calls"));
        if let Some(calls) = calls {
            tool_calls_emitted += calls.as_array().map_or(1, |array| array.len() as u64);
        }
        if let Some(ts) = coerce_epoch(*timestamp) {
            timestamped.push((
                id.unwrap_or(index as i64 + 1),
                ts,
                role.to_owned(),
                message.get("id").cloned(),
            ));
        }
    }
    let intervals: Vec<Value> = timestamped
        .windows(2)
        .map(|pair| {
            let (from_id, from_ts, from_role, from_message_id) = &pair[0];
            let (to_id, to_ts, to_role, to_message_id) = &pair[1];
            json!({
                "from_message_id": from_message_id.clone().unwrap_or_else(|| Value::from(*from_id)),
                "to_message_id": to_message_id.clone().unwrap_or_else(|| Value::from(*to_id)),
                "from_role": from_role,
                "to_role": to_role,
                "gap_ms": ((to_ts - from_ts).max(0.0) * 1000.0).round() as i64,
            })
        })
        .collect();
    let first = timestamped.first();
    let last = timestamped.last();
    let available = timestamped.len();
    json!({
        "source": "message_timestamps",
        "available": available > 0,
        "complete": false,
        "unavailable_reason": (available == 0).then_some("no_timestamped_messages"),
        "message_timestamps": {
            "available": available,
            "missing": rows.len().saturating_sub(available),
        },
        "first_message_at": first.map(|(_, ts, _, _)| iso(*ts)),
        "last_message_at": last.map(|(_, ts, _, _)| iso(*ts)),
        "wall_clock_ms": match (first, last) {
            (Some((_, a, _, _)), Some((_, b, _, _))) => Some(((b - a).max(0.0) * 1000.0).round() as i64),
            _ => None,
        },
        "largest_gap_ms": intervals
            .iter()
            .filter_map(|item| item.get("gap_ms").and_then(Value::as_i64))
            .max(),
        "role_counts": role_counts,
        "tool_result_count": role_counts.get("tool").and_then(Value::as_u64).unwrap_or(0),
        "tool_calls_emitted": tool_calls_emitted,
        "intervals": intervals,
    })
}

fn default_path(dir: &Path, id: &str, format: &str) -> PathBuf {
    let safe_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    let safe_id = if safe_id.is_empty() {
        "session"
    } else {
        &safe_id
    };
    let base = format!("hermes_session_{safe_id}");
    let mut candidate = dir.join(format!("{base}.{format}"));
    let mut suffix = 1u32;
    while candidate.exists() {
        candidate = dir.join(format!("{base}_{suffix}.{format}"));
        suffix += 1;
    }
    candidate
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let mut file = tempfile::NamedTempFile::new_in(parent.unwrap_or_else(|| Path::new(".")))
        .with_context(|| format!("prepare export for {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("write {}", path.display()))?;
    file.as_file()
        .sync_all()
        .with_context(|| format!("flush {}", path.display()))?;
    file.persist_noclobber(path).with_context(|| {
        format!(
            "create {} without overwriting an existing file",
            path.display()
        )
    })?;
    Ok(())
}

pub(crate) fn render(data: &mut Value, format: &str, redact: bool) -> Result<String> {
    if redact {
        redact_value(data);
    }
    match format {
        "json" => Ok(serde_json::to_string_pretty(data)? + "\n"),
        "md" => Ok(render_markdown(data)),
        "html" => Ok(render_html(data)),
        _ => unreachable!(),
    }
}

fn redact_text(text: &str) -> String {
    hermes_tools::redact::redact_sensitive_text(text, true)
}

pub(crate) fn redact_value(value: &mut Value) {
    match value {
        Value::String(text) => {
            *text = redact_text(text);
        }
        Value::Array(values) => values.iter_mut().for_each(redact_value),
        Value::Object(values) => {
            let old = std::mem::take(values);
            for (key, mut item) in old {
                redact_value(&mut item);
                let masked = redact_text(&key);
                let mut unique = masked.clone();
                let mut suffix = 2u32;
                while values.contains_key(&unique) {
                    unique = format!("{masked}#{suffix}");
                    suffix += 1;
                }
                values.insert(unique, item);
            }
        }
        _ => {}
    }
}

fn started_iso(data: &Value) -> Option<String> {
    data.get("started_at")
        .and_then(Value::as_f64)
        .and_then(|value| coerce_epoch(Some(value)))
        .map(iso)
}

fn render_markdown(data: &Value) -> String {
    let mut out = String::from("# Hermes conversation\n\n");
    let id = data["id"].as_str().unwrap_or("unknown");
    out.push_str(&format!("- Session ID: `{id}`\n"));
    for (key, label) in [("source", "Source"), ("model", "Model")] {
        if let Some(value) = data[key].as_str().filter(|value| !value.is_empty()) {
            out.push_str(&format!("- {label}: `{value}`\n"));
        }
    }
    if let Some(title) = data["title"].as_str().filter(|value| !value.is_empty()) {
        out.push_str(&format!(
            "- Title: {}\n",
            title.split_whitespace().collect::<Vec<_>>().join(" ")
        ));
    }
    if let Some(started) = started_iso(data) {
        out.push_str(&format!("- Started: {started}\n"));
    }
    if let Some(count) = data["message_count"].as_u64() {
        out.push_str(&format!("- Messages: {count}\n"));
    }
    out.push('\n');
    let messages = data["messages"].as_array().cloned().unwrap_or_default();
    for message in &messages {
        let role = message["role"].as_str().unwrap_or("message");
        let heading = match role {
            "user" => "User".to_owned(),
            "assistant" => "Assistant".to_owned(),
            "assistant_tool_calls" => "Assistant (tool calls)".to_owned(),
            "tool" => "Tool result".to_owned(),
            other => other.to_owned(),
        };
        out.push_str("## ");
        out.push_str(&heading);
        out.push_str("\n\n");
        if let Some(content) = message["content"].as_str() {
            out.push_str(content);
            out.push_str("\n\n");
        }
        if let Some(calls) = message["calls"].as_array() {
            for call in calls {
                out.push_str("- `");
                out.push_str(call["name"].as_str().unwrap_or("tool"));
                out.push_str("` ");
                out.push_str(&call["arguments"].to_string());
                out.push('\n');
            }
            out.push('\n');
        }
    }
    out
}

fn render_html(data: &Value) -> String {
    let title = data["title"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or("Hermes conversation");
    let id = data["id"].as_str().unwrap_or("");
    let model = data["model"].as_str().unwrap_or("Unknown");
    let started = started_iso(data).unwrap_or_else(|| "N/A".to_owned());
    let mut out = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>{}</title><style>body{{font:16px system-ui;max-width:52rem;margin:2rem auto;padding:0 1rem;color:#222}}article{{border-bottom:1px solid #ddd;padding:1rem 0}}pre{{white-space:pre-wrap;overflow-wrap:anywhere}}</style></head><body><h1>{}</h1><div class=\"meta\"><div><strong>ID:</strong> {}</div><div><strong>Model:</strong> {}</div><div><strong>Started:</strong> {}</div></div>",
        escape_html(title),
        escape_html(title),
        escape_html(id),
        escape_html(model),
        escape_html(&started),
    );
    let messages = data["messages"].as_array().cloned().unwrap_or_default();
    for message in &messages {
        let role = message["role"].as_str().unwrap_or("message");
        out.push_str("<article><h2>");
        out.push_str(&escape_html(role));
        out.push_str("</h2><pre>");
        if let Some(content) = message["content"].as_str() {
            out.push_str(&escape_html(content));
        }
        if let Some(calls) = message["calls"].as_array() {
            out.push_str(&escape_html(
                &calls
                    .iter()
                    .map(|c| {
                        format!(
                            "{} {}",
                            c["name"].as_str().unwrap_or("tool"),
                            c["arguments"]
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ));
        }
        out.push_str("</pre></article>");
    }
    out.push_str("</body></html>\n");
    out
}

fn escape_html(input: &str) -> String {
    input
        .chars()
        .map(|c| match c {
            '&' => "&amp;".to_owned(),
            '<' => "&lt;".to_owned(),
            '>' => "&gt;".to_owned(),
            '"' => "&quot;".to_owned(),
            '\'' => "&#39;".to_owned(),
            _ => c.to_string(),
        })
        .collect()
}

/// Markdown prompt-only view: one section per user prompt.
pub(crate) fn render_prompts_markdown(id: &str, prompts: &[String]) -> String {
    let mut out = format!("# User prompts for session {id}\n\n");
    if prompts.is_empty() {
        out.push_str("_No user prompts found._\n");
        return out;
    }
    for (index, prompt) in prompts.iter().enumerate() {
        out.push_str(&format!(
            "## {}. timestamp unavailable\n\n{prompt}\n\n",
            index + 1
        ));
    }
    out.trim_end().to_owned() + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_all_formats_and_escapes_html() {
        let mut value = json!({"id":"x", "messages":[{"role":"user", "content":"<script>"}]});
        assert!(
            render(&mut value, "json", false)
                .unwrap()
                .contains("<script>")
        );
        assert!(
            render(&mut value, "md", false)
                .unwrap()
                .contains("<script>")
        );
        assert!(
            render(&mut value, "html", false)
                .unwrap()
                .contains("&lt;script&gt;")
        );
    }

    #[test]
    fn explicit_destination_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.md");
        fs::write(&path, "keep me").unwrap();
        assert!(write_new(&path, b"replace").is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "keep me");
    }

    #[test]
    fn force_redaction_walks_keys_values_and_keeps_non_strings() {
        let token = "1234567890:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAh";
        let key = "sk-AAAAAAAAAAAA";
        let mut value = json!({
            "id": "s1",
            "title": format!("setup with {token}"),
            "message_count": 3,
            "tool_result": {key: "payload"},
            "nested": {"first": "sk-BBBBBBBBBBBB", "second": token},
        });
        redact_value(&mut value);
        assert_eq!(value["id"], "s1");
        assert_eq!(value["message_count"], 3);
        assert!(!value["title"].as_str().unwrap().contains(token));
        let text = value.to_string();
        assert!(!text.contains(token));
        assert!(!text.contains(key));
        assert!(!text.contains("sk-BBBBBBBBBBBB"));
        assert!(text.contains("payload"));
    }
}

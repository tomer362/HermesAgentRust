//! Explicit `/save` export for the current interactive session.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use hermes_runtime::Session;
use serde_json::{Value, json};

const USAGE: &str = "/save — export the current conversation\nUsage: /save <json|md|html> [filename] [redact]\n\nFormats: json (message snapshot), md (readable transcript), html (standalone page).\nWithout a filename, saves under this profile's sessions/saved/. Existing files are never overwritten. Redaction covers patterns recognized by the native file redactor.";
const MAX_MESSAGES: usize = 10_000;
const MAX_EXPORT_BYTES: usize = 16 * 1024 * 1024;

pub fn usage() -> &'static str {
    USAGE
}

pub enum SaveResult {
    Usage,
    Empty,
    Saved(PathBuf),
}

pub async fn save(session: &dyn Session, root: &Path, args: &str) -> Result<SaveResult> {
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
    let format = match parts[0].to_ascii_lowercase().as_str() {
        "json" | "snapshot" => "json",
        "md" | "markdown" => "md",
        "html" => "html",
        other => bail!("unknown format {other:?}; expected json, md, or html"),
    };
    let messages = session.load().await.map_err(anyhow::Error::from_boxed)?;
    if messages.is_empty() {
        return Ok(SaveResult::Empty);
    }
    ensure!(
        messages.len() <= MAX_MESSAGES,
        "transcript has {} messages; /save is limited to {MAX_MESSAGES}",
        messages.len()
    );
    let mut snapshot = json!({"id": session.id().as_str(), "messages": messages});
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
        "md" => Ok(render_markdown(
            data["messages"].as_array().context("missing messages")?,
        )),
        "html" => Ok(render_html(
            data["messages"].as_array().context("missing messages")?,
        )),
        _ => unreachable!(),
    }
}

pub(crate) fn redact_value(value: &mut Value) {
    match value {
        Value::String(text) => {
            *text = text
                .lines()
                .map(|line| hermes_tools::redact::file_line(line).into_owned())
                .collect::<Vec<_>>()
                .join("\n");
        }
        Value::Array(values) => values.iter_mut().for_each(redact_value),
        Value::Object(values) => values.values_mut().for_each(redact_value),
        _ => {}
    }
}

fn render_markdown(messages: &[Value]) -> String {
    let mut out = String::from("# Hermes conversation\n\n");
    for message in messages {
        let role = message["role"].as_str().unwrap_or("message");
        let heading = match role {
            "user" => "User",
            "assistant" => "Hermes",
            "assistant_tool_calls" => "Hermes (tool calls)",
            "tool" => "Tool result",
            _ => role,
        };
        out.push_str("## ");
        out.push_str(heading);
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

fn render_html(messages: &[Value]) -> String {
    let mut out = String::from(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>Hermes conversation</title><style>body{font:16px system-ui;max-width:52rem;margin:2rem auto;padding:0 1rem;color:#222}article{border-bottom:1px solid #ddd;padding:1rem 0}pre{white-space:pre-wrap;overflow-wrap:anywhere}</style></head><body><h1>Hermes conversation</h1>",
    );
    for message in messages {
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
}

//! Explicit `/save` export for the current interactive session.
//!
//! Mirrors `hermes_cli/session_export.py` (`SAVE_USAGE`, `normalize_save_format`,
//! `render_session_for_save`), `session_export_md.py` (`redact_session_data`, Markdown metadata)
//! and `session_export_html.py` for the session snapshot.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use hermes_runtime::Session;
use hermes_tools::session_export::{build_snapshot, default_save_filename};
pub(crate) use hermes_tools::session_export::{redact_value, render, render_prompts_markdown};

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

fn default_path(dir: &Path, id: &str, format: &str) -> PathBuf {
    let candidate = dir.join(default_save_filename(id, format));
    if !candidate.exists() {
        return candidate;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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

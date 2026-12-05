use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hermes_config::approval::{ApprovalMode, ApprovalPolicy, UnattendedMode};
use hermes_runtime::{AdapterError, ApprovalDecision};
use saphyr_parser::Parser;
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::profiles;
use crate::read_file::{MAX_FILE_BYTES, UNCHANGED_MESSAGE};
use crate::workspace::{Workspace, WorkspaceWrite};

pub fn preflight(arguments: &Value) -> io::Result<()> {
    let (path, content) = validate(arguments)?;
    if is_read_display(content) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Refusing to write internal read_file display text as file content. Strip read_file line-number prefixes or reconstruct the intended file contents before writing.",
        ));
    }
    validate_syntax(&path, content)
}

fn is_read_display(content: &str) -> bool {
    let content = content.trim();
    if content.contains(UNCHANGED_MESSAGE)
        && content.chars().count() <= 2 * UNCHANGED_MESSAGE.chars().count()
    {
        return true;
    }

    let mut lines = 0;
    let mut numbered = 0;
    let mut previous: Option<u64> = None;
    for line in content
        .lines()
        .map(str::trim_start)
        .filter(|line| !line.is_empty())
    {
        lines += 1;
        let Some((prefix, _)) = line.split_once('|') else {
            continue;
        };
        if prefix.is_empty() || !prefix.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(current) = prefix.parse::<u64>() else {
            return false;
        };
        if previous.is_some_and(|prior| prior.checked_add(1) != Some(current)) {
            return false;
        }
        previous = Some(current);
        numbered += 1;
    }
    numbered >= 2 && numbered * 5 >= lines * 3
}

pub fn target(arguments: &Value) -> io::Result<PathBuf> {
    let raw = arguments
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let path = Workspace::relative_path(raw)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("expected a workspace file path"))?;
    let name = name.to_lowercase().replace('ſ', "s");
    if matches!(
        name.as_str(),
        "agents.md"
            | "claude.md"
            | "soul.md"
            | ".cursorrules"
            | ".bashrc"
            | ".bash_profile"
            | ".profile"
            | ".zshenv"
            | ".zprofile"
            | ".zshrc"
            | ".zlogin"
            | ".netrc"
            | "_netrc"
            | ".npmrc"
            | ".pypirc"
            | ".pgpass"
            | ".git-credentials"
    ) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "workspace writes to this filename require additional authorization",
        ));
    }
    if Path::new(raw)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "docx"
                    | "xlsx"
                    | "pptx"
                    | "pdf"
                    | "odt"
                    | "ods"
                    | "epub"
                    | "db"
                    | "sqlite"
                    | "sqlite3"
            )
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "workspace writes support UTF-8 text files",
        ));
    }
    Ok(path)
}

fn validate(arguments: &Value) -> io::Result<(PathBuf, &str)> {
    let path = target(arguments)?;
    let content = arguments
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::other("write_file requires text content"))?;
    validate_text(content)?;
    Ok((path, content))
}

pub fn validate_text(content: &str) -> io::Result<()> {
    if content.len() as u64 > MAX_FILE_BYTES || content.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "write_file requires UTF-8 text within the file size limit",
        ));
    }
    Ok(())
}

pub fn validate_syntax(path: &Path, content: &str) -> io::Result<()> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let (format, valid) = match extension.to_ascii_lowercase().as_str() {
        "json" => ("JSON", serde_json::from_str::<IgnoredAny>(content).is_ok()),
        "yaml" | "yml" => (
            "YAML",
            Parser::new_from_str(content)
                .try_for_each(|event| event.map(drop))
                .is_ok(),
        ),
        "toml" => ("TOML", content.parse::<toml::Table>().is_ok()),
        _ => return Ok(()),
    };
    if !valid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("candidate content fails {format} syntax validation"),
        ));
    }
    Ok(())
}

/// Resolve a workspace write with the settings upstream's `_run_approval_gate`
/// applies in a single-query session: `HERMES_YOLO_MODE` or `approvals.mode: off`
/// approve, then `approvals.single_query_mode`. Upstream does not gate ordinary
/// workspace writes at all, so this stays fail-closed when none of them applies.
pub async fn approval(profile: PathBuf) -> ApprovalDecision {
    let yolo = std::env::var("HERMES_YOLO_MODE").is_ok_and(|value| {
        matches!(
            value.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    });
    if yolo {
        return ApprovalDecision::Approved;
    }
    let policy = tokio::task::spawn_blocking(move || {
        profiles::read_config(&profile)
            .ok()
            .and_then(|source| ApprovalPolicy::parse(&source).ok())
    })
    .await;
    match policy {
        Ok(Some(policy))
            if policy.mode == ApprovalMode::Off
                || policy.single_query_mode == UnattendedMode::Approve =>
        {
            ApprovalDecision::Approved
        }
        _ => ApprovalDecision::Unavailable,
    }
}

pub async fn invoke(workspace: Arc<Workspace>, arguments: &Value) -> Result<String, AdapterError> {
    let (path, content) = validate(arguments)?;
    let content = content.to_owned();
    let raw = arguments["path"].as_str().unwrap_or_default().to_owned();
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let result = tokio::task::spawn_blocking(move || {
        match workspace.write_file(&path, content.as_bytes(), MAX_FILE_BYTES, &cancel) {
            Ok(WorkspaceWrite::Written {
                path: resolved,
                bytes_written,
            }) => json!({
                "bytes_written": bytes_written,
                "dirs_created": true,
                "verified": true,
                "resolved_path": resolved,
                "files_modified": [resolved],
            }),
            Ok(WorkspaceWrite::NeedsRead(resolved)) => {
                stale_refusal(&raw, &resolved, "the full current file has not been read")
            }
            Ok(WorkspaceWrite::Stale(resolved)) => stale_refusal(
                &raw,
                &resolved,
                "the file changed since it was read or written",
            ),
            Err(error) => json!({"error": error.to_string()}),
        }
    })
    .await?;
    Ok(result.to_string())
}

fn stale_refusal(raw: &str, resolved: &Path, reason: &str) -> Value {
    json!({
        "error": format!("Refusing to overwrite {raw} because {reason}. Read the complete current file with read_file, merge your change, and retry."),
        "stale_write_blocked": true,
        "path": raw,
        "resolved_path": resolved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_structured_syntax_without_interpreting_yaml_tags() {
        for (name, valid, invalid) in [
            ("example.JSON", r#"{"rows":[1,2]}"#, r#"{"rows":NaN}"#),
            (
                "example.yaml",
                "---\nvalue: !Sub 'sample'\n---\nvalue: !Ref Key\n",
                "value: [broken\n",
            ),
            (
                "example.toml",
                "[section]\nvalue = 1\n",
                "[section\nvalue = 1\n",
            ),
        ] {
            assert!(validate_syntax(Path::new(name), valid).is_ok());
            assert!(validate_syntax(Path::new(name), invalid).is_err());
        }
    }
}

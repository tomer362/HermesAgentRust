//! Append lines to `<profile>/logs/gateway.log`, matching upstream `hermes_logging`.
//!
//! Upstream (`hermes_logging.py:107`) formats `%(asctime)s %(levelname)s[ [session]] %(name)s:
//! %(message)s`, redacts secrets (`RedactingFormatter`) and rotates `gateway.log` at a fixed
//! 5 MiB with 3 backups (`hermes_logging.py:429`); `logging.max_size_mb`/`backup_count` apply only
//! to `agent.log`, so they are not read here.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

const MAX_BYTES: u64 = 5 * 1024 * 1024;
const BACKUPS: usize = 3;

fn rotated(path: &Path, generation: usize) -> PathBuf {
    PathBuf::from(format!("{}.{generation}", path.display()))
}

fn rotate(path: &Path, backups: usize) -> Result<()> {
    for generation in (1..backups).rev() {
        let from = rotated(path, generation);
        if from.exists() {
            fs::rename(&from, rotated(path, generation + 1))
                .with_context(|| format!("rotate {}", from.display()))?;
        }
    }
    fs::rename(path, rotated(path, 1)).with_context(|| format!("rotate {}", path.display()))
}

/// Append one record to `<root>/logs/<file_name>` (`gateway.log`, `agent.log`, ...). Callers pick
/// the limits via `append_with_limits` (upstream agent.log uses `logging.max_size_mb`).
/// `session` may be empty. Logging errors should never fail the caller.
pub fn append(
    root: &Path,
    file_name: &str,
    level: &str,
    name: &str,
    session: &str,
    message: &str,
) -> Result<()> {
    append_with_limits(
        root, file_name, level, name, session, message, MAX_BYTES, BACKUPS,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn append_with_limits(
    root: &Path,
    file_name: &str,
    level: &str,
    name: &str,
    session: &str,
    message: &str,
    max_bytes: u64,
    backups: usize,
) -> Result<()> {
    let dir = root.join("logs");
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(file_name);
    let tag = if session.is_empty() {
        String::new()
    } else {
        format!(" [{session}]")
    };
    let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S,%3f");
    let message = hermes_tools::redact::redact_log_urls(
        &hermes_tools::redact::redact_sensitive_text(message, true),
    );
    let line = format!("{timestamp} {level}{tag} {name}: {message}\n");
    let current = fs::metadata(&path).map_or(0, |metadata| metadata.len());
    if max_bytes > 0 && current > 0 && current + line.len() as u64 > max_bytes {
        rotate(&path, backups)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    file.write_all(line.as_bytes())
        .with_context(|| format!("append {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn rotates_and_redacts() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        let long = "z".repeat(300);
        append_with_limits(
            root,
            "gateway.log",
            "INFO",
            "gateway.run",
            "s1",
            &long,
            400,
            1,
        )
        .unwrap();
        append_with_limits(
            root,
            "gateway.log",
            "INFO",
            "gateway.run",
            "",
            &long,
            400,
            1,
        )
        .unwrap();
        assert!(root.join("logs/gateway.log.1").is_file());
        append(
            root,
            "gateway.log",
            "INFO",
            "gateway.run",
            "",
            "Authorization: Bearer sk-abcdefghijklmnopqrstuvwx",
        )
        .unwrap();
        let text = fs::read_to_string(root.join("logs/gateway.log")).unwrap();
        assert!(!text.contains("abcdefghijklmnop"), "{text}");
        assert!(text.contains(" INFO gateway.run: "));
    }
}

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
/// Upstream errors.log handler: WARNING+ records from every logger (including gateway-owned
/// loggers), fixed 2 MiB / 2 backups independent of `logging.*`.
const ERRORS_MAX_BYTES: u64 = 2 * 1024 * 1024;
const ERRORS_BACKUPS: usize = 2;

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

fn append_record(path: &Path, line: &str, max_bytes: u64, backups: usize) -> Result<()> {
    let current = fs::metadata(path).map_or(0, |metadata| metadata.len());
    if max_bytes > 0 && current > 0 && current + line.len() as u64 > max_bytes {
        rotate(path, backups)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    file.write_all(line.as_bytes())
        .with_context(|| format!("append {}", path.display()))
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
    // Upstream RedactingFormatter: non-forced shape passes follow the routed profile's
    // `security.redact_secrets` / `HERMES_REDACT_SECRETS` policy while log URLs remain strict.
    let policy = hermes_config::redaction::RedactionPolicy::for_profile_cached(root);
    let message =
        hermes_tools::redact::redact_log_urls(&hermes_tools::redact::redact_sensitive_text_full(
            message,
            hermes_tools::redact::RedactOptions {
                force: false,
                redact_enabled: policy.redact_secrets,
                keep_phone_numbers: !policy.redact_phone_numbers,
                ..hermes_tools::redact::RedactOptions::default()
            },
        ));
    let line = format!("{timestamp} {level}{tag} {name}: {message}\n");
    append_record(&path, &line, max_bytes, backups)?;
    let normalized_level = level.trim().to_ascii_uppercase();
    if file_name != "errors.log"
        && matches!(normalized_level.as_str(), "WARNING" | "ERROR" | "CRITICAL")
    {
        // Upstream root WARNING+ handler: every logger's warning/error record also lands in
        // errors.log with the same formatter/redaction. Best-effort so a failing sink never
        // loses the primary record.
        let _ = append_record(
            &dir.join("errors.log"),
            &line,
            ERRORS_MAX_BYTES,
            ERRORS_BACKUPS,
        );
    }
    if matches!(normalized_level.as_str(), "WARNING" | "ERROR" | "CRITICAL")
        && (name == "gateway" || name.starts_with("gateway."))
    {
        let profile = if root
            .parent()
            .and_then(Path::file_name)
            .and_then(|parent| parent.to_str())
            == Some("profiles")
        {
            root.file_name()
                .and_then(|file| file.to_str())
                .filter(|file| !file.is_empty())
                .unwrap_or("default")
                .to_owned()
        } else {
            "default".to_owned()
        };
        // Bridge gateway-owned warning/error records into the monitoring diagnostic plane
        // (upstream `GatewayDiagnosticLogHandler`); dormant until a monitoring subscriber exists.
        hermes_runtime::monitoring::emit_gateway_log_event(
            name,
            &normalized_level,
            &message,
            &profile,
            crate::VERSION,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn gateway_warnings_feed_errors_log_while_info_stays_in_gateway_log() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        append(
            root,
            "gateway.log",
            "INFO",
            "gateway.run",
            "",
            "serving platforms",
        )
        .unwrap();
        append(
            root,
            "gateway.log",
            "WARNING",
            "gateway.run",
            "",
            "gateway warning sk-Ef3aEf3aEf3aEf3aEf3aEf3a",
        )
        .unwrap();
        append(
            root,
            "gateway.log",
            "ERROR",
            "gateway.platforms.api_server",
            "",
            "bind failed",
        )
        .unwrap();
        let gateway = fs::read_to_string(root.join("logs/gateway.log")).unwrap();
        assert!(gateway.contains("serving platforms"), "{gateway}");
        let errors = fs::read_to_string(root.join("logs/errors.log")).unwrap();
        assert!(!errors.contains("serving platforms"), "{errors}");
        assert!(
            errors.contains("WARNING gateway.run: gateway warning"),
            "{errors}"
        );
        assert!(
            errors.contains("ERROR gateway.platforms.api_server: bind failed"),
            "{errors}"
        );
        assert!(!errors.contains("sk-Ef3a"), "{errors}");
    }

    #[test]
    fn gateway_errors_log_rotates_at_fixed_two_mib_with_two_backups() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        let body = "w".repeat(1_100_000);
        for _ in 0..3 {
            append(root, "gateway.log", "WARNING", "gateway.run", "", &body).unwrap();
        }
        assert!(root.join("logs/errors.log").is_file());
        assert!(root.join("logs/errors.log.1").is_file());
        assert!(root.join("logs/errors.log.2").is_file());
        assert!(!root.join("logs/errors.log.3").exists());
        for name in ["errors.log", "errors.log.1", "errors.log.2"] {
            let size = fs::metadata(root.join("logs").join(name)).unwrap().len();
            assert!(size <= ERRORS_MAX_BYTES, "{name}: {size}");
        }
        // gateway.log has its own 5 MiB / 3 backup budget and stays unrotated.
        assert!(!root.join("logs/gateway.log.1").exists());
    }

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

    #[test]
    fn routed_profile_policy_cache_invalidates_when_config_changes() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path().join("profiles/edited");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("config.yaml"),
            "security:\n  redact_secrets: false\n",
        )
        .unwrap();
        append(
            &root,
            "gateway.log",
            "INFO",
            "gateway.run",
            "",
            "token sk-Xy9zXy9zXy9zXy9zXy9zXy9z here",
        )
        .unwrap();
        let off = fs::read_to_string(root.join("logs/gateway.log")).unwrap();
        assert!(off.contains("sk-Xy9z"), "{off}");
        // Rewrite with a different length so the metadata stamp changes even on coarse clocks.
        fs::write(
            root.join("config.yaml"),
            "security:\n  redact_secrets: true\n# padded\n",
        )
        .unwrap();
        append(
            &root,
            "gateway.log",
            "INFO",
            "gateway.run",
            "",
            "token sk-Qw8vQw8vQw8vQw8vQw8vQw8v here",
        )
        .unwrap();
        let on = fs::read_to_string(root.join("logs/gateway.log")).unwrap();
        assert!(!on.contains("sk-Qw8v"), "{on}");
    }

    #[test]
    fn routed_profile_redaction_policy_is_per_root() {
        let temporary = TempDir::new().unwrap();
        let opted_out = temporary.path().join("profiles/opted-out");
        let enabled = temporary.path().join("profiles/enabled");
        fs::create_dir_all(&opted_out).unwrap();
        fs::create_dir_all(&enabled).unwrap();
        fs::write(
            opted_out.join("config.yaml"),
            "security:\n  redact_secrets: false\n",
        )
        .unwrap();
        fs::write(
            enabled.join("config.yaml"),
            "security:\n  redact_secrets: true\n",
        )
        .unwrap();
        append(
            &opted_out,
            "gateway.log",
            "INFO",
            "gateway.run",
            "",
            "token sk-De2fDe2fDe2fDe2fDe2fDe2f here",
        )
        .unwrap();
        append(
            &enabled,
            "gateway.log",
            "INFO",
            "gateway.run",
            "",
            "token sk-Ef3aEf3aEf3aEf3aEf3aEf3a here",
        )
        .unwrap();
        let off = fs::read_to_string(opted_out.join("logs/gateway.log")).unwrap();
        let on = fs::read_to_string(enabled.join("logs/gateway.log")).unwrap();
        assert!(off.contains("sk-De2f"), "{off}");
        assert!(!on.contains("sk-Ef3a"), "{on}");
        // Strict log URL redaction is independent of the shape-pass opt-out.
        append(
            &opted_out,
            "gateway.log",
            "INFO",
            "gateway.run",
            "",
            "GET https://example.test/path?token=REL_RESUME_SECRET&view=public",
        )
        .unwrap();
        let off = fs::read_to_string(opted_out.join("logs/gateway.log")).unwrap();
        assert!(!off.contains("REL_RESUME_SECRET"), "{off}");
        assert!(off.contains("token=***"), "{off}");
    }
}

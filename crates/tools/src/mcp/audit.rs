//! Best-effort audit lines for server-initiated MCP interactive requests.
//!
//! Sampling and elicitation requests are recorded in the profile's `logs/agent.log` with the
//! server name, outcome and non-sensitive counters only. Prompts, messages, tool arguments,
//! form values and model responses never enter the audit line; free-text detail is passed through
//! the credential redactor, URL redactor and a single-line bound before writing.

use std::fs;
use std::io::Write;
use std::path::Path;

use super::content::sanitize_error;
use crate::redact::{redact_log_urls, redact_sensitive_text};

fn single_line(value: &str, max_chars: usize) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() > max_chars {
        cleaned.chars().take(max_chars).collect()
    } else {
        cleaned
    }
}

/// Append one bounded, redacted audit event to `<profile>/logs/agent.log`.
pub fn append_interactive_audit(
    profile_root: Option<&Path>,
    session_id: Option<&str>,
    kind: &str,
    server_name: &str,
    outcome: &str,
    detail: &str,
) {
    let Some(root) = profile_root else {
        return;
    };
    let dir = root.join("logs");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("agent.log");
    let now = chrono::Local::now();
    let timestamp = format!(
        "{},{:03}",
        now.format("%Y-%m-%d %H:%M:%S"),
        now.timestamp_subsec_millis()
    );
    let tag = session_id
        .map(|session| format!(" [{}]", single_line(&sanitize_error(session), 80)))
        .unwrap_or_default();
    let server = single_line(&sanitize_error(server_name), 120);
    let outcome = single_line(&sanitize_error(outcome), 80);
    let detail = if detail.trim().is_empty() {
        String::new()
    } else {
        let redacted = redact_log_urls(&redact_sensitive_text(&sanitize_error(detail), true));
        format!(" | {}", single_line(&redacted, 300))
    };
    let kind = single_line(&sanitize_error(kind), 40);
    let line = format!(
        "{timestamp} INFO{tag} mcp.interactive.{kind}: server='{server}' outcome='{outcome}'{detail}\n"
    );
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_lines_are_bounded_redacted_and_single_line() {
        let dir = tempfile::tempdir().unwrap();
        append_interactive_audit(
            Some(dir.path()),
            Some("sess\n1"),
            "sampling",
            "srv",
            "error",
            "model=m token=supersecret\nline2",
        );
        let text = fs::read_to_string(dir.path().join("logs/agent.log")).unwrap();
        assert!(text.contains("mcp.interactive.sampling"));
        assert!(text.contains("server='srv'"));
        assert!(!text.contains("supersecret"), "{text}");
        assert!(!text.contains('\u{fffd}'));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "{text}");
        assert!(!lines[0].contains("sess\n1"));
    }
}

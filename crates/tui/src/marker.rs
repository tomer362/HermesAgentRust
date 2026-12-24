//! Active-session breadcrumb for a dashboard-hosted TUI (`HERMES_TUI_ACTIVE_SESSION_FILE`).
//!
//! Mirrors upstream `ui-tui/src/app/useSessionLifecycle.ts::writeActiveSessionFile`: the TUI
//! writes `{"session_id": "<id>"}` on live session changes so a reconnecting `/api/pty`
//! channel can resume the session the previous terminal left behind. Best-effort; a failed
//! write never interrupts the chat.

use std::io::{self, Write};
use std::path::Path;

/// Persist the active session id to `path`. Empty ids and unset paths are no-ops.
pub fn write_active_session_file(path: &Path, session_id: &str) -> io::Result<()> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Ok(());
    }
    let payload = serde_json::json!({ "session_id": session_id }).to_string();
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)?;
    file.write_all(payload.as_bytes())?;
    file.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_session_marker_and_ignores_empty_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active.json");
        write_active_session_file(&path, "sess-1").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, r#"{"session_id":"sess-1"}"#);
        write_active_session_file(&path, "  ").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }
}

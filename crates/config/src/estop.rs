//! Global emergency stop (ESTOP): a resumable pause for NEW work only.
//!
//! Ports `agent/estop.py`: `hermes pause` writes `<profile>/ESTOP` (and an operator
//! `<home>/ESTOP` is honored for profile gateways); `hermes resume` removes every visible
//! sentinel. A corrupt or empty file still counts as engaged (fail safe). In-flight work is
//! never killed.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub const SENTINEL_NAME: &str = "ESTOP";

#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub reason: Option<String>,
    pub engaged_at: Option<String>,
}

/// The Hermes home enclosing a profile root, or the root itself for a standalone home.
fn home_root(root: &Path) -> PathBuf {
    if root
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
        && let Some(home) = root.parent().and_then(Path::parent)
    {
        return home.to_path_buf();
    }
    root.to_path_buf()
}

/// Profile sentinel first, then the fleet-root sentinel when it is a different directory.
pub fn candidate_paths(root: &Path) -> Vec<PathBuf> {
    let primary = root.join(SENTINEL_NAME);
    let home = home_root(root).join(SENTINEL_NAME);
    // Upstream dedupes by resolved path (`estop.py:_candidate_sentinel_paths`), so a symlinked
    // or `..`-spelled root does not double-count; unresolvable paths fall back to equality.
    let distinct = match (primary.canonicalize(), home.canonicalize()) {
        (Ok(left), Ok(right)) => left != right,
        _ => home != primary,
    };
    if distinct {
        vec![primary, home]
    } else {
        vec![primary]
    }
}

/// True when any sentinel exists. Stat errors fail safe (engaged).
pub fn is_engaged(root: &Path) -> bool {
    for path in candidate_paths(root) {
        match fs::metadata(&path) {
            Ok(_) => return true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return true,
        }
    }
    false
}

/// Create or update the profile sentinel; an unwritable home still gets a best-effort touch.
pub fn engage(root: &Path, reason: Option<&str>) -> PathBuf {
    let path = root.join(SENTINEL_NAME);
    let payload = json!({
        "engaged_at": chrono::Utc::now().to_rfc3339(),
        "reason": reason.filter(|reason| !reason.is_empty()),
    });
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let text = serde_json::to_string_pretty(&payload).unwrap_or_default() + "\n";
    if fs::write(&path, text).is_err() {
        let _ = fs::OpenOptions::new().create(true).append(true).open(&path);
    }
    path
}

/// Remove every visible sentinel; returns whether any was removed.
pub fn disengage(root: &Path) -> bool {
    let mut lifted = false;
    for path in candidate_paths(root) {
        if fs::remove_file(&path).is_ok() {
            lifted = true;
        }
    }
    lifted
}

/// The sentinel's body; an unreadable/corrupt body still reports engaged with empty fields.
pub fn state(root: &Path) -> Option<State> {
    if !is_engaged(root) {
        return None;
    }
    let mut state = State {
        reason: None,
        engaged_at: None,
    };
    let mut found = false;
    for path in candidate_paths(root) {
        match fs::metadata(&path) {
            Ok(_) => found = true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Some(state),
        }
        // A corrupt or unreadable body is skipped (still engaged); the next candidate may carry
        // the reason, as upstream's `suppress(...)` + `continue` does.
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(raw) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
            continue;
        };
        if let Some(object) = raw.as_object() {
            let text_field = |key: &str| {
                object
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            };
            state.reason = text_field("reason");
            state.engaged_at = text_field("engaged_at");
            break;
        }
    }
    found.then_some(state)
}

/// Short user-facing notice for new turns, or `None` when not paused.
pub fn paused_reply(root: &Path) -> Option<String> {
    let state = state(root)?;
    let tag = state
        .reason
        .as_deref()
        .map(|reason| format!(" ({reason})"))
        .unwrap_or_default();
    Some(format!(
        "\u{23f8}\u{fe0f} Hermes is paused{tag}. New work is on hold; run `hermes resume` to pick things back up."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn engage_state_reply_and_disengage() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path().join("home");
        assert!(!is_engaged(&root));
        assert!(paused_reply(&root).is_none());

        let path = engage(&root, Some(" maintenance "));
        assert_eq!(path, root.join(SENTINEL_NAME));
        assert!(is_engaged(&root));
        let state = state(&root).unwrap();
        assert_eq!(state.reason.as_deref(), Some(" maintenance "));
        assert!(state.engaged_at.is_some());
        assert!(
            paused_reply(&root)
                .unwrap()
                .contains("Hermes is paused ( maintenance ).")
        );

        assert!(disengage(&root));
        assert!(!is_engaged(&root));
    }

    #[test]
    fn corrupt_and_fleet_root_sentinels_still_pause() {
        let temporary = TempDir::new().unwrap();
        let home = temporary.path().join("home");
        let profile = home.join("profiles/coder");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join(SENTINEL_NAME), "not json").unwrap();
        assert!(is_engaged(&profile));
        let body = state(&profile).unwrap();
        assert_eq!(body.reason, None);

        fs::write(home.join(SENTINEL_NAME), r#"{"reason":"fleet"}"#).unwrap();
        fs::remove_file(profile.join(SENTINEL_NAME)).unwrap();
        assert!(is_engaged(&profile));
        assert_eq!(state(&profile).unwrap().reason.as_deref(), Some("fleet"));
        assert!(disengage(&profile));
        assert!(!is_engaged(&profile));
    }

    #[test]
    fn a_corrupt_profile_sentinel_falls_through_to_the_fleet_reason() {
        let temporary = TempDir::new().unwrap();
        let home = temporary.path().join("home");
        let profile = home.join("profiles/coder");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join(SENTINEL_NAME), "not json").unwrap();
        fs::write(home.join(SENTINEL_NAME), r#"{"reason":"fleet"}"#).unwrap();
        assert_eq!(state(&profile).unwrap().reason.as_deref(), Some("fleet"));
        // The same directory spelled two ways is one candidate.
        let spelled = home.join("profiles/../profiles/coder");
        assert_eq!(candidate_paths(&spelled).len(), 2);
        assert_eq!(candidate_paths(&home).len(), 1);
    }
}

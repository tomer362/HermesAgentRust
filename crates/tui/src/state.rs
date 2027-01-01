//! Persistent TUI client state: theme preference and per-session queued
//! messages, stored under the active profile/state root.
//!
//! Mirrors the persisted theme cache (`ui-tui/src/lib/themeBoot.ts`) and the
//! per-destination pending input store (`ui-tui/src/lib/pendingInputs.ts`) at
//! a bounded scale: one JSON document (`tui-state.json`) with atomic writes,
//! tolerant reads, and cross-platform path resolution.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::theme::ThemeName;

pub const STATE_FILE: &str = "tui-state.json";
pub const STATE_VERSION: u32 = 1;
pub const UNBOUND_QUEUE_KEY: &str = "__unbound__";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiState {
    #[serde(default = "state_version")]
    pub version: u32,
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub queues: BTreeMap<String, Vec<String>>,
    /// Footer status-bar mode (`full` / `compact` / `off`); missing means full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_bar: Option<String>,
    /// Footer placement (`top` / `bottom`); missing means bottom.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_bar_position: Option<String>,
    /// Busy-indicator style (`ascii` / `emoji` / `kaomoji` / `unicode`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indicator: Option<String>,
    /// Host battery indicator enabled in the footer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery: Option<bool>,
}

fn state_version() -> u32 {
    STATE_VERSION
}

impl TuiState {
    pub fn new() -> Self {
        Self {
            version: STATE_VERSION,
            theme: None,
            queues: BTreeMap::new(),
            status_bar: None,
            status_bar_position: None,
            indicator: None,
            battery: None,
        }
    }

    pub fn load(root: &Path) -> Self {
        let path = root.join(STATE_FILE);
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::new();
        };
        let mut state: Self = serde_json::from_str(&raw).unwrap_or_else(|_| Self::new());
        if state.version == 0 {
            state.version = STATE_VERSION;
        }
        state
    }

    pub fn save(&self, root: &Path) -> io::Result<()> {
        let payload = serde_json::to_vec_pretty(self)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        atomic_write(&root.join(STATE_FILE), &payload, 0o600)
    }

    pub fn theme_name(&self) -> Option<ThemeName> {
        self.theme.as_deref().and_then(ThemeName::parse)
    }

    pub fn set_theme(&mut self, name: ThemeName) {
        self.theme = Some(name.label().to_owned());
    }

    pub fn status_bar_mode(&self) -> Option<&str> {
        self.status_bar.as_deref()
    }

    pub fn set_status_bar(&mut self, mode: &str) {
        self.status_bar = Some(mode.to_owned());
    }

    pub fn status_bar_position(&self) -> Option<&str> {
        self.status_bar_position.as_deref()
    }

    pub fn set_status_bar_position(&mut self, position: &str) {
        self.status_bar_position = Some(position.to_owned());
    }

    pub fn indicator_style(&self) -> Option<&str> {
        self.indicator.as_deref()
    }

    pub fn set_indicator(&mut self, style: &str) {
        self.indicator = Some(style.to_owned());
    }

    pub fn battery_enabled(&self) -> Option<bool> {
        self.battery
    }

    pub fn set_battery_enabled(&mut self, enabled: bool) {
        self.battery = Some(enabled);
    }

    pub fn queue_for(&self, key: &str) -> Vec<String> {
        self.queues.get(key).cloned().unwrap_or_default()
    }

    pub fn set_queue(&mut self, key: &str, items: &[String]) {
        if items.is_empty() {
            self.queues.remove(key);
        } else {
            self.queues.insert(key.to_owned(), items.to_vec());
        }
    }
}

pub fn state_dir_from_env(env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(value) = env("HERMES_TUI_STATE_DIR")
        && !value.trim().is_empty()
    {
        return Some(PathBuf::from(value.trim()));
    }
    for key in ["HERMES_HOME", "HERMES_RUST_HOME"] {
        if let Some(value) = env(key)
            && !value.trim().is_empty()
        {
            return Some(PathBuf::from(value.trim()));
        }
    }
    home_dir_from_env(&env).map(|home| home.join(".hermes"))
}

/// Priority: explicit CLI flag, `HERMES_TUI_STATE_DIR`, `HERMES_HOME`,
/// `HERMES_RUST_HOME`, then `~/.hermes` (`HOME` / `USERPROFILE`).
pub fn resolve_state_dir(
    flag: Option<&Path>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    if let Some(flag) = flag.filter(|path| !path.as_os_str().is_empty()) {
        return Some(flag.to_path_buf());
    }
    state_dir_from_env(env)
}

fn home_dir_from_env(env: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(home) = env("HOME").filter(|value| !value.trim().is_empty()) {
        return Some(PathBuf::from(home.trim()));
    }
    if let Some(profile) = env("USERPROFILE").filter(|value| !value.trim().is_empty()) {
        return Some(PathBuf::from(profile.trim()));
    }
    let drive = env("HOMEDRIVE").unwrap_or_default();
    let path = env("HOMEPATH").unwrap_or_default();
    if !drive.trim().is_empty() && !path.trim().is_empty() {
        return Some(PathBuf::from(format!("{}{}", drive.trim(), path.trim())));
    }
    None
}

pub fn expand_path_with(raw: &str, home: Option<&Path>) -> PathBuf {
    let raw = raw.trim();
    if raw == "~" {
        return home
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = home
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Expand a leading `~` or `~/` using the current process environment.
pub fn expand_path(raw: &str) -> PathBuf {
    let home = home_dir_from_env(&|key| std::env::var(key).ok());
    expand_path_with(raw, home.as_deref())
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static WRITE_LOCK: Mutex<()> = Mutex::new(());

pub fn atomic_write(path: &Path, content: &[u8], mode: u32) -> io::Result<()> {
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tui-state".to_owned());
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary =
        path.with_file_name(format!("{file_name}.tmp-{}-{counter}", std::process::id()));
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let result = (|| -> io::Result<()> {
        let mut file = options.open(&temporary)?;
        file.write_all(content)?;
        file.flush()?;
        drop(file);
        match std::fs::rename(&temporary, path) {
            Ok(()) => Ok(()),
            Err(error) => {
                #[cfg(windows)]
                {
                    if path.exists() {
                        std::fs::remove_file(path)?;
                        return std::fs::rename(&temporary, path);
                    }
                }
                Err(error)
            }
        }
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

pub fn write_text_file(path: &Path, content: &str) -> io::Result<()> {
    atomic_write(path, content.as_bytes(), 0o644)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_theme_and_queues_and_tolerates_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = TuiState::new();
        state.set_theme(ThemeName::Light);
        state.set_status_bar("compact");
        state.set_queue("sess-a", &["one".to_owned(), "two".to_owned()]);
        state.set_queue("sess-b", &[]);
        state.save(dir.path()).unwrap();
        state.set_indicator("kaomoji");
        state.set_battery_enabled(true);
        state.save(dir.path()).unwrap();
        let loaded = TuiState::load(dir.path());
        assert_eq!(loaded.theme_name(), Some(ThemeName::Light));
        assert_eq!(loaded.status_bar_mode(), Some("compact"));
        assert_eq!(loaded.indicator_style(), Some("kaomoji"));
        assert_eq!(loaded.battery_enabled(), Some(true));
        assert_eq!(loaded.queue_for("sess-a"), vec!["one", "two"]);
        assert!(loaded.queue_for("sess-b").is_empty());
        assert!(!loaded.queues.contains_key("sess-b"));

        std::fs::write(dir.path().join(STATE_FILE), "{not json").unwrap();
        let fallback = TuiState::load(dir.path());
        assert_eq!(fallback, TuiState::new());
    }

    #[test]
    fn resolves_state_dir_with_flag_env_and_home_precedence() {
        let flag = PathBuf::from("/flag/state");
        assert_eq!(
            resolve_state_dir(Some(&flag), |_| Some("/env".to_owned())),
            Some(flag)
        );
        assert_eq!(
            resolve_state_dir(None, |key| {
                (key == "HERMES_HOME").then(|| "/home/hermes".to_owned())
            }),
            Some(PathBuf::from("/home/hermes"))
        );
        assert_eq!(
            resolve_state_dir(None, |key| match key {
                "HOME" | "USERPROFILE" => Some("/home/user".to_owned()),
                _ => None,
            }),
            Some(PathBuf::from("/home/user/.hermes"))
        );
        assert_eq!(
            resolve_state_dir(None, |key| match key {
                "HOMEDRIVE" => Some("C:".to_owned()),
                "HOMEPATH" => Some("\\Users\\ada".to_owned()),
                _ => None,
            }),
            Some(PathBuf::from("C:\\Users\\ada").join(".hermes"))
        );
    }

    #[test]
    fn expands_tilde_and_writes_nested_files_atomically() {
        let home = Path::new("/home/user");
        assert_eq!(
            expand_path_with("~/notes/out.md", Some(home)),
            PathBuf::from("/home/user/notes/out.md")
        );
        assert_eq!(
            expand_path_with("relative.md", Some(home)),
            PathBuf::from("relative.md")
        );
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested/deeper/out.md");
        write_text_file(&target, "content").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "content");
    }
}

//! Plugin `ctx.set_config` writer and plugin-relative config path validation.
//!
//! Mirrors upstream `hermes_cli/plugins_state.py` (`_plugin_relative_segments`,
//! `save_plugin_setting`): keys are plugin-relative dotted paths (global roots, traversal and
//! cross-plugin paths are rejected before any read), writes merge into
//! `plugins.entries.<plugin>.settings.*` under a cross-process lock, refuse administrator-managed
//! keys and fail closed on malformed `config.yaml` instead of overwriting it.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use hermes_config::document as doc;
use hermes_config::profile_config;

use super::worker::WorkerError;

const RESERVED_ROOTS: [&str; 4] = ["model", "plugins", "security", "settings"];
const CONFIG_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const CONFIG_LOCK_STALE: Duration = Duration::from_secs(60);
const MAX_CONFIG_KEY_CHARS: usize = 128;

fn process_lock(profile: &Path) -> Arc<StdMutex<()>> {
    static LOCKS: LazyLock<StdMutex<BTreeMap<PathBuf, Arc<StdMutex<()>>>>> =
        LazyLock::new(|| StdMutex::new(BTreeMap::new()));
    let key = profile.to_path_buf();
    let mut locks = LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks
        .entry(key)
        .or_insert_with(|| Arc::new(StdMutex::new(())))
        .clone()
}

/// Validate and split a plugin-relative settings key (upstream `_plugin_relative_segments`).
pub fn validate_plugin_config_key(key: &str) -> Result<Vec<String>, String> {
    const MESSAGE: &str = "Expected a plugin-relative config key such as 'endpoint' or 'retry.policy'; global, cross-plugin, and traversal paths are forbidden";
    if key.is_empty() || key.contains('/') || key.contains('\\') {
        return Err(MESSAGE.to_owned());
    }
    let segments: Vec<String> = key.split('.').map(str::to_owned).collect();
    let first = segments[0].to_ascii_lowercase();
    if RESERVED_ROOTS.iter().any(|root| first == *root) {
        return Err(MESSAGE.to_owned());
    }
    for segment in &segments {
        if segment.is_empty()
            || segment.len() > MAX_CONFIG_KEY_CHARS
            || segment.chars().any(char::is_control)
            || !segment
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphanumeric())
            || !segment
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
        {
            return Err(MESSAGE.to_owned());
        }
    }
    Ok(segments)
}

/// Read the profile's user `config.yaml` as a JSON mapping, failing closed on malformed YAML.
pub fn read_profile_config_mapping(profile: &Path) -> Result<Value, String> {
    let text = profile_config::read_config(profile)
        .map_err(|error| format!("Could not read profile config: {error}"))?;
    if text.trim().is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    doc::parse_document(&text).map_err(|error| format!("Could not parse profile config: {error}"))
}

struct FileLock {
    path: PathBuf,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn stale_lock(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    metadata
        .modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age > CONFIG_LOCK_STALE)
}

fn acquire_file_lock(profile: &Path) -> Result<FileLock, WorkerError> {
    fs::create_dir_all(profile).map_err(|error| {
        WorkerError::Config(format!("create profile directory for config lock: {error}"))
    })?;
    let path = profile.join(".config.yaml.plugin.lock");
    let deadline = Instant::now() + CONFIG_LOCK_TIMEOUT;
    loop {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut handle) => {
                let _ = writeln!(handle, "{}", std::process::id());
                let _ = handle.flush();
                return Ok(FileLock { path });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if stale_lock(&path) {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                if Instant::now() >= deadline {
                    return Err(WorkerError::Config(
                        "timed out waiting for the profile config lock".to_owned(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                return Err(WorkerError::Config(format!(
                    "acquire profile config lock: {error}"
                )));
            }
        }
    }
}

/// Atomically write one plugin setting (`plugins.entries.<plugin>.settings.<key>`).
///
/// The caller must have validated `key` with [`validate_plugin_config_key`]. Returns the
/// resulting full dotted path so callers can update their in-memory config snapshot.
pub fn set_plugin_setting(
    profile: &Path,
    plugin_key: &str,
    key: &str,
    value: Value,
) -> Result<String, WorkerError> {
    let segments = validate_plugin_config_key(key).map_err(|message| WorkerError::Remote {
        type_name: "ValueError".to_owned(),
        message,
    })?;
    if plugin_key.trim().is_empty()
        || plugin_key.contains('/')
        || plugin_key.contains('\\')
        || plugin_key.contains("..")
        || plugin_key.chars().any(char::is_control)
    {
        return Err(WorkerError::Remote {
            type_name: "ValueError".to_owned(),
            message: format!("invalid plugin id {plugin_key:?} for plugin config write"),
        });
    }
    if hermes_config::managed::is_managed_install(profile) {
        return Err(WorkerError::Remote {
            type_name: "PermissionError".to_owned(),
            message: "Plugin settings cannot be changed in a managed install".to_owned(),
        });
    }
    let full_path = format!(
        "plugins.entries.{plugin_key}.settings.{}",
        segments.join(".")
    );
    if hermes_config::managed::is_key_managed(&full_path) {
        return Err(WorkerError::Remote {
            type_name: "PermissionError".to_owned(),
            message: format!("Plugin setting {full_path:?} is administrator-managed"),
        });
    }
    let lock = process_lock(profile);
    let _process_guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _file_lock = acquire_file_lock(profile)?;
    let text = profile_config::read_config(profile)
        .map_err(|error| WorkerError::Config(format!("read profile config: {error}")))?;
    let mut text = if text.trim().is_empty() {
        "{}\n".to_owned()
    } else {
        text
    };
    // Fail closed: parse first so malformed YAML is never silently replaced by a partial write.
    doc::parse_document(&text)
        .map_err(|error| WorkerError::Config(format!("parse profile config: {error}")))?;
    if text.trim() == "{}" {
        text = String::new();
    }
    let updated = doc::set_text(&text, &full_path, &value, false).map_err(|error| {
        WorkerError::Config(format!("update profile config at {full_path}: {error}"))
    })?;
    profile_config::write_config_text(profile, &updated)
        .map_err(|error| WorkerError::Config(format!("write profile config: {error}")))?;
    Ok(full_path)
}

//! Durable storage for session-backed OAuth flow records.
//!
//! The flow registry lives in memory while a flow is active, but its bounded snapshot
//! (`flow_id`, server, status, authorization URL, error) is mirrored to an injectable
//! [`OAuthFlowStore`]. The default [`FileOAuthFlowStore`] writes one `0600` JSON record per flow
//! under `<profile>/mcp-oauth-flows/` (directory `0700` on Unix), so a restarted gateway can still
//! report a terminal outcome and fail a pre-restart pending flow closed instead of accepting a
//! callback against dead state. PKCE verifiers, callback codes and token bytes are never stored
//! here; tokens remain owned by `TokenStorage`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::oauth::safe_filename;

pub const OAUTH_FLOW_DIR: &str = "mcp-oauth-flows";
pub const MAX_FLOW_RECORDS: usize = 64;
const MAX_FLOW_ID_CHARS: usize = 128;
const MAX_SERVER_NAME_CHARS: usize = 256;
const MAX_AUTH_URL_CHARS: usize = 8192;
const MAX_ERROR_CHARS: usize = 2048;
const MAX_FLOW_TOOLS: usize = 64;
const MAX_FLOW_TOOL_NAME_CHARS: usize = 128;
const MAX_FLOW_TOOL_DESCRIPTION_CHARS: usize = 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Bound persisted tool rows to upstream's `{name, description}` shape.
pub fn normalize_flow_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|row| {
            let object = row.as_object()?;
            let name = object.get("name")?.as_str()?.trim();
            if name.is_empty() || name.chars().any(char::is_control) {
                return None;
            }
            let name: String = name.chars().take(MAX_FLOW_TOOL_NAME_CHARS).collect();
            let description = object
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let description: String = description
                .chars()
                .filter(|ch| *ch != '\0')
                .take(MAX_FLOW_TOOL_DESCRIPTION_CHARS)
                .collect();
            Some(json!({"name": name, "description": description}))
        })
        .take(MAX_FLOW_TOOLS)
        .collect()
}

/// Normalize a persisted discovery error (bounded, NUL-free, empty -> None).
pub fn normalize_discovery_error(message: Option<&str>) -> Option<String> {
    let filtered: String = message?.chars().filter(|ch| *ch != '\0').collect();
    let trimmed = filtered.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(MAX_ERROR_CHARS).collect())
}

/// One persisted flow snapshot. `status` is one of `pending`, `approved`, `error`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OAuthFlowRecord {
    pub flow_id: String,
    pub server_name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub created_at: f64,
    #[serde(default)]
    pub updated_at: f64,
    /// Discovered tool rows retained across restarts for terminal approvals.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Value>,
    /// Sanitized discovery error attached to an approved flow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_error: Option<String>,
}

impl OAuthFlowRecord {
    /// Validate bounds and shapes before a record is persisted or trusted on load.
    pub fn validate(&self) -> Result<(), String> {
        let flow_id = self.flow_id.trim();
        if flow_id.is_empty()
            || flow_id.chars().count() > MAX_FLOW_ID_CHARS
            || flow_id.chars().any(char::is_control)
        {
            return Err("flow_id is empty or invalid".to_owned());
        }
        let server_name = self.server_name.trim();
        if server_name.is_empty()
            || server_name.chars().count() > MAX_SERVER_NAME_CHARS
            || server_name.chars().any(char::is_control)
        {
            return Err("server_name is empty or invalid".to_owned());
        }
        if !matches!(self.status.as_str(), "pending" | "approved" | "error") {
            return Err("status must be pending, approved or error".to_owned());
        }
        if let Some(url) = self.authorization_url.as_deref() {
            if url.chars().count() > MAX_AUTH_URL_CHARS || url.chars().any(char::is_control) {
                return Err("authorization_url is invalid or too long".to_owned());
            }
            let parsed = reqwest::Url::parse(url)
                .map_err(|_| "authorization_url is not a valid URL".to_owned())?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err("authorization_url must be an absolute http(s) URL".to_owned());
            }
        }
        if let Some(message) = self.error_message.as_deref()
            && message.chars().count() > MAX_ERROR_CHARS
        {
            return Err("error_message is too long".to_owned());
        }
        if self.tools.len() > MAX_FLOW_TOOLS {
            return Err("tools list is too long".to_owned());
        }
        for tool in &self.tools {
            let Some(object) = tool.as_object() else {
                return Err("tools entries must be {name, description} objects".to_owned());
            };
            let Some(name) = object.get("name").and_then(Value::as_str) else {
                return Err("tool row is missing a name".to_owned());
            };
            if name.trim().is_empty()
                || name.chars().any(char::is_control)
                || name.chars().count() > MAX_FLOW_TOOL_NAME_CHARS
            {
                return Err("tool row name is invalid".to_owned());
            }
            if let Some(description) = object.get("description") {
                let Some(description) = description.as_str() else {
                    return Err("tool row description must be a string".to_owned());
                };
                if description.contains('\0')
                    || description.chars().count() > MAX_FLOW_TOOL_DESCRIPTION_CHARS
                {
                    return Err("tool row description is invalid".to_owned());
                }
            }
        }
        if let Some(message) = self.discovery_error.as_deref()
            && (message.chars().count() > MAX_ERROR_CHARS || message.contains('\0'))
        {
            return Err("discovery_error is invalid or too long".to_owned());
        }
        if !self.created_at.is_finite() || self.created_at < 0.0 {
            return Err("created_at must be a finite timestamp".to_owned());
        }
        if !self.updated_at.is_finite() || self.updated_at < 0.0 {
            return Err("updated_at must be a finite timestamp".to_owned());
        }
        Ok(())
    }
}

/// Injectable flow-record storage shared by one registry instance.
pub trait OAuthFlowStore: Send + Sync {
    fn save(&self, profile_home: &Path, record: &OAuthFlowRecord) -> Result<(), String>;
    fn load(&self, profile_home: &Path) -> Result<Vec<OAuthFlowRecord>, String>;
    fn remove(&self, profile_home: &Path, flow_id: &str) -> Result<(), String>;
}

fn normalize_home(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Bounded in-memory store for tests and embedders.
#[derive(Clone, Default)]
pub struct MemoryOAuthFlowStore {
    records: Arc<Mutex<BTreeMap<PathBuf, BTreeMap<String, OAuthFlowRecord>>>>,
}

impl MemoryOAuthFlowStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of stored records for one profile, ordered by flow id.
    pub fn records(&self, profile_home: &Path) -> Vec<OAuthFlowRecord> {
        let key = normalize_home(profile_home);
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .map(|entries| entries.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn record(&self, profile_home: &Path, flow_id: &str) -> Option<OAuthFlowRecord> {
        self.records(profile_home)
            .into_iter()
            .find(|record| record.flow_id == flow_id)
    }

    pub fn len(&self, profile_home: &Path) -> usize {
        self.records(profile_home).len()
    }

    pub fn is_empty(&self, profile_home: &Path) -> bool {
        self.len(profile_home) == 0
    }
}

impl OAuthFlowStore for MemoryOAuthFlowStore {
    fn save(&self, profile_home: &Path, record: &OAuthFlowRecord) -> Result<(), String> {
        record.validate()?;
        let key = normalize_home(profile_home);
        let mut guard = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries = guard.entry(key).or_default();
        entries.insert(record.flow_id.clone(), record.clone());
        while entries.len() > MAX_FLOW_RECORDS {
            let oldest = entries
                .values()
                .min_by(|left, right| {
                    left.updated_at
                        .total_cmp(&right.updated_at)
                        .then_with(|| left.created_at.total_cmp(&right.created_at))
                        .then_with(|| left.flow_id.cmp(&right.flow_id))
                })
                .map(|entry| entry.flow_id.clone());
            match oldest {
                Some(id) => {
                    entries.remove(&id);
                }
                None => break,
            }
        }
        Ok(())
    }

    fn load(&self, profile_home: &Path) -> Result<Vec<OAuthFlowRecord>, String> {
        Ok(self.records(profile_home))
    }

    fn remove(&self, profile_home: &Path, flow_id: &str) -> Result<(), String> {
        let key = normalize_home(profile_home);
        let mut guard = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entries) = guard.get_mut(&key) {
            entries.remove(flow_id);
            if entries.is_empty() {
                guard.remove(&key);
            }
        }
        Ok(())
    }
}

/// Default file-backed store: `<profile>/mcp-oauth-flows/<safe-flow-id>.json`.
#[derive(Clone, Copy, Debug, Default)]
pub struct FileOAuthFlowStore;

impl FileOAuthFlowStore {
    pub fn new() -> Self {
        Self
    }

    pub fn dir(profile_home: &Path) -> PathBuf {
        profile_home.join(OAUTH_FLOW_DIR)
    }

    pub fn path(profile_home: &Path, flow_id: &str) -> PathBuf {
        Self::dir(profile_home).join(format!("{}.json", safe_filename(flow_id)))
    }
}

#[cfg(unix)]
fn tighten_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn tighten_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    tighten_dir(parent)?;
    let temp = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("flow"),
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

impl OAuthFlowStore for FileOAuthFlowStore {
    fn save(&self, profile_home: &Path, record: &OAuthFlowRecord) -> Result<(), String> {
        record.validate()?;
        let bytes = serde_json::to_vec(record).map_err(|error| error.to_string())?;
        write_private(&Self::path(profile_home, &record.flow_id), &bytes)
            .map_err(|error| error.to_string())
    }

    fn load(&self, profile_home: &Path) -> Result<Vec<OAuthFlowRecord>, String> {
        let dir = Self::dir(profile_home);
        let Ok(entries) = fs::read_dir(&dir) else {
            return Ok(Vec::new());
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|value| value.to_str()) != Some("json")
            {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            let Ok(record) =
                serde_json::from_str::<OAuthFlowRecord>(text.trim_start_matches('\u{feff}'))
            else {
                continue;
            };
            if record.validate().is_ok() {
                records.push(record);
            }
        }
        records.sort_by(|left, right| {
            left.created_at
                .total_cmp(&right.created_at)
                .then_with(|| left.flow_id.cmp(&right.flow_id))
        });
        if records.len() > MAX_FLOW_RECORDS {
            let skip = records.len() - MAX_FLOW_RECORDS;
            records.drain(..skip);
        }
        Ok(records)
    }

    fn remove(&self, profile_home: &Path, flow_id: &str) -> Result<(), String> {
        let path = Self::path(profile_home, flow_id);
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(flow_id: &str, status: &str) -> OAuthFlowRecord {
        OAuthFlowRecord {
            flow_id: flow_id.to_owned(),
            server_name: "remote".to_owned(),
            status: status.to_owned(),
            authorization_url: Some("https://idp.example.test/authorize?state=abc".to_owned()),
            error_message: None,
            created_at: 100.0,
            updated_at: 100.0,
            tools: Vec::new(),
            discovery_error: None,
        }
    }

    #[test]
    fn validates_records_fail_closed() {
        assert!(record("flow-1", "pending").validate().is_ok());
        let mut bad = record("flow-1", "pending");
        bad.status = "running".to_owned();
        assert!(bad.validate().is_err());
        let mut bad = record("flow-1", "pending");
        bad.flow_id = "\n".to_owned();
        assert!(bad.validate().is_err());
        let mut bad = record("flow-1", "pending");
        bad.authorization_url = Some("javascript:alert(1)".to_owned());
        assert!(bad.validate().is_err());
        let mut bad = record("flow-1", "pending");
        bad.error_message = Some("x".repeat(MAX_ERROR_CHARS + 1));
        assert!(bad.validate().is_err());
        let mut bad = record("flow-1", "pending");
        bad.created_at = f64::NAN;
        assert!(bad.validate().is_err());

        // Tool rows and discovery_error are bounded and shape-checked.
        let mut with_tools = record("flow-tools", "approved");
        with_tools.tools = normalize_flow_tools(&[
            json!({"name": "echo", "description": "Echo"}),
            json!({"name": "  ", "description": "drop"}),
            json!({"name": "no-description"}),
        ]);
        assert_eq!(with_tools.tools.len(), 2);
        assert_eq!(with_tools.tools[1]["description"], json!(""));
        with_tools.discovery_error = normalize_discovery_error(Some("  HTTP 401 \0 "));
        assert_eq!(with_tools.discovery_error.as_deref(), Some("HTTP 401"));
        assert!(with_tools.validate().is_ok());

        let mut too_many = record("flow-many", "approved");
        too_many.tools = (0..MAX_FLOW_TOOLS + 1)
            .map(|index| json!({"name": format!("tool-{index}"), "description": ""}))
            .collect();
        assert!(too_many.validate().is_err());
        let mut bad_tool = record("flow-bad", "approved");
        bad_tool.tools = vec![json!({"name": "bad\nname"})];
        assert!(bad_tool.validate().is_err());
        let mut bad_description = record("flow-bad-desc", "approved");
        bad_description.tools = vec![
            json!({"name": "ok", "description": "x".repeat(MAX_FLOW_TOOL_DESCRIPTION_CHARS + 1)}),
        ];
        assert!(bad_description.validate().is_err());
        let mut bad_discovery = record("flow-bad-discovery", "approved");
        bad_discovery.discovery_error = Some("x".repeat(MAX_ERROR_CHARS + 1));
        assert!(bad_discovery.validate().is_err());
    }

    #[test]
    fn memory_store_bounds_and_removes() {
        let store = MemoryOAuthFlowStore::new();
        let home = tempfile::tempdir().unwrap();
        for index in 0..(MAX_FLOW_RECORDS + 5) {
            let mut entry = record(&format!("flow-{index:03}"), "error");
            entry.created_at = index as f64;
            entry.updated_at = index as f64;
            entry.authorization_url = None;
            store.save(home.path(), &entry).unwrap();
        }
        assert_eq!(store.len(home.path()), MAX_FLOW_RECORDS);
        assert!(store.record(home.path(), "flow-000").is_none());
        assert!(store.record(home.path(), "flow-068").is_some());
        store.remove(home.path(), "flow-068").unwrap();
        assert_eq!(store.len(home.path()), MAX_FLOW_RECORDS - 1);
        assert!(store.record(home.path(), "flow-068").is_none());
    }

    #[test]
    fn file_store_round_trips_private_records_and_skips_corrupt() {
        let home = tempfile::tempdir().unwrap();
        let store = FileOAuthFlowStore;
        let entry = record("flow-file", "pending");
        store.save(home.path(), &entry).unwrap();
        let loaded = store.load(home.path()).unwrap();
        assert_eq!(loaded, vec![entry.clone()]);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                &fs::read_to_string(FileOAuthFlowStore::path(home.path(), "flow-file")).unwrap()
            )
            .unwrap()["flow_id"],
            json!("flow-file")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(FileOAuthFlowStore::dir(home.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let file_mode = fs::metadata(FileOAuthFlowStore::path(home.path(), "flow-file"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }
        fs::write(FileOAuthFlowStore::path(home.path(), "broken"), "{not json").unwrap();
        let mut bad = record("bad-status", "weird");
        bad.authorization_url = None;
        let bytes = serde_json::to_vec(&bad).unwrap();
        fs::write(FileOAuthFlowStore::path(home.path(), "bad-status"), bytes).unwrap();
        assert_eq!(store.load(home.path()).unwrap(), vec![entry]);
        store.remove(home.path(), "flow-file").unwrap();
        assert!(store.load(home.path()).unwrap().is_empty());
        store.remove(home.path(), "flow-file").unwrap();
    }
}

//! Session-key → session-id routing index for messaging platforms (upstream `SessionStore`
//! entries in `sessions/sessions.json`, reduced to the route itself).
//!
//! The index is kept in `<profile>/sessions/gateway_routes.json` keyed by the shared session key;
//! each entry stores the routed session id, source identity, owning gateway pid and any durable
//! pending inbound events used to resume a queue or interrupted turn after a restart. It is this
//! port's own file: upstream's richer `sessions.json` (reset policies, compression tips, expiry)
//! is not written beyond those bounded fields; a route changes only on `/new`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use hermes_contracts::SessionId;
use serde::{Deserialize, Serialize};

use crate::platform::MessageEvent;
use crate::platform::SessionSource;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RouteEntry {
    pub session_id: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<MessageEvent>,
}

impl RouteEntry {
    fn new(session_id: String, now: String) -> Self {
        Self {
            session_id,
            created_at: now.clone(),
            updated_at: now,
            platform: None,
            chat_id: None,
            chat_type: None,
            thread_id: None,
            user_id: None,
            profile: None,
            owner_pid: None,
            pending: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub struct RouteIndex {
    path: PathBuf,
    entries: Mutex<BTreeMap<String, RouteEntry>>,
}

/// Upstream `new_session_id`: `%Y%m%d_%H%M%S_` plus 8 random hex digits, local time.
pub fn new_session_id() -> SessionId {
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("{stamp}_{}", &random[..8])
        .parse()
        .expect("generated session IDs are valid")
}

fn now_iso() -> String {
    chrono::Local::now().to_rfc3339()
}

impl RouteIndex {
    pub fn open(profile_root: &Path) -> io::Result<Self> {
        Self::at(profile_root.join("sessions").join("gateway_routes.json"))
    }

    pub fn at(path: PathBuf) -> io::Result<Self> {
        let entries = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                eprintln!(
                    "[gateway] ignoring unreadable route index {}: {error}",
                    path.display()
                );
                BTreeMap::new()
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error),
        };
        Ok(Self {
            path,
            entries: Mutex::new(entries),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, RouteEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Profile root this route file belongs to (`<root>/sessions/gateway_routes.json`).
    pub fn profile_root(&self) -> PathBuf {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        if parent.file_name().and_then(|name| name.to_str()) == Some("sessions") {
            parent
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        } else {
            parent.to_path_buf()
        }
    }

    fn entry_for<'a>(
        entries: &'a mut BTreeMap<String, RouteEntry>,
        key: &str,
    ) -> &'a mut RouteEntry {
        let now = now_iso();
        entries
            .entry(key.to_owned())
            .or_insert_with(|| RouteEntry::new(new_session_id().to_string(), now))
    }

    /// Record the sharing platform source on the key's route for ownership visibility.
    pub fn record_source(
        &self,
        key: &str,
        source: &SessionSource,
        profile: Option<&str>,
    ) -> io::Result<()> {
        let mut entries = self.lock();
        let entry = Self::entry_for(&mut entries, key);
        entry.platform = Some(source.platform.to_string());
        entry.chat_id = Some(source.chat_id.clone());
        entry.chat_type = Some(source.chat_type.as_str().to_owned());
        entry.thread_id = source.thread_id.clone().filter(|id| !id.is_empty());
        entry.user_id = source.user_id.clone().filter(|id| !id.is_empty());
        entry.profile = profile.map(str::to_owned);
        entry.owner_pid = Some(std::process::id());
        entry.updated_at = now_iso();
        self.save(&entries)
    }

    /// Append a pending inbound event for restart/queue recovery; exact duplicates replay once.
    pub fn append_pending(&self, key: &str, event: &MessageEvent) -> io::Result<()> {
        let mut entries = self.lock();
        let entry = Self::entry_for(&mut entries, key);
        if !entry.pending.contains(event) {
            entry.pending.push(event.clone());
            entry.updated_at = now_iso();
            self.save(&entries)?;
        }
        Ok(())
    }

    /// Remove the first matching pending event after it completed or was intentionally dropped.
    pub fn remove_pending(&self, key: &str, event: &MessageEvent) -> io::Result<()> {
        let mut entries = self.lock();
        let Some(entry) = entries.get_mut(key) else {
            return Ok(());
        };
        if let Some(index) = entry.pending.iter().position(|pending| pending == event) {
            entry.pending.remove(index);
            entry.updated_at = now_iso();
            self.save(&entries)?;
        }
        Ok(())
    }

    pub fn clear_pending(&self, key: &str) -> io::Result<()> {
        let mut entries = self.lock();
        let Some(entry) = entries.get_mut(key) else {
            return Ok(());
        };
        if !entry.pending.is_empty() {
            entry.pending.clear();
            entry.updated_at = now_iso();
            self.save(&entries)?;
        }
        Ok(())
    }

    pub fn pending_for(&self, key: &str) -> Vec<MessageEvent> {
        self.lock()
            .get(key)
            .map(|entry| entry.pending.clone())
            .unwrap_or_default()
    }

    /// Pending events across every route, in deterministic key/arrival order.
    pub fn pending_events(&self) -> Vec<(String, MessageEvent)> {
        self.lock()
            .iter()
            .flat_map(|(key, entry)| {
                entry
                    .pending
                    .iter()
                    .cloned()
                    .map(move |event| (key.clone(), event))
            })
            .collect()
    }

    pub fn pending_len(&self) -> usize {
        self.lock().values().map(|entry| entry.pending.len()).sum()
    }

    pub fn entry(&self, key: &str) -> Option<RouteEntry> {
        self.lock().get(key).cloned()
    }

    /// Every routed session key in deterministic order.
    pub fn keys(&self) -> Vec<String> {
        self.lock().keys().cloned().collect()
    }

    fn save(&self, entries: &BTreeMap<String, RouteEntry>) -> io::Result<()> {
        let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(&mut file, entries)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist(&self.path).map_err(|error| error.error)?;
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<SessionId> {
        self.lock()
            .get(key)
            .and_then(|entry| entry.session_id.parse().ok())
    }

    /// The key's session, created (and persisted) when it has none.
    pub fn get_or_create(&self, key: &str) -> io::Result<SessionId> {
        let mut entries = self.lock();
        if let Some(id) = entries
            .get(key)
            .and_then(|entry| entry.session_id.parse::<SessionId>().ok())
        {
            return Ok(id);
        }
        let id = new_session_id();
        let now = now_iso();
        let mut entry = RouteEntry::new(id.to_string(), now);
        entry.owner_pid = Some(std::process::id());
        entries.insert(key.to_owned(), entry);
        self.save(&entries)?;
        Ok(id)
    }

    /// Point the key at a fresh session. Returns the new id and the previous one, if any.
    pub fn reset(&self, key: &str) -> io::Result<(SessionId, Option<SessionId>)> {
        let mut entries = self.lock();
        let previous = entries
            .get(key)
            .and_then(|entry| entry.session_id.parse::<SessionId>().ok());
        let id = new_session_id();
        let now = now_iso();
        let mut entry = RouteEntry::new(id.to_string(), now);
        entry.owner_pid = Some(std::process::id());
        entries.insert(key.to_owned(), entry);
        self.save(&entries)?;
        Ok((id, previous))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_use_the_upstream_shape() {
        let id = new_session_id().to_string();
        let pattern = regex::Regex::new(r"^\d{8}_\d{6}_[0-9a-f]{8}$").unwrap();
        assert!(pattern.is_match(&id), "{id}");
    }

    #[test]
    fn routes_persist_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let index = RouteIndex::open(dir.path()).unwrap();
        assert!(index.get("k").is_none());
        let first = index.get_or_create("k").unwrap();
        assert_eq!(index.get_or_create("k").unwrap(), first);
        let reopened = RouteIndex::open(dir.path()).unwrap();
        assert_eq!(reopened.get("k"), Some(first.clone()));
        let (second, previous) = reopened.reset("k").unwrap();
        assert_eq!(previous, Some(first.clone()));
        assert_ne!(second, first);
        assert_eq!(RouteIndex::open(dir.path()).unwrap().get("k"), Some(second));
    }

    #[test]
    fn routes_persist_source_and_pending_events_for_restart() {
        let dir = tempfile::tempdir().unwrap();
        let index = RouteIndex::open(dir.path()).unwrap();
        let mut source = SessionSource::new(crate::platform::PlatformId::new("telegram"), "42");
        source.user_id = Some("42".into());
        let event = MessageEvent::text(source.clone(), "queued");
        index
            .record_source("agent:main:telegram:dm:42", &source, None)
            .unwrap();
        index
            .append_pending("agent:main:telegram:dm:42", &event)
            .unwrap();
        index
            .append_pending("agent:main:telegram:dm:42", &event)
            .unwrap();
        let reopened = RouteIndex::open(dir.path()).unwrap();
        let entry = reopened.entry("agent:main:telegram:dm:42").unwrap();
        assert_eq!(entry.platform.as_deref(), Some("telegram"));
        assert_eq!(entry.chat_id.as_deref(), Some("42"));
        assert_eq!(entry.owner_pid, Some(std::process::id()));
        assert_eq!(entry.pending, vec![event.clone()]);
        assert_eq!(reopened.profile_root(), dir.path());
        reopened
            .remove_pending("agent:main:telegram:dm:42", &event)
            .unwrap();
        assert_eq!(RouteIndex::open(dir.path()).unwrap().pending_len(), 0);
    }
}

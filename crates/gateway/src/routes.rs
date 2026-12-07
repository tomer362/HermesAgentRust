//! Session-key → session-id routing index for messaging platforms (upstream `SessionStore`
//! entries in `sessions/sessions.json`, reduced to the route itself).
//!
//! The index is kept in `<profile>/sessions/gateway_routes.json` as
//! `{"<session key>": {"session_id", "created_at", "updated_at"}}`. It is this port's own file:
//! upstream's richer `sessions.json` (origins, reset policies, compression tips, expiry) is not
//! written, and idle/daily session resets are not ported; a route changes only on `/new`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use hermes_contracts::SessionId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteEntry {
    pub session_id: String,
    pub created_at: String,
    pub updated_at: String,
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
        entries.insert(
            key.to_owned(),
            RouteEntry {
                session_id: id.to_string(),
                created_at: now.clone(),
                updated_at: now,
            },
        );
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
        entries.insert(
            key.to_owned(),
            RouteEntry {
                session_id: id.to_string(),
                created_at: now.clone(),
                updated_at: now,
            },
        );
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
}

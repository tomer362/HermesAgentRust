//! Task-scoped snapshot id stores (`modal_snapshots.json`, `vercel_sandbox_snapshots.json`).
//!
//! Atomic read-modify-write JSON files under the profile home; a failed snapshot restore can
//! drop only the matching recorded id.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde_json::Value;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub struct SnapshotStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl SnapshotStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> BTreeMap<String, String> {
        let Ok(text) = fs::read_to_string(&self.path) else {
            return BTreeMap::new();
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
        else {
            return BTreeMap::new();
        };
        map.into_iter()
            .filter_map(|(key, value)| value.as_str().map(|text| (key, text.to_owned())))
            .collect()
    }

    fn update(&self, change: impl FnOnce(&mut BTreeMap<String, String>)) -> io::Result<()> {
        let _guard = lock(&self.lock);
        let mut snapshots = self.load();
        change(&mut snapshots);
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut temporary = tempfile::NamedTempFile::new_in(
            self.path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new(".")),
        )?;
        let body = serde_json::to_vec(&snapshots).map_err(io::Error::other)?;
        temporary.write_all(&body)?;
        temporary
            .persist(&self.path)
            .map_err(|error| error.error)?;
        Ok(())
    }

    /// Modal restore candidate: namespaced `direct:<task>` wins over the legacy bare key.
    pub fn modal_restore_candidate(&self, task_id: &str) -> (Option<String>, bool) {
        let snapshots = self.load();
        if let Some(snapshot) = snapshots.get(&format!("direct:{task_id}"))
            && !snapshot.is_empty()
        {
            return (Some(snapshot.clone()), false);
        }
        if let Some(snapshot) = snapshots.get(task_id)
            && !snapshot.is_empty()
        {
            return (Some(snapshot.clone()), true);
        }
        (None, false)
    }

    pub fn modal_store(&self, task_id: &str, snapshot_id: &str) -> io::Result<()> {
        self.update(|snapshots| {
            snapshots.insert(format!("direct:{task_id}"), snapshot_id.to_owned());
            snapshots.remove(task_id);
        })
    }

    /// Delete the task's snapshot when it matches `snapshot_id` (or always when `None`).
    pub fn modal_delete(&self, task_id: &str, snapshot_id: Option<&str>) -> io::Result<()> {
        self.update(|snapshots| {
            for key in [format!("direct:{task_id}"), task_id.to_owned()] {
                if let Some(current) = snapshots.get(&key)
                    && snapshot_id.is_none_or(|wanted| wanted == current)
                {
                    snapshots.remove(&key);
                }
            }
        })
    }

    pub fn vercel_get(&self, task_id: &str) -> Option<String> {
        self.load()
            .get(task_id)
            .filter(|value| !value.is_empty())
            .cloned()
    }

    pub fn vercel_store(&self, task_id: &str, snapshot_id: &str) -> io::Result<()> {
        if task_id.is_empty() || snapshot_id.is_empty() {
            return Ok(());
        }
        self.update(|snapshots| {
            snapshots.insert(task_id.to_owned(), snapshot_id.to_owned());
        })
    }

    pub fn vercel_delete(&self, task_id: &str, snapshot_id: &str) -> io::Result<()> {
        self.update(|snapshots| {
            if snapshots.get(task_id).map(String::as_str) == Some(snapshot_id) {
                snapshots.remove(task_id);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modal_namespaced_key_wins_and_legacy_key_is_migrated_or_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new(dir.path().join("modal_snapshots.json"));
        fs::write(
            store.path(),
            r#"{"task-1":"sn_legacy","other":"sn_other"}"#,
        )
        .unwrap();
        assert_eq!(
            store.modal_restore_candidate("task-1"),
            (Some("sn_legacy".into()), true)
        );
        store.modal_store("task-1", "sn_new").unwrap();
        assert_eq!(
            store.modal_restore_candidate("task-1"),
            (Some("sn_new".into()), false)
        );
        assert_eq!(store.modal_restore_candidate("other"), (Some("sn_other".into()), true));
        store.modal_delete("task-1", Some("sn_old")).unwrap();
        assert_eq!(
            store.modal_restore_candidate("task-1").0.as_deref(),
            Some("sn_new")
        );
        store.modal_delete("task-1", Some("sn_new")).unwrap();
        assert_eq!(store.modal_restore_candidate("task-1"), (None, false));
    }

    #[test]
    fn vercel_snapshot_round_trips_and_only_deletes_matching_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new(dir.path().join("vercel_sandbox_snapshots.json"));
        assert_eq!(store.vercel_get("task"), None);
        store.vercel_store("task", "snap-1").unwrap();
        assert_eq!(store.vercel_get("task").as_deref(), Some("snap-1"));
        store.vercel_delete("task", "snap-2").unwrap();
        assert_eq!(store.vercel_get("task").as_deref(), Some("snap-1"));
        store.vercel_delete("task", "snap-1").unwrap();
        assert_eq!(store.vercel_get("task"), None);
        // A malformed store reads as empty instead of failing callers.
        fs::write(store.path(), "{not json").unwrap();
        assert_eq!(store.vercel_get("task"), None);
    }
}

//! Per-profile MCP connection ownership and adoption ledger.
//!
//! Mirrors the session layer's cross-profile adoption contract as an injectable ledger for the
//! standalone supervisor and other hosts: one profile owns a live connection (with its resolved
//! identity digest, never credentials), and other profiles may adopt it only when the owner is
//! present and the identity digest matches. Re-registering an owner with a different identity (or
//! removing it) evicts every adopter and reports that list so callers can fail their next calls
//! closed / reconnect. OAuth and stdio connections are not adoptable (`identity: None`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

/// Why an adoption request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnershipError {
    NoOwner,
    SameProfile,
    NotAdoptable,
    IdentityMismatch,
}

impl std::fmt::Display for OwnershipError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::NoOwner => "no owner connection exists for this profile/server",
            Self::SameProfile => "the owning profile cannot adopt its own connection",
            Self::NotAdoptable => "this connection kind cannot be adopted",
            Self::IdentityMismatch => "owner connection identity does not match",
        })
    }
}

impl std::error::Error for OwnershipError {}

/// One live connection's ownership record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionOwnership {
    pub owner_profile: PathBuf,
    pub server_name: String,
    pub identity: Option<String>,
    pub generation: u64,
    pub adopted_by: BTreeSet<PathBuf>,
}

impl ConnectionOwnership {
    pub fn adopters(&self) -> Vec<PathBuf> {
        self.adopted_by.iter().cloned().collect()
    }

    pub fn is_adopted_by(&self, profile: &Path) -> bool {
        self.adopted_by.contains(&normalize(profile))
    }
}

/// Result of registering/replacing an owner: the previous identity and any evicted adopters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnershipChange {
    pub previous_identity: Option<String>,
    pub evicted: Vec<PathBuf>,
}

/// Injectable durable ownership storage keyed by the owning profile home. Implementations store
/// only paths, server names and identity digests (never credentials).
pub trait OwnershipStore: Send + Sync {
    fn load(&self, owner_profile: &Path) -> Result<Vec<ConnectionOwnership>, String>;
    fn save(&self, owner_profile: &Path, entries: &[ConnectionOwnership]) -> Result<(), String>;
}

#[derive(Clone, Default)]
struct MemoryOwnershipState {
    records: BTreeMap<PathBuf, Vec<ConnectionOwnership>>,
}

/// In-memory ownership store for tests and embedders (survives ledger re-creation).
#[derive(Clone, Default)]
pub struct MemoryOwnershipStore {
    state: Arc<Mutex<MemoryOwnershipState>>,
}

impl MemoryOwnershipStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn records(&self, owner_profile: &Path) -> Vec<ConnectionOwnership> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .records
            .get(&normalize(owner_profile))
            .cloned()
            .unwrap_or_default()
    }
}

impl OwnershipStore for MemoryOwnershipStore {
    fn load(&self, owner_profile: &Path) -> Result<Vec<ConnectionOwnership>, String> {
        Ok(self.records(owner_profile))
    }

    fn save(&self, owner_profile: &Path, entries: &[ConnectionOwnership]) -> Result<(), String> {
        let profile = normalize(owner_profile);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries.is_empty() {
            state.records.remove(&profile);
        } else {
            state.records.insert(profile, entries.to_vec());
        }
        Ok(())
    }
}

/// Default file-backed ownership store: `<profile>/cache/mcp_ownership.json` (0600, atomic).
#[derive(Clone, Copy, Debug, Default)]
pub struct FileOwnershipStore;

#[derive(Serialize, Deserialize)]
struct StoredOwnershipRecord {
    owner_profile: PathBuf,
    server_name: String,
    identity: Option<String>,
    generation: u64,
    adopted_by: Vec<PathBuf>,
}

impl FileOwnershipStore {
    pub fn new() -> Self {
        Self
    }

    pub fn path(owner_profile: &Path) -> PathBuf {
        owner_profile.join("cache").join("mcp_ownership.json")
    }
}

fn valid_owner_record(entry: &ConnectionOwnership) -> bool {
    let server = entry.server_name.trim();
    if server.is_empty() || server.chars().count() > 256 || server.chars().any(char::is_control) {
        return false;
    }
    if let Some(identity) = entry.identity.as_deref()
        && (identity.is_empty()
            || identity.chars().count() > 256
            || identity.chars().any(char::is_control))
    {
        return false;
    }
    entry.adopted_by.len() <= 256
}

#[cfg(unix)]
fn ensure_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "ownership path has no parent")
    })?;
    ensure_private_dir(parent)?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("ownership"),
        std::process::id()
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o600);
    let mut file = options.open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "ownership path has no parent")
    })?;
    ensure_private_dir(parent)?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("ownership"),
        std::process::id()
    ));
    let mut file = fs::File::create(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

impl OwnershipStore for FileOwnershipStore {
    fn load(&self, owner_profile: &Path) -> Result<Vec<ConnectionOwnership>, String> {
        let path = Self::path(owner_profile);
        let Ok(text) = fs::read_to_string(&path) else {
            return Ok(Vec::new());
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return Ok(Vec::new());
        };
        let mut entries = Vec::new();
        for item in value
            .get("owners")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            let Ok(stored) = serde_json::from_value::<StoredOwnershipRecord>(item.clone()) else {
                continue;
            };
            let owner_profile = if stored.owner_profile.as_os_str().is_empty() {
                normalize(owner_profile)
            } else {
                normalize(&stored.owner_profile)
            };
            let entry = ConnectionOwnership {
                owner_profile,
                server_name: stored.server_name,
                identity: stored.identity,
                generation: stored.generation,
                adopted_by: stored
                    .adopted_by
                    .into_iter()
                    .map(|path| normalize(&path))
                    .collect(),
            };
            if valid_owner_record(&entry) {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    fn save(&self, owner_profile: &Path, entries: &[ConnectionOwnership]) -> Result<(), String> {
        let path = Self::path(owner_profile);
        if entries.is_empty() {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
            return Ok(());
        }
        let recorded: Vec<StoredOwnershipRecord> = entries
            .iter()
            .filter(|entry| valid_owner_record(entry))
            .map(|entry| StoredOwnershipRecord {
                owner_profile: entry.owner_profile.clone(),
                server_name: entry.server_name.clone(),
                identity: entry.identity.clone(),
                generation: entry.generation,
                adopted_by: entry.adopted_by.iter().cloned().collect(),
            })
            .collect();
        let value = serde_json::json!({"version": 1, "owners": recorded});
        let bytes = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
        write_private(&path, &bytes).map_err(|error| error.to_string())
    }
}

type OwnerKey = (PathBuf, String);

#[derive(Default)]
struct LedgerInner {
    entries: BTreeMap<OwnerKey, ConnectionOwnership>,
    next_generation: u64,
    store: Option<Arc<dyn OwnershipStore>>,
    hydrated: BTreeSet<PathBuf>,
}

/// Bounded ownership/adoption ledger with an optional durable store.
#[derive(Clone, Default)]
pub struct OwnershipLedger {
    inner: Arc<Mutex<LedgerInner>>,
}

impl std::fmt::Debug for OwnershipLedger {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OwnershipLedger")
            .field("entries", &self.len())
            .finish()
    }
}

fn normalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

impl OwnershipLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a ledger backed by a durable ownership store. Profiles hydrate lazily on first
    /// access and every owner/adopter mutation writes the affected owner profile back.
    pub fn with_store(store: Arc<dyn OwnershipStore>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LedgerInner {
                store: Some(store),
                ..LedgerInner::default()
            })),
        }
    }

    /// Builder convenience to attach a store to an existing ledger.
    pub fn with_ownership_store(self, store: Arc<dyn OwnershipStore>) -> Self {
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.store = Some(store);
        }
        self
    }

    fn hydrate(&self, profile: &Path) -> PathBuf {
        let profile = normalize(profile);
        let needs_load = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.store.is_some() && !inner.hydrated.contains(&profile)
        };
        if !needs_load {
            return profile;
        }
        let loaded = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.store.as_ref().map(|store| store.load(&profile))
        };
        let entries = match loaded {
            Some(Ok(entries)) => entries,
            _ => return profile,
        };
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !inner.hydrated.insert(profile.clone()) {
            return profile;
        }
        for entry in entries {
            let server_name = entry.server_name.trim();
            if server_name.is_empty() || server_name.chars().any(char::is_control) {
                continue;
            }
            let key = (profile.clone(), server_name.to_owned());
            if inner.entries.contains_key(&key) {
                continue;
            }
            inner.next_generation = inner.next_generation.max(entry.generation);
            inner.entries.insert(
                key,
                ConnectionOwnership {
                    owner_profile: profile.clone(),
                    server_name: server_name.to_owned(),
                    ..entry
                },
            );
        }
        profile
    }

    fn persist(&self, profile: &Path) {
        let profile = normalize(profile);
        let store = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.store.clone()
        };
        let Some(store) = store else {
            return;
        };
        let entries: Vec<ConnectionOwnership> = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner
                .entries
                .values()
                .filter(|entry| entry.owner_profile == profile)
                .cloned()
                .collect()
        };
        let _ = store.save(&profile, &entries);
    }

    /// Register or refresh the owner of `(profile, server)`. When the identity digest changes,
    /// every adopter is evicted (returned in [`OwnershipChange::evicted`]); when it matches,
    /// adopters are preserved and only generation increments. An empty server name is rejected
    /// fail-closed (no record created, no division by empty identity).
    pub fn register_owner(
        &self,
        profile: &Path,
        server_name: &str,
        identity: Option<String>,
    ) -> OwnershipChange {
        let server_name = server_name.trim();
        if server_name.is_empty() || server_name.chars().any(char::is_control) {
            return OwnershipChange::default();
        }
        let profile = self.hydrate(profile);
        let change = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.next_generation = inner.next_generation.saturating_add(1);
            let generation = inner.next_generation;
            let key = (profile.clone(), server_name.to_owned());
            let previous = inner.entries.get(&key).cloned();
            let previous_identity = previous.as_ref().and_then(|entry| entry.identity.clone());
            let mut evicted = Vec::new();
            let mut adopted_by = previous
                .as_ref()
                .map(|entry| entry.adopted_by.clone())
                .unwrap_or_default();
            if previous_identity != identity {
                evicted = adopted_by.iter().cloned().collect();
                adopted_by.clear();
            }
            inner.entries.insert(
                key,
                ConnectionOwnership {
                    owner_profile: profile.clone(),
                    server_name: server_name.to_owned(),
                    identity,
                    generation,
                    adopted_by,
                },
            );
            OwnershipChange {
                previous_identity,
                evicted,
            }
        };
        self.persist(&profile);
        change
    }

    /// Remove the owner record; returns the profiles that had adopted it (now evicted).
    pub fn remove_owner(&self, profile: &Path, server_name: &str) -> Vec<PathBuf> {
        let profile = self.hydrate(profile);
        let removed = {
            let key = (profile.clone(), server_name.trim().to_owned());
            self.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entries
                .remove(&key)
                .map(|entry| entry.adopters())
                .unwrap_or_default()
        };
        self.persist(&profile);
        removed
    }

    /// Adopt another profile's live connection by resolved identity digest.
    pub fn adopt(
        &self,
        owner_profile: &Path,
        server_name: &str,
        adopter_profile: &Path,
        identity: &str,
    ) -> Result<ConnectionOwnership, OwnershipError> {
        let owner_profile = self.hydrate(owner_profile);
        let key = (owner_profile.clone(), server_name.trim().to_owned());
        let adopter = normalize(adopter_profile);
        let result = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = inner.entries.get_mut(&key).ok_or(OwnershipError::NoOwner)?;
            if entry.owner_profile == adopter {
                return Err(OwnershipError::SameProfile);
            }
            let Some(owner_identity) = entry.identity.as_deref() else {
                return Err(OwnershipError::NotAdoptable);
            };
            if owner_identity != identity {
                return Err(OwnershipError::IdentityMismatch);
            }
            entry.adopted_by.insert(adopter);
            Ok(entry.clone())
        };
        if result.is_ok() {
            self.persist(&owner_profile);
        }
        result
    }

    /// Drop one adopter from an owner's record. Returns whether it was present.
    pub fn release_adopter(
        &self,
        owner_profile: &Path,
        server_name: &str,
        adopter_profile: &Path,
    ) -> bool {
        let owner_profile = self.hydrate(owner_profile);
        let key = (owner_profile.clone(), server_name.trim().to_owned());
        let removed = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get_mut(&key)
            .is_some_and(|entry| entry.adopted_by.remove(&normalize(adopter_profile)));
        if removed {
            self.persist(&owner_profile);
        }
        removed
    }

    /// Remove `profile` from every adopters list (profile shutdown/prune). Returns the number of
    /// adoption relationships released.
    pub fn release_profile(&self, profile: &Path) -> usize {
        let profile = normalize(profile);
        let owner_profiles: Vec<PathBuf> = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner
                .entries
                .values()
                .filter(|entry| entry.is_adopted_by(&profile))
                .map(|entry| entry.owner_profile.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        let mut released = 0;
        for owner_profile in &owner_profiles {
            let changed = {
                let mut inner = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut changed = 0;
                for entry in inner.entries.values_mut() {
                    if entry.owner_profile == *owner_profile && entry.adopted_by.remove(&profile) {
                        changed += 1;
                    }
                }
                changed
            };
            if changed > 0 {
                released += changed;
                self.persist(owner_profile);
            }
        }
        released
    }

    /// Remove every record owned by `profile`; returns `(server_name, evicted_adopters)`.
    pub fn remove_profile(&self, profile: &Path) -> Vec<(String, Vec<PathBuf>)> {
        let profile = self.hydrate(profile);
        let removed = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let keys: Vec<OwnerKey> = inner
                .entries
                .keys()
                .filter(|(owner, _)| owner == &profile)
                .cloned()
                .collect();
            let mut removed = Vec::new();
            for key in keys {
                if let Some(entry) = inner.entries.remove(&key) {
                    let adopters = entry.adopters();
                    removed.push((entry.server_name, adopters));
                }
            }
            removed
        };
        self.persist(&profile);
        removed
    }

    pub fn owner_of(&self, profile: &Path, server_name: &str) -> Option<ConnectionOwnership> {
        let profile = self.hydrate(profile);
        let key = (profile, server_name.trim().to_owned());
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(&key)
            .cloned()
    }

    pub fn adopters_of(&self, profile: &Path, server_name: &str) -> Vec<PathBuf> {
        self.owner_of(profile, server_name)
            .map(|entry| entry.adopters())
            .unwrap_or_default()
    }

    pub fn entries(&self) -> Vec<ConnectionOwnership> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .values()
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_registration_adoption_and_identity_change_eviction() {
        let ledger = OwnershipLedger::new();
        let owner = tempfile::tempdir().unwrap();
        let adopter = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let first = ledger.register_owner(owner.path(), "shared", Some("digest-a".to_owned()));
        assert!(first.previous_identity.is_none());
        assert!(first.evicted.is_empty());
        assert_eq!(
            ledger
                .adopt(owner.path(), "shared", adopter.path(), "digest-a")
                .unwrap()
                .adopted_by
                .len(),
            1
        );
        assert!(matches!(
            ledger.adopt(owner.path(), "shared", adopter.path(), "digest-b"),
            Err(OwnershipError::IdentityMismatch)
        ));
        assert!(matches!(
            ledger.adopt(owner.path(), "shared", owner.path(), "digest-a"),
            Err(OwnershipError::SameProfile)
        ));
        assert!(matches!(
            ledger.adopt(owner.path(), "missing", adopter.path(), "digest-a"),
            Err(OwnershipError::NoOwner)
        ));
        assert_eq!(ledger.adopters_of(owner.path(), "shared").len(), 1);
        // Same identity refresh preserves adopters.
        let same = ledger.register_owner(owner.path(), "shared", Some("digest-a".to_owned()));
        assert!(same.evicted.is_empty());
        assert_eq!(same.previous_identity.as_deref(), Some("digest-a"));
        assert!(
            ledger
                .owner_of(owner.path(), "shared")
                .unwrap()
                .is_adopted_by(adopter.path())
        );
        // Changed identity evicts all adopters.
        let changed = ledger.register_owner(owner.path(), "shared", Some("digest-b".to_owned()));
        assert_eq!(changed.evicted, vec![normalize(adopter.path())]);
        assert!(ledger.adopters_of(owner.path(), "shared").is_empty());
        // OAuth/stdio identity None is never adoptable.
        ledger.register_owner(owner.path(), "oauth", None);
        assert!(matches!(
            ledger.adopt(owner.path(), "oauth", adopter.path(), "anything"),
            Err(OwnershipError::NotAdoptable)
        ));
        // Release helpers.
        ledger.register_owner(owner.path(), "two", Some("digest".to_owned()));
        ledger
            .adopt(owner.path(), "two", adopter.path(), "digest")
            .unwrap();
        ledger
            .adopt(owner.path(), "two", other.path(), "digest")
            .unwrap();
        assert_eq!(ledger.release_profile(adopter.path()), 1);
        assert!(!ledger.release_adopter(owner.path(), "two", adopter.path()));
        let removed = ledger.remove_profile(owner.path());
        assert_eq!(removed.len(), 3);
        assert!(ledger.is_empty());
        assert_eq!(
            ledger.remove_owner(owner.path(), "two"),
            Vec::<PathBuf>::new()
        );
        // Invalid server names are ignored fail-closed.
        ledger.register_owner(owner.path(), "  ", Some("digest".to_owned()));
        assert!(ledger.is_empty());
    }

    #[test]
    fn durable_memory_store_survives_restart_and_persists_adoption_eviction() {
        let owner = tempfile::tempdir().unwrap();
        let adopter = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let store = Arc::new(MemoryOwnershipStore::new());
        let first = OwnershipLedger::with_store(store.clone());
        let registered = first.register_owner(owner.path(), "srv", Some("digest-a".to_owned()));
        assert!(registered.previous_identity.is_none());
        first
            .adopt(owner.path(), "srv", adopter.path(), "digest-a")
            .unwrap();
        assert_eq!(store.records(owner.path()).len(), 1);
        let original_generation = first.owner_of(owner.path(), "srv").unwrap().generation;

        // A new ledger process hydrates the persisted ownership and adopters.
        let restarted = OwnershipLedger::with_store(store.clone());
        let hydrated = restarted.owner_of(owner.path(), "srv").unwrap();
        assert_eq!(hydrated.identity.as_deref(), Some("digest-a"));
        assert!(hydrated.is_adopted_by(adopter.path()));
        assert_eq!(hydrated.generation, original_generation);
        assert!(
            restarted
                .adopt(owner.path(), "srv", adopter.path(), "digest-a")
                .is_ok()
        );
        restarted
            .adopt(owner.path(), "srv", other.path(), "digest-a")
            .unwrap();
        // Changed identity evicts and persists; another restart sees both the new identity and no adopters.
        let changed = restarted.register_owner(owner.path(), "srv", Some("digest-b".to_owned()));
        assert_eq!(changed.evicted.len(), 2);
        let after_eviction = OwnershipLedger::with_store(store.clone());
        let owner_record = after_eviction.owner_of(owner.path(), "srv").unwrap();
        assert_eq!(owner_record.identity.as_deref(), Some("digest-b"));
        assert!(owner_record.adopters().is_empty());
        // Second registration generation is bumped past hydrated generations.
        assert!(owner_record.generation > hydrated.generation);

        // remove_owner persists an empty state.
        after_eviction.remove_owner(owner.path(), "srv");
        let empty = OwnershipLedger::with_store(store);
        assert!(empty.owner_of(owner.path(), "srv").is_none());
    }

    #[test]
    fn file_ownership_store_is_private_atomic_and_tolerates_corruption() {
        let owner = tempfile::tempdir().unwrap();
        let adopter = tempfile::tempdir().unwrap();
        let ledger = OwnershipLedger::with_store(Arc::new(FileOwnershipStore::new()));
        ledger.register_owner(owner.path(), "srv", Some("digest".to_owned()));
        ledger
            .adopt(owner.path(), "srv", adopter.path(), "digest")
            .unwrap();
        let path = FileOwnershipStore::path(owner.path());
        assert!(path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let restarted = OwnershipLedger::with_store(Arc::new(FileOwnershipStore::new()));
        let record = restarted.owner_of(owner.path(), "srv").unwrap();
        assert!(record.is_adopted_by(adopter.path()));
        assert_eq!(record.identity.as_deref(), Some("digest"));
        assert!(restarted.release_adopter(owner.path(), "srv", adopter.path()));
        // The release persisted to disk.
        let third = OwnershipLedger::with_store(Arc::new(FileOwnershipStore::new()));
        assert!(third.adopters_of(owner.path(), "srv").is_empty());

        // Corrupt files read as empty rather than failing.
        fs::write(&path, b"{not-json").unwrap();
        let corrupt = OwnershipLedger::with_store(Arc::new(FileOwnershipStore::new()));
        assert!(corrupt.owner_of(owner.path(), "srv").is_none());
        // Removing a profile deletes the durable file.
        let cleanup = OwnershipLedger::with_store(Arc::new(FileOwnershipStore::new()));
        cleanup.register_owner(owner.path(), "srv", Some("digest".to_owned()));
        assert!(path.is_file());
        cleanup.remove_profile(owner.path());
        assert!(!path.exists());
    }
}

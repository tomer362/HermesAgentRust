//! Cross-process advisory leases for active interactive OAuth flows.
//!
//! Durable flow snapshots ([`super::oauth_flow_store`]) record outcome state, but two processes
//! (for example a CLI login and a dashboard flow) can still race to authorize the same
//! `(profile, server)` pair and clobber each other's callback/token state. This module adds a
//! bounded, injectable lease store that only one owner can hold per profile/server until the flow
//! completes, is cancelled, or its lease expires. The default file store writes one `0600` JSON
//! lease under `<profile>/mcp-oauth-flows/leases/` using exclusive create (`create_new`) so
//! acquisition is atomic across processes; stale or corrupt leases are reclaimed fail-safe.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::oauth::safe_filename;

pub const OAUTH_LEASE_DIR: &str = "leases";
const MAX_OWNER_CHARS: usize = 128;
const MAX_SERVER_NAME_CHARS: usize = 256;

/// One persisted flow lease.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OAuthFlowLease {
    pub owner: String,
    pub server_name: String,
    pub pid: u32,
    pub created_at: f64,
    pub expires_at: f64,
}

impl OAuthFlowLease {
    pub fn validate(&self) -> Result<(), String> {
        let owner = self.owner.trim();
        if owner.is_empty()
            || owner.chars().count() > MAX_OWNER_CHARS
            || owner.chars().any(char::is_control)
        {
            return Err("lease owner is empty or invalid".to_owned());
        }
        let server = self.server_name.trim();
        if server.is_empty()
            || server.chars().count() > MAX_SERVER_NAME_CHARS
            || server.chars().any(char::is_control)
        {
            return Err("lease server_name is empty or invalid".to_owned());
        }
        if !self.created_at.is_finite() || self.created_at < 0.0 {
            return Err("lease created_at must be a finite timestamp".to_owned());
        }
        if !self.expires_at.is_finite() || self.expires_at <= self.created_at {
            return Err("lease expires_at must be after created_at".to_owned());
        }
        Ok(())
    }

    /// Whether this lease is still live at `now`.
    pub fn is_active(&self, now: f64) -> bool {
        self.expires_at > now
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowLeaseError {
    /// Another owner holds an unexpired lease for this profile/server.
    Busy,
    /// The lease store could not be read or written.
    Storage(String),
}

impl std::fmt::Display for FlowLeaseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => formatter.write_str("flow lease is already held"),
            Self::Storage(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for FlowLeaseError {}

/// Injectable cross-process flow-lease storage.
pub trait OAuthFlowLeaseStore: Send + Sync {
    fn acquire(
        &self,
        profile_home: &Path,
        server_name: &str,
        owner: &str,
        now: f64,
        ttl_secs: f64,
    ) -> Result<OAuthFlowLease, FlowLeaseError>;

    fn release(
        &self,
        profile_home: &Path,
        server_name: &str,
        owner: &str,
    ) -> Result<(), FlowLeaseError>;

    fn load(
        &self,
        profile_home: &Path,
        server_name: &str,
    ) -> Result<Option<OAuthFlowLease>, FlowLeaseError>;

    /// The unexpired lease currently held for this profile/server, if any.
    fn active(
        &self,
        profile_home: &Path,
        server_name: &str,
        now: f64,
    ) -> Result<Option<OAuthFlowLease>, FlowLeaseError> {
        Ok(self
            .load(profile_home, server_name)?
            .filter(|lease| lease.is_active(now)))
    }

    /// Remove expired/corrupt lease records for this profile; returns the number removed.
    fn sweep(&self, _profile_home: &Path, _now: f64) -> Result<usize, FlowLeaseError> {
        Ok(0)
    }
}

fn validate_acquire(
    server_name: &str,
    owner: &str,
    now: f64,
    ttl_secs: f64,
) -> Result<(), FlowLeaseError> {
    if server_name.trim().is_empty() || server_name.chars().any(char::is_control) {
        return Err(FlowLeaseError::Storage(
            "server_name is empty or invalid".to_owned(),
        ));
    }
    if owner.trim().is_empty()
        || owner.chars().count() > MAX_OWNER_CHARS
        || owner.chars().any(char::is_control)
    {
        return Err(FlowLeaseError::Storage(
            "lease owner is empty or invalid".to_owned(),
        ));
    }
    if !now.is_finite() || now < 0.0 {
        return Err(FlowLeaseError::Storage(
            "lease timestamp must be finite".to_owned(),
        ));
    }
    if !ttl_secs.is_finite() || ttl_secs <= 0.0 {
        return Err(FlowLeaseError::Storage(
            "lease ttl must be positive".to_owned(),
        ));
    }
    Ok(())
}

fn normalize_home(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Bounded in-memory lease store for tests and embedders.
#[derive(Clone, Default)]
pub struct MemoryOAuthFlowLeaseStore {
    leases: Arc<Mutex<BTreeMap<(PathBuf, String), OAuthFlowLease>>>,
}

impl MemoryOAuthFlowLeaseStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current stored lease (including expired records), for test assertions.
    pub fn record(&self, profile_home: &Path, server_name: &str) -> Option<OAuthFlowLease> {
        let key = (normalize_home(profile_home), server_name.to_owned());
        self.leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
    }
}

impl OAuthFlowLeaseStore for MemoryOAuthFlowLeaseStore {
    fn acquire(
        &self,
        profile_home: &Path,
        server_name: &str,
        owner: &str,
        now: f64,
        ttl_secs: f64,
    ) -> Result<OAuthFlowLease, FlowLeaseError> {
        validate_acquire(server_name, owner, now, ttl_secs)?;
        let key = (normalize_home(profile_home), server_name.to_owned());
        let mut guard = self
            .leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.get(&key)
            && existing.is_active(now)
        {
            return Err(FlowLeaseError::Busy);
        }
        let lease = OAuthFlowLease {
            owner: owner.to_owned(),
            server_name: server_name.to_owned(),
            pid: std::process::id(),
            created_at: now,
            expires_at: now + ttl_secs,
        };
        lease.validate().map_err(FlowLeaseError::Storage)?;
        guard.insert(key, lease.clone());
        Ok(lease)
    }

    fn release(
        &self,
        profile_home: &Path,
        server_name: &str,
        owner: &str,
    ) -> Result<(), FlowLeaseError> {
        let key = (normalize_home(profile_home), server_name.to_owned());
        let mut guard = self
            .leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.get(&key).is_some_and(|lease| lease.owner == owner) {
            guard.remove(&key);
        }
        Ok(())
    }

    fn load(
        &self,
        profile_home: &Path,
        server_name: &str,
    ) -> Result<Option<OAuthFlowLease>, FlowLeaseError> {
        let key = (normalize_home(profile_home), server_name.to_owned());
        Ok(self
            .leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned())
    }
}

/// Default file-backed lease store: `<profile>/mcp-oauth-flows/leases/<server>.lease`.
#[derive(Clone, Copy, Debug, Default)]
pub struct FileOAuthFlowLeaseStore;

impl FileOAuthFlowLeaseStore {
    pub fn new() -> Self {
        Self
    }

    pub fn dir(profile_home: &Path) -> PathBuf {
        super::oauth_flow_store::FileOAuthFlowStore::dir(profile_home).join(OAUTH_LEASE_DIR)
    }

    pub fn path(profile_home: &Path, server_name: &str) -> PathBuf {
        Self::dir(profile_home).join(format!("{}.lease", safe_filename(server_name)))
    }
}

#[cfg(unix)]
fn ensure_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

#[cfg(unix)]
fn create_lease_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

#[cfg(not(unix))]
fn create_lease_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn read_lease(path: &Path) -> Option<OAuthFlowLease> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let lease = serde_json::from_str::<OAuthFlowLease>(text.trim_start_matches('\u{feff}')).ok()?;
    lease.validate().ok()?;
    Some(lease)
}

impl OAuthFlowLeaseStore for FileOAuthFlowLeaseStore {
    fn acquire(
        &self,
        profile_home: &Path,
        server_name: &str,
        owner: &str,
        now: f64,
        ttl_secs: f64,
    ) -> Result<OAuthFlowLease, FlowLeaseError> {
        validate_acquire(server_name, owner, now, ttl_secs)?;
        let dir = Self::dir(profile_home);
        ensure_private_dir(&dir).map_err(|error| FlowLeaseError::Storage(error.to_string()))?;
        let path = Self::path(profile_home, server_name);
        let lease = OAuthFlowLease {
            owner: owner.to_owned(),
            server_name: server_name.to_owned(),
            pid: std::process::id(),
            created_at: now,
            expires_at: now + ttl_secs,
        };
        lease.validate().map_err(FlowLeaseError::Storage)?;
        let bytes = serde_json::to_vec(&lease)
            .map_err(|error| FlowLeaseError::Storage(error.to_string()))?;
        // Two attempts: the first may observe a stale/corrupt lease that we remove and retry.
        for _ in 0..2 {
            match create_lease_file(&path, &bytes) {
                Ok(()) => return Ok(lease),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let active = read_lease(&path).is_some_and(|existing| existing.is_active(now));
                    if active {
                        return Err(FlowLeaseError::Busy);
                    }
                    match fs::remove_file(&path) {
                        Ok(()) => continue,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => {
                            return Err(FlowLeaseError::Storage(error.to_string()));
                        }
                    }
                }
                Err(error) => return Err(FlowLeaseError::Storage(error.to_string())),
            }
        }
        Err(FlowLeaseError::Busy)
    }

    fn release(
        &self,
        profile_home: &Path,
        server_name: &str,
        owner: &str,
    ) -> Result<(), FlowLeaseError> {
        let path = Self::path(profile_home, server_name);
        let Some(existing) = read_lease(&path) else {
            // Missing or unreadable/corrupt lease: remove corrupt remnants so they cannot wedge
            // the next acquisition.
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(FlowLeaseError::Storage(error.to_string())),
            }
            return Ok(());
        };
        if existing.owner == owner {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(FlowLeaseError::Storage(error.to_string())),
            }
        }
        Ok(())
    }

    fn load(
        &self,
        profile_home: &Path,
        server_name: &str,
    ) -> Result<Option<OAuthFlowLease>, FlowLeaseError> {
        Ok(read_lease(&Self::path(profile_home, server_name)))
    }

    fn sweep(&self, profile_home: &Path, now: f64) -> Result<usize, FlowLeaseError> {
        let dir = Self::dir(profile_home);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(FlowLeaseError::Storage(error.to_string())),
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !name.ends_with(".lease") {
                continue;
            }
            let keep = read_lease(&path)
                .filter(|lease| lease.is_active(now))
                .is_some();
            if !keep {
                match fs::remove_file(&path) {
                    Ok(()) => removed += 1,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(FlowLeaseError::Storage(error.to_string())),
                }
            }
        }
        Ok(removed)
    }
}

/// RAII owner of one acquired flow lease. `release` is idempotent and also runs on drop.
pub struct FlowLeaseGuard {
    store: Arc<dyn OAuthFlowLeaseStore>,
    profile_home: PathBuf,
    server_name: String,
    owner: String,
    released: Mutex<bool>,
}

impl FlowLeaseGuard {
    pub fn new(
        store: Arc<dyn OAuthFlowLeaseStore>,
        profile_home: &Path,
        server_name: &str,
        owner: impl Into<String>,
    ) -> Self {
        Self {
            store,
            profile_home: profile_home.to_path_buf(),
            server_name: server_name.to_owned(),
            owner: owner.into(),
            released: Mutex::new(false),
        }
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn release(&self) {
        let mut released = self
            .released
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *released {
            return;
        }
        *released = true;
        let _ = self
            .store
            .release(&self.profile_home, &self.server_name, &self.owner);
    }
}

impl Drop for FlowLeaseGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Unique owner id for one flow (`<pid>-<uuid>`); safe to persist and compare.
pub fn new_flow_lease_owner() -> String {
    format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_enforces_ttl_ownership_and_validation() {
        let store = MemoryOAuthFlowLeaseStore::new();
        let home = tempfile::tempdir().unwrap();
        let first = store
            .acquire(home.path(), "srv", "owner-a", 100.0, 10.0)
            .unwrap();
        assert_eq!(first.expires_at, 110.0);
        assert_eq!(
            store
                .acquire(home.path(), "srv", "owner-b", 105.0, 10.0)
                .unwrap_err(),
            FlowLeaseError::Busy
        );
        assert_eq!(
            store
                .active(home.path(), "srv", 105.0)
                .unwrap()
                .unwrap()
                .owner,
            "owner-a"
        );
        // Releasing under a different owner never steals an active lease.
        store.release(home.path(), "srv", "owner-b").unwrap();
        assert!(store.active(home.path(), "srv", 105.0).unwrap().is_some());
        // Past expiry a new owner may acquire and the stale owner cannot release it.
        let second = store
            .acquire(home.path(), "srv", "owner-b", 111.0, 10.0)
            .unwrap();
        assert_eq!(second.owner, "owner-b");
        store.release(home.path(), "srv", "owner-a").unwrap();
        assert_eq!(store.record(home.path(), "srv").unwrap().owner, "owner-b");
        store.release(home.path(), "srv", "owner-b").unwrap();
        assert!(store.record(home.path(), "srv").is_none());
        assert!(matches!(
            store.acquire(home.path(), "srv", "owner", 10.0, 0.0),
            Err(FlowLeaseError::Storage(_))
        ));
    }

    #[test]
    fn file_store_is_private_atomic_reclaims_stale_and_ignores_other_owners() {
        let home = tempfile::tempdir().unwrap();
        let store = FileOAuthFlowLeaseStore::new();
        let first = store
            .acquire(home.path(), "remote", "owner-a", 100.0, 10.0)
            .unwrap();
        assert_eq!(first.owner, "owner-a");
        let path = FileOAuthFlowLeaseStore::path(home.path(), "remote");
        assert!(path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(FileOAuthFlowLeaseStore::dir(home.path()))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            store
                .acquire(home.path(), "remote", "owner-b", 105.0, 10.0)
                .unwrap_err(),
            FlowLeaseError::Busy
        );
        store.release(home.path(), "remote", "owner-b").unwrap();
        assert!(path.is_file());
        // Corrupt lease text is treated as stale and reclaimed.
        fs::write(&path, b"{not json").unwrap();
        let reclaimed = store
            .acquire(home.path(), "remote", "owner-b", 106.0, 10.0)
            .unwrap();
        assert_eq!(reclaimed.owner, "owner-b");
        // Expired lease is reclaimed.
        store.release(home.path(), "remote", "owner-b").unwrap();
        store
            .acquire(home.path(), "remote", "owner-a", 100.0, 1.0)
            .unwrap();
        let fresh = store
            .acquire(home.path(), "remote", "owner-c", 200.0, 5.0)
            .unwrap();
        assert_eq!(fresh.owner, "owner-c");
        store.release(home.path(), "remote", "owner-c").unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn guard_release_is_idempotent_and_drop_releases() {
        let home = tempfile::tempdir().unwrap();
        let store = Arc::new(MemoryOAuthFlowLeaseStore::new());
        let owner = new_flow_lease_owner();
        store
            .acquire(home.path(), "srv", &owner, 10.0, 10_000.0)
            .unwrap();
        {
            let guard = FlowLeaseGuard::new(store.clone(), home.path(), "srv", owner);
            assert!(!guard.owner().is_empty());
            guard.release();
            guard.release();
            assert!(store.record(home.path(), "srv").is_none());
            // Re-acquire while the already-released guard is still alive.
            store
                .acquire(home.path(), "srv", "other", 11.0, 10_000.0)
                .unwrap();
        }
        assert_eq!(store.record(home.path(), "srv").unwrap().owner, "other");
    }

    #[test]
    fn new_owner_ids_are_unique() {
        let first = new_flow_lease_owner();
        let second = new_flow_lease_owner();
        assert_ne!(first, second);
    }
}

//! Cross-process leases for pinned loopback callback ports (CIMD / explicit redirect ports).
//!
//! CIMD authorization servers match redirect URIs exactly, so Hermes pins its callback listener to
//! a small loopback range (`CIMD_PORTS`). The bound socket prevents another process from stealing
//! the port once it is bound; this lease additionally lets sibling processes and profiles
//! cooperate on selecting a port before binding and lets a cached pinned port be claimed without
//! racing another server. The default file store writes one `0600` JSON lease per port under
//! `<profile>/mcp-oauth-ports/` using exclusive create; stale/corrupt leases are reclaimed.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

pub const PORT_LEASE_DIR: &str = "mcp-oauth-ports";
const MAX_OWNER_CHARS: usize = 128;

/// One persisted pinned-port lease. `port`/`pid`/timestamps only; no credentials.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinnedPortLease {
    pub port: u16,
    pub owner: String,
    pub pid: u32,
    pub created_at: f64,
    pub expires_at: f64,
}

impl PinnedPortLease {
    pub fn validate(&self) -> Result<(), String> {
        if self.port == 0 {
            return Err("lease port must be non-zero".to_owned());
        }
        let owner = self.owner.trim();
        if owner.is_empty()
            || owner.chars().count() > MAX_OWNER_CHARS
            || owner.chars().any(char::is_control)
        {
            return Err("lease owner is empty or invalid".to_owned());
        }
        if !self.created_at.is_finite() || self.created_at < 0.0 {
            return Err("lease created_at must be a finite timestamp".to_owned());
        }
        if !self.expires_at.is_finite() || self.expires_at <= self.created_at {
            return Err("lease expires_at must be after created_at".to_owned());
        }
        Ok(())
    }

    pub fn is_active(&self, now: f64) -> bool {
        self.expires_at > now
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortLeaseError {
    Busy,
    Storage(String),
}

impl std::fmt::Display for PortLeaseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => formatter.write_str("pinned port lease is already held"),
            Self::Storage(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for PortLeaseError {}

/// Injectable cross-process pinned-port lease storage.
pub trait PinnedPortLeaseStore: Send + Sync {
    fn acquire(
        &self,
        profile_home: &Path,
        port: u16,
        owner: &str,
        now: f64,
        ttl_secs: f64,
    ) -> Result<PinnedPortLease, PortLeaseError>;

    fn release(&self, profile_home: &Path, port: u16, owner: &str) -> Result<(), PortLeaseError>;

    fn load(
        &self,
        profile_home: &Path,
        port: u16,
    ) -> Result<Option<PinnedPortLease>, PortLeaseError>;

    fn active(
        &self,
        profile_home: &Path,
        port: u16,
        now: f64,
    ) -> Result<Option<PinnedPortLease>, PortLeaseError> {
        Ok(self
            .load(profile_home, port)?
            .filter(|lease| lease.is_active(now)))
    }

    /// Remove expired/corrupt lease files for this profile; returns the number removed.
    fn sweep(&self, _profile_home: &Path, _now: f64) -> Result<usize, PortLeaseError> {
        Ok(0)
    }
}

fn validate_acquire(port: u16, owner: &str, now: f64, ttl_secs: f64) -> Result<(), PortLeaseError> {
    if port == 0 {
        return Err(PortLeaseError::Storage(
            "lease port must be non-zero".to_owned(),
        ));
    }
    if owner.trim().is_empty()
        || owner.chars().count() > MAX_OWNER_CHARS
        || owner.chars().any(char::is_control)
    {
        return Err(PortLeaseError::Storage(
            "lease owner is empty or invalid".to_owned(),
        ));
    }
    if !now.is_finite() || now < 0.0 {
        return Err(PortLeaseError::Storage(
            "lease timestamp must be finite".to_owned(),
        ));
    }
    if !ttl_secs.is_finite() || ttl_secs <= 0.0 {
        return Err(PortLeaseError::Storage(
            "lease ttl must be positive".to_owned(),
        ));
    }
    Ok(())
}

fn normalize_home(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Build an owner token for a port lease (`<pid>-<counter>-<uuid>`).
pub fn new_port_lease_owner() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let counter = NEXT.fetch_add(1, Ordering::SeqCst);
    format!(
        "{}-{counter}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Bounded in-memory lease store for tests and embedders.
#[derive(Clone, Default)]
pub struct MemoryPinnedPortLeaseStore {
    leases: Arc<Mutex<BTreeMap<(PathBuf, u16), PinnedPortLease>>>,
}

impl MemoryPinnedPortLeaseStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, profile_home: &Path, port: u16) -> Option<PinnedPortLease> {
        let key = (normalize_home(profile_home), port);
        self.leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
    }
}

impl PinnedPortLeaseStore for MemoryPinnedPortLeaseStore {
    fn acquire(
        &self,
        profile_home: &Path,
        port: u16,
        owner: &str,
        now: f64,
        ttl_secs: f64,
    ) -> Result<PinnedPortLease, PortLeaseError> {
        validate_acquire(port, owner, now, ttl_secs)?;
        let key = (normalize_home(profile_home), port);
        let mut guard = self
            .leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.get(&key)
            && existing.is_active(now)
        {
            return Err(PortLeaseError::Busy);
        }
        let lease = PinnedPortLease {
            port,
            owner: owner.to_owned(),
            pid: std::process::id(),
            created_at: now,
            expires_at: now + ttl_secs,
        };
        lease.validate().map_err(PortLeaseError::Storage)?;
        guard.insert(key, lease.clone());
        Ok(lease)
    }

    fn release(&self, profile_home: &Path, port: u16, owner: &str) -> Result<(), PortLeaseError> {
        let key = (normalize_home(profile_home), port);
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
        port: u16,
    ) -> Result<Option<PinnedPortLease>, PortLeaseError> {
        let key = (normalize_home(profile_home), port);
        Ok(self
            .leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned())
    }

    fn sweep(&self, profile_home: &Path, now: f64) -> Result<usize, PortLeaseError> {
        let home = normalize_home(profile_home);
        let mut guard = self
            .leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = guard.len();
        guard.retain(|(entry_home, _), lease| entry_home != &home || lease.is_active(now));
        Ok(before.saturating_sub(guard.len()))
    }
}

/// Default file-backed lease store: `<profile>/mcp-oauth-ports/<port>.lease`.
#[derive(Clone, Copy, Debug, Default)]
pub struct FilePinnedPortLeaseStore;

impl FilePinnedPortLeaseStore {
    pub fn new() -> Self {
        Self
    }

    pub fn dir(profile_home: &Path) -> PathBuf {
        profile_home.join(PORT_LEASE_DIR)
    }

    pub fn path(profile_home: &Path, port: u16) -> PathBuf {
        Self::dir(profile_home).join(format!("{port}.lease"))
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
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn read_lease(path: &Path) -> Option<PinnedPortLease> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let lease =
        serde_json::from_str::<PinnedPortLease>(text.trim_start_matches('\u{feff}')).ok()?;
    lease.validate().ok()?;
    Some(lease)
}

impl PinnedPortLeaseStore for FilePinnedPortLeaseStore {
    fn acquire(
        &self,
        profile_home: &Path,
        port: u16,
        owner: &str,
        now: f64,
        ttl_secs: f64,
    ) -> Result<PinnedPortLease, PortLeaseError> {
        validate_acquire(port, owner, now, ttl_secs)?;
        let dir = Self::dir(profile_home);
        ensure_private_dir(&dir).map_err(|error| PortLeaseError::Storage(error.to_string()))?;
        let path = Self::path(profile_home, port);
        let lease = PinnedPortLease {
            port,
            owner: owner.to_owned(),
            pid: std::process::id(),
            created_at: now,
            expires_at: now + ttl_secs,
        };
        lease.validate().map_err(PortLeaseError::Storage)?;
        let bytes = serde_json::to_vec(&lease)
            .map_err(|error| PortLeaseError::Storage(error.to_string()))?;
        for _ in 0..2 {
            match create_lease_file(&path, &bytes) {
                Ok(()) => return Ok(lease),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let active = read_lease(&path)
                        .filter(|existing| existing.port == port)
                        .is_some_and(|existing| existing.is_active(now));
                    if active {
                        return Err(PortLeaseError::Busy);
                    }
                    match fs::remove_file(&path) {
                        Ok(()) => continue,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => {
                            return Err(PortLeaseError::Storage(error.to_string()));
                        }
                    }
                }
                Err(error) => return Err(PortLeaseError::Storage(error.to_string())),
            }
        }
        Err(PortLeaseError::Busy)
    }

    fn release(&self, profile_home: &Path, port: u16, owner: &str) -> Result<(), PortLeaseError> {
        let path = Self::path(profile_home, port);
        let Some(existing) = read_lease(&path).filter(|lease| lease.port == port) else {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(PortLeaseError::Storage(error.to_string())),
            }
            return Ok(());
        };
        if existing.owner == owner {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(PortLeaseError::Storage(error.to_string())),
            }
        }
        Ok(())
    }

    fn load(
        &self,
        profile_home: &Path,
        port: u16,
    ) -> Result<Option<PinnedPortLease>, PortLeaseError> {
        Ok(read_lease(&Self::path(profile_home, port)).filter(|lease| lease.port == port))
    }

    fn sweep(&self, profile_home: &Path, now: f64) -> Result<usize, PortLeaseError> {
        let dir = Self::dir(profile_home);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(PortLeaseError::Storage(error.to_string())),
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
                    Err(error) => return Err(PortLeaseError::Storage(error.to_string())),
                }
            }
        }
        Ok(removed)
    }
}

/// RAII owner of one acquired pinned-port lease; `release` is idempotent and runs on drop.
pub struct PinnedPortGuard {
    store: Arc<dyn PinnedPortLeaseStore>,
    profile_home: PathBuf,
    port: u16,
    owner: String,
    released: Mutex<bool>,
}

impl PinnedPortGuard {
    pub fn new(
        store: Arc<dyn PinnedPortLeaseStore>,
        profile_home: &Path,
        port: u16,
        owner: impl Into<String>,
    ) -> Self {
        Self {
            store,
            profile_home: profile_home.to_path_buf(),
            port,
            owner: owner.into(),
            released: Mutex::new(false),
        }
    }

    pub fn port(&self) -> u16 {
        self.port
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
            .release(&self.profile_home, self.port, &self.owner);
    }
}

impl Drop for PinnedPortGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Deterministically select the first candidate port that is both lease-free across processes and
/// bindable. Acquires the lease before calling `bind`, releases it when `bind` fails, and returns
/// the live RAII guard alongside the bound value. `Ok(None)` means every candidate was busy or
/// could not be bound.
pub fn acquire_first_free_port<T>(
    store: Arc<dyn PinnedPortLeaseStore>,
    profile_home: &Path,
    owner: &str,
    now: f64,
    ttl_secs: f64,
    candidates: &[u16],
    mut bind: impl FnMut(u16) -> Result<T, io::Error>,
) -> Result<Option<(u16, T, PinnedPortGuard)>, PortLeaseError> {
    for &port in candidates {
        let lease = match store.acquire(profile_home, port, owner, now, ttl_secs) {
            Ok(lease) => lease,
            Err(PortLeaseError::Busy) => continue,
            Err(error) => return Err(error),
        };
        match bind(port) {
            Ok(value) => {
                let guard =
                    PinnedPortGuard::new(Arc::clone(&store), profile_home, port, lease.owner);
                return Ok(Some((port, value, guard)));
            }
            Err(_) => {
                let _ = store.release(profile_home, port, owner);
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_lease_blocks_siblings_reclaims_stale_and_releases_by_owner() {
        let home = tempfile::tempdir().unwrap();
        let store = MemoryPinnedPortLeaseStore::new();
        let first = store
            .acquire(home.path(), 28890, "owner-a", 100.0, 30.0)
            .unwrap();
        assert_eq!(first.port, 28890);
        assert!(matches!(
            store.acquire(home.path(), 28890, "owner-b", 110.0, 30.0),
            Err(PortLeaseError::Busy)
        ));
        // Expired leases are reclaimed.
        let second = store
            .acquire(home.path(), 28890, "owner-b", 131.0, 30.0)
            .unwrap();
        assert_eq!(second.owner, "owner-b");
        // Wrong owner release keeps the lease.
        store.release(home.path(), 28890, "owner-a").unwrap();
        assert!(store.record(home.path(), 28890).is_some());
        store.release(home.path(), 28890, "owner-b").unwrap();
        assert!(store.record(home.path(), 28890).is_none());
        // Validation.
        assert!(store.acquire(home.path(), 0, "x", 1.0, 10.0).is_err());
        assert!(store.acquire(home.path(), 1, "", 1.0, 10.0).is_err());
        assert!(store.acquire(home.path(), 1, "x", 1.0, 0.0).is_err());
        // Sweep removes only expired entries.
        store.acquire(home.path(), 1, "old", 1.0, 5.0).unwrap();
        store.acquire(home.path(), 2, "new", 20.0, 5.0).unwrap();
        assert_eq!(store.sweep(home.path(), 20.0).unwrap(), 1);
        assert!(store.record(home.path(), 1).is_none());
        assert!(store.record(home.path(), 2).is_some());
    }

    #[test]
    fn file_lease_is_private_atomic_reclaims_corrupt_and_sweeps() {
        let home = tempfile::tempdir().unwrap();
        let store = FilePinnedPortLeaseStore::new();
        let lease_path = FilePinnedPortLeaseStore::path(home.path(), 28891);
        let lease = store
            .acquire(home.path(), 28891, "proc-1", 100.0, 60.0)
            .unwrap();
        assert_eq!(lease.owner, "proc-1");
        assert!(lease_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&lease_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(matches!(
            store.acquire(home.path(), 28891, "proc-2", 110.0, 60.0),
            Err(PortLeaseError::Busy)
        ));
        // Corrupt lease text is reclaimed.
        fs::write(&lease_path, b"garbage").unwrap();
        let reclaimed = store
            .acquire(home.path(), 28891, "proc-2", 110.0, 60.0)
            .unwrap();
        assert_eq!(reclaimed.owner, "proc-2");
        // Expired record is reclaimed.
        fs::write(
            &lease_path,
            serde_json::to_vec(&serde_json::json!({
                "port": 28891,
                "owner": "old",
                "pid": 1,
                "created_at": 1.0,
                "expires_at": 2.0
            }))
            .unwrap(),
        )
        .unwrap();
        let fresh = store
            .acquire(home.path(), 28891, "proc-3", 200.0, 60.0)
            .unwrap();
        assert_eq!(fresh.owner, "proc-3");
        // A mismatched port in the file is treated as corrupt.
        fs::write(
            &lease_path,
            serde_json::to_vec(&serde_json::json!({
                "port": 12345,
                "owner": "bad",
                "pid": 1,
                "created_at": 1.0,
                "expires_at": 99999.0
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(store.load(home.path(), 28891).unwrap().is_none());
        store.release(home.path(), 28891, "proc-3").unwrap();
        assert!(!lease_path.is_file());
        // Sweep clears an expired file and a corrupt file, leaving a fresh one.
        let expired = FilePinnedPortLeaseStore::path(home.path(), 28892);
        fs::write(
            &expired,
            serde_json::to_vec(&serde_json::json!({
                "port": 28892,
                "owner": "old",
                "pid": 1,
                "created_at": 1.0,
                "expires_at": 2.0
            }))
            .unwrap(),
        )
        .unwrap();
        let corrupt = FilePinnedPortLeaseStore::path(home.path(), 28893);
        fs::write(&corrupt, b"not-json").unwrap();
        store
            .acquire(home.path(), 28894, "live", 50.0, 100.0)
            .unwrap();
        assert_eq!(store.sweep(home.path(), 60.0).unwrap(), 2);
        assert!(!expired.exists());
        assert!(!corrupt.exists());
        assert!(FilePinnedPortLeaseStore::path(home.path(), 28894).exists());
    }

    #[test]
    fn first_free_port_skips_leased_and_unbindable_ports_and_releases_on_drop() {
        let home = tempfile::tempdir().unwrap();
        let store: Arc<dyn PinnedPortLeaseStore> = Arc::new(MemoryPinnedPortLeaseStore::new());
        // Port 28890 is leased by another process, 28891 cannot be bound.
        store
            .acquire(home.path(), 28890, "other", 100.0, 60.0)
            .unwrap();
        let mut bound = Vec::new();
        let (port, handle, guard) = acquire_first_free_port(
            Arc::clone(&store),
            home.path(),
            "me",
            110.0,
            60.0,
            &[28890, 28891, 28892],
            |candidate| {
                bound.push(candidate);
                if candidate == 28891 {
                    Err(io::Error::new(io::ErrorKind::AddrInUse, "busy"))
                } else {
                    Ok(candidate)
                }
            },
        )
        .unwrap()
        .expect("a free port");
        assert_eq!(port, 28892);
        assert_eq!(handle, 28892);
        assert_eq!(bound, vec![28891, 28892]);
        // The bind-failed port was released; the chosen port stays leased until drop.
        assert!(store.active(home.path(), 28891, 110.0).unwrap().is_none());
        assert!(store.active(home.path(), 28892, 110.0).unwrap().is_some());
        assert_eq!(guard.port(), 28892);
        drop(guard);
        assert!(store.active(home.path(), 28892, 110.0).unwrap().is_none());

        // Every candidate busy yields None without calling bind.
        let mut called = false;
        let none = acquire_first_free_port(
            Arc::clone(&store),
            home.path(),
            "me",
            110.0,
            60.0,
            &[28890],
            |_| {
                called = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(none.is_none());
        assert!(!called);
    }
}

//! Process-wide soft leases over credential-pool entries (`CredentialPool.acquire_lease` /
//! `release_lease`). A pool chooses the least-leased available credential, preferring one below
//! the per-credential `max_concurrent` cap (default 1) and still returning the least-leased entry
//! when every credential is at the cap so callers never block.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const DEFAULT_MAX_CONCURRENT_PER_CREDENTIAL: usize = 1;

fn registry() -> &'static Mutex<HashMap<PathBuf, HashMap<String, usize>>> {
    static ACTIVE: OnceLock<Mutex<HashMap<PathBuf, HashMap<String, usize>>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) fn active_count(path: &Path, credential_id: &str) -> usize {
    let guard = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard
        .get(&key(path))
        .and_then(|entries| entries.get(credential_id))
        .copied()
        .unwrap_or(0)
}

pub(crate) fn acquire(path: &Path, credential_id: &str) -> PoolLease {
    let path_key = key(path);
    let mut guard = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entries = guard.entry(path_key.clone()).or_default();
    *entries.entry(credential_id.to_owned()).or_insert(0) += 1;
    PoolLease {
        path: path_key,
        credential_id: credential_id.to_owned(),
        active: true,
    }
}

pub(crate) fn release(path: &Path, credential_id: &str) {
    let path_key = key(path);
    let mut guard = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(entries) = guard.get_mut(&path_key) else {
        return;
    };
    let remove = match entries.get_mut(credential_id) {
        Some(count) if *count > 1 => {
            *count -= 1;
            false
        }
        Some(_) => true,
        None => false,
    };
    if remove {
        entries.remove(credential_id);
    }
    if entries.is_empty() {
        guard.remove(&path_key);
    }
}

/// An acquired soft lease; dropping it releases the lease.
#[derive(Debug)]
pub struct PoolLease {
    path: PathBuf,
    credential_id: String,
    active: bool,
}

impl PoolLease {
    pub fn credential_id(&self) -> &str {
        &self.credential_id
    }
}

impl Drop for PoolLease {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            release(&self.path, &self.credential_id);
        }
    }
}

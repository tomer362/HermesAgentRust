//! Profile-multiplexing guards for memory providers (`agent/memory_caller_scope.py`).
//!
//! A tool call or lifecycle hook runs only when the caller names the profile the manager was
//! initialized for; a caller naming another profile is refused with a generic model-facing
//! error while the reason and both homes go to stderr. One provider instance serves one
//! profile: a second home claiming the same live instance is refused rather than rebound.
//! The global claim registry is injectable for deterministic tests.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use hermes_config::secret_scope::current_secret_scope;

pub const CALLER_PROFILE_REFUSAL: &str = "memory_caller_profile_unresolved";
pub const SHARED_INSTANCE_REFUSAL: &str = "memory_provider_instance_shared";

/// What the model/chat sees for a refused memory tool call: no check name, no home paths.
pub fn refused_tool_message(tool_name: &str) -> String {
    format!("Memory tool '{tool_name}' refused. Ask the operator to check `hermes logs errors`.")
}

/// Resolve a profile home to a stable comparison key (`hermes_home_key` equivalent).
pub fn home_key(home: &Path) -> Option<String> {
    if home.as_os_str().is_empty() {
        return None;
    }
    let resolved = std::fs::canonicalize(home).unwrap_or_else(|_| {
        if home.is_absolute() {
            home.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(home))
                .unwrap_or_else(|_| home.to_path_buf())
        }
    });
    Some(resolved.to_string_lossy().into_owned())
}

/// The profile the caller's context names: an explicit keyword, else the profile whose
/// secret scope is bound on this thread. `None` when the context names no profile.
pub fn explicit_caller_home(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit
        .map(Path::to_path_buf)
        .or_else(|| current_secret_scope().map(|scope| scope.profile_home().to_path_buf()))
}

/// Whether a call labeled `label` may reach the provider initialized for `bound_home`.
///
/// A caller naming a different profile is refused; a caller naming no profile falls back to
/// the legacy single-profile behavior (allowed) because this port does not set a global
/// multiplex flag.
pub fn owner_allows(bound_home: Option<&Path>, explicit_home: Option<&Path>, label: &str) -> bool {
    let Some(bound_home) = bound_home.filter(|home| !home.as_os_str().is_empty()) else {
        return true;
    };
    let Some(caller_home) = explicit_caller_home(explicit_home) else {
        return true;
    };
    let bound_key = home_key(bound_home);
    let caller_key = home_key(&caller_home);
    if bound_key.is_some() && bound_key == caller_key {
        return true;
    }
    eprintln!(
        "Memory {label} refused ({CALLER_PROFILE_REFUSAL}): the caller's profile is not the one its provider was initialized for; caller profile home {:?}, provider bound to {:?}",
        caller_home, bound_home
    );
    false
}

struct Claim {
    home_key: String,
    owners: BTreeSet<u64>,
}

/// Live provider-instance ownership registry keyed by instance address.
#[derive(Default)]
pub struct InstanceClaimRegistry {
    claims: Mutex<HashMap<usize, Claim>>,
}

impl InstanceClaimRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that `instance` belongs to `home` for `owner_id`. False when another home
    /// already owns the instance; the conflicting home key is returned for logging.
    pub fn claim(&self, instance: usize, home: &Path, owner_id: u64) -> Result<(), String> {
        let key = home_key(home).unwrap_or_else(|| home.to_string_lossy().into_owned());
        let mut claims = self.claims.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = claims.entry(instance).or_insert_with(|| Claim {
            home_key: key.clone(),
            owners: BTreeSet::new(),
        });
        if entry.home_key != key {
            return Err(entry.home_key.clone());
        }
        entry.owners.insert(owner_id);
        Ok(())
    }

    /// Release one manager's claim on `instance`.
    pub fn release(&self, instance: usize, owner_id: u64) {
        let mut claims = self.claims.lock().unwrap_or_else(PoisonError::into_inner);
        let remove = match claims.get_mut(&instance) {
            Some(entry) => {
                entry.owners.remove(&owner_id);
                entry.owners.is_empty()
            }
            None => false,
        };
        if remove {
            claims.remove(&instance);
        }
    }

    /// Release every claim held by `owner_id` (manager drop).
    pub fn release_owner(&self, owner_id: u64) {
        let mut claims = self.claims.lock().unwrap_or_else(PoisonError::into_inner);
        claims.retain(|_, entry| {
            entry.owners.remove(&owner_id);
            !entry.owners.is_empty()
        });
    }

    pub fn owner_home(&self, instance: usize) -> Option<String> {
        self.claims
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&instance)
            .map(|entry| entry.home_key.clone())
    }

    pub fn clear(&self) {
        self.claims
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

static SHARED_CLAIMS: OnceLock<Arc<InstanceClaimRegistry>> = OnceLock::new();
static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(1);

/// Process-wide claim registry shared by managers.
pub fn shared_instance_claims() -> Arc<InstanceClaimRegistry> {
    Arc::clone(SHARED_CLAIMS.get_or_init(|| Arc::new(InstanceClaimRegistry::new())))
}

/// Allocate a unique owner id for a manager.
pub fn next_owner_id() -> u64 {
    NEXT_OWNER_ID.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_keys_compare_resolved_paths() {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path();
        let nested = home.join(".");
        assert_eq!(home_key(home), home_key(&nested));
        assert!(home_key(Path::new("")).is_none());
    }

    #[test]
    fn instance_claims_refuse_a_second_home_and_release_when_owners_drop() {
        let registry = InstanceClaimRegistry::new();
        let alpha = tempfile::tempdir().unwrap();
        let beta = tempfile::tempdir().unwrap();
        assert!(registry.claim(7, alpha.path(), 1).is_ok());
        // Same home from another manager is allowed and tracked independently.
        assert!(registry.claim(7, alpha.path(), 2).is_ok());
        let conflict = registry.claim(7, beta.path(), 3).unwrap_err();
        assert!(
            conflict.contains(&alpha.path().display().to_string()),
            "{conflict}"
        );
        registry.release(7, 1);
        assert!(registry.owner_home(7).is_some());
        registry.release(7, 2);
        assert!(registry.owner_home(7).is_none());
        // Once the last manager is gone, another profile may claim the instance.
        assert!(registry.claim(7, beta.path(), 3).is_ok());
        registry.release_owner(3);
        assert!(registry.owner_home(7).is_none());
    }

    #[test]
    fn owner_scope_refuses_another_profile_but_allows_unbound_callers() {
        let alpha = tempfile::tempdir().unwrap();
        let beta = tempfile::tempdir().unwrap();
        assert!(owner_allows(None, Some(beta.path()), "tool recall"));
        assert!(owner_allows(
            Some(alpha.path()),
            Some(alpha.path()),
            "tool recall"
        ));
        assert!(owner_allows(Some(alpha.path()), None, "tool recall"));
        assert!(!owner_allows(
            Some(alpha.path()),
            Some(beta.path()),
            "tool recall"
        ));
        // A bound profile secret scope supplies the caller's profile explicitly.
        let scope = hermes_config::secret_scope::ProfileSecretScope::from_profile(beta.path());
        hermes_config::secret_scope::with_secret_scope(scope, || {
            assert!(!owner_allows(Some(alpha.path()), None, "hook sync_turn"));
            assert!(owner_allows(Some(beta.path()), None, "hook sync_turn"));
        });
    }
}

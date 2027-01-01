//! Per-profile MCP connection ownership and adoption ledger.
//!
//! Mirrors the session layer's cross-profile adoption contract as an injectable ledger for the
//! standalone supervisor and other hosts: one profile owns a live connection (with its resolved
//! identity digest, never credentials), and other profiles may adopt it only when the owner is
//! present and the identity digest matches. Re-registering an owner with a different identity (or
//! removing it) evicts every adopter and reports that list so callers can fail their next calls
//! closed / reconnect. OAuth and stdio connections are not adoptable (`identity: None`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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

type OwnerKey = (PathBuf, String);

#[derive(Default)]
struct LedgerInner {
    entries: BTreeMap<OwnerKey, ConnectionOwnership>,
    next_generation: u64,
}

/// Bounded in-memory ownership/adoption ledger.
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
        let profile = normalize(profile);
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
                owner_profile: profile,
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
    }

    /// Remove the owner record; returns the profiles that had adopted it (now evicted).
    pub fn remove_owner(&self, profile: &Path, server_name: &str) -> Vec<PathBuf> {
        let key = (normalize(profile), server_name.trim().to_owned());
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .remove(&key)
            .map(|entry| entry.adopters())
            .unwrap_or_default()
    }

    /// Adopt another profile's live connection by resolved identity digest.
    pub fn adopt(
        &self,
        owner_profile: &Path,
        server_name: &str,
        adopter_profile: &Path,
        identity: &str,
    ) -> Result<ConnectionOwnership, OwnershipError> {
        let key = (normalize(owner_profile), server_name.trim().to_owned());
        let adopter = normalize(adopter_profile);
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
    }

    /// Drop one adopter from an owner's record. Returns whether it was present.
    pub fn release_adopter(
        &self,
        owner_profile: &Path,
        server_name: &str,
        adopter_profile: &Path,
    ) -> bool {
        let key = (normalize(owner_profile), server_name.trim().to_owned());
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get_mut(&key)
            .is_some_and(|entry| entry.adopted_by.remove(&normalize(adopter_profile)))
    }

    /// Remove `profile` from every adopters list (profile shutdown/prune). Returns the number of
    /// adoption relationships released.
    pub fn release_profile(&self, profile: &Path) -> usize {
        let profile = normalize(profile);
        let mut released = 0;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for entry in inner.entries.values_mut() {
            if entry.adopted_by.remove(&profile) {
                released += 1;
            }
        }
        released
    }

    /// Remove every record owned by `profile`; returns `(server_name, evicted_adopters)`.
    pub fn remove_profile(&self, profile: &Path) -> Vec<(String, Vec<PathBuf>)> {
        let profile = normalize(profile);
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
    }

    pub fn owner_of(&self, profile: &Path, server_name: &str) -> Option<ConnectionOwnership> {
        let key = (normalize(profile), server_name.trim().to_owned());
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
}

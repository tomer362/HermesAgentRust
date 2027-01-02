//! Per-profile hydration bookkeeping for external secret sources.
//!
//! The orchestrator publishes one merged overlay per profile; this module tracks which source
//! contributed which applied values so a full reconciliation can report added/changed/revoked
//! names, a single-source `sync --apply` merges with the other sources' last snapshot instead of
//! wiping them, and revocation/clear drops the profile's bookkeeping together with the overlay
//! and redaction origin. Values stay in memory only and are never formatted by `Debug`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

const MAX_TRACKED_PROFILES: usize = 256;

/// Names whose applied state changed between two snapshots of one profile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HydrationDelta {
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub revoked: Vec<String>,
}

/// Value-free description of one profile's hydration bookkeeping (diagnostics/tests).
#[derive(Clone, Debug, PartialEq)]
pub struct HydrationSnapshot {
    pub sources: Vec<String>,
    pub applied_names: Vec<String>,
    pub last_hydrated_unix: f64,
}

#[derive(Clone)]
struct ProfileSources {
    sources: BTreeMap<String, BTreeMap<String, String>>,
    priority: Option<String>,
    last_hydrated_unix: f64,
}

static BOOKKEEPING: LazyLock<Mutex<BTreeMap<PathBuf, ProfileSources>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn profile_key(root: &Path) -> PathBuf {
    root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
}

fn flatten(sources: &BTreeMap<String, BTreeMap<String, String>>) -> BTreeMap<String, String> {
    flatten_with_priority(sources, None)
}

fn flatten_with_priority(
    sources: &BTreeMap<String, BTreeMap<String, String>>,
    priority: Option<&str>,
) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();
    for (name, values) in sources {
        if priority == Some(name.as_str()) {
            continue;
        }
        merged.extend(
            values
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
    if let Some(priority) = priority
        && let Some(values) = sources.get(priority)
    {
        merged.extend(
            values
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
    merged
}

fn delta_between(
    previous: &BTreeMap<String, String>,
    next: &BTreeMap<String, String>,
) -> HydrationDelta {
    let mut delta = HydrationDelta::default();
    for name in next.keys() {
        match previous.get(name) {
            None => delta.added.push(name.clone()),
            Some(old) if old != &next[name] => delta.changed.push(name.clone()),
            Some(_) => {}
        }
    }
    for name in previous.keys() {
        if !next.contains_key(name) {
            delta.revoked.push(name.clone());
        }
    }
    delta
}

fn store_sources(
    lock: &mut BTreeMap<PathBuf, ProfileSources>,
    key: PathBuf,
    sources: BTreeMap<String, BTreeMap<String, String>>,
    priority: Option<String>,
    now_unix: f64,
) {
    if sources.is_empty() {
        lock.remove(&key);
        return;
    }
    if !lock.contains_key(&key)
        && lock.len() >= MAX_TRACKED_PROFILES
        && let Some(oldest) = lock
            .iter()
            .min_by(|left, right| {
                left.1
                    .last_hydrated_unix
                    .total_cmp(&right.1.last_hydrated_unix)
                    .then_with(|| left.0.cmp(right.0))
            })
            .map(|(key, _)| key.clone())
    {
        lock.remove(&oldest);
    }
    lock.insert(
        key,
        ProfileSources {
            sources,
            priority,
            last_hydrated_unix: now_unix,
        },
    );
}

/// Replace every source snapshot for one profile (full reconciliation), returning the merged
/// applied values and the delta against the previous snapshot. Empty sources revoke the profile.
pub(super) fn replace_profile_sources(
    root: &Path,
    sources: BTreeMap<String, BTreeMap<String, String>>,
    now_unix: f64,
) -> (BTreeMap<String, String>, HydrationDelta) {
    let key = profile_key(root);
    let mut lock = BOOKKEEPING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let previous = lock
        .get(&key)
        .map(|entry| flatten(&entry.sources))
        .unwrap_or_default();
    let next = flatten(&sources);
    let delta = delta_between(&previous, &next);
    store_sources(&mut lock, key, sources, None, now_unix);
    (next, delta)
}

/// Replace one source's snapshot while preserving the other sources' last values (single-source
/// credential rotation/sync). The replaced source wins any name it now supplies.
pub(super) fn replace_single_source(
    root: &Path,
    source: &str,
    values: BTreeMap<String, String>,
    now_unix: f64,
) -> (BTreeMap<String, String>, HydrationDelta) {
    let key = profile_key(root);
    let mut lock = BOOKKEEPING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut sources = lock
        .get(&key)
        .map(|entry| entry.sources.clone())
        .unwrap_or_default();
    let previous = flatten(&sources);
    if values.is_empty() {
        sources.remove(source);
    } else {
        sources.insert(source.to_owned(), values);
    }
    let priority = sources.contains_key(source).then(|| source.to_owned());
    let next = flatten_with_priority(&sources, priority.as_deref());
    let delta = delta_between(&previous, &next);
    store_sources(&mut lock, key, sources, priority, now_unix);
    (next, delta)
}

/// Value-free snapshot of one profile's hydration bookkeeping.
pub fn snapshot(root: &Path) -> Option<HydrationSnapshot> {
    let key = profile_key(root);
    let lock = BOOKKEEPING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    lock.get(&key).map(|entry| HydrationSnapshot {
        sources: entry.sources.keys().cloned().collect(),
        applied_names: flatten(&entry.sources).keys().cloned().collect(),
        last_hydrated_unix: entry.last_hydrated_unix,
    })
}

/// Source name that most recently supplied `name` for one profile, if any (metadata only).
pub fn source_for_name(root: &Path, name: &str) -> Option<String> {
    let key = profile_key(root);
    let lock = BOOKKEEPING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = lock.get(&key)?;
    let mut owner = None;
    let mut ordered: Vec<(&String, &BTreeMap<String, String>)> = entry
        .sources
        .iter()
        .filter(|(source, _)| entry.priority.as_deref() != Some(source.as_str()))
        .collect();
    if let Some(priority) = entry.priority.as_deref()
        && let Some(values) = entry.sources.get(priority)
    {
        // The single-source sync winner is applied last by `flatten_with_priority`.
        ordered.push((entry.sources.get_key_value(priority)?.0, values));
    }
    for (source, values) in ordered {
        if values.contains_key(name) {
            owner = Some(source.clone());
        }
    }
    owner
}

/// Canonical roots currently tracked by the per-profile bookkeeping (value-free).
pub fn tracked_roots() -> Vec<PathBuf> {
    BOOKKEEPING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .keys()
        .cloned()
        .collect()
}

/// Drop one profile's bookkeeping and return the names that had been applied before revocation.
pub(super) fn forget(root: &Path) -> Vec<String> {
    let key = profile_key(root);
    let mut lock = BOOKKEEPING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    lock.remove(&key)
        .map(|entry| flatten(&entry.sources).keys().cloned().collect())
        .unwrap_or_default()
}

pub(super) fn clear_all() {
    BOOKKEEPING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_reconciliation_reports_added_changed_revoked_and_bounds_profiles() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let first = BTreeMap::from([(
            "alpha".to_owned(),
            BTreeMap::from([("A".to_owned(), "one".to_owned())]),
        )]);
        let (values, delta) = replace_profile_sources(root, first, 10.0);
        assert_eq!(values["A"], "one");
        assert_eq!(delta.added, vec!["A".to_owned()]);
        assert!(delta.changed.is_empty() && delta.revoked.is_empty());
        let first_snapshot = snapshot(root).unwrap();
        assert_eq!(first_snapshot.sources, vec!["alpha".to_owned()]);
        assert_eq!(first_snapshot.applied_names, vec!["A".to_owned()]);
        assert_eq!(first_snapshot.last_hydrated_unix, 10.0);

        let second = BTreeMap::from([
            (
                "alpha".to_owned(),
                BTreeMap::from([("A".to_owned(), "two".to_owned())]),
            ),
            (
                "beta".to_owned(),
                BTreeMap::from([("B".to_owned(), "new".to_owned())]),
            ),
        ]);
        let (values, delta) = replace_profile_sources(root, second, 20.0);
        assert_eq!(values["A"], "two");
        assert_eq!(delta.added, vec!["B".to_owned()]);
        assert_eq!(delta.changed, vec!["A".to_owned()]);
        assert!(delta.revoked.is_empty());

        let (values, delta) = replace_profile_sources(root, BTreeMap::new(), 30.0);
        assert!(values.is_empty());
        assert_eq!(delta.revoked, vec!["A".to_owned(), "B".to_owned()]);
        assert!(snapshot(root).is_none());
        assert!(forget(root).is_empty());
    }

    #[test]
    fn single_source_replace_preserves_other_sources_and_revokes_disabled_one() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let initial = BTreeMap::from([
            (
                "alpha".to_owned(),
                BTreeMap::from([("A".to_owned(), "one".to_owned())]),
            ),
            (
                "beta".to_owned(),
                BTreeMap::from([("B".to_owned(), "two".to_owned())]),
            ),
        ]);
        replace_profile_sources(root, initial, 1.0);
        let (values, delta) = replace_single_source(
            root,
            "alpha",
            BTreeMap::from([("A".to_owned(), "rotated".to_owned())]),
            2.0,
        );
        assert_eq!(values["A"], "rotated");
        assert_eq!(values["B"], "two");
        assert_eq!(delta.changed, vec!["A".to_owned()]);
        assert!(delta.revoked.is_empty());
        assert_eq!(
            snapshot(root).unwrap().sources,
            vec!["alpha".to_owned(), "beta".to_owned()]
        );
        // Disabling/clearing one source revokes only that source's names.
        let (values, delta) = replace_single_source(root, "alpha", BTreeMap::new(), 3.0);
        assert_eq!(values.len(), 1);
        assert_eq!(values["B"], "two");
        assert_eq!(delta.revoked, vec!["A".to_owned()]);
        // A newly synced source overrides a name another source previously supplied.
        let (values, delta) = replace_single_source(
            root,
            "gamma",
            BTreeMap::from([("B".to_owned(), "override".to_owned())]),
            4.0,
        );
        assert_eq!(values["B"], "override");
        assert_eq!(delta.changed, vec!["B".to_owned()]);
    }

    #[test]
    fn debug_output_never_contains_values() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        replace_profile_sources(
            root,
            BTreeMap::from([(
                "alpha".to_owned(),
                BTreeMap::from([("SECRET_TOKEN".to_owned(), "opaque-value-123".to_owned())]),
            )]),
            1.0,
        );
        let rendered = format!("{:?}", snapshot(root).unwrap());
        assert!(rendered.contains("SECRET_TOKEN"));
        assert!(!rendered.contains("opaque-value-123"));
    }
}

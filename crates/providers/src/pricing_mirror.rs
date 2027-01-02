//! Cross-process disk mirror for live pricing catalogs
//! (`<profile>/cache/live_pricing_cache.json`).
//!
//! Live `/v1/models` pricing rows and the Nous catalog `usage_basis` are process-cached today, so
//! a fresh CLI or dashboard process starts cold even when another process just fetched the same
//! endpoint. This mirror persists successful non-empty catalogs keyed by endpoint scope plus a
//! non-secret credential fingerprint (never the API key), serialized across processes with the
//! shared sibling `.lock` advisory lock ([`AuthStoreLock`]) and bounded by a 24 h stale TTL.
//! Failed/empty fetches are never mirrored, malformed/oversized files are ignored (fail-open),
//! and entries whose explicit TTL (the 300 s Nous Portal catalog) expired are dropped.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth_store::AuthStoreLock;
use crate::pricing::{PricingEntry, UsageBasis, pricing_cache_key, sanitize_usage_basis};

/// Disk mirror schema version.
pub const PRICING_MIRROR_VERSION: u32 = 1;
/// Maximum age of a mirrored catalog row when no explicit provider TTL applies.
pub const PRICING_DISK_STALE_TTL_SECONDS: f64 = 24.0 * 3600.0;
/// Largest mirror file read or written (2 MiB).
pub const PRICING_MIRROR_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum endpoint+credential entries retained in one mirror file.
pub const PRICING_MIRROR_MAX_ENTRIES: usize = 64;
/// Maximum model rows retained per mirrored catalog.
pub const PRICING_MIRROR_MAX_ROWS: usize = 5_000;

/// `<profile>/cache/live_pricing_cache.json`.
pub fn pricing_mirror_path(profile_root: &Path) -> PathBuf {
    profile_root.join("cache").join("live_pricing_cache.json")
}

/// Sibling advisory lock file beside the mirror (`<mirror>.lock`).
pub fn pricing_mirror_lock_path(profile_root: &Path) -> PathBuf {
    pricing_mirror_path(profile_root).with_extension("lock")
}

/// One mirrored catalog read back from disk.
#[derive(Clone, Debug, PartialEq)]
pub struct MirroredCatalog {
    pub rows: BTreeMap<String, PricingEntry>,
    pub usage_basis: Option<UsageBasis>,
    /// Wall timestamp the catalog was stored at.
    pub stored_at: f64,
    /// Age in seconds when read (clamped at 0 for clock skew).
    pub age: f64,
    /// Remaining lifetime in seconds until the explicit TTL or the 24 h stale bound.
    pub ttl_remaining: f64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct MirrorFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, MirrorEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct MirrorEntry {
    stored_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    usage_basis: Option<Value>,
    #[serde(default)]
    rows: BTreeMap<String, Value>,
}

fn entry_age(entry: &MirrorEntry, now: f64) -> Option<f64> {
    if !entry.stored_at.is_finite() || entry.stored_at <= 0.0 || !now.is_finite() {
        return None;
    }
    let age = (now - entry.stored_at).max(0.0);
    if age > PRICING_DISK_STALE_TTL_SECONDS {
        return None;
    }
    if let Some(deadline) = entry.expires_at
        && (!deadline.is_finite() || now >= deadline)
    {
        return None;
    }
    Some(age)
}

fn entry_expired(entry: &MirrorEntry, now: f64) -> bool {
    entry_age(entry, now).is_none()
}

fn ttl_remaining(entry: &MirrorEntry, now: f64, age: f64) -> f64 {
    match entry.expires_at {
        Some(deadline) => (deadline - now).max(0.0),
        None => (PRICING_DISK_STALE_TTL_SECONDS - age).max(0.0),
    }
}

fn read_mirror_file(path: &Path) -> Option<MirrorFile> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > PRICING_MIRROR_MAX_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let file: MirrorFile = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    if file.version != PRICING_MIRROR_VERSION {
        return None;
    }
    Some(file)
}

fn mirror_file_path(profile_root: &Path) -> Option<PathBuf> {
    if !profile_root.is_dir() {
        return None;
    }
    Some(pricing_mirror_path(profile_root))
}

/// Persist one successful catalog into the profile's disk mirror. Best-effort:
/// returns `false` for unknown/dead profile homes, empty catalogs, non-finite timestamps or
/// write failures. The read-modify-write is serialized across processes and preserves sibling
/// endpoint entries.
pub fn store_catalog(
    profile_root: &Path,
    scope: &str,
    api_key: &str,
    rows: &BTreeMap<String, PricingEntry>,
    usage_basis: Option<&UsageBasis>,
    now: f64,
    ttl_seconds: Option<f64>,
) -> bool {
    if rows.is_empty() || !now.is_finite() {
        return false;
    }
    let Some(path) = mirror_file_path(profile_root) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(_lock) = AuthStoreLock::acquire_path(&path) else {
        return false;
    };
    let mut file = read_mirror_file(&path).unwrap_or_else(|| MirrorFile {
        version: PRICING_MIRROR_VERSION,
        entries: BTreeMap::new(),
    });
    file.version = PRICING_MIRROR_VERSION;
    file.entries.retain(|_, entry| !entry_expired(entry, now));
    let serialized_rows: BTreeMap<String, Value> = rows
        .iter()
        .take(PRICING_MIRROR_MAX_ROWS)
        .map(|(model, entry)| (model.clone(), entry.to_json()))
        .collect();
    let expires_at = ttl_seconds
        .filter(|ttl| ttl.is_finite() && *ttl > 0.0)
        .map(|ttl| now + ttl);
    file.entries.insert(
        pricing_cache_key(scope, api_key),
        MirrorEntry {
            stored_at: now,
            expires_at,
            usage_basis: usage_basis.map(UsageBasis::to_json),
            rows: serialized_rows,
        },
    );
    if file.entries.len() > PRICING_MIRROR_MAX_ENTRIES {
        let mut ordered: Vec<(String, f64)> = file
            .entries
            .iter()
            .map(|(key, entry)| (key.clone(), entry.stored_at))
            .collect();
        ordered.sort_by(|left, right| {
            left.1
                .partial_cmp(&right.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.0.cmp(&right.0))
        });
        let drop_count = file.entries.len() - PRICING_MIRROR_MAX_ENTRIES;
        for (key, _) in ordered.into_iter().take(drop_count) {
            file.entries.remove(&key);
        }
    }
    write_mirror_file(&path, parent, &file)
}

fn write_mirror_file(path: &Path, parent: &Path, file: &MirrorFile) -> bool {
    let Ok(mut temp) = tempfile::NamedTempFile::new_in(parent) else {
        return false;
    };
    let write = (|| -> std::io::Result<()> {
        serde_json::to_writer(&mut temp, file)?;
        temp.write_all(b"\n")?;
        Ok(())
    })();
    if write.is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o600));
    }
    temp.persist(path).is_ok()
}

/// Read one mirrored catalog (scope + credential fingerprint) within the mirror's freshness
/// bounds. Corrupt, outdated, oversized, unknown-version or mismatched-credential files return
/// `None` fail-open.
pub fn load_catalog(
    profile_root: &Path,
    scope: &str,
    api_key: &str,
    now: f64,
) -> Option<MirroredCatalog> {
    if !profile_root.is_dir() || !now.is_finite() {
        return None;
    }
    let path = pricing_mirror_path(profile_root);
    let file = read_mirror_file(&path)?;
    let key = pricing_cache_key(scope, api_key);
    let entry = file.entries.get(&key)?;
    let age = entry_age(entry, now)?;
    let mut rows = BTreeMap::new();
    for (model, value) in &entry.rows {
        let model = model.trim();
        if model.is_empty() {
            continue;
        }
        if let Some(parsed) = PricingEntry::from_json(value) {
            rows.insert(model.to_owned(), parsed);
        }
        if rows.len() >= PRICING_MIRROR_MAX_ROWS {
            break;
        }
    }
    if rows.is_empty() {
        return None;
    }
    let usage_basis = entry.usage_basis.as_ref().and_then(sanitize_usage_basis);
    Some(MirroredCatalog {
        rows,
        usage_basis,
        stored_at: entry.stored_at,
        age,
        ttl_remaining: ttl_remaining(entry, now, age),
    })
}

/// Remove the profile's pricing mirror under the sibling advisory lock. Returns `true` when the
/// file is gone (already absent counts as success).
pub fn clear_catalog(profile_root: &Path) -> bool {
    let Some(path) = mirror_file_path(profile_root) else {
        return false;
    };
    let Ok(_lock) = AuthStoreLock::acquire_path(&path) else {
        return false;
    };
    match std::fs::remove_file(&path) {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rows(model: &str) -> BTreeMap<String, PricingEntry> {
        BTreeMap::from([(
            model.to_owned(),
            PricingEntry {
                prompt: "0.000001".to_owned(),
                completion: "0.000002".to_owned(),
                input_cache_read: Some("0.0000001".to_owned()),
                usage_multiplier: Some(2.5),
                is_free: Some(false),
                ..PricingEntry::default()
            },
        )])
    }

    #[test]
    fn mirror_round_trips_rows_basis_and_ttl_without_secrets() {
        let root = tempfile::tempdir().unwrap();
        let base = "https://openrouter.example/api/v1";
        let key = "super-secret-api-key";
        let basis = UsageBasis {
            model_id: "base/model".to_owned(),
            name: "Base Model".to_owned(),
        };
        assert!(store_catalog(
            root.path(),
            base,
            key,
            &rows("vendor/model"),
            Some(&basis),
            1_000.0,
            None,
        ));
        let loaded = load_catalog(root.path(), base, key, 1_000.0).unwrap();
        assert_eq!(loaded.rows["vendor/model"].prompt, "0.000001");
        assert_eq!(loaded.rows["vendor/model"].usage_multiplier, Some(2.5));
        assert_eq!(loaded.usage_basis, Some(basis));
        assert_eq!(loaded.age, 0.0);
        assert_eq!(loaded.ttl_remaining, PRICING_DISK_STALE_TTL_SECONDS);
        assert!(pricing_mirror_lock_path(root.path()).exists());
        let text = std::fs::read_to_string(pricing_mirror_path(root.path())).unwrap();
        assert!(!text.contains(key), "mirror must never persist the API key");
        assert!(text.contains("\\u0000auth:"), "{text}");
        assert!(text.contains("\"version\":1"), "{text}");
        // Another credential (or anonymous read) never sees the row.
        assert!(load_catalog(root.path(), base, "other-key", 1_000.0).is_none());
        assert!(load_catalog(root.path(), base, "", 1_000.0).is_none());
        // Explicit TTL entries expire at the deadline; stale bound applies otherwise.
        assert!(load_catalog(root.path(), base, key, 1_000.0).is_some());
        assert!(
            load_catalog(
                root.path(),
                base,
                key,
                1_000.0 + PRICING_DISK_STALE_TTL_SECONDS
            )
            .is_some()
        );
        assert!(
            load_catalog(
                root.path(),
                base,
                key,
                1_000.0 + PRICING_DISK_STALE_TTL_SECONDS + 1.0
            )
            .is_none()
        );
        assert!(store_catalog(
            root.path(),
            "https://nous.example/v1",
            key,
            &rows("nous/model"),
            None,
            2_000.0,
            Some(300.0),
        ));
        assert!(load_catalog(root.path(), "https://nous.example/v1", key, 2_299.0).is_some());
        assert!(load_catalog(root.path(), "https://nous.example/v1", key, 2_300.0).is_none());
    }

    #[test]
    fn concurrent_writers_preserve_sibling_entries_and_prune_expired() {
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().to_path_buf();
        let mut handles = Vec::new();
        for index in 0..8 {
            let root_path = root_path.clone();
            handles.push(std::thread::spawn(move || {
                let scope = format!("https://p{index}.example/api/v1");
                for round in 0..4 {
                    assert!(store_catalog(
                        &root_path,
                        &scope,
                        "shared-key",
                        &rows(&format!("vendor/m{index}-{round}")),
                        None,
                        1_000.0,
                        None,
                    ));
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let entries = read_mirror_file(&pricing_mirror_path(&root_path))
            .unwrap()
            .entries;
        assert_eq!(entries.len(), 8);
        for index in 0..8 {
            let scope = format!("https://p{index}.example/api/v1");
            let loaded = load_catalog(&root_path, &scope, "shared-key", 1_000.0).unwrap();
            assert!(loaded.rows.contains_key(&format!("vendor/m{index}-3")));
        }
        // Expired sibling entries are pruned when any new write lands.
        assert!(store_catalog(
            &root_path,
            "https://fresh.example/api/v1",
            "shared-key",
            &rows("fresh/model"),
            None,
            1_000.0 + PRICING_DISK_STALE_TTL_SECONDS + 10.0,
            None,
        ));
        let entries = read_mirror_file(&pricing_mirror_path(&root_path))
            .unwrap()
            .entries;
        assert_eq!(entries.len(), 1);
        assert!(clear_catalog(&root_path));
        assert!(!pricing_mirror_path(&root_path).exists());
        assert!(clear_catalog(&root_path));
    }

    #[test]
    fn corrupt_oversized_unknown_version_and_dead_homes_fail_open() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let path = cache.join("live_pricing_cache.json");
        assert!(load_catalog(root.path(), "https://x.example/api/v1", "k", 10.0).is_none());
        std::fs::write(&path, "{not json").unwrap();
        assert!(load_catalog(root.path(), "https://x.example/api/v1", "k", 10.0).is_none());
        std::fs::write(&path, json!({"version": 99, "entries": {}}).to_string()).unwrap();
        assert!(load_catalog(root.path(), "https://x.example/api/v1", "k", 10.0).is_none());
        std::fs::write(&path, vec![b' '; (PRICING_MIRROR_MAX_BYTES as usize) + 1]).unwrap();
        assert!(load_catalog(root.path(), "https://x.example/api/v1", "k", 10.0).is_none());

        let dead = root.path().join("missing-profile");
        assert!(!store_catalog(
            &dead,
            "https://x.example/api/v1",
            "k",
            &rows("m"),
            None,
            10.0,
            None,
        ));
        assert!(!dead.exists());
        assert!(!clear_catalog(&dead));
        // Empty catalogs are never mirrored.
        assert!(!store_catalog(
            root.path(),
            "https://x.example/api/v1",
            "k",
            &BTreeMap::new(),
            None,
            10.0,
            None,
        ));
    }
}

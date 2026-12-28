//! Profile file enumeration for remote backends (upstream `terminal_backends/credential_files.py`
//! + `file_sync.iter_sync_files`).
//!
//! Skills, explicitly configured credential files and generated-cache directories are mirrored
//! under `<remote_home>/.hermes`. Symlinks are never followed, credential files must stay inside
//! the profile root and master credential stores are refused (the two google-workspace service
//! tokens keep their upstream carve-out). Credential files are upload-only during sync-back.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Skill bookkeeping/dependency dirs excluded from sync (`EXCLUDED_SKILL_DIRS`).
pub const EXCLUDED_SKILL_DIRS: &[&str] = &[
    ".git",
    ".github",
    ".hub",
    ".archive",
    ".curator_backups",
    ".locks",
    ".hermes-dist",
    ".venv",
    "venv",
    "node_modules",
    "site-packages",
    "__pycache__",
    ".tox",
    ".nox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];

/// Generated media cache keeps only recent files (upstream `MEDIA_CACHE_MAX_AGE_HOURS = 24`).
pub const GENERATED_CACHE_SUBDIR: &str = "cache/generated";
pub const GENERATED_CACHE_MAX_AGE_HOURS: u64 = 24;

/// `(new_subpath, legacy_name)` pairs matching upstream `_CACHE_DIRS`.
pub const CACHE_DIRS: &[(&str, &str)] = &[
    ("cache/documents", "document_cache"),
    ("cache/images", "image_cache"),
    ("cache/audio", "audio_cache"),
    ("cache/videos", "video_cache"),
    ("cache/screenshots", "browser_screenshots"),
    ("cache/web", "web_cache"),
    ("cache/delegation", "delegation_cache"),
    ("cache/spillover", "cache/spillover"),
    ("cache/pruned", "cache/pruned"),
    ("cache/generated", "cache/generated"),
    ("images", "images"),
    ("attachments", "attachments"),
    ("composer-pastes", "composer-pastes"),
];

/// Root-level service tokens that stay mountable though read_file denies them.
pub const MOUNTABLE_SERVICE_TOKENS: &[&str] = &["google_token.json", "google_client_secret.json"];

/// Profile-relative credential stores that are never synced/mounted.
const MASTER_STORE_FILES: &[&str] = &[
    "auth.json",
    "auth.json.corrupt",
    "auth.lock",
    ".anthropic_oauth.json",
    ".env",
    ".op.env",
    "webhook_subscriptions.json",
    "auth/google_oauth.json",
    "google_token.json",
    "google_client_secret.json",
    "google_oauth_pending.json",
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
    "cache/bws_cache.json",
    "cache/bws_cache.enc.json",
    "cache/op_cache.json",
    "runtime/photon-sidecar.json",
    "state.db",
];

const MASTER_STORE_DIRS: &[&str] = &[
    "mcp-tokens",
    "vault",
    "browser-profile",
    "webapp",
    "pairing",
    "platforms/pairing",
    "whatsapp/session",
    "platforms/whatsapp/session",
    "matrix/store",
    "platforms/matrix/store",
    "backend_migration",
    "sessions",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileSyncPlan {
    /// `(host_path, remote_path)` pairs, sorted by remote path.
    pub files: Vec<(String, String)>,
    /// Absolute host paths whose remote changes never overwrite the host copy.
    pub upload_only: Vec<String>,
}

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// Enumerate profile files to sync under `remote_base` (`<remote_home>/.hermes`).
pub fn profile_sync_plan(
    profile: &Path,
    remote_base: &str,
    credential_files: &[String],
    now_secs: f64,
) -> ProfileSyncPlan {
    let base = remote_base.trim_end_matches('/');
    let base = if base.is_empty() { ".hermes" } else { base };
    let mut entries: BTreeMap<String, (String, bool)> = BTreeMap::new();

    // Explicit credential files: contained, regular, and not a master store.
    for raw in credential_files {
        let Some((host, relative)) = resolve_credential_file(profile, raw) else {
            continue;
        };
        let remote = format!("{base}/{relative}");
        entries.insert(remote, (host, true));
    }

    // Local skills tree (symlinks skipped, excluded bookkeeping dirs pruned).
    let skills = profile.join("skills");
    if skills.is_dir() {
        let mut files = Vec::new();
        collect_tree(&skills, &skills, true, None, &mut files);
        for (host, relative) in files {
            let remote = format!("{base}/skills/{relative}");
            entries.insert(remote, (host, false));
        }
    }

    // Cache/staging dirs (new layout preferred, populated legacy dir supported).
    let generated_cutoff = now_secs - (GENERATED_CACHE_MAX_AGE_HOURS * 3600) as f64;
    for (new_subpath, old_name) in CACHE_DIRS {
        let new_host = profile.join(new_subpath);
        let host_dir = if new_host.is_dir() {
            new_host
        } else if old_name != new_subpath {
            let legacy = profile.join(old_name);
            if legacy.is_dir() { legacy } else { continue }
        } else {
            continue;
        };
        let cutoff = (*new_subpath == GENERATED_CACHE_SUBDIR).then_some(generated_cutoff);
        let mut files = Vec::new();
        collect_tree(&host_dir, &host_dir, false, cutoff, &mut files);
        for (host, relative) in files {
            let remote = format!("{base}/{new_subpath}/{relative}");
            entries.insert(remote, (host, false));
        }
    }

    let mut plan = ProfileSyncPlan::default();
    for (remote, (host, upload_only)) in entries {
        if upload_only {
            plan.upload_only.push(host.clone());
        }
        plan.files.push((host, remote));
    }
    plan.files.sort_by(|a, b| a.1.cmp(&b.1));
    plan.upload_only.sort();
    plan.upload_only.dedup();
    plan
}

fn posix_join(parts: &[String]) -> String {
    parts.join("/")
}

fn resolve_credential_file(profile: &Path, raw: &str) -> Option<(String, String)> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || raw.as_bytes().get(1) == Some(&b':')
    {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for part in raw.split(['/', '\\']) {
        match part {
            "" | "." => continue,
            ".." => return None,
            other => parts.push(other.to_owned()),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let root = fs::canonicalize(profile).ok()?;
    let candidate = parts
        .iter()
        .fold(profile.to_path_buf(), |path, part| path.join(part));
    let resolved = fs::canonicalize(&candidate).ok()?;
    let metadata = fs::metadata(&resolved).ok()?;
    if !metadata.is_file() || !resolved.starts_with(&root) {
        return None;
    }
    let canonical_parts: Vec<String> = resolved
        .strip_prefix(&root)
        .ok()?
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let service_token = canonical_parts.len() == 1
        && resolved.parent() == Some(root.as_path())
        && MOUNTABLE_SERVICE_TOKENS.contains(&canonical_parts[0].as_str());
    if !service_token && (is_master_store(&parts) || is_master_store(&canonical_parts)) {
        return None;
    }
    Some((resolved.display().to_string(), posix_join(&parts)))
}

fn is_master_store(parts: &[String]) -> bool {
    if parts.is_empty() {
        return false;
    }
    let normalized: Vec<String> = parts
        .iter()
        .map(|part| part.to_lowercase().replace('ſ', "s"))
        .collect();
    let joined = normalized.join("/");
    if MASTER_STORE_FILES.contains(&joined.as_str()) {
        return true;
    }
    if normalized
        .last()
        .is_some_and(|name| name.starts_with("auth.json.") || name.starts_with(".env.bak"))
    {
        return true;
    }
    MASTER_STORE_DIRS
        .iter()
        .any(|dir| joined == *dir || joined.starts_with(&format!("{dir}/")))
}

fn collect_tree(
    root: &Path,
    directory: &Path,
    excluded_skill_dirs: bool,
    modified_after: Option<f64>,
    out: &mut Vec<(String, String)>,
) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if file_type.is_dir() {
            if excluded_skill_dirs && EXCLUDED_SKILL_DIRS.contains(&name.as_str()) {
                continue;
            }
            collect_tree(root, &path, excluded_skill_dirs, modified_after, out);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        if let Some(cutoff) = modified_after {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs_f64());
            if modified.is_none_or(|modified| modified < cutoff) {
                continue;
            }
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let relative = relative
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        out.push((path.display().to_string(), relative));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerates_skills_cache_and_credential_files_with_upload_only() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir_all(profile.join("skills/demo/references")).unwrap();
        fs::create_dir_all(profile.join("skills/.hub/cache")).unwrap();
        fs::write(profile.join("skills/demo/SKILL.md"), "# demo").unwrap();
        fs::write(profile.join("skills/demo/references/api.md"), "api").unwrap();
        fs::write(profile.join("skills/.hub/cache/blob"), "junk").unwrap();
        fs::create_dir_all(profile.join("cache/images")).unwrap();
        fs::write(profile.join("cache/images/pic.png"), "png").unwrap();
        fs::create_dir_all(profile.join("document_cache")).unwrap();
        fs::write(profile.join("document_cache/doc.txt"), "doc").unwrap();
        fs::create_dir_all(profile.join("composer-pastes")).unwrap();
        fs::write(profile.join("composer-pastes/p.md"), "paste").unwrap();
        fs::write(profile.join("oauth.json"), "{\"t\":1}").unwrap();
        fs::write(profile.join(".env"), "SECRET=1\n").unwrap();

        let plan = profile_sync_plan(
            &profile,
            "/home/dev/.hermes",
            &[
                "oauth.json".to_owned(),
                "../outside.json".to_owned(),
                "/etc/passwd".to_owned(),
                ".env".to_owned(),
                "missing.json".to_owned(),
            ],
            1_000_000.0,
        );
        let remotes: Vec<&str> = plan
            .files
            .iter()
            .map(|(_, remote)| remote.as_str())
            .collect();
        assert!(
            remotes.contains(&"/home/dev/.hermes/skills/demo/SKILL.md"),
            "{remotes:?}"
        );
        assert!(
            remotes.contains(&"/home/dev/.hermes/skills/demo/references/api.md"),
            "{remotes:?}"
        );
        assert!(
            !remotes.iter().any(|path| path.contains(".hub")),
            "{remotes:?}"
        );
        assert!(
            remotes.contains(&"/home/dev/.hermes/cache/images/pic.png"),
            "{remotes:?}"
        );
        assert!(
            remotes.contains(&"/home/dev/.hermes/cache/documents/doc.txt"),
            "{remotes:?}"
        );
        assert!(
            remotes.contains(&"/home/dev/.hermes/composer-pastes/p.md"),
            "{remotes:?}"
        );
        assert!(
            remotes.contains(&"/home/dev/.hermes/oauth.json"),
            "{remotes:?}"
        );
        assert!(
            !remotes.iter().any(|path| path.ends_with(".env")),
            "{remotes:?}"
        );
        assert!(
            !remotes.iter().any(|path| path.contains("outside")),
            "{remotes:?}"
        );
        assert_eq!(plan.upload_only.len(), 1);
        assert!(
            plan.upload_only[0].ends_with("oauth.json"),
            "{:?}",
            plan.upload_only
        );
    }

    #[test]
    fn generated_cache_only_syncs_recent_files() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let generated = profile.join("cache/generated");
        fs::create_dir_all(&generated).unwrap();
        let fresh = generated.join("fresh.bin");
        let old = generated.join("old.bin");
        fs::write(&fresh, "new").unwrap();
        fs::write(&old, "old").unwrap();
        let now = SystemTime::now();
        let old_time = now - std::time::Duration::from_secs(48 * 3600);
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        let now_secs = now.duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let plan = profile_sync_plan(&profile, "/root/.hermes", &[], now_secs);
        let remotes: Vec<&str> = plan
            .files
            .iter()
            .map(|(_, remote)| remote.as_str())
            .collect();
        assert!(
            remotes.contains(&"/root/.hermes/cache/generated/fresh.bin"),
            "{remotes:?}"
        );
        assert!(
            !remotes.iter().any(|path| path.ends_with("old.bin")),
            "{remotes:?}"
        );
    }

    #[test]
    fn master_stores_refused_but_root_service_tokens_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir_all(profile.join("mcp-tokens")).unwrap();
        fs::create_dir_all(profile.join("skills/demo")).unwrap();
        for path in [
            ".env",
            "auth.json",
            "auth.json.corrupt",
            ".anthropic_oauth.json",
            "webhook_subscriptions.json",
            "mcp-tokens/srv.json",
            "cache/bws_cache.json",
            "google_oauth_pending.json",
        ] {
            let full = profile.join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, "{}").unwrap();
        }
        fs::write(profile.join("google_token.json"), "{}").unwrap();
        fs::write(profile.join("skills/demo/google_token.json"), "{}").unwrap();
        let candidate = dir.path().join("outside.json");
        fs::write(&candidate, "{}").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&candidate, profile.join("escape.json")).unwrap();
        }
        let credentials = [
            ".env",
            "auth.json",
            "auth.json.corrupt",
            ".anthropic_oauth.json",
            "webhook_subscriptions.json",
            "mcp-tokens/srv.json",
            "cache/bws_cache.json",
            "google_oauth_pending.json",
            "google_token.json",
            "skills/demo/google_token.json",
            "escape.json",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        let plan = profile_sync_plan(&profile, "/root/.hermes", &credentials, 0.0);
        let remotes: Vec<&str> = plan
            .files
            .iter()
            .map(|(_, remote)| remote.as_str())
            .collect();
        assert!(
            remotes.contains(&"/root/.hermes/google_token.json"),
            "{remotes:?}"
        );
        for refused in [
            "/root/.hermes/.env",
            "/root/.hermes/auth.json",
            "/root/.hermes/auth.json.corrupt",
            "/root/.hermes/.anthropic_oauth.json",
            "/root/.hermes/webhook_subscriptions.json",
            "/root/.hermes/mcp-tokens/srv.json",
            "/root/.hermes/cache/bws_cache.json",
            "/root/.hermes/google_oauth_pending.json",
            "/root/.hermes/escape.json",
        ] {
            assert!(!remotes.contains(&refused), "{refused} in {remotes:?}");
        }
        // Nested service-named file is not under the root carve-out.
        assert!(
            remotes.contains(&"/root/.hermes/skills/demo/google_token.json"),
            "{remotes:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn skill_tree_skips_symlinks_and_escape_symlink_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir_all(profile.join("skills/demo")).unwrap();
        fs::write(profile.join("skills/demo/SKILL.md"), "# skill").unwrap();
        let secret = dir.path().join("secret.txt");
        fs::write(&secret, "SECRET").unwrap();
        std::os::unix::fs::symlink(&secret, profile.join("skills/demo/link")).unwrap();
        std::os::unix::fs::symlink(&secret, profile.join("linked.json")).unwrap();
        let plan = profile_sync_plan(
            &profile,
            "/home/u/.hermes",
            &["linked.json".to_owned()],
            0.0,
        );
        let remotes: Vec<&str> = plan
            .files
            .iter()
            .map(|(_, remote)| remote.as_str())
            .collect();
        assert_eq!(remotes, vec!["/home/u/.hermes/skills/demo/SKILL.md"]);
        assert!(plan.upload_only.is_empty());
    }
}

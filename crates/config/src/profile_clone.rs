//! `--clone` / `--clone-all` copying, ported from `hermes_cli/profiles.py`.
//!
//! * root-only exclude sets and the default-profile gate: profiles.py:55-100, 135-156
//! * non-exportable entries: profiles.py:114-132
//! * symlink-preserving copy (`copytree(symlinks=True)`) and materialised root files:
//!   profiles.py:1155-1174
//! * `--clone` file set, skills, plugins: profiles.py:1141-1152, 1271-1337
//! * single-use OAuth grant stripping: `auth_oauth_grants.py:21-340`

use std::fs;
use std::io;
use std::path::Path;

use anyhow::{Context, Result};
use regex::Regex;
use serde_json::Value;
use tempfile::NamedTempFile;

/// `_PROFILE_DIRS`: directories every profile has.
pub const PROFILE_DIRS: [&str; 9] = [
    "memories",
    "sessions",
    "skills",
    "skins",
    "logs",
    "plans",
    "workspace",
    "cron",
    "home",
];

/// `_CLONE_CONFIG_FILES`.
pub const CLONE_CONFIG_FILES: [&str; 3] = ["config.yaml", ".env", "SOUL.md"];
/// `_CLONE_SUBDIR_FILES`.
pub const CLONE_SUBDIR_FILES: [&str; 2] = ["memories/MEMORY.md", "memories/USER.md"];

/// `_CLONE_ALL_STRIP`: runtime files removed after a `--clone-all` copy.
pub const CLONE_ALL_STRIP: [&str; 12] = [
    "gateway.pid",
    "gateway_state.json",
    "processes.json",
    "bot-desktop/launcher.pid",
    "bot-desktop/env",
    "bot-desktop/rfb.sock",
    "bot-desktop/lease.json",
    "bot-desktop/lease.lock",
    "bot-desktop/browser-profile/DevToolsActivePort",
    "bot-desktop/browser-profile/SingletonLock",
    "bot-desktop/browser-profile/SingletonCookie",
    "bot-desktop/browser-profile/SingletonSocket",
];

/// `_CLONE_ALL_HISTORY_EXCLUDE_ROOT` (any source). The Rust session store, `sessions.sqlite3`
/// and its sidecars, is the counterpart of upstream's `state.db*` and is excluded the same way.
const HISTORY_EXCLUDE_ROOT: [&str; 15] = [
    "state.db",
    "state.db-wal",
    "state.db-shm",
    "sessions.sqlite3",
    "sessions.sqlite3-wal",
    "sessions.sqlite3-shm",
    "sessions.sqlite3-journal",
    "sessions",
    "backups",
    "state-snapshots",
    "checkpoints",
    "cron",
    "webapp",
    "backend_migration",
    "backend_migration.json",
];

/// `_CLONE_ALL_DEFAULT_EXCLUDE_ROOT` (only when the source is the default profile):
/// the base set, `LOCAL_RUNTIME_ROOT_DIRS` and `HOST_MANAGED_ROOT_DIRS`.
const DEFAULT_EXCLUDE_ROOT: [&str; 11] = [
    "hermes-agent",
    ".worktrees",
    "profiles",
    "bin",
    "node_modules",
    ".hermes-runtime",
    "node",
    "models",
    "runtimes",
    "portal-recovery",
    "lost+found",
];

/// Root files a clone edits after copying; a symlinked one is materialised, never edited through.
const MATERIALIZE: [&str; 4] = [".env", "config.yaml", "auth.json", "SOUL.md"];
/// Root files that hold credentials: created owner-only from the first byte.
const PRIVATE: [&str; 2] = [".env", "auth.json"];

fn gateway_connection_store() -> Regex {
    Regex::new(r"^gateway-connections?(?:-tokens)?\.json(?:\..+)?$").expect("static pattern")
}

/// `_non_exportable_entries` for one entry: bytecode caches, `*.sock`/`*.tmp` names and anything
/// that is not a regular file, directory or symlink.
fn non_exportable(path: &Path, name: &str) -> bool {
    if name == "__pycache__"
        || [".sock", ".tmp", ".pyc", ".pyo"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
    {
        return true;
    }
    match fs::symlink_metadata(path) {
        // Vanished mid-walk: the copy would fail on it anyway.
        Err(_) => true,
        Ok(metadata) => {
            let kind = metadata.file_type();
            !(kind.is_file() || kind.is_dir() || kind.is_symlink())
        }
    }
}

/// Copy a file creating it owner-only (no window where it is wider).
pub(crate) fn copy_private(from: &Path, to: &Path) -> Result<()> {
    let mut source = fs::File::open(from).with_context(|| format!("read {}", from.display()))?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut target = options
        .open(to)
        .with_context(|| format!("create {}", to.display()))?;
    io::copy(&mut source, &mut target).with_context(|| format!("copy {}", from.display()))?;
    Ok(())
}

fn copy_one(from: &Path, to: &Path, private: bool) -> Result<()> {
    if private {
        copy_private(from, to)
    } else {
        fs::copy(from, to)
            .map(|_| ())
            .with_context(|| format!("copy {}", from.display()))
    }
}

/// Recursive copy that preserves symlinks (`copytree(symlinks=True)`), skips entries `ignore`
/// rejects and special files, and keeps permissions. `ignore(depth, dir, name)` runs on the
/// source side; `root_private` names the root files created owner-only.
fn copy_tree(
    source: &Path,
    destination: &Path,
    depth: usize,
    ignore: &dyn Fn(usize, &Path, &str) -> bool,
    materialize_root: bool,
) -> Result<()> {
    if depth > 0 {
        fs::create_dir(destination)
            .or_else(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists && destination.is_dir() {
                    Ok(())
                } else {
                    Err(error)
                }
            })
            .with_context(|| format!("create {}", destination.display()))?;
    }
    let mut entries: Vec<_> = fs::read_dir(source)
        .with_context(|| format!("read {}", source.display()))?
        .collect::<io::Result<_>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let from = entry.path();
        if non_exportable(&from, &name) || ignore(depth, source, &name) {
            continue;
        }
        let to = destination.join(&name);
        let kind = fs::symlink_metadata(&from)?.file_type();
        if kind.is_symlink() {
            if materialize_root && depth == 0 && MATERIALIZE.contains(&name.as_str()) {
                // Resolve in the source: a relative link names a path from there; a dangling
                // one is dropped.
                if let Ok(target) = fs::canonicalize(&from)
                    && target.is_file()
                {
                    copy_one(&target, &to, PRIVATE.contains(&name.as_str()))?;
                }
                continue;
            }
            #[cfg(unix)]
            {
                let target = fs::read_link(&from)?;
                std::os::unix::fs::symlink(target, &to)
                    .with_context(|| format!("link {}", to.display()))?;
            }
        } else if kind.is_dir() {
            copy_tree(&from, &to, depth + 1, ignore, materialize_root)?;
            if let Ok(metadata) = fs::metadata(&from) {
                let _ = fs::set_permissions(&to, metadata.permissions());
            }
        } else if kind.is_file() {
            let private = depth == 0 && materialize_root && PRIVATE.contains(&name.as_str());
            copy_one(&from, &to, private)?;
        }
    }
    Ok(())
}

/// `--clone-all`: the full copy minus infrastructure and history, then strip runtime files and
/// single-use OAuth grants. `source_is_default` gates the infrastructure excludes.
pub(crate) fn clone_all_into(
    source: &Path,
    staging: &Path,
    source_is_default: bool,
    root: &Path,
) -> Result<()> {
    let store = gateway_connection_store();
    let ignore = |depth: usize, dir: &Path, name: &str| {
        // Provider plugin snapshots (`<home>/runtime/provider-plugins`) at any source.
        if name == "provider-plugins" && dir == source.join("runtime") {
            return true;
        }
        if depth != 0 {
            return false;
        }
        HISTORY_EXCLUDE_ROOT.contains(&name)
            || (source_is_default && DEFAULT_EXCLUDE_ROOT.contains(&name))
            || store.is_match(&name.to_lowercase())
    };
    copy_tree(source, staging, 0, &ignore, true)?;
    for subdir in PROFILE_DIRS {
        make_dir(&staging.join(subdir))?;
    }
    for stale in CLONE_ALL_STRIP {
        match fs::remove_file(staging.join(stale)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("strip {stale}")),
        }
    }
    strip_single_use_grants(staging, root)?;
    Ok(())
}

pub(crate) fn make_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .with_context(|| format!("create {}", path.display()))
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path).with_context(|| format!("create {}", path.display()))
    }
}

/// `--clone`: config files (`.env` owner-only), skills, memory files and installed plugins.
pub(crate) fn clone_config_into(source: &Path, staging: &Path) -> Result<()> {
    for relative in CLONE_CONFIG_FILES {
        copy_file_if_present(source, staging, relative)?;
    }
    strip_multiplex_flag(&staging.join("config.yaml"))?;
    let skills = source.join("skills");
    if skills.is_dir() {
        copy_tree(&skills, &staging.join("skills"), 1, &|_, _, _| false, false)?;
    }
    for relative in CLONE_SUBDIR_FILES {
        copy_file_if_present(source, staging, relative)?;
    }
    crate::profile_memory_config::clone_for_profile(source, staging)?;
    let plugins = source.join("plugins");
    if plugins.is_dir() {
        let root = plugins.clone();
        copy_tree(
            &plugins,
            &staging.join("plugins"),
            1,
            // The installer's in-flight `.install-*` / `.update-*` staging dirs, directories only
            // (`.install-metadata.json` shares the prefix and must travel).
            &|_, dir, name| {
                dir == root
                    && (name.starts_with(".install-") || name.starts_with(".update-"))
                    && dir.join(name).is_dir()
            },
            false,
        )?;
    }
    Ok(())
}

fn copy_file_if_present(source: &Path, staging: &Path, relative: &str) -> Result<()> {
    let from = source.join(relative);
    // `Path.exists()` follows links: a symlinked file travels as its contents.
    if !from.is_file() {
        return Ok(());
    }
    let to = staging.join(relative);
    if let Some(parent) = to.parent() {
        make_dir(parent)?;
    }
    if to.exists() {
        fs::remove_file(&to)?;
    }
    copy_one(&from, &to, relative == ".env")
}

/// `_strip_multiplex_flag`: multiplexing belongs to the default profile; the clone keeps its
/// comments and loses the flag.
fn strip_multiplex_flag(config: &Path) -> Result<()> {
    let Ok(text) = fs::read_to_string(config) else {
        return Ok(());
    };
    let mut updated = text.clone();
    let mut changed = false;
    for key in ["multiplex_profiles", "gateway.multiplex_profiles"] {
        if let Ok(Some(next)) = crate::document::unset_text(&updated, key) {
            updated = next;
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }
    // An emptied `gateway:` section goes too, as upstream.
    if let Ok(parsed) = crate::document::parse_document(&updated)
        && parsed.get("gateway").is_some_and(|gateway| {
            gateway.is_null() || gateway.as_object().is_some_and(serde_json::Map::is_empty)
        })
        && let Ok(Some(next)) = crate::document::unset_text(&updated, "gateway")
    {
        updated = next;
    }
    write_atomic(config, updated.as_bytes(), false)
}

/// Replace `path` atomically; `private` creates it owner-only (`NamedTempFile` is 0600).
fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().context("file has no parent")?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    #[cfg(unix)]
    if !private {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o777)
            .unwrap_or(0o644);
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = private;
    tmp.persist(path)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

// --- single-use OAuth grants ------------------------------------------------------------

/// `SINGLE_USE_REFRESH_POOL_PROVIDERS`.
const SINGLE_USE_POOL_PROVIDERS: [&str; 4] = ["anthropic", "openai-codex", "xai-oauth", "nous"];
/// `_DEVICE_CODE_BLOCK_PROVIDERS`.
const DEVICE_CODE_BLOCK_PROVIDERS: [&str; 3] = ["openai-codex", "xai-oauth", "nous"];
/// `SINGLE_USE_OAUTH_SINGLETON_FILES`.
const SINGLETON_FILES: [&str; 1] = [".anthropic_oauth.json"];

fn non_empty(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
}

fn is_oauth_pool_payload(entry: &Value) -> bool {
    let Some(map) = entry.as_object() else {
        return false;
    };
    map.get("auth_type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("oauth"))
        || non_empty(map.get("refresh_token"))
        || map
            .get("access_token")
            .and_then(Value::as_str)
            .is_some_and(|token| token.starts_with("sk-ant-oat"))
}

fn is_forkable_pool_row(provider: &str, entry: &Value) -> bool {
    is_oauth_pool_payload(entry) && (provider != "nous" || non_empty(entry.get("refresh_token")))
}

fn block_has_refresh_token(block: &Value) -> bool {
    let tokens = block.get("tokens").filter(|tokens| tokens.is_object());
    non_empty(tokens.unwrap_or(block).get("refresh_token"))
}

/// Result of [`strip_single_use_grants`], for the caller's log.
#[derive(Debug, Default, PartialEq)]
pub struct StrippedGrants {
    pub pool: Vec<String>,
    pub providers: Vec<String>,
    pub files: Vec<String>,
}

/// `strip_cloned_single_use_oauth_grants`: a forked single-use refresh grant is one credential
/// with two owners. API-key rows are kept. `root` is the state root, whose own `auth.json` is
/// never touched.
pub fn strip_single_use_grants(profile: &Path, root: &Path) -> Result<StrippedGrants> {
    let mut stripped = StrippedGrants::default();
    for name in SINGLETON_FILES {
        let target = profile.join(name);
        if fs::symlink_metadata(&target).is_ok() && fs::remove_file(&target).is_ok() {
            stripped.files.push(name.to_owned());
        }
    }
    let auth = profile.join("auth.json");
    if !fs::metadata(&auth).is_ok_and(|metadata| metadata.is_file()) {
        return Ok(stripped);
    }
    // A profile auth.json that IS the shared root store is not a clone; stripping it would delete
    // every profile's grants. Any doubt refuses.
    match (
        fs::canonicalize(&auth),
        fs::canonicalize(root.join("auth.json")),
    ) {
        (Ok(profile_store), Ok(root_store)) if profile_store == root_store => return Ok(stripped),
        (Err(_), _) => return Ok(stripped),
        _ => {}
    }
    let Ok(text) = fs::read_to_string(&auth) else {
        return Ok(stripped);
    };
    let Ok(mut store) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return Ok(stripped);
    };
    if !store.is_object() {
        return Ok(stripped);
    }
    let mut changed = false;
    if let Some(pool) = store
        .get_mut("credential_pool")
        .and_then(Value::as_object_mut)
    {
        for provider in SINGLE_USE_POOL_PROVIDERS {
            let Some(entries) = pool.get_mut(provider).and_then(Value::as_array_mut) else {
                continue;
            };
            let before = entries.len();
            entries.retain(|entry| !is_forkable_pool_row(provider, entry));
            if entries.len() != before {
                changed = true;
                stripped.pool.push(provider.to_owned());
                if entries.is_empty() {
                    // No local rows: the pool falls back to the root slice.
                    pool.remove(provider);
                }
            }
        }
    }
    if let Some(providers) = store.get_mut("providers").and_then(Value::as_object_mut) {
        for provider in DEVICE_CODE_BLOCK_PROVIDERS {
            if providers.get(provider).is_some_and(block_has_refresh_token) {
                providers.remove(provider);
                stripped.providers.push(provider.to_owned());
                changed = true;
            }
        }
    }
    if changed {
        write_atomic(
            &auth,
            (serde_json::to_string_pretty(&store)? + "\n").as_bytes(),
            true,
        )?;
    }
    Ok(stripped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn strips_only_single_use_oauth_grants() {
        let root = tempdir().unwrap();
        let profile = tempdir().unwrap();
        let store = json!({
            "credential_pool": {
                "anthropic": [
                    {"auth_type": "oauth", "access_token": "x", "refresh_token": "r"},
                    {"auth_type": "api_key", "access_token": "sk-keep"}
                ],
                "nous": [
                    {"auth_type": "oauth", "agent_key": "only"},
                    {"auth_type": "oauth", "refresh_token": "r"}
                ],
                "openrouter": [{"auth_type": "oauth", "refresh_token": "kept: not single-use"}]
            },
            "providers": {
                "openai-codex": {"tokens": {"refresh_token": "r"}},
                "nous": {"agent_key": "only"},
                "other": {"refresh_token": "kept"}
            }
        });
        fs::write(profile.path().join("auth.json"), store.to_string()).unwrap();
        fs::write(profile.path().join(".anthropic_oauth.json"), "{}").unwrap();
        let stripped = strip_single_use_grants(profile.path(), root.path()).unwrap();
        assert_eq!(stripped.pool, vec!["anthropic", "nous"]);
        assert_eq!(stripped.providers, vec!["openai-codex"]);
        assert_eq!(stripped.files, vec![".anthropic_oauth.json"]);
        let after: Value =
            serde_json::from_str(&fs::read_to_string(profile.path().join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(
            after["credential_pool"]["anthropic"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            after["credential_pool"]["nous"].as_array().unwrap().len(),
            1
        );
        assert!(
            after["credential_pool"]["nous"][0]
                .get("refresh_token")
                .is_none()
        );
        assert!(after["credential_pool"].get("openrouter").is_some());
        assert!(after["providers"].get("openai-codex").is_none());
        assert!(
            after["providers"].get("nous").is_some() && after["providers"].get("other").is_some()
        );
        assert!(!profile.path().join(".anthropic_oauth.json").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(profile.path().join("auth.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn a_profile_store_that_is_the_root_store_is_left_alone() {
        let root = tempdir().unwrap();
        let text = json!({"credential_pool": {"anthropic": [{"refresh_token": "r"}]}}).to_string();
        fs::write(root.path().join("auth.json"), &text).unwrap();
        let stripped = strip_single_use_grants(root.path(), root.path()).unwrap();
        assert_eq!(stripped, StrippedGrants::default());
        assert_eq!(
            fs::read_to_string(root.path().join("auth.json")).unwrap(),
            text
        );
    }

    #[test]
    fn multiplex_flag_is_removed_with_comments_kept() {
        let dir = tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        fs::write(
            &config,
            "# mine\nmultiplex_profiles: true\ngateway:\n  multiplex_profiles: true\nmodel:\n  default: x\n",
        )
        .unwrap();
        strip_multiplex_flag(&config).unwrap();
        let text = fs::read_to_string(&config).unwrap();
        assert!(text.starts_with("# mine\n"), "{text}");
        assert!(
            !text.contains("multiplex") && !text.contains("gateway"),
            "{text}"
        );
        assert!(text.contains("default: x"), "{text}");
    }
}

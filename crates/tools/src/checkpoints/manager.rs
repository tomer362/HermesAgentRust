//! Git-backed filesystem checkpoint manager (`agent/checkpoints/manager.py`).
//!
//! A single shared bare git store lives under `<profile>/checkpoints/store`. Each project has
//! its own shadow ref (`refs/hermes/<hash16>`), metadata (`projects/<hash16>.json`), per-project
//! index (`indexes/<hash16>`) and agent-write ledger (`ledgers/<hash16>.json`). Per-turn
//! session/turn metadata is recorded as small metadata commits under
//! `refs/hermes-meta/<project-hash>/<session-hash>/<turn>` so project history stays compatible
//! with the existing `hermes checkpoints` maintenance commands.
//!
//! Snapshots never touch the user's project `.git`: git is redirected with `GIT_DIR`,
//! `GIT_WORK_TREE` and `GIT_INDEX_FILE`, and host git configuration is isolated. Large files
//! (`max_file_size_mb`) and the default ignored paths (dependencies, build output, caches,
//! media, secrets) are skipped. Restores default to a safe whole-tree mode that preserves
//! user hand-edits recorded in the agent-write ledger; `--all` overwrites them.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hermes_runtime::clock::{Clock, SystemClock};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::CheckpointSettings;
use super::git::{self, GitOutput};
use super::pruner::Pruner;

pub const STORE_DIRNAME: &str = "store";
pub const REFS_PREFIX: &str = "refs/hermes";
pub const META_REFS_PREFIX: &str = "refs/hermes-meta";
pub const PROJECTS_DIRNAME: &str = "projects";
pub const INDEXES_DIRNAME: &str = "indexes";
pub const LEDGERS_DIRNAME: &str = "ledgers";
pub const LEGACY_PREFIX: &str = "legacy-";
pub const TAKEN_AT_TRAILER: &str = "Hermes-Taken-At";
const PRUNE_MARKER_NAME: &str = ".last_prune";
const LEDGER_MAX_ENTRIES: usize = 2000;
const MAX_FILES: usize = 50_000;
const MIN_HASH_LEN: usize = 4;
const MAX_HASH_LEN: usize = 64;

/// Upstream `DEFAULT_EXCLUDES`: dependency/build output, caches, virtualenvs, VCS, compiled
/// binaries, large media, secrets, OS junk, logs and Hermes browser profiles.
pub const DEFAULT_EXCLUDES: &[&str] = &[
    "node_modules/",
    "dist/",
    "build/",
    "target/",
    "out/",
    ".next/",
    ".nuxt/",
    "__pycache__/",
    "*.pyc",
    "*.pyo",
    ".cache/",
    ".pytest_cache/",
    ".mypy_cache/",
    ".ruff_cache/",
    "coverage/",
    ".coverage",
    ".venv/",
    "venv/",
    "env/",
    ".git/",
    ".hg/",
    ".svn/",
    ".worktrees/",
    "*.so",
    "*.dylib",
    "*.dll",
    "*.o",
    "*.a",
    "*.jar",
    "*.class",
    "*.exe",
    "*.obj",
    "*.mp4",
    "*.mov",
    "*.mkv",
    "*.webm",
    "*.zip",
    "*.tar",
    "*.tar.gz",
    "*.tgz",
    "*.7z",
    "*.rar",
    "*.iso",
    ".env",
    ".env.*",
    ".env.local",
    ".env.*.local",
    ".DS_Store",
    "Thumbs.db",
    "*.log",
    "chrome_cdp_profile/",
    "agent-browser-chrome-*/",
];

/// One checkpoint row (`list_checkpoints` / `list_all_checkpoints`).
#[derive(Clone, Debug, Default, Serialize)]
pub struct CheckpointEntry {
    pub hash: String,
    pub short_hash: String,
    pub timestamp: String,
    pub reason: String,
    pub files_changed: u64,
    pub insertions: u64,
    pub deletions: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
}

/// Diff result (`diff` / `session_diff`).
#[derive(Clone, Debug, Default, Serialize)]
pub struct DiffResult {
    pub success: bool,
    pub stat: String,
    pub diff: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty: Option<bool>,
}

/// Restore result (`restore`).
#[derive(Clone, Debug, Default, Serialize)]
pub struct RestoreResult {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_user_edits: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_oversize: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_deletes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nested_repositories: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl RestoreResult {
    fn error(message: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(message.into()),
            ..Self::default()
        }
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

impl DiffResult {
    fn error(message: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(message.into()),
            ..Self::default()
        }
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Cross-process store lock, compatible with `checkpoints_cmd.rs` (`<parent>/.<base>.lock`).
pub(crate) struct StoreLock {
    _file: fs::File,
}

impl StoreLock {
    pub(crate) fn acquire(base: &Path) -> Result<Self, String> {
        let base = normalize_path(base);
        let name = base
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let path = base.with_file_name(format!(".{name}.lock"));
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&path)
            .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
        // A concurrent fork from another thread briefly duplicates this process's fds
        // (including the lock file) until exec closes the close-on-exec copy; retry a short
        // bounded window instead of treating that transient race as a busy store.
        let mut locked = false;
        for attempt in 0..20 {
            match file.try_lock() {
                Ok(()) => {
                    locked = true;
                    break;
                }
                Err(_) if attempt < 19 => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        if !locked {
            return Err(format!("checkpoint store is busy: {}", base.display()));
        }
        Ok(Self { _file: file })
    }
}

/// Source-compatible helper for tests and hosts: a canonical absolute path.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(stripped) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path
}

pub fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(path) {
        return strip_verbatim(resolved);
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    // Canonicalize the longest existing ancestor so a not-yet-created path under a symlinked
    // parent (`/var` → `/private/var` on macOS) matches canonical paths of live workdirs.
    let lexical = lexical_normalize(&absolute);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut current = lexical.clone();
    while fs::symlink_metadata(&current).is_err() {
        let Some(name) = current.file_name().map(|name| name.to_os_string()) else {
            break;
        };
        tail.push(name);
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent.to_path_buf();
    }
    if let Ok(mut resolved) = fs::canonicalize(&current) {
        for part in tail.iter().rev() {
            resolved.push(part);
        }
        return strip_verbatim(resolved);
    }
    strip_verbatim(lexical)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Deterministic per-project hash: `sha256(abs_path)[:16]`.
pub fn project_hash(working_dir: &Path) -> String {
    let abs = normalize_path(working_dir);
    let digest = Sha256::digest(abs.to_string_lossy().as_bytes());
    hex_prefix(&digest, 16)
}

pub(crate) fn hex_prefix(digest: &[u8], length: usize) -> String {
    digest
        .iter()
        .flat_map(|byte| format!("{byte:02x}").into_bytes())
        .take(length)
        .map(char::from)
        .collect()
}

pub(crate) fn ref_name(dir_hash: &str) -> String {
    format!("{REFS_PREFIX}/{dir_hash}")
}

pub(crate) fn metadata_ref_name(dir_hash: &str, session_id: &str, turn: u64) -> String {
    let session_hash = hex_prefix(&Sha256::digest(session_id.as_bytes()), 16);
    format!("{META_REFS_PREFIX}/{dir_hash}/{session_hash}/{turn}")
}

fn project_meta_path(store: &Path, dir_hash: &str) -> PathBuf {
    store
        .join(PROJECTS_DIRNAME)
        .join(format!("{dir_hash}.json"))
}

fn index_path(store: &Path, dir_hash: &str) -> PathBuf {
    store.join(INDEXES_DIRNAME).join(dir_hash)
}

fn ledger_path(store: &Path, dir_hash: &str) -> PathBuf {
    store.join(LEDGERS_DIRNAME).join(format!("{dir_hash}.json"))
}

fn store_path(base: &Path) -> PathBuf {
    base.join(STORE_DIRNAME)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .map(|home| normalize_path(&home))
}

fn too_broad(abs_dir: &Path) -> bool {
    if abs_dir == Path::new("/") {
        return true;
    }
    let Some(home) = home_dir() else {
        return false;
    };
    abs_dir == home || home.ancestors().any(|ancestor| ancestor == abs_dir)
}

fn git_timeout() -> Duration {
    let seconds = std::env::var("HERMES_CHECKPOINT_TIMEOUT")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(30);
    Duration::from_secs(seconds.clamp(10, 60))
}

/// `_store_pathspecs`: pathspecs naming the checkpoint base and its lock file inside the
/// snapshotted workdir, as POSIX relative paths. Empty when the base is outside the workdir.
fn store_pathspecs(base: &Path, working_dir: &Path) -> Vec<String> {
    let Ok(relative) = normalize_path(base)
        .strip_prefix(normalize_path(working_dir))
        .map(Path::to_path_buf)
    else {
        return Vec::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return Vec::new(),
        }
    }
    if parts.is_empty() {
        return Vec::new();
    }
    let relative = parts.join("/");
    let name = parts.last().cloned().unwrap_or_default();
    let lock = if parts.len() == 1 {
        format!(".{name}.lock")
    } else {
        let parent = parts[..parts.len() - 1].join("/");
        format!("{parent}/.{name}.lock")
    };
    vec![relative, lock]
}

fn exclude_store_args(base: &Path, working_dir: &Path) -> Vec<String> {
    let paths = store_pathspecs(base, working_dir);
    if paths.is_empty() {
        return Vec::new();
    }
    let mut args = vec!["--".to_owned()];
    args.extend(paths.into_iter().map(|path| format!(":(exclude){path}")));
    args
}

fn stage_all_args(base: &Path, working_dir: &Path) -> Vec<String> {
    let mut args = vec!["add".to_owned(), "-A".to_owned()];
    args.extend(exclude_store_args(base, working_dir));
    args
}

fn split_nul(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes)
        .split('\0')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

fn gitlinks(ls_tree_z: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(ls_tree_z)
        .split('\0')
        .filter_map(|record| {
            (record.starts_with("160000 commit ") && record.contains('\t'))
                .then(|| record.split_once('\t').map(|(_, path)| path.to_owned()))
                .flatten()
        })
        .filter(|path| !path.is_empty())
        .collect()
}

fn hash_file(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Some(hex_prefix(&hasher.finalize(), 64))
}

fn validate_commit_hash(commit_hash: &str) -> Option<String> {
    if commit_hash.is_empty() || commit_hash.trim().is_empty() {
        return Some("Empty commit hash".to_owned());
    }
    if commit_hash.starts_with('-') {
        return Some(format!(
            "Invalid commit hash (must not start with '-'): {commit_hash:?}"
        ));
    }
    let valid = (MIN_HASH_LEN..=MAX_HASH_LEN).contains(&commit_hash.len())
        && commit_hash.chars().all(|ch| ch.is_ascii_hexdigit());
    if !valid {
        return Some(format!(
            "Invalid commit hash (expected 4-64 hex characters): {commit_hash:?}"
        ));
    }
    None
}

fn validate_file_path(file_path: &str, working_dir: &Path) -> Result<(), String> {
    if file_path.trim().is_empty() {
        return Err("Empty file path".into());
    }
    if Path::new(file_path).is_absolute() {
        return Err(format!(
            "File path must be relative, got absolute path: {file_path:?}"
        ));
    }
    if let Err(error) = crate::workspace::reject_nt_namespace(file_path, "Restore") {
        return Err(error.to_string());
    }
    let mut relative = PathBuf::new();
    for component in Path::new(file_path).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => relative.push(part),
            _ => {
                return Err(format!(
                    "File path escapes the working directory via traversal: {file_path:?}"
                ));
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err("Empty file path".into());
    }
    let abs_workdir = normalize_path(working_dir);
    let candidate = abs_workdir.join(&relative);
    if let Ok(canonical) = fs::canonicalize(&candidate)
        && !strip_verbatim(canonical).starts_with(&abs_workdir)
    {
        return Err(format!(
            "File path escapes the working directory via traversal: {file_path:?}"
        ));
    }
    Ok(())
}

fn parse_projects(store: &Path) -> Vec<(String, Value)> {
    let Ok(entries) = fs::read_dir(store.join(PROJECTS_DIRNAME)) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
            continue;
        };
        if !meta.is_object() {
            continue;
        }
        let hash = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        rows.push((hash, meta));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

fn ledger_key_for_path(store: &Path, file_path: &Path) -> String {
    project_hash(&working_dir_for_path(store, file_path))
}

fn working_dir_for_path(store: &Path, file_path: &Path) -> PathBuf {
    let path = normalize_path(file_path);
    let candidate = if path.is_dir() {
        path.clone()
    } else {
        path.parent().map(Path::to_path_buf).unwrap_or(path.clone())
    };
    // An explicitly checkpointed root owns its ledger even when an ancestor carries a marker.
    let mut owners: Vec<PathBuf> = parse_projects(store)
        .into_iter()
        .filter_map(|(_, meta)| {
            meta.get("workdir")
                .and_then(Value::as_str)
                .filter(|workdir| !workdir.is_empty())
                .map(PathBuf::from)
        })
        .filter(|root| {
            normalize_path(root)
                .ancestors()
                .any(|ancestor| ancestor == candidate)
        })
        .collect();
    if let Some(nearest) = owners
        .drain(..)
        .max_by_key(|root| normalize_path(root).components().count())
    {
        return normalize_path(&nearest);
    }
    let markers = [
        ".git",
        "pyproject.toml",
        "package.json",
        "Cargo.toml",
        "go.mod",
        "Makefile",
        "pom.xml",
        ".hg",
        "Gemfile",
    ];
    let home = home_dir();
    let mut check = candidate.clone();
    loop {
        if home.as_ref().is_some_and(|home| {
            check == *home || home.ancestors().any(|ancestor| ancestor == check)
        }) {
            break;
        }
        if markers.iter().any(|marker| check.join(marker).exists()) {
            return check;
        }
        let Some(parent) = check.parent() else {
            break;
        };
        if parent == check {
            break;
        }
        check = parent.to_path_buf();
    }
    candidate
}

fn load_ledger(store: &Path, dir_hash: &str) -> Map<String, Value> {
    let Ok(text) = fs::read_to_string(ledger_path(store, dir_hash)) else {
        return Map::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return Map::new();
    };
    value.as_object().cloned().unwrap_or_default()
}

fn save_ledger(store: &Path, dir_hash: &str, mut ledger: Map<String, Value>) {
    if ledger.len() > LEDGER_MAX_ENTRIES {
        let mut rows: Vec<(String, Value)> = ledger.into_iter().collect();
        rows.sort_by(|a, b| {
            let ts = |value: &Value| value.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
            ts(&b.1)
                .partial_cmp(&ts(&a.1))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        rows.truncate(LEDGER_MAX_ENTRIES);
        ledger = rows.into_iter().collect();
    }
    let path = ledger_path(store, dir_hash);
    let Some(parent) = path.parent() else {
        return;
    };
    let _ = fs::create_dir_all(parent);
    let Ok(text) = serde_json::to_string(&Value::Object(ledger)) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, text).is_ok() {
        #[cfg(windows)]
        let _ = fs::remove_file(&path);
        let _ = fs::rename(&tmp, &path);
    }
}

fn volume_evidence(workdir: &Path) -> Map<String, Value> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut evidence = Map::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Some(metadata) = fs::metadata(workdir).ok().and_then(|_| {
            workdir
                .parent()
                .and_then(|parent| fs::metadata(parent).ok())
        }) {
            let dev = metadata.dev();
            let ino = metadata.ino();
            if dev != 0 && ino != 0 {
                evidence.insert("workdir_parent_dev".into(), json!(dev));
                evidence.insert("workdir_parent_ino".into(), json!(ino));
            }
        }
    }
    let _ = workdir;
    evidence
}

fn dir_file_count(root: &Path) -> usize {
    const DIRECTORY_PATTERNS: fn(&str) -> bool = |pattern| pattern.ends_with('/');
    fn matches_any(name: &str, patterns: &[&str]) -> bool {
        patterns
            .iter()
            .any(|pattern| crate::terminal::allowlist::fnmatch(pattern, name))
    }
    let directory_patterns: Vec<&str> = DEFAULT_EXCLUDES
        .iter()
        .copied()
        .filter(|pattern| DIRECTORY_PATTERNS(pattern))
        .map(|pattern| &pattern[..pattern.len() - 1])
        .collect();
    let file_patterns: Vec<&str> = DEFAULT_EXCLUDES
        .iter()
        .copied()
        .filter(|pattern| !DIRECTORY_PATTERNS(pattern))
        .collect();
    fn walk(
        directory: &Path,
        count: &mut usize,
        directory_patterns: &[&str],
        file_patterns: &[&str],
    ) -> bool {
        let Ok(entries) = fs::read_dir(directory) else {
            return false;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                let mut excluded = false;
                for pattern in directory_patterns.iter().chain(file_patterns.iter()) {
                    if crate::terminal::allowlist::fnmatch(pattern, &name) {
                        excluded = true;
                        break;
                    }
                }
                if excluded {
                    continue;
                }
                if walk(&entry.path(), count, directory_patterns, file_patterns) {
                    return true;
                }
            } else if metadata.file_type().is_symlink() {
                if !matches_any(&name, file_patterns) {
                    *count += 1;
                    if *count > MAX_FILES {
                        return true;
                    }
                }
            } else if !matches_any(&name, file_patterns) {
                *count += 1;
                if *count > MAX_FILES {
                    return true;
                }
            }
        }
        false
    }
    let root = normalize_path(root);
    if !root.is_dir() {
        return 0;
    }
    let mut count = 0usize;
    walk(&root, &mut count, &directory_patterns, &file_patterns);
    count
}

/// The filesystem checkpoint manager. Cheap to clone behind `Arc`; all state lives in the
/// shared store and per-manager turn/session bookkeeping.
pub struct CheckpointManager {
    base: PathBuf,
    settings: CheckpointSettings,
    clock: Arc<dyn Clock>,
    session_id: Mutex<Option<String>>,
    checkpointed_dirs: Mutex<HashSet<String>>,
    turn: AtomicU64,
    git_bin: String,
}

impl CheckpointManager {
    pub fn new(base: impl Into<PathBuf>, settings: CheckpointSettings) -> Self {
        Self {
            base: normalize_path(&base.into()),
            settings,
            clock: Arc::new(SystemClock),
            session_id: Mutex::new(None),
            checkpointed_dirs: Mutex::new(HashSet::new()),
            turn: AtomicU64::new(0),
            git_bin: std::env::var("HERMES_CHECKPOINT_GIT").unwrap_or_else(|_| "git".to_owned()),
        }
    }

    /// A manager rooted at `<profile>/checkpoints` with session identity recorded in metadata
    /// refs.
    pub fn from_profile(
        profile: &Path,
        settings: CheckpointSettings,
        session_id: Option<&str>,
    ) -> Self {
        let manager = Self::new(profile.join("checkpoints"), settings);
        if let Some(session_id) = session_id.filter(|id| !id.is_empty()) {
            manager.set_session_id(session_id);
        }
        manager
    }

    /// A manager for a profile's parsed `checkpoints:` config, when enabled.
    pub fn from_profile_config(
        profile: &Path,
        config_source: &str,
        session_id: Option<&str>,
    ) -> Option<Arc<Self>> {
        let settings = CheckpointSettings::from_source(config_source);
        settings
            .enabled
            .then(|| Arc::new(Self::from_profile(profile, settings, session_id)))
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_git(mut self, git_bin: impl Into<String>) -> Self {
        self.git_bin = git_bin.into();
        self
    }

    pub fn enabled(&self) -> bool {
        self.settings.enabled
    }

    pub fn settings(&self) -> &CheckpointSettings {
        &self.settings
    }

    pub fn base(&self) -> &Path {
        &self.base
    }

    pub fn store(&self) -> PathBuf {
        store_path(&self.base)
    }

    pub fn set_session_id(&self, session_id: &str) {
        *self
            .session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            (!session_id.is_empty()).then(|| session_id.to_owned());
    }

    pub fn session_id(&self) -> Option<String> {
        self.session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn current_turn(&self) -> u64 {
        self.turn.load(Ordering::SeqCst).max(1)
    }

    /// Reset the per-turn dedup set and advance the turn number.
    pub fn begin_turn(&self) -> u64 {
        if let Ok(mut dirs) = self.checkpointed_dirs.lock() {
            dirs.clear();
        }
        self.turn.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn new_turn(&self) {
        let _ = self.begin_turn();
    }

    fn run_git(
        &self,
        args: &[&str],
        working_dir: Option<&Path>,
        index_file: Option<&Path>,
        extra_env: &[(&str, &str)],
        timeout: Duration,
    ) -> GitOutput {
        git::run(
            &self.git_bin,
            args,
            &self.store(),
            working_dir,
            index_file,
            extra_env,
            timeout,
        )
    }

    fn run_git_input(
        &self,
        args: &[&str],
        working_dir: Option<&Path>,
        index_file: Option<&Path>,
        extra_env: &[(&str, &str)],
        input: &[u8],
    ) -> GitOutput {
        git::run_with_input(
            &self.git_bin,
            args,
            &self.store(),
            working_dir,
            index_file,
            extra_env,
            git_timeout(),
            Some(input),
        )
    }

    /// Public within the crate for undo hints and tests; runs one isolated git command against
    /// the store.
    pub(crate) fn git(
        &self,
        args: &[&str],
        working_dir: Option<&Path>,
        index_file: Option<&Path>,
        extra_env: &[(&str, &str)],
    ) -> GitOutput {
        self.run_git(args, working_dir, index_file, extra_env, git_timeout())
    }

    fn git_ok(
        &self,
        args: &[&str],
        working_dir: Option<&Path>,
        index_file: Option<&Path>,
    ) -> Option<String> {
        let output = self.run_git(args, working_dir, index_file, &[], git_timeout());
        output.success.then(|| output.text())
    }

    /// Initialize the shared store if needed, migrating pre-v2 shadow repos into
    /// `legacy-<timestamp>/` on first init.
    pub(crate) fn init_store(&self, working_dir: &Path) -> Result<(), String> {
        let store = self.store();
        if store.join("HEAD").is_file() {
            self.write_default_excludes();
            return Ok(());
        }
        fs::create_dir_all(&self.base)
            .map_err(|error| format!("Could not create checkpoint base: {error}"))?;
        self.migrate_legacy_store();
        for directory in [
            store.clone(),
            store.join(INDEXES_DIRNAME),
            store.join(PROJECTS_DIRNAME),
        ] {
            fs::create_dir_all(&directory)
                .map_err(|error| format!("Shadow store init failed: {error}"))?;
        }
        let store_arg = store.to_string_lossy().into_owned();
        let output = git::run(
            &self.git_bin,
            &["init", "--bare", &store_arg],
            &store,
            None,
            None,
            &[],
            git_timeout(),
        );
        if !output.success {
            return Err(format!("Shadow store init failed: {}", output.stderr));
        }
        let base = self.base.clone();
        for args in [
            ["config", "user.email", "hermes@local"],
            ["config", "user.name", "Hermes Checkpoint"],
            ["config", "commit.gpgsign", "false"],
            ["config", "tag.gpgSign", "false"],
            ["config", "gc.auto", "0"],
        ] {
            let _ = self.run_git(&args, Some(&base), None, &[], git_timeout());
        }
        self.write_default_excludes();
        let _ = working_dir;
        Ok(())
    }

    fn migrate_legacy_store(&self) {
        let Ok(entries) = fs::read_dir(&self.base) else {
            return;
        };
        let mut legacy_root: Option<PathBuf> = None;
        let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        children.sort();
        for child in children {
            let name = child
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name == STORE_DIRNAME || name == PRUNE_MARKER_NAME || name.starts_with(LEGACY_PREFIX)
            {
                continue;
            }
            if legacy_root.is_none() {
                let seconds = self.clock.now().floor() as i64;
                let stamp = chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0)
                    .map(|date| date.format("%Y%m%d-%H%M%S").to_string())
                    .unwrap_or_else(|| seconds.to_string());
                let root = self.base.join(format!("{LEGACY_PREFIX}{stamp}"));
                if fs::create_dir_all(&root).is_err() {
                    return;
                }
                legacy_root = Some(root);
            }
            if let Some(root) = &legacy_root {
                let destination = root.join(&name);
                if !destination.exists() {
                    let _ = fs::rename(&child, destination);
                }
            }
        }
    }

    fn write_default_excludes(&self) {
        let store = self.store();
        let exclude = store.join("info").join("exclude");
        let text = format!("{}\n", DEFAULT_EXCLUDES.join("\n"));
        if let Ok(existing) = fs::read_to_string(&exclude)
            && existing.trim_start_matches('\u{feff}') == text
        {
            return;
        }
        if let Some(parent) = exclude.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(exclude, text);
    }

    fn touch_project(&self, abs_dir: &Path) {
        let store = self.store();
        let dir_hash = project_hash(abs_dir);
        let path = project_meta_path(&store, &dir_hash);
        let now = self.clock.now();
        let mut meta = Map::new();
        meta.insert(
            "workdir".into(),
            json!(abs_dir.to_string_lossy().to_string()),
        );
        meta.insert("created_at".into(), json!(now));
        meta.insert("last_touch".into(), json!(now));
        if let Ok(text) = fs::read_to_string(&path)
            && let Ok(existing) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
            && let Some(existing) = existing.as_object()
        {
            if let Some(created_at) = existing.get("created_at") {
                meta.insert("created_at".into(), created_at.clone());
            }
            for key in ["workdir_parent_dev", "workdir_parent_ino"] {
                if let Some(value) = existing.get(key) {
                    meta.insert(key.to_owned(), value.clone());
                }
            }
        }
        for (key, value) in volume_evidence(abs_dir) {
            meta.insert(key, value);
        }
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&path, Value::Object(meta).to_string());
    }

    /// Resolve a file path to the working directory whose project owns its checkpoint ledger.
    pub fn get_working_dir_for_path(&self, file_path: &Path) -> PathBuf {
        working_dir_for_path(&self.store(), file_path)
    }

    pub fn get_working_dir_for_path_str(&self, file_path: &str) -> PathBuf {
        self.get_working_dir_for_path(Path::new(file_path))
    }

    pub(crate) fn exclude_store_args(&self, working_dir: &Path) -> Vec<String> {
        exclude_store_args(&self.base, working_dir)
    }

    pub fn record_agent_write(&self, file_path: &Path) {
        if !self.enabled() {
            return;
        }
        let Ok(_lock) = StoreLock::acquire(&self.base) else {
            return;
        };
        let path = normalize_path(file_path);
        let Some(digest) = hash_file(&path) else {
            return;
        };
        let store = self.store();
        let dir_hash = ledger_key_for_path(&store, &path);
        let mut ledger = load_ledger(&store, &dir_hash);
        ledger.insert(
            path.to_string_lossy().into_owned(),
            json!({"sha256": digest, "ts": self.clock.now()}),
        );
        save_ledger(&store, &dir_hash, ledger);
    }

    /// Take a checkpoint if enabled and not already done this turn.
    pub fn ensure_checkpoint(&self, working_dir: &str, reason: &str) -> bool {
        if !self.enabled() {
            return false;
        }
        let abs_dir = normalize_path(Path::new(working_dir));
        if too_broad(&abs_dir) {
            return false;
        }
        let key = abs_dir.to_string_lossy().into_owned();
        {
            let mut dirs = self
                .checkpointed_dirs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !dirs.insert(key) {
                return false;
            }
        }
        let Ok(_lock) = StoreLock::acquire(&self.base) else {
            return false;
        };
        self.take(&abs_dir, reason, true)
    }

    /// Take a checkpoint with explicit lock-free semantics (caller holds the store lock).
    fn take(&self, abs_dir: &Path, reason: &str, prune: bool) -> bool {
        if self.init_store(abs_dir).is_err() {
            return false;
        }
        self.touch_project(abs_dir);
        if dir_file_count(abs_dir) > MAX_FILES {
            return false;
        }
        let store = self.store();
        let dir_hash = project_hash(abs_dir);
        let index = index_path(&store, &dir_hash);
        let reference = ref_name(&dir_hash);
        if let Some(parent) = index.parent() {
            let _ = fs::create_dir_all(parent);
        }

        let mut has_ref = false;
        let mut ref_commit = String::new();
        if index.exists() {
            if let Some(tip) = self.git_ok(
                &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
                Some(abs_dir),
                None,
            ) {
                let _ = self.run_git(
                    &["read-tree", &tip],
                    Some(abs_dir),
                    Some(&index),
                    &[],
                    git_timeout(),
                );
                has_ref = true;
                ref_commit = tip;
            } else {
                let _ = fs::remove_file(&index);
            }
        }

        self.unstage_store(&store, abs_dir, &index);
        if !self.unstage_excluded(&store, abs_dir, &index) {
            return false;
        }
        if self
            .stage_with_oversize_preflight(&store, abs_dir, &index)
            .is_err()
        {
            return false;
        }
        if self.settings.max_file_size_mb > 0 && !self.drop_oversize_from_index(abs_dir, &index) {
            return false;
        }

        if !has_ref
            && let Some(tip) = self.git_ok(
                &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
                Some(abs_dir),
                None,
            )
        {
            has_ref = true;
            ref_commit = tip;
        }
        if has_ref {
            let diff = self.run_git(
                &["diff-index", "--cached", "--quiet", &ref_commit],
                Some(abs_dir),
                Some(&index),
                &[],
                git_timeout(),
            );
            if diff.success {
                return false;
            }
        } else {
            let ls = self.run_git(
                &["ls-files", "--cached"],
                Some(abs_dir),
                Some(&index),
                &[],
                git_timeout(),
            );
            if ls.success && ls.text().is_empty() {
                return false;
            }
        }

        let Some(tree_sha) = self.git_ok(&["write-tree"], Some(abs_dir), Some(&index)) else {
            return false;
        };
        if tree_sha.is_empty() {
            return false;
        }

        let tree_out = self.run_git(
            &["ls-tree", "-r", "-z", &tree_sha],
            Some(abs_dir),
            None,
            &[],
            git_timeout(),
        );
        let nested_repos = if tree_out.success {
            gitlinks(tree_out.stdout_bytes())
        } else {
            Vec::new()
        };
        let mut reason = reason.to_owned();
        if !nested_repos.is_empty() {
            let shown = nested_repos
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let more = if nested_repos.len() > 3 {
                format!(" (+{})", nested_repos.len() - 3)
            } else {
                String::new()
            };
            let flattened = reason
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            reason = format!("{flattened} [nested git repos not captured: {shown}{more}]");
        }

        let now = self.clock.now();
        let message = format!("{reason}\n\n{TAKEN_AT_TRAILER}: {now:.6}");
        let date_env = format!("{} +0000", now.floor() as i64);
        let extra_env = [
            ("GIT_AUTHOR_DATE", date_env.as_str()),
            ("GIT_COMMITTER_DATE", date_env.as_str()),
        ];
        let mut commit_args: Vec<String> = vec![
            "commit-tree".into(),
            tree_sha.clone(),
            "--no-gpg-sign".into(),
            "-m".into(),
            message,
        ];
        if has_ref {
            commit_args.extend(["-p".into(), ref_commit.clone()]);
        }
        let args_refs: Vec<&str> = commit_args.iter().map(String::as_str).collect();
        let committed = self.run_git(
            &args_refs,
            Some(abs_dir),
            Some(&index),
            &extra_env,
            git_timeout(),
        );
        if !committed.success {
            return false;
        }
        let new_sha = committed.text();
        if new_sha.is_empty() {
            return false;
        }
        let mut update_args: Vec<String> =
            vec!["update-ref".into(), reference.clone(), new_sha.clone()];
        if has_ref {
            update_args.push(ref_commit);
        }
        let update_refs: Vec<&str> = update_args.iter().map(String::as_str).collect();
        let updated = self.run_git(&update_refs, Some(abs_dir), None, &[], git_timeout());
        if !updated.success {
            return false;
        }
        self.write_metadata_ref(
            &store,
            abs_dir,
            &dir_hash,
            &new_sha,
            &reason,
            now,
            &nested_repos,
            &extra_env,
        );
        if prune {
            self.prune(&store, abs_dir, &reference);
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn write_metadata_ref(
        &self,
        _store: &Path,
        abs_dir: &Path,
        dir_hash: &str,
        checkpoint: &str,
        reason: &str,
        taken_at: f64,
        nested_repos: &[String],
        extra_env: &[(&str, &str)],
    ) {
        let Some(session_id) = self.session_id() else {
            return;
        };
        let turn = self.current_turn();
        let meta_ref = metadata_ref_name(dir_hash, &session_id, turn);
        let metadata = json!({
            "session_id": session_id,
            "turn": turn,
            "checkpoint": checkpoint,
            "project_hash": dir_hash,
            "workdir": abs_dir.to_string_lossy(),
            "reason": reason,
            "taken_at": taken_at,
            "nested_repos": nested_repos,
        });
        let bytes = metadata.to_string();
        let blob_out = self.run_git_input(
            &["hash-object", "-w", "--stdin"],
            Some(abs_dir),
            None,
            &[],
            bytes.as_bytes(),
        );
        let blob = blob_out.text();
        if !blob_out.success || blob.is_empty() {
            return;
        }
        let tree_input = format!("100644 blob {blob}\tmetadata.json\n");
        let tree_out =
            self.run_git_input(&["mktree"], Some(abs_dir), None, &[], tree_input.as_bytes());
        let tree = tree_out.text();
        if !tree_out.success || tree.is_empty() {
            return;
        }
        let parent = self.git_ok(
            &["rev-parse", "--verify", &format!("{meta_ref}^{{commit}}")],
            Some(abs_dir),
            None,
        );
        let mut commit_args: Vec<String> = vec![
            "commit-tree".into(),
            tree,
            "--no-gpg-sign".into(),
            "-m".into(),
            format!("checkpoint metadata: session {session_id} turn {turn}"),
        ];
        if let Some(parent) = &parent {
            commit_args.extend(["-p".into(), parent.clone()]);
        }
        let args_refs: Vec<&str> = commit_args.iter().map(String::as_str).collect();
        let committed = self.run_git(&args_refs, Some(abs_dir), None, extra_env, git_timeout());
        let commit = committed.text();
        if !committed.success || commit.is_empty() {
            return;
        }
        let mut update_args: Vec<String> = vec!["update-ref".into(), meta_ref, commit];
        if let Some(parent) = parent {
            update_args.push(parent);
        }
        let update_refs: Vec<&str> = update_args.iter().map(String::as_str).collect();
        let _ = self.run_git(&update_refs, Some(abs_dir), None, &[], git_timeout());
    }

    fn unstage_store(&self, store: &Path, abs_dir: &Path, index: &Path) {
        let paths = store_pathspecs(store.parent().unwrap_or(store), abs_dir);
        if paths.is_empty() {
            return;
        }
        let mut args: Vec<String> = vec![
            "rm".into(),
            "--cached".into(),
            "-r".into(),
            "-f".into(),
            "-q".into(),
            "--ignore-unmatch".into(),
            "--".into(),
        ];
        args.extend(paths);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let _ = self.run_git(&refs, Some(abs_dir), Some(index), &[], git_timeout());
    }

    fn unstage_excluded(&self, store: &Path, abs_dir: &Path, index: &Path) -> bool {
        let exclude_from = format!(
            "--exclude-from={}",
            store.join("info").join("exclude").display()
        );
        let output = self.run_git(
            &["ls-files", "--cached", "--ignored", "-z", &exclude_from],
            Some(abs_dir),
            Some(index),
            &[],
            git_timeout(),
        );
        if !output.success {
            return false;
        }
        let paths = split_nul(output.stdout_bytes());
        for chunk in paths.chunks(200) {
            let mut args: Vec<String> = vec![
                "rm".into(),
                "--cached".into(),
                "-f".into(),
                "-q".into(),
                "--ignore-unmatch".into(),
                "--".into(),
            ];
            args.extend(chunk.iter().cloned());
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let removed = self.run_git(
                &refs,
                Some(abs_dir),
                Some(index),
                &[("GIT_LITERAL_PATHSPECS", "1")],
                git_timeout(),
            );
            if !removed.success {
                return false;
            }
        }
        true
    }

    fn exceeds_size_cap(&self, path: &Path) -> bool {
        if self.settings.max_file_size_mb == 0 {
            return false;
        }
        let cap = self.settings.max_file_size_mb as u64 * 1024 * 1024;
        fs::metadata(path).is_ok_and(|metadata| metadata.len() > cap)
    }

    fn stage_with_oversize_preflight(
        &self,
        store: &Path,
        abs_dir: &Path,
        index: &Path,
    ) -> Result<(), String> {
        let add_args: Vec<String>;
        let mut pathspec_file: Option<tempfile::NamedTempFile> = None;
        if self.settings.max_file_size_mb > 0 {
            let listing = self.run_git(
                &[
                    "ls-files",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                    "-z",
                ],
                Some(abs_dir),
                Some(index),
                &[],
                git_timeout(),
            );
            if !listing.success {
                return Err("oversize preflight failed".into());
            }
            let oversize: Vec<String> = split_nul(listing.stdout_bytes())
                .into_iter()
                .filter(|rel| self.exceeds_size_cap(&abs_dir.join(rel)))
                .collect();
            if !oversize.is_empty() {
                let mut specs = oversize;
                specs.extend(store_pathspecs(store.parent().unwrap_or(store), abs_dir));
                let mut bytes = Vec::new();
                for spec in specs {
                    bytes.extend_from_slice(format!(":(exclude,top,literal){spec}").as_bytes());
                    bytes.push(0);
                }
                let mut file = tempfile::Builder::new()
                    .prefix("hermes-checkpoint-")
                    .suffix(".pathspec")
                    .tempfile()
                    .map_err(|error| error.to_string())?;
                file.write_all(&bytes).map_err(|error| error.to_string())?;
                file.flush().map_err(|error| error.to_string())?;
                let path = file.path().to_string_lossy().into_owned();
                add_args = vec![
                    "add".into(),
                    "-A".into(),
                    format!("--pathspec-from-file={path}"),
                    "--pathspec-file-nul".into(),
                ];
                pathspec_file = Some(file);
            } else {
                add_args = stage_all_args(store.parent().unwrap_or(store), abs_dir);
            }
        } else {
            add_args = stage_all_args(store.parent().unwrap_or(store), abs_dir);
        }
        let refs: Vec<&str> = add_args.iter().map(String::as_str).collect();
        let output = self.run_git(
            &refs,
            Some(abs_dir),
            Some(index),
            &[],
            git_timeout().saturating_mul(2),
        );
        drop(pathspec_file);
        if output.success {
            Ok(())
        } else {
            Err(output.stderr)
        }
    }

    fn drop_oversize_from_index(&self, abs_dir: &Path, index: &Path) -> bool {
        if self.settings.max_file_size_mb == 0 {
            return true;
        }
        let Some(listing) =
            self.git_ok(&["ls-files", "--cached", "-z"], Some(abs_dir), Some(index))
        else {
            return false;
        };
        let paths = split_nul(listing.as_bytes());
        let oversize: Vec<String> = paths
            .into_iter()
            .filter(|rel| self.exceeds_size_cap(&abs_dir.join(rel)))
            .collect();
        if oversize.is_empty() {
            return true;
        }
        for chunk in oversize.chunks(200) {
            let mut args: Vec<String> =
                vec!["update-index".into(), "--force-remove".into(), "--".into()];
            args.extend(chunk.iter().cloned());
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let output = self.run_git(
                &refs,
                Some(abs_dir),
                Some(index),
                &[("GIT_LITERAL_PATHSPECS", "1")],
                git_timeout(),
            );
            if !output.success {
                return false;
            }
        }
        true
    }

    fn prune(&self, store: &Path, abs_dir: &Path, reference: &str) {
        let pruner = Pruner::new(&self.git_bin, store, self.base.as_path(), git_timeout());
        let _ = pruner.trim(reference, self.settings.max_snapshots.max(1));
        let cap = self.settings.max_total_size_mb as i64 * 1024 * 1024;
        if matches!(pruner.drop_one_round(cap), Ok(true)) {
            eprintln!(
                "warning: checkpoint store exceeded checkpoints.max_total_size_mb ({} MB): dropped the oldest snapshot of every project; the next prune reclaims the space",
                self.settings.max_total_size_mb
            );
        }
        let _ = abs_dir;
    }

    /// List checkpoints for a directory, newest first.
    pub fn list_checkpoints(&self, working_dir: &str) -> Vec<CheckpointEntry> {
        let store = self.store();
        if !store.join("HEAD").exists() {
            return Vec::new();
        }
        let abs_dir = normalize_path(Path::new(working_dir));
        let reference = ref_name(&project_hash(&abs_dir));
        let count = self.settings.max_snapshots.max(1).to_string();
        let output = self.run_git(
            &["log", &reference, "--format=%H|%h|%aI|%s", "-n", &count],
            Some(&abs_dir),
            None,
            &[],
            git_timeout(),
        );
        if !output.success {
            return Vec::new();
        }
        let mut results = Vec::new();
        for line in output.text().lines() {
            let mut parts = line.splitn(4, '|');
            let (Some(hash), Some(short), Some(timestamp), Some(reason)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let mut entry = CheckpointEntry {
                hash: hash.to_owned(),
                short_hash: short.to_owned(),
                timestamp: timestamp.to_owned(),
                reason: reason.to_owned(),
                ..CheckpointEntry::default()
            };
            let stat = self.run_git(
                &["diff", "--shortstat", &format!("{hash}~1"), hash],
                Some(&abs_dir),
                None,
                &[],
                git_timeout(),
            );
            if stat.success && !stat.text().is_empty() {
                parse_shortstat(&stat.text(), &mut entry);
            }
            results.push(entry);
        }
        results
    }

    /// List checkpoints across every registered project, newest first, labeled with `workdir`.
    pub fn list_all_checkpoints(&self) -> Vec<CheckpointEntry> {
        let store = self.store();
        if !store.join("HEAD").exists() {
            return Vec::new();
        }
        let mut results = Vec::new();
        for (_, meta) in parse_projects(&store) {
            let Some(workdir) = meta.get("workdir").and_then(Value::as_str) else {
                continue;
            };
            if workdir.is_empty() {
                continue;
            }
            for mut entry in self.list_checkpoints(workdir) {
                entry.workdir = Some(workdir.to_owned());
                results.push(entry);
            }
        }
        results.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        results
    }

    pub(crate) fn stage_current_for_diff(&self, abs_dir: &Path, index: &Path) {
        if let Some(parent) = index.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let store = self.store();
        let args = stage_all_args(store.parent().unwrap_or(&store), abs_dir);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let _ = self.run_git(
            &refs,
            Some(abs_dir),
            Some(index),
            &[],
            git_timeout().saturating_mul(2),
        );
    }

    fn reset_index_to_ref(&self, abs_dir: &Path, index: &Path, dir_hash: &str) {
        let reference = ref_name(dir_hash);
        let _ = self.run_git(
            &["read-tree", &reference],
            Some(abs_dir),
            Some(index),
            &[],
            git_timeout(),
        );
    }

    /// Show the diff between a checkpoint and the current working tree.
    pub fn diff(&self, working_dir: &str, commit_hash: &str) -> DiffResult {
        let Ok(_lock) = StoreLock::acquire(&self.base) else {
            return DiffResult::error(format!("checkpoint store is busy: {}", self.base.display()));
        };
        self.diff_locked(working_dir, commit_hash)
    }

    fn diff_locked(&self, working_dir: &str, commit_hash: &str) -> DiffResult {
        if let Some(error) = validate_commit_hash(commit_hash) {
            return DiffResult::error(error);
        }
        let abs_dir = normalize_path(Path::new(working_dir));
        let store = self.store();
        if !store.join("HEAD").exists() {
            return DiffResult::error("No checkpoints exist for this directory");
        }
        let exists = self.run_git(
            &["cat-file", "-t", commit_hash],
            Some(&abs_dir),
            None,
            &[],
            git_timeout(),
        );
        if !exists.success {
            return DiffResult::error(format!("Checkpoint '{commit_hash}' not found"));
        }
        let dir_hash = project_hash(&abs_dir);
        let index = index_path(&store, &dir_hash);
        self.stage_current_for_diff(&abs_dir, &index);
        let excludes = exclude_store_args(store.parent().unwrap_or(&store), &abs_dir);
        let mut stat_args: Vec<String> = vec![
            "diff".into(),
            "--stat".into(),
            commit_hash.into(),
            "--cached".into(),
        ];
        stat_args.extend(excludes.iter().cloned());
        let stat_refs: Vec<&str> = stat_args.iter().map(String::as_str).collect();
        let stat = self.run_git(&stat_refs, Some(&abs_dir), Some(&index), &[], git_timeout());
        let mut diff_args: Vec<String> = vec![
            "diff".into(),
            commit_hash.into(),
            "--cached".into(),
            "--no-color".into(),
        ];
        diff_args.extend(excludes.iter().cloned());
        let diff_refs: Vec<&str> = diff_args.iter().map(String::as_str).collect();
        let diff = self.run_git(&diff_refs, Some(&abs_dir), Some(&index), &[], git_timeout());
        self.reset_index_to_ref(&abs_dir, &index, &dir_hash);
        if !stat.success && !diff.success {
            return DiffResult::error("Could not generate diff");
        }
        DiffResult {
            success: true,
            stat: if stat.success {
                stat.text()
            } else {
                String::new()
            },
            diff: if diff.success {
                diff.text()
            } else {
                String::new()
            },
            ..DiffResult::default()
        }
    }

    /// Cumulative diff of everything changed since the earliest retained checkpoint.
    pub fn session_diff(&self, working_dir: &str) -> DiffResult {
        let checkpoints = self.list_checkpoints(working_dir);
        let Some(baseline) = checkpoints.last().map(|entry| entry.hash.clone()) else {
            return DiffResult {
                success: true,
                empty: Some(true),
                ..DiffResult::default()
            };
        };
        let Ok(_lock) = StoreLock::acquire(&self.base) else {
            return DiffResult::error(format!("checkpoint store is busy: {}", self.base.display()));
        };
        let mut result = self.diff_locked(working_dir, &baseline);
        if result.success {
            result.baseline = Some(baseline);
            if result.stat.is_empty() && result.diff.is_empty() {
                result.empty = Some(true);
            }
        }
        result
    }

    fn safe_restore_plan(
        &self,
        abs_dir: &Path,
        commit_hash: &str,
    ) -> Result<(Vec<String>, Vec<String>, bool), String> {
        if let Some(error) = validate_commit_hash(commit_hash) {
            return Err(error);
        }
        let store = self.store();
        if !store.join("HEAD").exists() {
            return Err("No checkpoints exist for this directory".into());
        }
        let dir_hash = project_hash(abs_dir);
        let index = index_path(&store, &dir_hash);
        self.stage_current_for_diff(abs_dir, &index);
        let excludes = exclude_store_args(store.parent().unwrap_or(&store), abs_dir);
        let mut args: Vec<String> = vec![
            "diff".into(),
            "--name-only".into(),
            "-z".into(),
            commit_hash.into(),
            "--cached".into(),
        ];
        args.extend(excludes);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let diff = self.run_git(&refs, Some(abs_dir), Some(&index), &[], git_timeout());
        self.reset_index_to_ref(abs_dir, &index, &dir_hash);
        if !diff.success {
            return Err(format!("Could not compute changed files: {}", diff.stderr));
        }
        let ledger_hash = project_hash(&working_dir_for_path(&store, abs_dir));
        let ledger = load_ledger(&store, &ledger_hash);
        if ledger.is_empty() {
            return Ok((Vec::new(), Vec::new(), true));
        }
        let mut restore = Vec::new();
        let mut skipped = Vec::new();
        for rel in split_nul(diff.stdout_bytes()) {
            let abs_path = abs_dir.join(&rel);
            let recorded = ledger
                .get(abs_path.to_string_lossy().as_ref())
                .and_then(Value::as_object)
                .and_then(|entry| entry.get("sha256"))
                .and_then(Value::as_str);
            let Some(recorded) = recorded else {
                skipped.push(rel);
                continue;
            };
            match hash_file(&abs_path) {
                None => restore.push(rel),
                Some(current) if current == recorded => restore.push(rel),
                Some(_) => skipped.push(rel),
            }
        }
        Ok((restore, skipped, false))
    }

    /// Restore the working tree (or a single file) to a checkpoint. Whole-tree restores keep
    /// user hand-edits unless `safe` is false (`--all`).
    pub fn restore(
        &self,
        working_dir: &str,
        commit_hash: &str,
        file_path: Option<&str>,
        safe: bool,
    ) -> RestoreResult {
        let Ok(_lock) = StoreLock::acquire(&self.base) else {
            return RestoreResult::error(format!(
                "checkpoint store is busy: {}",
                self.base.display()
            ));
        };
        self.restore_locked(working_dir, commit_hash, file_path, safe)
    }

    fn restore_locked(
        &self,
        working_dir: &str,
        commit_hash: &str,
        file_path: Option<&str>,
        safe: bool,
    ) -> RestoreResult {
        if let Some(error) = validate_commit_hash(commit_hash) {
            return RestoreResult::error(error);
        }
        let abs_dir = normalize_path(Path::new(working_dir));
        let abs_string = abs_dir.to_string_lossy().into_owned();
        if let Some(path) = file_path
            && let Err(error) = validate_file_path(path, &abs_dir)
        {
            return RestoreResult::error(error);
        }
        let store = self.store();
        if !store.join("HEAD").exists() {
            return RestoreResult::error("No checkpoints exist for this directory");
        }
        let object_type = self.run_git(
            &["cat-file", "-t", commit_hash],
            Some(&abs_dir),
            None,
            &[],
            git_timeout(),
        );
        if !object_type.success {
            return RestoreResult::error(format!("Checkpoint '{commit_hash}' not found"));
        }
        let tree = self.run_git(
            &["ls-tree", "-r", "-z", commit_hash],
            Some(&abs_dir),
            None,
            &[],
            git_timeout(),
        );
        if !tree.success {
            return RestoreResult::error(format!("Could not inspect checkpoint: {}", tree.stderr));
        }
        let nested_repos = gitlinks(tree.stdout_bytes());
        if !nested_repos.is_empty() {
            let blocked: Vec<String> = if let Some(requested) = file_path {
                let requested_parts = Path::new(requested)
                    .components()
                    .filter_map(|component| match component {
                        Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                nested_repos
                    .iter()
                    .filter(|repo| {
                        let repo_parts: Vec<String> = Path::new(repo)
                            .components()
                            .filter_map(|component| match component {
                                Component::Normal(part) => {
                                    Some(part.to_string_lossy().into_owned())
                                }
                                _ => None,
                            })
                            .collect();
                        let prefix = requested_parts.len().min(repo_parts.len());
                        requested_parts[..prefix] == repo_parts[..prefix]
                    })
                    .cloned()
                    .collect()
            } else {
                nested_repos.clone()
            };
            if !blocked.is_empty() {
                return RestoreResult {
                    success: false,
                    error: Some(format!(
                        "Checkpoint contains nested git repositories that were not captured ({}); rollback was not performed",
                        blocked.join(", ")
                    )),
                    nested_repositories: Some(blocked),
                    ..RestoreResult::default()
                };
            }
        }

        let mut restore_paths: Option<Vec<String>> = None;
        let mut skipped_user_edits: Vec<String> = Vec::new();
        if safe && file_path.is_none() {
            let (restore, skipped, ledger_empty) =
                match self.safe_restore_plan(&abs_dir, commit_hash) {
                    Ok(plan) => plan,
                    Err(error) => return RestoreResult::error(error),
                };
            if !ledger_empty {
                skipped_user_edits = skipped;
                if restore.is_empty() {
                    return RestoreResult {
                        success: true,
                        restored_to: Some(commit_hash.chars().take(8).collect()),
                        reason: Some(
                            "nothing to restore (all changed files were user-edited)".into(),
                        ),
                        directory: Some(abs_string),
                        restored_files: Some(Vec::new()),
                        skipped_user_edits: Some(skipped_user_edits),
                        skipped_oversize: Some(Vec::new()),
                        ..RestoreResult::default()
                    };
                }
                restore_paths = Some(restore);
            }
        }

        // Take a pre-rollback snapshot so you can undo the undo.
        let short: String = commit_hash.chars().take(8).collect();
        let _ = self.take(
            &abs_dir,
            &format!("pre-rollback snapshot (restoring to {short})"),
            false,
        );

        let dir_hash = project_hash(&abs_dir);
        let index = index_path(&store, &dir_hash);
        let mut skipped_oversize: Vec<String> = Vec::new();
        let mut failed_deletes: Vec<String> = Vec::new();
        if let Some(paths) = &restore_paths {
            let mut checkout_targets: Vec<String> = Vec::new();
            let mut delete_targets: Vec<String> = Vec::new();
            for rel in paths {
                let spec = format!("{commit_hash}:{rel}");
                let present = self.run_git(
                    &["cat-file", "-e", &spec],
                    Some(&abs_dir),
                    None,
                    &[],
                    git_timeout(),
                );
                if present.success {
                    checkout_targets.push(rel.clone());
                } else if self.exceeds_size_cap(&abs_dir.join(rel)) {
                    skipped_oversize.push(rel.clone());
                } else {
                    delete_targets.push(rel.clone());
                }
            }
            for rel in &delete_targets {
                let target = abs_dir.join(rel);
                let is_file = fs::symlink_metadata(&target)
                    .is_ok_and(|metadata| metadata.is_file() || metadata.file_type().is_symlink());
                if is_file && fs::remove_file(&target).is_err() {
                    failed_deletes.push(rel.clone());
                }
            }
            if !checkout_targets.is_empty() {
                let mut args: Vec<&str> = vec!["checkout", commit_hash, "--"];
                args.extend(checkout_targets.iter().map(String::as_str));
                let output = self.run_git(
                    &args,
                    Some(&abs_dir),
                    Some(&index),
                    &[("GIT_LITERAL_PATHSPECS", "1")],
                    git_timeout().saturating_mul(2),
                );
                if !output.success {
                    return RestoreResult::error(format!("Restore failed: {}", output.stderr));
                }
            }
        } else if let Some(file) = file_path {
            let spec = format!("{commit_hash}:{file}");
            let present = self.run_git(
                &["cat-file", "-e", &spec],
                Some(&abs_dir),
                None,
                &[],
                git_timeout(),
            );
            if !present.success {
                return RestoreResult::error(format!(
                    "Restore selection matched no files in checkpoint: {file}"
                ));
            }
            let output = self.run_git(
                &["checkout", commit_hash, "--", file],
                Some(&abs_dir),
                Some(&index),
                &[("GIT_LITERAL_PATHSPECS", "1")],
                git_timeout().saturating_mul(2),
            );
            if !output.success {
                return RestoreResult::error(format!("Restore failed: {}", output.stderr));
            }
        } else {
            let store_specs = store_pathspecs(store.parent().unwrap_or(&store), &abs_dir);
            let excludes: Vec<String> = store_specs
                .into_iter()
                .map(|spec| format!(":(exclude){spec}"))
                .collect();
            let mut args: Vec<&str> = vec!["checkout", commit_hash, "--", "."];
            args.extend(excludes.iter().map(String::as_str));
            let output = self.run_git(
                &args,
                Some(&abs_dir),
                Some(&index),
                &[],
                git_timeout().saturating_mul(2),
            );
            if !output.success {
                return RestoreResult::error(format!("Restore failed: {}", output.stderr));
            }
        }

        let reason = self
            .run_git(
                &["log", "--format=%s", "-1", commit_hash],
                Some(&abs_dir),
                None,
                &[],
                git_timeout(),
            )
            .text();
        let reason = if reason.is_empty() {
            "unknown".to_owned()
        } else {
            reason
        };
        let mut result = RestoreResult {
            success: true,
            restored_to: Some(short),
            reason: Some(reason),
            directory: Some(abs_string),
            file: file_path.map(str::to_owned),
            ..RestoreResult::default()
        };
        if let Some(paths) = &restore_paths {
            let not_restored: HashSet<&String> = skipped_oversize
                .iter()
                .chain(failed_deletes.iter())
                .collect();
            result.restored_files = Some(
                paths
                    .iter()
                    .filter(|rel| !not_restored.contains(rel))
                    .cloned()
                    .collect(),
            );
            result.skipped_user_edits = Some(skipped_user_edits);
            result.skipped_oversize = Some(skipped_oversize);
            if !failed_deletes.is_empty() {
                result.failed_deletes = Some(failed_deletes);
            }
        }
        self.prune(&store, &abs_dir, &ref_name(&dir_hash));
        result
    }
}

fn parse_shortstat(line: &str, entry: &mut CheckpointEntry) {
    fn number_before(line: &str, needle: &str) -> Option<u64> {
        let index = line.find(needle)?;
        line[..index]
            .split_whitespace()
            .next_back()?
            .parse::<u64>()
            .ok()
    }
    if let Some(files) = number_before(line, " file") {
        entry.files_changed = files;
    }
    if let Some(insertions) = number_before(line, " insertion") {
        entry.insertions = insertions;
    }
    if let Some(deletions) = number_before(line, " deletion") {
        entry.deletions = deletions;
    }
}

/// Format a checkpoint list for display (upstream `format_checkpoint_list`).
pub fn format_checkpoint_list(checkpoints: &[CheckpointEntry], directory: &str) -> String {
    if checkpoints.is_empty() {
        return format!("No checkpoints found for {directory}");
    }
    let mut lines = vec![format!("\u{1f4f8} Checkpoints for {directory}:\n")];
    for (index, checkpoint) in checkpoints.iter().enumerate() {
        let timestamp = if let Some((date, rest)) = checkpoint.timestamp.split_once('T') {
            let time = rest.split('+').next().unwrap_or(rest);
            let time = time.split('-').next().unwrap_or(time);
            let time: String = time.chars().take(5).collect();
            format!("{date} {time}")
        } else {
            checkpoint.timestamp.clone()
        };
        let files = checkpoint.files_changed;
        let stat = if files > 0 {
            let noun = if files == 1 { "file" } else { "files" };
            format!(
                "  ({files} {noun}, +{}/-{})",
                checkpoint.insertions, checkpoint.deletions
            )
        } else {
            String::new()
        };
        let workdir = checkpoint.workdir.as_deref().unwrap_or("");
        if !workdir.is_empty() && directory == "all directories" {
            let label = Path::new(workdir)
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
                .unwrap_or(workdir);
            lines.push(format!(
                "  {}. {}  {}  [{}]  {}{stat}",
                index + 1,
                checkpoint.short_hash,
                timestamp,
                label,
                checkpoint.reason
            ));
        } else {
            lines.push(format!(
                "  {}. {}  {}  {}{stat}",
                index + 1,
                checkpoint.short_hash,
                timestamp,
                checkpoint.reason
            ));
        }
    }
    lines.push("\n  /rollback <N>             restore to checkpoint N".into());
    lines.push("  /rollback diff <N>        preview changes since checkpoint N".into());
    lines.push("  /rollback <N> <file>      restore a single file from checkpoint N".into());
    lines.join("\n")
}

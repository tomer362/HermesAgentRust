//! Plugin install store: installation metadata, manifest parsing/validation, safe tree staging,
//! archive extraction, atomic publication with rollback and user-file carrying.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use hermes_config::document as doc;
use serde_json::{Map, Value};

use crate::backup_archive::{decode_zip, safe_relative_path, sha256_hex};
use crate::plugin_download::https_update_url;

pub(crate) const INSTALL_METADATA_FILE: &str = ".install-metadata.json";
pub(crate) const CATALOG_SIDECAR_FILE: &str = ".hermes-catalog.json";
pub(crate) const MANIFESTS: [&str; 2] = ["plugin.yaml", "plugin.yml"];
pub(crate) const MAX_PLUGIN_FILES: usize = 10_000;
pub(crate) const MAX_PLUGIN_BYTES: u64 = 128 * 1024 * 1024;
pub(crate) const SUPPORTED_MANIFEST_VERSION: i64 = 2;

const CODE_EXTENSIONS: [&str; 18] = [
    "py", "pyc", "pyo", "pyw", "js", "mjs", "cjs", "jsx", "ts", "tsx", "sh", "bash", "zsh", "ps1",
    "bat", "cmd", "rb", "pl",
];
const REVISION_OWNED_FILES: [&str; 7] = [
    "plugin.yaml",
    "plugin.yml",
    "plugin.json",
    "mcp.json",
    "pyproject.toml",
    "package.json",
    "package-lock.json",
];
const REVISION_OWNED_DIRS: [&str; 5] =
    ["dashboard", "desktop", "skills", "sidecar", "node_modules"];
const CARRY_SKIP_DIRS: [&str; 9] = [
    ".git",
    "__pycache__",
    ".venv",
    "venv",
    "node_modules",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".tox",
];

pub(crate) fn install_metadata_path(root: &Path) -> PathBuf {
    root.join("plugins").join(INSTALL_METADATA_FILE)
}

fn is_lock_contention(error: &std::io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(2 | 3 | 5 | 32 | 33))
}

fn install_metadata_lock_path(root: &Path) -> PathBuf {
    root.join("plugins")
        .join(format!("{INSTALL_METADATA_FILE}.lock"))
}

fn env_seconds(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(default)
}

fn epoch_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// Cross-process lock for read-modify-write of `.install-metadata.json`, matching upstream
/// `_install_metadata_lock` (parallel installs/updates must not drop each other's records).
struct InstallMetadataLock {
    path: PathBuf,
}

impl InstallMetadataLock {
    fn acquire(root: &Path) -> Result<Self> {
        let path = install_metadata_lock_path(root);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).context("create plugins directory")?;
        }
        let timeout = Duration::from_secs_f64(env_seconds(
            "HERMES_PLUGIN_METADATA_LOCK_TIMEOUT_SECONDS",
            10.0,
        ));
        let stale = env_seconds("HERMES_PLUGIN_METADATA_LOCK_STALE_SECONDS", 60.0);
        let deadline = Instant::now() + timeout;
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    // One write so a concurrent reader sees either an empty/partial file or both
                    // fields (a partial parse must fall back to the file mtime, never pid=stale).
                    let stamp = format!("{} {}\n", std::process::id(), epoch_now());
                    let _ = file.write_all(stamp.as_bytes());
                    return Ok(Self { path });
                }
                Err(error)
                    if is_lock_contention(&error)
                        || error.kind() == std::io::ErrorKind::AlreadyExists =>
                {
                    if !path.exists() {
                        if Instant::now() >= deadline {
                            bail!(
                                "Timed out waiting for the plugin install metadata lock ({}). Another Hermes process is updating plugin install metadata; try again when it finishes.",
                                path.display()
                            );
                        }
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    let now = epoch_now();
                    let text = fs::read_to_string(&path).unwrap_or_default();
                    let recorded = match text.split_whitespace().collect::<Vec<_>>().as_slice() {
                        [_, stamp] => stamp.parse::<f64>().ok(),
                        _ => None,
                    };
                    let modified = fs::metadata(&path)
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .map_or(now, |elapsed| elapsed.as_secs_f64());
                    let held_for = now - recorded.unwrap_or(modified);
                    if stale > 0.0 && held_for > stale {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if Instant::now() >= deadline {
                        bail!(
                            "Timed out waiting for the plugin install metadata lock ({}). Another Hermes process is updating plugin install metadata; try again when it finishes.",
                            path.display()
                        );
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error).context("create plugin install metadata lock"),
            }
        }
    }
}

impl Drop for InstallMetadataLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) fn read_install_metadata(root: &Path) -> Result<Map<String, Value>> {
    let path = install_metadata_path(root);
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(Map::new());
    };
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .with_context(|| format!("read plugin install metadata '{}'", path.display()))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => bail!("Plugin install metadata must be a JSON object."),
    }
}

fn write_install_metadata_unlocked(root: &Path, metadata: &Map<String, Value>) -> Result<()> {
    let path = install_metadata_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("create plugins directory")?;
    }
    let temp = path.with_file_name(format!(
        "{INSTALL_METADATA_FILE}.tmp-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let text = serde_json::to_string_pretty(&Value::Object(metadata.clone()))? + "\n";
    fs::write(&temp, text).context("write plugin install metadata")?;
    let mut last_error = None;
    for _ in 0..50 {
        match fs::rename(&temp, &path) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    let _ = fs::remove_file(&temp);
    let error = last_error.expect("rename attempted");
    Err(error).context("publish plugin install metadata")
}

/// Read-modify-write the metadata sidecar under the cross-process lock. The closure returns
/// `true` when it changed the mapping; no write happens otherwise.
pub(crate) fn modify_install_metadata<F>(root: &Path, change: F) -> Result<()>
where
    F: FnOnce(&mut Map<String, Value>) -> Result<bool>,
{
    let _lock = InstallMetadataLock::acquire(root)?;
    let mut metadata = read_install_metadata(root)?;
    if change(&mut metadata)? {
        write_install_metadata_unlocked(root, &metadata)?;
    }
    Ok(())
}

/// Update one record under the lock from the current on-disk snapshot, as upstream
/// `_update_install_record` (returns the new record, `None` removes it).
pub(crate) fn modify_install_record<F>(root: &Path, name: &str, update: F) -> Result<()>
where
    F: FnOnce(Option<Value>) -> Result<Option<Value>>,
{
    modify_install_metadata(root, |metadata| {
        let next = update(metadata.get(name).cloned())?;
        match next {
            Some(record) => {
                metadata.insert(name.to_owned(), record);
                Ok(true)
            }
            None => Ok(metadata.remove(name).is_some()),
        }
    })
}

pub(crate) fn update_install_metadata(
    root: &Path,
    name: &str,
    record: Option<Value>,
) -> Result<()> {
    modify_install_record(root, name, |_| Ok(record))
}

pub(crate) fn read_record(root: &Path, name: &str) -> Option<Map<String, Value>> {
    read_install_metadata(root)
        .ok()?
        .get(name)?
        .as_object()
        .cloned()
}

pub(crate) fn catalog_block(record: &Map<String, Value>) -> Option<Map<String, Value>> {
    if let Some(block) = record.get("catalog").and_then(Value::as_object) {
        return Some(block.clone());
    }
    let name = record.get("catalog_name").and_then(Value::as_str)?;
    let sha = record
        .get("revision")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    Some(Map::from_iter([
        ("name".to_owned(), Value::String(name.to_owned())),
        (
            "repo".to_owned(),
            Value::String(
                record
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .split('#')
                    .next()
                    .unwrap_or_default()
                    .to_owned(),
            ),
        ),
        (
            "tier".to_owned(),
            Value::String(
                record
                    .get("catalog_tier")
                    .and_then(Value::as_str)
                    .unwrap_or("community")
                    .to_owned(),
            ),
        ),
        ("pin".to_owned(), Value::String(sha.clone())),
        ("sha".to_owned(), Value::String(sha)),
    ]))
}

pub(crate) fn manifest_file(dir: &Path) -> Option<PathBuf> {
    MANIFESTS
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
        .or_else(|| {
            let portable = dir.join("plugin.json");
            portable.is_file().then_some(portable)
        })
}

pub(crate) fn parse_manifest_file(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("read plugin manifest '{}'", path.display()))?;
    let value = if path
        .extension()
        .is_some_and(|extension| extension == "json")
    {
        serde_json::from_str::<Value>(&text)
            .with_context(|| format!("parse plugin manifest '{}'", path.display()))?
    } else {
        doc::parse_document(&text)
            .with_context(|| format!("parse plugin manifest '{}'", path.display()))?
    };
    if !value.is_object() {
        bail!("Plugin manifest '{}' must be a mapping.", path.display());
    }
    Ok(value)
}

pub(crate) fn read_manifest_value(dir: &Path) -> Value {
    let Some(path) = manifest_file(dir) else {
        return Value::Object(Map::new());
    };
    parse_manifest_file(&path).unwrap_or_else(|_| Value::Object(Map::new()))
}

pub(crate) fn valid_plugin_dir_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && name != "model-providers"
        && name != "install"
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
        && !name.chars().any(char::is_control)
}

pub(crate) fn validate_requires_hermes_spec(spec: &str) -> bool {
    for clause in spec.split(',') {
        let clause = clause.trim();
        if clause.is_empty() {
            continue;
        }
        let target = clause.trim_start_matches(['<', '>', '=', '!']).trim();
        let target = target.trim_start_matches(['v', 'V']);
        if target.is_empty()
            || !target
                .split('.')
                .all(|segment| !segment.is_empty() && segment.chars().all(|ch| ch.is_ascii_digit()))
        {
            return false;
        }
    }
    true
}

fn manifest_version_gate(manifest: &Value, plugin_name: &str) -> Result<()> {
    let Some(raw) = manifest
        .get("manifest_version")
        .filter(|value| !value.is_null())
    else {
        return Ok(());
    };
    let Some(version) = raw.as_i64() else {
        bail!("Plugin '{plugin_name}' manifest_version must be an integer.");
    };
    if version < 1 {
        bail!("Plugin '{plugin_name}' manifest_version must be a positive integer.");
    }
    if version > SUPPORTED_MANIFEST_VERSION {
        bail!(
            "Plugin '{plugin_name}' requires manifest_version {version}, but this Hermes supports up to {SUPPORTED_MANIFEST_VERSION}. Update Hermes and try again."
        );
    }
    Ok(())
}

/// Manifest checks shared by install/update/pack staging: mapping, safe name, manifest_version,
/// requires_hermes syntax and update_url trust (must be https).
pub(crate) fn validate_install_manifest(
    dir: &Path,
    fallback_name: &str,
) -> Result<(String, Value)> {
    let manifest = match manifest_file(dir) {
        Some(path) => parse_manifest_file(&path)?,
        None => Value::Object(Map::new()),
    };
    manifest_version_gate(&manifest, fallback_name)?;
    let manifest_name = manifest
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback_name);
    if !valid_plugin_dir_name(manifest_name) {
        bail!(
            "Plugin manifest name {manifest_name:?} is not a safe top-level plugin directory name."
        );
    }
    if let Some(spec) = manifest.get("requires_hermes").and_then(Value::as_str) {
        let spec = spec.trim();
        if !spec.is_empty() && !validate_requires_hermes_spec(spec) {
            bail!("Plugin '{manifest_name}' requires_hermes spec '{spec}' does not parse.");
        }
    }
    if let Some(url) = manifest.get("update_url").and_then(Value::as_str) {
        let url = url.trim();
        if !url.is_empty() {
            https_update_url(url)
                .map_err(|error| anyhow::anyhow!("Plugin '{manifest_name}' {error}"))?;
        }
    }
    ensure_tree_readable(dir)?;
    Ok((manifest_name.to_owned(), manifest))
}

fn probe_readable(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        fs::read_dir(path)?;
    } else {
        fs::File::open(path)?;
    }
    Ok(())
}

/// Refuse to publish a tree Hermes cannot read back; tries to restore owner-read bits on Unix first.
fn ensure_tree_readable(root: &Path) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        if let Err(error) = probe_readable(&path) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(metadata) = fs::metadata(&path) {
                    let mode = metadata.permissions().mode();
                    let added = if metadata.is_dir() { 0o500 } else { 0o400 };
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode | added));
                }
            }
            if let Err(second) = probe_readable(&path) {
                bail!(
                    "Installed file {} is not readable ({}); nothing was installed. Fix permissions and retry.",
                    path.strip_prefix(root).unwrap_or(&path).display(),
                    second
                );
            }
            let _ = error;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            bail!(
                "Plugin tree contains a symbolic link '{}'; symlinks are not supported by the plugin installer.",
                path.strip_prefix(root).unwrap_or(&path).display()
            );
        }
        if metadata.is_dir() {
            let entries = fs::read_dir(&path)
                .with_context(|| format!("read plugin directory '{}'", path.display()))?;
            for entry in entries.flatten() {
                stack.push(entry.path());
            }
        }
    }
    Ok(())
}

fn copy_plugin_tree(
    source: &Path,
    destination: &Path,
    files: &mut usize,
    bytes: &mut u64,
) -> Result<()> {
    let entries = fs::read_dir(source)
        .with_context(|| format!("read plugin source '{}'", source.display()))?;
    let mut children = entries
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    children.sort();
    for child in children {
        let metadata = fs::symlink_metadata(&child)
            .with_context(|| format!("inspect plugin source '{}'", child.display()))?;
        if metadata.file_type().is_symlink() {
            bail!(
                "plugin source contains a symbolic link '{}'; symlinks are not supported by the local installer",
                child.display()
            );
        }
        let name = child
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("plugin source entry has no name"))?;
        let target = destination.join(name);
        if metadata.is_dir() {
            fs::create_dir_all(&target)
                .with_context(|| format!("create plugin directory '{}'", target.display()))?;
            copy_plugin_tree(&child, &target, files, bytes)?;
        } else if metadata.is_file() {
            *files += 1;
            *bytes += metadata.len();
            if *files > MAX_PLUGIN_FILES || *bytes > MAX_PLUGIN_BYTES {
                bail!(
                    "plugin source exceeds the local install size limit (10000 files / 128 MiB)."
                );
            }
            fs::copy(&child, &target)
                .with_context(|| format!("copy plugin file '{}'", child.display()))?;
        }
    }
    Ok(())
}

pub(crate) fn new_stage_dir(root: &Path) -> Result<PathBuf> {
    let plugins_dir = root.join("plugins");
    fs::create_dir_all(&plugins_dir).context("create plugins directory")?;
    let stage = plugins_dir.join(format!(".install-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&stage).context("create plugin staging directory")?;
    Ok(stage)
}

pub(crate) fn stage_local_plugin(
    root: &Path,
    source: &Path,
) -> Result<(String, Value, PathBuf, PathBuf)> {
    if !source.is_dir() {
        bail!("Plugin source '{}' is not a directory.", source.display());
    }
    let Some(manifest_path) = manifest_file(source) else {
        bail!(
            "Plugin source '{}' has no plugin.yaml (or plugin.yml / plugin.json).",
            source.display()
        );
    };
    let manifest = parse_manifest_file(&manifest_path)?;
    let fallback = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let name = manifest
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&fallback)
        .to_owned();
    if !valid_plugin_dir_name(&name) {
        bail!("Plugin manifest name {name:?} is not a safe top-level plugin directory name.");
    }
    let stage = new_stage_dir(root)?;
    let copy_result = copy_plugin_tree(source, &stage, &mut 0, &mut 0);
    if let Err(error) = copy_result {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }
    let (validated_name, manifest) = match validate_install_manifest(&stage, &name) {
        Ok(result) => result,
        Err(error) => {
            let _ = fs::remove_dir_all(&stage);
            return Err(error);
        }
    };
    if validated_name != name {
        let _ = fs::remove_dir_all(&stage);
        bail!("Plugin manifest name '{validated_name}' does not match directory name '{name}'.");
    }
    Ok((name, manifest, source.to_path_buf(), stage))
}

/// Extract a ZIP plugin archive into a fresh staging directory, verifying an optional SHA-256
/// digest and bounding member count/size while rejecting traversal, `.git` metadata and links.
pub(crate) fn stage_archive_plugin(
    root: &Path,
    bytes: &[u8],
    expected_sha256: Option<&str>,
    fallback_name: &str,
) -> Result<(String, Value, PathBuf, PathBuf)> {
    let actual_sha = sha256_hex(bytes);
    if let Some(expected) = expected_sha256
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let expected = expected.to_ascii_lowercase();
        if expected.len() != 64 || !expected.chars().all(|ch| ch.is_ascii_hexdigit()) {
            bail!("Plugin archive digest must be a 64-character hex sha256.");
        }
        if actual_sha != expected {
            bail!("Plugin archive checksum mismatch: expected {expected}, got {actual_sha}");
        }
    }
    let members = decode_zip(bytes).context("read plugin archive")?;
    if members.len() > MAX_PLUGIN_FILES {
        bail!("Plugin archive exceeds the 10000 file limit.");
    }
    let stage = new_stage_dir(root)?;
    let result: Result<()> = (|| {
        let mut total = 0u64;
        for (name, data) in members {
            let relative = safe_relative_path(&name)
                .with_context(|| format!("unsafe path in plugin archive: {name:?}"))?;
            if relative
                .components()
                .any(|component| component.as_os_str() == ".git")
            {
                bail!("Plugin archive must not contain .git metadata ({name}).");
            }
            total = total.saturating_add(data.len() as u64);
            if total > MAX_PLUGIN_BYTES {
                bail!("Plugin archive exceeds the 128 MiB size limit.");
            }
            let target = stage.join(&relative);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&target, data)?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }
    if manifest_file(&stage).is_none() {
        let _ = fs::remove_dir_all(&stage);
        bail!("Plugin archive has no plugin.yaml (or plugin.yml / plugin.json).");
    }
    let (name, manifest) = match validate_install_manifest(&stage, fallback_name) {
        Ok(result) => result,
        Err(error) => {
            let _ = fs::remove_dir_all(&stage);
            return Err(error);
        }
    };
    Ok((name, manifest, stage.clone(), stage))
}

pub(crate) fn remove_stage(stage: &Path) {
    let _ = fs::remove_dir_all(stage);
}

/// Publish `stage` into `root/plugins/<name>` (optionally replacing an existing tree). Failures
/// restore the previous tree; `HERMES_PLUGIN_TEST_FAIL_PUBLISH=1` injects a deterministic publish
/// failure after the backup move so the rollback path is testable.
pub(crate) fn publish_staged_plugin(
    root: &Path,
    name: &str,
    stage: &Path,
    force: bool,
) -> Result<PathBuf> {
    let plugins_dir = root.join("plugins");
    let target = plugins_dir.join(name);
    let injected_failure = std::env::var("HERMES_PLUGIN_TEST_FAIL_PUBLISH")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
        .unwrap_or(false);
    if target.exists() {
        if !force {
            remove_stage(stage);
            bail!(
                "Plugin '{name}' already exists. Use --force to reinstall over it, or run `hermes plugins update {name}`."
            );
        }
        let backup = plugins_dir.join(format!(".backup-{}", uuid::Uuid::new_v4().simple()));
        if let Err(error) = fs::rename(&target, &backup) {
            remove_stage(stage);
            return Err(error)
                .with_context(|| format!("stage existing plugin '{}'", target.display()));
        }
        if injected_failure {
            let _ = fs::rename(&backup, &target);
            remove_stage(stage);
            bail!("injected plugin publish failure (test seam)");
        }
        if let Err(error) = fs::rename(stage, &target) {
            let _ = fs::rename(&backup, &target);
            remove_stage(stage);
            return Err(error).context("publish installed plugin");
        }
        let _ = fs::remove_dir_all(&backup);
        return Ok(target);
    }
    if injected_failure {
        remove_stage(stage);
        bail!("injected plugin publish failure (test seam)");
    }
    if let Err(error) = fs::rename(stage, &target) {
        remove_stage(stage);
        return Err(error).context("publish installed plugin");
    }
    Ok(target)
}

pub(crate) fn copy_example_files(target: &Path) -> Result<()> {
    let Ok(entries) = fs::read_dir(target) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("example") {
            continue;
        }
        let Some(real_name) = path.file_stem() else {
            continue;
        };
        let real = target.join(real_name);
        if !real.exists() {
            let _ = fs::copy(&path, &real);
        }
    }
    Ok(())
}

pub(crate) fn clear_bytecode(target: &Path) -> usize {
    let mut removed = 0;
    let mut stack = vec![target.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                continue;
            }
            if path.file_name().is_some_and(|name| name == "__pycache__") {
                if fs::remove_dir_all(&path).is_ok() {
                    removed += 1;
                }
            } else {
                stack.push(path);
            }
        }
    }
    removed
}

fn is_revision_owned(rel: &Path, is_git: bool) -> bool {
    let text = rel.to_string_lossy().replace('\\', "/");
    if REVISION_OWNED_FILES.contains(&text.as_str()) {
        return true;
    }
    let extension = rel
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if CODE_EXTENSIONS.contains(&extension.as_str()) {
        return true;
    }
    if !is_git
        && rel
            .components()
            .next()
            .and_then(|component| component.as_os_str().to_str())
            .is_some_and(|first| REVISION_OWNED_DIRS.contains(&first))
    {
        return true;
    }
    false
}

/// Collect user-state files to carry across an update. For a git checkout the caller passes the
/// untracked/ignored relative paths; without git we walk the tree and keep non-code user state
/// absent from the new revision. Symlinked user files fail closed.
pub(crate) fn collect_user_files(
    old: &Path,
    is_git: bool,
    git_local: Option<&[String]>,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    if let Some(local) = git_local {
        for rel in local {
            let path = Path::new(rel);
            if path.components().any(|component| {
                component
                    .as_os_str()
                    .to_str()
                    .is_some_and(|part| CARRY_SKIP_DIRS.contains(&part))
            }) {
                continue;
            }
            let source = old.join(path);
            let Ok(metadata) = fs::symlink_metadata(&source) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                bail!(
                    "Cannot preserve symlinked user file(s) {rel}: links are not followed into an update. Replace each with a regular file (or remove it) and retry. The installed plugin was left unchanged."
                );
            }
            if metadata.is_dir() {
                collect_tree(old, &source, is_git, true, &mut out)?;
            } else if metadata.is_file() {
                out.push(rel.replace('\\', "/"));
            }
        }
        out.sort();
        out.dedup();
        return Ok(out);
    }
    collect_tree(old, old, is_git, false, &mut out)?;
    out.sort();
    out.dedup();
    Ok(out)
}

fn collect_tree(
    base: &Path,
    current: &Path,
    is_git: bool,
    from_git_local: bool,
    out: &mut Vec<String>,
) -> Result<()> {
    let Ok(entries) = fs::read_dir(current) else {
        return Ok(());
    };
    let mut children = entries
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    children.sort();
    for child in children {
        let Some(name) = child.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if CARRY_SKIP_DIRS.contains(&name) || name.ends_with(".pyc") || name.ends_with(".pyo") {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&child) else {
            continue;
        };
        let Ok(relative) = child.strip_prefix(base) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            if from_git_local || !is_git {
                bail!(
                    "Cannot preserve symlinked user file(s) {}: links are not followed into an update. Replace each with a regular file (or remove it) and retry. The installed plugin was left unchanged.",
                    relative.to_string_lossy().replace('\\', "/")
                );
            }
            continue;
        }
        if metadata.is_dir() {
            if !is_git && relative.components().count() == 1 && REVISION_OWNED_DIRS.contains(&name)
            {
                continue;
            }
            collect_tree(base, &child, is_git, from_git_local, out)?;
        } else if metadata.is_file() && (from_git_local || !is_revision_owned(relative, is_git)) {
            out.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

/// Copy carried user files into the staged replacement when the path is absent from the new tree.
pub(crate) fn carry_user_files(old: &Path, new: &Path, rels: &[String]) -> Result<Vec<String>> {
    let mut carried = Vec::new();
    for rel in rels {
        let relative = safe_relative_path(rel)?;
        let source = old.join(&relative);
        let destination = new.join(&relative);
        let Ok(metadata) = fs::symlink_metadata(&source) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            bail!(
                "Cannot preserve symlinked user file(s) {rel}: links are not followed into an update. The installed plugin was left unchanged."
            );
        }
        if !metadata.is_file() {
            continue;
        }
        if destination.exists() || fs::symlink_metadata(&destination).is_ok() {
            if destination.is_dir() {
                bail!(
                    "Cannot preserve user file '{rel}': the updated plugin now has a directory at that path. The installed plugin was left unchanged."
                );
            }
            continue;
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("prepare user file directory for '{rel}'"))?;
        }
        fs::copy(&source, &destination).with_context(|| format!("preserve user file '{rel}'"))?;
        carried.push(rel.clone());
    }
    Ok(carried)
}

pub(crate) fn write_catalog_sidecar(
    target: &Path,
    block: &Map<String, Value>,
    sha: &str,
) -> Result<()> {
    let sidecar = serde_json::json!({
        "catalog_name": block.get("name").and_then(Value::as_str).unwrap_or_default(),
        "repo": block.get("repo").and_then(Value::as_str).unwrap_or_default(),
        "sha": sha,
        "tier": block.get("tier").and_then(Value::as_str).unwrap_or("community"),
        "installed_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    });
    fs::write(
        target.join(CATALOG_SIDECAR_FILE),
        serde_json::to_string_pretty(&sidecar)? + "\n",
    )
    .context("write catalog sidecar")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_metadata_updates_serialize_across_threads() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        let mut threads = Vec::new();
        for index in 0..8 {
            let root = root.clone();
            threads.push(std::thread::spawn(move || {
                update_install_metadata(
                    &root,
                    &format!("plugin-{index}"),
                    Some(serde_json::json!({"source": format!("local:/plugin-{index}")})),
                )
                .unwrap();
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        let metadata = read_install_metadata(&root).unwrap();
        assert_eq!(metadata.len(), 8);
        for index in 0..8 {
            assert_eq!(
                metadata[&format!("plugin-{index}")]["source"],
                format!("local:/plugin-{index}")
            );
        }
        assert!(!install_metadata_lock_path(&root).exists());
    }

    #[test]
    fn stale_install_metadata_lock_is_reclaimed() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path();
        let lock = install_metadata_lock_path(root);
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
        // A lock stamped at epoch 0 is far older than the stale window and is reclaimed.
        fs::write(&lock, "999999 0\n").unwrap();
        update_install_metadata(
            root,
            "reclaimed",
            Some(serde_json::json!({"source": "local:/reclaimed"})),
        )
        .unwrap();
        assert_eq!(read_install_metadata(root).unwrap().len(), 1);
        assert!(!lock.exists());
    }
}

//! Windows User-environment, PATH and launcher helpers shared by uninstall and update repair.
//!
//! Mirrors the bounded registry/launcher slice of upstream `hermes_cli/uninstall.py` and
//! `hermes_cli/_install_repair.py`: HKCU\Environment values are read/written through an injectable
//! [`RegistryStore`] (the default shells out to `reg.exe`, while tests use an in-memory store and
//! cross-platform path strings), raw `%VARS%` and the registered value type are preserved, and
//! launcher/User-PATH repair never strips a working entry before its replacement exists.

#[cfg(test)]
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::backup_archive::atomic_write;
use crate::gateway_service::paths::TargetOs;

const ENVIRONMENT_KEY: &str = "HKCU\\Environment";
pub const WINDOWS_BIN_LAUNCHERS: [&str; 2] = ["hermes", "hermes-acp"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistryKind {
    Sz,
    ExpandSz,
}

impl RegistryKind {
    pub fn reg_type(self) -> &'static str {
        match self {
            Self::Sz => "REG_SZ",
            Self::ExpandSz => "REG_EXPAND_SZ",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "REG_SZ" => Some(Self::Sz),
            "REG_EXPAND_SZ" => Some(Self::ExpandSz),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryValue {
    pub value: String,
    pub kind: RegistryKind,
}

impl RegistryValue {
    pub fn new(value: impl Into<String>, kind: RegistryKind) -> Self {
        Self {
            value: value.into(),
            kind,
        }
    }
}

/// Injectable HKCU\Environment registry boundary.
pub trait RegistryStore {
    fn query(&self, name: &str) -> Result<Option<RegistryValue>>;
    fn write(&self, name: &str, value: &RegistryValue) -> Result<()>;
    fn delete(&self, name: &str) -> Result<bool>;
}

/// Production registry store using `reg.exe` (no unsafe Win32 bindings required).
#[derive(Clone, Copy, Debug, Default)]
pub struct RegExeStore;

impl RegExeStore {
    fn run(args: &[&str]) -> Result<std::process::Output> {
        std::process::Command::new("reg")
            .args(args)
            .output()
            .context("run reg.exe")
    }
}

impl RegistryStore for RegExeStore {
    fn query(&self, name: &str) -> Result<Option<RegistryValue>> {
        let output = Self::run(&["query", ENVIRONMENT_KEY, "/v", name])?;
        if !output.status.success() {
            return Ok(None);
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let lowered = line;
            let Some(type_index) = lowered
                .find("REG_EXPAND_SZ")
                .or_else(|| lowered.find("REG_SZ"))
            else {
                continue;
            };
            let raw_type = if lowered[type_index..].starts_with("REG_EXPAND_SZ") {
                "REG_EXPAND_SZ"
            } else {
                "REG_SZ"
            };
            let Some(kind) = RegistryKind::parse(raw_type) else {
                continue;
            };
            let rest = &line[type_index + raw_type.len()..];
            let value = rest.trim_start_matches([' ', '\t']).to_owned();
            return Ok(Some(RegistryValue { value, kind }));
        }
        Ok(None)
    }

    fn write(&self, name: &str, value: &RegistryValue) -> Result<()> {
        let output = Self::run(&[
            "add",
            ENVIRONMENT_KEY,
            "/v",
            name,
            "/t",
            value.kind.reg_type(),
            "/d",
            &value.value,
            "/f",
        ])?;
        if !output.status.success() {
            bail!(
                "reg add HKCU\\Environment\\{name} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    fn delete(&self, name: &str) -> Result<bool> {
        if self.query(name)?.is_none() {
            return Ok(false);
        }
        let output = Self::run(&["delete", ENVIRONMENT_KEY, "/v", name, "/f"])?;
        if !output.status.success() {
            bail!(
                "reg delete HKCU\\Environment\\{name} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(true)
    }
}

/// In-memory registry store for deterministic tests.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct MemoryRegistry {
    values: std::sync::Mutex<BTreeMap<String, RegistryValue>>,
}

#[cfg(test)]
impl MemoryRegistry {
    pub(crate) fn with_value(name: &str, value: &str, kind: RegistryKind) -> Self {
        let mut values = BTreeMap::new();
        values.insert(name.to_owned(), RegistryValue::new(value, kind));
        Self {
            values: std::sync::Mutex::new(values),
        }
    }

    pub(crate) fn insert(&self, name: &str, value: &RegistryValue) {
        self.values
            .lock()
            .unwrap()
            .insert(name.to_owned(), value.clone());
    }

    pub(crate) fn get(&self, name: &str) -> Option<RegistryValue> {
        self.values.lock().unwrap().get(name).cloned()
    }
}

#[cfg(test)]
impl RegistryStore for MemoryRegistry {
    fn query(&self, name: &str) -> Result<Option<RegistryValue>> {
        Ok(self.get(name))
    }

    fn write(&self, name: &str, value: &RegistryValue) -> Result<()> {
        self.insert(name, value);
        Ok(())
    }

    fn delete(&self, name: &str) -> Result<bool> {
        Ok(self.values.lock().unwrap().remove(name).is_some())
    }
}

/// Upstream `_normalize_windows_path`: backslashes, no trailing separator, lowercase.
pub fn normalize_windows_path(value: &str) -> String {
    value
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

/// Expand `%VAR%` references using a supplied lookup (Windows semantics, case-insensitive key
/// matching is left to the caller's map).
pub fn expand_percent_vars(value: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after[..end];
        if name.is_empty() {
            out.push_str("%%");
        } else if let Some(replacement) = lookup(name) {
            out.push_str(&replacement);
        } else {
            out.push('%');
            out.push_str(name);
            out.push('%');
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// `_hermes_path_markers(hermes_home, include_managed_bin=...)` for Uninstall PATH cleanup.
pub fn hermes_path_markers(root: &Path, include_managed_bin: bool) -> Vec<String> {
    let raw = normalize_windows_path(&root.display().to_string());
    let expanded = normalize_windows_path(
        &fs::canonicalize(root)
            .unwrap_or_else(|_| root.to_path_buf())
            .display()
            .to_string(),
    );
    let mut roots = vec![raw];
    if expanded != roots[0] {
        roots.push(expanded);
    }
    let subs: &[&str] = if include_managed_bin {
        &["hermes-agent", "git", "node", "venv", "bin"]
    } else {
        &["hermes-agent", "git", "node", "venv"]
    };
    let mut markers = Vec::new();
    for root in roots {
        for sub in subs {
            markers.push(format!("{root}\\{sub}"));
        }
    }
    markers
}

/// Split a raw User PATH value into non-empty entries (preserving raw `%VARS%` text).
pub fn split_windows_path(value: &str) -> Vec<String> {
    value
        .split(';')
        .filter(|entry| !entry.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

/// Strip entries whose normalized/expanded path starts with a Hermes marker.
pub fn strip_user_path_entries<F>(
    value: &str,
    markers: &[String],
    expand: &F,
) -> (String, Vec<String>)
where
    F: Fn(&str) -> Option<String>,
{
    let mut kept = Vec::new();
    let mut removed = Vec::new();
    for entry in split_windows_path(value) {
        let raw_key = normalize_windows_path(&entry);
        let expanded_key = normalize_windows_path(&expand_percent_vars(&entry, expand));
        let ours = markers
            .iter()
            .any(|marker| raw_key.starts_with(marker) || expanded_key.starts_with(marker));
        if ours {
            removed.push(entry);
        } else {
            kept.push(entry);
        }
    }
    (kept.join(";"), removed)
}

/// Compute the new User PATH value for update repair.
///
/// Removes legacy entries (`<checkout>\bin`, `<checkout>\venv\Scripts`) and prepends the managed
/// binary dir when absent, preserving raw `%VARS%` text and unrelated entries.
pub fn repair_user_path_entries<F>(
    value: &str,
    home_bin: &Path,
    legacy_entries: &[PathBuf],
    expand: &F,
) -> Vec<String>
where
    F: Fn(&str) -> Option<String>,
{
    let legacy_keys: Vec<String> = legacy_entries
        .iter()
        .map(|path| normalize_windows_path(&path.display().to_string()))
        .collect();
    let home_bin_key = normalize_windows_path(&home_bin.display().to_string());
    let mut kept = Vec::new();
    let mut have_home_bin = false;
    for entry in split_windows_path(value) {
        let expanded = normalize_windows_path(&expand_percent_vars(&entry, expand));
        if legacy_keys.contains(&expanded) {
            continue;
        }
        if expanded == home_bin_key {
            have_home_bin = true;
        }
        kept.push(entry);
    }
    if !have_home_bin {
        kept.insert(0, home_bin.display().to_string());
    }
    kept
}

/// Plan/result for User PATH cleanup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserPathCleanup {
    pub removed: Vec<String>,
    pub rewrite: Option<RegistryValue>,
}

/// Compute User PATH cleanup without mutating the registry.
pub fn plan_user_path_cleanup<F>(
    registry: &dyn RegistryStore,
    root: &Path,
    include_managed_bin: bool,
    expand: &F,
) -> Result<UserPathCleanup>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(current) = registry.query("Path")? else {
        return Ok(UserPathCleanup::default());
    };
    let markers = hermes_path_markers(root, include_managed_bin);
    let (new_value, removed) = strip_user_path_entries(&current.value, &markers, expand);
    let rewrite = if removed.is_empty() {
        None
    } else {
        Some(RegistryValue::new(new_value, current.kind))
    };
    Ok(UserPathCleanup { removed, rewrite })
}

/// Env vars upstream uninstall deletes from HKCU\Environment.
pub fn hermes_env_var_names() -> [&'static str; 2] {
    ["HERMES_HOME", "HERMES_GIT_BASH_PATH"]
}

/// Find Hermes-owned env vars currently present in the registry.
pub fn present_hermes_env_vars(registry: &dyn RegistryStore) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for name in hermes_env_var_names() {
        if registry.query(name)?.is_some() {
            found.push(name.to_owned());
        }
    }
    Ok(found)
}

/// Managed launcher directory: the default root's `bin` (only on Windows).
pub fn managed_bin_launcher_dir(root: &Path, platform: TargetOs) -> Option<PathBuf> {
    if platform != TargetOs::Windows {
        return None;
    }
    let bin = root.join("bin");
    bin.is_dir().then_some(bin)
}

/// Delete the managed launcher files in `bin_dir`; on failure to unlink, rename aside (Windows
/// locks the running trampoline against deletion but not rename). Then try to remove the empty
/// directory. Returns the launcher paths removed.
pub fn remove_managed_bin_launchers(bin_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(bin_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    let mut removed = Vec::new();
    for path in paths {
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !is_managed_launcher_name(name) {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed.push(path);
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let aside = bin_dir.join(format!("{name}.uninstalled.{}", std::process::id()));
        if fs::rename(&path, &aside).is_ok() {
            removed.push(path);
        }
    }
    let _ = fs::remove_dir(bin_dir);
    removed
}

fn is_managed_launcher_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "hermes"
            | "hermes.exe"
            | "hermes.cmd"
            | "hermes.ps1"
            | "hermes-acp"
            | "hermes-acp.exe"
            | "hermes-acp.cmd"
            | "hermes-acp.ps1"
            | "hermes-agent"
            | "hermes-agent.exe"
            | "hermes-agent.cmd"
    )
}

/// Result of Windows update/repair launcher and PATH restoration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowsRepairReport {
    pub launchers_written: Vec<PathBuf>,
    pub path_updated: bool,
    pub warnings: Vec<String>,
}

fn launcher_body(executable: &Path, acp: bool) -> String {
    let exe = executable.display().to_string().replace('"', "\"\"");
    if acp {
        format!("@echo off\r\n\"{exe}\" acp %*\r\n")
    } else {
        format!("@echo off\r\n\"{exe}\" %*\r\n")
    }
}

fn write_launcher_if_needed(path: &Path, body: &str) -> Result<bool> {
    if fs::read_to_string(path).ok().as_deref() == Some(body) {
        return Ok(false);
    }
    atomic_write(path, body.as_bytes(), Some(0o755))?;
    Ok(true)
}

/// Bounded upstream `ensure_windows_bin_launchers` + `migrate_windows_bin_path` for the Rust
/// update/repair tail.
///
/// Stages `hermes.cmd` / `hermes-acp.cmd` in `<root>/bin` pointing at the installed executable,
/// proves both exist, then repairs HKCU User PATH: prepends `<root>/bin`, strips the legacy
/// `<root>/hermes-agent/bin` and `<root>/hermes-agent/venv/Scripts` entries. Registry writes
/// preserve the stored value type and raw `%VARS%`; failures become warnings, never a failed
/// update.
pub fn repair_windows_update(
    root: &Path,
    executable: &Path,
    platform: TargetOs,
    registry: &dyn RegistryStore,
) -> WindowsRepairReport {
    let mut report = WindowsRepairReport::default();
    if platform != TargetOs::Windows {
        return report;
    }
    let bin_dir = root.join("bin");
    if let Err(error) = fs::create_dir_all(&bin_dir) {
        report
            .warnings
            .push(format!("Could not create {}: {error}", bin_dir.display()));
        return report;
    }
    for (name, acp) in [("hermes", false), ("hermes-acp", true)] {
        let path = bin_dir.join(format!("{name}.cmd"));
        match write_launcher_if_needed(&path, &launcher_body(executable, acp)) {
            Ok(true) => report.launchers_written.push(path),
            Ok(false) => {}
            Err(error) => report.warnings.push(format!(
                "Could not stage Windows launcher {}: {error:#}",
                path.display()
            )),
        }
    }
    if WINDOWS_BIN_LAUNCHERS
        .iter()
        .any(|name| !bin_dir.join(format!("{name}.cmd")).is_file())
    {
        report
            .warnings
            .push("Windows launcher staging is incomplete; User PATH left unchanged".to_owned());
        return report;
    }

    let legacy_checkout = root.join("hermes-agent");
    let legacy_entries = vec![
        legacy_checkout.join("bin"),
        legacy_checkout.join("venv").join("Scripts"),
    ];
    let lookup = |name: &str| std::env::var(name).ok();
    match registry.query("Path") {
        Ok(Some(current)) => {
            let entries =
                repair_user_path_entries(&current.value, &bin_dir, &legacy_entries, &lookup);
            if entries != split_windows_path(&current.value) {
                let updated = RegistryValue::new(entries.join(";"), current.kind);
                match registry.write("Path", &updated) {
                    Ok(()) => report.path_updated = true,
                    Err(error) => report
                        .warnings
                        .push(format!("Could not update User PATH: {error:#}")),
                }
            }
        }
        Ok(None) => {
            let updated = RegistryValue::new(bin_dir.display().to_string(), RegistryKind::ExpandSz);
            match registry.write("Path", &updated) {
                Ok(()) => report.path_updated = true,
                Err(error) => report
                    .warnings
                    .push(format!("Could not create User PATH: {error:#}")),
            }
        }
        Err(error) => report
            .warnings
            .push(format!("Could not read User PATH: {error:#}")),
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_expansion_preserves_unknown_variables_and_literal_double_percent() {
        let lookup =
            |name: &str| (name == "LOCALAPPDATA").then(|| r"C:\Users\me\AppData\Local".to_owned());
        assert_eq!(
            expand_percent_vars(r"%LOCALAPPDATA%\hermes;%UNKNOWN%\x;%%", &lookup),
            r"C:\Users\me\AppData\Local\hermes;%UNKNOWN%\x;%%"
        );
    }

    #[test]
    fn strip_user_path_removes_hermes_markers_and_keeps_unrelated_and_raw_vars() {
        let root = Path::new(r"C:\Users\me\AppData\Local\hermes");
        let markers = hermes_path_markers(root, false);
        let lookup = |_name: &str| None;
        let value = r"C:\Windows\system32;%UNKNOWN%\bin;C:\Users\me\AppData\Local\hermes\git\cmd;C:\Users\me\AppData\Local\hermes\hermes-agent\bin;C:\Users\me\AppData\Local\hermes\bin;C:\Tools\bin";
        let (kept, removed) = strip_user_path_entries(value, &markers, &lookup);
        assert_eq!(
            kept,
            r"C:\Windows\system32;%UNKNOWN%\bin;C:\Users\me\AppData\Local\hermes\bin;C:\Tools\bin"
        );
        assert_eq!(removed.len(), 2);
        // include_managed_bin also sweeps the managed launcher dir.
        let markers = hermes_path_markers(root, true);
        let (kept, removed) = strip_user_path_entries(value, &markers, &lookup);
        assert!(!kept.contains(r"hermes\bin"), "{kept}");
        assert_eq!(removed.len(), 3);
    }

    #[test]
    fn repair_user_path_prepends_bin_and_strips_legacy_checkout_entries() {
        let root = Path::new(r"C:\Users\me\AppData\Local\hermes");
        let home_bin = root.join("bin");
        let checkout = root.join("hermes-agent");
        let legacy = vec![checkout.join("bin"), checkout.join("venv").join("Scripts")];
        let lookup = |_name: &str| None;
        let value = r"C:\Windows;C:\Users\me\AppData\Local\hermes\hermes-agent\bin;C:\Users\me\AppData\Local\hermes\hermes-agent\venv\Scripts;%RAW%\tools";
        let entries = repair_user_path_entries(value, &home_bin, &legacy, &lookup);
        assert_eq!(
            entries,
            vec![
                home_bin.display().to_string(),
                r"C:\Windows".to_owned(),
                r"%RAW%\tools".to_owned(),
            ]
        );
        let again = repair_user_path_entries(&entries.join(";"), &home_bin, &legacy, &lookup);
        assert_eq!(again, entries);
    }

    #[test]
    fn repair_windows_update_is_noop_off_windows_and_stages_launchers_and_path_on_windows() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("hermes");
        let executable = temporary.path().join("install").join("hermes.exe");
        fs::create_dir_all(&root).unwrap();
        let registry = MemoryRegistry::with_value(
            "Path",
            r"C:\Windows;C:\source\hermes-agent\bin",
            RegistryKind::ExpandSz,
        );
        let noop = repair_windows_update(&root, &executable, TargetOs::Linux, &registry);
        assert_eq!(noop, WindowsRepairReport::default());
        assert!(!root.join("bin").exists());

        // Point the legacy marker at this temp root's lexical child so the cross-platform path
        // normalization matches on the host filesystem.
        let root_text = root.display().to_string();
        let current_path = format!(
            r"C:\Windows;{}\bin;{}\hermes-agent\bin;{}\hermes-agent\venv\Scripts",
            root_text, root_text, root_text
        );
        registry.insert(
            "Path",
            &RegistryValue::new(current_path, RegistryKind::ExpandSz),
        );
        let report = repair_windows_update(&root, &executable, TargetOs::Windows, &registry);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(report.launchers_written.len(), 2);
        let hermes_cmd = fs::read_to_string(root.join("bin/hermes.cmd")).unwrap();
        assert!(hermes_cmd.contains("hermes.exe"), "{hermes_cmd}");
        assert!(hermes_cmd.contains(" %*"), "{hermes_cmd}");
        let acp_cmd = fs::read_to_string(root.join("bin/hermes-acp.cmd")).unwrap();
        assert!(acp_cmd.contains(" acp %*"), "{acp_cmd}");
        assert!(report.path_updated);
        let stored = registry.get("Path").unwrap();
        assert_eq!(stored.kind, RegistryKind::ExpandSz);
        let entries = split_windows_path(&stored.value);
        assert!(
            entries.iter().any(|entry| normalize_windows_path(entry)
                == normalize_windows_path(&root.join("bin").display().to_string())),
            "{entries:?}"
        );
        assert!(!stored.value.contains("hermes-agent"), "{}", stored.value);
        // Re-running is idempotent.
        let second = repair_windows_update(&root, &executable, TargetOs::Windows, &registry);
        assert!(second.launchers_written.is_empty());
        assert!(!second.path_updated);
        assert!(second.warnings.is_empty(), "{:?}", second.warnings);
    }
}

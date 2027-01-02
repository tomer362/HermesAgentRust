//! Profiles a plugin runs elsewhere: host services must not tick or serve them.
//!
//! Ports the marker read/write core of upstream `hermes_cli/profiles_run_elsewhere.py`. A marker
//! lives under `<hermes root>/profiles_run_elsewhere/<profile>.json` (never inside the profile
//! home, so the remote backend cannot remove it). The file's presence is the marker; its JSON body
//! only names the owning plugin (`{"plugin": ..., "since": ...}`) for operator messages, so an
//! unreadable or malformed marker still marks the profile. A marker folder this process is denied
//! (`PermissionDenied`) belongs to a backend running elsewhere and refuses nothing; any other
//! read error fails closed and refuses every profile under that root.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub const RUN_ELSEWHERE_DIRNAME: &str = "profiles_run_elsewhere";
const SUFFIX: &str = ".json";

/// Why this host must not run `profile`; `plugin` is `None` when the marker could not be read and
/// `folder_error` is set when the marker folder itself could not be listed (refuses every profile).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunElsewhere {
    pub profile: String,
    pub path: PathBuf,
    pub plugin: Option<String>,
    pub since: Option<String>,
    pub folder_error: Option<String>,
}

impl RunElsewhere {
    pub fn message(&self) -> String {
        if let Some(error) = &self.folder_error {
            return format!(
                "Hermes cannot read {} ({error}), so it cannot tell whether a plugin runs profile '{}' elsewhere. It does not run the profile on this host until it can read that folder.",
                self.path.parent().unwrap_or(&self.path).display(),
                self.profile
            );
        }
        match &self.plugin {
            None => format!(
                "Profile '{}' runs elsewhere: a plugin runs its backend (its marker {} could not be read), so Hermes does not run it on this host. Use the profile from the Hermes desktop app, or turn this off in the plugin (or delete the marker) to run it here.",
                self.profile,
                self.path.display()
            ),
            Some(plugin) => format!(
                "Profile '{}' runs elsewhere: the '{plugin}' plugin runs its backend, so Hermes does not run it on this host. Use the profile from the Hermes desktop app, or turn this off in the '{plugin}' plugin to run it here. If that plugin is no longer installed or no longer loads, deleting {} lets Hermes run the profile on this host again; do not delete it while the plugin still runs the profile.",
                self.profile,
                self.path.display()
            ),
        }
    }

    /// One line for commands that list env keys: values in a marked home are not read on this host.
    pub fn keys_note(&self) -> String {
        if let Some(error) = &self.folder_error {
            return format!(
                "Hermes cannot read {} ({error}), so it reads no profile's .env keys on this host: they show as not set here.",
                self.path.parent().unwrap_or(&self.path).display()
            );
        }
        let owner = match &self.plugin {
            Some(plugin) => format!("the '{plugin}' plugin runs"),
            None => "a plugin runs".to_owned(),
        };
        format!(
            "Profile '{}' runs elsewhere ({owner} its backend): Hermes does not read its .env keys on this host, so they show as not set here.",
            self.profile
        )
    }

    /// One line for backend listings: a backend of this home is not one to move to the gateway.
    pub fn backend_note(&self) -> String {
        if self.folder_error.is_some() {
            return format!(
                "Hermes cannot read {}, so it cannot tell whether a plugin runs profile '{}' elsewhere: it does not move this backend to the gateway on this host.",
                self.path.parent().unwrap_or(&self.path).display(),
                self.profile
            );
        }
        let owner = match &self.plugin {
            Some(plugin) => format!("the '{plugin}' plugin runs"),
            None => "a plugin runs".to_owned(),
        };
        format!(
            "Profile '{}' runs elsewhere ({owner} its backend): Hermes does not move this backend to the gateway on this host.",
            self.profile
        )
    }
}

/// The state root that owns the marker folder for `home` (the profile directory's parent
/// `profiles/` grandparent, otherwise the home itself, matching upstream's `root` parameter).
pub fn state_root_for_home(home: &Path) -> PathBuf {
    let Some(parent) = home.parent() else {
        return home.to_path_buf();
    };
    if parent.file_name().and_then(|name| name.to_str()) == Some("profiles")
        && let Some(root) = parent.parent()
        && !root.as_os_str().is_empty()
    {
        return root.to_path_buf();
    }
    home.to_path_buf()
}

pub fn run_elsewhere_dir(root: &Path) -> PathBuf {
    root.join(RUN_ELSEWHERE_DIRNAME)
}

fn is_profile_id(name: &str) -> bool {
    name == "default"
        || crate::profiles::normalize_name(name).is_ok_and(|normalized| normalized == name)
}

struct MarkerFolder {
    names: BTreeSet<String>,
    error: Option<String>,
}

fn read_folder(folder: &Path) -> MarkerFolder {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return MarkerFolder {
                names: BTreeSet::new(),
                error: None,
            };
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            // The marking plugin denies this folder to the backend it runs elsewhere; that
            // backend keeps running its own profile.
            return MarkerFolder {
                names: BTreeSet::new(),
                error: None,
            };
        }
        Err(error) => {
            return MarkerFolder {
                names: BTreeSet::new(),
                error: Some(error.to_string()),
            };
        }
    };
    let mut names = BTreeSet::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return MarkerFolder {
                names: BTreeSet::new(),
                error: Some("could not list marker folder entry".to_owned()),
            };
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(profile) = name.strip_suffix(SUFFIX) else {
            continue;
        };
        // Writers stage markers under dot-prefixed names; only `<valid id>.json` is a marker.
        if is_profile_id(profile) {
            names.insert(profile.to_owned());
        }
    }
    MarkerFolder { names, error: None }
}

fn read_entry(folder: &Path, profile: &str) -> RunElsewhere {
    let path = folder.join(format!("{profile}{SUFFIX}"));
    let Ok(text) = fs::read_to_string(&path) else {
        return RunElsewhere {
            profile: profile.to_owned(),
            path,
            plugin: None,
            since: None,
            folder_error: None,
        };
    };
    let parsed: Option<Value> = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok();
    let object = parsed.as_ref().and_then(Value::as_object);
    let plugin = object
        .and_then(|object| object.get("plugin"))
        .and_then(Value::as_str)
        .filter(|plugin| !plugin.trim().is_empty())
        .map(str::to_owned);
    let since = object
        .and_then(|object| object.get("since"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    RunElsewhere {
        profile: profile.to_owned(),
        path,
        plugin,
        since,
        folder_error: None,
    }
}

fn entry_in(listing: &MarkerFolder, folder: &Path, profile: &str) -> Option<RunElsewhere> {
    if let Some(error) = &listing.error {
        return Some(RunElsewhere {
            profile: profile.to_owned(),
            path: folder.join(format!("{profile}{SUFFIX}")),
            plugin: None,
            since: None,
            folder_error: Some(error.clone()),
        });
    }
    listing
        .names
        .contains(profile)
        .then(|| read_entry(folder, profile))
}

fn home_readings(home: &Path) -> Vec<(String, PathBuf)> {
    let mut spellings = vec![home.to_path_buf()];
    if let Ok(resolved) = home.canonicalize()
        && resolved != home
    {
        spellings.push(resolved);
    }
    let mut readings: Vec<(String, PathBuf)> = Vec::new();
    for path in spellings {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let named = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|parent| parent.to_str())
            .is_some_and(|parent| parent == "profiles")
            && name != "default"
            && is_profile_id(&name);
        let reading = if named {
            let root = path
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            (name, root)
        } else {
            ("default".to_owned(), path)
        };
        if !readings.contains(&reading) {
            readings.push(reading);
        }
    }
    readings
}

/// Why this host must not run the profile whose home is `home`, or `None` when it may.
///
/// The home is read both as written and resolved, so a symlink or alternate path to a marked
/// profile reaches its marker. A marker for another profile name of the same root whose home is
/// the same directory also covers it.
pub fn run_elsewhere_for_home(home: &Path) -> Option<RunElsewhere> {
    let readings = home_readings(home);
    let mut listings: Vec<(PathBuf, PathBuf, MarkerFolder)> = Vec::new();
    for (profile, root) in &readings {
        let folder = run_elsewhere_dir(root);
        let listing = read_folder(&folder);
        if let Some(entry) = entry_in(&listing, &folder, profile) {
            return Some(entry);
        }
        listings.push((root.clone(), folder, listing));
    }
    let target = home.canonicalize().ok()?;
    for (root, folder, listing) in &listings {
        for profile in &listing.names {
            let other = if profile == "default" {
                root.clone()
            } else {
                root.join("profiles").join(profile)
            };
            if other.canonicalize().ok().as_ref() == Some(&target) {
                return Some(read_entry(folder, profile));
            }
        }
    }
    None
}

/// `run_elsewhere_refusal` as a message, or `None` when the profile at `home` runs here.
pub fn run_elsewhere_refusal(home: &Path) -> Option<String> {
    run_elsewhere_for_home(home).map(|entry| entry.message())
}

/// `require_home_runs_here` upstream: fail when a plugin runs the profile at `home` elsewhere.
#[allow(clippy::result_large_err)] // matches the upstream error value type; callers only inspect it on refusal
pub fn require_home_runs_here(home: &Path) -> Result<(), RunElsewhere> {
    match run_elsewhere_for_home(home) {
        Some(entry) => Err(entry),
        None => Ok(()),
    }
}

/// `keys_note_for_this_home` upstream: the `.env` keys note for `home`, or `None` when it runs here.
pub fn keys_note_for_home(home: &Path) -> Option<String> {
    run_elsewhere_for_home(home).map(|entry| entry.keys_note())
}

/// `run_elsewhere_for_home(home).is_some()`: host features that start profile commands ask this.
pub fn home_runs_elsewhere(home: &Path) -> bool {
    run_elsewhere_for_home(home).is_some()
}

/// `profile_exists_here` upstream: whether this host may start work for `profile`: the profile
/// exists under `state_root` and no plugin runs its home elsewhere.
pub fn profile_exists_here(state_root: &Path, profile: &str) -> bool {
    let Ok(profiles) = crate::profiles::Profiles::at(state_root.to_path_buf()) else {
        return false;
    };
    profiles
        .show_details(profile)
        .is_ok_and(|details| !home_runs_elsewhere(&details.path))
}

/// Whether the existing profile `profile` under `state_root` is marked run elsewhere. Unknown
/// names are `false` so callers keep their own missing-profile handling.
pub fn profile_runs_elsewhere(state_root: &Path, profile: &str) -> bool {
    let Ok(profiles) = crate::profiles::Profiles::at(state_root.to_path_buf()) else {
        return false;
    };
    profiles
        .show_details(profile)
        .is_ok_and(|details| home_runs_elsewhere(&details.path))
}

/// Why this host must not run `profile` (a canonical profile id) under `root`, or `None`.
pub fn run_elsewhere(root: &Path, profile: &str) -> Option<RunElsewhere> {
    if !is_profile_id(profile) {
        return None;
    }
    let folder = run_elsewhere_dir(root);
    entry_in(&read_folder(&folder), &folder, profile)
}

/// `profiles` minus any whose home is marked as run elsewhere; an unreadable marker folder leaves
/// none (the host cannot tell which profiles it may run).
pub fn without_profiles_run_elsewhere(profiles: Vec<(String, PathBuf)>) -> Vec<(String, PathBuf)> {
    profiles
        .into_iter()
        .filter(|(_, home)| !home_runs_elsewhere(home))
        .collect()
}

fn require_plugin(plugin: &str) -> Result<String, String> {
    let plugin = plugin.trim();
    if plugin.is_empty() {
        return Err("plugin must be a non-empty plugin name".to_owned());
    }
    Ok(plugin.to_owned())
}

fn require_profile(profile: &str) -> Result<String, String> {
    let name = crate::profiles::normalize_name(profile).map_err(|error| error.to_string())?;
    if !is_profile_id(&name) {
        return Err(format!("'{profile}' is not a valid profile id"));
    }
    Ok(name)
}

/// Record that `plugin` runs `profile`'s backend elsewhere; keeps `since` for the same plugin and
/// refuses to overwrite another plugin's marker.
pub fn mark_profile_run_elsewhere(
    root: &Path,
    profile: &str,
    plugin: &str,
) -> Result<RunElsewhere, String> {
    let name = require_profile(profile)?;
    let plugin = require_plugin(plugin)?;
    let folder = run_elsewhere_dir(root);
    fs::create_dir_all(&folder).map_err(|error| format!("create marker folder: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&folder, fs::Permissions::from_mode(0o755));
    }
    let path = folder.join(format!("{name}{SUFFIX}"));
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let current = path
        .is_file()
        .then(|| read_entry(&folder, &name))
        .filter(|entry| {
            entry.plugin.is_some()
                || fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .is_some_and(|value| value.is_object())
        });
    if let Some(current) = &current
        && let Some(existing) = &current.plugin
        && existing != &plugin
    {
        return Err(format!(
            "profile '{name}' already runs elsewhere under the '{existing}' plugin"
        ));
    }
    let since = current
        .as_ref()
        .filter(|entry| entry.plugin.as_deref() == Some(plugin.as_str()))
        .and_then(|entry| entry.since.clone())
        .unwrap_or_else(|| now.clone());
    let payload = json!({"plugin": plugin, "since": since});
    if current.is_none() {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        match options.open(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(payload.to_string().as_bytes()) {
                    let _ = fs::remove_file(&path);
                    return Err(format!("write marker: {error}"));
                }
                return Ok(RunElsewhere {
                    profile: name,
                    path,
                    plugin: Some(plugin),
                    since: Some(since),
                    folder_error: None,
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let winner = read_entry(&folder, &name);
                if let Some(existing) = winner.plugin.as_deref()
                    && existing != plugin
                {
                    return Err(format!(
                        "profile '{name}' already runs elsewhere under the '{existing}' plugin"
                    ));
                }
                let since = winner
                    .plugin
                    .as_deref()
                    .filter(|existing| *existing == plugin)
                    .and_then(|_| winner.since.clone())
                    .unwrap_or(now);
                let payload = json!({"plugin": plugin, "since": since});
                fs::write(&path, payload.to_string())
                    .map_err(|error| format!("write marker: {error}"))?;
                return Ok(RunElsewhere {
                    profile: name,
                    path,
                    plugin: Some(plugin),
                    since: Some(since),
                    folder_error: None,
                });
            }
            Err(error) => return Err(format!("write marker: {error}")),
        }
    }
    fs::write(&path, payload.to_string()).map_err(|error| format!("write marker: {error}"))?;
    Ok(RunElsewhere {
        profile: name,
        path,
        plugin: Some(plugin),
        since: Some(since),
        folder_error: None,
    })
}

/// Remove `plugin`'s marker for `profile`; `Ok(false)` when no marker exists and `Err` when the
/// marker belongs to another plugin.
pub fn clear_profile_run_elsewhere(
    root: &Path,
    profile: &str,
    plugin: &str,
) -> Result<bool, String> {
    let name = require_profile(profile)?;
    let plugin = require_plugin(plugin)?;
    let folder = run_elsewhere_dir(root);
    let path = folder.join(format!("{name}{SUFFIX}"));
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("inspect marker: {error}")),
    }
    let current = read_entry(&folder, &name);
    if let Some(existing) = current.plugin.as_deref()
        && existing != plugin
    {
        return Err(format!(
            "profile '{name}' runs elsewhere under the '{existing}' plugin, not '{plugin}'"
        ));
    }
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("remove marker: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(root: &Path, name: &str) -> PathBuf {
        let home = if name == "default" {
            root.to_path_buf()
        } else {
            root.join("profiles").join(name)
        };
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("config.yaml"), "{}\n").unwrap();
        home
    }

    #[test]
    fn markers_round_trip_and_name_their_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ops = profile(root, "ops");
        profile(root, "dev");
        assert!(run_elsewhere_for_home(&ops).is_none());

        let entry = mark_profile_run_elsewhere(root, "Ops", "sandbox-plugin").unwrap();
        assert_eq!(entry.profile, "ops");
        assert_eq!(entry.plugin.as_deref(), Some("sandbox-plugin"));
        assert!(entry.since.as_deref().unwrap().ends_with('Z'));
        let path = root.join("profiles_run_elsewhere/ops.json");
        let data: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(data["plugin"], "sandbox-plugin");
        let marked = run_elsewhere_for_home(&ops).unwrap();
        assert_eq!(marked.plugin.as_deref(), Some("sandbox-plugin"));
        assert!(marked.message().contains("'sandbox-plugin'"));
        assert!(marked.keys_note().contains("runs elsewhere"));
        assert_eq!(
            run_elsewhere_refusal(&ops).as_deref(),
            Some(marked.message().as_str())
        );
        assert_eq!(run_elsewhere_refusal(&root.join("profiles/dev")), None);
        assert!(run_elsewhere_for_home(&root.join("profiles/dev")).is_none());

        // Same plugin keeps `since`; another plugin can neither take over nor clear it.
        assert_eq!(
            mark_profile_run_elsewhere(root, "ops", "sandbox-plugin")
                .unwrap()
                .since,
            entry.since
        );
        assert!(mark_profile_run_elsewhere(root, "ops", "other").is_err());
        assert!(clear_profile_run_elsewhere(root, "ops", "other").is_err());
        assert!(clear_profile_run_elsewhere(root, "ops", "sandbox-plugin").unwrap());
        assert!(!path.exists());
        assert!(run_elsewhere_for_home(&ops).is_none());
        assert!(!clear_profile_run_elsewhere(root, "ops", "sandbox-plugin").unwrap());
    }

    #[test]
    fn bad_ids_plugins_and_default_marker_are_handled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let default = profile(root, "default");
        assert!(mark_profile_run_elsewhere(root, "../evil", "p").is_err());
        assert!(mark_profile_run_elsewhere(root, "ops", " ").is_err());
        assert!(!root.join(RUN_ELSEWHERE_DIRNAME).exists());
        mark_profile_run_elsewhere(root, "default", "p").unwrap();
        assert_eq!(run_elsewhere_for_home(&default).unwrap().profile, "default");
        assert!(clear_profile_run_elsewhere(root, "default", "p").unwrap());
    }

    #[test]
    fn unreadable_marker_still_marks_and_temp_files_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ops = profile(root, "ops");
        let folder = root.join(RUN_ELSEWHERE_DIRNAME);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("ops.json"), "{not json").unwrap();
        fs::write(folder.join(".ops_abc.tmp"), "{}").unwrap();
        fs::write(folder.join("dev.json.bak"), "{}").unwrap();
        fs::write(folder.join("Not An Id.json"), "{}").unwrap();
        let entry = run_elsewhere_for_home(&ops).unwrap();
        assert!(entry.plugin.is_none());
        assert!(entry.message().contains("could not be read"));
        assert!(entry.message().contains("ops.json"));
        assert!(run_elsewhere(root, "dev").is_none());
        // A second name leading to the marked home is covered too.
        #[cfg(unix)]
        {
            let alias = root.join("profiles/alias");
            std::os::unix::fs::symlink(&ops, &alias).unwrap();
            assert!(run_elsewhere_for_home(&alias).is_some());
            assert!(home_runs_elsewhere(&alias));
        }
    }

    #[test]
    fn unreadable_marker_folder_refuses_every_profile() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ops = profile(root, "ops");
        profile(root, "dev");
        // A regular file where the marker folder belongs is an I/O error: fail closed.
        fs::write(root.join(RUN_ELSEWHERE_DIRNAME), "not a folder").unwrap();
        let entry = run_elsewhere_for_home(&ops).unwrap();
        assert!(entry.folder_error.is_some());
        assert!(entry.message().contains("cannot tell"));
        assert!(entry.keys_note().contains("reads no profile's .env keys"));
        let homes = vec![
            ("default".to_owned(), root.to_path_buf()),
            ("ops".to_owned(), ops.clone()),
        ];
        assert!(without_profiles_run_elsewhere(homes).is_empty());
    }

    #[test]
    fn backend_and_keys_notes_and_profile_exists_here() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ops = profile(root, "ops");
        profile(root, "dev");

        let named = mark_profile_run_elsewhere(root, "ops", "sandbox-plugin").unwrap();
        assert_eq!(
            named.backend_note(),
            "Profile 'ops' runs elsewhere (the 'sandbox-plugin' plugin runs its backend): Hermes does not move this backend to the gateway on this host."
        );
        assert_eq!(
            keys_note_for_home(&ops).as_deref(),
            Some(named.keys_note().as_str())
        );
        assert_eq!(keys_note_for_home(&root.join("profiles/dev")), None);
        assert!(require_home_runs_here(&ops).is_err());
        assert!(require_home_runs_here(&root.join("profiles/dev")).is_ok());
        assert!(!profile_exists_here(root, "ops"));
        assert!(profile_exists_here(root, "dev"));
        assert!(!profile_exists_here(root, "missing"));

        let path = named.path.clone();
        fs::write(&path, "{not json").unwrap();
        let unread = run_elsewhere_for_home(&ops).unwrap();
        assert!(unread.plugin.is_none());
        assert_eq!(
            unread.backend_note(),
            "Profile 'ops' runs elsewhere (a plugin runs its backend): Hermes does not move this backend to the gateway on this host."
        );
        assert!(!profile_exists_here(root, "ops"));

        fs::remove_file(&path).unwrap();
        let folder = root.join(RUN_ELSEWHERE_DIRNAME);
        fs::remove_dir(&folder).unwrap();
        fs::write(&folder, "not a folder").unwrap();
        let cannot_tell = run_elsewhere_for_home(&ops).unwrap();
        assert!(cannot_tell.folder_error.is_some());
        assert_eq!(
            cannot_tell.backend_note(),
            format!(
                "Hermes cannot read {}, so it cannot tell whether a plugin runs profile 'ops' elsewhere: it does not move this backend to the gateway on this host.",
                folder.display()
            )
        );
        assert!(!profile_exists_here(root, "ops"));
        assert!(!profile_exists_here(root, "dev"));
        assert_eq!(state_root_for_home(&ops), root);
        assert_eq!(state_root_for_home(root), root);
    }

    #[test]
    fn roster_filter_keeps_unmarked_profiles_and_drops_marked_homes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ops = profile(root, "ops");
        let dev = profile(root, "dev");
        mark_profile_run_elsewhere(root, "ops", "sandbox-plugin").unwrap();
        let homes = vec![
            ("default".to_owned(), root.to_path_buf()),
            ("ops".to_owned(), ops),
            ("dev".to_owned(), dev.clone()),
        ];
        let kept = without_profiles_run_elsewhere(homes);
        let names: Vec<&str> = kept.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, vec!["default", "dev"]);
        assert_eq!(kept[1].1, dev);
    }
}

//! Uninstall cleanup for artifacts outside the profile home: shell rc PATH entries, wrapper
//! scripts, node/npm/npx symlinks, profile alias wrappers, XDG cache/data directories, macOS
//! Library app leftovers and injectable Windows User PATH/env/launcher cleanup. Ports the bounded
//! POSIX/Windows slice of upstream `hermes_cli/uninstall.py`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::gateway_service::paths::TargetOs;
use crate::uninstall_windows::{self, WindowsCleanupPlan};
#[cfg(test)]
use crate::windows_env::RegExeStore;
use crate::windows_env::RegistryStore;
use hermes_config::profile_alias;

/// Everything the cleanup pass would remove outside the selected home.
#[derive(Debug, Default)]
pub struct CleanupPlan {
    pub shell_configs: Vec<PathBuf>,
    pub wrappers: Vec<PathBuf>,
    pub node_symlinks: Vec<PathBuf>,
    pub profile_aliases: Vec<String>,
    pub removable: Vec<PathBuf>,
    pub preserved: Vec<PathBuf>,
    pub windows: WindowsCleanupPlan,
}

impl CleanupPlan {
    pub fn is_empty(&self) -> bool {
        self.shell_configs.is_empty()
            && self.wrappers.is_empty()
            && self.node_symlinks.is_empty()
            && self.profile_aliases.is_empty()
            && self.removable.is_empty()
            && self.preserved.is_empty()
            && self.windows.is_empty()
    }
}

pub fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|home| !home.as_os_str().is_empty())
}

fn is_our_wrapper(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let head: String = String::from_utf8_lossy(&bytes[..bytes.len().min(8192)]).into_owned();
    let head = head.trim_start_matches('\u{feff}');
    head.contains("hermes_cli") || head.contains("hermes-agent") || head.contains("hermes -p")
}

fn wrapper_candidates(home: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for name in ["hermes", "hermes-acp", "hermes-agent"] {
        paths.push(home.join(".local").join("bin").join(name));
        paths.push(PathBuf::from("/usr/local/bin").join(name));
    }
    paths
}

/// `remove_path_from_shell_configs` rewrite rule: `Some(new_text)` when lines were removed.
pub fn strip_hermes_path_lines(text: &str) -> Option<String> {
    let mut new_lines = Vec::new();
    let mut skip_next = false;
    for line in text.split('\n') {
        if line.contains("# Hermes Agent") || line.contains("# hermes-agent") {
            skip_next = true;
            continue;
        }
        if skip_next && line.contains("PATH") {
            skip_next = false;
            continue;
        }
        skip_next = false;
        let lower = line.to_lowercase();
        if lower.contains("hermes") && (line.contains("PATH=") || lower.contains("path=")) {
            continue;
        }
        new_lines.push(line);
    }
    let mut new_content = new_lines.join("\n");
    while new_content.contains("\n\n\n") {
        new_content = new_content.replace("\n\n\n", "\n\n");
    }
    (new_content != text).then_some(new_content)
}

fn shell_config_candidates(home: &Path) -> Vec<PathBuf> {
    [
        ".bashrc",
        ".bash_profile",
        ".profile",
        ".zshrc",
        ".zprofile",
    ]
    .iter()
    .map(|name| home.join(name))
    .filter(|path| path.is_file())
    .collect()
}

fn node_symlinks(home: &Path, state_root: &Path) -> Vec<PathBuf> {
    let Some(node_dir) = fs::canonicalize(state_root.join("node")).ok() else {
        return Vec::new();
    };
    let mut directories = vec![home.join(".local").join("bin")];
    if cfg!(target_os = "linux") {
        directories.push(PathBuf::from("/usr/local/bin"));
    }
    let mut removed = Vec::new();
    for directory in directories {
        for name in ["node", "npm", "npx"] {
            let link = directory.join(name);
            let Ok(metadata) = fs::symlink_metadata(&link) else {
                continue;
            };
            if !metadata.file_type().is_symlink() {
                continue;
            }
            let Ok(target) = fs::canonicalize(&link) else {
                continue;
            };
            if target == node_dir || target.starts_with(&node_dir) {
                removed.push(link);
            }
        }
    }
    removed
}

fn xdg_leftovers(home: &Path, full: bool) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let cache = home.join(".cache").join("hermes");
    let data = home.join(".local").join("share").join("hermes");
    let mut removable = Vec::new();
    let mut preserved = Vec::new();
    if cache.exists() || cache.is_symlink() {
        removable.push(cache);
    }
    if data.exists() || data.is_symlink() {
        if full {
            removable.push(data);
        } else {
            preserved.push(data);
        }
    }
    (removable, preserved)
}

fn macos_library_leftovers(home: &Path) -> Vec<PathBuf> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    let mut targets = Vec::new();
    let library = home.join("Library");
    for parent in [
        "Caches",
        "Logs",
        "WebKit",
        "HTTPStorages",
        "Saved Application State",
    ] {
        let parent_dir = library.join(parent);
        let Ok(entries) = fs::read_dir(&parent_dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.to_lowercase().contains("hermes"))
            {
                targets.push(path);
            }
        }
    }
    targets
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn profiles_to_remove(state_root: &Path, home: &Path, remove_profiles: bool) -> Vec<String> {
    if !same_path(state_root, home) {
        if let Some(parent) = home.parent()
            && parent
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "profiles")
            && parent
                .parent()
                .is_some_and(|root| same_path(root, state_root))
            && let Some(name) = home.file_name().and_then(|name| name.to_str())
        {
            return vec![name.to_owned()];
        }
        return Vec::new();
    }
    if !remove_profiles {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(state_root.join("profiles")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .filter(|name| {
            profile_alias::find_alias_for_profile(name).is_some()
                || profile_alias::wrapper_path(name).is_ok_and(|path| path.exists())
        })
        .collect();
    names.sort();
    names
}

/// Build the cleanup plan for a non-data uninstall (`full` removes XDG data too).
#[cfg(test)]
pub fn plan(
    user_home: &Path,
    state_root: &Path,
    home: &Path,
    full: bool,
    remove_profiles: bool,
) -> CleanupPlan {
    plan_with(
        user_home,
        state_root,
        home,
        full,
        remove_profiles,
        TargetOs::detect(),
        &RegExeStore,
    )
}

/// Build the cleanup plan for an injected platform/registry (tests can plan Windows cleanup on
/// any host with a fake registry store).
pub fn plan_with(
    user_home: &Path,
    state_root: &Path,
    home: &Path,
    full: bool,
    remove_profiles: bool,
    platform: TargetOs,
    registry: &dyn RegistryStore,
) -> CleanupPlan {
    let mut plan = CleanupPlan::default();
    for config in shell_config_candidates(user_home) {
        if let Ok(text) = fs::read_to_string(&config)
            && strip_hermes_path_lines(&text).is_some()
        {
            plan.shell_configs.push(config);
        }
    }
    for wrapper in wrapper_candidates(user_home) {
        if wrapper.is_file() && is_our_wrapper(&wrapper) {
            plan.wrappers.push(wrapper);
        }
    }
    plan.node_symlinks = node_symlinks(user_home, state_root);
    plan.profile_aliases = profiles_to_remove(state_root, home, remove_profiles);
    let (mut removable, preserved) = xdg_leftovers(user_home, full);
    removable.extend(macos_library_leftovers(user_home));
    plan.removable = removable;
    plan.preserved = preserved;
    if platform == TargetOs::Windows {
        match uninstall_windows::plan(state_root, home, full, remove_profiles, platform, registry) {
            Ok(windows) => plan.windows = windows,
            Err(error) => println!("\u{26a0} Could not plan Windows cleanup: {error:#}"),
        }
    }
    plan
}

fn write_atomic_preserving_mode(path: &Path, content: &str) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mode = fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions());
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("stage {}", path.display()))?;
    temporary.write_all(content.as_bytes())?;
    temporary.as_file().sync_all()?;
    if let Some(permissions) = mode {
        let _ = temporary.as_file().set_permissions(permissions);
    }
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

#[cfg(windows)]
fn is_windows_reparse_dir(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_windows_reparse_dir(_metadata: &fs::Metadata) -> bool {
    false
}

#[allow(clippy::permissions_set_readonly_false)] // Windows readonly bit clearing; Unix uses chmod above.
fn clear_readonly_tree(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        return;
    }
    if metadata.is_dir() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = metadata.permissions();
            permissions.set_mode(permissions.mode() | 0o700);
            let _ = fs::set_permissions(path, permissions);
        }
        #[cfg(not(unix))]
        {
            let mut permissions = metadata.permissions();
            if permissions.readonly() {
                permissions.set_readonly(false);
                let _ = fs::set_permissions(path, permissions);
            }
        }
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                clear_readonly_tree(&entry.path());
            }
        }
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = metadata.permissions();
            permissions.set_mode(permissions.mode() | 0o600);
            let _ = fs::set_permissions(path, permissions);
        }
        #[cfg(not(unix))]
        {
            if metadata.permissions().readonly() {
                let mut permissions = metadata.permissions();
                permissions.set_readonly(false);
                let _ = fs::set_permissions(path, permissions);
            }
        }
    }
}

fn remove_path_once(path: &Path, metadata: &fs::Metadata) -> std::io::Result<()> {
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        match fs::remove_file(path) {
            #[cfg(windows)]
            Err(_) if metadata.is_dir() => fs::remove_dir(path),
            result => result,
        }
    } else if is_windows_reparse_dir(metadata) {
        fs::remove_dir(path)
    } else {
        fs::remove_dir_all(path)
    }
}

/// Remove a path tree, clearing read-only bits (Git objects, Windows installs) and never
/// traversing symlinks/junctions. Returns `Ok(false)` when the path was already absent.
pub fn remove_path_force(path: &Path) -> std::io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match remove_path_once(path, &metadata) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            clear_readonly_tree(path);
            remove_path_once(path, &metadata)?;
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

fn remove_path_or_tree(path: &Path) -> bool {
    remove_path_force(path).unwrap_or(false)
}

/// Execute the cleanup plan, printing one line per removed artifact; returns removed count.
#[cfg(test)]
pub fn execute(plan: &CleanupPlan) -> usize {
    execute_with(plan, TargetOs::detect(), &RegExeStore)
}

/// Execute with an injected platform/registry.
pub fn execute_with(plan: &CleanupPlan, platform: TargetOs, registry: &dyn RegistryStore) -> usize {
    let mut removed = 0usize;
    for config in &plan.shell_configs {
        match fs::read_to_string(config) {
            Ok(text) => {
                if let Some(cleaned) = strip_hermes_path_lines(&text) {
                    match write_atomic_preserving_mode(config, &cleaned) {
                        Ok(()) => {
                            println!("\u{2713} Updated {}", config.display());
                            removed += 1;
                        }
                        Err(error) => {
                            println!("\u{26a0} Could not update {}: {error:#}", config.display())
                        }
                    }
                }
            }
            Err(error) => println!("\u{26a0} Could not update {}: {error}", config.display()),
        }
    }
    for wrapper in &plan.wrappers {
        if fs::remove_file(wrapper).is_ok() {
            println!("\u{2713} Removed {}", wrapper.display());
            removed += 1;
        }
    }
    for link in &plan.node_symlinks {
        if fs::remove_file(link).is_ok() {
            println!("\u{2713} Removed {}", link.display());
            removed += 1;
        }
    }
    for alias in &plan.profile_aliases {
        if profile_alias::remove_wrapper_script(alias) {
            if let Ok(path) = profile_alias::wrapper_path(alias) {
                println!("\u{2713} Removed alias {}", path.display());
            }
            removed += 1;
        }
    }
    for path in &plan.removable {
        if remove_path_or_tree(path) {
            println!("\u{2713} Removed {}", path.display());
            removed += 1;
        }
    }
    removed += uninstall_windows::execute(&plan.windows, platform, registry);
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_config_strip_removes_hermes_path_lines_and_keeps_user_lines() {
        let input = "export FOO=1\n# Hermes Agent\nexport PATH=\"$HOME/.local/bin:$PATH\"\nexport PATH=\"$HOME/.hermes/bin:$PATH\"\nexport BAR=2\n";
        let output = strip_hermes_path_lines(input).unwrap();
        assert!(!output.contains("Hermes Agent"), "{output}");
        assert!(!output.contains(".local/bin"), "{output}");
        assert!(!output.contains(".hermes/bin"), "{output}");
        assert!(output.contains("export FOO=1"), "{output}");
        assert!(output.contains("export BAR=2"), "{output}");
        assert_eq!(strip_hermes_path_lines(&output), None);
    }

    #[test]
    fn plan_and_execute_clean_cache_wrapper_and_shell_entries() {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path().join("user-home");
        let state = temporary.path().join("state");
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        fs::create_dir_all(home.join(".cache/hermes")).unwrap();
        fs::create_dir_all(home.join(".local/share/hermes")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::write(
            home.join(".bashrc"),
            "# Hermes Agent\nexport PATH=\"$HOME/.local/bin:$PATH\"\nexport KEEP=1\n",
        )
        .unwrap();
        fs::write(
            home.join(".local/bin/hermes"),
            "#!/bin/sh\nexec python -m hermes_cli.main \"$@\"\n",
        )
        .unwrap();

        let first_plan = plan(&home, &state, &state, true, true);
        assert_eq!(first_plan.wrappers.len(), 1);
        assert_eq!(first_plan.removable.len(), 2);
        assert!(first_plan.preserved.is_empty());
        assert_eq!(execute(&first_plan), 4);
        assert!(!home.join(".local/bin/hermes").exists());
        assert!(
            !fs::read_to_string(home.join(".bashrc"))
                .unwrap()
                .contains("PATH")
        );
        assert!(
            fs::read_to_string(home.join(".bashrc"))
                .unwrap()
                .contains("KEEP=1")
        );
        assert!(!home.join(".cache/hermes").exists());
        assert!(!home.join(".local/share/hermes").exists());

        fs::create_dir_all(home.join(".cache/hermes")).unwrap();
        fs::create_dir_all(home.join(".local/share/hermes")).unwrap();
        let keep_plan = plan(&home, &state, &state, false, false);
        assert_eq!(keep_plan.preserved.len(), 1);
        assert!(keep_plan.preserved[0].exists());
    }

    #[cfg(unix)]
    #[test]
    fn force_remove_clears_readonly_bits_and_unlinks_symlinks_without_touching_targets() {
        use std::os::unix::fs::PermissionsExt;
        let temporary = tempfile::tempdir().unwrap();
        let tree = temporary.path().join("readonly-tree");
        fs::create_dir_all(tree.join("nested")).unwrap();
        fs::write(tree.join("nested/file.txt"), "locked").unwrap();
        fs::set_permissions(
            tree.join("nested/file.txt"),
            fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        fs::set_permissions(tree.join("nested"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&tree, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(remove_path_force(&tree).unwrap());
        assert!(!tree.exists());

        let target = temporary.path().join("real-target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("precious.txt"), "keep").unwrap();
        let link = temporary.path().join("linked-dir");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(remove_path_force(&link).unwrap());
        assert!(!link.exists());
        assert!(target.join("precious.txt").is_file());
        assert!(!remove_path_force(&temporary.path().join("missing")).unwrap());
    }
}

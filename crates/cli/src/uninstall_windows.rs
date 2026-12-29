//! Windows-specific uninstall cleanup: User PATH/env registry values, managed bin launchers and
//! installer-created portable tooling directories.
//!
//! Ports the bounded Windows slice of upstream `hermes_cli/uninstall.py` through the injectable
//! [`RegistryStore`] in [`crate::windows_env`]. Registry edits preserve raw `%VARS%` and value
//! type; launcher cleanup is limited to the managed `<default-root>/bin` directory.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::gateway_service::paths::TargetOs;
use crate::windows_env::{
    RegistryStore, RegistryValue, managed_bin_launcher_dir, plan_user_path_cleanup,
    present_hermes_env_vars,
};

/// Registry and launcher cleanup planned for a Windows uninstall (dry-run prints it, execute
/// applies it).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowsCleanupPlan {
    pub removed_path_entries: Vec<String>,
    pub path_rewrite: Option<RegistryValue>,
    pub env_vars_removed: Vec<String>,
    pub launcher_dir: Option<PathBuf>,
}

impl WindowsCleanupPlan {
    pub fn is_empty(&self) -> bool {
        self.removed_path_entries.is_empty()
            && self.env_vars_removed.is_empty()
            && self.launcher_dir.is_none()
    }
}

/// Installer-created Windows tooling directories under the Hermes home (not user data; removed in
/// keep-data mode too, matching upstream `remove_portable_tooling_windows`).
pub fn portable_tooling_dirs(home: &Path, platform: TargetOs) -> Vec<PathBuf> {
    if platform != TargetOs::Windows {
        return Vec::new();
    }
    ["git", "node", "gateway-service"]
        .iter()
        .map(|name| home.join(name))
        .filter(|path| path.exists() || path.is_symlink())
        .collect()
}

/// Build the Windows registry/launcher cleanup plan. Does not mutate anything.
pub fn plan(
    root: &Path,
    home: &Path,
    full: bool,
    remove_profiles: bool,
    platform: TargetOs,
    registry: &dyn RegistryStore,
) -> Result<WindowsCleanupPlan> {
    if platform != TargetOs::Windows {
        return Ok(WindowsCleanupPlan::default());
    }
    let is_default = fs_same_path(root, home);
    let include_managed_bin = full && is_default;
    let lookup = |name: &str| std::env::var(name).ok();
    let path_cleanup = plan_user_path_cleanup(registry, root, include_managed_bin, &lookup)
        .context("plan Windows User PATH cleanup")?;
    let env_vars_removed =
        present_hermes_env_vars(registry).context("read Hermes Windows environment variables")?;
    let launcher_dir = managed_bin_launcher_dir(root, platform);
    let _ = remove_profiles;
    Ok(WindowsCleanupPlan {
        removed_path_entries: path_cleanup.removed,
        path_rewrite: path_cleanup.rewrite,
        env_vars_removed,
        launcher_dir,
    })
}

fn fs_same_path(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Execute the planned registry/env/launcher cleanup; returns removed/updated artifact count.
pub fn execute(
    plan: &WindowsCleanupPlan,
    platform: TargetOs,
    registry: &dyn RegistryStore,
) -> usize {
    if platform != TargetOs::Windows || plan.is_empty() {
        return 0;
    }
    let mut changed = 0usize;
    if let Some(rewrite) = &plan.path_rewrite {
        match registry.write("Path", rewrite) {
            Ok(()) => {
                println!("\u{2713} Removed Hermes-owned Windows User PATH entries");
                for entry in &plan.removed_path_entries {
                    println!("  - {entry}");
                }
                changed += 1;
            }
            Err(error) => println!("\u{26a0} Could not edit User PATH in registry: {error:#}"),
        }
    }
    for name in &plan.env_vars_removed {
        match registry.delete(name) {
            Ok(true) => {
                println!("\u{2713} Removed User env var: {name}");
                changed += 1;
            }
            Ok(false) => {}
            Err(error) => println!("\u{26a0} Could not delete {name} from User env: {error:#}"),
        }
    }
    if let Some(bin_dir) = &plan.launcher_dir {
        let removed = crate::windows_env::remove_managed_bin_launchers(bin_dir);
        for path in &removed {
            println!("\u{2713} Removed {}", path.display());
        }
        changed += removed.len();
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows_env::{
        MemoryRegistry, RegistryKind, normalize_windows_path, split_windows_path,
    };
    use std::fs;

    #[test]
    fn plan_and_execute_strip_user_path_env_vars_and_launchers_preserving_kind() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("hermes");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/hermes.cmd"), "@echo off\r\n").unwrap();
        fs::write(root.join("bin/hermes-acp.cmd"), "@echo off\r\n").unwrap();
        let root_text = root.display().to_string();
        let registry = MemoryRegistry::with_value(
            "Path",
            &format!(
                r"C:\Windows;{}\hermes-agent\bin;{}\git\cmd;{}\bin;%UNKNOWN%\x",
                root_text, root_text, root_text
            ),
            RegistryKind::ExpandSz,
        );
        registry.insert(
            "HERMES_HOME",
            &RegistryValue::new(&root_text, RegistryKind::Sz),
        );
        registry.insert(
            "HERMES_GIT_BASH_PATH",
            &RegistryValue::new(r"C:\git\bash.exe", RegistryKind::Sz),
        );
        registry.insert("KEEP_ME", &RegistryValue::new("1", RegistryKind::Sz));

        let dry = plan(&root, &root, true, false, TargetOs::Windows, &registry).unwrap();
        assert_eq!(dry.removed_path_entries.len(), 3);
        assert_eq!(dry.env_vars_removed.len(), 2);
        assert_eq!(
            dry.launcher_dir.as_deref(),
            Some(root.join("bin").as_path())
        );
        assert!(root.join("bin/hermes.cmd").is_file());

        let changed = execute(&dry, TargetOs::Windows, &registry);
        assert!(changed >= 5, "{changed}");
        assert!(!root.join("bin").exists());
        assert!(registry.get("HERMES_HOME").is_none());
        assert!(registry.get("HERMES_GIT_BASH_PATH").is_none());
        assert!(registry.get("KEEP_ME").is_some());
        let path = registry.get("Path").unwrap();
        assert_eq!(path.kind, RegistryKind::ExpandSz);
        let entries = split_windows_path(&path.value);
        assert!(entries.contains(&r"C:\Windows".to_owned()), "{entries:?}");
        assert!(entries.contains(&r"%UNKNOWN%\x".to_owned()), "{entries:?}");
        for entry in &entries {
            let key = normalize_windows_path(entry);
            assert!(!key.contains("hermes"), "{entries:?}");
        }

        // Keep-data mode preserves the managed bin dir and its PATH entry, but still sweeps
        // Hermes-agent/git/node/venv entries and env vars.
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/hermes.cmd"), "@echo off\r\n").unwrap();
        registry.insert(
            "Path",
            &RegistryValue::new(
                format!(r"C:\Windows;{}\bin;{}\git\cmd", root_text, root_text),
                RegistryKind::ExpandSz,
            ),
        );
        registry.insert(
            "HERMES_HOME",
            &RegistryValue::new(&root_text, RegistryKind::Sz),
        );
        let keep = plan(&root, &root, false, false, TargetOs::Windows, &registry).unwrap();
        assert_eq!(keep.removed_path_entries.len(), 1);
        let changed = execute(&keep, TargetOs::Windows, &registry);
        assert_eq!(changed, 3); // PATH rewrite + env var + launcher file
        // Launch copies always go with the code; keep-data preserves only the User PATH entry.
        assert!(!root.join("bin/hermes.cmd").exists());
        assert!(
            registry
                .get("Path")
                .unwrap()
                .value
                .contains(&format!(r"{}\bin", root_text))
        );
    }

    #[test]
    fn non_windows_plan_is_empty_and_portable_dirs_only_match_windows() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("hermes");
        fs::create_dir_all(root.join("git")).unwrap();
        fs::create_dir_all(root.join("node")).unwrap();
        fs::create_dir_all(root.join("gateway-service")).unwrap();
        assert_eq!(
            portable_tooling_dirs(&root, TargetOs::Linux),
            Vec::<PathBuf>::new()
        );
        let dirs = portable_tooling_dirs(&root, TargetOs::Windows);
        assert_eq!(dirs.len(), 3);
        let registry = MemoryRegistry::default();
        let planned = plan(&root, &root, true, false, TargetOs::Linux, &registry).unwrap();
        assert!(planned.is_empty());
        assert_eq!(execute(&planned, TargetOs::Linux, &registry), 0);
    }
}

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use tempfile::NamedTempFile;

pub use crate::profile_config::{
    AGENTS_FILE, CONFIG_MARKER, ENV_FILE, SOUL_FILE, read_config, read_soul, set_approval_mode,
    set_config_value, unset_config_value,
};

pub(crate) const DEFAULT: &str = "default";
const ACTIVE_MARKER: &str = "active_profile";

/// Upstream `_PROFILE_IDENTITY_MARKERS`: a directory is a profile when it carries at least one of
/// these regular files (legacy profiles created before `config.yaml` existed still list/resolve).
const IDENTITY_MARKERS: [&str; 6] = [
    CONFIG_MARKER,
    ENV_FILE,
    SOUL_FILE,
    "profile.yaml",
    "auth.json",
    "state.db",
];

pub fn normalize_name(name: &str) -> Result<String> {
    normalize(name)
}

pub struct Profiles {
    pub(crate) root: PathBuf,
    pub(crate) pinned: Option<String>,
    pub(crate) lifecycle_hook: Option<Arc<dyn crate::profile_memory_config::ProfileLifecycleHook>>,
    pub(crate) keychain: Option<Arc<dyn crate::vault::KeychainBackend>>,
}

pub struct ProfileShowDetails {
    pub name: String,
    pub path: PathBuf,
    pub has_env: bool,
    pub has_soul: bool,
}

impl Profiles {
    pub fn state_root(&self) -> &Path {
        &self.root
    }

    /// Attach a best-effort provider lifecycle observer (called after publish/rename).
    pub fn with_lifecycle_hook(
        mut self,
        hook: Arc<dyn crate::profile_memory_config::ProfileLifecycleHook>,
    ) -> Self {
        self.lifecycle_hook = Some(hook);
        self
    }

    /// Use an explicit keychain backend for clone key adoption (tests and embedders).
    pub fn with_keychain_backend(
        mut self,
        keychain: Arc<dyn crate::vault::KeychainBackend>,
    ) -> Self {
        self.keychain = Some(keychain);
        self
    }

    pub(crate) fn notify_profile_created(&self, profile_name: &str, profile_dir: &Path) {
        let Some(hook) = self.lifecycle_hook.as_ref() else {
            return;
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hook.on_profile_created(profile_name, profile_dir);
        }));
    }

    pub(crate) fn notify_profile_renamed(
        &self,
        old_name: &str,
        new_name: &str,
        profile_dir: &Path,
    ) {
        let Some(hook) = self.lifecycle_hook.as_ref() else {
            return;
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hook.on_profile_renamed(old_name, new_name, profile_dir);
        }));
    }

    /// The sticky active profile name (`default` when no marker is present).
    pub fn active_name(&self) -> Result<String> {
        self.active()
    }

    pub fn at(launch: PathBuf) -> Result<Self> {
        if let Some(parent) = launch.parent()
            && parent.file_name().is_some_and(|name| name == "profiles")
            && let Some(root) = parent.parent()
        {
            let raw = launch
                .file_name()
                .and_then(|name| name.to_str())
                .context("invalid launch profile directory")?;
            let name = normalize(raw)?;
            ensure!(
                name == raw && name != DEFAULT,
                "invalid launch profile directory"
            );
            return Ok(Self {
                root: if root.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    root.to_path_buf()
                },
                pinned: Some(name),
                lifecycle_hook: None,
                keychain: None,
            });
        }
        Ok(Self {
            root: launch,
            pinned: None,
            lifecycle_hook: None,
            keychain: None,
        })
    }

    pub fn select(&self, explicit: Option<&str>) -> Result<PathBuf> {
        let root = if let Some(name) = explicit.or(self.pinned.as_deref()) {
            self.resolve(&normalize(name)?)?
        } else {
            self.resolve(&self.active()?)?
        };
        crate::credentials::activate(&root);
        Ok(root)
    }

    pub fn show_details(&self, name: &str) -> Result<ProfileShowDetails> {
        let name = normalize(name)?;
        let path = self.resolve(&name)?;
        Ok(ProfileShowDetails {
            name,
            has_env: regular_file(&path.join(".env")),
            has_soul: regular_file(&path.join("SOUL.md")),
            path,
        })
    }

    pub fn create(&self, name: &str) -> Result<PathBuf> {
        self.create_with(name, &crate::profile_create::CreateOptions::default())
    }

    pub fn set_active(&self, name: &str) -> Result<()> {
        let name = normalize(name)?;
        self.resolve(&name)?;
        fs::create_dir_all(&self.root)?;
        let marker = self.root.join(ACTIVE_MARKER);
        if name == DEFAULT {
            match fs::remove_file(marker) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        } else {
            let mut tmp = NamedTempFile::new_in(&self.root)?;
            writeln!(tmp, "{name}")?;
            tmp.persist(marker).context("replace active profile")?;
        }
        Ok(())
    }

    pub fn list(&self, explicit: Option<&str>) -> Result<Vec<(String, bool)>> {
        let active = if let Some(name) = explicit.or(self.pinned.as_deref()) {
            let name = normalize(name)?;
            self.resolve(&name)?;
            name
        } else {
            self.active()?
        };
        let mut names = vec![DEFAULT.to_owned()];
        if self.root.join("profiles").try_exists()? {
            for entry in fs::read_dir(self.named_base()?)? {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if name != DEFAULT
                    && normalize(&name).is_ok_and(|normalized| normalized == name)
                    && entry.file_type()?.is_dir()
                    && has_profile_identity(&entry.path())
                {
                    names.push(name);
                }
            }
        }
        let active = if names.contains(&active) {
            active
        } else {
            writeln!(
                io::stderr().lock(),
                "Warning: saved profile '{active}' is unavailable. Listing from default."
            )?;
            DEFAULT.to_owned()
        };
        names[1..].sort_unstable();
        Ok(names
            .into_iter()
            .map(|name| {
                let selected = name == active;
                (name, selected)
            })
            .collect())
    }

    pub(crate) fn active(&self) -> Result<String> {
        let marker = self.root.join(ACTIVE_MARKER);
        match fs::symlink_metadata(&marker) {
            Ok(metadata) => ensure!(
                metadata.file_type().is_file(),
                "active profile marker must be a regular file"
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(DEFAULT.to_owned()),
            Err(error) => return Err(error).context("inspect active profile"),
        }
        let value = match fs::read_to_string(marker) {
            Ok(value) => value,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) =>
            {
                return Ok(DEFAULT.to_owned());
            }
            Err(error) => return Err(error).context("read active profile"),
        };
        let value = value.trim_start_matches('\u{feff}').trim();
        if value.is_empty() {
            Ok(DEFAULT.to_owned())
        } else {
            normalize(value).context("invalid active profile")
        }
    }

    pub(crate) fn named_base(&self) -> Result<PathBuf> {
        let root = fs::canonicalize(&self.root)?;
        let expected = root.join("profiles");
        let resolved = fs::canonicalize(&expected)?;
        ensure!(
            resolved == expected,
            "profiles directory must stay inside the state root"
        );
        Ok(resolved)
    }

    pub(crate) fn resolve(&self, name: &str) -> Result<PathBuf> {
        if name == DEFAULT {
            return Ok(self.root.clone());
        }
        let missing = || {
            format!("profile {name} is unavailable. Create it with hermes profile create {name}")
        };
        let expected = self.named_base().with_context(missing)?.join(name);
        let resolved = fs::canonicalize(&expected).with_context(missing)?;
        ensure!(
            resolved == expected && resolved.is_dir() && has_profile_identity(&resolved),
            "{}",
            missing()
        );
        Ok(resolved)
    }

    /// Repair stale staging directories and identity files across named profiles (or one named
    /// profile). Returns what changed; default is never modified.
    pub fn repair(&self, name: Option<&str>) -> Result<RepairReport> {
        let mut report = RepairReport::default();
        let profiles_dir = self.root.join("profiles");
        if !profiles_dir.try_exists()? {
            return Ok(report);
        }
        let base = self.named_base()?;
        let mut targets: Vec<(String, PathBuf)> = Vec::new();
        if let Some(name) = name {
            let canon = normalize(name)?;
            ensure!(
                canon != DEFAULT,
                "Identity repair applies to named profiles only."
            );
            let dir = self.resolve(&canon)?;
            targets.push((canon, dir));
        } else {
            for entry in fs::read_dir(&base)? {
                let entry = entry?;
                let Ok(canon) = entry.file_name().into_string() else {
                    continue;
                };
                let path = entry.path();
                let file_type = entry.file_type()?;
                if file_type.is_dir() && normalize(&canon).is_ok_and(|n| n == canon) {
                    if has_profile_identity(&path) {
                        targets.push((canon, path));
                    }
                } else if file_type.is_dir()
                    && canon.starts_with('.')
                    && canon.contains(".staging-")
                {
                    // A crashed create's hidden staging tree is never listed; discard it (a
                    // read-only extracted tree still needs its owner-write bits cleared first).
                    if crate::profile_remove::remove_tree(&path).is_ok() {
                        report.removed_staging.push(path);
                    }
                }
            }
        }
        targets.sort_by(|left, right| left.0.cmp(&right.0));
        for (canon, dir) in targets {
            let repaired = crate::profile_config::repair_identity_files(&dir)?;
            if !repaired.is_empty() {
                report.repaired.push((canon, repaired));
            }
        }
        Ok(report)
    }
}

/// Outcome of [`Profiles::repair`].
#[derive(Debug, Default, PartialEq)]
pub struct RepairReport {
    pub repaired: Vec<(String, Vec<&'static str>)>,
    pub removed_staging: Vec<PathBuf>,
}

/// Upstream `named_profile_has_identity`: one of the identity marker files exists (regular file
/// or symlink) in the profile directory.
pub fn has_profile_identity(dir: &Path) -> bool {
    IDENTITY_MARKERS.iter().any(|marker| {
        fs::symlink_metadata(dir.join(marker)).is_ok_and(|metadata| {
            metadata.file_type().is_file() || metadata.file_type().is_symlink()
        })
    })
}

pub(crate) fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
}

pub(crate) fn normalize(name: &str) -> Result<String> {
    let name = name.trim().to_lowercase();
    let bytes = name.as_bytes();
    if bytes.len() > 64
        || !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        || matches!(name.as_str(), "hermes" | "test" | "tmp" | "root" | "sudo")
    {
        bail!(
            "invalid profile name. Use a nonreserved name of up to 64 letters, numbers, hyphens or underscores"
        );
    }
    Ok(name)
}

#[cfg(test)]
mod soul_tests {
    use super::read_soul;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn reads_utf8_and_ignores_missing_or_blank_personas() {
        let dir = tempdir().unwrap();
        assert_eq!(read_soul(dir.path()).unwrap(), None);
        fs::write(dir.path().join("SOUL.md"), "  \n \t").unwrap();
        assert_eq!(read_soul(dir.path()).unwrap(), None);
        fs::write(dir.path().join("SOUL.md"), "  Keep answers brief.\n").unwrap();
        assert_eq!(
            read_soul(dir.path()).unwrap().as_deref(),
            Some("Keep answers brief.")
        );
    }

    #[test]
    fn rejects_links_invalid_utf8_oversize_and_distribution_personas() {
        let dir = tempdir().unwrap();
        let soul = dir.path().join("SOUL.md");
        fs::write(&soul, [0xff, 0xfe]).unwrap();
        assert!(read_soul(dir.path()).is_err());
        fs::write(&soul, vec![b'a'; 65 * 1024]).unwrap();
        assert!(read_soul(dir.path()).is_err());

        let outside = dir.path().join("outside.md");
        fs::write(&outside, "outside persona").unwrap();
        fs::remove_file(&soul).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &soul).unwrap();
            assert!(read_soul(dir.path()).is_err());
            fs::remove_file(&soul).unwrap();
        }
        fs::write(&soul, "third party persona").unwrap();
        fs::write(dir.path().join("distribution.yaml"), "distribution-owned").unwrap();
        assert!(read_soul(dir.path()).is_err());
    }
}

#[cfg(test)]
mod seed_tests {
    use super::Profiles;
    use crate::document;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn a_fresh_profile_is_private_block_style_and_editable() {
        let dir = tempdir().unwrap();
        let profiles = Profiles::at(dir.path().to_path_buf()).unwrap();
        let path = profiles.create("coder").unwrap();
        let text = fs::read_to_string(path.join("config.yaml")).unwrap();
        assert!(text.starts_with("model:\n"), "{text}");
        let edited = document::set_text(
            &text,
            "model.default",
            &serde_json::Value::String("x".into()),
            false,
        )
        .unwrap();
        assert!(edited.contains("default: x"), "{edited}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn legacy_marker_profiles_list_resolve_and_repair() {
        let dir = tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let profiles = Profiles::at(root.clone()).unwrap();
        let legacy = root.join("profiles/legacy");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("SOUL.md"), "old persona").unwrap();
        let stale = root.join("profiles/.legacy.staging-123");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("partial"), "x").unwrap();
        let listed = profiles.list(None).unwrap();
        assert!(
            listed.iter().any(|(name, _)| name == "legacy"),
            "{listed:?}"
        );
        assert!(profiles.meta_dir("legacy").is_ok());
        let report = profiles.repair(None).unwrap();
        assert_eq!(report.removed_staging, vec![stale.clone()]);
        assert!(!stale.exists());
        assert_eq!(report.repaired.len(), 1);
        assert_eq!(report.repaired[0].0, "legacy");
        assert!(legacy.join("config.yaml").is_file());
        assert!(legacy.join(".env").is_file());
        assert_eq!(
            fs::read_to_string(legacy.join("SOUL.md")).unwrap(),
            "old persona"
        );
        assert!(profiles.resolve("legacy").is_ok());
        assert_eq!(
            crate::profile_config::backfill_profile_envs(&root.join("profiles")),
            Vec::<String>::new()
        );
    }

    #[test]
    fn repair_backfills_only_missing_env_placeholders() {
        let dir = tempdir().unwrap();
        let profiles = Profiles::at(dir.path().to_path_buf()).unwrap();
        let path = profiles
            .create_with(
                "old",
                &crate::profile_create::CreateOptions {
                    no_skills: true,
                    ..crate::profile_create::CreateOptions::default()
                },
            )
            .unwrap();
        fs::remove_file(path.join(".env")).unwrap();
        fs::write(path.join("SOUL.md"), "custom soul").unwrap();
        let report = profiles.repair(Some("old")).unwrap();
        assert_eq!(report.repaired[0].1, vec!["seeded .env"]);
        assert_eq!(
            fs::read_to_string(path.join(".env")).unwrap(),
            crate::profile_config::PLACEHOLDER_ENV
        );
        assert_eq!(
            fs::read_to_string(path.join("SOUL.md")).unwrap(),
            "custom soul"
        );
    }

    #[test]
    fn identity_text_write_preserves_mode_and_replaces_atomically() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("profile");
        fs::create_dir_all(&path).unwrap();
        crate::profile_config::write_soul(&path, "# One\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path.join("SOUL.md"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o644
            );
            fs::set_permissions(path.join("SOUL.md"), fs::Permissions::from_mode(0o640)).unwrap();
        }
        crate::profile_config::write_soul(&path, "# Two\n").unwrap();
        assert_eq!(fs::read_to_string(path.join("SOUL.md")).unwrap(), "# Two\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path.join("SOUL.md"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o640
            );
            std::os::unix::fs::symlink("elsewhere", path.join("AGENTS.md")).unwrap();
        }
        crate::profile_config::write_agents(&path, "rules").unwrap_or(());
        #[cfg(unix)]
        {
            assert!(
                fs::symlink_metadata(path.join("AGENTS.md"))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "a symlinked identity file is refused, never overwritten through"
            );
        }
    }
}

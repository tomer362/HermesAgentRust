use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use tempfile::NamedTempFile;

pub use crate::profile_config::{
    CONFIG_MARKER, read_config, read_soul, set_approval_mode, set_config_value, unset_config_value,
};

const DEFAULT: &str = "default";
const ACTIVE_MARKER: &str = "active_profile";

pub struct Profiles {
    root: PathBuf,
    pinned: Option<String>,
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
            });
        }
        Ok(Self {
            root: launch,
            pinned: None,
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
        let name = normalize(name)?;
        ensure!(name != DEFAULT, "default is the built-in profile");
        fs::create_dir_all(self.root.join("profiles"))?;
        let path = self.named_base()?.join(&name);

        #[cfg(unix)]
        let created = {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&path)
        };
        #[cfg(not(unix))]
        let created = fs::create_dir(&path);
        created.with_context(|| format!("create profile {name}"))?;

        if let Err(error) = initialize(&path) {
            let _ = fs::remove_dir(&path);
            return Err(error).with_context(|| format!("initialize profile {name}"));
        }

        Ok(path)
    }

    /// Read a profile's description from `profile.yaml`, if one is set.
    pub fn read_description(&self, name: &str) -> Result<Option<String>> {
        let name = normalize(name)?;
        let path = self.resolve(&name)?;
        let source = fs::read_to_string(path.join("profile.yaml")).unwrap_or_default();
        if source.trim().is_empty() {
            return Ok(None);
        }
        let root = crate::yaml::document_for(&source)?;
        let description = root
            .as_ref()
            .and_then(|root| crate::yaml::field(root, "description"))
            .and_then(crate::yaml::scalar)
            .and_then(|value| match value {
                saphyr::Scalar::String(text) => Some(text.trim().to_owned()),
                _ => None,
            })
            .filter(|text| !text.is_empty());
        Ok(description)
    }

    /// Write a user-authored description to `profile.yaml`, preserving other top-level keys.
    pub fn set_description(&self, name: &str, description: &str) -> Result<()> {
        let name = normalize(name)?;
        let path = self.resolve(&name)?;
        let file = path.join("profile.yaml");
        let existing = fs::read_to_string(&file).unwrap_or_default();
        let mut value = if existing.trim().is_empty() {
            Value::Object(serde_json::Map::new())
        } else {
            crate::document::parse_document(&existing)
                .with_context(|| format!("parse {}", file.display()))?
        };
        ensure!(
            value.is_object(),
            "profile.yaml must contain a top-level mapping"
        );
        value["description"] = Value::String(description.trim().to_owned());
        value["description_auto"] = Value::Bool(false);
        let mut tmp = NamedTempFile::new_in(&path)?;
        writeln!(tmp, "{}", crate::document::render_value(&value, false))?;
        tmp.persist(&file).context("write profile.yaml")?;
        Ok(())
    }

    /// Read a profile's presentation-only display name from `profile.yaml`.
    pub fn read_display_name(&self, name: &str) -> Result<Option<String>> {
        let name = normalize(name)?;
        let path = self.resolve(&name)?;
        let source = fs::read_to_string(path.join("profile.yaml")).unwrap_or_default();
        if source.trim().is_empty() {
            return Ok(None);
        }
        let root = crate::yaml::document_for(&source)?;
        let display = root
            .as_ref()
            .and_then(|root| crate::yaml::field(root, "display_name"))
            .and_then(crate::yaml::scalar)
            .and_then(|value| match value {
                saphyr::Scalar::String(text) => Some(text.trim().to_owned()),
                _ => None,
            })
            .filter(|text| !text.is_empty());
        Ok(display)
    }

    /// Set a presentation-only display name, preserving other `profile.yaml` keys.
    pub fn set_display_name(&self, name: &str, display_name: &str) -> Result<String> {
        let display_name = display_name.trim();
        ensure!(!display_name.is_empty(), "Display name cannot be empty.");
        let name = normalize(name)?;
        let path = self.resolve(&name)?;
        let file = path.join("profile.yaml");
        let existing = fs::read_to_string(&file).unwrap_or_default();
        let quoted = serde_json::to_string(display_name)?;
        let mut lines: Vec<String> = existing.lines().map(str::to_owned).collect();
        let mut replaced = false;
        for line in &mut lines {
            if line.starts_with("display_name:") {
                *line = format!("display_name: {quoted}");
                replaced = true;
            }
        }
        if !replaced {
            lines.push(format!("display_name: {quoted}"));
        }
        let mut tmp = NamedTempFile::new_in(&path)?;
        writeln!(tmp, "{}", lines.join("\n"))?;
        tmp.persist(&file).context("write profile.yaml")?;
        Ok(display_name.to_owned())
    }

    /// Create a profile and copy the source's config.yaml, .env, SOUL.md and skills/ tree.
    /// Create a profile and copy the source's config.yaml, .env, SOUL.md and skills/ tree.
    pub fn create_cloned(&self, name: &str, source: &Path) -> Result<PathBuf> {
        let path = self.create(name)?;
        for file in ["config.yaml", ".env", "SOUL.md"] {
            let from = source.join(file);
            if from.is_file() {
                fs::copy(&from, path.join(file))
                    .with_context(|| format!("copy {file} into {name}"))?;
            }
        }
        let skills = source.join("skills");
        if skills.is_dir() {
            copy_tree(&skills, &path.join("skills"))?;
        }
        private_file(&path.join(".env"))?;
        Ok(path)
    }

    /// Create a profile and copy the source's full state except session history, cron jobs,
    /// backups, snapshots, logs, sibling profiles and runtime identity files.
    pub fn create_cloned_all(&self, name: &str, source: &Path) -> Result<PathBuf> {
        let path = self.create(name)?;
        copy_tree_filtered(source, &path)?;
        private_file(&path.join(".env"))?;
        strip_cloned_oauth_grants(&path)?;
        Ok(path)
    }

    /// Rename a named profile's directory; an active profile follows the rename.
    pub fn rename(&self, old: &str, new: &str) -> Result<PathBuf> {
        let old = normalize(old)?;
        let new = normalize(new)?;
        ensure!(old != DEFAULT, "default is the built-in profile");
        ensure!(new != DEFAULT, "default is the built-in profile");
        let source = self.resolve(&old)?;
        let destination = self.named_base()?.join(&new);
        ensure!(!destination.exists(), "profile {new} already exists");
        fs::rename(&source, &destination)
            .with_context(|| format!("rename profile {old} to {new}"))?;
        if self.active().ok().as_deref() == Some(old.as_str()) {
            self.set_active(&new)?;
        }
        Ok(destination)
    }

    /// Delete a named profile and all its state; the active profile falls back to `default`.
    pub fn delete(&self, name: &str) -> Result<PathBuf> {
        let name = normalize(name)?;
        ensure!(name != DEFAULT, "default is the built-in profile");
        let path = self.resolve(&name)?;
        let was_active = self.active().ok().as_deref() == Some(name.as_str());
        fs::remove_dir_all(&path).with_context(|| format!("delete profile {name}"))?;
        if was_active {
            self.set_active(DEFAULT)?;
        }
        Ok(path)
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
                    && regular_file(&entry.path().join(CONFIG_MARKER))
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

    fn active(&self) -> Result<String> {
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

    fn named_base(&self) -> Result<PathBuf> {
        let root = fs::canonicalize(&self.root)?;
        let expected = root.join("profiles");
        let resolved = fs::canonicalize(&expected)?;
        ensure!(
            resolved == expected,
            "profiles directory must stay inside the state root"
        );
        Ok(resolved)
    }

    fn resolve(&self, name: &str) -> Result<PathBuf> {
        if name == DEFAULT {
            return Ok(self.root.clone());
        }
        let missing = || {
            format!("profile {name} is unavailable. Create it with hermes profile create {name}")
        };
        let expected = self.named_base().with_context(missing)?.join(name);
        let resolved = fs::canonicalize(&expected).with_context(missing)?;
        ensure!(
            resolved == expected
                && resolved.is_dir()
                && regular_file(&resolved.join(CONFIG_MARKER)),
            "{}",
            missing()
        );
        Ok(resolved)
    }
}

fn initialize(path: &Path) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(path)?;
    // Block-style seed: `{}` is a flow-style root the comment-preserving writer refuses to edit,
    // which made every fresh profile unusable for `config set`/`migrate`.
    writeln!(tmp, "model:")?;
    writeln!(tmp, "  provider: auto")?;
    writeln!(tmp, "  default: \"\"")?;
    tmp.persist_noclobber(path.join(CONFIG_MARKER))?;
    Ok(())
}

fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
}

fn normalize(name: &str) -> Result<String> {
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

/// Force owner-only permissions on a cloned credential file (best effort when absent).
fn private_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = fs::metadata(path) {
            let mut permissions = metadata.permissions();
            if permissions.mode() & 0o077 != 0 {
                permissions.set_mode(0o600);
                fs::set_permissions(path, permissions)?;
            }
        }
    }
    Ok(())
}

/// Drop single-use OAuth grants from a cloned `auth.json`; API-key entries are kept. A cloned
/// refresh grant has two owners, and the first profile to refresh revokes it for both.
fn strip_cloned_oauth_grants(profile: &Path) -> Result<()> {
    let auth = profile.join("auth.json");
    let Ok(text) = fs::read_to_string(&auth) else {
        return Ok(());
    };
    let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
        return Ok(());
    };
    let mut changed = false;
    if let Some(pool) = value
        .get_mut("credential_pool")
        .and_then(Value::as_object_mut)
    {
        let mut emptied = Vec::new();
        for (provider, entries) in pool.iter_mut() {
            if let Some(array) = entries.as_array_mut() {
                let before = array.len();
                array.retain(|entry| {
                    !entry
                        .get("auth_type")
                        .or_else(|| entry.get("type"))
                        .and_then(Value::as_str)
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("oauth"))
                });
                changed |= array.len() != before;
                if array.is_empty() {
                    emptied.push(provider.clone());
                }
            }
        }
        for provider in emptied {
            pool.remove(&provider);
        }
    }
    if let Some(providers) = value.get_mut("providers").and_then(Value::as_object_mut) {
        let before = providers.len();
        providers.retain(|_, entry| {
            !(entry.get("refresh_token").is_some()
                || entry.get("oauth").is_some()
                || entry
                    .get("auth_type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("oauth")))
        });
        changed |= providers.len() != before;
    }
    if changed {
        fs::write(&auth, serde_json::to_string_pretty(&value)? + "\n")?;
    }
    private_file(&auth)?;
    Ok(())
}

fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if metadata.is_file() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

const CLONE_ALL_EXCLUDED: [&str; 6] = [
    "cron",
    "backups",
    "state-snapshots",
    "logs",
    "sessions",
    // The default profile is the Hermes root; copying its `profiles/` tree recurses into the
    // clone itself (and every sibling) and never terminates.
    "profiles",
];
/// Runtime identity files that belong to the source process, not the profile's state.
const CLONE_ALL_STRIP: [&str; 3] = ["gateway.pid", "gateway_state.json", "processes.json"];

fn copy_tree_filtered(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if CLONE_ALL_EXCLUDED.contains(&name_str.as_ref())
            || CLONE_ALL_STRIP.contains(&name_str.as_ref())
            || name_str == "sessions.sqlite3"
            || name_str.starts_with("sessions.sqlite3-")
            || name_str.starts_with("sessions.sqlite3.")
        {
            continue;
        }
        let target = destination.join(&name);
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            copy_tree_filtered(&entry.path(), &target)?;
        } else if metadata.is_file() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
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
}

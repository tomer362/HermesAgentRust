//! `create_profile` (hermes_cli/profiles.py:1340-1430): the profile is built in a hidden staging
//! directory beside the target and published with one rename, so a failure rolls back cleanly and
//! a listing never sees a half-copied tree.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use tempfile::NamedTempFile;

use crate::profile_clone::{self, make_dir};
use crate::profile_config::{seed_default_soul, seed_placeholder_env};
use crate::profile_meta::{MetaUpdate, write_meta};
use crate::profiles::{
    CONFIG_MARKER, DEFAULT, Profiles, SOUL_FILE, has_profile_identity, normalize,
};

/// Serialize profile create/import publication in-process so a racing publish of one name
/// loses cleanly with the standard "already exists" error instead of interleaving staging.
static PUBLISH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn publish_guard() -> std::sync::MutexGuard<'static, ()> {
    PUBLISH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Removes a hidden staging tree on every exit path, clearing read-only bits first so a copied
/// read-only file cannot strand a `.name.staging-*` directory on Windows.
struct StagingTree(PathBuf);

impl Drop for StagingTree {
    fn drop(&mut self) {
        let _ = crate::profile_remove::remove_tree_with_retry(&self.0, 2, &|_| {});
    }
}

/// Deletes a clone's own keychain entry unless publication succeeds (upstream
/// `discard_unpublished_vault_key`): a failed create must not leave an orphan entry behind.
struct PendingKeychainAdoption {
    store: crate::vault::VaultStore,
    handle: crate::vault::KeychainHandle,
    armed: bool,
}

impl Drop for PendingKeychainAdoption {
    fn drop(&mut self) {
        if self.armed {
            self.store.discard_keychain_entry(&self.handle);
        }
    }
}

/// Marker written by `create --no-skills` (`NO_BUNDLED_SKILLS_MARKER`).
pub const NO_BUNDLED_SKILLS_MARKER: &str = ".no-bundled-skills";
const NO_BUNDLED_SKILLS_MARKER_TEXT: &str = "This profile opted out of bundled-skill seeding (`hermes profile create --no-skills`).\nDelete this file to re-enable sync on the next `hermes update`.\n";

pub struct CreateOptions {
    /// Source profile directory to clone from.
    pub clone_from: Option<PathBuf>,
    /// With `clone_from`: copy all state (`--clone-all`) instead of config/skills/memory files.
    pub clone_all: bool,
    /// With a clone: keep the source's messaging channels instead of stripping them.
    pub clone_channels: bool,
    /// With `--clone` / `--clone-from`: also carry the agent-importers `import-sync.json`.
    pub sync_imports: bool,
    /// Optional persona text written to the new profile's `SOUL.md`.
    pub soul: Option<String>,
    pub no_skills: bool,
    pub description: Option<String>,
    /// Launch profile directory providing mirrored credentials/model; `None` resolves the active
    /// profile (or the default root).
    pub launch_home: Option<PathBuf>,
    /// Mirror the launch profile's `.env`, voice sections, model seed and (unless shared) logins.
    pub mirror_credentials: bool,
    /// Read the default root's `auth.json` instead of copying it (false = `--isolated-auth`).
    pub share_auth: bool,
}

impl Default for CreateOptions {
    fn default() -> Self {
        Self {
            clone_from: None,
            clone_all: false,
            clone_channels: false,
            sync_imports: false,
            soul: None,
            no_skills: false,
            description: None,
            launch_home: None,
            mirror_credentials: true,
            share_auth: true,
        }
    }
}

/// Result of a profile create including what credentials were mirrored for the CLI/dashboard
/// receipt.
pub struct CreatedProfile {
    pub path: PathBuf,
    pub mirror: crate::profile_provision::CredentialMirror,
    /// Whether the live default multiplexer recorded the new profile in its served set (`None`
    /// when no live multiplexer recorded one, or the record predates the key).
    pub served_now: Option<bool>,
}

/// Upstream `_profile_exists_error` wording.
pub fn exists_message(name: &str) -> String {
    format!(
        "A profile named '{name}' already exists. Switch to it with `hermes profile use {name}`, \
         see all profiles with `hermes profile list`, or choose a different name."
    )
}

pub(crate) fn seed_config(dir: &Path) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(dir)?;
    // Block-style seed: `{}` is a flow-style root the comment-preserving writer refuses to edit,
    // which made every fresh profile unusable for `config set`/`migrate`.
    writeln!(tmp, "model:")?;
    writeln!(tmp, "  provider: auto")?;
    writeln!(tmp, "  default: \"\"")?;
    tmp.persist_noclobber(dir.join(CONFIG_MARKER))?;
    Ok(())
}

fn refuse_existing_target(target: &Path, name: &str) -> Result<()> {
    let metadata = fs::symlink_metadata(target)?;
    if metadata.is_dir() && !has_profile_identity(target) {
        bail!(
            "Cannot create profile '{name}': {} exists but carries no profile identity file, \
             so it is not listed as a profile. Move or remove that directory first.",
            target.display()
        );
    }
    bail!("{}", exists_message(name))
}

fn normalize_provider_id(name: &str) -> String {
    let mut out = String::new();
    let mut separator = false;
    for ch in name.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if separator && !out.is_empty() {
                out.push('-');
            }
            out.push(ch);
            separator = false;
        } else {
            separator = true;
        }
    }
    out
}

/// Upstream `launch_model_seed`: copy the launch profile's model block (and the selected custom
/// endpoint it points at) into a fresh profile so its first turn is usable while profiles stay
/// independent islands. Only `model` plus that one provider entry travel; `${VAR}` references
/// and inline endpoint keys stay exactly as the launch config wrote them.
fn launch_model_seed(launch_root: &Path) -> Option<serde_json::Value> {
    let raw = fs::read_to_string(launch_root.join(CONFIG_MARKER)).ok()?;
    let source = crate::document::parse_document(raw.trim_start_matches('\u{feff}')).ok()?;
    let model = source.get("model")?.clone();
    let empty = match &model {
        serde_json::Value::Null => true,
        serde_json::Value::String(text) => text.trim().is_empty(),
        serde_json::Value::Object(map) => map.is_empty(),
        _ => false,
    };
    if empty {
        return None;
    }
    let mut seed = serde_json::Map::new();
    seed.insert("model".to_owned(), model.clone());
    let provider = match &model {
        serde_json::Value::Object(map) => map
            .get("provider")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned),
        _ => None,
    };
    let Some(provider) = provider else {
        return Some(serde_json::Value::Object(seed));
    };
    let requested = provider
        .strip_prefix("custom:")
        .unwrap_or(&provider)
        .trim()
        .to_owned();
    let requested_norm = normalize_provider_id(&requested);
    if let Some(providers) = source
        .get("providers")
        .and_then(serde_json::Value::as_object)
        && let Some((key, entry)) = providers.iter().find(|(key, entry)| {
            **key == provider
                || **key == requested
                || normalize_provider_id(key) == requested_norm
                || entry
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| normalize_provider_id(name) == requested_norm)
        })
    {
        let mut selected = serde_json::Map::new();
        selected.insert(key.clone(), entry.clone());
        seed.insert("providers".to_owned(), serde_json::Value::Object(selected));
    } else if let Some(custom) = source
        .get("custom_providers")
        .and_then(serde_json::Value::as_array)
        && let Some(entry) = custom.iter().find(|entry| {
            entry
                .get("name")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|name| normalize_provider_id(name) == requested_norm)
        })
    {
        seed.insert(
            "custom_providers".to_owned(),
            serde_json::Value::Array(vec![entry.clone()]),
        );
    }
    Some(serde_json::Value::Object(seed))
}

fn seed_launch_model_config(launch_root: &Path, dir: &Path) -> Result<bool> {
    let Some(seed) = launch_model_seed(launch_root) else {
        return Ok(false);
    };
    let mut text = crate::document::render_value(&seed, false);
    text.push('\n');
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(text.as_bytes())?;
    tmp.persist_noclobber(dir.join(CONFIG_MARKER))?;
    Ok(true)
}

impl Profiles {
    pub fn create_with(&self, name: &str, options: &CreateOptions) -> Result<PathBuf> {
        self.create_with_report(name, options)
            .map(|created| created.path)
    }

    pub fn create_with_report(
        &self,
        name: &str,
        options: &CreateOptions,
    ) -> Result<CreatedProfile> {
        ensure!(
            !(options.no_skills && options.clone_from.is_some()),
            "--no-skills is mutually exclusive with --clone / --clone-from / --clone-all \
             (cloning explicitly copies skills from the source profile)."
        );
        ensure!(
            !(options.sync_imports && options.clone_from.is_none()),
            "--sync-imports requires --clone or --clone-from (there is no import manifest to carry over without a source profile)."
        );
        ensure!(
            !(options.clone_channels && options.clone_from.is_none()),
            "--clone-channels only applies to a clone (--clone, --clone-from or --clone-all)."
        );
        ensure!(
            options.mirror_credentials || options.clone_from.is_none(),
            "--no-credentials cannot be combined with --clone / --clone-from / --clone-all \
             (a clone copies the source's keys); create without cloning instead."
        );
        let name = normalize(name)?;
        ensure!(
            name != DEFAULT,
            "Cannot create a profile named 'default' \u{2014} it is the built-in profile."
        );
        fs::create_dir_all(self.root.join("profiles"))?;
        let base = self.named_base()?;
        let target = base.join(&name);
        let _publish = publish_guard();
        if fs::symlink_metadata(&target).is_ok() {
            refuse_existing_target(&target, &name)?;
        }
        if let Some(source) = &options.clone_from {
            ensure!(
                source.is_dir(),
                "Source profile does not exist at {}",
                source.display()
            );
            if options.clone_channels {
                let source_label = if fs::canonicalize(source).is_ok_and(|source| {
                    fs::canonicalize(&self.root).is_ok_and(|root| source == root)
                }) {
                    DEFAULT.to_owned()
                } else {
                    source
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("default")
                        .to_owned()
                };
                if let Some(refusal) = crate::profile_channels::clone_channels_refusal(
                    &self.root,
                    source,
                    &source_label,
                ) {
                    bail!("{refusal}");
                }
            }
        }
        // Hidden staging dir (`.name.staging-*` never normalises to a profile name): 0700.
        let staging = tempfile::Builder::new()
            .prefix(&format!(".{name}.staging-"))
            .tempdir_in(&base)
            .context("create profile staging directory")?;
        let staging_path = staging.keep();
        let _staging = StagingTree(staging_path.clone());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staging_path, fs::Permissions::from_mode(0o700))?;
        }
        let launch_home = options.launch_home.clone().unwrap_or_else(|| {
            let active = self.active().unwrap_or_else(|_| DEFAULT.to_owned());
            if active == DEFAULT {
                self.root.clone()
            } else {
                self.resolve(&active).unwrap_or_else(|_| self.root.clone())
            }
        });
        let dir = staging_path.as_path();
        let model_inherited = self
            .build(dir, options, &launch_home)
            .with_context(|| format!("initialize profile {name}"))?;
        // A --clone-all copy carries the source's vault.keyref; give the clone its own keychain
        // entry before publication so it never depends on another profile's entry.
        let pending_keychain = if options.clone_all
            && let Some(source) = options.clone_from.as_ref()
        {
            let store = match &self.keychain {
                Some(backend) => {
                    crate::vault::VaultStore::with_keychain(dir, Arc::clone(backend), None)
                }
                None => crate::vault::VaultStore::new(dir),
            };
            match store.own_copied_key(&target) {
                Ok(Some(handle)) => Some(PendingKeychainAdoption {
                    store,
                    handle,
                    armed: true,
                }),
                Ok(None) => None,
                Err(error) => {
                    bail!("Cannot copy the vault from {}: {error}", source.display());
                }
            }
        } else {
            None
        };
        let mirror = if options.mirror_credentials {
            let auth_home = if let Some(source) = &options.clone_from {
                if source.join("auth.json").exists() {
                    source.clone()
                } else {
                    self.root.clone()
                }
            } else if launch_home.join("auth.json").exists() {
                launch_home.clone()
            } else {
                self.root.clone()
            };
            let mut mirrored = crate::profile_provision::mirror_launch_credentials(
                dir,
                &name,
                &launch_home,
                &self.root,
                &auth_home,
                options.share_auth,
                options.clone_channels,
            );
            mirrored.model_inherited = model_inherited;
            mirrored
        } else {
            crate::profile_provision::CredentialMirror {
                auth: if dir.join("auth.json").exists() {
                    crate::profile_provision::AuthMirror::NotCopied
                } else {
                    crate::profile_provision::AuthMirror::Shared
                },
                ..crate::profile_provision::CredentialMirror::default()
            }
        };
        if fs::symlink_metadata(&target).is_ok() {
            refuse_existing_target(&target, &name)?;
        }
        fs::rename(dir, &target).with_context(|| format!("create profile {name}"))?;
        if let Some(mut pending) = pending_keychain {
            pending.armed = false;
        }
        self.notify_profile_created(&name, &target);
        let served_now = crate::multiplexer_served::profile_served_now(&self.root, &name);
        Ok(CreatedProfile {
            path: target,
            mirror,
            served_now,
        })
    }

    fn build(&self, dir: &Path, options: &CreateOptions, launch_home: &Path) -> Result<bool> {
        match (&options.clone_from, options.clone_all) {
            (Some(source), true) => {
                let root = fs::canonicalize(&self.root)?;
                let is_default = fs::canonicalize(source).is_ok_and(|source| source == root);
                profile_clone::clone_all_into(source, dir, is_default, &root)?;
            }
            (Some(source), false) => {
                for subdir in profile_clone::PROFILE_DIRS {
                    make_dir(&dir.join(subdir))?;
                }
                profile_clone::clone_config_into(source, dir, options.sync_imports)?;
            }
            (None, _) => {
                for subdir in profile_clone::PROFILE_DIRS {
                    make_dir(&dir.join(subdir))?;
                }
            }
        }
        if let Some(source) = &options.clone_from
            && !options.clone_channels
        {
            let include_state = options.clone_all;
            crate::profile_channels::strip_channel_settings(dir, include_state, Some(source))?;
        }
        if let Some(soul) = options.soul.as_deref() {
            crate::profile_config::write_identity_text(dir, SOUL_FILE, soul)?;
        }
        // The profile marker: a source without a config.yaml still yields a usable profile.
        // A fresh profile inherits only the launch profile's `model` (and its selected custom
        // endpoint) so its first turn resolves; everything else stays fresh.
        let mut model_inherited = false;
        if !dir.join(CONFIG_MARKER).exists() {
            let fresh = options.clone_from.is_none();
            let seeded = if fresh && options.mirror_credentials {
                seed_launch_model_config(launch_home, dir).unwrap_or(false)
            } else {
                false
            };
            model_inherited = seeded;
            if !seeded {
                seed_config(dir)?;
            }
        }
        // Every profile owns its `.env` placeholder (0600) from day one; a clone that already
        // copied one keeps the source's copy untouched.
        seed_placeholder_env(dir)?;
        // Fresh profiles get the default SOUL.md; a clone that copied a SOUL entry (including a
        // dangling link that was dropped) keeps that outcome; a source with no SOUL entry at all
        // still gets the default persona.
        let seed_soul = match &options.clone_from {
            None => true,
            Some(source) => fs::symlink_metadata(source.join(SOUL_FILE)).is_err(),
        };
        if seed_soul {
            seed_default_soul(dir)?;
        }
        if options.no_skills {
            fs::write(
                dir.join(NO_BUNDLED_SKILLS_MARKER),
                NO_BUNDLED_SKILLS_MARKER_TEXT,
            )?;
        }
        if let Some(description) = options.description.as_deref() {
            write_meta(
                dir,
                &MetaUpdate {
                    description: Some(description),
                    description_auto: Some(false),
                    ..MetaUpdate::default()
                },
            )?;
        }
        // Config-only clones upgrade an outdated config to the current schema before publish;
        // `--clone-all` snapshots stay byte-for-byte apart from runtime/history/channel stripping.
        if options.clone_from.is_some() && !options.clone_all {
            crate::profile_config::migrate_profile_config_if_outdated(dir);
        }
        Ok(model_inherited)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn source_tree(root: &Path) {
        fs::write(root.join("config.yaml"), "model:\n  default: m\n").unwrap();
        fs::create_dir_all(root.join("logs")).unwrap();
        fs::write(root.join("logs/agent.log"), "keep").unwrap();
        fs::create_dir_all(root.join("sessions")).unwrap();
        fs::write(root.join("sessions/s.json"), "x").unwrap();
        fs::create_dir_all(root.join("cron")).unwrap();
        fs::write(root.join("cron/jobs.json"), "{}").unwrap();
        fs::write(root.join("gateway.pid"), "1").unwrap();
        fs::write(root.join("config.yaml.bak"), "model: old\n").unwrap();
        fs::write(root.join("sessions.sqlite3"), "db").unwrap();
        fs::write(root.join("state.db-wal"), "wal").unwrap();
        for dir in [
            "checkpoints",
            "webapp",
            "backend_migration",
            "backups",
            "state-snapshots",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("f"), "x").unwrap();
        }
        fs::write(root.join("backend_migration.json"), "{}").unwrap();
        fs::write(root.join("gateway-connections.json"), "{}").unwrap();
        fs::write(root.join(".env"), "K=v\n").unwrap();
        fs::write(root.join("notes.sock"), "").unwrap();
    }

    #[test]
    fn clone_all_excludes_apply_at_the_root_only_and_never_exclude_logs() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        source_tree(state.path());
        // A same-named directory below the root must survive.
        fs::create_dir_all(state.path().join("skills/x/sessions")).unwrap();
        fs::write(state.path().join("skills/x/sessions/keep.md"), "k").unwrap();
        fs::create_dir_all(state.path().join("hermes-agent")).unwrap();
        fs::create_dir_all(state.path().join("node_modules")).unwrap();
        fs::create_dir_all(state.path().join("models")).unwrap();
        let other = profiles.create("other").unwrap();
        fs::write(other.join("marker"), "m").unwrap();

        let clone = profiles
            .create_with(
                "copy",
                &CreateOptions {
                    clone_from: Some(state.path().to_path_buf()),
                    clone_all: true,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        assert!(clone.join("logs/agent.log").is_file(), "logs are copied");
        assert!(clone.join("config.yaml.bak").is_file());
        assert!(clone.join("skills/x/sessions/keep.md").is_file());
        assert!(clone.join(".env").is_file());
        for gone in [
            "gateway.pid",
            "sessions.sqlite3",
            "state.db-wal",
            "checkpoints/f",
            "webapp/f",
            "backend_migration/f",
            "backend_migration.json",
            "backups/f",
            "state-snapshots/f",
            "gateway-connections.json",
            "notes.sock",
            "cron/jobs.json",
            "sessions/s.json",
            "hermes-agent",
            "node_modules",
            "models",
            "profiles",
        ] {
            assert!(!clone.join(gone).exists(), "{gone} must not be cloned");
        }
        assert!(clone.join("cron").is_dir() && clone.join("sessions").is_dir());
        // Staging leftovers never appear.
        let names: Vec<_> = fs::read_dir(state.path().join("profiles"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(names.iter().all(|name| !name.starts_with('.')), "{names:?}");
    }

    #[test]
    fn a_named_source_keeps_default_only_runtime_dirs_and_its_profiles_dir() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        let source = profiles.create("src").unwrap();
        for dir in ["bin", "node_modules", "profiles", "models", "hermes-agent"] {
            fs::create_dir_all(source.join(dir)).unwrap();
            fs::write(source.join(dir).join("f"), "x").unwrap();
        }
        fs::create_dir_all(source.join("runtime/provider-plugins")).unwrap();
        fs::write(source.join("runtime/ok"), "x").unwrap();
        let clone = profiles
            .create_with(
                "dst",
                &CreateOptions {
                    clone_from: Some(source.clone()),
                    clone_all: true,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        for kept in [
            "bin/f",
            "node_modules/f",
            "profiles/f",
            "models/f",
            "hermes-agent/f",
            "runtime/ok",
        ] {
            assert!(clone.join(kept).is_file(), "{kept}");
        }
        assert!(!clone.join("runtime/provider-plugins").exists());
    }

    #[cfg(unix)]
    #[test]
    fn clone_all_keeps_symlinks_materialises_root_files_and_privatises_secrets() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("real.env"), "SECRET=1\n").unwrap();
        fs::write(state.path().join("config.yaml"), "model:\n  default: m\n").unwrap();
        symlink(outside.path().join("real.env"), state.path().join(".env")).unwrap();
        symlink("config.yaml", state.path().join("link-to-config")).unwrap();
        symlink("/nonexistent/target", state.path().join("SOUL.md")).unwrap();
        fs::write(
            state.path().join("auth.json"),
            r#"{"credential_pool":{"anthropic":[{"auth_type":"oauth","refresh_token":"r"}]}}"#,
        )
        .unwrap();
        fs::set_permissions(
            state.path().join("auth.json"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let clone = profiles
            .create_with(
                "copy",
                &CreateOptions {
                    clone_from: Some(state.path().to_path_buf()),
                    clone_all: true,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        assert!(
            fs::symlink_metadata(clone.join("link-to-config"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(clone.join("link-to-config")).unwrap(),
            Path::new("config.yaml")
        );
        let env = fs::symlink_metadata(clone.join(".env")).unwrap();
        assert!(
            env.file_type().is_file(),
            ".env is materialised, not a link"
        );
        assert_eq!(env.permissions().mode() & 0o777, 0o600);
        assert!(
            !clone.join("SOUL.md").exists(),
            "dangling root link is dropped"
        );
        let auth = clone.join("auth.json");
        assert_eq!(
            fs::metadata(&auth).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!fs::read_to_string(&auth).unwrap().contains("refresh_token"));
        // The source is untouched.
        assert!(
            fs::read_to_string(state.path().join("auth.json"))
                .unwrap()
                .contains("refresh_token")
        );
    }

    #[test]
    fn clone_copies_config_skills_memory_and_refuses_no_skills() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        fs::write(
            state.path().join("config.yaml"),
            "multiplex_profiles: true\nmodel:\n  default: m\n",
        )
        .unwrap();
        fs::write(state.path().join(".env"), "K=v\n").unwrap();
        fs::write(state.path().join("SOUL.md"), "soul").unwrap();
        fs::create_dir_all(state.path().join("skills/a")).unwrap();
        fs::write(state.path().join("skills/a/SKILL.md"), "s").unwrap();
        fs::create_dir_all(state.path().join("memories")).unwrap();
        fs::write(state.path().join("memories/MEMORY.md"), "m").unwrap();
        fs::write(state.path().join("sessions.sqlite3"), "db").unwrap();
        fs::write(state.path().join("auth.json"), "{}").unwrap();
        let options = CreateOptions {
            clone_from: Some(state.path().to_path_buf()),
            ..CreateOptions::default()
        };
        let clone = profiles.create_with("copy", &options).unwrap();
        assert!(clone.join("skills/a/SKILL.md").is_file());
        assert!(clone.join("memories/MEMORY.md").is_file());
        assert!(clone.join("SOUL.md").is_file() && clone.join(".env").is_file());
        assert!(!clone.join("sessions.sqlite3").exists() && !clone.join("auth.json").exists());
        assert!(
            !fs::read_to_string(clone.join("config.yaml"))
                .unwrap()
                .contains("multiplex")
        );

        let refused = profiles
            .create_with(
                "nope",
                &CreateOptions {
                    no_skills: true,
                    ..options
                },
            )
            .unwrap_err();
        assert!(
            refused.to_string().contains("mutually exclusive"),
            "{refused}"
        );
        assert!(!state.path().join("profiles/nope").exists());
    }

    #[test]
    fn a_failed_create_leaves_nothing_behind_and_duplicates_are_refused() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        profiles.create("one").unwrap();
        let error = profiles.create("one").unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        // A source whose config.yaml is a directory fails mid-copy; staging is removed.
        let source = state.path().join("profiles/one");
        fs::create_dir_all(source.join("skills/bad")).unwrap();
        let _ = fs::remove_file(source.join("config.yaml"));
        let result = profiles.create_with(
            "two",
            &CreateOptions {
                clone_from: Some(state.path().join("missing")),
                ..CreateOptions::default()
            },
        );
        assert!(result.is_err());
        let names: Vec<_> = fs::read_dir(state.path().join("profiles"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["one".to_owned()]);
    }

    #[test]
    fn no_skills_marker_and_description_are_written() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        let path = profiles
            .create_with(
                "bare",
                &CreateOptions {
                    no_skills: true,
                    description: Some("Does things".into()),
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        assert!(path.join(NO_BUNDLED_SKILLS_MARKER).is_file());
        assert_eq!(
            profiles.read_meta("bare").unwrap().description,
            "Does things"
        );
        assert!(path.join("cron").is_dir() && path.join("skins").is_dir());
    }

    #[test]
    fn fresh_profiles_seed_placeholder_env_and_default_soul() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        let path = profiles
            .create_with(
                "fresh",
                &CreateOptions {
                    no_skills: true,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        let env = fs::read_to_string(path.join(".env")).unwrap();
        assert_eq!(env, crate::profile_config::PLACEHOLDER_ENV);
        assert!(
            env.lines()
                .all(|line| line.starts_with('#') || line.is_empty())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path.join(".env"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert_eq!(
            fs::read_to_string(path.join("SOUL.md")).unwrap(),
            crate::profile_config::DEFAULT_SOUL_MD
        );
        let marker = fs::read_to_string(path.join(NO_BUNDLED_SKILLS_MARKER)).unwrap();
        assert!(marker.contains("--no-skills"), "{marker}");
    }

    #[test]
    fn markerless_existing_directory_is_refused_with_a_named_error() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        let bare = state.path().join("profiles/bare");
        fs::create_dir_all(&bare).unwrap();
        fs::write(bare.join("note.txt"), "keep me").unwrap();
        let error = profiles.create("bare").unwrap_err().to_string();
        assert!(
            error.contains("carries no profile identity file"),
            "{error}"
        );
        assert!(bare.join("note.txt").is_file());
    }

    #[test]
    fn clone_strips_channels_unless_opted_in_and_sync_imports_copies_manifest() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        fs::write(state.path().join("config.yaml"), "model:\n  default: m\nplatforms:\n  telegram:\n    enabled: true\ngateway:\n  multiplex_profiles: true\n  platform_connect_timeout: 45\n").unwrap();
        fs::write(
            state.path().join(".env"),
            "OPENAI_API_KEY=sk-model\nTELEGRAM_BOT_TOKEN=1:x\nTELEGRAM_ALLOWED_USERS=42\n",
        )
        .unwrap();
        fs::write(
            state.path().join("import-sync.json"),
            "{\"version\":1,\"agents\":{\"codex\":{}}}",
        )
        .unwrap();
        let clone = profiles
            .create_with(
                "plain",
                &CreateOptions {
                    clone_from: Some(state.path().to_path_buf()),
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        let env = fs::read_to_string(clone.join(".env")).unwrap();
        assert!(env.contains("OPENAI_API_KEY=sk-model"), "{env}");
        assert!(!env.contains("TELEGRAM"), "{env}");
        let config = fs::read_to_string(clone.join("config.yaml")).unwrap();
        assert!(
            !config.contains("platforms") && !config.contains("telegram"),
            "{config}"
        );
        assert!(config.contains("platform_connect_timeout: 45"), "{config}");
        assert!(!clone.join("import-sync.json").exists());

        let twin = profiles
            .create_with(
                "twin",
                &CreateOptions {
                    clone_from: Some(state.path().to_path_buf()),
                    clone_channels: true,
                    sync_imports: true,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        assert!(
            fs::read_to_string(twin.join(".env"))
                .unwrap()
                .contains("TELEGRAM_BOT_TOKEN=1:x")
        );
        assert!(
            fs::read_to_string(twin.join("config.yaml"))
                .unwrap()
                .contains("telegram:")
        );
        assert_eq!(
            fs::read_to_string(twin.join("import-sync.json")).unwrap(),
            "{\"version\":1,\"agents\":{\"codex\":{}}}"
        );
        let refused = profiles
            .create_with(
                "nope",
                &CreateOptions {
                    clone_channels: true,
                    ..CreateOptions::default()
                },
            )
            .unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("--clone-channels only applies"),
            "{refused}"
        );
    }

    #[test]
    fn clone_all_drops_channel_state_unless_opted_in() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        fs::write(state.path().join("config.yaml"), "model:\n  default: m\n").unwrap();
        fs::create_dir_all(state.path().join("platforms/pairing")).unwrap();
        fs::write(
            state
                .path()
                .join("platforms/pairing/telegram_approved.json"),
            "{}",
        )
        .unwrap();
        fs::write(state.path().join("discord_threads.json"), "{}").unwrap();
        let full = profiles
            .create_with(
                "full",
                &CreateOptions {
                    clone_from: Some(state.path().to_path_buf()),
                    clone_all: true,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        assert!(!full.join("platforms").exists());
        assert!(!full.join("discord_threads.json").exists());
    }

    #[test]
    fn fresh_profiles_inherit_the_launch_model_and_selected_endpoint_only() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        fs::write(
            state.path().join("config.yaml"),
            "model:\n  provider: my-gateway\n  default: fine-tune\nproviders:\n  my-gateway:\n    api: https://llm.internal.example/v1\n    key_env: GW_KEY\n  unrelated:\n    api: https://other.example/v1\ntoolsets: [web]\n",
        )
        .unwrap();
        let path = profiles
            .create_with(
                "coder",
                &CreateOptions {
                    no_skills: true,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        let config =
            crate::document::parse_document(&fs::read_to_string(path.join("config.yaml")).unwrap())
                .unwrap();
        assert_eq!(config["model"]["provider"], "my-gateway");
        assert_eq!(config["model"]["default"], "fine-tune");
        assert!(config["providers"].get("my-gateway").is_some());
        assert!(config["providers"].get("unrelated").is_none());
        assert!(config.get("toolsets").is_none());
        // Later launch-profile edits never reach the already-created profile.
        fs::write(
            state.path().join("config.yaml"),
            "model:\n  provider: other\n  default: changed\n",
        )
        .unwrap();
        let config =
            crate::document::parse_document(&fs::read_to_string(path.join("config.yaml")).unwrap())
                .unwrap();
        assert_eq!(config["model"]["default"], "fine-tune");
    }
    #[test]
    fn fresh_profile_mirrors_launch_credentials_and_honors_policy_flags() {
        use crate::profile_provision::AuthMirror;
        let state = tempdir().unwrap();
        fs::write(
            state.path().join("config.yaml"),
            "model:\n  provider: openrouter\n  default: launch-model\ntts:\n  provider: edge\n",
        )
        .unwrap();
        fs::write(
            state.path().join(".env"),
            "OPENROUTER_API_KEY=sk-key\nTELEGRAM_BOT_TOKEN=1:secret\n",
        )
        .unwrap();
        fs::write(
            state.path().join("auth.json"),
            r#"{"version":1,"providers":{},"credential_pool":{"openrouter":[{"id":"root-key","auth_type":"api_key","access_token":"sk-or-root"}],"anthropic":[{"id":"a","auth_type":"oauth","refresh_token":"rt-root","access_token":"at"}]}}"#,
        )
        .unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        let created = profiles
            .create_with_report("shared", &CreateOptions::default())
            .unwrap();
        assert!(created.mirror.env);
        assert!(created.mirror.voice);
        assert!(created.mirror.model_inherited);
        assert_eq!(created.mirror.auth, AuthMirror::Shared);
        let env = fs::read_to_string(created.path.join(".env")).unwrap();
        assert!(env.contains("OPENROUTER_API_KEY=sk-key"), "{env}");
        assert!(
            !env.contains("TELEGRAM") && !env.contains("DISCORD"),
            "{env}"
        );
        let config = crate::document::parse_document(
            &fs::read_to_string(created.path.join("config.yaml")).unwrap(),
        )
        .unwrap();
        assert_eq!(config["tts"]["provider"], "edge");
        assert_eq!(config["model"]["provider"], "openrouter");
        assert_eq!(config["model"]["default"], "launch-model");
        assert!(!created.path.join("auth.json").exists());

        let isolated = profiles
            .create_with_report(
                "isolated",
                &CreateOptions {
                    share_auth: false,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        assert_eq!(isolated.mirror.auth, AuthMirror::Copied);
        let auth = fs::read_to_string(isolated.path.join("auth.json")).unwrap();
        assert!(auth.contains("root-key"), "{auth}");
        assert!(
            !auth.contains("refresh_token") && !auth.contains("rt-root"),
            "{auth}"
        );

        let launch = state.path().join("profiles/launch");
        fs::create_dir_all(&launch).unwrap();
        fs::write(
            launch.join("config.yaml"),
            "model:\n  provider: openrouter\n  default: named-model\n",
        )
        .unwrap();
        fs::write(launch.join(".env"), "OPENROUTER_API_KEY=sk-launch\n").unwrap();
        fs::write(
            launch.join("auth.json"),
            r#"{"version":1,"providers":{},"credential_pool":{"openrouter":[{"id":"launch-key","auth_type":"api_key","access_token":"sk-or-launch"}],"anthropic":[{"id":"a","auth_type":"oauth","refresh_token":"rt-launch","access_token":"at"}]}}"#,
        )
        .unwrap();
        let named = profiles
            .create_with_report(
                "named-child",
                &CreateOptions {
                    launch_home: Some(launch.clone()),
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        assert_eq!(named.mirror.auth, AuthMirror::Copied);
        assert!(
            named
                .mirror
                .warnings
                .iter()
                .any(|warning| warning.contains("subscription logins not carried over (anthropic)")),
            "{:?}",
            named.mirror.warnings
        );
        assert!(
            fs::read_to_string(named.path.join(".env"))
                .unwrap()
                .contains("OPENROUTER_API_KEY=sk-launch")
        );
        let auth = fs::read_to_string(named.path.join("auth.json")).unwrap();
        assert!(
            auth.contains("launch-key") && !auth.contains("rt-launch"),
            "{auth}"
        );

        fs::write(
            state.path().join("config.yaml"),
            "model:\n  provider: lab\n  default: m\nproviders:\n  lab:\n    base_url: http://lab\n    api_key: sk-inline\nvoice:\n  provider: openai\n",
        )
        .unwrap();
        let bare = profiles
            .create_with_report(
                "bare",
                &CreateOptions {
                    mirror_credentials: false,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        assert!(!bare.mirror.env && !bare.mirror.voice && !bare.mirror.model_inherited);
        assert_eq!(bare.mirror.auth, AuthMirror::Shared);
        assert_eq!(
            fs::read_to_string(bare.path.join(".env")).unwrap(),
            crate::profile_config::PLACEHOLDER_ENV
        );
        let config_text = fs::read_to_string(bare.path.join("config.yaml")).unwrap();
        assert!(
            !config_text.contains("sk-inline") && !config_text.contains("lab"),
            "{config_text}"
        );
        assert!(!bare.path.join("auth.json").exists());

        // A clone that already carries its own .env keeps it untouched by mirroring.
        let existing = state.path().join("profiles/custom");
        fs::create_dir_all(&existing).unwrap();
        fs::write(existing.join(".env"), "CUSTOM=1\n").unwrap();
        let mirrored = crate::profile_provision::mirror_launch_credentials(
            &existing,
            "custom",
            state.path(),
            state.path(),
            state.path(),
            true,
            false,
        );
        assert!(!mirrored.env);
        assert_eq!(
            fs::read_to_string(existing.join(".env")).unwrap(),
            "CUSTOM=1\n"
        );
    }

    struct TestKeychain {
        entries: std::sync::Mutex<std::collections::BTreeMap<(String, String), String>>,
        fail_store: std::sync::atomic::AtomicBool,
    }

    impl TestKeychain {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entries: std::sync::Mutex::new(std::collections::BTreeMap::new()),
                fail_store: std::sync::atomic::AtomicBool::new(false),
            })
        }
    }

    impl crate::vault::KeychainBackend for TestKeychain {
        fn label(&self) -> String {
            "test keychain".to_owned()
        }
        fn get_password(&self, service: &str, account: &str) -> Result<Option<String>, String> {
            Ok(self
                .entries
                .lock()
                .unwrap()
                .get(&(service.to_owned(), account.to_owned()))
                .cloned())
        }
        fn set_password(&self, service: &str, account: &str, password: &str) -> Result<(), String> {
            if self.fail_store.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("keychain unavailable".to_owned());
            }
            self.entries.lock().unwrap().insert(
                (service.to_owned(), account.to_owned()),
                password.to_owned(),
            );
            Ok(())
        }
        fn delete_password(&self, service: &str, account: &str) -> Result<bool, String> {
            self.entries
                .lock()
                .unwrap()
                .remove(&(service.to_owned(), account.to_owned()));
            Ok(true)
        }
    }

    #[test]
    fn clone_all_gives_keychain_vault_its_own_entry_and_fails_closed_without_keychain() {
        let state = tempdir().unwrap();
        let keychain = TestKeychain::new();
        let profiles = Profiles::at(state.path().to_path_buf())
            .unwrap()
            .with_keychain_backend(keychain.clone());
        let source = profiles.create("source").unwrap();
        let store =
            crate::vault::VaultStore::with_keychain(&source, keychain.clone(), Some("keychain"));
        let item = store
            .add_item(
                "login",
                "Example",
                &serde_json::json!({"identifier_type": "email", "identifier": "u@example.com", "password": "keychain-pw"}),
                Some("https://example.com"),
            )
            .unwrap();
        let source_ref = fs::read_to_string(store.keyref_path()).unwrap();
        assert_eq!(keychain.entries.lock().unwrap().len(), 1);

        let clone = profiles
            .create_with(
                "clone",
                &CreateOptions {
                    clone_from: Some(source.clone()),
                    clone_all: true,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        let clone_store =
            crate::vault::VaultStore::with_keychain(&clone, keychain.clone(), Some("keychain"));
        let clone_ref = fs::read_to_string(clone_store.keyref_path()).unwrap();
        assert_ne!(clone_ref, source_ref);
        assert_eq!(keychain.entries.lock().unwrap().len(), 2);
        assert_eq!(
            clone_store.resolve_secret(&item.id).unwrap()["password"],
            "keychain-pw"
        );
        assert_eq!(
            store.resolve_secret(&item.id).unwrap()["password"],
            "keychain-pw"
        );

        // A keychain that cannot store the clone's key aborts publication: no profile is
        // published and the source entry is left intact.
        keychain
            .fail_store
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = profiles.create_with(
            "clone-fail",
            &CreateOptions {
                clone_from: Some(source.clone()),
                clone_all: true,
                ..CreateOptions::default()
            },
        );
        let error = failed.unwrap_err().to_string();
        assert!(error.contains("Cannot copy the vault"), "{error}");
        assert!(!state.path().join("profiles/clone-fail").exists());
        assert_eq!(keychain.entries.lock().unwrap().len(), 2);
        keychain
            .fail_store
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

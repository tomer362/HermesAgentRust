//! `create_profile` (hermes_cli/profiles.py:1340-1430): the profile is built in a hidden staging
//! directory beside the target and published with one rename, so a failure rolls back cleanly and
//! a listing never sees a half-copied tree.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use tempfile::NamedTempFile;

use crate::profile_clone::{self, make_dir};
use crate::profile_meta::{MetaUpdate, write_meta};
use crate::profiles::{CONFIG_MARKER, DEFAULT, Profiles, normalize};

/// Marker written by `create --no-skills` (`NO_BUNDLED_SKILLS_MARKER`).
pub const NO_BUNDLED_SKILLS_MARKER: &str = ".no-bundled-skills";

#[derive(Default)]
pub struct CreateOptions {
    /// Source profile directory to clone from.
    pub clone_from: Option<PathBuf>,
    /// With `clone_from`: copy all state (`--clone-all`) instead of config/skills/memory files.
    pub clone_all: bool,
    pub no_skills: bool,
    pub description: Option<String>,
}

/// Upstream `_profile_exists_error` wording.
pub fn exists_message(name: &str) -> String {
    format!(
        "A profile named '{name}' already exists. Switch to it with `hermes profile use {name}`, \
         see all profiles with `hermes profile list`, or choose a different name."
    )
}

fn seed_config(dir: &Path) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(dir)?;
    // Block-style seed: `{}` is a flow-style root the comment-preserving writer refuses to edit,
    // which made every fresh profile unusable for `config set`/`migrate`.
    writeln!(tmp, "model:")?;
    writeln!(tmp, "  provider: auto")?;
    writeln!(tmp, "  default: \"\"")?;
    tmp.persist_noclobber(dir.join(CONFIG_MARKER))?;
    Ok(())
}

impl Profiles {
    pub fn create_with(&self, name: &str, options: &CreateOptions) -> Result<PathBuf> {
        ensure!(
            !(options.no_skills && options.clone_from.is_some()),
            "--no-skills is mutually exclusive with --clone / --clone-from / --clone-all \
             (cloning explicitly copies skills from the source profile)."
        );
        let name = normalize(name)?;
        ensure!(
            name != DEFAULT,
            "Cannot create a profile named 'default' \u{2014} it is the built-in profile."
        );
        fs::create_dir_all(self.root.join("profiles"))?;
        let base = self.named_base()?;
        let target = base.join(&name);
        if fs::symlink_metadata(&target).is_ok() {
            bail!("{}", exists_message(&name));
        }
        if let Some(source) = &options.clone_from {
            ensure!(
                source.is_dir(),
                "Source profile does not exist at {}",
                source.display()
            );
        }
        // Hidden staging dir (`.name.staging-*` never normalises to a profile name): 0700.
        let staging = tempfile::Builder::new()
            .prefix(&format!(".{name}.staging-"))
            .tempdir_in(&base)
            .context("create profile staging directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(staging.path(), fs::Permissions::from_mode(0o700))?;
        }
        let dir = staging.path();
        self.build(dir, options)
            .with_context(|| format!("initialize profile {name}"))?;
        if fs::symlink_metadata(&target).is_ok() {
            bail!("{}", exists_message(&name));
        }
        fs::rename(dir, &target).with_context(|| format!("create profile {name}"))?;
        Ok(target)
    }

    fn build(&self, dir: &Path, options: &CreateOptions) -> Result<()> {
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
                profile_clone::clone_config_into(source, dir)?;
            }
            (None, _) => {
                for subdir in profile_clone::PROFILE_DIRS {
                    make_dir(&dir.join(subdir))?;
                }
            }
        }
        // The profile marker: a source without a config.yaml still yields a usable profile.
        if !dir.join(CONFIG_MARKER).exists() {
            seed_config(dir)?;
        }
        if options.no_skills {
            fs::write(dir.join(NO_BUNDLED_SKILLS_MARKER), b"")?;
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
        Ok(())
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
}

//! Rename and delete (`rename_profile`, `delete_profile`, `_stop_gateway_process`,
//! `_retarget_active_profile`: hermes_cli/profiles.py:1699-1801, 1904-1975, 2206-2309).
//!
//! Wrapper scripts are the CLI layer's concern (`~/.local/bin` is not profile state); this module
//! owns everything inside the state root.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use crate::gateway_pid;
use crate::profile_create::exists_message;
use crate::profile_meta::{MetaUpdate, read_meta, write_meta};
use crate::profiles::{DEFAULT, Profiles, normalize};

/// What `stop_gateway` did, for the caller to word.
#[derive(Debug, PartialEq)]
pub enum GatewayStop {
    NotRunning,
    Stopped(u32),
    ForceStopped(u32),
    /// The pid record names another profile's home (stale/poisoned record): not killed.
    Refused(u32),
    AlreadyStopped,
}

pub fn gateway_running(profile: &Path) -> bool {
    gateway_pid::read(profile).is_some_and(|record| gateway_pid::alive(&record))
}

/// Injectable process primitives for `_stop_gateway_process` so escalation tests stay
/// deterministic and never signal a real process or sleep. The default implementation uses
/// `gateway_pid` (SIGTERM/SIGKILL on Unix, `taskkill /T` then `taskkill /T /F` on Windows).
pub trait GatewayStopHooks {
    fn alive(&self, record: &gateway_pid::GatewayPid) -> bool {
        gateway_pid::alive(record)
    }
    fn terminate(&self, record: &gateway_pid::GatewayPid) {
        gateway_pid::terminate(record);
    }
    fn force_kill(&self, record: &gateway_pid::GatewayPid) {
        gateway_pid::force_kill(record);
    }
    fn sleep(&self, duration: Duration) {
        sleep(duration);
    }
}

/// Default OS-backed hooks (graceful terminate, 500 ms poll, then force kill).
pub struct SystemGatewayStopHooks;

impl GatewayStopHooks for SystemGatewayStopHooks {}

/// `_stop_gateway_process`: SIGTERM first, wait up to 10 s, then force.
pub fn stop_gateway(profile: &Path) -> GatewayStop {
    stop_gateway_with(profile, &SystemGatewayStopHooks)
}

/// `stop_gateway` with injectable process/liveness/sleep primitives.
pub fn stop_gateway_with(profile: &Path, hooks: &dyn GatewayStopHooks) -> GatewayStop {
    let Some(record) = gateway_pid::read(profile) else {
        return GatewayStop::NotRunning;
    };
    // Cross-profile kill refusal: the record's hermes_home stamp names the gateway's true owner.
    if let Some(home) = record.hermes_home.as_deref()
        && let (Ok(recorded), Ok(expected)) = (fs::canonicalize(home), fs::canonicalize(profile))
        && recorded != expected
    {
        return GatewayStop::Refused(record.pid);
    }
    if !hooks.alive(&record) {
        return GatewayStop::AlreadyStopped;
    }
    hooks.terminate(&record);
    for _ in 0..20 {
        hooks.sleep(Duration::from_millis(500));
        if !hooks.alive(&record) {
            return GatewayStop::Stopped(record.pid);
        }
    }
    hooks.force_kill(&record);
    GatewayStop::ForceStopped(record.pid)
}

/// Add owner write access to one path (and search/read on directories) so a read-only copy can be
/// removed. Symlinks are never followed or chmodded (the link itself can be unlinked).
#[allow(clippy::permissions_set_readonly_false)]
fn make_one_writable(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        let wanted = if metadata.is_dir() {
            mode | 0o700
        } else {
            mode | 0o200
        };
        if wanted != mode {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(wanted));
        }
    }
    #[cfg(not(unix))]
    {
        let mut permissions = metadata.permissions();
        if permissions.readonly() {
            permissions.set_readonly(false);
            let _ = fs::set_permissions(path, permissions);
        }
    }
}

/// Recursively make a tree writable without following symlinks; best-effort per entry.
fn make_tree_writable(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        return;
    }
    make_one_writable(path);
    if metadata.is_dir()
        && let Ok(entries) = fs::read_dir(path)
    {
        for entry in entries.flatten() {
            make_tree_writable(&entry.path());
        }
    }
}

/// `shutil.rmtree` with a short retry loop and a make-writable fallback: a read-only profile copy
/// (0555 dirs, 0444 files) and transient Windows lock/permission failures are retryable, and
/// symlinks in the tree are unlinked rather than followed. `sleeper` is injectable so tests stay
/// deterministic and never wait on a real timer.
pub(crate) fn remove_tree_with_retry(
    path: &Path,
    attempts: usize,
    sleeper: &dyn Fn(Duration),
) -> io::Result<()> {
    let attempts = attempts.max(1);
    let mut last_error = None;
    for attempt in 0..attempts {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let result = if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
        match result {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if fs::symlink_metadata(path).is_err() {
                    return Ok(());
                }
                make_tree_writable(path);
                if attempt + 1 < attempts {
                    sleeper(Duration::from_millis(300 * (attempt as u64 + 1)));
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("could not remove profile directory")))
}

/// Remove a profile directory or file tree, retrying transient failures after clearing read-only
/// bits. Returns an error naming the remaining path when removal still fails.
pub fn remove_tree(path: &Path) -> Result<()> {
    remove_tree_with_retry(path, 3, &sleep).map_err(|error| {
        anyhow::anyhow!(
            "Could not remove profile directory {}: {error}",
            path.display()
        )
    })
}

impl Profiles {
    /// `_existing_profile_dir`: `(canonical name, dir)` of an existing named profile.
    pub(crate) fn existing(&self, name: &str) -> Result<(String, PathBuf)> {
        let canon = normalize(name)?;
        match self.resolve(&canon) {
            Ok(dir) => Ok((canon, dir)),
            Err(_) => {
                bail!("No profile named '{canon}'. See your profiles with: hermes profile list")
            }
        }
    }

    /// `(name, dir)` for deleting; `default` is refused as upstream.
    pub fn delete_target(&self, name: &str) -> Result<(String, PathBuf)> {
        let canon = normalize(name)?;
        ensure!(
            canon != DEFAULT,
            "Cannot delete the default profile.\nTo remove everything, use: hermes uninstall"
        );
        self.existing(&canon)
    }

    /// `_retarget_active_profile`: when the sticky profile is `old`, point it at `new`.
    /// Never fails; true when it changed.
    pub fn retarget_active(&self, old: &str, new: &str) -> bool {
        if self.active().is_ok_and(|active| active == old) {
            return self.set_active(new).is_ok();
        }
        false
    }

    /// Remove a profile directory (after the caller stopped what runs in it).
    pub fn remove_dir(&self, dir: &Path) -> Result<()> {
        remove_tree(dir)
    }

    /// Everything `rename` refuses, checked up front so nothing is stopped for a doomed rename.
    pub fn rename_preflight(&self, old: &str, new: &str) -> Result<(String, PathBuf)> {
        let (old_canon, old_dir) = self.existing(old)?;
        let new_canon = normalize(new)?;
        ensure!(
            new_canon != DEFAULT,
            "Cannot rename to 'default' \u{2014} it is reserved."
        );
        if fs::symlink_metadata(self.named_base()?.join(&new_canon)).is_ok() {
            bail!("{}", exists_message(&new_canon));
        }
        Ok((old_canon, old_dir))
    }

    /// `rename_profile` for a named profile: move the directory and record the old name in
    /// `profile.yaml` (`previous_names`). The caller handles the gateway, wrapper and sticky
    /// pointer around it.
    pub fn rename(&self, old: &str, new: &str) -> Result<PathBuf> {
        let (old_canon, old_dir) = self.existing(old)?;
        ensure!(
            old_canon != DEFAULT,
            "use set_display_name for the default profile"
        );
        let new_canon = normalize(new)?;
        ensure!(
            new_canon != DEFAULT,
            "Cannot rename to 'default' \u{2014} it is reserved."
        );
        let new_dir = self.named_base()?.join(&new_canon);
        if fs::symlink_metadata(&new_dir).is_ok() {
            bail!("{}", exists_message(&new_canon));
        }
        fs::rename(&old_dir, &new_dir)
            .with_context(|| format!("rename profile {old_canon} to {new_canon}"))?;
        // Best-effort history: a metadata write failure must never fail the rename itself.
        let mut previous = read_meta(&new_dir).previous_names;
        previous.push(old_canon.clone());
        let _ = write_meta(
            &new_dir,
            &MetaUpdate {
                previous_names: Some(&previous),
                ..MetaUpdate::default()
            },
        );
        self.notify_profile_renamed(&old_canon, &new_canon, &new_dir);
        Ok(new_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rename_moves_the_directory_records_history_and_refuses_collisions() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        let old = profiles.create("old").unwrap();
        fs::write(old.join("memories/MEMORY.md"), "m").unwrap();
        profiles.create("taken").unwrap();
        assert!(
            profiles
                .rename("old", "taken")
                .unwrap_err()
                .to_string()
                .contains("already exists")
        );
        assert!(
            profiles
                .rename("ghost", "x")
                .unwrap_err()
                .to_string()
                .contains("No profile named 'ghost'")
        );
        assert!(profiles.rename("old", "default").is_err());
        let new = profiles.rename("old", "fresh").unwrap();
        assert!(new.ends_with("profiles/fresh") && !old.exists());
        assert!(new.join("memories/MEMORY.md").is_file());
        assert_eq!(read_meta(&new).previous_names, vec!["old"]);
        let again = profiles.rename("fresh", "newest").unwrap();
        assert_eq!(read_meta(&again).previous_names, vec!["old", "fresh"]);
    }

    #[test]
    fn deleting_default_is_refused_and_the_sticky_pointer_retargets() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        assert!(profiles.delete_target("default").is_err());
        profiles.create("work").unwrap();
        profiles.set_active("work").unwrap();
        let (name, dir) = profiles.delete_target(" Work ").unwrap();
        assert_eq!(name, "work");
        assert!(profiles.retarget_active("work", "default"));
        assert!(!profiles.retarget_active("work", "default"));
        profiles.remove_dir(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn a_pid_record_for_another_home_is_not_killed() {
        let state = tempdir().unwrap();
        let other = tempdir().unwrap();
        fs::write(
            state.path().join("gateway.pid"),
            format!(
                r#"{{"pid": {}, "kind": "hermes-gateway", "hermes_home": {:?}}}"#,
                std::process::id(),
                other.path().display().to_string()
            ),
        )
        .unwrap();
        assert_eq!(
            stop_gateway(state.path()),
            GatewayStop::Refused(std::process::id())
        );
        assert_eq!(stop_gateway(other.path()), GatewayStop::NotRunning);
    }
    struct FakeStopHooks {
        alive: std::cell::Cell<bool>,
        die_after_sleep: Option<usize>,
        terminate_calls: std::cell::Cell<usize>,
        force_calls: std::cell::Cell<usize>,
        sleep_calls: std::cell::Cell<usize>,
    }

    impl FakeStopHooks {
        fn alive(value: bool, die_after_sleep: Option<usize>) -> Self {
            Self {
                alive: std::cell::Cell::new(value),
                die_after_sleep,
                terminate_calls: std::cell::Cell::new(0),
                force_calls: std::cell::Cell::new(0),
                sleep_calls: std::cell::Cell::new(0),
            }
        }
    }

    impl GatewayStopHooks for FakeStopHooks {
        fn alive(&self, _record: &gateway_pid::GatewayPid) -> bool {
            self.alive.get()
        }
        fn terminate(&self, _record: &gateway_pid::GatewayPid) {
            self.terminate_calls.set(self.terminate_calls.get() + 1);
        }
        fn force_kill(&self, _record: &gateway_pid::GatewayPid) {
            self.force_calls.set(self.force_calls.get() + 1);
            self.alive.set(false);
        }
        fn sleep(&self, _duration: Duration) {
            let calls = self.sleep_calls.get() + 1;
            self.sleep_calls.set(calls);
            if self.die_after_sleep == Some(calls) {
                self.alive.set(false);
            }
        }
    }

    fn write_pid_record(root: &Path) {
        fs::write(
            root.join("gateway.pid"),
            r#"{"pid": 4242, "kind": "hermes-gateway"}"#,
        )
        .unwrap();
    }

    #[test]
    fn stop_gateway_escalates_after_the_graceful_poll_window() {
        let state = tempdir().unwrap();
        write_pid_record(state.path());
        let hooks = FakeStopHooks::alive(true, None);
        assert_eq!(
            stop_gateway_with(state.path(), &hooks),
            GatewayStop::ForceStopped(4242)
        );
        assert_eq!(hooks.terminate_calls.get(), 1);
        assert_eq!(hooks.sleep_calls.get(), 20);
        assert_eq!(hooks.force_calls.get(), 1);
    }

    #[test]
    fn stop_gateway_reports_graceful_stop_and_already_stopped_without_escalating() {
        let state = tempdir().unwrap();
        write_pid_record(state.path());
        let hooks = FakeStopHooks::alive(true, Some(2));
        assert_eq!(
            stop_gateway_with(state.path(), &hooks),
            GatewayStop::Stopped(4242)
        );
        assert_eq!(hooks.terminate_calls.get(), 1);
        assert_eq!(hooks.sleep_calls.get(), 2);
        assert_eq!(hooks.force_calls.get(), 0);

        let dead = FakeStopHooks::alive(false, None);
        assert_eq!(
            stop_gateway_with(state.path(), &dead),
            GatewayStop::AlreadyStopped
        );
        assert_eq!(dead.terminate_calls.get(), 0);
        assert_eq!(dead.force_calls.get(), 0);
        assert_eq!(dead.sleep_calls.get(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn remove_tree_clears_read_only_bits_and_does_not_follow_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let state = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let outside_file = outside.path().join("keep.txt");
        fs::write(&outside_file, "outside").unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        let dir = profiles.create("readonly").unwrap();
        fs::create_dir_all(dir.join("nested/deep")).unwrap();
        fs::write(dir.join("nested/deep/file.txt"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.join("link-out")).unwrap();
        fs::set_permissions(
            dir.join("nested/deep/file.txt"),
            fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        fs::set_permissions(dir.join("nested/deep"), fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(dir.join("nested"), fs::Permissions::from_mode(0o500)).unwrap();
        let sleeps = std::cell::Cell::new(0usize);
        remove_tree_with_retry(&dir, 2, &|_| sleeps.set(sleeps.get() + 1)).unwrap();
        assert!(!dir.exists());
        assert!(outside_file.is_file(), "removal must not follow a symlink");
        assert!(sleeps.get() <= 1);
        let file = state.path().join("plain-file");
        fs::write(&file, "x").unwrap();
        remove_tree(&file).unwrap();
        assert!(!file.exists());
    }
}

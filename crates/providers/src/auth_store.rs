//! Cross-process advisory lock for the profile's `auth.json` store.
//!
//! Mirrors upstream `hermes_cli/auth.py::_auth_store_lock` / `hermes_cli/auth_store_paths.py`:
//! every read-modify-write of `auth.json` takes an exclusive lock on a sibling
//! `<store>.lock` file created beside the real store target. Locks are reentrant per thread so
//! nested pool helpers (selection -> persist, seeding -> persist) never deadlock on the same
//! thread, while independent threads and processes serialize on the kernel lock.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use hermes_config::file_lock::FileLock;

thread_local! {
    static HELD_LOCKS: RefCell<HashMap<PathBuf, (usize, Option<FileLock>)>> =
        RefCell::new(HashMap::new());
}

/// The profile's `auth.json` path.
pub fn auth_path(profile_root: &Path) -> PathBuf {
    profile_root.join("auth.json")
}

/// `store_lock_path`: the lock file beside `auth.json`. A symlinked store locks beside its real
/// target when that directory is writable so homes sharing one store agree on one lock.
pub fn store_lock_path(auth_path: &Path) -> PathBuf {
    let link_lock = auth_path.with_extension("lock");
    match fs::symlink_metadata(auth_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            if let Ok(target) = fs::canonicalize(auth_path) {
                let shared = target.with_extension("lock");
                if shared == link_lock || shared.exists() || writable_dir(shared.parent()) {
                    return shared;
                }
            }
            link_lock
        }
        _ => link_lock,
    }
}

fn writable_dir(dir: Option<&Path>) -> bool {
    let Some(dir) = dir else {
        return false;
    };
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(format!(".hermes-lock-probe-{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn canonical_key(lock_path: &Path) -> PathBuf {
    fs::canonicalize(lock_path).unwrap_or_else(|_| lock_path.to_path_buf())
}

/// Holds the auth-store lock until dropped. Nested acquisitions on the same thread only bump a
/// depth counter and share the outer kernel lock.
pub struct AuthStoreLock {
    key: PathBuf,
    active: bool,
}

impl AuthStoreLock {
    /// Lock the profile's auth store.
    pub fn acquire(profile_root: &Path) -> io::Result<Self> {
        Self::acquire_path(&auth_path(profile_root))
    }

    /// Lock the store at `auth_path` (creating parent directories and the sibling lock file).
    pub fn acquire_path(auth_path: &Path) -> io::Result<Self> {
        let lock_path = store_lock_path(auth_path);
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let key = canonical_key(&lock_path);
        let nested = HELD_LOCKS.with(|held| {
            let mut held = held.borrow_mut();
            match held.get_mut(&key) {
                Some((depth, _)) => {
                    *depth += 1;
                    true
                }
                None => false,
            }
        });
        if !nested {
            let file = FileLock::acquire(&lock_path).map_err(io::Error::other)?;
            let key = canonical_key(&lock_path);
            HELD_LOCKS.with(|held| {
                held.borrow_mut().insert(key.clone(), (1, Some(file)));
            });
            return Ok(Self { key, active: true });
        }
        Ok(Self { key, active: true })
    }
}

impl Drop for AuthStoreLock {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        HELD_LOCKS.with(|held| {
            let mut held = held.borrow_mut();
            let remove = match held.get_mut(&self.key) {
                Some((depth, _)) if *depth > 1 => {
                    *depth -= 1;
                    false
                }
                Some(_) => true,
                None => false,
            };
            if remove {
                held.remove(&self.key);
            }
        });
    }
}

/// Whether `path` is the auth store of `profile_root` (used by tests).
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn reentrant_acquire_in_one_thread_keeps_one_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let outer = AuthStoreLock::acquire(root).unwrap();
        let inner = AuthStoreLock::acquire(root).unwrap();
        assert!(store_lock_path(&auth_path(root)).exists());
        drop(inner);
        drop(outer);
        // Reacquiring after the outermost guard drops succeeds immediately.
        let _again = AuthStoreLock::acquire(root).unwrap();
    }

    #[test]
    fn independent_threads_serialize_on_the_same_store_lock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let entered = Arc::new(Mutex::new(Vec::<&'static str>::new()));

        let holder_root = root.clone();
        let holder_entered = entered.clone();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = AuthStoreLock::acquire(&holder_root).unwrap();
            holder_entered.lock().unwrap().push("holder-in");
            release_rx.recv().unwrap();
            holder_entered.lock().unwrap().push("holder-out");
        });

        // Wait until the holder has the lock, then start a waiter and let the test release it
        // only after the waiter has attempted acquisition.
        while entered.lock().unwrap().is_empty() {
            std::thread::yield_now();
        }
        let waiter_root = root.clone();
        let waiter_entered = entered.clone();
        let (waiter_started_tx, waiter_started_rx) = std::sync::mpsc::channel::<()>();
        let waiter = std::thread::spawn(move || {
            waiter_started_tx.send(()).unwrap();
            let _guard = AuthStoreLock::acquire(&waiter_root).unwrap();
            waiter_entered.lock().unwrap().push("waiter-in");
        });
        waiter_started_rx.recv().unwrap();
        // Give the waiter a chance to reach the kernel lock call; the result order proves it did
        // not enter its critical section before the holder released the lock.
        std::thread::yield_now();
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        waiter.join().unwrap();
        assert_eq!(
            *entered.lock().unwrap(),
            ["holder-in", "holder-out", "waiter-in"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_store_lock_resolves_to_the_target_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("shared");
        fs::create_dir_all(&real).unwrap();
        let real_store = real.join("auth.json");
        fs::write(&real_store, "{}").unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let link = home.join("auth.json");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_store, &link).unwrap();
        #[cfg(unix)]
        {
            let lock = store_lock_path(&link);
            assert_eq!(
                lock.file_name().and_then(|name| name.to_str()),
                Some("auth.lock")
            );
            assert_eq!(
                lock.parent().and_then(|dir| fs::canonicalize(dir).ok()),
                fs::canonicalize(&real).ok()
            );
            let _guard = AuthStoreLock::acquire_path(&link).unwrap();
            assert!(real_store.with_extension("lock").exists());
        }
    }
}

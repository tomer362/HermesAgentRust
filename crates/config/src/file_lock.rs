//! Cross-process advisory lock on a sibling lock file (upstream `_FileLock` / `flock` around
//! the hook allowlist, webhook subscription and vault read-modify-write).

use std::fs::{File, OpenOptions};
use std::path::Path;

use anyhow::{Context, Result};

/// Holds an exclusive lock until dropped.
pub struct FileLock(File);

impl FileLock {
    pub fn acquire(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("open lock file {}", path.display()))?;
        file.lock()
            .with_context(|| format!("lock {}", path.display()))?;
        Ok(Self(file))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

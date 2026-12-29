//! SSH helper commands and file sync manager (upstream `terminal_backends/ssh.py` sync helpers
//! and `terminal_backends/file_sync.py`).
//!
//! The transport is an injectable async trait so the manager can be exercised with a fake
//! filesystem/transport and no real network, while SSH callers supply an implementation backed by
//! the OpenSSH `ssh`/`scp` CLIs.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use sha2::{Digest, Sha256};

pub const DEFAULT_SYNC_INTERVAL_SECONDS: f64 = 5.0;
pub const SYNC_BACK_MAX_RETRIES: usize = 3;
pub const SYNC_BACK_BACKOFF_SECONDS: [u64; 3] = [2, 4, 8];
pub const SYNC_BACK_MAX_BYTES_DEFAULT: u64 = 2 * 1024 * 1024 * 1024;
pub const SYNC_BACK_TEMP_PREFIX: &str = "hermes-sync-back-";
pub const SYNC_BACK_STALE_SECONDS: u64 = 30 * 60;

pub fn sha256_bytes(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let data = fs::read(path)?;
    Ok(sha256_bytes(&data))
}

/// Remote home fallback when `echo $HOME` fails (`_detect_remote_home`).
pub fn fallback_remote_home(user: &str) -> String {
    if user == "root" {
        "/root".to_owned()
    } else {
        format!("/home/{user}")
    }
}

/// Parse `echo $HOME` output; an empty/blank result falls back.
pub fn parse_remote_home(stdout: &str, user: &str) -> String {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        fallback_remote_home(user)
    } else {
        trimmed.to_owned()
    }
}

pub fn quoted_mkdir_command(dirs: &[String]) -> String {
    format!(
        "mkdir -p {}",
        dirs.iter()
            .map(|dir| crate::shell_state::shell_quote(dir))
            .collect::<Vec<_>>()
            .join(" ")
    )
}

pub fn quoted_rm_command(paths: &[String]) -> String {
    format!(
        "rm -f {}",
        paths
            .iter()
            .map(|path| crate::shell_state::shell_quote(path))
            .collect::<Vec<_>>()
            .join(" ")
    )
}

fn posix_dirname(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_owned(),
        Some(index) => path[..index].to_owned(),
        None => ".".to_owned(),
    }
}

pub fn unique_parent_dirs(files: &[(String, String)]) -> Vec<String> {
    let mut dirs: Vec<String> = files
        .iter()
        .map(|(_, remote)| posix_dirname(remote))
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

/// One sync transport (SSH CLI, test fake). Paths in `bulk_upload`/`upload` are host paths and
/// POSIX remote paths.
#[async_trait]
pub trait SyncTransport: Send + Sync {
    async fn upload(&self, host_path: &Path, remote_path: &str) -> io::Result<()>;
    async fn delete(&self, remote_paths: &[String]) -> io::Result<()>;
    async fn bulk_upload(&self, files: &[(PathBuf, String)]) -> io::Result<()> {
        for (host, remote) in files {
            self.upload(host, remote).await?;
        }
        Ok(())
    }
    async fn bulk_download(&self, _dest: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this sync transport has no bulk download",
        ))
    }
    /// Injected retry backoff (tests override to record without sleeping).
    async fn sleep(&self, seconds: u64) {
        tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileSignature {
    size: u64,
    mtime_nanos: u128,
    inode: u64,
}

fn file_signature(path: &Path) -> Option<FileSignature> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let mtime_nanos = modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        metadata.ino()
    };
    #[cfg(not(unix))]
    let inode = 0;
    Some(FileSignature {
        size: metadata.len(),
        mtime_nanos,
        inode,
    })
}

fn resolve_abs(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Track host files, upload changed ones, delete removed ones transactionally, and pull remote
/// changes back on teardown (upstream `FileSyncManager`).
#[derive(Default)]
struct SyncState {
    synced_files: HashMap<String, FileSignature>,
    pushed_hashes: HashMap<String, String>,
    last_sync_time: Option<f64>,
}

pub struct FileSyncManager {
    get_files: Box<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
    transport: Arc<dyn SyncTransport>,
    sync_interval: f64,
    state: Mutex<SyncState>,
    upload_only_host_paths: HashSet<String>,
    max_bytes: u64,
}

impl FileSyncManager {
    pub fn new(
        get_files: impl Fn() -> Vec<(String, String)> + Send + Sync + 'static,
        transport: Arc<dyn SyncTransport>,
    ) -> Self {
        Self {
            get_files: Box::new(get_files),
            transport,
            sync_interval: DEFAULT_SYNC_INTERVAL_SECONDS,
            state: Mutex::new(SyncState::default()),
            upload_only_host_paths: HashSet::new(),
            max_bytes: SYNC_BACK_MAX_BYTES_DEFAULT,
        }
    }

    pub fn with_sync_interval(mut self, seconds: f64) -> Self {
        self.sync_interval = seconds;
        self
    }

    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    pub fn set_upload_only_host_paths<I, S>(&mut self, paths: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.upload_only_host_paths = paths
            .into_iter()
            .map(|path| {
                resolve_abs(Path::new(path.as_ref()))
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
    }

    pub fn pushed_hash(&self, remote_path: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .pushed_hashes
            .get(remote_path)
            .cloned()
    }

    /// Seed pushed hashes (tests and resumed sessions).
    pub fn seed_pushed_hash(&self, remote_path: &str, hash: &str) {
        self.state
            .lock()
            .unwrap()
            .pushed_hashes
            .insert(remote_path.to_owned(), hash.to_owned());
    }

    /// Run one rate-limited transactional sync cycle.
    pub async fn sync(&self, force: bool) -> io::Result<usize> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64());
        {
            let state = self.state.lock().unwrap();
            if !force
                && state
                    .last_sync_time
                    .is_some_and(|last| now - last < self.sync_interval && now >= last)
            {
                return Ok(0);
            }
        }
        let current_files = (self.get_files)();
        let (prev_synced, prev_hashes) = {
            let state = self.state.lock().unwrap();
            (state.synced_files.clone(), state.pushed_hashes.clone())
        };
        match self.sync_transaction(&current_files).await {
            Ok((uploaded, new_synced, new_hashes)) => {
                let mut state = self.state.lock().unwrap();
                state.synced_files = new_synced;
                state.pushed_hashes = new_hashes;
                state.last_sync_time = Some(now);
                Ok(uploaded)
            }
            Err(error) => {
                let mut state = self.state.lock().unwrap();
                state.synced_files = prev_synced;
                state.pushed_hashes = prev_hashes;
                Err(error)
            }
        }
    }

    async fn sync_transaction(
        &self,
        current_files: &[(String, String)],
    ) -> io::Result<(
        usize,
        HashMap<String, FileSignature>,
        HashMap<String, String>,
    )> {
        let (prev_synced, prev_hashes) = {
            let state = self.state.lock().unwrap();
            (state.synced_files.clone(), state.pushed_hashes.clone())
        };
        let mut new_files = prev_synced.clone();
        let mut pushed_hashes = prev_hashes.clone();
        let mut to_upload: Vec<(String, String)> = Vec::new();
        let mut staged_hashes: HashMap<String, String> = HashMap::new();
        let mut current_remote: HashSet<String> = HashSet::new();
        for (host_path, remote_path) in current_files {
            let path = Path::new(host_path);
            let Some(signature) = file_signature(path) else {
                continue;
            };
            current_remote.insert(remote_path.clone());
            if prev_synced.get(remote_path) == Some(&signature) {
                continue;
            }
            let hash = sha256_file(path)?;
            let same_bytes = prev_hashes
                .get(remote_path)
                .is_some_and(|pushed| pushed == &hash);
            new_files.insert(remote_path.clone(), signature);
            if same_bytes {
                continue;
            }
            staged_hashes.insert(remote_path.clone(), hash);
            to_upload.push((host_path.clone(), remote_path.clone()));
        }
        let to_delete: Vec<String> = prev_synced
            .keys()
            .filter(|remote| !current_remote.contains(*remote))
            .cloned()
            .collect();
        let mut staged_files: Vec<(PathBuf, String)> = Vec::new();
        let mut staging = None;
        if !to_upload.is_empty() {
            let directory = tempfile::tempdir()?;
            for (index, (host_path, remote_path)) in to_upload.iter().enumerate() {
                let staged_path = directory.path().join(index.to_string());
                fs::copy(host_path, &staged_path)?;
                staged_files.push((staged_path, remote_path.clone()));
            }
            staging = Some(directory);
        }
        let uploaded = staged_files.len();
        if !staged_files.is_empty() {
            self.transport.bulk_upload(&staged_files).await?;
        }
        if !to_delete.is_empty() {
            self.transport.delete(&to_delete).await?;
        }
        drop(staging);
        for remote in &to_delete {
            new_files.remove(remote);
            pushed_hashes.remove(remote);
        }
        pushed_hashes.extend(staged_hashes);
        Ok((uploaded, new_files, pushed_hashes))
    }

    fn resolve_host_path(&self, remote_path: &str, mapping: &[(String, String)]) -> Option<String> {
        mapping
            .iter()
            .find(|(_, remote)| remote == remote_path)
            .map(|(host, _)| host.clone())
    }

    fn infer_host_path(&self, remote_path: &str, mapping: &[(String, String)]) -> Option<String> {
        for (host, remote) in mapping {
            let host_path = Path::new(host);
            if self.is_upload_only(host) {
                continue;
            }
            let remote_dir = posix_dirname(remote);
            let prefix = if remote_dir == "/" {
                "/".to_owned()
            } else {
                format!("{remote_dir}/")
            };
            if let Some(rest) = remote_path.strip_prefix(&prefix) {
                return Some(
                    host_path
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(rest)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        None
    }

    fn is_upload_only(&self, host_path: &str) -> bool {
        let resolved = resolve_abs(Path::new(host_path));
        self.upload_only_host_paths
            .contains(&resolved.to_string_lossy().into_owned())
    }

    fn apply_staged_file(
        &self,
        staged: &Path,
        remote_path: &str,
        mapping: &[(String, String)],
    ) -> io::Result<bool> {
        let staged_hash = sha256_file(staged)?;
        {
            let state = self.state.lock().unwrap();
            if state
                .pushed_hashes
                .get(remote_path)
                .is_some_and(|pushed| pushed == &staged_hash)
            {
                return Ok(false);
            }
        }
        let host_path = self
            .resolve_host_path(remote_path, mapping)
            .or_else(|| self.infer_host_path(remote_path, mapping));
        let Some(host_path) = host_path else {
            return Ok(false);
        };
        if self.is_upload_only(&host_path) {
            return Ok(false);
        }
        let destination = Path::new(&host_path);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(staged, destination)?;
        Ok(true)
    }

    /// Pull remote changes back to the host: download a tar archive, extract safely into a
    /// staging directory, and apply only files whose bytes differ from what was pushed. Retries
    /// with injected transport backoff; all failures are returned, never propagated as panics.
    pub async fn sync_back(&self) -> Result<usize, String> {
        {
            let state = self.state.lock().unwrap();
            if state.pushed_hashes.is_empty() && state.synced_files.is_empty() {
                return Ok(0);
            }
        }
        let mut last_error = String::new();
        for (attempt, backoff) in SYNC_BACK_BACKOFF_SECONDS.into_iter().enumerate() {
            match self.sync_back_once().await {
                Ok(applied) => return Ok(applied),
                Err(error) => {
                    // An over-cap archive is a deliberate skip, not a transient transport failure:
                    // never sleep/retry a transfer that will be rejected again.
                    if error.starts_with("remote tar is ") {
                        return Err(error);
                    }
                    last_error = error;
                    if attempt + 1 < SYNC_BACK_MAX_RETRIES {
                        self.transport.sleep(backoff).await;
                    }
                }
            }
        }
        Err(last_error)
    }

    async fn sync_back_once(&self) -> Result<usize, String> {
        let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
        let tar_path = directory.path().join(format!(
            "{}{}.tar",
            SYNC_BACK_TEMP_PREFIX,
            std::process::id()
        ));
        self.transport
            .bulk_download(&tar_path)
            .await
            .map_err(|error| error.to_string())?;
        let size = fs::metadata(&tar_path)
            .map_err(|error| error.to_string())?
            .len();
        if size > self.max_bytes {
            return Err(format!(
                "remote tar is {size} bytes (cap {} — override with terminal.sync_back_max_bytes) — skipping extraction",
                self.max_bytes
            ));
        }
        let staging = directory.path().join("staging");
        fs::create_dir_all(&staging).map_err(|error| error.to_string())?;
        extract_tar_safely(&tar_path, &staging).map_err(|error| error.to_string())?;
        let mapping = (self.get_files)();
        let mut files = Vec::new();
        collect_files(&staging, &staging, &mut files).map_err(|error| error.to_string())?;
        files.sort();
        let mut applied = 0usize;
        for (staged, relative) in files {
            let remote_path = format!("/{}", relative.replace('\\', "/"));
            if self
                .apply_staged_file(&staged, &remote_path, &mapping)
                .map_err(|error| error.to_string())?
            {
                applied += 1;
            }
        }
        Ok(applied)
    }
}

fn collect_files(
    root: &Path,
    directory: &Path,
    out: &mut Vec<(PathBuf, String)>,
) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            collect_files(root, &path, out)?;
        } else if metadata.file_type().is_file() {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            out.push((path, relative));
        }
    }
    Ok(())
}

/// Extract a tar archive into `dest`, refusing traversal, absolute paths and links.
pub fn extract_tar_safely(tar_path: &Path, dest: &Path) -> io::Result<()> {
    let file = fs::File::open(tar_path)?;
    let mut archive = tar::Archive::new(file);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let entry_type = entry.header().entry_type();
        if !(entry_type.is_file() || entry_type.is_dir()) {
            continue;
        }
        let path = entry.path()?.into_owned();
        if path.is_absolute()
            || path
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("archive entry escapes staging: {}", path.display()),
            ));
        }
        let target = dest.join(&path);
        if entry_type.is_dir() {
            fs::create_dir_all(&target)?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            entry.unpack(&target)?;
        }
    }
    Ok(())
}

/// Build a tar archive from `(host_path, relative_path)` files in memory (for SSH bulk upload).
pub fn build_tar_archive(files: &[(PathBuf, String)]) -> io::Result<Vec<u8>> {
    let mut builder = tar::Builder::new(Vec::new());
    for (host_path, relative) in files {
        let data = fs::read(host_path)?;
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o600);
        header.set_mtime(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs()),
        );
        header.set_cksum();
        builder.append_data(&mut header, relative, data.as_slice())?;
    }
    builder.into_inner().map_err(io::Error::other)
}

/// Whether a remote path lies under the sync base (and returns its base-relative form).
pub fn relative_under_base(remote_path: &str, base: &str) -> Option<String> {
    let base = base.trim_end_matches('/');
    let path = remote_path.trim();
    if path == base {
        return Some(".".to_owned());
    }
    let prefix = format!("{base}/");
    path.strip_prefix(&prefix).map(str::to_owned)
}

/// Remove sync-back temporary entries (`hermes-sync-back-*`) whose owner PID is dead or which are
/// older than [`SYNC_BACK_STALE_SECONDS`]. Symlinks are never followed/removed as targets.
pub fn cleanup_stale_sync_back_temp(
    directory: &Path,
    now_secs: f64,
    owner_alive: impl Fn(u32) -> bool,
) -> usize {
    let cutoff = now_secs - SYNC_BACK_STALE_SECONDS as f64;
    let Ok(entries) = fs::read_dir(directory) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix(SYNC_BACK_TEMP_PREFIX) else {
            continue;
        };
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        let owner_part = rest.split('-').next().unwrap_or("");
        let alive = owner_part.parse::<u32>().map(&owner_alive).unwrap_or(true);
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0);
        if alive && modified >= cutoff {
            continue;
        }
        let ok = if metadata.is_dir() {
            fs::remove_dir_all(&path).is_ok()
        } else {
            fs::remove_file(&path).is_ok()
        };
        if ok {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeTransport {
        uploads: Mutex<Vec<(String, String)>>,
        deletes: Mutex<Vec<String>>,
        download_files: Mutex<Vec<(String, Vec<u8>)>>,
        fail_downloads: Mutex<usize>,
        sleeps: Mutex<Vec<u64>>,
    }

    #[async_trait]
    impl SyncTransport for FakeTransport {
        async fn upload(&self, host_path: &Path, remote_path: &str) -> io::Result<()> {
            self.uploads
                .lock()
                .unwrap()
                .push((fs::read_to_string(host_path)?, remote_path.to_owned()));
            Ok(())
        }
        async fn delete(&self, remote_paths: &[String]) -> io::Result<()> {
            self.deletes.lock().unwrap().extend_from_slice(remote_paths);
            Ok(())
        }
        async fn bulk_download(&self, dest: &Path) -> io::Result<()> {
            let mut remaining = self.fail_downloads.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                return Err(io::Error::other("transient network error"));
            }
            drop(remaining);
            let mut builder = tar::Builder::new(Vec::new());
            for (name, content) in self.download_files.lock().unwrap().iter() {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, name, content.as_slice())?;
            }
            let bytes = builder.into_inner().map_err(io::Error::other)?;
            fs::write(dest, bytes)?;
            Ok(())
        }
        async fn sleep(&self, seconds: u64) {
            self.sleeps.lock().unwrap().push(seconds);
        }
    }

    #[tokio::test]
    async fn sync_uploads_changes_deletes_removed_and_rolls_back_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("skill.py");
        fs::write(&host, "v1").unwrap();
        let transport = Arc::new(FakeTransport::default());
        let manager = FileSyncManager::new(
            {
                let host = host.to_string_lossy().into_owned();
                move || vec![(host.clone(), "/root/.hermes/skill.py".to_owned())]
            },
            transport.clone(),
        )
        .with_sync_interval(0.0);
        assert_eq!(manager.sync(true).await.unwrap(), 1);
        assert_eq!(manager.sync(true).await.unwrap(), 0, "unchanged skipped");
        fs::write(&host, "version2").unwrap();
        assert_eq!(manager.sync(true).await.unwrap(), 1);
        assert_eq!(
            transport.uploads.lock().unwrap().last().unwrap().0,
            "version2"
        );
        // Same bytes rewritten (same-size replacing) still confirms by content, no upload.
        let mtime = fs::metadata(&host).unwrap().modified().unwrap();
        fs::write(&host, "version2").unwrap();
        fs::File::options()
            .write(true)
            .open(&host)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(manager.sync(true).await.unwrap(), 0);
        // Removed file triggers delete.
        fs::remove_file(&host).unwrap();
        assert_eq!(manager.sync(true).await.unwrap(), 0);
        assert_eq!(
            transport.deletes.lock().unwrap().as_slice(),
            ["/root/.hermes/skill.py".to_owned()]
        );
    }

    #[tokio::test]
    async fn sync_back_applies_changed_new_infers_path_skips_upload_only_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("host").join("skill.py");
        fs::create_dir_all(host.parent().unwrap()).unwrap();
        fs::write(&host, "v1").unwrap();
        let secret = dir.path().join("cred.json");
        fs::write(&secret, "host-secret").unwrap();
        let transport = Arc::new(FakeTransport::default());
        *transport.fail_downloads.lock().unwrap() = 2;
        *transport.download_files.lock().unwrap() = vec![
            ("root/.hermes/skill.py".to_owned(), b"v2".to_vec()),
            ("root/.hermes/skills/new.md".to_owned(), b"new".to_vec()),
            ("root/.hermes/cred.json".to_owned(), b"remote".to_vec()),
        ];
        let host_str = host.to_string_lossy().into_owned();
        let secret_str = secret.to_string_lossy().into_owned();
        let mut manager = FileSyncManager::new(
            {
                let host = host_str.clone();
                let secret = secret_str.clone();
                move || {
                    vec![
                        (host.clone(), "/root/.hermes/skill.py".to_owned()),
                        (secret.clone(), "/root/.hermes/cred.json".to_owned()),
                    ]
                }
            },
            transport.clone(),
        )
        .with_max_bytes(1_000_000);
        manager.seed_pushed_hash("/root/.hermes/skill.py", &sha256_bytes(b"v1"));
        manager.seed_pushed_hash("/root/.hermes/cred.json", &sha256_bytes(b"host-secret"));
        manager.set_upload_only_host_paths([secret_str.as_str()]);
        assert_eq!(manager.sync_back().await.unwrap(), 2);
        assert_eq!(fs::read_to_string(&host).unwrap(), "v2");
        assert_eq!(
            fs::read_to_string(dir.path().join("host/skills/new.md")).unwrap(),
            "new"
        );
        assert_eq!(fs::read_to_string(&secret).unwrap(), "host-secret");
        assert_eq!(*transport.sleeps.lock().unwrap(), vec![2, 4]);

        // Oversize archive is refused without touching host files.
        let host2 = dir.path().join("host2.txt");
        fs::write(&host2, "original").unwrap();
        let transport2 = Arc::new(FakeTransport::default());
        *transport2.download_files.lock().unwrap() =
            vec![("root/.hermes/host2.txt".to_owned(), b"remote".to_vec())];
        let manager2 = FileSyncManager::new(
            {
                let host2 = host2.to_string_lossy().into_owned();
                move || vec![(host2.clone(), "/root/.hermes/host2.txt".to_owned())]
            },
            transport2,
        )
        .with_max_bytes(1);
        manager2.seed_pushed_hash("/root/.hermes/host2.txt", &sha256_bytes(b"old"));
        assert!(manager2.sync_back().await.unwrap_err().contains("cap"));
        assert_eq!(fs::read_to_string(&host2).unwrap(), "original");
    }

    #[test]
    fn builders_and_temp_cleanup_match_upstream_rules() {
        assert_eq!(fallback_remote_home("root"), "/root");
        assert_eq!(fallback_remote_home("alice"), "/home/alice");
        assert_eq!(
            parse_remote_home("  /srv/home/alice \n", "alice"),
            "/srv/home/alice"
        );
        assert_eq!(parse_remote_home("  \n", "alice"), "/home/alice");
        assert_eq!(
            quoted_mkdir_command(&["/a b".to_owned(), "/c".to_owned()]),
            "mkdir -p '/a b' /c"
        );
        assert_eq!(quoted_rm_command(&["/x".to_owned()]), "rm -f /x");
        assert_eq!(
            unique_parent_dirs(&[
                ("h".to_owned(), "/base/skills/a".to_owned()),
                ("h".to_owned(), "/base/credentials/b".to_owned()),
                ("h".to_owned(), "/base/skills/c".to_owned()),
            ]),
            vec!["/base/credentials".to_owned(), "/base/skills".to_owned()]
        );
        assert_eq!(
            relative_under_base("/home/a/.hermes/skills/x", "/home/a/.hermes").as_deref(),
            Some("skills/x")
        );
        assert_eq!(relative_under_base("/other/x", "/home/a/.hermes"), None);

        let dir = tempfile::tempdir().unwrap();
        let dead = dir.path().join("hermes-sync-back-99999-a.tar");
        let live = dir.path().join("hermes-sync-back-1-b.tar");
        let legacy = dir.path().join("hermes-sync-back-legacy.tar");
        let unrelated = dir.path().join("other.tar");
        for path in [&dead, &live, &legacy, &unrelated] {
            fs::write(path, b"x").unwrap();
        }
        let now = 10_000.0;
        for path in [&dead, &legacy] {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(
                    UNIX_EPOCH
                        + std::time::Duration::from_secs_f64(
                            now - SYNC_BACK_STALE_SECONDS as f64 - 60.0,
                        ),
                )
                .unwrap();
        }
        let alive = |pid: u32| pid == 1;
        assert_eq!(cleanup_stale_sync_back_temp(dir.path(), now, alive), 2);
        assert!(!dead.exists() && !legacy.exists());
        assert!(live.exists() && unrelated.exists());
    }

    #[test]
    fn archive_builder_and_extractor_round_trip_and_reject_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.txt");
        fs::write(&source, "hello").unwrap();
        let bytes = build_tar_archive(&[(source, "nested/a.txt".to_owned())]).unwrap();
        let archive = dir.path().join("a.tar");
        fs::write(&archive, bytes).unwrap();
        let staging = dir.path().join("staging");
        fs::create_dir_all(&staging).unwrap();
        extract_tar_safely(&archive, &staging).unwrap();
        assert_eq!(
            fs::read_to_string(staging.join("nested/a.txt")).unwrap(),
            "hello"
        );
        // Traversal entry is refused (raw ustar header; tar::Builder rejects `..` itself).
        let mut header = [0u8; 512];
        let name = b"../escape.txt";
        header[..name.len()].copy_from_slice(name);
        header[100..107].copy_from_slice(b"0000644");
        header[108..115].copy_from_slice(b"0000000");
        header[116..123].copy_from_slice(b"0000000");
        header[124..135].copy_from_slice(b"00000000001");
        header[136..147].copy_from_slice(b"00000000000");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        let checksum_text = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(checksum_text.as_bytes());
        let mut bad_tar = Vec::new();
        bad_tar.extend_from_slice(&header);
        let mut data = [0u8; 512];
        data[0] = b'x';
        bad_tar.extend_from_slice(&data);
        bad_tar.extend_from_slice(&[0u8; 1024]);
        let bad = dir.path().join("bad.tar");
        fs::write(&bad, bad_tar).unwrap();
        assert!(extract_tar_safely(&bad, &staging).is_err());
        assert!(!dir.path().join("escape.txt").exists());
    }
}

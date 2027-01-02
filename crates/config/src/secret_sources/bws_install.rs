//! Pinned `bws` (Bitwarden Secrets Manager CLI) acquisition (`pm/security_packages.py` +
//! `pm/lock.json` at pinned upstream).
//!
//! Acquisition is bounded and deterministic: one pinned release (`bws-v2.0.0`), per-platform
//! archive URL + SHA-256 from upstream's PM lock, SHA-256 verification before extraction, a
//! bounds-checked ZIP reader for the single executable entry (stored or deflated, CRC verified,
//! path-traversal and symlink entries rejected), atomic install into
//! `<profile>/tools/bws/<version>/<target>/<binary>` (`0755`), and a `bws --version` probe through
//! the shared [`CommandRunner`] seam. Downloader, extractor and runner are injectable so tests
//! never touch the network, the filesystem outside temp dirs, or real executables.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use flate2::Crc;
use flate2::read::DeflateDecoder;
use sha2::{Digest, Sha256};

use super::command::{CommandOutput, CommandRequest, CommandRunner, build_minimal_provider_env};

pub const BWS_VERSION: &str = "2.0.0";
pub const MAX_BWS_ARCHIVE_BYTES: usize = 128 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 1024;
const CURL_ENV_ALLOW: [&str; 12] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
];

/// One pinned release artifact (upstream `pm/lock.json` `bws` entry).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BwsArtifact {
    pub target: &'static str,
    pub version: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub binary_name: &'static str,
}

static ARTIFACTS: [BwsArtifact; 8] = [
    BwsArtifact {
        target: "darwin-arm64",
        version: BWS_VERSION,
        url: "https://github.com/bitwarden/sdk-sm/releases/download/bws-v2.0.0/bws-macos-universal-2.0.0.zip",
        sha256: "67ab9bc345e2ec3b5dfddd116f938fdab79538042623a6bcca5ca0c1b0c42d95",
        binary_name: "bws",
    },
    BwsArtifact {
        target: "darwin-x64",
        version: BWS_VERSION,
        url: "https://github.com/bitwarden/sdk-sm/releases/download/bws-v2.0.0/bws-macos-universal-2.0.0.zip",
        sha256: "67ab9bc345e2ec3b5dfddd116f938fdab79538042623a6bcca5ca0c1b0c42d95",
        binary_name: "bws",
    },
    BwsArtifact {
        target: "linux-arm64",
        version: BWS_VERSION,
        url: "https://github.com/bitwarden/sdk-sm/releases/download/bws-v2.0.0/bws-aarch64-unknown-linux-musl-2.0.0.zip",
        sha256: "de61bfbacbcf6e3648ddc8dbd6ca8bb2245438ccf5f94d54129997528f5a752d",
        binary_name: "bws",
    },
    BwsArtifact {
        target: "linux-x64",
        version: BWS_VERSION,
        url: "https://github.com/bitwarden/sdk-sm/releases/download/bws-v2.0.0/bws-x86_64-unknown-linux-musl-2.0.0.zip",
        sha256: "ea6eb18f1270388f12d15a35f919ccb3488d32a777433baefe883d561f46fc73",
        binary_name: "bws",
    },
    BwsArtifact {
        target: "win32-arm64",
        version: BWS_VERSION,
        url: "https://github.com/bitwarden/sdk-sm/releases/download/bws-v2.0.0/bws-aarch64-pc-windows-msvc-2.0.0.zip",
        sha256: "1a02fca3a855ba32d8f0c40813af8da705cf1e7cf9b932164959531e57eccbe0",
        binary_name: "bws.exe",
    },
    BwsArtifact {
        target: "win32-x64",
        version: BWS_VERSION,
        url: "https://github.com/bitwarden/sdk-sm/releases/download/bws-v2.0.0/bws-x86_64-pc-windows-msvc-2.0.0.zip",
        sha256: "4284944f3b0c7b97a4d4105c715cd814c744ceff0405481a213937955e31d866",
        binary_name: "bws.exe",
    },
    BwsArtifact {
        target: "linux-arm64-musl",
        version: BWS_VERSION,
        url: "https://github.com/bitwarden/sdk-sm/releases/download/bws-v2.0.0/bws-aarch64-unknown-linux-musl-2.0.0.zip",
        sha256: "de61bfbacbcf6e3648ddc8dbd6ca8bb2245438ccf5f94d54129997528f5a752d",
        binary_name: "bws",
    },
    BwsArtifact {
        target: "linux-x64-musl",
        version: BWS_VERSION,
        url: "https://github.com/bitwarden/sdk-sm/releases/download/bws-v2.0.0/bws-x86_64-unknown-linux-musl-2.0.0.zip",
        sha256: "ea6eb18f1270388f12d15a35f919ccb3488d32a777433baefe883d561f46fc73",
        binary_name: "bws",
    },
];

/// Target key in upstream `pm/lock.json` terms (`darwin`/`linux`/`win32` + arch).
pub fn target_key(os: &str, arch: &str) -> Option<String> {
    let os = match os.trim().to_ascii_lowercase().as_str() {
        "macos" | "darwin" => "darwin",
        "linux" => "linux",
        "windows" | "win32" => "win32",
        _ => return None,
    };
    let arch = match arch.trim().to_ascii_lowercase().as_str() {
        "aarch64" | "arm64" => "arm64",
        "x86_64" | "x64" | "amd64" => "x64",
        _ => return None,
    };
    Some(format!("{os}-{arch}"))
}

/// Pinned artifact for one OS/architecture pair.
pub fn artifact_for_target(os: &str, arch: &str) -> Option<&'static BwsArtifact> {
    let key = target_key(os, arch)?;
    ARTIFACTS
        .iter()
        .find(|artifact| artifact.target == key && !artifact.target.ends_with("-musl"))
        .or_else(|| ARTIFACTS.iter().find(|artifact| artifact.target == key))
}

/// Pinned artifact for the running platform.
pub fn artifact_for_current_platform() -> Result<&'static BwsArtifact, String> {
    artifact_for_target(std::env::consts::OS, std::env::consts::ARCH).ok_or_else(|| {
        format!(
            "automatic bws installation is not available for {}/{}; install bws manually from https://github.com/bitwarden/sdk-sm/releases",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })
}

/// Managed install path for one pinned artifact under a profile.
pub fn managed_binary_path(home_path: &Path, artifact: &BwsArtifact) -> PathBuf {
    home_path
        .join("tools")
        .join("bws")
        .join(artifact.version)
        .join(artifact.target)
        .join(artifact.binary_name)
}

/// Managed binary path for the running platform, if supported.
pub fn managed_binary_for_profile(home_path: &Path) -> Option<PathBuf> {
    let artifact = artifact_for_current_platform().ok()?;
    let path = managed_binary_path(home_path, artifact);
    path.is_file().then_some(path)
}

/// Resolve `bws`: explicit configured path, then PATH, then this profile's managed install.
pub fn find_binary_for_profile(home_path: &Path, binary_path: &str) -> Option<PathBuf> {
    let pinned = binary_path.trim();
    if !pinned.is_empty() {
        let candidate = PathBuf::from(pinned);
        return candidate.is_file().then_some(candidate);
    }
    super::bitwarden::find_binary("").or_else(|| managed_binary_for_profile(home_path))
}

/// Injectable archive download seam. Implementations must cap the response and return safe
/// errors (no response bodies, headers or URLs with credentials).
pub trait BwsDownloader: Send + Sync {
    fn download(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String>;
}

/// Default downloader: bounded HTTPS fetch through `curl` using the shared [`CommandRunner`]
/// seam (no new HTTP dependency, no redirect escape: only https and the pinned URL are used).
pub struct CurlBwsDownloader {
    runner: Arc<dyn CommandRunner>,
}

impl CurlBwsDownloader {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }
}

impl Default for CurlBwsDownloader {
    fn default() -> Self {
        Self {
            runner: Arc::new(super::command::SystemCommandRunner),
        }
    }
}

impl BwsDownloader for CurlBwsDownloader {
    fn download(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        if !url.starts_with("https://") {
            return Err("bws archive URL must use https://".to_owned());
        }
        let source_env: BTreeMap<String, String> = std::env::vars().collect();
        let env = build_minimal_provider_env(&source_env, &CURL_ENV_ALLOW, &BTreeMap::new());
        let output: CommandOutput = self.runner.run(&CommandRequest {
            program: "curl".to_owned(),
            args: vec![
                "-fsSL".to_owned(),
                "--proto".to_owned(),
                "=https".to_owned(),
                "--max-time".to_owned(),
                "120".to_owned(),
                "--max-filesize".to_owned(),
                max_bytes.to_string(),
                url.to_owned(),
            ],
            env,
            timeout: Duration::from_secs(130),
            max_output_bytes: max_bytes,
            label: "bws-download".to_owned(),
            stdin: None,
        });
        if output.timed_out {
            return Err("bws archive download timed out".to_owned());
        }
        if let Some(error) = output.spawn_error {
            return Err(format!("bws archive download failed: {error}"));
        }
        if output.status != 0 {
            return Err(format!(
                "bws archive download failed (curl exit {})",
                output.status
            ));
        }
        if output.stdout_capped || output.stdout.len() > max_bytes {
            return Err(format!(
                "bws archive download exceeds the {max_bytes} byte limit"
            ));
        }
        Ok(output.stdout)
    }
}

/// Injectable archive extraction seam.
pub trait BwsArchiveExtractor: Send + Sync {
    fn extract_binary(
        &self,
        archive: &[u8],
        binary_name: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String>;
}

/// Bounds-checked ZIP reader for the pinned `bws` archives (stored/deflated single executable).
#[derive(Clone, Copy, Debug, Default)]
pub struct ZipBwsExtractor;

fn read_u16(bytes: &[u8], at: usize) -> Option<u16> {
    let slice = bytes.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let slice = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn valid_zip_entry_name(name: &str) -> bool {
    if name.is_empty() || name.contains('\0') || name.contains('\\') {
        return false;
    }
    if name.starts_with('/') || name.starts_with(':') {
        return false;
    }
    if name.as_bytes().get(1) == Some(&b':') {
        return false;
    }
    !name
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
}

struct ZipEntry {
    name: String,
    method: u16,
    crc32: u32,
    compressed_size: usize,
    uncompressed_size: usize,
    local_header_offset: usize,
    is_symlink: bool,
}

fn central_entries(archive: &[u8]) -> Result<Vec<ZipEntry>, String> {
    if archive.len() < 22 || archive.len() > MAX_BWS_ARCHIVE_BYTES {
        return Err("bws archive is not a valid zip file".to_owned());
    }
    let search_start = archive.len().saturating_sub(22 + 65_535);
    let mut eocd = None;
    let mut position = archive.len() - 22;
    loop {
        if read_u32(archive, position) == Some(0x0605_4b50) {
            eocd = Some(position);
            break;
        }
        if position == search_start {
            break;
        }
        position -= 1;
    }
    let eocd = eocd.ok_or_else(|| "bws archive has no zip directory".to_owned())?;
    let disk = read_u16(archive, eocd + 4).unwrap_or(1);
    let central_disk = read_u16(archive, eocd + 6).unwrap_or(1);
    if disk != 0 || central_disk != 0 {
        return Err("multi-volume zip archives are not supported".to_owned());
    }
    let entries_on_disk = read_u16(archive, eocd + 8).unwrap_or(u16::MAX);
    let entries_total = read_u16(archive, eocd + 10).unwrap_or(u16::MAX);
    if entries_on_disk == u16::MAX || entries_total == u16::MAX {
        return Err("zip64 archives are not supported for bws".to_owned());
    }
    let count = usize::from(entries_total);
    if count == 0 || count > MAX_ZIP_ENTRIES || usize::from(entries_on_disk) != count {
        return Err("bws archive has an invalid entry count".to_owned());
    }
    let directory_size = read_u32(archive, eocd + 12).unwrap_or(u32::MAX) as usize;
    let directory_offset = read_u32(archive, eocd + 16).unwrap_or(u32::MAX) as usize;
    let directory_end = directory_offset
        .checked_add(directory_size)
        .filter(|end| *end <= eocd)
        .ok_or_else(|| "bws archive directory is out of bounds".to_owned())?;
    let mut cursor = directory_offset;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if cursor + 46 > directory_end || read_u32(archive, cursor) != Some(0x0201_4b50) {
            return Err("bws archive directory entry is corrupt".to_owned());
        }
        let flags = read_u16(archive, cursor + 8).unwrap_or(0);
        if flags & 0x0001 != 0 {
            return Err("encrypted zip entries are not supported".to_owned());
        }
        let method = read_u16(archive, cursor + 10).unwrap_or(u16::MAX);
        let crc32 = read_u32(archive, cursor + 16).unwrap_or(0);
        let compressed_size = read_u32(archive, cursor + 20).unwrap_or(u32::MAX) as usize;
        let uncompressed_size = read_u32(archive, cursor + 24).unwrap_or(u32::MAX) as usize;
        if compressed_size == u32::MAX as usize || uncompressed_size == u32::MAX as usize {
            return Err("zip64 entries are not supported for bws".to_owned());
        }
        let name_len = usize::from(read_u16(archive, cursor + 28).unwrap_or(0));
        let extra_len = usize::from(read_u16(archive, cursor + 30).unwrap_or(0));
        let comment_len = usize::from(read_u16(archive, cursor + 32).unwrap_or(0));
        let external_attrs = read_u32(archive, cursor + 38).unwrap_or(0);
        let local_header_offset = read_u32(archive, cursor + 42).unwrap_or(u32::MAX) as usize;
        let name_start = cursor + 46;
        let name_end = name_start
            .checked_add(name_len)
            .filter(|end| *end <= directory_end)
            .ok_or_else(|| "bws archive entry name is out of bounds".to_owned())?;
        let name = std::str::from_utf8(&archive[name_start..name_end])
            .map_err(|_| "bws archive entry name is not UTF-8".to_owned())?
            .to_owned();
        if !valid_zip_entry_name(&name) {
            return Err(format!(
                "bws archive contains an unsafe entry path {name:?}"
            ));
        }
        let mode = external_attrs >> 16;
        let is_symlink = mode & 0o170000 == 0o120000;
        entries.push(ZipEntry {
            name,
            method,
            crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
            is_symlink,
        });
        cursor = name_end
            .checked_add(extra_len)
            .and_then(|value| value.checked_add(comment_len))
            .filter(|value| *value <= directory_end)
            .ok_or_else(|| "bws archive directory entry is corrupt".to_owned())?;
    }
    if cursor != directory_end {
        return Err("bws archive directory has trailing data".to_owned());
    }
    Ok(entries)
}

impl BwsArchiveExtractor for ZipBwsExtractor {
    fn extract_binary(
        &self,
        archive: &[u8],
        binary_name: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        if binary_name.is_empty() || binary_name.contains(['/', '\\', '\0']) {
            return Err("invalid bws binary name".to_owned());
        }
        let cap = max_bytes.min(MAX_BWS_ARCHIVE_BYTES);
        let entries = central_entries(archive)?;
        let mut selected: Option<&ZipEntry> = None;
        for entry in &entries {
            if entry.name.rsplit('/').next() == Some(binary_name) {
                if selected.is_some() {
                    return Err(format!(
                        "bws archive contains multiple {binary_name:?} entries"
                    ));
                }
                selected = Some(entry);
            }
        }
        let entry = selected.ok_or_else(|| format!("bws archive is missing {binary_name:?}"))?;
        if entry.is_symlink {
            return Err("bws archive binary is a symlink".to_owned());
        }
        if entry.uncompressed_size == 0 || entry.uncompressed_size > cap {
            return Err(format!("bws archive binary exceeds the {cap} byte limit"));
        }
        if entry.compressed_size > archive.len() {
            return Err("bws archive entry is out of bounds".to_owned());
        }
        let local = entry.local_header_offset;
        if local + 30 > archive.len() || read_u32(archive, local) != Some(0x0403_4b50) {
            return Err("bws archive local header is corrupt".to_owned());
        }
        let local_name = usize::from(read_u16(archive, local + 26).unwrap_or(0));
        let local_extra = usize::from(read_u16(archive, local + 28).unwrap_or(0));
        let data_start = local
            .checked_add(30)
            .and_then(|value| value.checked_add(local_name))
            .and_then(|value| value.checked_add(local_extra))
            .ok_or_else(|| "bws archive entry offset overflow".to_owned())?;
        let data_end = data_start
            .checked_add(entry.compressed_size)
            .filter(|end| *end <= archive.len())
            .ok_or_else(|| "bws archive entry data is out of bounds".to_owned())?;
        let compressed = &archive[data_start..data_end];
        let bytes = match entry.method {
            0 => {
                if entry.compressed_size != entry.uncompressed_size {
                    return Err("stored bws archive entry has inconsistent sizes".to_owned());
                }
                compressed.to_vec()
            }
            8 => {
                let decoder = DeflateDecoder::new(compressed);
                let mut limited = decoder.take(cap as u64 + 1);
                let mut output = Vec::new();
                limited
                    .read_to_end(&mut output)
                    .map_err(|_| "bws archive entry could not be decompressed".to_owned())?;
                if output.len() > cap {
                    return Err(format!("bws archive binary exceeds the {cap} byte limit"));
                }
                output
            }
            _ => return Err("unsupported compression method in bws archive".to_owned()),
        };
        if bytes.len() != entry.uncompressed_size {
            return Err("bws archive entry length mismatch".to_owned());
        }
        let mut crc = Crc::new();
        crc.update(&bytes);
        if crc.sum() != entry.crc32 {
            return Err("bws archive entry checksum mismatch".to_owned());
        }
        Ok(bytes)
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn probe_binary(
    runner: &dyn CommandRunner,
    binary: &Path,
    source_env: &BTreeMap<String, String>,
) -> Result<String, String> {
    let env = build_minimal_provider_env(source_env, &[], &BTreeMap::new());
    let output = runner.run(&CommandRequest {
        program: binary.display().to_string(),
        args: vec!["--version".to_owned()],
        env,
        timeout: Duration::from_secs(5),
        max_output_bytes: 64 * 1024,
        label: "bws".to_owned(),
        stdin: None,
    });
    if output.timed_out {
        return Err("bws --version timed out".to_owned());
    }
    if output.spawn_error.is_some() {
        return Err("bws binary is not executable".to_owned());
    }
    if output.status != 0 {
        return Err(format!("bws --version exited {}", output.status));
    }
    let text = if output.stdout.is_empty() {
        output.stderr_lossy()
    } else {
        output.stdout_lossy()
    };
    let line = text.lines().next().map(str::trim).unwrap_or("");
    Ok(if line.is_empty() {
        "version unknown".to_owned()
    } else {
        line.chars().take(160).collect()
    })
}

#[cfg(unix)]
fn write_executable(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let parent = path
        .parent()
        .ok_or_else(|| "bws install path has no parent".to_owned())?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("bws"),
        std::process::id()
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o755);
    let _ = fs::remove_file(&temp);
    let mut file = options
        .open(&temp)
        .map_err(|error| format!("create staged bws binary: {}", error.kind()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("write staged bws binary: {}", error.kind()))?;
    let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o755));
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("publish bws binary: {}", error.kind())
    })?;
    Ok(())
}

#[cfg(not(unix))]
fn write_executable(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| "bws install path has no parent".to_owned())?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("bws"),
        std::process::id()
    ));
    let _ = fs::remove_file(&temp);
    let mut file = fs::File::create(&temp)
        .map_err(|error| format!("create staged bws binary: {}", error.kind()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("write staged bws binary: {}", error.kind()))?;
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("publish bws binary: {}", error.kind())
    })?;
    Ok(())
}

#[cfg(unix)]
fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let Some(parent) = path.parent() else {
        return Err("bws install path has no parent".to_owned());
    };
    fs::create_dir_all(parent)
        .map_err(|error| format!("create bws install dir: {}", error.kind()))?;
    let metadata = fs::symlink_metadata(parent)
        .map_err(|error| format!("inspect bws install dir: {}", error.kind()))?;
    if !metadata.file_type().is_dir() {
        return Err("bws install directory is not a directory".to_owned());
    }
    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    Ok(())
}

#[cfg(not(unix))]
fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err("bws install path has no parent".to_owned());
    };
    fs::create_dir_all(parent).map_err(|error| format!("create bws install dir: {}", error.kind()))
}

/// Result of a successful pinned install or repair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledBws {
    pub path: PathBuf,
    pub version: &'static str,
    pub target: &'static str,
    pub probe: String,
    pub reinstalled: bool,
}

/// Pinned `bws` installer/repairer with injectable downloader, extractor and runner seams.
pub struct BwsInstaller {
    downloader: Arc<dyn BwsDownloader>,
    extractor: Arc<dyn BwsArchiveExtractor>,
    runner: Arc<dyn CommandRunner>,
    env: BTreeMap<String, String>,
}

impl BwsInstaller {
    pub fn new(
        downloader: Arc<dyn BwsDownloader>,
        extractor: Arc<dyn BwsArchiveExtractor>,
        runner: Arc<dyn CommandRunner>,
    ) -> Self {
        Self {
            downloader,
            extractor,
            runner,
            env: std::env::vars().collect(),
        }
    }

    /// Default system installer (`curl` downloader, ZIP extractor, OS runner).
    pub fn default_system() -> Self {
        let runner: Arc<dyn CommandRunner> = Arc::new(super::command::SystemCommandRunner);
        Self::new(
            Arc::new(CurlBwsDownloader::new(Arc::clone(&runner))),
            Arc::new(ZipBwsExtractor),
            runner,
        )
    }

    /// Inject the environment view used for the `--version` probe (tests).
    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = env;
        self
    }

    /// Ensure the pinned `bws` binary is installed for this platform. A warm install is probed
    /// and returned unless `force`; a failed probe or `force` downloads, verifies and replaces it.
    pub fn install(&self, home_path: &Path, force: bool) -> Result<InstalledBws, String> {
        let artifact = artifact_for_current_platform()?;
        self.install_artifact(home_path, artifact, force)
    }

    /// Install one explicit pinned artifact (tests and future platform overrides).
    pub fn install_artifact(
        &self,
        home_path: &Path,
        artifact: &BwsArtifact,
        force: bool,
    ) -> Result<InstalledBws, String> {
        let path = managed_binary_path(home_path, artifact);
        if !force && path.is_file() {
            match probe_binary(self.runner.as_ref(), &path, &self.env) {
                Ok(probe) => {
                    return Ok(InstalledBws {
                        path,
                        version: artifact.version,
                        target: artifact.target,
                        probe,
                        reinstalled: false,
                    });
                }
                Err(_) => {
                    // A corrupt or non-executable warm copy is repaired below.
                }
            }
        }
        let archive_bytes = self
            .downloader
            .download(artifact.url, MAX_BWS_ARCHIVE_BYTES)?;
        if archive_bytes.len() > MAX_BWS_ARCHIVE_BYTES {
            return Err(format!(
                "bws archive exceeds the {MAX_BWS_ARCHIVE_BYTES} byte limit"
            ));
        }
        let actual = sha256_hex(&archive_bytes);
        if actual != artifact.sha256 {
            return Err(format!(
                "bws archive checksum mismatch for {}",
                artifact.target
            ));
        }
        let binary = self.extractor.extract_binary(
            &archive_bytes,
            artifact.binary_name,
            MAX_BWS_ARCHIVE_BYTES,
        )?;
        if binary.is_empty() {
            return Err("bws archive binary is empty".to_owned());
        }
        ensure_parent_dir(&path)?;
        if let Ok(metadata) = fs::symlink_metadata(&path)
            && metadata.file_type().is_dir()
        {
            return Err("bws install path is a directory".to_owned());
        }
        write_executable(&path, &binary)?;
        let probe = probe_binary(self.runner.as_ref(), &path, &self.env).map_err(|error| {
            let _ = fs::remove_file(&path);
            format!("installed bws binary failed verification: {error}")
        })?;
        Ok(InstalledBws {
            path,
            version: artifact.version,
            target: artifact.target,
            probe,
            reinstalled: true,
        })
    }
}

impl std::fmt::Debug for BwsInstaller {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BwsInstaller")
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[cfg(unix)]
    struct FakeDownloader {
        response: Result<Vec<u8>, String>,
        requests: Mutex<Vec<(String, usize)>>,
    }

    #[cfg(unix)]
    impl BwsDownloader for FakeDownloader {
        fn download(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
            self.requests
                .lock()
                .unwrap()
                .push((url.to_owned(), max_bytes));
            self.response.clone()
        }
    }

    #[cfg(unix)]
    struct FakeExtractor {
        response: Result<Vec<u8>, String>,
        calls: Mutex<Vec<(String, usize)>>,
    }

    #[cfg(unix)]
    impl BwsArchiveExtractor for FakeExtractor {
        fn extract_binary(
            &self,
            _archive: &[u8],
            binary_name: &str,
            max_bytes: usize,
        ) -> Result<Vec<u8>, String> {
            self.calls
                .lock()
                .unwrap()
                .push((binary_name.to_owned(), max_bytes));
            self.response.clone()
        }
    }

    struct FakeRunner {
        replies: Mutex<std::collections::VecDeque<CommandOutput>>,
        requests: Mutex<Vec<CommandRequest>>,
    }

    impl FakeRunner {
        fn new(replies: Vec<CommandOutput>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                requests: Mutex::new(Vec::new()),
            })
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, request: &CommandRequest) -> CommandOutput {
            self.requests.lock().unwrap().push(request.clone());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(CommandOutput {
                    status: 0,
                    stdout: b"bws 2.0.0\n".to_vec(),
                    stderr: Vec::new(),
                    timed_out: false,
                    stdout_capped: false,
                    stderr_capped: false,
                    spawn_error: None,
                })
        }
    }

    fn stored_zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut archive = Vec::new();
        let mut central = Vec::new();
        for (name, data, mode) in entries {
            let offset = archive.len() as u32;
            let mut crc = Crc::new();
            crc.update(data);
            let crc = crc.sum();
            archive.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            archive.extend_from_slice(&20u16.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(&crc.to_le_bytes());
            archive.extend_from_slice(&(data.len() as u32).to_le_bytes());
            archive.extend_from_slice(&(data.len() as u32).to_le_bytes());
            archive.extend_from_slice(&(name.len() as u16).to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(name.as_bytes());
            archive.extend_from_slice(data);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&(mode << 16).to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let central_offset = archive.len() as u32;
        let central_size = central.len() as u32;
        archive.extend_from_slice(&central);
        archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        archive.extend_from_slice(&central_size.to_le_bytes());
        archive.extend_from_slice(&central_offset.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive
    }

    fn deflated_zip(name: &str, data: &[u8]) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::DeflateEncoder;
        use std::io::Write;
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut crc = Crc::new();
        crc.update(data);
        let crc = crc.sum();
        let mut archive = Vec::new();
        archive.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        archive.extend_from_slice(&20u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&8u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&crc.to_le_bytes());
        archive.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        archive.extend_from_slice(&(data.len() as u32).to_le_bytes());
        archive.extend_from_slice(&(name.len() as u16).to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(name.as_bytes());
        archive.extend_from_slice(&compressed);
        let central_offset = archive.len() as u32;
        let mut central = Vec::new();
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&8u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&(0o100755u32 << 16).to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
        let central_size = central.len() as u32;
        archive.extend_from_slice(&central);
        archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&1u16.to_le_bytes());
        archive.extend_from_slice(&1u16.to_le_bytes());
        archive.extend_from_slice(&central_size.to_le_bytes());
        archive.extend_from_slice(&central_offset.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive
    }

    #[test]
    fn artifact_matrix_matches_upstream_lock_and_target_resolution() {
        assert_eq!(
            target_key("macos", "aarch64").as_deref(),
            Some("darwin-arm64")
        );
        assert_eq!(
            target_key("darwin", "x86_64").as_deref(),
            Some("darwin-x64")
        );
        assert_eq!(target_key("linux", "arm64").as_deref(), Some("linux-arm64"));
        assert_eq!(
            target_key("windows", "x86_64").as_deref(),
            Some("win32-x64")
        );
        assert!(target_key("freebsd", "x64").is_none());
        let mac = artifact_for_target("macos", "aarch64").unwrap();
        assert_eq!(mac.version, "2.0.0");
        assert!(mac.url.contains("bws-macos-universal-2.0.0.zip"));
        assert_eq!(mac.binary_name, "bws");
        let win = artifact_for_target("windows", "arm64").unwrap();
        assert_eq!(win.target, "win32-arm64");
        assert_eq!(win.binary_name, "bws.exe");
        assert_eq!(
            win.sha256,
            "1a02fca3a855ba32d8f0c40813af8da705cf1e7cf9b932164959531e57eccbe0"
        );
        let linux = artifact_for_target("linux", "x64").unwrap();
        assert_eq!(
            linux.sha256,
            "ea6eb18f1270388f12d15a35f919ccb3488d32a777433baefe883d561f46fc73"
        );
    }

    #[test]
    fn zip_extractor_reads_stored_and_deflated_binary_and_rejects_unsafe_archives() {
        let extractor = ZipBwsExtractor;
        let stored = stored_zip(&[("bws", b"binary-bytes", 0o100755)]);
        assert_eq!(
            extractor.extract_binary(&stored, "bws", 1024).unwrap(),
            b"binary-bytes"
        );
        let deflated = deflated_zip("nested/bws", b"deflated-binary-payload");
        assert_eq!(
            extractor.extract_binary(&deflated, "bws", 1024).unwrap(),
            b"deflated-binary-payload"
        );
        // Limit and missing entry.
        assert!(
            extractor
                .extract_binary(&stored, "bws", 4)
                .unwrap_err()
                .contains("limit")
        );
        assert!(
            extractor
                .extract_binary(&stored, "op", 1024)
                .unwrap_err()
                .contains("missing")
        );
        // Traversal path rejected even when the target entry exists.
        let traversal = stored_zip(&[("../bws", b"x", 0o100755), ("bws", b"ok", 0o100755)]);
        assert!(
            extractor
                .extract_binary(&traversal, "bws", 1024)
                .unwrap_err()
                .contains("unsafe entry path")
        );
        // Symlink entry rejected.
        let symlink = stored_zip(&[("bws", b"target", 0o120777)]);
        assert!(
            extractor
                .extract_binary(&symlink, "bws", 1024)
                .unwrap_err()
                .contains("symlink")
        );
        // CRC mismatch fails closed.
        let mut corrupt = stored.clone();
        let data_start = 30 + 3;
        corrupt[data_start] ^= 0xff;
        assert!(
            extractor
                .extract_binary(&corrupt, "bws", 1024)
                .unwrap_err()
                .contains("checksum")
        );
        // Garbage input.
        assert!(extractor.extract_binary(b"not a zip", "bws", 1024).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn installer_verifies_checksum_writes_executable_and_probes_runner() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let artifact = artifact_for_current_platform().unwrap();
        let downloader = Arc::new(FakeDownloader {
            response: Err("offline".to_owned()),
            requests: Mutex::new(Vec::new()),
        });
        let extractor = Arc::new(FakeExtractor {
            response: Ok(b"binary".to_vec()),
            calls: Mutex::new(Vec::new()),
        });
        let runner = FakeRunner::new(vec![]);
        let installer = BwsInstaller::new(downloader.clone(), extractor.clone(), runner.clone())
            .with_env(BTreeMap::new());
        let error = installer.install(temp.path(), false).unwrap_err();
        assert!(error.contains("offline"));
        assert_eq!(downloader.requests.lock().unwrap().len(), 1);
        let requested = &downloader.requests.lock().unwrap()[0];
        assert_eq!(requested.0, artifact.url);
        assert_eq!(requested.1, MAX_BWS_ARCHIVE_BYTES);

        // Wrong checksum fails before extraction.
        let downloader = Arc::new(FakeDownloader {
            response: Ok(b"wrong bytes".to_vec()),
            requests: Mutex::new(Vec::new()),
        });
        let installer = BwsInstaller::new(downloader, extractor.clone(), runner.clone());
        let error = installer.install(temp.path(), false).unwrap_err();
        assert!(error.contains("checksum mismatch"), "{error}");
        assert!(extractor.calls.lock().unwrap().is_empty());

        // Successful install with a matching synthetic artifact: verifies checksum, writes an
        // executable, probes through the runner seam, and finds the managed binary afterwards.
        let payload = b"#!/bin/sh\necho bws 2.0.0\n";
        let archive = stored_zip(&[("bws", payload, 0o100755)]);
        let digest: &'static str = Box::leak(sha256_hex(&archive).into_boxed_str());
        let synthetic = BwsArtifact {
            target: "test-target",
            version: "2.0.0",
            url: "https://example.invalid/bws-test.zip",
            sha256: digest,
            binary_name: "bws",
        };
        let runner = FakeRunner::new(vec![CommandOutput {
            status: 0,
            stdout: b"bws 2.0.0\n".to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            stdout_capped: false,
            stderr_capped: false,
            spawn_error: None,
        }]);
        let installer = BwsInstaller::new(
            Arc::new(FakeDownloader {
                response: Ok(archive.clone()),
                requests: Mutex::new(Vec::new()),
            }),
            Arc::new(ZipBwsExtractor),
            runner.clone(),
        )
        .with_env(BTreeMap::new());
        let installed = installer
            .install_artifact(temp.path(), &synthetic, false)
            .unwrap();
        assert!(installed.reinstalled);
        assert_eq!(installed.probe, "bws 2.0.0");
        let managed = managed_binary_path(temp.path(), &synthetic);
        assert_eq!(installed.path, managed);
        assert_eq!(std::fs::read(&managed).unwrap(), payload);
        assert_eq!(
            std::fs::metadata(&managed).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let request = &runner.requests.lock().unwrap()[0];
        assert_eq!(request.args, vec!["--version".to_owned()]);
        assert!(request.env.contains_key("NO_COLOR"));

        // Warm install path probes the existing copy and does not download.
        let warm = tempfile::tempdir().unwrap();
        let warm_path = managed_binary_path(warm.path(), artifact);
        std::fs::create_dir_all(warm_path.parent().unwrap()).unwrap();
        std::fs::write(&warm_path, payload).unwrap();
        std::fs::set_permissions(&warm_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runner = FakeRunner::new(vec![CommandOutput {
            status: 0,
            stdout: b"bws 2.0.0\n".to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            stdout_capped: false,
            stderr_capped: false,
            spawn_error: None,
        }]);
        let downloader = Arc::new(FakeDownloader {
            response: Err("should not download".to_owned()),
            requests: Mutex::new(Vec::new()),
        });
        let installer = BwsInstaller::new(
            downloader.clone(),
            Arc::new(FakeExtractor {
                response: Err("should not extract".to_owned()),
                calls: Mutex::new(Vec::new()),
            }),
            runner.clone(),
        )
        .with_env(BTreeMap::new());
        let installed = installer.install(warm.path(), false).unwrap();
        assert!(!installed.reinstalled);
        assert_eq!(installed.path, warm_path);
        assert_eq!(installed.probe, "bws 2.0.0");
        assert!(downloader.requests.lock().unwrap().is_empty());
        assert!(managed_binary_for_profile(warm.path()).is_some());
    }

    #[test]
    fn installer_reports_unsupported_platform_and_downloader_rejects_plain_http() {
        // Platform matrix already covers supported OS/arch; ensure non-https URL is refused by
        // the default downloader without invoking a runner.
        let downloader = CurlBwsDownloader::new(FakeRunner::new(vec![]));
        assert!(
            downloader
                .download("http://example.com/bws.zip", 1024)
                .unwrap_err()
                .contains("https")
        );
    }
}

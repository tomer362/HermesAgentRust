//! iron-proxy runtime lifecycle (`agent/proxy_sources/iron_proxy.py`): pinned binary install,
//! version cache, PID-recycling-safe liveness, start/stop and status seams.
//!
//! Every external side effect (downloads, archive extraction, GPG verification, process spawning,
//! port probes and clocks) goes through an injectable seam so tests stay deterministic and never
//! touch the network, real system processes or host config.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::proxy_sources::{
    CommandRunner, DEFAULT_TUNNEL_PORT, NONCE_ENV, RefreshSecrets, SecretSource,
    allowlisted_env_from, ensure_management_token, load_mappings, probe_target, reload_proxy_with,
    state_dir,
};

pub const PINNED_VERSION: &str = "0.39.0";
pub const RUN_TIMEOUT_SECONDS: u64 = 30;
pub const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_METADATA_BYTES: usize = 1024 * 1024;
pub const STARTUP_GRACE_SECONDS: f64 = 5.0;
pub const STOP_GRACE_SECONDS: f64 = 5.0;
const STOP_POLL_SECONDS: f64 = 0.1;

/// One pinned release artifact (URL + locked SHA-256).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedArtifact {
    pub url: &'static str,
    pub sha256: &'static str,
}

/// Pinned `pm/lock.json` release entry for one target triple.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedRelease {
    pub target: &'static str,
    pub archive_filename: &'static str,
    pub archive: PinnedArtifact,
    pub checksums: PinnedArtifact,
    pub signature: PinnedArtifact,
    pub public_key: PinnedArtifact,
}

const CHECKSUMS_SHA256: &str = "8fb3193b53ca296e2f93ff0fd69d289340cffe9a36c0de22e47ea5cfea899b37";
const SIGNATURE_SHA256: &str = "1ff70f0bd8699b2f1c2c3545e6aa9034d24267fc01d1b9aaa93d73e893cb610b";
const PUBLIC_KEY_SHA256: &str = "ce685e36e7e7d184ffa82b35bd5cbe83db010ac38bc504a0e225333453992c56";
const CHECKSUMS_URL: &str =
    "https://github.com/paradigmxyz/iron-proxy/releases/download/v0.39.0/checksums.txt";
const SIGNATURE_URL: &str =
    "https://github.com/paradigmxyz/iron-proxy/releases/download/v0.39.0/checksums.txt.asc";
const PUBLIC_KEY_URL: &str = "https://raw.githubusercontent.com/paradigmxyz/iron-proxy/be5f255d0d9d10d8573bd65f480dd48a07772bf1/public-key.asc";

const RELEASES: &[PinnedRelease] = &[
    PinnedRelease {
        target: "darwin-arm64",
        archive_filename: "iron-proxy_0.39.0_darwin_arm64.tar.gz",
        archive: PinnedArtifact {
            url: "https://github.com/paradigmxyz/iron-proxy/releases/download/v0.39.0/iron-proxy_0.39.0_darwin_arm64.tar.gz",
            sha256: "6aa2d3d78ba87bdfacaef8f8465ffd289f8d23ab4d3f433e8c0b2b77f887632a",
        },
        checksums: PinnedArtifact {
            url: CHECKSUMS_URL,
            sha256: CHECKSUMS_SHA256,
        },
        signature: PinnedArtifact {
            url: SIGNATURE_URL,
            sha256: SIGNATURE_SHA256,
        },
        public_key: PinnedArtifact {
            url: PUBLIC_KEY_URL,
            sha256: PUBLIC_KEY_SHA256,
        },
    },
    PinnedRelease {
        target: "darwin-x64",
        archive_filename: "iron-proxy_0.39.0_darwin_amd64.tar.gz",
        archive: PinnedArtifact {
            url: "https://github.com/paradigmxyz/iron-proxy/releases/download/v0.39.0/iron-proxy_0.39.0_darwin_amd64.tar.gz",
            sha256: "9c278663d2e9c04fb3f6b1c18588fc2095974b42347c7885d10014835fc4b24a",
        },
        checksums: PinnedArtifact {
            url: CHECKSUMS_URL,
            sha256: CHECKSUMS_SHA256,
        },
        signature: PinnedArtifact {
            url: SIGNATURE_URL,
            sha256: SIGNATURE_SHA256,
        },
        public_key: PinnedArtifact {
            url: PUBLIC_KEY_URL,
            sha256: PUBLIC_KEY_SHA256,
        },
    },
    PinnedRelease {
        target: "linux-arm64",
        archive_filename: "iron-proxy_0.39.0_linux_arm64.tar.gz",
        archive: PinnedArtifact {
            url: "https://github.com/paradigmxyz/iron-proxy/releases/download/v0.39.0/iron-proxy_0.39.0_linux_arm64.tar.gz",
            sha256: "1316cb4f20fcfba5042b06d07cd523ffa617de9de2999cd5f1f44474777c48ad",
        },
        checksums: PinnedArtifact {
            url: CHECKSUMS_URL,
            sha256: CHECKSUMS_SHA256,
        },
        signature: PinnedArtifact {
            url: SIGNATURE_URL,
            sha256: SIGNATURE_SHA256,
        },
        public_key: PinnedArtifact {
            url: PUBLIC_KEY_URL,
            sha256: PUBLIC_KEY_SHA256,
        },
    },
    PinnedRelease {
        target: "linux-x64",
        archive_filename: "iron-proxy_0.39.0_linux_amd64.tar.gz",
        archive: PinnedArtifact {
            url: "https://github.com/paradigmxyz/iron-proxy/releases/download/v0.39.0/iron-proxy_0.39.0_linux_amd64.tar.gz",
            sha256: "0ab2e031074a01410caecaa2769c0b38f69cbdf4b6333bce498fe73919f6f9f6",
        },
        checksums: PinnedArtifact {
            url: CHECKSUMS_URL,
            sha256: CHECKSUMS_SHA256,
        },
        signature: PinnedArtifact {
            url: SIGNATURE_URL,
            sha256: SIGNATURE_SHA256,
        },
        public_key: PinnedArtifact {
            url: PUBLIC_KEY_URL,
            sha256: PUBLIC_KEY_SHA256,
        },
    },
];

/// The host target triple when a pinned release exists. Windows is intentionally unsupported
/// upstream (`pm/security_packages.py` gap).
pub fn host_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("macos", "x86_64") => Some("darwin-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("linux", "x86_64") => Some("linux-x64"),
        _ => None,
    }
}

pub fn pinned_release_for(target: &str) -> Option<&'static PinnedRelease> {
    RELEASES.iter().find(|release| release.target == target)
}

pub fn managed_binary_path(profile_root: &Path, target: &str) -> PathBuf {
    profile_root
        .join("tools")
        .join("iron-proxy")
        .join(PINNED_VERSION)
        .join(target)
        .join("iron-proxy")
}

/// SHA-256 hex digest helper used by release verification and tests.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

/// Bounded artifact downloader seam.
pub trait ProxyDownloader: Send + Sync {
    fn download(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String>;
}

/// Archive extraction seam (the production extractor calls the host `tar`).
pub trait ArchiveExtractor: Send + Sync {
    fn extract_tar_gz(&self, archive: &[u8], destination: &Path) -> Result<(), String>;
}

/// Production tar.gz extractor through the injectable runner with a scrubbed environment.
pub struct TarCommandExtractor {
    pub runner: Arc<dyn CommandRunner>,
}

impl ArchiveExtractor for TarCommandExtractor {
    fn extract_tar_gz(&self, archive: &[u8], destination: &Path) -> Result<(), String> {
        let temp = tempfile::Builder::new()
            .prefix("hermes-iron-proxy-download-")
            .tempdir()
            .map_err(|error| format!("cannot create temp dir: {error}"))?;
        let archive_path = temp.path().join("iron-proxy.tar.gz");
        fs::write(&archive_path, archive)
            .map_err(|error| format!("cannot stage iron-proxy archive: {error}"))?;
        let env = allowlisted_env_from(&|name| std::env::var(name).ok());
        let output = self.runner.run_with_env(
            "tar",
            &[
                "-xzf".to_owned(),
                archive_path.display().to_string(),
                "-C".to_owned(),
                destination.display().to_string(),
            ],
            Duration::from_secs(RUN_TIMEOUT_SECONDS),
            Some(&env),
        );
        if !output.success() {
            return Err(format!(
                "tar failed to extract iron-proxy archive: {}",
                output.stderr.chars().take(300).collect::<String>()
            ));
        }
        Ok(())
    }
}

/// GPG verification result: best-effort skips (missing gpg/key) versus explicit rejection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpgOutcome {
    Verified,
    Skipped(String),
}

/// Injectable checksum-signature verifier seam.
pub trait GpgVerifier: Send + Sync {
    fn verify(
        &self,
        checksums: &[u8],
        signature: &[u8],
        public_key: &[u8],
    ) -> Result<GpgOutcome, String>;
}

/// Production ephemeral-keyring `gpg --import` + `--verify`.
pub struct SystemGpgVerifier {
    pub gpg: Option<PathBuf>,
    pub runner: Arc<dyn CommandRunner>,
}

impl SystemGpgVerifier {
    pub fn from_path(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            gpg: find_on_path("gpg"),
            runner,
        }
    }
}

impl GpgVerifier for SystemGpgVerifier {
    fn verify(
        &self,
        checksums: &[u8],
        signature: &[u8],
        public_key: &[u8],
    ) -> Result<GpgOutcome, String> {
        let Some(gpg) = self.gpg.as_ref() else {
            return Ok(GpgOutcome::Skipped(
                "gpg not found on PATH — skipping iron-proxy release-signature verification (SHA-256 checksum check still enforced).".to_owned(),
            ));
        };
        let temp = tempfile::Builder::new()
            .prefix("hermes-iron-signature-")
            .tempdir()
            .map_err(|error| format!("cannot create gpg temp dir: {error}"))?;
        let checksums_path = temp.path().join("checksums.txt");
        let signature_path = temp.path().join("checksums.txt.asc");
        let key_path = temp.path().join("public-key.asc");
        let gnupg = temp.path().join("gnupg");
        fs::create_dir_all(&gnupg).map_err(|error| format!("cannot create gnupg dir: {error}"))?;
        fs::write(&checksums_path, checksums)
            .map_err(|error| format!("cannot stage checksums: {error}"))?;
        fs::write(&signature_path, signature)
            .map_err(|error| format!("cannot stage signature: {error}"))?;
        fs::write(&key_path, public_key)
            .map_err(|error| format!("cannot stage signing key: {error}"))?;
        let gpg_program = gpg.display().to_string();
        let base = |extra: &[&str]| -> Vec<String> {
            let mut args = vec![
                "--homedir".to_owned(),
                gnupg.display().to_string(),
                "--batch".to_owned(),
                "--no-tty".to_owned(),
            ];
            args.extend(extra.iter().map(|part| (*part).to_owned()));
            args
        };
        let import = self.runner.run(
            &gpg_program,
            &base(&["--import", &key_path.display().to_string()]),
            Duration::from_secs(60),
        );
        if !import.success() {
            return Ok(GpgOutcome::Skipped(format!(
                "Could not import iron-proxy signing key — skipping GPG verification (SHA-256 still enforced): {}",
                import.stderr.chars().take(200).collect::<String>()
            )));
        }
        let verify = self.runner.run(
            &gpg_program,
            &base(&[
                "--verify",
                &signature_path.display().to_string(),
                &checksums_path.display().to_string(),
            ]),
            Duration::from_secs(60),
        );
        if !verify.success() {
            return Err(format!(
                "iron-proxy checksums.txt failed GPG signature verification — refusing to install (possible release-channel tampering). gpg: {}",
                verify.stderr.chars().take(300).collect::<String>()
            ));
        }
        Ok(GpgOutcome::Verified)
    }
}

/// Result of a successful managed install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledIronProxy {
    pub binary_path: PathBuf,
    pub version: String,
    pub gpg_verified: bool,
    pub warnings: Vec<String>,
}

/// Install inputs; every side effect is injected.
pub struct InstallEnv<'a> {
    pub profile_root: &'a Path,
    pub target: Option<&'a str>,
    pub force: bool,
    pub downloader: &'a dyn ProxyDownloader,
    pub extractor: &'a dyn ArchiveExtractor,
    pub gpg: &'a dyn GpgVerifier,
    pub runner: Arc<dyn CommandRunner>,
    pub version_cache: &'a IronProxyVersionCache,
}

/// Download, verify and atomically publish the pinned iron-proxy binary.
pub fn install_iron_proxy_with(env: &InstallEnv<'_>) -> Result<InstalledIronProxy, String> {
    let target = match env.target {
        Some(target) => target,
        None => host_target()
            .ok_or_else(|| "no pinned iron-proxy release for this platform".to_owned())?,
    };
    let release = pinned_release_for(target)
        .ok_or_else(|| format!("no pinned iron-proxy release for target {target:?}"))?;
    install_release_with(release, env)
}

fn install_release_with(
    release: &PinnedRelease,
    env: &InstallEnv<'_>,
) -> Result<InstalledIronProxy, String> {
    let destination = managed_binary_path(env.profile_root, release.target);
    if !env.force && destination.is_file() {
        env.version_cache.invalidate(&destination);
        let version = env.version_cache.version(&destination, &*env.runner);
        return Ok(InstalledIronProxy {
            binary_path: destination,
            version,
            gpg_verified: false,
            warnings: Vec::new(),
        });
    }
    let archive = env
        .downloader
        .download(release.archive.url, MAX_ARCHIVE_BYTES)
        .map_err(|error| format!("download failed for {}: {error}", release.archive.url))?;
    let checksums = env
        .downloader
        .download(release.checksums.url, MAX_METADATA_BYTES)
        .map_err(|error| format!("download failed for {}: {error}", release.checksums.url))?;
    let signature = env
        .downloader
        .download(release.signature.url, MAX_METADATA_BYTES)
        .map_err(|error| format!("download failed for {}: {error}", release.signature.url))?;
    let public_key = env
        .downloader
        .download(release.public_key.url, MAX_METADATA_BYTES)
        .map_err(|error| format!("download failed for {}: {error}", release.public_key.url))?;
    for (label, bytes, expected) in [
        ("archive", archive.as_slice(), release.archive.sha256),
        (
            "checksums.txt",
            checksums.as_slice(),
            release.checksums.sha256,
        ),
        (
            "checksums.txt.asc",
            signature.as_slice(),
            release.signature.sha256,
        ),
        (
            "public-key.asc",
            public_key.as_slice(),
            release.public_key.sha256,
        ),
    ] {
        let actual = sha256_hex(bytes);
        if actual != expected {
            return Err(format!(
                "iron-proxy {label} checksum mismatch (expected {expected}, got {actual}); refusing to install"
            ));
        }
    }
    let checksums_text = String::from_utf8_lossy(&checksums);
    let covers_archive = checksums_text.lines().any(|line| {
        let mut parts = line.split_whitespace();
        matches!(
            (parts.next(), parts.next(), parts.next()),
            (Some(hash), Some(name), None)
                if name.trim_start_matches('*') == release.archive_filename
                    && hash.eq_ignore_ascii_case(release.archive.sha256)
        )
    });
    if !covers_archive {
        return Err(
            "iron-proxy release checksums do not cover the pinned archive; refusing to install"
                .to_owned(),
        );
    }
    let mut warnings = Vec::new();
    let gpg_verified = match env.gpg.verify(&checksums, &signature, &public_key)? {
        GpgOutcome::Verified => true,
        GpgOutcome::Skipped(warning) => {
            warnings.push(warning);
            false
        }
    };
    let temp = tempfile::Builder::new()
        .prefix("hermes-iron-proxy-")
        .tempdir()
        .map_err(|error| format!("cannot create temp dir: {error}"))?;
    env.extractor.extract_tar_gz(&archive, temp.path())?;
    let extracted = locate_extracted_binary(temp.path()).ok_or_else(|| {
        "iron-proxy archive did not contain a regular iron-proxy binary".to_owned()
    })?;
    let bytes =
        fs::read(&extracted).map_err(|error| format!("cannot read extracted binary: {error}"))?;
    write_executable(&destination, &bytes)?;
    env.version_cache.invalidate(&destination);
    let version = env.version_cache.version(&destination, &*env.runner);
    Ok(InstalledIronProxy {
        binary_path: destination,
        version,
        gpg_verified,
        warnings,
    })
}

fn locate_extracted_binary(root: &Path) -> Option<PathBuf> {
    let direct = root.join("iron-proxy");
    if is_regular_file(&direct) {
        return Some(direct);
    }
    let entries: Vec<PathBuf> = fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .collect();
    if entries.len() == 1 {
        let child = &entries[0];
        let nested = child.join("iron-proxy");
        if child.is_dir() && is_regular_file(&nested) {
            return Some(nested);
        }
    }
    None
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
}

fn write_executable(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let _ = fs::remove_file(&tmp);
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o755);
    }
    let mut file = options
        .open(&tmp)
        .map_err(|error| format!("cannot write {}: {error}", tmp.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("cannot write {}: {error}", tmp.display()))?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    }
    fs::rename(&tmp, path)
        .map_err(|error| format!("cannot move {} into place: {error}", path.display()))
}

/// Per-process cache of non-empty `<binary> --version` output, keyed by path.
#[derive(Default)]
pub struct IronProxyVersionCache {
    entries: Mutex<BTreeMap<PathBuf, String>>,
}

impl IronProxyVersionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn version(&self, binary: &Path, runner: &dyn CommandRunner) -> String {
        if let Some(cached) = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(binary)
            .cloned()
        {
            return cached;
        }
        let env = allowlisted_env_from(&|name| std::env::var(name).ok());
        let output = runner.run_with_env(
            &binary.display().to_string(),
            &["--version".to_owned()],
            Duration::from_secs(RUN_TIMEOUT_SECONDS),
            Some(&env),
        );
        if output.error.is_some() || output.timed_out {
            return String::new();
        }
        let text = if !output.stdout.trim().is_empty() {
            output.stdout.trim().to_owned()
        } else {
            output.stderr.trim().to_owned()
        };
        if !text.is_empty() {
            self.entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(binary.to_path_buf(), text.clone());
        }
        text
    }

    pub fn invalidate(&self, binary: &Path) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(binary);
    }

    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// Resolve the binary: PATH first, then the managed pinned path for the host target.
pub fn find_iron_proxy_binary(
    profile_root: &Path,
    lookup: &dyn Fn(&str) -> Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(system) = lookup("iron-proxy") {
        return Some(system);
    }
    if let Some(target) = host_target() {
        let managed = managed_binary_path(profile_root, target);
        if managed.is_file() {
            return Some(managed);
        }
    }
    None
}

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = directory.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

/// `/proc/<pid>/cmdline` observation for PID-recycling checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CmdlineState {
    /// `/proc/self/cmdline` is unavailable on this host (use the `ps` fallback).
    Unavailable,
    /// The process exited between the liveness probe and the cmdline read.
    Missing,
    Bytes(Vec<u8>),
}

/// Injectable process/OS observation seam.
pub trait ProcessProbe: Send + Sync {
    fn pid_exists(&self, pid: u32) -> bool;
    fn environ(&self, _pid: u32) -> Option<Vec<u8>> {
        None
    }
    fn cmdline(&self, _pid: u32) -> CmdlineState {
        CmdlineState::Unavailable
    }
    fn proc_self_cmdline_exists(&self) -> bool {
        false
    }
    fn ps_comm(&self, _pid: u32) -> Option<String> {
        None
    }
    fn proc_starttime(&self, _pid: u32) -> Option<String> {
        None
    }
    fn terminate(&self, _pid: u32) -> bool {
        false
    }
    fn kill(&self, _pid: u32) -> bool {
        false
    }
}

/// System process probe using `/proc`, `ps` through the runner, and Unix signals.
pub struct SystemProcessProbe {
    runner: Arc<dyn CommandRunner>,
}

impl SystemProcessProbe {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }
}

impl ProcessProbe for SystemProcessProbe {
    fn pid_exists(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        #[cfg(unix)]
        {
            rustix::process::Pid::from_raw(pid as i32)
                .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
        }
        #[cfg(not(unix))]
        {
            true
        }
    }

    fn environ(&self, pid: u32) -> Option<Vec<u8>> {
        fs::read(format!("/proc/{pid}/environ")).ok()
    }

    fn cmdline(&self, pid: u32) -> CmdlineState {
        match fs::read(format!("/proc/{pid}/cmdline")) {
            Ok(bytes) => CmdlineState::Bytes(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => CmdlineState::Missing,
            Err(_) => CmdlineState::Unavailable,
        }
    }

    fn proc_self_cmdline_exists(&self) -> bool {
        Path::new("/proc/self/cmdline").exists()
    }

    fn ps_comm(&self, pid: u32) -> Option<String> {
        let output = self.runner.run(
            "ps",
            &[
                "-p".to_owned(),
                pid.to_string(),
                "-o".to_owned(),
                "comm=".to_owned(),
            ],
            Duration::from_secs(2),
        );
        output.success().then(|| output.stdout.trim().to_owned())
    }

    fn proc_starttime(&self, pid: u32) -> Option<String> {
        let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let close = text.rfind(')')?;
        let fields: Vec<&str> = text[close + 1..].split_whitespace().collect();
        fields.get(19).map(|field| (*field).to_owned())
    }

    fn terminate(&self, pid: u32) -> bool {
        signal_process(pid, false)
    }

    fn kill(&self, pid: u32) -> bool {
        signal_process(pid, true)
    }
}

fn signal_process(pid: u32, force: bool) -> bool {
    #[cfg(unix)]
    {
        let Some(pid) = rustix::process::Pid::from_raw(pid as i32) else {
            return false;
        };
        let signal = if force {
            rustix::process::Signal::KILL
        } else {
            rustix::process::Signal::TERM
        };
        rustix::process::kill_process(pid, signal).is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, force);
        false
    }
}

/// Read `iron-proxy.pid`; `None` when missing/corrupt/non-positive.
pub fn read_pid(state: &Path) -> Option<u32> {
    let text = fs::read_to_string(state.join("iron-proxy.pid")).ok()?;
    let pid = text.trim().parse::<u32>().ok()?;
    (pid > 0).then_some(pid)
}

/// Read the persisted nonce sibling of the pidfile; `None` on missing/empty/foreign-owner file.
pub fn read_persisted_nonce(state: &Path) -> Option<String> {
    let path = state.join("iron-proxy.nonce");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(&path).ok()?;
        if metadata.uid() != rustix::process::getuid().as_raw() {
            return None;
        }
    }
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn nonce_in_environ(environ: &[u8], nonce: &str) -> bool {
    let needle = format!("{NONCE_ENV}={nonce}");
    environ
        .split(|byte| *byte == 0)
        .any(|entry| entry == needle.as_bytes())
}

fn basename_starts_with_iron_proxy(value: &str) -> bool {
    value
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(value)
        .starts_with("iron-proxy")
}

/// True iff `pid` is alive AND is an iron-proxy process. PID-reuse defense in priority order:
/// our nonce in `/proc/<pid>/environ` (current start nonce and/or persisted sibling file),
/// `/proc/<pid>/cmdline` argv[0] basename, then `ps -o comm=` basename.
pub fn pid_alive_with(
    state: &Path,
    pid: u32,
    current_nonce: Option<&str>,
    probe: &dyn ProcessProbe,
) -> bool {
    if pid == 0 || !probe.pid_exists(pid) {
        return false;
    }
    let persisted = read_persisted_nonce(state);
    let mut candidates: Vec<String> = Vec::new();
    for candidate in [current_nonce.map(str::to_owned), persisted]
        .into_iter()
        .flatten()
    {
        if !candidate.is_empty() && !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    if !candidates.is_empty()
        && let Some(environ) = probe.environ(pid)
        && candidates
            .iter()
            .any(|nonce| nonce_in_environ(&environ, nonce))
    {
        return true;
    }
    if probe.proc_self_cmdline_exists() {
        match probe.cmdline(pid) {
            CmdlineState::Missing => return false,
            CmdlineState::Bytes(bytes) => {
                let first = bytes
                    .split(|byte| *byte == 0)
                    .next()
                    .map(String::from_utf8_lossy)
                    .unwrap_or_default();
                return basename_starts_with_iron_proxy(&first);
            }
            CmdlineState::Unavailable => {}
        }
    }
    if let Some(comm) = probe.ps_comm(pid) {
        return basename_starts_with_iron_proxy(comm.trim());
    }
    // Exotic platforms: if the OS says alive, believe it.
    true
}

pub fn forget_daemon(state: &Path) {
    let _ = fs::remove_file(state.join("iron-proxy.pid"));
    let _ = fs::remove_file(state.join("iron-proxy.nonce"));
}

fn private_open(path: &Path, append: bool) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true);
    if append {
        options.append(true);
    } else {
        options.truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

/// Write a pidfile atomically (create-new 0600, stale pidfile replaced once) plus the nonce sibling.
pub fn write_pidfile_safely(
    state: &Path,
    pid: u32,
    nonce: Option<&str>,
    alive: impl Fn(u32) -> bool,
) -> Result<(), String> {
    fs::create_dir_all(state)
        .map_err(|error| format!("cannot create {}: {error}", state.display()))?;
    let pidfile = state.join("iron-proxy.pid");
    let write_new = || -> std::io::Result<fs::File> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        options.open(&pidfile)
    };
    let mut file = match write_new() {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if let Some(existing) = read_pid(state)
                && alive(existing)
            {
                return Err(format!(
                    "Another iron-proxy start appears to be in progress (pidfile {} -> pid {existing}).  Run `hermes egress stop` if that proxy is stuck.",
                    pidfile.display()
                ));
            }
            let _ = fs::remove_file(&pidfile);
            write_new().map_err(|error| {
                format!(
                    "Refusing to write pidfile {}: {error}. Remove that path manually and retry.",
                    pidfile.display()
                )
            })?
        }
        Err(error) => {
            return Err(format!(
                "Refusing to write pidfile {}: {error}. Remove that path manually and retry.",
                pidfile.display()
            ));
        }
    };
    file.write_all(pid.to_string().as_bytes())
        .map_err(|error| format!("cannot write pidfile {}: {error}", pidfile.display()))?;
    if let Some(nonce) = nonce.filter(|value| !value.is_empty()) {
        let nonce_path = state.join("iron-proxy.nonce");
        if let Ok(mut file) = private_open(&nonce_path, false) {
            let _ = file.write_all(nonce.as_bytes());
        }
    }
    Ok(())
}

/// Injectable clock, sleeper and port-probe seam.
pub trait LifecycleRuntime: Send + Sync {
    fn now(&self) -> f64;
    fn sleep(&self, duration: Duration);
    fn port_listening(&self, host: &str, port: u16) -> bool;
}

#[derive(Default)]
pub struct SystemLifecycleRuntime;

impl LifecycleRuntime for SystemLifecycleRuntime {
    fn now(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64())
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn port_listening(&self, host: &str, port: u16) -> bool {
        let Ok(addresses) = (host, port).to_socket_addrs() else {
            return false;
        };
        addresses
            .into_iter()
            .any(|address| TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok())
    }
}

/// One spawned daemon process handle seam.
pub trait DaemonProcess: Send + Sync {
    fn pid(&self) -> u32;
    fn poll(&self) -> Option<i32>;
    fn terminate(&self) -> Result<(), String>;
    fn kill(&self) -> Result<(), String>;
    fn wait(&self, timeout: Duration) -> bool;
}

struct SystemDaemonProcess {
    child: Mutex<std::process::Child>,
}

impl DaemonProcess for SystemDaemonProcess {
    fn pid(&self) -> u32 {
        self.child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .id()
    }

    fn poll(&self) -> Option<i32> {
        self.child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_wait()
            .ok()
            .flatten()
            .map(|status| status.code().unwrap_or(-1))
    }

    fn terminate(&self) -> Result<(), String> {
        let pid = self.pid();
        if signal_process(pid, false) {
            Ok(())
        } else {
            self.child
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .kill()
                .map_err(|error| error.to_string())
        }
    }

    fn kill(&self) -> Result<(), String> {
        let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        child.kill().map_err(|error| error.to_string())
    }

    fn wait(&self, timeout: Duration) -> bool {
        let deadline = SystemTime::now() + timeout;
        loop {
            if self.poll().is_some() {
                return true;
            }
            if SystemTime::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Injectable daemon spawner seam.
pub trait DaemonSpawner: Send + Sync {
    fn spawn(
        &self,
        binary: &Path,
        config: &Path,
        env: &BTreeMap<String, String>,
        log_path: &Path,
    ) -> Result<Box<dyn DaemonProcess>, String>;
}

#[derive(Default)]
pub struct SystemDaemonSpawner;

impl DaemonSpawner for SystemDaemonSpawner {
    fn spawn(
        &self,
        binary: &Path,
        config: &Path,
        env: &BTreeMap<String, String>,
        log_path: &Path,
    ) -> Result<Box<dyn DaemonProcess>, String> {
        if let Some(parent) = log_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        let log = private_open(log_path, true).map_err(|error| {
            format!(
                "Refusing to write iron-proxy log {}: {error}. Remove that path manually and retry.",
                log_path.display()
            )
        })?;
        let log_err = log
            .try_clone()
            .map_err(|error| format!("failed to open iron-proxy log: {error}"))?;
        let mut command = Command::new(binary);
        command
            .arg("-config")
            .arg(config)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let child = command
            .spawn()
            .map_err(|error| format!("failed to spawn iron-proxy: {error}"))?;
        Ok(Box::new(SystemDaemonProcess {
            child: Mutex::new(child),
        }))
    }
}

/// Generate a fresh 32-hex nonce for PID-recycling defense.
pub fn generate_proxy_nonce() -> String {
    let mut bytes = [0u8; 16];
    let rng = ring::rand::SystemRandom::new();
    let _ = ring::rand::SecureRandom::fill(&rng, &mut bytes);
    hex::encode(bytes)
}

/// Inputs for [`start_proxy_with`]; `subprocess_env` is the already-filtered daemon environment.
pub struct StartRequest<'a> {
    pub profile_root: &'a Path,
    pub binary: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub subprocess_env: BTreeMap<String, String>,
    pub installer: Option<&'a dyn Fn() -> Result<PathBuf, String>>,
    pub nonce: Option<String>,
}

/// Snapshot of proxy state without side effects.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxyRuntimeStatus {
    pub binary_path: Option<PathBuf>,
    pub binary_version: String,
    pub config_path: Option<PathBuf>,
    pub ca_cert_path: Option<PathBuf>,
    pub pid: Option<u32>,
    pub listening: bool,
    pub tunnel_port: u16,
}

impl ProxyRuntimeStatus {
    pub fn configured(&self) -> bool {
        self.config_path.as_ref().is_some_and(|path| path.exists())
            && self.ca_cert_path.as_ref().is_some_and(|path| path.exists())
    }
}

fn parse_proxy_config(state: &Path) -> Option<serde_json::Value> {
    let text = fs::read_to_string(state.join("proxy.yaml")).ok()?;
    crate::document::parse_document(&text).ok()
}

fn tail_log(path: &Path, lines: usize) -> String {
    let Ok(bytes) = fs::read(path) else {
        return "(no log file)".to_owned();
    };
    let start = bytes.len().saturating_sub(8192);
    let text = String::from_utf8_lossy(&bytes[start..]);
    let all: Vec<&str> = text.lines().collect();
    let start = all.len().saturating_sub(lines);
    all[start..].join("\n")
}

fn abort_start(
    state: &Path,
    log_path: &Path,
    process: &dyn DaemonProcess,
    message: String,
    kill: bool,
) -> String {
    if kill {
        let _ = process.terminate();
        if !process.wait(Duration::from_secs(2)) {
            let _ = process.kill();
            let _ = process.wait(Duration::from_secs(2));
        }
    }
    forget_daemon(state);
    let tail = tail_log(log_path, 20);
    format!("{message}Last log lines:\n{tail}")
}

/// Spawn iron-proxy as a managed background subprocess (idempotent when already running).
pub fn start_proxy_with(
    request: &StartRequest<'_>,
    runtime: &dyn LifecycleRuntime,
    probe: &dyn ProcessProbe,
    spawner: &dyn DaemonSpawner,
    version_cache: &IronProxyVersionCache,
    runner: &dyn CommandRunner,
) -> Result<ProxyRuntimeStatus, String> {
    let state = state_dir(request.profile_root);
    if let Some(existing) = read_pid(&state)
        && pid_alive_with(&state, existing, None, probe)
    {
        return Ok(status_with(
            request.profile_root,
            probe,
            runtime,
            runner,
            version_cache,
            &find_on_path,
        ));
    }
    let binary = match &request.binary {
        Some(binary) => Some(binary.clone()),
        None => {
            let found = find_iron_proxy_binary(request.profile_root, &find_on_path);
            if found.is_none()
                && let Some(installer) = request.installer
            {
                installer().ok()
            } else {
                found
            }
        }
    };
    let Some(binary) = binary else {
        return Err("iron-proxy binary not available — run `hermes egress install`.".to_owned());
    };
    let config_path = request
        .config_path
        .clone()
        .unwrap_or_else(|| state.join("proxy.yaml"));
    if !config_path.exists() {
        return Err(format!(
            "iron-proxy config not found at {}. Run `hermes egress setup` first.",
            config_path.display()
        ));
    }
    let config = parse_proxy_config(&state);
    let mut env = request.subprocess_env.clone();
    if config
        .as_ref()
        .is_some_and(|config| crate::proxy_sources::management_listen(config).is_some())
    {
        let token = ensure_management_token(&state)?;
        env.insert(crate::proxy_sources::MGMT_API_KEY_ENV.to_owned(), token);
    }
    let nonce = request
        .nonce
        .clone()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(generate_proxy_nonce);
    env.insert(NONCE_ENV.to_owned(), nonce.clone());
    let log_path = state.join("iron-proxy.log");
    let process = spawner.spawn(&binary, &config_path, &env, &log_path)?;
    let pid = process.pid();
    let state_for_alive = state.clone();
    let nonce_for_alive = nonce.clone();
    if let Err(error) = write_pidfile_safely(&state, pid, Some(&nonce), move |existing| {
        pid_alive_with(&state_for_alive, existing, Some(&nonce_for_alive), probe)
    }) {
        let _ = process.terminate();
        let _ = process.wait(Duration::from_secs(2));
        return Err(error);
    }
    let (probe_host, tunnel_port) = config.as_ref().map_or_else(
        || ("127.0.0.1".to_owned(), DEFAULT_TUNNEL_PORT),
        |config| probe_target(config, DEFAULT_TUNNEL_PORT),
    );
    let deadline = runtime.now() + STARTUP_GRACE_SECONDS;
    let mut listening = false;
    loop {
        if let Some(code) = process.poll() {
            return Err(abort_start(
                &state,
                &log_path,
                &*process,
                format!("iron-proxy exited immediately (code {code}). "),
                false,
            ));
        }
        if runtime.port_listening(&probe_host, tunnel_port) {
            listening = true;
            break;
        }
        if runtime.now() >= deadline {
            break;
        }
        runtime.sleep(Duration::from_millis(100));
    }
    if let Some(code) = process.poll() {
        return Err(abort_start(
            &state,
            &log_path,
            &*process,
            format!("iron-proxy exited immediately (code {code}). "),
            false,
        ));
    }
    if !listening {
        return Err(abort_start(
            &state,
            &log_path,
            &*process,
            format!(
                "iron-proxy did not bind {probe_host}:{tunnel_port} within {STARTUP_GRACE_SECONDS}s.  Process was killed.  "
            ),
            true,
        ));
    }
    let version = version_cache.version(&binary, runner);
    Ok(ProxyRuntimeStatus {
        binary_path: Some(binary),
        binary_version: version,
        config_path: config_path.exists().then_some(config_path),
        ca_cert_path: state.join("ca.crt").exists().then(|| state.join("ca.crt")),
        pid: Some(pid),
        listening,
        tunnel_port,
    })
}

/// Stop the managed daemon; returns true when it was running. A recycled PID is never SIGKILLed.
pub fn stop_proxy_with(
    profile_root: &Path,
    runtime: &dyn LifecycleRuntime,
    probe: &dyn ProcessProbe,
) -> bool {
    let state = state_dir(profile_root);
    let Some(pid) = read_pid(&state) else {
        forget_daemon(&state);
        return false;
    };
    if !pid_alive_with(&state, pid, None, probe) {
        forget_daemon(&state);
        return false;
    }
    let starttime_before = probe.proc_starttime(pid);
    if !probe.terminate(pid) {
        forget_daemon(&state);
        return false;
    }
    let deadline = runtime.now() + STOP_GRACE_SECONDS;
    let mut gone = false;
    while runtime.now() < deadline {
        if !pid_alive_with(&state, pid, None, probe) {
            gone = true;
            break;
        }
        runtime.sleep(Duration::from_secs_f64(STOP_POLL_SECONDS));
    }
    if !gone {
        let starttime_after = probe.proc_starttime(pid);
        let recycled = match (&starttime_before, &starttime_after) {
            (Some(before), Some(after)) => before != after,
            _ => false,
        };
        if !recycled && pid_alive_with(&state, pid, None, probe) {
            let _ = probe.kill(pid);
        }
    }
    forget_daemon(&state);
    true
}

/// Status snapshot with injectable probes/lookups.
pub fn status_with(
    profile_root: &Path,
    probe: &dyn ProcessProbe,
    runtime: &dyn LifecycleRuntime,
    runner: &dyn CommandRunner,
    version_cache: &IronProxyVersionCache,
    lookup: &dyn Fn(&str) -> Option<PathBuf>,
) -> ProxyRuntimeStatus {
    let state = state_dir(profile_root);
    let target = parse_proxy_config(&state).map_or_else(
        || ("127.0.0.1".to_owned(), DEFAULT_TUNNEL_PORT),
        |config| probe_target(&config, DEFAULT_TUNNEL_PORT),
    );
    let binary = find_iron_proxy_binary(profile_root, lookup);
    let version = binary
        .as_ref()
        .map_or_else(String::new, |path| version_cache.version(path, runner));
    let config_path = state.join("proxy.yaml");
    let ca_path = state.join("ca.crt");
    let pid = read_pid(&state).filter(|pid| pid_alive_with(&state, *pid, None, probe));
    let listening = pid.is_some() && runtime.port_listening(&target.0, target.1);
    ProxyRuntimeStatus {
        binary_path: binary,
        binary_version: version,
        config_path: config_path.exists().then_some(config_path),
        ca_cert_path: ca_path.exists().then_some(ca_path),
        pid,
        listening,
        tunnel_port: target.1,
    }
}

/// `reload_proxy` with the lifecycle liveness check (nonce-aware) wired in.
pub fn reload_proxy_with_probe(
    profile_root: &Path,
    probe: &dyn ProcessProbe,
    http: &dyn crate::proxy_sources::ProxyHttpClient,
) -> Result<(), String> {
    let state = state_dir(profile_root);
    reload_proxy_with(&state, |pid| pid_alive_with(&state, pid, None, probe), http)
}

/// Build the daemon environment for a profile (mappings + allowlist + optional refresh).
pub fn daemon_env_for_profile(
    profile_root: &Path,
    secrets: &dyn SecretSource,
    extra_env: Option<&BTreeMap<String, String>>,
    refresh: Option<(RefreshSecrets<'_>, bool)>,
) -> Result<BTreeMap<String, String>, String> {
    let state = state_dir(profile_root);
    let mappings = load_mappings(&state);
    crate::proxy_sources::build_proxy_subprocess_env_with(&mappings, secrets, extra_env, refresh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy_sources::{CommandOutput, HttpResponse};
    use std::sync::atomic::Ordering;

    struct FakeRunner {
        version: Mutex<Result<String, String>>,
        calls: Mutex<usize>,
    }

    impl FakeRunner {
        fn new(version: &str) -> Self {
            Self {
                version: Mutex::new(Ok(version.to_owned())),
                calls: Mutex::new(0),
            }
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, _program: &str, _args: &[String], _timeout: Duration) -> CommandOutput {
            *self.calls.lock().unwrap() += 1;
            match self.version.lock().unwrap().clone() {
                Ok(stdout) => CommandOutput {
                    code: Some(0),
                    stdout,
                    ..CommandOutput::default()
                },
                Err(error) => CommandOutput {
                    error: Some(error),
                    ..CommandOutput::default()
                },
            }
        }
    }

    struct FakeDownloader {
        files: BTreeMap<String, Vec<u8>>,
    }

    impl ProxyDownloader for FakeDownloader {
        fn download(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
            let bytes = self
                .files
                .get(url)
                .ok_or_else(|| format!("unexpected URL {url}"))?;
            if bytes.len() > max_bytes {
                return Err("too large".into());
            }
            Ok(bytes.clone())
        }
    }

    struct FakeExtractor;
    impl ArchiveExtractor for FakeExtractor {
        fn extract_tar_gz(&self, _archive: &[u8], destination: &Path) -> Result<(), String> {
            fs::write(destination.join("iron-proxy"), b"#!/bin/sh\n").map_err(|e| e.to_string())
        }
    }

    struct FakeGpg {
        outcome: Result<GpgOutcome, String>,
    }
    impl GpgVerifier for FakeGpg {
        fn verify(&self, _: &[u8], _: &[u8], _: &[u8]) -> Result<GpgOutcome, String> {
            self.outcome.clone()
        }
    }

    fn synthetic_release(
        target: &str,
        archive: &[u8],
        checksums: &[u8],
        signature: &[u8],
        key: &[u8],
    ) -> (PinnedRelease, BTreeMap<String, Vec<u8>>) {
        let target: &'static str = Box::leak(target.to_owned().into_boxed_str());
        let archive_url: &'static str =
            Box::leak(format!("https://example.test/{target}.tar.gz").into_boxed_str());
        let checksums_url: &'static str =
            Box::leak(format!("https://example.test/{target}.checksums.txt").into_boxed_str());
        let signature_url: &'static str =
            Box::leak(format!("https://example.test/{target}.checksums.txt.asc").into_boxed_str());
        let key_url: &'static str =
            Box::leak(format!("https://example.test/{target}.key.asc").into_boxed_str());
        let archive_filename: &'static str = Box::leak(format!("{target}.tar.gz").into_boxed_str());
        let release = PinnedRelease {
            target,
            archive_filename,
            archive: PinnedArtifact {
                url: archive_url,
                sha256: Box::leak(sha256_hex(archive).into_boxed_str()),
            },
            checksums: PinnedArtifact {
                url: checksums_url,
                sha256: Box::leak(sha256_hex(checksums).into_boxed_str()),
            },
            signature: PinnedArtifact {
                url: signature_url,
                sha256: Box::leak(sha256_hex(signature).into_boxed_str()),
            },
            public_key: PinnedArtifact {
                url: key_url,
                sha256: Box::leak(sha256_hex(key).into_boxed_str()),
            },
        };
        let mut files = BTreeMap::new();
        files.insert(archive_url.to_owned(), archive.to_vec());
        files.insert(checksums_url.to_owned(), checksums.to_vec());
        files.insert(signature_url.to_owned(), signature.to_vec());
        files.insert(key_url.to_owned(), key.to_vec());
        (release, files)
    }

    fn run_synthetic_install(
        gpg: Result<GpgOutcome, String>,
        archive: &[u8],
        checksums: &[u8],
        extractor: &dyn ArchiveExtractor,
        runner: Arc<dyn CommandRunner>,
    ) -> (tempfile::TempDir, Result<InstalledIronProxy, String>) {
        let dir = tempfile::tempdir().unwrap();
        let signature = b"signature-bytes";
        let key = b"key-bytes";
        let (release, files) = synthetic_release("linux-x64", archive, checksums, signature, key);
        let downloader = FakeDownloader { files };
        let verifier = FakeGpg { outcome: gpg };
        let cache = IronProxyVersionCache::new();
        let env = InstallEnv {
            profile_root: dir.path(),
            target: Some("linux-x64"),
            force: true,
            downloader: &downloader,
            extractor,
            gpg: &verifier,
            runner,
            version_cache: &cache,
        };
        let result = install_release_with(&release, &env);
        (dir, result)
    }

    #[test]
    fn pinned_releases_match_lock_metadata_and_platform_targets() {
        let release = pinned_release_for("linux-x64").unwrap();
        assert_eq!(release.archive.sha256.len(), 64);
        assert_eq!(
            release.archive_filename,
            "iron-proxy_0.39.0_linux_amd64.tar.gz"
        );
        assert!(release.checksums.url.ends_with("/checksums.txt"));
        assert!(
            release
                .public_key
                .url
                .contains("be5f255d0d9d10d8573bd65f480dd48a07772bf1")
        );
        assert!(pinned_release_for("win32-x64").is_none());
    }

    #[test]
    fn install_publishes_verified_binary_and_warns_on_skipped_gpg() {
        let runner = Arc::new(FakeRunner::new("iron-proxy 0.39.0"));
        let archive = b"archive-bytes";
        let checksums = format!("{}  linux-x64.tar.gz\n", sha256_hex(archive));
        let (dir, result) = run_synthetic_install(
            Ok(GpgOutcome::Skipped("gpg unavailable".into())),
            archive,
            checksums.as_bytes(),
            &FakeExtractor,
            runner.clone(),
        );
        let installed = result.unwrap();
        assert!(!installed.gpg_verified);
        assert_eq!(installed.warnings, ["gpg unavailable"]);
        assert_eq!(
            installed.binary_path,
            managed_binary_path(dir.path(), "linux-x64")
        );
        assert!(installed.binary_path.is_file());
        assert_eq!(installed.version, "iron-proxy 0.39.0");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&installed.binary_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
        }
        // Reinstall without force reuses the managed binary and never downloads again.
        let empty = FakeDownloader {
            files: BTreeMap::new(),
        };
        let cache = IronProxyVersionCache::new();
        let env = InstallEnv {
            profile_root: dir.path(),
            target: Some("linux-x64"),
            force: false,
            downloader: &empty,
            extractor: &FakeExtractor,
            gpg: &FakeGpg {
                outcome: Ok(GpgOutcome::Verified),
            },
            runner,
            version_cache: &cache,
        };
        let reuse = install_release_with(
            &synthetic_release("linux-x64", archive, checksums.as_bytes(), b"s", b"k").0,
            &env,
        )
        .unwrap();
        assert!(!reuse.gpg_verified);
        assert!(reuse.warnings.is_empty());
    }

    #[test]
    fn install_rejects_hash_mismatch_checksum_coverage_and_bad_signature() {
        let runner = Arc::new(FakeRunner::new("iron-proxy 0.39.0"));
        let archive = b"archive-bytes";
        let release = synthetic_release("linux-x64", archive, b"c", b"s", b"k").0;
        let mut files = BTreeMap::new();
        files.insert(release.archive.url.to_owned(), b"tampered".to_vec());
        files.insert(release.checksums.url.to_owned(), b"c".to_vec());
        files.insert(release.signature.url.to_owned(), b"s".to_vec());
        files.insert(release.public_key.url.to_owned(), b"k".to_vec());
        let dir = tempfile::tempdir().unwrap();
        let cache = IronProxyVersionCache::new();
        let env = InstallEnv {
            profile_root: dir.path(),
            target: Some("linux-x64"),
            force: true,
            downloader: &FakeDownloader { files },
            extractor: &FakeExtractor,
            gpg: &FakeGpg {
                outcome: Ok(GpgOutcome::Verified),
            },
            runner: runner.clone(),
            version_cache: &cache,
        };
        let error = install_release_with(&release, &env).unwrap_err();
        assert!(error.contains("checksum mismatch"), "{error}");
        assert!(!managed_binary_path(dir.path(), "linux-x64").exists());

        let (_dir, missing_coverage) = run_synthetic_install(
            Ok(GpgOutcome::Verified),
            archive,
            b"not-the-hash  linux-x64.tar.gz\n",
            &FakeExtractor,
            runner.clone(),
        );
        let error = missing_coverage.unwrap_err();
        assert!(error.contains("checksums do not cover"), "{error}");

        let checksums = format!("{}  linux-x64.tar.gz\n", sha256_hex(archive));
        let (_dir, bad_sig) = run_synthetic_install(
            Err(
                "iron-proxy checksums.txt failed GPG signature verification — refusing to install"
                    .into(),
            ),
            archive,
            checksums.as_bytes(),
            &FakeExtractor,
            runner,
        );
        assert!(bad_sig.unwrap_err().contains("GPG signature verification"));
    }

    struct FakeRuntime {
        now: Mutex<f64>,
        listening: std::sync::atomic::AtomicBool,
        step: f64,
    }

    impl FakeRuntime {
        fn new(start: f64, step: f64, listening: bool) -> Self {
            Self {
                now: Mutex::new(start),
                listening: std::sync::atomic::AtomicBool::new(listening),
                step,
            }
        }
    }

    impl LifecycleRuntime for FakeRuntime {
        fn now(&self) -> f64 {
            *self.now.lock().unwrap()
        }
        fn sleep(&self, _duration: Duration) {
            *self.now.lock().unwrap() += if self.step > 0.0 { self.step } else { 1.0 };
        }
        fn port_listening(&self, _host: &str, _port: u16) -> bool {
            self.listening.load(Ordering::SeqCst)
        }
    }

    struct FakeDaemon {
        pid: u32,
        exit: Mutex<Option<i32>>,
        terminated: Mutex<bool>,
        killed: Mutex<bool>,
        wait_returns: bool,
    }

    impl FakeDaemon {
        fn new(pid: u32, exit: Option<i32>) -> Self {
            Self {
                pid,
                exit: Mutex::new(exit),
                terminated: Mutex::new(false),
                killed: Mutex::new(false),
                wait_returns: true,
            }
        }
    }

    impl DaemonProcess for FakeDaemon {
        fn pid(&self) -> u32 {
            self.pid
        }
        fn poll(&self) -> Option<i32> {
            *self.exit.lock().unwrap()
        }
        fn terminate(&self) -> Result<(), String> {
            *self.terminated.lock().unwrap() = true;
            Ok(())
        }
        fn kill(&self) -> Result<(), String> {
            *self.killed.lock().unwrap() = true;
            Ok(())
        }
        fn wait(&self, _timeout: Duration) -> bool {
            self.wait_returns
        }
    }

    struct FakeSpawner {
        pid: u32,
        exit_immediately: bool,
        spawns: Mutex<usize>,
        env: Mutex<BTreeMap<String, String>>,
    }

    impl DaemonSpawner for FakeSpawner {
        fn spawn(
            &self,
            _binary: &Path,
            _config: &Path,
            env: &BTreeMap<String, String>,
            log_path: &Path,
        ) -> Result<Box<dyn DaemonProcess>, String> {
            *self.spawns.lock().unwrap() += 1;
            *self.env.lock().unwrap() = env.clone();
            let _ = fs::write(log_path, "starting\nboom\n");
            Ok(Box::new(FakeDaemon::new(
                self.pid,
                if self.exit_immediately { Some(1) } else { None },
            )))
        }
    }

    #[derive(Default)]
    struct FakeProbe {
        exists: Mutex<bool>,
        environ: Mutex<Option<Vec<u8>>>,
        cmdline: Mutex<Option<CmdlineState>>,
        proc_mounted: Mutex<bool>,
        ps: Mutex<Option<String>>,
        starttimes: Mutex<Vec<Option<String>>>,
        terminated: Mutex<usize>,
        killed: Mutex<usize>,
    }

    impl ProcessProbe for FakeProbe {
        fn pid_exists(&self, pid: u32) -> bool {
            pid > 0 && *self.exists.lock().unwrap()
        }
        fn environ(&self, _pid: u32) -> Option<Vec<u8>> {
            self.environ.lock().unwrap().clone()
        }
        fn cmdline(&self, _pid: u32) -> CmdlineState {
            self.cmdline
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(CmdlineState::Unavailable)
        }
        fn proc_self_cmdline_exists(&self) -> bool {
            *self.proc_mounted.lock().unwrap()
        }
        fn ps_comm(&self, _pid: u32) -> Option<String> {
            self.ps.lock().unwrap().clone()
        }
        fn proc_starttime(&self, _pid: u32) -> Option<String> {
            let mut values = self.starttimes.lock().unwrap();
            if values.len() > 1 {
                Some(values.remove(0).unwrap_or_default())
            } else {
                values.first().cloned().flatten()
            }
        }
        fn terminate(&self, _pid: u32) -> bool {
            *self.terminated.lock().unwrap() += 1;
            true
        }
        fn kill(&self, _pid: u32) -> bool {
            *self.killed.lock().unwrap() += 1;
            true
        }
    }

    fn write_config(dir: &Path, with_mgmt: bool) -> PathBuf {
        let state = dir.join("proxy");
        fs::create_dir_all(&state).unwrap();
        let text = if with_mgmt {
            "proxy:\n  tunnel_listen: 127.0.0.1:9190\nmanagement:\n  listen: 127.0.0.1:9192\n"
        } else {
            "proxy:\n  tunnel_listen: 127.0.0.1:9190\n"
        };
        fs::write(state.join("proxy.yaml"), text).unwrap();
        fs::write(state.join("ca.crt"), "cert").unwrap();
        state.join("proxy.yaml")
    }

    #[test]
    fn version_cache_only_caches_non_empty_output() {
        let cache = IronProxyVersionCache::new();
        let runner = FakeRunner::new("iron-proxy 0.39.0");
        let binary = Path::new("/opt/iron-proxy");
        assert_eq!(cache.version(binary, &runner), "iron-proxy 0.39.0");
        assert_eq!(cache.version(binary, &runner), "iron-proxy 0.39.0");
        assert_eq!(*runner.calls.lock().unwrap(), 1);
        cache.invalidate(binary);
        assert_eq!(cache.version(binary, &runner), "iron-proxy 0.39.0");
        assert_eq!(*runner.calls.lock().unwrap(), 2);

        let empty = FakeRunner::new("  ");
        let empty_binary = Path::new("/opt/empty");
        assert_eq!(cache.version(empty_binary, &empty), "");
        assert_eq!(cache.version(empty_binary, &empty), "");
        assert_eq!(*empty.calls.lock().unwrap(), 2);
    }

    #[test]
    fn pid_alive_prefers_nonce_then_cmdline_then_ps_and_rejects_missing_cmdline() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_dir(dir.path());
        fs::create_dir_all(&state).unwrap();
        let probe = FakeProbe::default();
        *probe.exists.lock().unwrap() = true;
        *probe.environ.lock().unwrap() =
            Some(format!("PATH=/usr/bin\0{NONCE_ENV}=persisted-nonce\0").into_bytes());
        fs::write(state.join("iron-proxy.nonce"), "persisted-nonce").unwrap();
        assert!(pid_alive_with(&state, 42, None, &probe));
        // A current nonce also proves ownership even without a persisted file.
        fs::remove_file(state.join("iron-proxy.nonce")).unwrap();
        *probe.environ.lock().unwrap() = Some(format!("{NONCE_ENV}=current-nonce\0").into_bytes());
        assert!(pid_alive_with(&state, 42, Some("current-nonce"), &probe));
        // No nonce match: /proc mounted, cmdline basename is checked.
        *probe.environ.lock().unwrap() = Some(b"OTHER=1\0".to_vec());
        *probe.proc_mounted.lock().unwrap() = true;
        *probe.cmdline.lock().unwrap() = Some(CmdlineState::Bytes(
            b"/usr/local/bin/iron-proxy\0-config\0".to_vec(),
        ));
        assert!(pid_alive_with(&state, 42, None, &probe));
        *probe.cmdline.lock().unwrap() =
            Some(CmdlineState::Bytes(b"tail\0iron-proxy.log\0".to_vec()));
        assert!(!pid_alive_with(&state, 42, None, &probe));
        // Missing cmdline after the liveness probe is dead, not ps-believed-alive.
        *probe.ps.lock().unwrap() = Some("iron-proxy".into());
        *probe.cmdline.lock().unwrap() = Some(CmdlineState::Missing);
        assert!(!pid_alive_with(&state, 42, None, &probe));
        // Non-Linux fallback uses ps comm.
        *probe.proc_mounted.lock().unwrap() = false;
        assert!(pid_alive_with(&state, 42, None, &probe));
        *probe.ps.lock().unwrap() = Some("/opt/tail".into());
        assert!(!pid_alive_with(&state, 42, None, &probe));
        *probe.ps.lock().unwrap() = None;
        assert!(pid_alive_with(&state, 42, None, &probe));
    }

    #[test]
    fn start_writes_pidfile_nonce_mgmt_token_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = write_config(dir.path(), true);
        let runner: Arc<dyn CommandRunner> = Arc::new(FakeRunner::new("iron-proxy 0.39.0"));
        let cache = IronProxyVersionCache::new();
        let runtime = FakeRuntime::new(100.0, 1.0, true);
        let probe = FakeProbe::default();
        *probe.exists.lock().unwrap() = true;
        *probe.environ.lock().unwrap() = Some(format!("{NONCE_ENV}=fixed-nonce\0").into_bytes());
        let spawner = FakeSpawner {
            pid: 4242,
            exit_immediately: false,
            spawns: Mutex::new(0),
            env: Mutex::new(BTreeMap::new()),
        };
        let binary = dir.path().join("iron-proxy");
        fs::write(&binary, "bin").unwrap();
        let mut env = BTreeMap::new();
        env.insert("PATH".to_owned(), "/usr/bin".to_owned());
        let request = StartRequest {
            profile_root: dir.path(),
            binary: Some(binary.clone()),
            config_path: Some(config_path),
            subprocess_env: env,
            installer: None,
            nonce: Some("fixed-nonce".to_owned()),
        };
        let status =
            start_proxy_with(&request, &runtime, &probe, &spawner, &cache, &*runner).unwrap();
        assert_eq!(status.pid, Some(4242));
        assert!(status.listening);
        assert_eq!(status.tunnel_port, 9190);
        assert_eq!(status.binary_version, "iron-proxy 0.39.0");
        assert_eq!(
            fs::read_to_string(dir.path().join("proxy/iron-proxy.pid")).unwrap(),
            "4242"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("proxy/iron-proxy.nonce")).unwrap(),
            "fixed-nonce"
        );
        let captured = spawner.env.lock().unwrap();
        assert_eq!(
            captured.get(NONCE_ENV).map(String::as_str),
            Some("fixed-nonce")
        );
        let token = fs::read_to_string(dir.path().join("proxy/management.token")).unwrap();
        assert_eq!(
            captured.get(crate::proxy_sources::MGMT_API_KEY_ENV),
            Some(&token)
        );
        // Idempotent when already running.
        let second =
            start_proxy_with(&request, &runtime, &probe, &spawner, &cache, &*runner).unwrap();
        assert_eq!(second.pid, Some(4242));
        assert_eq!(*spawner.spawns.lock().unwrap(), 1);
    }

    #[test]
    fn start_failures_remove_pidfile_and_kill_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = write_config(dir.path(), false);
        let runner: Arc<dyn CommandRunner> = Arc::new(FakeRunner::new("iron-proxy 0.39.0"));
        let cache = IronProxyVersionCache::new();
        let probe = FakeProbe::default();
        *probe.exists.lock().unwrap() = false;
        let binary = dir.path().join("iron-proxy");
        fs::write(&binary, "bin").unwrap();
        let request = StartRequest {
            profile_root: dir.path(),
            binary: Some(binary.clone()),
            config_path: Some(config_path.clone()),
            subprocess_env: BTreeMap::new(),
            installer: None,
            nonce: Some("n".to_owned()),
        };
        let exiting = FakeSpawner {
            pid: 5000,
            exit_immediately: true,
            spawns: Mutex::new(0),
            env: Mutex::new(BTreeMap::new()),
        };
        let runtime = FakeRuntime::new(1.0, 1.0, true);
        let error =
            start_proxy_with(&request, &runtime, &probe, &exiting, &cache, &*runner).unwrap_err();
        assert!(error.contains("exited immediately (code 1)"), "{error}");
        assert!(error.contains("boom"), "{error}");
        assert!(!dir.path().join("proxy/iron-proxy.pid").exists());

        let never_listening = FakeSpawner {
            pid: 5001,
            exit_immediately: false,
            spawns: Mutex::new(0),
            env: Mutex::new(BTreeMap::new()),
        };
        let runtime = FakeRuntime::new(1.0, 1.0, false);
        let error = start_proxy_with(
            &request,
            &runtime,
            &probe,
            &never_listening,
            &cache,
            &*runner,
        )
        .unwrap_err();
        assert!(error.contains("did not bind 127.0.0.1:9190"), "{error}");
        assert!(!dir.path().join("proxy/iron-proxy.pid").exists());
        assert!(!dir.path().join("proxy/iron-proxy.nonce").exists());
    }

    #[test]
    fn stop_is_idempotent_and_skips_sigkill_when_pid_was_recycled() {
        let dir = tempfile::tempdir().unwrap();
        let state = write_config(dir.path(), false)
            .parent()
            .unwrap()
            .to_path_buf();
        write_pidfile_safely(&state, 7000, Some("nonce-a"), |_| false).unwrap();
        let runtime = FakeRuntime::new(1.0, 1.0, false);
        let probe = FakeProbe::default();
        *probe.exists.lock().unwrap() = false;
        assert!(!stop_proxy_with(dir.path(), &runtime, &probe));
        assert!(!state.join("iron-proxy.pid").exists());

        write_pidfile_safely(&state, 7001, Some("nonce-b"), |_| false).unwrap();
        *probe.exists.lock().unwrap() = true;
        *probe.environ.lock().unwrap() = Some(format!("{NONCE_ENV}=nonce-b\0").into_bytes());
        *probe.starttimes.lock().unwrap() = vec![Some("111".to_owned()), Some("222".to_owned())];
        assert!(stop_proxy_with(dir.path(), &runtime, &probe));
        assert_eq!(*probe.terminated.lock().unwrap(), 1);
        assert_eq!(*probe.killed.lock().unwrap(), 0);
        assert!(!state.join("iron-proxy.pid").exists());
        assert!(!state.join("iron-proxy.nonce").exists());
    }

    #[test]
    fn reload_wrapper_uses_nonce_probe_for_liveness() {
        struct FakeHttp;
        impl crate::proxy_sources::ProxyHttpClient for FakeHttp {
            fn send(
                &self,
                _request: &crate::proxy_sources::HttpRequest,
            ) -> Result<HttpResponse, String> {
                Ok(HttpResponse {
                    status: 200,
                    body: String::new(),
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let state = write_config(dir.path(), true)
            .parent()
            .unwrap()
            .to_path_buf();
        write_pidfile_safely(&state, 7100, Some("nonce-r"), |_| false).unwrap();
        fs::write(state.join("management.token"), "mgmt\n").unwrap();
        let probe = FakeProbe::default();
        *probe.exists.lock().unwrap() = true;
        *probe.environ.lock().unwrap() = Some(format!("{NONCE_ENV}=nonce-r\0").into_bytes());
        reload_proxy_with_probe(dir.path(), &probe, &FakeHttp).unwrap();
        // Liveness false -> not running error.
        *probe.exists.lock().unwrap() = false;
        assert!(
            reload_proxy_with_probe(dir.path(), &probe, &FakeHttp)
                .unwrap_err()
                .contains("not running")
        );
    }
}

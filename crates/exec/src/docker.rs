//! The `docker` backend (upstream `terminal_backends/docker.py`): a hardened long-lived container
//! (`--cap-drop ALL`, `no-new-privileges`, size-limited tmpfs, resource limits), bind-mounted host
//! workspace / persistent sandbox, name-only env forwarding, and `docker exec` per command.
//!
//! The container is started lazily on the first command; requirement checks surface actionable
//! errors (`Docker executable not found...`, daemon not responding) as [`ExecError::Unavailable`].

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::backend::{CommandSpec, ExecBackend, ExecError, RawOutcome, Signal, Spawned};
use crate::capture::Collector;
use hermes_config::egress_docker::{
    DockerEgressPosture, EGRESS_LABEL_KEY, EGRESS_OFF, check_docker_env_collisions,
    check_extra_args_collisions, check_forward_env_collisions, merge_egress_env,
};

/// Upstream `DEFAULT_SANDBOX_IMAGE`.
pub const DEFAULT_IMAGE: &str = "nousresearch/hermes-sandbox:desktop";
/// Default `/dev/shm` size (`terminal.docker_shm_size`).
pub const DEFAULT_SHM_SIZE: &str = "1g";
const DEFAULT_PIDS_LIMIT: &str = "2048";
const DOCKER_SEARCH_PATHS: [&str; 3] = [
    "/usr/local/bin/docker",
    "/opt/homebrew/bin/docker",
    "/Applications/Docker.app/Contents/Resources/bin/docker",
];
const WORKSPACE_LABEL_KEY: &str = "hermes-workspace";
const ENVIRONMENT_LABEL_KEY: &str = "hermes-environment";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Configuration for one Docker execution environment (the container-side shape of the
/// `terminal.docker_*` / `terminal.container_*` keys).
#[derive(Clone, Debug, PartialEq)]
pub struct DockerConfig {
    pub image: String,
    /// Requested working directory inside the container (`~` maps to `/root`).
    pub cwd: String,
    pub task_id: String,
    pub cpu: f64,
    /// Container memory limit in MB.
    pub memory_mb: u64,
    /// Container disk limit in MB.
    pub disk_mb: u64,
    /// Persist `/root` and `/workspace` in host sandbox directories (`container_persistent`).
    pub persistent_filesystem: bool,
    pub volumes: Vec<String>,
    pub forward_env: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub network: bool,
    /// Host directory to bind into the container when cwd mounting is enabled.
    pub host_cwd: Option<PathBuf>,
    pub auto_mount_cwd: bool,
    pub run_as_host_user: bool,
    pub extra_args: Vec<String>,
    pub persist_across_processes: bool,
    pub shm_size: String,
    pub shared_container_key: String,
    pub snap_compat: bool,
    pub image_pinned: bool,
    pub orphan_reaper: bool,
    pub profile_name: String,
    pub sandbox_dir: Option<PathBuf>,
    pub hermes_home: Option<PathBuf>,
    /// Explicit docker/podman executable (overrides `HERMES_DOCKER_BINARY` and PATH lookup).
    pub docker_binary: Option<PathBuf>,
    /// Optional host env overlay consulted before the process environment when resolving
    /// `forward_env` values (tests / embedded callers).
    pub host_env: BTreeMap<String, String>,
    /// Active iron-proxy egress posture; `None` keeps the container off the proxy (`hermes-egress=off`).
    pub egress: Option<DockerEgressPosture>,
}

impl Default for DockerConfig {
    fn default() -> Self {
        Self {
            image: DEFAULT_IMAGE.to_owned(),
            cwd: "/root".to_owned(),
            task_id: "default".to_owned(),
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: 51200,
            persistent_filesystem: true,
            volumes: Vec::new(),
            forward_env: Vec::new(),
            env: BTreeMap::new(),
            network: true,
            host_cwd: None,
            auto_mount_cwd: false,
            run_as_host_user: false,
            extra_args: Vec::new(),
            persist_across_processes: true,
            shm_size: DEFAULT_SHM_SIZE.to_owned(),
            shared_container_key: String::new(),
            snap_compat: false,
            image_pinned: false,
            orphan_reaper: true,
            profile_name: "default".to_owned(),
            sandbox_dir: None,
            hermes_home: None,
            docker_binary: None,
            host_env: BTreeMap::new(),
            egress: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HostMount {
    host: PathBuf,
    container: PathBuf,
}

#[derive(Default)]
struct ContainerState {
    container_id: Option<String>,
}

#[derive(Debug)]
struct Capture {
    code: i32,
    stdout: String,
    stderr: String,
}

struct StartPlan {
    run_args: Vec<String>,
    labels: Vec<(String, String)>,
    env_values: BTreeMap<String, String>,
    cwd: String,
    s6_init: bool,
}

/// Resolve the docker/podman CLI: `HERMES_DOCKER_BINARY` override, `docker` on PATH, `podman` on
/// PATH, then the macOS Docker Desktop install locations.
pub fn find_docker() -> Option<PathBuf> {
    find_docker_in(
        std::env::var("HERMES_DOCKER_BINARY").ok(),
        std::env::var_os("PATH"),
        &DOCKER_SEARCH_PATHS,
    )
}

fn find_docker_in(
    override_env: Option<String>,
    path_env: Option<std::ffi::OsString>,
    search_paths: &[&str],
) -> Option<PathBuf> {
    if let Some(override_path) = override_env {
        let path = PathBuf::from(override_path);
        if is_executable(&path) {
            return Some(path);
        }
    }
    if let Some(path_env) = path_env {
        for name in ["docker", "podman"] {
            if let Some(found) = find_on_path_in(name, &path_env) {
                return Some(found);
            }
        }
    }
    search_paths
        .iter()
        .map(PathBuf::from)
        .find(|path| is_executable(path))
}

/// User-facing runtime name (`Docker` / `Podman`) for the resolved executable.
pub fn docker_runtime_name(executable: &Path) -> &'static str {
    let name = executable
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if name.contains("podman") {
        "Podman"
    } else {
        "Docker"
    }
}

/// How to bring the runtime back up for a "not reachable" message.
pub fn docker_runtime_start_hint(executable: &Path) -> &'static str {
    if docker_runtime_name(executable) == "Podman" {
        "run `podman machine start` and retry"
    } else {
        "start Docker and retry"
    }
}

fn find_on_path_in(name: &str, path_env: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path_env)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

/// Lossy coercion into a Docker label-safe value (`[A-Za-z0-9_.-]`, max 63 chars).
pub fn sanitize_label_value(value: &str) -> String {
    if value.is_empty() {
        return "unknown".to_owned();
    }
    let cleaned: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-') {
                ch
            } else {
                '_'
            }
        })
        .take(63)
        .collect();
    if cleaned.is_empty() {
        "unknown".to_owned()
    } else {
        cleaned
    }
}

/// Bind-mountable directory name for a task id: safe names stay verbatim, rewritten names carry a
/// digest so `a:b` and `a_b` never share sandbox state.
pub fn sanitize_task_id_for_path(task_id: &str) -> String {
    if task_id.is_empty() {
        return "default".to_owned();
    }
    let cleaned: String = task_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned == task_id
        && task_id.len() <= 128
        && task_id != "."
        && task_id != ".."
        && !task_id.ends_with('.')
        && !task_id.ends_with(' ')
    {
        return task_id.to_owned();
    }
    let digest = hex_prefix(&sha256_hex(task_id.as_bytes()), 12);
    let stem: String = cleaned
        .chars()
        .take(128usize.saturating_sub(13))
        .collect::<String>()
        .trim_matches(|ch| ch == '.' || ch == '_')
        .to_owned();
    let stem = if stem.is_empty() {
        "task".to_owned()
    } else {
        stem
    };
    format!("{stem}-{digest}")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hex_prefix(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(ch) if ch == '_' || ch.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

fn normalize_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(key, _)| valid_env_name(key.trim()))
        .map(|(key, value)| (key.trim().to_owned(), value.clone()))
        .collect()
}

fn normalize_forward(names: &[String]) -> Vec<String> {
    let mut normalized = Vec::new();
    for item in names {
        let key = item.trim();
        if key.is_empty() || !valid_env_name(key) {
            continue;
        }
        if !normalized.iter().any(|existing| existing == key) {
            normalized.push(key.to_owned());
        }
    }
    normalized
}

fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn is_host_cwd_path(path: &str) -> bool {
    path.starts_with("/Users/") || path.starts_with("/home/") || is_windows_drive_path(path)
}

fn host_path_key(path: &str) -> String {
    let mut text = path.replace('\\', "/");
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        text = format!("{}{}", text[..1].to_ascii_lowercase(), &text[1..]);
    }
    if text.len() > 3 {
        text = text.trim_end_matches('/').to_owned();
    }
    text
}

fn split_volume_spec(spec: &str) -> Option<(String, String)> {
    let trimmed = spec.trim();
    let (host, rest) = split_colon(trimmed)?;
    let (container, _mode) = match split_colon(rest) {
        Some((container, mode)) => (container, Some(mode)),
        None => (rest, None),
    };
    if !container.starts_with('/') {
        return None;
    }
    Some((host.to_owned(), container.to_owned()))
}

/// Split at the first colon that is not a Windows drive letter prefix.
fn split_colon(text: &str) -> Option<(&str, &str)> {
    let offset = if is_windows_drive_path(text) { 2 } else { 0 };
    text[offset..].find(':').map(|index| {
        let at = offset + index;
        (&text[..at], &text[at + 1..])
    })
}

fn host_abs(path: &str) -> PathBuf {
    let expanded = expand_tilde(path);
    if is_windows_drive_path(path) {
        return expanded;
    }
    if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&expanded))
            .unwrap_or(expanded)
    }
}

fn free_host_cwd_mount(volume_args: &[String]) -> String {
    const CANDIDATES: [&str; 3] = ["/host-cwd", "/host-cwd-2", "/host-cwd-3"];
    for candidate in CANDIDATES {
        let taken = volume_args.iter().any(|arg| {
            split_volume_spec(arg).is_some_and(|(_, container)| {
                let container = container.trim_end_matches('/');
                let container = if container.is_empty() { "/" } else { container };
                container == candidate
            })
        });
        if !taken {
            return candidate.to_owned();
        }
    }
    CANDIDATES[2].to_owned()
}

fn is_volatile_mount_spec(spec: &str) -> bool {
    if spec == "-v" || spec == "--mount" || !spec.contains(':') {
        return false;
    }
    let source = split_volume_spec(spec)
        .map(|(host, _)| host)
        .unwrap_or_else(|| spec.split(':').next().unwrap_or("").to_owned());
    if is_windows_drive_path(&source) {
        return false;
    }
    let temp_root = std::env::temp_dir();
    let source_abs = host_abs(&source);
    source_abs == temp_root || source_abs.starts_with(&temp_root)
}

/// Fingerprint immutable configuration hashed into the reuse label (`hermes-environment`).
pub fn reuse_environment_fingerprint(
    image: &str,
    mount_args: &[String],
    hermes_home: &Path,
) -> String {
    let canonical_mounts: Vec<String> = mount_args
        .iter()
        .map(|spec| {
            if is_volatile_mount_spec(spec)
                && let Some((_, container)) = split_volume_spec(spec)
            {
                return format!("<volatile-tempdir-mount>:{container}");
            }
            spec.clone()
        })
        .collect();
    let payload = json!({
        "image": image,
        "mount_args": canonical_mounts,
        "hermes_home": hermes_home.display().to_string(),
    });
    hex_prefix(&sha256_hex(payload.to_string().as_bytes()), 24)
}

fn container_identity(profile: &str, shared_key: &str) -> String {
    if shared_key.is_empty() {
        return sanitize_label_value(profile);
    }
    let digest = hex_prefix(&sha256_hex(shared_key.as_bytes()), 12);
    format!(
        "{}-{digest}",
        sanitize_label_value(shared_key)
            .chars()
            .take(50)
            .collect::<String>()
    )
}

fn workspace_digest(task_id: &str) -> Option<String> {
    let (_, suffix) = task_id.rsplit_once(":ws:")?;
    if suffix.len() == 16 && suffix.chars().all(|ch| ch.is_ascii_hexdigit()) {
        Some(suffix.to_owned())
    } else {
        None
    }
}

/// Read a command's stdout/stderr with a timeout, returning the exit code and text.
fn capture(
    program: &Path,
    args: &[String],
    timeout: Duration,
    extra_env: Option<&BTreeMap<String, String>>,
) -> io::Result<Capture> {
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(values) = extra_env {
        command.envs(values);
    }
    let mut child = command.spawn()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_reader = std::thread::spawn(move || read_pipe(stdout));
    let err_reader = std::thread::spawn(move || read_pipe(stderr));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("command timed out after {}s", timeout.as_secs()),
                ));
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(Capture {
        code: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

fn read_pipe<R: Read>(pipe: Option<R>) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_end(&mut bytes);
    }
    bytes
}

fn unavailable(reason: impl Into<String>, hint: impl Into<String>) -> ExecError {
    ExecError::Unavailable {
        reason: reason.into(),
        hint: hint.into(),
    }
}

fn ensure_available(docker: &Path) -> Result<(), ExecError> {
    let args = vec!["version".to_owned()];
    match capture(docker, &args, Duration::from_secs(5), None) {
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Err(unavailable(
            "Docker daemon is not responding. Ensure Docker is running and try again.",
            "Start Docker (e.g. `systemctl start docker` or launch Docker Desktop), then retry — or run `hermes setup terminal` to switch to Local.",
        )),
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.kind() == io::ErrorKind::PermissionDenied =>
        {
            Err(unavailable(
                "Docker executable could not be executed. Check your Docker installation.",
                "Repair the Docker installation and retry.",
            ))
        }
        Err(error) => Err(unavailable(
            format!("Docker could not be checked: {error}"),
            "Verify the Docker installation and retry.",
        )),
        Ok(output) if output.code != 0 => Err(unavailable(
            format!(
                "Docker command is available but 'docker version' failed (exit code {}, stderr={}). Check your Docker installation.",
                output.code,
                output.stderr.trim()
            ),
            format!(
                "Start Docker, or add your user to the docker group, then retry — or run `hermes setup terminal` to switch to Local. Hint: {}",
                docker_runtime_start_hint(docker)
            ),
        )),
        Ok(_) => Ok(()),
    }
}

fn extra_args_set_shm_size(extra_args: &[String]) -> bool {
    extra_args
        .iter()
        .any(|arg| arg == "--shm-size" || arg.starts_with("--shm-size="))
}

fn extra_args_network_mode(extra_args: &[String]) -> Option<String> {
    let mut index = 0;
    while index < extra_args.len() {
        let arg = &extra_args[index];
        for flag in ["--network", "--net"] {
            if arg == flag {
                return Some(extra_args.get(index + 1).cloned().unwrap_or_default());
            }
            if let Some(value) = arg.strip_prefix(&format!("{flag}=")) {
                return Some(value.to_owned());
            }
        }
        index += 1;
    }
    None
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn image_uses_s6_init(docker: &Path, image: &str) -> bool {
    let args = vec![
        "image".to_owned(),
        "inspect".to_owned(),
        image.to_owned(),
        "--format".to_owned(),
        "{{json .Config.Entrypoint}}".to_owned(),
    ];
    let output = match capture(docker, &args, Duration::from_secs(15), None) {
        Ok(output) if output.code == 0 => output,
        _ => return false,
    };
    let raw = output.stdout.trim();
    if raw.is_empty() || raw == "null" {
        return false;
    }
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(parsed) => parsed,
        Err(_) => return false,
    };
    let entries: Vec<String> = match parsed {
        Value::String(text) => vec![text],
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => return false,
    };
    entries
        .first()
        .map(|entry| {
            let entry = entry.trim();
            entry == "/init" || entry == "/package/admin/s6-overlay/command/init"
        })
        .unwrap_or(false)
}

fn host_user_spec() -> Option<String> {
    #[cfg(unix)]
    {
        let uid = rustix::process::getuid().as_raw();
        let gid = rustix::process::getgid().as_raw();
        Some(format!("{uid}:{gid}"))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// A Docker execution backend sharing one long-lived container across commands.
pub struct DockerBackend {
    config: DockerConfig,
    state: Mutex<ContainerState>,
    docker: Mutex<Option<PathBuf>>,
    cgroup_limits_ok: Mutex<Option<bool>>,
    storage_opt_ok: Mutex<Option<bool>>,
    background_pids: Mutex<HashSet<u32>>,
}

impl DockerBackend {
    pub fn new(config: DockerConfig) -> Self {
        Self {
            config,
            state: Mutex::new(ContainerState::default()),
            docker: Mutex::new(None),
            cgroup_limits_ok: Mutex::new(None),
            storage_opt_ok: Mutex::new(None),
            background_pids: Mutex::new(HashSet::new()),
        }
    }

    pub fn config(&self) -> &DockerConfig {
        &self.config
    }

    /// Current container id, if a container has been created.
    pub fn container_id(&self) -> Option<String> {
        lock(&self.state).container_id.clone()
    }

    /// Verify the Docker CLI and daemon are usable, surfacing the actionable reason used by
    /// upstream's requirement check (`Docker is installed but the Docker daemon is not running`).
    pub fn check_requirements(&self) -> Result<(), ExecError> {
        let docker = match self.resolve_docker() {
            Ok(docker) => docker,
            Err(ExecError::Unavailable { hint, .. }) if self.config.docker_binary.is_none() => {
                return Err(unavailable(
                    "Docker is not installed — no docker executable in PATH or the usual install locations",
                    hint,
                ));
            }
            Err(error) => return Err(error),
        };
        let args = vec!["version".to_owned()];
        match capture(&docker, &args, Duration::from_secs(5), None) {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => Err(unavailable(
                "Docker is installed but the Docker daemon is not responding",
                "Start Docker and retry — or run `hermes setup terminal` to switch to Local.",
            )),
            Err(_) => Err(unavailable(
                "Docker executable could not be executed. Check your Docker installation.",
                "Repair the Docker installation and retry.",
            )),
            Ok(output) if output.code != 0 => Err(unavailable(
                format!(
                    "Docker is installed but the Docker daemon is not running (`{} version` exited with code {})",
                    docker.display(),
                    output.code
                ),
                format!(
                    "{} — or run `hermes setup terminal` to switch to Local.",
                    docker_runtime_start_hint(&docker)
                ),
            )),
            Ok(_) => Ok(()),
        }
    }

    /// Validate configuration invariants that would otherwise fail `docker run`.
    pub fn validate(&self) -> Result<(), ExecError> {
        if !self.config.network
            && let Some(mode) = extra_args_network_mode(&self.config.extra_args)
            && mode != "none"
        {
            return Err(ExecError::Invalid(format!(
                "terminal.docker_network is false (air-gapped) but terminal.docker_extra_args requests --network={mode:?}. Remove the --network entry from docker_extra_args, or set docker_network: true to opt into that network."
            )));
        }
        Ok(())
    }

    fn resolve_docker(&self) -> Result<PathBuf, ExecError> {
        if let Some(cached) = lock(&self.docker).clone() {
            return Ok(cached);
        }
        if let Some(explicit) = &self.config.docker_binary {
            if !is_executable(explicit) {
                return Err(unavailable(
                    "Docker executable could not be executed. Check your Docker installation.",
                    "Repair the Docker installation and retry.",
                ));
            }
            *lock(&self.docker) = Some(explicit.clone());
            return Ok(explicit.clone());
        }
        let Some(docker) = find_docker() else {
            return Err(unavailable(
                "Docker executable not found in PATH or known install locations. Install Docker and ensure the 'docker' command is available.",
                "Install Docker (or fix PATH) and retry, or run `hermes setup terminal` to switch to Local.",
            ));
        };
        *lock(&self.docker) = Some(docker.clone());
        Ok(docker)
    }

    fn hermes_home(&self) -> PathBuf {
        if let Some(home) = &self.config.hermes_home {
            return home.clone();
        }
        if let Ok(home) = std::env::var("HERMES_HOME")
            && !home.trim().is_empty()
        {
            return PathBuf::from(home);
        }
        home_dir().join(".hermes")
    }

    fn sandbox_dir(&self) -> PathBuf {
        if let Some(dir) = &self.config.sandbox_dir {
            return dir.clone();
        }
        if let Ok(dir) = std::env::var("TERMINAL_SANDBOX_DIR")
            && !dir.trim().is_empty()
        {
            return PathBuf::from(dir);
        }
        self.hermes_home().join("sandboxes")
    }

    fn egress_posture(&self) -> Option<&DockerEgressPosture> {
        self.config
            .egress
            .as_ref()
            .filter(|posture| posture.is_active())
    }

    fn egress_label(&self) -> String {
        self.egress_posture()
            .map_or_else(|| EGRESS_OFF.to_owned(), DockerEgressPosture::fingerprint)
    }

    fn egress_collision_warnings(&self) -> Result<Vec<String>, ExecError> {
        let Some(posture) = self.egress_posture() else {
            return Ok(Vec::new());
        };
        let critical = posture.critical_names();
        let mut warnings = Vec::new();
        for checked in [
            check_forward_env_collisions(&self.config.forward_env, &critical, posture.enforce),
            check_docker_env_collisions(
                &self.config.env,
                &posture.env_overrides,
                &posture.provider_keys,
                posture.enforce,
            ),
            check_extra_args_collisions(&self.config.extra_args, &critical, posture.enforce),
        ] {
            match checked {
                Ok(Some(warning)) => warnings.push(warning),
                Ok(None) => {}
                Err(error) => return Err(ExecError::Invalid(error)),
            }
        }
        Ok(warnings)
    }

    fn resolved_env(&self, spec_env: &[(String, String)]) -> BTreeMap<String, String> {
        self.resolved_env_removing(spec_env, &[])
    }

    fn resolved_env_removing(
        &self,
        spec_env: &[(String, String)],
        remove: &[String],
    ) -> BTreeMap<String, String> {
        let mut env = normalize_env(&self.config.env);
        for name in remove {
            env.remove(name);
        }
        for name in normalize_forward(&self.config.forward_env) {
            let value = self
                .config
                .host_env
                .get(&name)
                .cloned()
                .or_else(|| std::env::var(&name).ok());
            if let Some(value) = value
                && !value.is_empty()
            {
                env.insert(name, value);
            }
        }
        if let Some(posture) = self.egress_posture() {
            let (merged, warnings) =
                merge_egress_env(&env, &posture.env_overrides, posture.enforce);
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            env = merged;
        }
        for (key, value) in spec_env {
            let key = key.trim();
            if valid_env_name(key) {
                env.insert(key.to_owned(), value.clone());
            }
        }
        env
    }

    fn resolve_mount(&self, volume_args: &[String]) -> (Option<HostMount>, Option<String>, bool) {
        let host_cwd_raw = self
            .config
            .host_cwd
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let host_cwd_abs = if host_cwd_raw.is_empty() {
            PathBuf::new()
        } else {
            host_abs(&host_cwd_raw)
        };
        let windows_cwd = is_windows_drive_path(&host_cwd_raw);
        let host_dir_exists = !host_cwd_raw.is_empty() && host_cwd_abs.is_dir();
        let should_bind = host_dir_exists && (self.config.auto_mount_cwd || windows_cwd);
        let workspace_explicitly_mounted = volume_args
            .iter()
            .any(|arg| split_volume_spec(arg).is_some_and(|(_, c)| c == "/workspace"));
        let mut mount = None;
        let mut bind_target = None;
        if should_bind {
            let want = host_path_key(&host_cwd_abs.to_string_lossy());
            let existing = volume_args.iter().find_map(|arg| {
                split_volume_spec(arg).and_then(|(host, container)| {
                    (host_path_key(&host) == want).then_some(container)
                })
            });
            if let Some(container) = existing {
                mount = Some(HostMount {
                    host: host_cwd_abs.clone(),
                    container: PathBuf::from(container),
                });
            } else {
                let target = if !workspace_explicitly_mounted {
                    "/workspace".to_owned()
                } else {
                    free_host_cwd_mount(volume_args)
                };
                mount = Some(HostMount {
                    host: host_cwd_abs.clone(),
                    container: PathBuf::from(&target),
                });
                bind_target = Some(target);
            }
        }
        let bind_at_workspace = bind_target.as_deref() == Some("/workspace");
        let mount_workspace = !bind_at_workspace && !workspace_explicitly_mounted;
        (mount, bind_target, mount_workspace)
    }

    fn container_cwd(&self, mount: Option<&HostMount>) -> String {
        let raw = self.config.cwd.trim();
        if raw == "~" {
            return "/root".to_owned();
        }
        let host_raw = self
            .config
            .host_cwd
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
        if let Some(mount) = mount {
            if raw.is_empty()
                || matches!(raw, "." | "auto" | "cwd")
                || !raw.starts_with('/')
                || is_host_cwd_path(raw)
                || Some(raw) == host_raw.as_deref()
                || selected_host_equals(raw, &mount.host)
            {
                return mount.container.display().to_string();
            }
            if raw == "/workspace" && mount.container != Path::new("/workspace") {
                return mount.container.display().to_string();
            }
        }
        if raw.is_empty()
            || matches!(raw, "." | "auto" | "cwd")
            || !raw.starts_with('/')
            || is_host_cwd_path(raw)
        {
            return "/root".to_owned();
        }
        raw.to_owned()
    }

    fn cgroup_limits_available(&self, docker: &Path) -> bool {
        if let Some(cached) = *lock(&self.cgroup_limits_ok) {
            return cached;
        }
        if self.config.image.is_empty() {
            return false;
        }
        let args = vec![
            "run".to_owned(),
            "--rm".to_owned(),
            "--cpus".to_owned(),
            "0.5".to_owned(),
            "--memory".to_owned(),
            "64m".to_owned(),
            "--pids-limit".to_owned(),
            "32".to_owned(),
            self.config.image.clone(),
            "sleep".to_owned(),
            "0".to_owned(),
        ];
        match capture(docker, &args, Duration::from_secs(60), None) {
            Ok(output) if output.code == 0 => {
                *lock(&self.cgroup_limits_ok) = Some(true);
                true
            }
            Ok(output) if output.stderr.to_ascii_lowercase().contains("cgroup") => {
                *lock(&self.cgroup_limits_ok) = Some(false);
                false
            }
            _ => false,
        }
    }

    fn storage_opt_supported(&self, docker: &Path) -> bool {
        if let Some(cached) = *lock(&self.storage_opt_ok) {
            return cached;
        }
        let info_args = vec![
            "info".to_owned(),
            "--format".to_owned(),
            "{{.Driver}}".to_owned(),
        ];
        let info = match capture(docker, &info_args, Duration::from_secs(10), None) {
            Ok(output) if output.code == 0 => output,
            _ => return false,
        };
        if !info.stdout.trim().eq_ignore_ascii_case("overlay2") {
            *lock(&self.storage_opt_ok) = Some(false);
            return false;
        }
        let probe_args = vec![
            "create".to_owned(),
            "--storage-opt".to_owned(),
            "size=1m".to_owned(),
            "hello-world".to_owned(),
        ];
        match capture(docker, &probe_args, Duration::from_secs(15), None) {
            Ok(output) if output.code == 0 => {
                *lock(&self.storage_opt_ok) = Some(true);
                let cid = output.stdout.trim();
                if !cid.is_empty() {
                    let _ = capture(
                        docker,
                        &["rm".to_owned(), cid.to_owned()],
                        Duration::from_secs(5),
                        None,
                    );
                }
                true
            }
            Ok(output) if output.stderr.to_ascii_lowercase().contains("storage") => {
                *lock(&self.storage_opt_ok) = Some(false);
                false
            }
            _ => false,
        }
    }

    fn build_start_plan(&self, docker: &Path) -> Result<StartPlan, ExecError> {
        self.validate()?;
        for warning in self.egress_collision_warnings()? {
            eprintln!("warning: {warning}");
        }
        let mut volume_args: Vec<String> = Vec::new();
        for volume in &self.config.volumes {
            let volume = volume.trim();
            if volume.is_empty() || !volume.contains(':') {
                continue;
            }
            volume_args.push("-v".to_owned());
            volume_args.push(volume.to_owned());
        }
        if let Some(posture) = self.egress_posture() {
            volume_args.extend(posture.volume_args.iter().cloned());
        }
        let volumes_snapshot = volume_args.clone();
        let (mount, bind_target, mount_workspace) = self.resolve_mount(&volumes_snapshot);
        let mut writable_args: Vec<String> = Vec::new();
        if self.config.persistent_filesystem {
            let sandbox = self
                .sandbox_dir()
                .join("docker")
                .join(sanitize_task_id_for_path(&self.config.task_id));
            let home = sandbox.join("home");
            let workspace = sandbox.join("workspace");
            let create_home = std::fs::create_dir_all(&home);
            if let Err(error) = create_home {
                return Err(ExecError::Invalid(format!(
                    "could not create Docker sandbox directory {}: {error}",
                    home.display()
                )));
            }
            writable_args.extend(["-v".to_owned(), format!("{}:/root", home.display())]);
            if mount_workspace {
                if let Err(error) = std::fs::create_dir_all(&workspace) {
                    return Err(ExecError::Invalid(format!(
                        "could not create Docker sandbox directory {}: {error}",
                        workspace.display()
                    )));
                }
                writable_args.extend([
                    "-v".to_owned(),
                    format!("{}:/workspace", workspace.display()),
                ]);
            }
        } else {
            if mount_workspace {
                writable_args.extend([
                    "--tmpfs".to_owned(),
                    "/workspace:rw,exec,size=10g".to_owned(),
                ]);
            }
            writable_args.extend([
                "--tmpfs".to_owned(),
                "/home:rw,exec,size=1g".to_owned(),
                "--tmpfs".to_owned(),
                "/root:rw,exec,size=1g".to_owned(),
            ]);
        }
        if let (Some(mount), Some(target)) = (&mount, bind_target) {
            let mut bound = vec![
                "-v".to_owned(),
                format!("{}:{target}", mount.host.display()),
            ];
            bound.extend(volume_args);
            volume_args = bound;
        }

        let image_uses_s6 = image_uses_s6_init(docker, &self.config.image);
        let run_exec = image_uses_s6;
        let mut security_args = vec![
            "--cap-drop".to_owned(),
            "ALL".to_owned(),
            "--cap-add".to_owned(),
            "DAC_OVERRIDE".to_owned(),
            "--cap-add".to_owned(),
            "CHOWN".to_owned(),
            "--cap-add".to_owned(),
            "FOWNER".to_owned(),
            "--tmpfs".to_owned(),
            "/tmp:rw,nosuid,size=512m".to_owned(),
            "--tmpfs".to_owned(),
            "/var/tmp:rw,noexec,nosuid,size=256m".to_owned(),
        ];
        if !self.config.snap_compat {
            security_args.extend(["--security-opt".to_owned(), "no-new-privileges".to_owned()]);
        }
        security_args.extend([
            "--tmpfs".to_owned(),
            if run_exec {
                "/run:rw,exec,nosuid,size=64m".to_owned()
            } else {
                "/run:rw,noexec,nosuid,size=64m".to_owned()
            },
        ]);
        let user_args = if self.config.run_as_host_user {
            match host_user_spec() {
                Some(spec) => vec!["--user".to_owned(), spec],
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };
        if user_args.is_empty() {
            security_args.extend([
                "--cap-add".to_owned(),
                "SETUID".to_owned(),
                "--cap-add".to_owned(),
                "SETGID".to_owned(),
            ]);
        }

        let mut resource_args = Vec::new();
        if self.cgroup_limits_available(docker) {
            if self.config.cpu > 0.0 {
                resource_args.push("--cpus".to_owned());
                resource_args.push(format_float(self.config.cpu));
            }
            if self.config.memory_mb > 0 {
                resource_args.push("--memory".to_owned());
                resource_args.push(format!("{}m", self.config.memory_mb));
            }
            resource_args.push("--pids-limit".to_owned());
            resource_args.push(DEFAULT_PIDS_LIMIT.to_owned());
        }
        let shm = self.config.shm_size.trim();
        if !shm.is_empty() && shm != "0" && !extra_args_set_shm_size(&self.config.extra_args) {
            resource_args.push("--shm-size".to_owned());
            resource_args.push(shm.to_owned());
        }
        if self.config.disk_mb > 0
            && !cfg!(target_os = "macos")
            && self.storage_opt_supported(docker)
        {
            resource_args.push("--storage-opt".to_owned());
            resource_args.push(format!("size={}m", self.config.disk_mb));
        }
        if !self.config.network {
            match extra_args_network_mode(&self.config.extra_args) {
                None => resource_args.push("--network=none".to_owned()),
                Some(mode) if mode == "none" => {}
                Some(mode) => {
                    return Err(ExecError::Invalid(format!(
                        "terminal.docker_network is false (air-gapped) but terminal.docker_extra_args requests --network={mode:?}. Remove the --network entry from docker_extra_args, or set docker_network: true to opt into that network."
                    )));
                }
            }
        }

        let env_values = self.resolved_env(&[]);
        let env_args: Vec<String> = env_values
            .keys()
            .flat_map(|key| ["-e".to_owned(), key.clone()])
            .collect();

        let label_values = self.container_labels(&writable_args, &volume_args);
        let mut labels: Vec<(String, String)> = label_values.into_iter().collect();
        labels.sort_by(|a, b| a.0.cmp(&b.0));

        let cwd = self.container_cwd(mount.as_ref());
        let mut run_args = Vec::new();
        run_args.extend(security_args);
        run_args.extend(user_args);
        run_args.extend(writable_args);
        run_args.extend(resource_args);
        run_args.extend(volume_args);
        if let Some(posture) = self.egress_posture() {
            run_args.extend(posture.host_args.iter().cloned());
        }
        run_args.extend(env_args);
        for arg in &self.config.extra_args {
            run_args.push(arg.clone());
        }
        Ok(StartPlan {
            run_args,
            labels,
            env_values,
            cwd,
            s6_init: image_uses_s6,
        })
    }

    fn container_labels(
        &self,
        writable_args: &[String],
        volume_args: &[String],
    ) -> BTreeMap<String, String> {
        let profile = container_identity(
            &self.config.profile_name,
            self.config.shared_container_key.trim(),
        );
        let mut labels = BTreeMap::new();
        labels.insert("hermes-agent".to_owned(), "1".to_owned());
        labels.insert(
            "hermes-task-id".to_owned(),
            sanitize_label_value(&self.config.task_id),
        );
        labels.insert("hermes-profile".to_owned(), profile);
        labels.insert(EGRESS_LABEL_KEY.to_owned(), self.egress_label());
        if let Some(digest) = workspace_digest(&self.config.task_id) {
            labels.insert(WORKSPACE_LABEL_KEY.to_owned(), digest);
        }
        if self.config.shared_container_key.trim().is_empty() {
            let mut mount_args: Vec<String> = Vec::new();
            mount_args.extend(writable_args.iter().cloned());
            mount_args.extend(volume_args.iter().cloned());
            let fingerprint =
                reuse_environment_fingerprint(&self.config.image, &mount_args, &self.hermes_home());
            labels.insert(ENVIRONMENT_LABEL_KEY.to_owned(), fingerprint);
        }
        labels
    }

    fn find_reusable_container(
        &self,
        docker: &Path,
        plan: &StartPlan,
    ) -> Result<Option<(String, String)>, ExecError> {
        let mut args = vec![
            "ps".to_owned(),
            "-a".to_owned(),
            "--filter".to_owned(),
            "label=hermes-agent=1".to_owned(),
            "--filter".to_owned(),
            format!(
                "label=hermes-task-id={}",
                sanitize_label_value(&self.config.task_id)
            ),
            "--filter".to_owned(),
            format!(
                "label=hermes-profile={}",
                container_identity(
                    &self.config.profile_name,
                    self.config.shared_container_key.trim()
                )
            ),
            "--filter".to_owned(),
            format!(
                "label={EGRESS_LABEL_KEY}={}",
                plan.labels
                    .iter()
                    .find(|(key, _)| key == EGRESS_LABEL_KEY)
                    .map_or_else(|| self.egress_label(), |(_, value)| value.clone())
            ),
        ];
        if let Some(fingerprint) = plan
            .labels
            .iter()
            .find(|(key, _)| key == ENVIRONMENT_LABEL_KEY)
            .map(|(_, value)| value)
        {
            args.push("--filter".to_owned());
            args.push(format!("label={ENVIRONMENT_LABEL_KEY}={fingerprint}"));
        }
        args.push("--format".to_owned());
        args.push("{{.ID}}\t{{.State}}".to_owned());
        let output = match capture(docker, &args, Duration::from_secs(10), None) {
            Ok(output) if output.code == 0 => output,
            _ => return Ok(None),
        };
        let mut running = None;
        let mut first = None;
        for line in output.stdout.lines().filter(|line| !line.trim().is_empty()) {
            let Some((cid, state)) = line.split_once('\t') else {
                continue;
            };
            let entry = (cid.trim().to_owned(), state.trim().to_ascii_lowercase());
            if first.is_none() {
                first = Some(entry.clone());
            }
            if entry.1 == "running" && running.is_none() {
                running = Some(entry);
            }
        }
        Ok(running.or(first))
    }

    fn container_image(&self, docker: &Path, cid: &str) -> Option<String> {
        let args = vec![
            "inspect".to_owned(),
            "--format".to_owned(),
            "{{.Config.Image}}".to_owned(),
            cid.to_owned(),
        ];
        match capture(docker, &args, Duration::from_secs(10), None) {
            Ok(output) if output.code == 0 => {
                let image = output.stdout.trim();
                (!image.is_empty()).then(|| image.to_owned())
            }
            _ => None,
        }
    }

    fn container_network_mode(&self, docker: &Path, cid: &str) -> Option<String> {
        let args = vec![
            "inspect".to_owned(),
            "--format".to_owned(),
            "{{.HostConfig.NetworkMode}}".to_owned(),
            cid.to_owned(),
        ];
        match capture(docker, &args, Duration::from_secs(10), None) {
            Ok(output) if output.code == 0 => {
                let mode = output.stdout.trim();
                (!mode.is_empty()).then(|| mode.to_owned())
            }
            _ => None,
        }
    }

    fn image_available_locally(&self, docker: &Path) -> bool {
        let inspect_args = vec![
            "image".to_owned(),
            "inspect".to_owned(),
            self.config.image.clone(),
            "--format".to_owned(),
            "{{.Id}}".to_owned(),
        ];
        if let Ok(output) = capture(docker, &inspect_args, Duration::from_secs(30), None)
            && output.code == 0
        {
            return true;
        }
        let pull_args = vec!["pull".to_owned(), self.config.image.clone()];
        capture(docker, &pull_args, Duration::from_secs(900), None)
            .map(|output| output.code == 0)
            .unwrap_or(false)
    }

    fn attach_existing(
        &self,
        docker: &Path,
        candidate: (String, String),
    ) -> Result<Option<String>, ExecError> {
        let (cid, state) = candidate;
        if let Some(actual_image) = self.container_image(docker, &cid)
            && actual_image != self.config.image
            && self.config.image_pinned
        {
            if !self.image_available_locally(docker) {
                return Ok(Some(cid));
            }
            let _ = capture(
                docker,
                &["rm".to_owned(), "-f".to_owned(), cid.clone()],
                Duration::from_secs(30),
                None,
            );
            return Ok(None);
        }
        if !self.config.network {
            let actual_mode = self.container_network_mode(docker, &cid);
            if actual_mode.as_deref() != Some("none") {
                let _ = capture(
                    docker,
                    &["rm".to_owned(), "-f".to_owned(), cid.clone()],
                    Duration::from_secs(30),
                    None,
                );
                return Ok(None);
            }
        }
        if state != "running" {
            let start_args = vec!["start".to_owned(), cid.clone()];
            match capture(docker, &start_args, Duration::from_secs(30), None) {
                Ok(output) if output.code == 0 => {}
                _ => return Ok(None),
            }
        }
        Ok(Some(cid))
    }

    fn ensure_container(&self) -> Result<(PathBuf, String), ExecError> {
        let mut state = lock(&self.state);
        if let Some(cid) = &state.container_id {
            let docker = self.resolve_docker()?;
            return Ok((docker, cid.clone()));
        }
        let docker = self.resolve_docker()?;
        ensure_available(&docker)?;
        let plan = self.build_start_plan(&docker)?;
        if self.config.persist_across_processes
            && let Some(candidate) = self.find_reusable_container(&docker, &plan)?
            && let Some(cid) = self.attach_existing(&docker, candidate)?
        {
            state.container_id = Some(cid.clone());
            return Ok((docker, cid));
        }

        let name = format!("hermes-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let mut args = vec!["run".to_owned(), "-d".to_owned()];
        if !plan.s6_init && !self.config.snap_compat {
            args.push("--init".to_owned());
        }
        args.extend(["--name".to_owned(), name.clone()]);
        for (key, value) in &plan.labels {
            args.extend(["--label".to_owned(), format!("{key}={value}")]);
        }
        args.extend(["-w".to_owned(), plan.cwd.clone()]);
        args.extend(plan.run_args.iter().cloned());
        args.push(self.config.image.clone());
        args.extend(["sleep".to_owned(), "infinity".to_owned()]);
        let output = capture(
            &docker,
            &args,
            Duration::from_secs(120),
            (!plan.env_values.is_empty()).then_some(&plan.env_values),
        );
        let container_id = match output {
            Ok(output) if output.code == 0 => output.stdout.trim().to_owned(),
            other => {
                let _ = capture(
                    &docker,
                    &["rm".to_owned(), "-f".to_owned(), name.clone()],
                    Duration::from_secs(10),
                    None,
                );
                return Err(ExecError::Invalid(match other {
                    Ok(output) => format!(
                        "docker run failed for {name} (exit code {}): {}",
                        output.code,
                        output.stderr.trim()
                    ),
                    Err(error) => format!("docker run failed for {name}: {error}"),
                }));
            }
        };
        if container_id.is_empty() {
            let _ = capture(
                &docker,
                &["rm".to_owned(), "-f".to_owned(), name.clone()],
                Duration::from_secs(10),
                None,
            );
            return Err(ExecError::Invalid(format!(
                "docker run for {name} returned no container id"
            )));
        }
        state.container_id = Some(container_id.clone());
        Ok((docker, container_id))
    }

    fn container_workdir(&self, requested: &Path) -> String {
        let mount = self.default_mount();
        let host_raw = self
            .config
            .host_cwd
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
        let text = requested.to_string_lossy();
        if let Some(mount) = &mount {
            if let Some(mapped) = translate_mounted_host_path(&text, &mount.host, &mount.container)
            {
                return mapped;
            }
            if text.is_empty() || matches!(text.as_ref(), "." | "auto" | "cwd") {
                return mount.container.display().to_string();
            }
            if Some(text.as_ref()) == host_raw.as_deref() {
                return mount.container.display().to_string();
            }
        }
        if text.is_empty()
            || matches!(text.as_ref(), "." | "auto" | "cwd")
            || !requested.is_absolute()
        {
            return self.container_cwd(mount.as_ref());
        }
        if let Some(host_raw) = &host_raw
            && host_path_key(&text) == host_path_key(host_raw)
        {
            return self.container_cwd(mount.as_ref());
        }
        if is_host_cwd_path(&text) || is_windows_drive_path(&text) {
            return self.container_cwd(mount.as_ref());
        }
        text.into_owned()
    }

    fn default_mount(&self) -> Option<HostMount> {
        let mut volume_args = Vec::new();
        for volume in &self.config.volumes {
            volume_args.push(volume.clone());
        }
        self.resolve_mount(&volume_args).0
    }

    fn exec_argv(
        &self,
        docker: &Path,
        cid: &str,
        workdir: &str,
        command: &str,
        env_names: &[String],
        interactive: bool,
    ) -> Vec<String> {
        let mut args = vec![docker.to_string_lossy().into_owned(), "exec".to_owned()];
        if interactive {
            args.push("-i".to_owned());
        }
        args.extend(["-w".to_owned(), "/".to_owned()]);
        for key in env_names {
            args.extend(["-e".to_owned(), key.clone()]);
        }
        let script = format!(
            "cd -- {} 2>/dev/null || exit 126\n{command}",
            shell_quote(workdir)
        );
        args.extend([cid.to_owned(), "bash".to_owned(), "-c".to_owned(), script]);
        args
    }

    fn reset_container(&self) -> Option<String> {
        lock(&self.state).container_id.take()
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_docker_exec(
        &self,
        docker: &Path,
        cid: &str,
        workdir: &str,
        command: &str,
        env_values: &BTreeMap<String, String>,
        timeout: u64,
        spill_path: Option<PathBuf>,
        stdin_data: Option<String>,
    ) -> io::Result<RawOutcome> {
        let env_names: Vec<String> = env_values.keys().cloned().collect();
        let argv = self.exec_argv(
            docker,
            cid,
            workdir,
            command,
            &env_names,
            stdin_data.is_some(),
        );
        run_exec_process(&argv, env_values, timeout, spill_path, stdin_data).await
    }

    fn is_container_gone(output: &str) -> bool {
        let folded = output.to_ascii_lowercase();
        folded.contains("no such container") || folded.contains("is not running")
    }
}

fn format_float(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

fn selected_host_equals(raw: &str, host: &Path) -> bool {
    host_path_key(raw) == host_path_key(&host.to_string_lossy())
}

/// Translate a host path that is *host_root* or a child of it to *container_root*.
pub fn translate_mounted_host_path(
    path: &str,
    host_root: &Path,
    container_root: &Path,
) -> Option<String> {
    let key = host_path_key(path);
    let root = host_path_key(&host_root.to_string_lossy());
    if key.is_empty() || root.is_empty() {
        return None;
    }
    let mount = container_root.to_string_lossy();
    let mount = mount.trim_end_matches('/');
    let mount = if mount.is_empty() { "/" } else { mount };
    if key == root {
        return Some(mount.to_owned());
    }
    let prefix = if root.ends_with('/') {
        root.clone()
    } else {
        format!("{root}/")
    };
    if !key.starts_with(&prefix) {
        return None;
    }
    Some(format!("{mount}/{}", &key[prefix.len()..]))
}

fn exit_code(status: std::process::ExitStatus) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .map(i64::from)
            .or_else(|| status.signal().map(|signal| -i64::from(signal)))
            .unwrap_or(-1)
    }
    #[cfg(not(unix))]
    {
        status.code().map(i64::from).unwrap_or(-1)
    }
}

#[cfg(unix)]
fn signal_group(pid: u32, signal: Signal) {
    if let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let signal = match signal {
            Signal::Term => rustix::process::Signal::TERM,
            Signal::Kill => rustix::process::Signal::KILL,
        };
        let _ = rustix::process::kill_process_group(pid, signal);
    }
}

#[cfg(not(unix))]
fn signal_group(_pid: u32, _signal: Signal) {}

struct GroupKill(Option<u32>);

impl GroupKill {
    fn kill(&self) {
        if let Some(pid) = self.0 {
            signal_group(pid, Signal::Kill);
        }
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        self.kill();
    }
}

fn command_for(
    argv: &[String],
    env: &BTreeMap<String, String>,
    stdin_piped: bool,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(if stdin_piped {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    if !env.is_empty() {
        command.envs(env);
    }
    command
}

async fn run_exec_process(
    argv: &[String],
    env: &BTreeMap<String, String>,
    timeout: u64,
    spill_path: Option<PathBuf>,
    stdin_data: Option<String>,
) -> io::Result<RawOutcome> {
    let mut child = command_for(argv, env, stdin_data.is_some()).spawn()?;
    let writer = match (stdin_data, child.stdin.take()) {
        (Some(data), Some(mut stdin)) => Some(tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(data.as_bytes()).await;
            let _ = stdin.shutdown().await;
        })),
        _ => None,
    };
    let group = GroupKill(child.id());
    let collector = Arc::new(Mutex::new(Collector::with_spill(spill_path)));
    let mut readers = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        readers.push(tokio::spawn(read_stream(stdout, Arc::clone(&collector))));
    }
    if let Some(stderr) = child.stderr.take() {
        readers.push(tokio::spawn(read_stream(stderr, Arc::clone(&collector))));
    }
    let waited = tokio::time::timeout(Duration::from_secs(timeout), child.wait()).await;
    let (exit, suffix) = match waited {
        Ok(status) => (exit_code(status?), String::new()),
        Err(_) => {
            group.kill();
            let _ = child.wait().await;
            (124, format!("\n[Command timed out after {timeout}s]"))
        }
    };
    let drained = tokio::time::timeout(Duration::from_millis(500), async {
        for reader in &mut readers {
            let _ = reader.await;
        }
    })
    .await;
    if drained.is_err() {
        group.kill();
        tokio::time::sleep(Duration::from_millis(50)).await;
        for reader in &readers {
            reader.abort();
        }
    }
    if let Some(writer) = writer {
        let _ = writer.await;
    }
    let mut collector = collector
        .lock()
        .map_err(|_| io::Error::other("output collector poisoned"))?;
    let (output, dropped_chars) = collector.render(&suffix);
    let output_total_chars = collector.total_chars();
    let full_output_path = collector.take_spill();
    drop(collector);
    let mut group = group;
    if drained.is_ok() {
        group.0 = None;
    }
    Ok(RawOutcome {
        output,
        exit_code: exit,
        dropped_chars,
        full_output_path,
        output_total_chars,
    })
}

async fn read_stream<R: tokio::io::AsyncRead + Unpin>(
    mut stream: R,
    collector: Arc<Mutex<Collector>>,
) {
    use tokio::io::AsyncReadExt;
    let mut buffer = vec![0u8; 8192];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                if let Ok(mut collector) = collector.lock() {
                    collector.push(&buffer[..count]);
                }
            }
        }
    }
}

fn io_error(error: ExecError) -> io::Error {
    match error {
        ExecError::Unavailable { reason, hint } => {
            io::Error::other(ExecError::Unavailable { reason, hint })
        }
        other => io::Error::other(other),
    }
}

#[async_trait]
impl ExecBackend for DockerBackend {
    fn name(&self) -> &'static str {
        "docker"
    }

    async fn run(&self, spec: &CommandSpec) -> io::Result<RawOutcome> {
        let (docker, cid) = self.ensure_container().map_err(io_error)?;
        let workdir = self.container_workdir(&spec.cwd);
        let env_values = self.resolved_env_removing(&spec.env, &spec.env_remove);
        let outcome = self
            .execute_docker_exec(
                &docker,
                &cid,
                &workdir,
                &spec.command,
                &env_values,
                spec.timeout,
                spec.spill_path.clone(),
                spec.stdin_data.clone(),
            )
            .await?;
        if outcome.exit_code != 0
            && self.config.persist_across_processes
            && Self::is_container_gone(&outcome.output)
        {
            self.reset_container();
            let (docker, cid) = self.ensure_container().map_err(io_error)?;
            return self
                .execute_docker_exec(
                    &docker,
                    &cid,
                    &workdir,
                    &spec.command,
                    &env_values,
                    spec.timeout,
                    spec.spill_path.clone(),
                    spec.stdin_data.clone(),
                )
                .await;
        }
        Ok(outcome)
    }

    fn spawn(&self, spec: &CommandSpec) -> io::Result<Spawned> {
        let (docker, cid) = self.ensure_container().map_err(io_error)?;
        let workdir = self.container_workdir(&spec.cwd);
        let env_values = self.resolved_env_removing(&spec.env, &spec.env_remove);
        let env_names: Vec<String> = env_values.keys().cloned().collect();
        let argv = self.exec_argv(&docker, &cid, &workdir, &spec.command, &env_names, false);
        let mut child = command_for(&argv, &env_values, false).spawn()?;
        let pid = child.id().unwrap_or(0);
        if pid != 0 {
            lock(&self.background_pids).insert(pid);
        }
        let stdout = child
            .stdout
            .take()
            .map(|stream| Box::new(stream) as Box<dyn tokio::io::AsyncRead + Send + Unpin>);
        let stderr = child
            .stderr
            .take()
            .map(|stream| Box::new(stream) as Box<dyn tokio::io::AsyncRead + Send + Unpin>);
        Ok(Spawned {
            pid,
            stdout,
            stderr,
            control: None,
            pty: false,
            pty_fallback: None,
            exit: Box::pin(async move {
                match child.wait().await {
                    Ok(status) => Ok(exit_code(status)),
                    Err(_) => Ok(-1),
                }
            }),
        })
    }

    fn signal(&self, pid: u32, signal: Signal) {
        signal_group(pid, signal);
    }

    fn map_cwd(&self, host: &Path) -> PathBuf {
        let mount = self.default_mount();
        let text = host.to_string_lossy();
        if let Some(mount) = &mount
            && let Some(mapped) = translate_mounted_host_path(&text, &mount.host, &mount.container)
        {
            return PathBuf::from(mapped);
        }
        if let Some(host_root) = &self.config.host_cwd
            && host_path_key(&text) == host_path_key(&host_root.to_string_lossy())
        {
            return PathBuf::from(self.container_cwd(mount.as_ref()));
        }
        if text.is_empty()
            || matches!(text.as_ref(), "." | "auto" | "cwd")
            || !host.is_absolute()
            || is_host_cwd_path(&text)
            || is_windows_drive_path(&text)
        {
            return PathBuf::from(self.container_cwd(mount.as_ref()));
        }
        host.to_path_buf()
    }

    async fn cleanup(&self) {
        self.cleanup_with(false).await;
    }
}

impl DockerBackend {
    /// Tear down the container. Persist mode keeps the container running (clearing only the
    /// in-process handle) unless `force_remove` is set; non-persist mode runs `docker stop -t 10`
    /// then `docker rm -f`.
    pub async fn cleanup_with(&self, force_remove: bool) {
        let pids: Vec<u32> = lock(&self.background_pids).drain().collect();
        for pid in pids {
            signal_group(pid, Signal::Kill);
        }
        let Some(cid) = self.reset_container() else {
            return;
        };
        if !force_remove && self.config.persist_across_processes {
            return;
        }
        let docker = match self.resolve_docker() {
            Ok(docker) => docker,
            Err(_) => find_docker().unwrap_or_else(|| PathBuf::from("docker")),
        };
        let _ = tokio::task::spawn_blocking(move || {
            let _ = capture(
                &docker,
                &[
                    "stop".to_owned(),
                    "-t".to_owned(),
                    "10".to_owned(),
                    cid.clone(),
                ],
                Duration::from_secs(30),
                None,
            );
            let _ = capture(
                &docker,
                &["rm".to_owned(), "-f".to_owned(), cid],
                Duration::from_secs(30),
                None,
            );
        })
        .await;
    }
}

/// Reap stale exited `hermes-agent=1` containers of this profile older than `max_age_seconds`.
/// A container that is running is never force-removed (plain `docker rm` lets the daemon refuse
/// it atomically), and idle-stopped workspace containers are spared via `hermes-workspace`.
pub fn reap_orphan_containers(
    docker: &Path,
    max_age_seconds: u64,
    profile_filter: Option<&str>,
) -> usize {
    let mut args = vec![
        "ps".to_owned(),
        "-a".to_owned(),
        "--filter".to_owned(),
        "label=hermes-agent=1".to_owned(),
        "--filter".to_owned(),
        "status=exited".to_owned(),
    ];
    if let Some(profile) = profile_filter {
        args.extend([
            "--filter".to_owned(),
            format!("label=hermes-profile={}", sanitize_label_value(profile)),
        ]);
    }
    args.extend(["--format".to_owned(), "{{.ID}}".to_owned()]);
    let listing = match capture(docker, &args, Duration::from_secs(15), None) {
        Ok(output) if output.code == 0 => output,
        _ => return 0,
    };
    let now = chrono::Utc::now();
    let mut removed = 0;
    for cid in listing
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let finished_args = vec![
            "inspect".to_owned(),
            "--format".to_owned(),
            "{{.State.FinishedAt}}".to_owned(),
            cid.to_owned(),
        ];
        let finished = match capture(docker, &finished_args, Duration::from_secs(10), None) {
            Ok(output) if output.code == 0 => container_finished_at(output.stdout.trim()),
            _ => None,
        };
        let Some(finished) = finished else {
            continue;
        };
        let age = now.signed_duration_since(finished).num_seconds();
        if age < i64::try_from(max_age_seconds).unwrap_or(i64::MAX) {
            continue;
        }
        if is_idle_workspace_container(docker, cid) {
            continue;
        }
        if let Ok(output) = capture(
            docker,
            &["rm".to_owned(), cid.to_owned()],
            Duration::from_secs(30),
            None,
        ) && output.code == 0
        {
            removed += 1;
        }
    }
    removed
}

fn container_finished_at(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if raw.is_empty() || raw.starts_with("0001-01-01") {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.with_timezone(&chrono::Utc))
}

fn is_idle_workspace_container(docker: &Path, cid: &str) -> bool {
    let args = vec![
        "inspect".to_owned(),
        "--format".to_owned(),
        format!("{{{{index .Config.Labels \"{WORKSPACE_LABEL_KEY}\"}}}}"),
        cid.to_owned(),
    ];
    match capture(docker, &args, Duration::from_secs(10), None) {
        Ok(output) if output.code == 0 => {
            let value = output.stdout.trim();
            value.len() == 16 && value.chars().all(|ch| ch.is_ascii_hexdigit())
        }
        _ => false,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::fs;

    #[derive(Clone)]
    struct FakeOptions {
        version_exit: i32,
        version_sleep: u32,
        entrypoint: String,
        ps_output: String,
        existing_image: String,
        network_mode: String,
        finished_at: String,
        workspace_label: String,
        run_exit: i32,
        start_exit: i32,
        pull_exit: i32,
        image_inspect_exit: i32,
        cgroup_fail: bool,
        exec_gone_once: bool,
    }

    impl Default for FakeOptions {
        fn default() -> Self {
            Self {
                version_exit: 0,
                version_sleep: 0,
                entrypoint: "null".into(),
                ps_output: String::new(),
                existing_image: String::new(),
                network_mode: "bridge".into(),
                finished_at: "2026-05-28T13:45:00.123456789Z".into(),
                workspace_label: "<no value>".into(),
                run_exit: 0,
                start_exit: 0,
                pull_exit: 0,
                image_inspect_exit: 0,
                cgroup_fail: false,
                exec_gone_once: false,
            }
        }
    }

    struct FakeDocker {
        _dir: tempfile::TempDir,
        path: PathBuf,
        log: PathBuf,
        count: PathBuf,
    }

    fn sh_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }

    fn fake_docker(options: FakeOptions) -> FakeDocker {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls.log");
        let count = dir.path().join("exec.count");
        let script = r#"#!/bin/sh
LOG=@LOG@
{
  printf 'CALL\0'
  for a in "$@"; do printf '%s\0' "$a"; done
} >> "$LOG"
sub="$1"
case "$sub" in
version)
  if [ @VERSION_SLEEP@ -gt 0 ]; then sleep @VERSION_SLEEP@; fi
  printf '%s' @VERSION_OUT@
  exit @VERSION_EXIT@
  ;;
run)
  if [ "${2:-}" = "--rm" ]; then
    if [ @CGROUP_FAIL@ = 1 ]; then printf 'cgroup error' >&2; exit 126; fi
    exit 0
  fi
  if [ @RUN_EXIT@ -ne 0 ]; then printf 'run failed' >&2; exit @RUN_EXIT@; fi
  printf 'container-123\n'
  exit 0
  ;;
image)
  if [ "$2" = "inspect" ]; then
    case "$*" in
      *Entrypoint*) printf '%s' @ENTRYPOINT@ ;;
      *) printf '%s' 'img-id' ;;
    esac
    exit @IMAGE_INSPECT_EXIT@
  fi
  exit 0
  ;;
ps)
  printf '%s' @PS_OUTPUT@
  exit 0
  ;;
inspect)
  case "$*" in
    *Config.Image*) printf '%s\n' @EXISTING_IMAGE@ ;;
    *NetworkMode*) printf '%s\n' @NETWORK_MODE@ ;;
    *FinishedAt*) printf '%s\n' @FINISHED_AT@ ;;
    *hermes-workspace*) printf '%s\n' @WORKSPACE_LABEL@ ;;
    *) printf '\n' ;;
  esac
  exit 0
  ;;
start) exit @START_EXIT@ ;;
pull) exit @PULL_EXIT@ ;;
stop|rm) exit 0 ;;
exec)
  if [ @EXEC_GONE_ONCE@ = 1 ]; then
    n=$(cat @COUNT_FILE@ 2>/dev/null || printf 0)
    n=$((n + 1))
    printf '%s' "$n" > @COUNT_FILE@
    if [ "$n" = 1 ]; then
      printf 'Error response from daemon: No such container: container-123' >&2
      exit 1
    fi
  fi
  last=""
  for a in "$@"; do last="$a"; done
  body=$(printf '%s\n' "$last" | sed '1d')
  exec bash -c "$body"
  ;;
*) exit 0 ;;
esac
"#;
        let script = script
            .replace("@LOG@", &sh_quote(&log.to_string_lossy()))
            .replace("@COUNT_FILE@", &sh_quote(&count.to_string_lossy()))
            .replace("@VERSION_SLEEP@", &options.version_sleep.to_string())
            .replace("@VERSION_OUT@", &sh_quote("Docker version"))
            .replace("@VERSION_EXIT@", &options.version_exit.to_string())
            .replace("@CGROUP_FAIL@", if options.cgroup_fail { "1" } else { "0" })
            .replace("@RUN_EXIT@", &options.run_exit.to_string())
            .replace("@START_EXIT@", &options.start_exit.to_string())
            .replace("@PULL_EXIT@", &options.pull_exit.to_string())
            .replace(
                "@IMAGE_INSPECT_EXIT@",
                &options.image_inspect_exit.to_string(),
            )
            .replace("@ENTRYPOINT@", &sh_quote(&options.entrypoint))
            .replace("@PS_OUTPUT@", &sh_quote(&options.ps_output))
            .replace("@EXISTING_IMAGE@", &sh_quote(&options.existing_image))
            .replace("@NETWORK_MODE@", &sh_quote(&options.network_mode))
            .replace("@FINISHED_AT@", &sh_quote(&options.finished_at))
            .replace("@WORKSPACE_LABEL@", &sh_quote(&options.workspace_label))
            .replace(
                "@EXEC_GONE_ONCE@",
                if options.exec_gone_once { "1" } else { "0" },
            );
        let path = dir.path().join("fake-docker");
        fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // On Linux, a child forked by another parallel test while this script was open for
        // writing briefly inherits the write descriptor and can make exec return ETXTBSY.
        // Let those children reach exec before this script is executed.
        #[cfg(target_os = "linux")]
        std::thread::sleep(std::time::Duration::from_millis(10));
        FakeDocker {
            _dir: dir,
            path,
            log,
            count,
        }
    }

    fn calls(fake: &FakeDocker) -> Vec<Vec<String>> {
        let bytes = fs::read(&fake.log).unwrap_or_default();
        let mut calls = Vec::new();
        let mut current: Option<Vec<String>> = None;
        for part in bytes.split(|byte| *byte == 0) {
            if part.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(part).into_owned();
            if text == "CALL" {
                if let Some(call) = current.take() {
                    calls.push(call);
                }
                current = Some(Vec::new());
            } else if let Some(call) = &mut current {
                call.push(text);
            }
        }
        if let Some(call) = current {
            calls.push(call);
        }
        calls
    }

    fn run_call(all: &[Vec<String>]) -> &Vec<String> {
        all.iter()
            .find(|call| {
                call.first().map(String::as_str) == Some("run")
                    && call.get(1).map(String::as_str) == Some("-d")
            })
            .expect("docker run -d call")
    }

    fn exec_call(all: &[Vec<String>]) -> &Vec<String> {
        all.iter()
            .find(|call| call.first().map(String::as_str) == Some("exec"))
            .expect("docker exec call")
    }

    fn temp_config(fake: &FakeDocker) -> DockerConfig {
        DockerConfig {
            image: "test/image:1".into(),
            docker_binary: Some(fake.path.clone()),
            persistent_filesystem: false,
            persist_across_processes: false,
            disk_mb: 0,
            ..DockerConfig::default()
        }
    }

    #[test]
    fn finds_override_docker_over_podman_and_runtime_names() {
        let dir = tempfile::tempdir().unwrap();
        let override_path = dir.path().join("podman");
        fs::write(&override_path, "#!/bin/sh\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&override_path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let override_text = override_path.to_string_lossy().into_owned();
        assert_eq!(
            find_docker_in(Some(override_text), None, &[]),
            Some(override_path.clone())
        );
        assert_eq!(docker_runtime_name(&override_path), "Podman");
        assert_eq!(
            docker_runtime_start_hint(&override_path),
            "run `podman machine start` and retry"
        );

        let docker = dir.path().join("docker");
        let podman = dir.path().join("podman2");
        fs::write(&docker, "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(&podman, "#!/bin/sh\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&podman, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(
            find_docker_in(None, Some(dir.path().as_os_str().to_owned()), &[]),
            Some(docker)
        );
        assert_eq!(
            find_docker_in(
                Some("not-a-real-binary".into()),
                Some(dir.path().as_os_str().to_owned()),
                &[]
            ),
            Some(dir.path().join("docker"))
        );
        assert_eq!(
            docker_runtime_name(Path::new("/usr/bin/podman-remote")),
            "Podman"
        );
        assert_eq!(
            docker_runtime_start_hint(Path::new("/usr/bin/docker")),
            "start Docker and retry"
        );
        let fallback = dir.path().join("fallback-docker");
        fs::write(&fallback, "#!/bin/sh\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fallback, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let fallback_text = fallback.to_string_lossy().into_owned();
        assert_eq!(
            find_docker_in(None, None, &[fallback_text.as_str()]),
            Some(fallback)
        );
    }

    #[test]
    fn requirement_and_unavailable_errors_are_actionable() {
        let fake = fake_docker(FakeOptions::default());
        let config = DockerConfig {
            docker_binary: Some(PathBuf::from("/definitely/missing/docker")),
            ..DockerConfig::default()
        };
        let backend = DockerBackend::new(config);
        let error = backend.check_requirements().unwrap_err();
        assert!(matches!(error, ExecError::Unavailable { .. }));
        assert!(
            error
                .to_string()
                .contains("Docker executable could not be executed")
        );

        let fake_bad = fake_docker(FakeOptions {
            version_exit: 1,
            ..Default::default()
        });
        let backend = DockerBackend::new(DockerConfig {
            docker_binary: Some(fake_bad.path.clone()),
            ..DockerConfig::default()
        });
        let error = backend.check_requirements().unwrap_err();
        assert!(
            error.to_string().contains("Docker daemon is not running"),
            "{error}"
        );

        let backend = DockerBackend::new(DockerConfig {
            docker_binary: Some(fake.path.clone()),
            ..DockerConfig::default()
        });
        assert!(backend.check_requirements().is_ok());
    }

    #[tokio::test]
    async fn starts_hardened_container_with_mounts_env_network_and_workspace_mapping() {
        let fake = fake_docker(FakeOptions::default());
        let sandbox = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir_all(workspace.path().join("sub")).unwrap();
        let config = DockerConfig {
            image: "test/image:1".into(),
            cwd: ".".into(),
            task_id: "session:a:b".into(),
            cpu: 2.0,
            memory_mb: 512,
            disk_mb: 0,
            persistent_filesystem: true,
            volumes: vec!["volume-data:/data".into()],
            forward_env: vec!["FAKE_FORWARD_TOKEN".into()],
            env: BTreeMap::from([("FOO".to_owned(), "bar".to_owned())]),
            network: false,
            host_cwd: Some(workspace.path().to_path_buf()),
            auto_mount_cwd: true,
            shm_size: "256m".into(),
            sandbox_dir: Some(sandbox.path().to_path_buf()),
            docker_binary: Some(fake.path.clone()),
            profile_name: "research".into(),
            host_env: BTreeMap::from([("FAKE_FORWARD_TOKEN".into(), "from-host".into())]),
            ..DockerConfig::default()
        };
        let backend = DockerBackend::new(config);
        assert_eq!(
            backend.map_cwd(&workspace.path().join("sub")),
            PathBuf::from("/workspace/sub")
        );
        let spec = CommandSpec {
            command: "printf '%s:%s\\n' \"$FOO\" \"$FAKE_FORWARD_TOKEN\"".into(),
            cwd: workspace.path().to_path_buf(),
            env: Vec::new(),
            env_remove: Vec::new(),
            pty: false,
            timeout: 5,
            login: false,
            spill_path: None,
            stdin_data: None,
            output_log: None,
        };
        let outcome = backend.run(&spec).await.unwrap();
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.output, "bar:from-host\n");
        let all = calls(&fake);
        let run = run_call(&all);
        let joined = run.join(" ");
        assert!(joined.contains("--cap-drop ALL"), "{joined}");
        assert!(joined.contains("--cap-add DAC_OVERRIDE"));
        assert!(joined.contains("--cap-add CHOWN"));
        assert!(joined.contains("--cap-add FOWNER"));
        assert!(joined.contains("--security-opt no-new-privileges"));
        assert!(joined.contains("--tmpfs /tmp:rw,nosuid,size=512m"));
        assert!(joined.contains("--tmpfs /run:rw,noexec,nosuid,size=64m"));
        assert!(joined.contains("--cpus 2.0"));
        assert!(joined.contains("--memory 512m"));
        assert!(joined.contains("--pids-limit 2048"));
        assert!(joined.contains("--shm-size 256m"));
        assert!(joined.contains("--network=none"));
        assert!(joined.contains(&format!("{}:/workspace", workspace.path().display())));
        assert!(joined.contains("volume-data:/data"));
        assert!(joined.contains(":/root"));
        assert!(joined.contains(":/workspace"));
        assert!(joined.contains("--label hermes-agent=1"));
        assert!(joined.contains("--label hermes-task-id=session_a_b"));
        assert!(joined.contains("--label hermes-profile=research"));
        assert!(joined.contains("--label hermes-egress=off"));
        assert!(joined.contains("--label hermes-environment="));
        assert!(joined.contains("--init"));
        assert!(joined.contains("-w /workspace"));
        assert!(run.iter().any(|arg| arg == "test/image:1"));
        assert!(!joined.contains("from-host"));
        assert!(!joined.contains("bar"));
        // Environment is forwarded by name only; values never hit argv.
        for key in ["FOO", "FAKE_FORWARD_TOKEN"] {
            let index = run.iter().position(|arg| arg == key).expect(key);
            assert_eq!(run[index - 1], "-e");
        }
        let exec = exec_call(&all);
        let exec_joined = exec.join(" ");
        assert!(exec_joined.starts_with("exec -w /"), "{exec_joined}");
        assert!(exec_joined.contains("container-123"));
        assert!(exec_joined.contains("-e FOO"));
        assert!(exec_joined.contains("-e FAKE_FORWARD_TOKEN"));
        let script = exec.last().unwrap();
        assert!(script.contains("cd -- '/workspace'"), "{script}");
        assert!(script.contains("printf"));
        assert!(!exec_joined.contains("from-host"));

        // Persistent sandbox path is sanitized (no colons) and lives under the sandbox root.
        let root_index = run.iter().position(|arg| arg.contains(":/root")).unwrap();
        let root_spec = &run[root_index];
        let source = root_spec.rsplit_once(":/root").unwrap().0;
        assert!(!source.contains(':'), "{root_spec}");
        assert!(Path::new(source).starts_with(sandbox.path().join("docker")));
    }

    fn egress_posture(
        ca: &Path,
        enforce: bool,
    ) -> hermes_config::egress_docker::DockerEgressPosture {
        use hermes_config::egress_docker::{
            CONTAINER_CA_PATH, NODE_OPTIONS_SENTINEL, PROXY_CONTROL_ENV,
        };
        let mut env_overrides = BTreeMap::new();
        for name in PROXY_CONTROL_ENV {
            env_overrides.insert(
                (*name).to_owned(),
                "http://host.docker.internal:9090".to_owned(),
            );
        }
        env_overrides.insert("OPENAI_API_KEY".to_owned(), "proxy-token".to_owned());
        env_overrides.insert(
            NODE_OPTIONS_SENTINEL.to_owned(),
            "--use-openssl-ca".to_owned(),
        );
        hermes_config::egress_docker::DockerEgressPosture {
            volume_args: vec![
                "-v".to_owned(),
                format!("{}:{CONTAINER_CA_PATH}:ro", ca.display()),
            ],
            env_overrides,
            host_args: vec![
                "--add-host".to_owned(),
                "host.docker.internal:host-gateway".to_owned(),
            ],
            enforce,
            provider_keys: BTreeSet::from(["OPENAI_API_KEY".to_owned()]),
        }
    }

    #[tokio::test]
    async fn egress_posture_injects_mounts_env_label_and_rejects_bypasses() {
        let fake = fake_docker(FakeOptions::default());
        let ca_dir = tempfile::tempdir().unwrap();
        let ca = ca_dir.path().join("ca.crt");
        fs::write(&ca, "cert").unwrap();
        let posture = egress_posture(&ca, true);
        let fingerprint = posture.fingerprint();
        let mut config = temp_config(&fake);
        config.env = BTreeMap::from([("FOO".to_owned(), "bar".to_owned())]);
        config.egress = Some(posture);
        let backend = DockerBackend::new(config);
        let resolved = backend.resolved_env(&[]);
        assert_eq!(
            resolved.get("OPENAI_API_KEY").map(String::as_str),
            Some("proxy-token")
        );
        assert_eq!(
            resolved.get("HTTPS_PROXY").map(String::as_str),
            Some("http://host.docker.internal:9090")
        );
        assert_eq!(
            resolved.get("NODE_OPTIONS").map(String::as_str),
            Some("--use-openssl-ca")
        );
        backend.ensure_container().unwrap();
        let all = calls(&fake);
        let run = run_call(&all);
        let joined = run.join(" ");
        assert!(
            joined.contains(&format!(
                "{}:/etc/ssl/certs/hermes-egress-ca.crt:ro",
                ca.display()
            )),
            "{joined}"
        );
        assert!(
            joined.contains("--add-host host.docker.internal:host-gateway"),
            "{joined}"
        );
        assert!(
            joined.contains(&format!("--label hermes-egress={fingerprint}")),
            "{joined}"
        );
        assert!(run.iter().any(|arg| arg == "OPENAI_API_KEY"));
        assert!(run.iter().any(|arg| arg == "HTTPS_PROXY"));

        let fake = fake_docker(FakeOptions::default());
        let mut config = temp_config(&fake);
        config.extra_args = vec!["-eOPENAI_API_KEY=sk".into()];
        config.egress = Some(egress_posture(&ca, true));
        let backend = DockerBackend::new(config);
        let error = match backend.build_start_plan(&fake.path) {
            Err(error) => error,
            Ok(_) => panic!("expected extra-arg collision"),
        };
        assert!(error.to_string().contains("docker_extra_args"), "{error}");

        let fake = fake_docker(FakeOptions::default());
        let mut config = temp_config(&fake);
        config.env = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "sk-real".to_owned())]);
        config.egress = Some(egress_posture(&ca, true));
        let backend = DockerBackend::new(config);
        let error = match backend.build_start_plan(&fake.path) {
            Err(error) => error,
            Ok(_) => panic!("expected docker_env collision"),
        };
        assert!(error.to_string().contains("docker_env"), "{error}");
    }

    #[tokio::test]
    async fn network_contradiction_fails_closed_and_duplicate_none_is_emitted_once() {
        let fake = fake_docker(FakeOptions::default());
        let mut config = temp_config(&fake);
        config.network = false;
        config.extra_args = vec!["--network=host".into()];
        let backend = DockerBackend::new(config);
        let error = backend.validate().unwrap_err();
        assert!(error.to_string().contains("docker_network"));
        assert!(error.to_string().contains("--network"));

        let fake = fake_docker(FakeOptions::default());
        let mut config = temp_config(&fake);
        config.network = false;
        config.extra_args = vec![
            "--network".into(),
            "none".into(),
            "--user".into(),
            "1009:1009".into(),
        ];
        let backend = DockerBackend::new(config);
        assert!(backend.validate().is_ok());
        let (docker, _) = backend.ensure_container().unwrap();
        let _ = docker;
        let all = calls(&fake);
        let run = run_call(&all);
        let flags = run
            .iter()
            .filter(|arg| {
                *arg == "--network"
                    || *arg == "--net"
                    || arg.starts_with("--network=")
                    || arg.starts_with("--net=")
            })
            .count();
        assert_eq!(flags, 1, "{run:?}");
        assert!(run.iter().any(|arg| arg == "1009:1009"));
    }

    #[tokio::test]
    async fn security_modes_cover_host_user_snap_compat_and_s6_images() {
        let fake = fake_docker(FakeOptions::default());
        let mut config = temp_config(&fake);
        config.run_as_host_user = true;
        let backend = DockerBackend::new(config);
        let spec = CommandSpec {
            command: "true".into(),
            cwd: PathBuf::from("/"),
            env: Vec::new(),
            env_remove: Vec::new(),
            pty: false,
            timeout: 5,
            login: false,
            spill_path: None,
            stdin_data: None,
            output_log: None,
        };
        backend.run(&spec).await.unwrap();
        let all = calls(&fake);
        let run = run_call(&all);
        let joined = run.join(" ");
        let uid = rustix::process::getuid().as_raw();
        let gid = rustix::process::getgid().as_raw();
        assert!(joined.contains(&format!("--user {uid}:{gid}")), "{joined}");
        assert!(!joined.contains("--cap-add SETUID"));
        assert!(!joined.contains("--cap-add SETGID"));

        let fake = fake_docker(FakeOptions::default());
        let mut config = temp_config(&fake);
        config.snap_compat = true;
        let backend = DockerBackend::new(config);
        backend.run(&spec).await.unwrap();
        let all = calls(&fake);
        let run = run_call(&all);
        let joined = run.join(" ");
        assert!(!joined.contains("--init"));
        assert!(!joined.contains("no-new-privileges"));
        assert!(joined.contains("--cap-drop ALL"));

        let fake = fake_docker(FakeOptions {
            entrypoint: "[\"/init\"]".into(),
            ..Default::default()
        });
        let config = temp_config(&fake);
        let backend = DockerBackend::new(config);
        backend.run(&spec).await.unwrap();
        let all = calls(&fake);
        let run = run_call(&all);
        let joined = run.join(" ");
        assert!(!joined.contains("--init"));
        assert!(joined.contains("--tmpfs /run:rw,exec,nosuid,size=64m"));
    }

    #[tokio::test]
    async fn timeout_kills_command_and_returns_124() {
        let fake = fake_docker(FakeOptions::default());
        let backend = DockerBackend::new(temp_config(&fake));
        let start = Instant::now();
        let outcome = backend
            .run(&CommandSpec {
                command: "sleep 30".into(),
                cwd: PathBuf::from("/"),
                env: Vec::new(),
                env_remove: Vec::new(),
                pty: false,
                timeout: 1,
                login: false,
                spill_path: None,
                stdin_data: None,
                output_log: None,
            })
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, 124);
        assert!(
            outcome.output.contains("[Command timed out after 1s]"),
            "{}",
            outcome.output
        );
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn background_spawn_signal_kills_the_process_group() {
        let fake = fake_docker(FakeOptions::default());
        let backend = DockerBackend::new(temp_config(&fake));
        let spawned = backend
            .spawn(&CommandSpec {
                command: "sleep 30".into(),
                cwd: PathBuf::from("/"),
                env: Vec::new(),
                env_remove: Vec::new(),
                pty: false,
                timeout: 0,
                login: false,
                spill_path: None,
                stdin_data: None,
                output_log: None,
            })
            .unwrap();
        assert_ne!(spawned.pid, 0);
        let pid = spawned.pid;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let pid_handle = rustix::process::Pid::from_raw(pid as i32).unwrap();
        assert!(rustix::process::test_kill_process(pid_handle).is_ok());
        backend.signal(pid, Signal::Kill);
        let code = tokio::time::timeout(Duration::from_secs(3), spawned.exit)
            .await
            .expect("exit resolves")
            .unwrap();
        assert!(code == -9 || code == -15, "unexpected exit code {code}");
        assert!(rustix::process::test_kill_process(pid_handle).is_err());
    }

    #[tokio::test]
    async fn cleanup_honors_persist_mode_and_force_remove() {
        let fake = fake_docker(FakeOptions::default());
        let config = DockerConfig {
            persist_across_processes: true,
            ..temp_config(&fake)
        };
        let backend = DockerBackend::new(config);
        let spec = CommandSpec {
            command: "true".into(),
            cwd: PathBuf::from("/"),
            env: Vec::new(),
            env_remove: Vec::new(),
            pty: false,
            timeout: 5,
            login: false,
            spill_path: None,
            stdin_data: None,
            output_log: None,
        };
        backend.run(&spec).await.unwrap();
        assert_eq!(backend.container_id().as_deref(), Some("container-123"));
        backend.cleanup().await;
        assert_eq!(backend.container_id(), None);
        let all = calls(&fake);
        assert!(
            !all.iter()
                .any(|call| call.first().map(String::as_str) == Some("stop"))
        );
        assert!(
            !all.iter()
                .any(|call| call.first().map(String::as_str) == Some("rm"))
        );

        let fake = fake_docker(FakeOptions::default());
        let config = DockerConfig {
            persist_across_processes: true,
            ..temp_config(&fake)
        };
        let backend = DockerBackend::new(config);
        backend.run(&spec).await.unwrap();
        backend.cleanup_with(true).await;
        let all = calls(&fake);
        let stop = all
            .iter()
            .find(|call| call.first().map(String::as_str) == Some("stop"))
            .expect("stop");
        assert_eq!(
            stop,
            &vec![
                "stop".to_owned(),
                "-t".to_owned(),
                "10".to_owned(),
                "container-123".to_owned()
            ]
        );
        let rm = all
            .iter()
            .find(|call| call.first().map(String::as_str) == Some("rm"))
            .expect("rm");
        assert_eq!(
            rm,
            &vec!["rm".to_owned(), "-f".to_owned(), "container-123".to_owned()]
        );
    }

    #[tokio::test]
    async fn cleanup_stops_and_removes_non_persistent_container() {
        let fake = fake_docker(FakeOptions::default());
        let backend = DockerBackend::new(temp_config(&fake));
        backend
            .run(&CommandSpec {
                command: "true".into(),
                cwd: PathBuf::from("/"),
                env: Vec::new(),
                env_remove: Vec::new(),
                pty: false,
                timeout: 5,
                login: false,
                spill_path: None,
                stdin_data: None,
                output_log: None,
            })
            .await
            .unwrap();
        backend.cleanup().await;
        let all = calls(&fake);
        assert!(
            all.iter()
                .any(|call| call.first().map(String::as_str) == Some("stop"))
        );
        assert!(
            all.iter()
                .any(|call| call.first().map(String::as_str) == Some("rm"))
        );
    }

    #[tokio::test]
    async fn reuse_restarts_exited_container_and_enforces_image_and_network_guards() {
        let fake = fake_docker(FakeOptions {
            ps_output: "reused-cid\texited\n".into(),
            existing_image: "test/image:1".into(),
            ..Default::default()
        });
        let mut config = temp_config(&fake);
        config.persist_across_processes = true;
        let backend = DockerBackend::new(config);
        let spec = CommandSpec {
            command: "true".into(),
            cwd: PathBuf::from("/"),
            env: Vec::new(),
            env_remove: Vec::new(),
            pty: false,
            timeout: 5,
            login: false,
            spill_path: None,
            stdin_data: None,
            output_log: None,
        };
        backend.run(&spec).await.unwrap();
        let all = calls(&fake);
        assert!(!all.iter().any(|call| {
            call.first().map(String::as_str) == Some("run")
                && call.get(1).map(String::as_str) == Some("-d")
        }));
        assert!(
            all.iter()
                .any(|call| call.first().map(String::as_str) == Some("start"))
        );
        let ps = all
            .iter()
            .find(|call| call.first().map(String::as_str) == Some("ps"))
            .unwrap();
        let joined = ps.join(" ");
        assert!(joined.contains("label=hermes-task-id=default"));
        assert!(joined.contains("label=hermes-egress=off"));
        assert!(joined.contains("label=hermes-environment="));

        // Network lockdown removes a bridge-networked existing container and starts fresh.
        let fake = fake_docker(FakeOptions {
            ps_output: "networked-cid\trunning\n".into(),
            existing_image: "test/image:1".into(),
            network_mode: "bridge".into(),
            ..Default::default()
        });
        let mut config = temp_config(&fake);
        config.persist_across_processes = true;
        config.network = false;
        let backend = DockerBackend::new(config);
        backend.run(&spec).await.unwrap();
        let all = calls(&fake);
        assert!(
            all.iter()
                .any(|call| call.first().map(String::as_str) == Some("rm")
                    && call.iter().any(|arg| arg == "networked-cid"))
        );
        let run = run_call(&all);
        assert!(run.join(" ").contains("--network=none"));

        // Pinned image mismatch pulls replacement before removing the old sandbox.
        let fake = fake_docker(FakeOptions {
            ps_output: "old-cid\trunning\n".into(),
            existing_image: "old/image:1".into(),
            image_inspect_exit: 1,
            ..Default::default()
        });
        let mut config = temp_config(&fake);
        config.persist_across_processes = true;
        config.image_pinned = true;
        let backend = DockerBackend::new(config);
        backend.run(&spec).await.unwrap();
        let all = calls(&fake);
        let pull_at = all
            .iter()
            .position(|call| call.first().map(String::as_str) == Some("pull"))
            .expect("pull");
        let rm_at = all
            .iter()
            .position(|call| call.first().map(String::as_str) == Some("rm"))
            .expect("rm");
        let run_at = all
            .iter()
            .position(|call| {
                call.first().map(String::as_str) == Some("run")
                    && call.get(1).map(String::as_str) == Some("-d")
            })
            .expect("run -d");
        assert!(pull_at < rm_at && rm_at < run_at, "{all:?}");
    }

    #[tokio::test]
    async fn container_gone_is_recreated_and_retried_once() {
        let fake = fake_docker(FakeOptions {
            exec_gone_once: true,
            ..Default::default()
        });
        let mut config = temp_config(&fake);
        config.persist_across_processes = true;
        let backend = DockerBackend::new(config);
        let outcome = backend
            .run(&CommandSpec {
                command: "printf retried".into(),
                cwd: PathBuf::from("/"),
                env: Vec::new(),
                env_remove: Vec::new(),
                pty: false,
                timeout: 5,
                login: false,
                spill_path: None,
                stdin_data: None,
                output_log: None,
            })
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.output, "retried");
        let all = calls(&fake);
        let runs = all
            .iter()
            .filter(|call| {
                call.first().map(String::as_str) == Some("run")
                    && call.get(1).map(String::as_str) == Some("-d")
            })
            .count();
        assert_eq!(runs, 2);
        assert_eq!(fs::read_to_string(&fake.count).unwrap().trim(), "2");
    }

    #[tokio::test]
    async fn workspace_already_mounted_uses_fallback_mount_and_translates_paths() {
        let fake = fake_docker(FakeOptions::default());
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir_all(workspace.path().join("src")).unwrap();
        let mut config = temp_config(&fake);
        config.host_cwd = Some(workspace.path().to_path_buf());
        config.auto_mount_cwd = true;
        config.volumes = vec!["user-volume:/workspace".into()];
        config.cwd = "/workspace".into();
        let backend = DockerBackend::new(config);
        assert_eq!(
            backend.map_cwd(&workspace.path().join("src")),
            PathBuf::from("/host-cwd/src")
        );
        backend.ensure_container().unwrap();
        let all = calls(&fake);
        let run = run_call(&all);
        let joined = run.join(" ");
        assert!(
            joined.contains(&format!("{}:/host-cwd", workspace.path().display())),
            "{joined}"
        );
        assert!(joined.contains("user-volume:/workspace"));
        assert!(joined.contains("-w /host-cwd"));
    }

    #[test]
    fn reaper_removes_old_exited_containers_and_spares_workspace_containers() {
        let fake = fake_docker(FakeOptions {
            ps_output: "cid-a\ncid-b\n".into(),
            ..Default::default()
        });
        let removed = reap_orphan_containers(&fake.path, 600, Some("research"));
        assert_eq!(removed, 2);
        let all = calls(&fake);
        let ps = all
            .iter()
            .find(|call| call.first().map(String::as_str) == Some("ps"))
            .unwrap();
        let joined = ps.join(" ");
        assert!(joined.contains("label=hermes-agent=1"));
        assert!(joined.contains("status=exited"));
        assert!(joined.contains("label=hermes-profile=research"));
        let rms: Vec<&Vec<String>> = all
            .iter()
            .filter(|call| call.first().map(String::as_str) == Some("rm"))
            .collect();
        assert_eq!(rms.len(), 2);
        assert!(rms.iter().all(|call| !call.iter().any(|arg| arg == "-f")));

        let fake = fake_docker(FakeOptions {
            ps_output: "cid-a\n".into(),
            workspace_label: "0123456789abcdef".into(),
            ..Default::default()
        });
        assert_eq!(reap_orphan_containers(&fake.path, 600, None), 0);

        let fake = fake_docker(FakeOptions {
            ps_output: "cid-a\n".into(),
            finished_at: "2026-05-28T13:45:00.123456789Z".into(),
            ..Default::default()
        });
        // A timestamp in the future/within the age window is not reaped.
        let age = chrono::Utc::now()
            .signed_duration_since(container_finished_at("2026-05-28T13:45:00.123456789Z").unwrap())
            .num_seconds();
        if age < 600 {
            assert_eq!(reap_orphan_containers(&fake.path, 600, None), 0);
        }
    }

    #[test]
    fn label_and_sandbox_sanitizers_match_docker_rules() {
        assert_eq!(sanitize_label_value("plain-name_1.0"), "plain-name_1.0");
        assert_eq!(sanitize_label_value("with/slash"), "with_slash");
        assert_eq!(sanitize_label_value("with:colon"), "with_colon");
        assert_eq!(sanitize_label_value(""), "unknown");
        assert_eq!(sanitize_label_value(&"x".repeat(100)).len(), 63);
        assert_eq!(sanitize_task_id_for_path("default"), "default");
        assert_eq!(sanitize_task_id_for_path("bench-env"), "bench-env");
        for unsafe_id in [
            "session:a:b",
            "task/with:weird*chars",
            "../../etc",
            "",
            ".",
            "..",
        ] {
            let name = sanitize_task_id_for_path(unsafe_id);
            assert!(
                !name.is_empty() && name != "." && name != "..",
                "{unsafe_id} -> {name}"
            );
            assert!(!name.contains([':', '/', '\\']), "{unsafe_id} -> {name}");
        }
        assert_ne!(
            sanitize_task_id_for_path("session:agent:dm:111"),
            sanitize_task_id_for_path("session:agent:dm:222")
        );
        assert_ne!(
            sanitize_task_id_for_path("session:agent:dm:111"),
            sanitize_task_id_for_path("session_agent_dm_111")
        );
        assert!(sanitize_task_id_for_path(&format!("session:{}", "x:".repeat(500))).len() <= 128);
    }
}

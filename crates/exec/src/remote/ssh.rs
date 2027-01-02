//! The `ssh` backend (upstream `terminal_backends/ssh.py`): spawn-per-call remote shell over the
//! OpenSSH CLI with ControlMaster connection reuse, optional scp/sftp file sync, and cwd coercion.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::backend::{CommandSpec, ExecBackend, ExecError, RawOutcome, Signal, Spawned};
use crate::capture::Collector;
use crate::remote::ssh_sync::{
    FileSyncManager, SyncTransport, build_tar_archive, fallback_remote_home, parse_remote_home,
    quoted_mkdir_command, quoted_rm_command, relative_under_base, unique_parent_dirs,
};
use crate::shell_state::shell_quote;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshConfig {
    pub host: String,
    pub user: String,
    pub port: u16,
    pub key_path: String,
    /// Optional `IdentityAgent` option (empty keeps ssh-agent / ssh_config default).
    pub identity_agent: String,
    /// Extra OpenSSH `-o` options applied to ssh and scp.
    pub extra_options: Vec<String>,
    pub cwd: String,
    pub persistent: bool,
    pub ssh_binary: Option<PathBuf>,
    pub scp_binary: Option<PathBuf>,
    /// Override for the ControlMaster socket dir (tests use a temp dir).
    pub control_dir: Option<PathBuf>,
    /// Extraction cap for sync-back archives (`terminal.sync_back_max_bytes`).
    pub sync_back_max_bytes: u64,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            user: String::new(),
            port: 22,
            key_path: String::new(),
            identity_agent: String::new(),
            extra_options: Vec::new(),
            cwd: "~".to_owned(),
            persistent: true,
            ssh_binary: None,
            scp_binary: None,
            control_dir: None,
            sync_back_max_bytes: crate::remote::ssh_sync::SYNC_BACK_MAX_BYTES_DEFAULT,
        }
    }
}

impl SshConfig {
    pub fn target(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }

    pub fn validate(&self) -> Result<(), ExecError> {
        if self.host.trim().is_empty() || self.user.trim().is_empty() {
            return Err(ExecError::Unavailable {
                reason: "the SSH host and user are not configured (TERMINAL_SSH_HOST / TERMINAL_SSH_USER); run `hermes setup terminal` to enter them or pick the 'local' backend".to_owned(),
                hint: String::new(),
            });
        }
        Ok(())
    }
}

fn sha256_prefix(text: &str, count: usize) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest
        .iter()
        .flat_map(|byte| format!("{byte:02x}").chars().collect::<Vec<_>>())
        .take(count)
        .collect()
}

/// Usable `sun_path` bytes on macOS (Linux allows 107; stay within the smaller limit).
pub const MAX_CONTROL_SOCKET_PATH_BYTES: usize = 103;
/// OpenSSH appends 17 bytes (`.XXXXXXXXXXXXXXXX`) to the ControlMaster socket path.
const OPENSSH_CONTROL_SUFFIX_BYTES: usize = 17;
/// Longest per-user control directory that still fits a socket and its OpenSSH suffix.
pub const CONTROL_DIR_MAX_BYTES: usize =
    MAX_CONTROL_SOCKET_PATH_BYTES - "/0123456789abcdef.sock".len() - OPENSSH_CONTROL_SUFFIX_BYTES;

/// Resolved ControlMaster socket directory; `owned` is true only for a private fallback dir
/// created for this backend instance and removed by its cleanup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlSocketDir {
    pub path: PathBuf,
    pub owned: bool,
}

fn is_private_owned_dir(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return false;
        };
        metadata.file_type().is_dir()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.permissions().mode() & 0o077 == 0
    }
    #[cfg(not(unix))]
    {
        fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
    }
}

fn ensure_private_owned_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            if is_private_owned_dir(path) {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "{} is not a private directory owned by this user",
                        path.display()
                    ),
                ))
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    return if is_private_owned_dir(path) {
                        Ok(())
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!(
                                "{} is not a private directory owned by this user",
                                path.display()
                            ),
                        ))
                    };
                }
                Err(error) => return Err(error),
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            if is_private_owned_dir(path) {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{} could not be made private", path.display()),
                ))
            }
        }
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn control_dir_roots(temp_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(temp) = temp_dir
        && temp.is_dir()
    {
        roots.push(temp.to_path_buf());
    }
    let short = PathBuf::from("/tmp");
    if short != std::env::temp_dir() && short.is_dir() && !roots.contains(&short) {
        roots.push(short);
    }
    roots
}

fn control_dir_candidates(runtime_dir: Option<&Path>, roots: &[PathBuf], uid: u32) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(runtime) = runtime_dir
        && runtime.is_absolute()
        && is_private_owned_dir(runtime)
    {
        candidates.push(runtime.join("hermes-ssh"));
    }
    let per_user = format!("hermes-ssh-{uid}");
    for root in roots {
        if root.is_dir() {
            let candidate = root.join(&per_user);
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

/// Resolve a private per-user control directory under the supplied roots, mirroring upstream
/// `_open_control_dir`: prefer `$XDG_RUNTIME_DIR/hermes-ssh` when that dir is private and owned,
/// then predictable per-uid dirs in the short roots (skipping squatted names and paths that
/// cannot fit the `sun_path` budget), and finally a fresh private fallback dir owned by this
/// instance.
pub fn resolve_control_dir_with(
    runtime_dir: Option<&Path>,
    roots: &[PathBuf],
    uid: u32,
) -> io::Result<ControlSocketDir> {
    for candidate in control_dir_candidates(runtime_dir, roots, uid) {
        if candidate.as_os_str().len() > CONTROL_DIR_MAX_BYTES {
            continue;
        }
        if ensure_private_owned_dir(&candidate).is_ok() {
            return Ok(ControlSocketDir {
                path: candidate,
                owned: false,
            });
        }
    }
    let root = roots
        .iter()
        .filter(|root| root.is_dir())
        .min_by_key(|root| root.as_os_str().len())
        .cloned()
        .unwrap_or_else(std::env::temp_dir);
    let temporary = tempfile::Builder::new().prefix("hssh-").tempdir_in(root)?;
    let path = temporary.keep();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
    }
    Ok(ControlSocketDir { path, owned: true })
}

/// Open (or reuse) this host's ControlMaster socket directory.
pub fn open_control_dir(config: &SshConfig) -> io::Result<ControlSocketDir> {
    if let Some(dir) = &config.control_dir {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        return Ok(ControlSocketDir {
            path: dir.clone(),
            owned: false,
        });
    }
    #[cfg(unix)]
    {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let temp = std::env::temp_dir();
        let roots = control_dir_roots(Some(&temp));
        resolve_control_dir_with(
            runtime.as_deref(),
            &roots,
            rustix::process::geteuid().as_raw(),
        )
    }
    #[cfg(not(unix))]
    {
        let dir = std::env::temp_dir().join("hermes-ssh");
        fs::create_dir_all(&dir)?;
        Ok(ControlSocketDir {
            path: dir,
            owned: false,
        })
    }
}

/// Path-only view of the control directory used by command builders before any directory is
/// created: an explicit override, otherwise the first safe candidate (or the temp fallback).
pub fn effective_control_dir(config: &SshConfig) -> PathBuf {
    if let Some(dir) = &config.control_dir {
        return dir.clone();
    }
    #[cfg(unix)]
    {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let temp = std::env::temp_dir();
        let roots = control_dir_roots(Some(&temp));
        let candidates = control_dir_candidates(
            runtime.as_deref(),
            &roots,
            rustix::process::geteuid().as_raw(),
        );
        if let Some(candidate) = candidates.iter().find(|candidate| {
            candidate.as_os_str().len() <= CONTROL_DIR_MAX_BYTES
                && (!candidate.exists() || is_private_owned_dir(candidate))
        }) {
            return candidate.clone();
        }
        if let Some(candidate) = candidates
            .into_iter()
            .find(|candidate| candidate.as_os_str().len() <= CONTROL_DIR_MAX_BYTES)
        {
            return candidate;
        }
    }
    std::env::temp_dir().join("hermes-ssh")
}

/// Deterministic ControlMaster socket path: short enough for macOS's 104-byte `sun_path` limit
/// and stable across reconnects.
pub fn control_socket_path(config: &SshConfig, send_env: &[String]) -> PathBuf {
    control_socket_path_in(&effective_control_dir(config), config, send_env)
}

fn control_socket_path_in(dir: &Path, config: &SshConfig, send_env: &[String]) -> PathBuf {
    let mut send_env: Vec<String> = send_env.to_vec();
    send_env.sort();
    send_env.dedup();
    let key = format!("{}@{}:{}", config.user, config.host, config.port);
    let target = sha256_prefix(&key, 16);
    if send_env.is_empty() {
        dir.join(format!("{target}.sock"))
    } else {
        let names = sha256_prefix(&send_env.join(" "), 8);
        dir.join(format!("{}{}.sock", &target[..8], names))
    }
}

fn ssh_option_args(config: &SshConfig) -> Vec<String> {
    let mut args = Vec::new();
    let agent = config.identity_agent.trim();
    if !agent.is_empty() {
        args.extend(["-o".to_owned(), format!("IdentityAgent={agent}")]);
    }
    for option in &config.extra_options {
        let option = option.trim();
        if !option.is_empty() {
            args.extend(["-o".to_owned(), option.to_owned()]);
        }
    }
    args
}

/// The OpenSSH argument vector (`ssh` executable excluded), mirroring upstream `_build_ssh_command`.
pub fn ssh_command_args(
    config: &SshConfig,
    send_env: &[String],
    extra_args: &[String],
) -> Vec<String> {
    ssh_command_args_in(&effective_control_dir(config), config, send_env, extra_args)
}

fn ssh_command_args_in(
    control_dir: &Path,
    config: &SshConfig,
    send_env: &[String],
    extra_args: &[String],
) -> Vec<String> {
    let mut send_env: Vec<String> = send_env.to_vec();
    send_env.sort();
    send_env.dedup();
    let mut args: Vec<String> = Vec::new();
    #[cfg(not(windows))]
    {
        let socket = control_socket_path_in(control_dir, config, &send_env);
        args.extend([
            "-o".to_owned(),
            format!("ControlPath={}", socket.display()),
            "-o".to_owned(),
            "ControlMaster=auto".to_owned(),
            "-o".to_owned(),
            "ControlPersist=300".to_owned(),
        ]);
    }
    let _ = control_dir;
    args.extend([
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "StrictHostKeyChecking=accept-new".to_owned(),
        "-o".to_owned(),
        "ConnectTimeout=10".to_owned(),
    ]);
    for name in &send_env {
        args.extend(["-o".to_owned(), format!("SendEnv={name}")]);
    }
    if config.port != 22 {
        args.extend(["-p".to_owned(), config.port.to_string()]);
    }
    if !config.key_path.is_empty() {
        args.extend(["-i".to_owned(), config.key_path.clone()]);
    }
    args.extend(ssh_option_args(config));
    args.extend(extra_args.iter().cloned());
    args.push(config.target());
    args
}

/// `ssh -o ControlPath=<socket> -O exit user@host`: close one ControlMaster.
pub fn ssh_close_master_args(config: &SshConfig, socket: &Path) -> Vec<String> {
    vec![
        "-o".to_owned(),
        format!("ControlPath={}", socket.display()),
        "-O".to_owned(),
        "exit".to_owned(),
        config.target(),
    ]
}

fn control_sockets_in(dir: &Path, config: &SshConfig) -> Vec<PathBuf> {
    let plain = control_socket_path_in(dir, config, &[]);
    let prefix: String = plain
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .chars()
        .take(8)
        .collect();
    let mut sockets = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".sock") && name.starts_with(&prefix) {
                sockets.push(entry.path());
            }
        }
    }
    if !sockets.contains(&plain) {
        sockets.push(plain);
    }
    sockets.sort();
    sockets
}

/// Coerce a cwd for an SSH target (`coerce_ssh_remote_cwd`): `~`-prefixed paths stay literal,
/// absolute paths under the local subprocess home are rewritten onto remote `~`; other backends
/// are unchanged.
pub fn coerce_ssh_remote_cwd(
    cwd: &str,
    env_type: &str,
    subprocess_home: Option<&Path>,
    real_home: Option<&Path>,
) -> String {
    if !env_type.trim().eq_ignore_ascii_case("ssh") {
        return cwd.to_owned();
    }
    let text = cwd.trim();
    if text.is_empty() {
        return "~".to_owned();
    }
    if text.starts_with('~') {
        return text.to_owned();
    }
    if !text.starts_with('/') {
        return text.to_owned();
    }
    let Some(home) = subprocess_home else {
        return text.to_owned();
    };
    if real_home.is_some_and(|real| lexical_clean(home) == lexical_clean(real)) {
        return text.to_owned();
    }
    let home = lexical_clean(home);
    let text_clean = lexical_clean(Path::new(text));
    let home_text = home.to_string_lossy();
    let path_text = text_clean.to_string_lossy();
    if path_text == home_text {
        return "~".to_owned();
    }
    if let Some(rest) = path_text.strip_prefix(&format!("{home_text}/")) {
        return format!("~/{rest}");
    }
    text.to_owned()
}

fn lexical_clean(path: &Path) -> PathBuf {
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir => parts.clear(),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if parts.last().is_some_and(|part| part != "..") {
                    parts.pop();
                } else {
                    parts.push("..".to_owned());
                }
            }
            std::path::Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            std::path::Component::Prefix(_) => {}
        }
    }
    let joined = parts.join("/");
    if path.is_absolute() {
        PathBuf::from(format!("/{joined}"))
    } else {
        PathBuf::from(joined)
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(metadata) = std::fs::metadata(path) else {
            return false;
        };
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }
}

fn resolve_binary(
    override_path: Option<&PathBuf>,
    env_override: Option<String>,
    name: &str,
) -> Option<PathBuf> {
    if let Some(path) = override_path {
        return is_executable(path).then(|| path.clone());
    }
    if let Some(path) = env_override {
        return is_executable(Path::new(&path)).then(|| PathBuf::from(path));
    }
    find_on_path(name)
}

fn ssh_available_error(tool: &str) -> io::Error {
    io::Error::other(ExecError::Unavailable {
        reason: format!(
            "{} is not installed or not in PATH. Install OpenSSH client: apt install openssh-client",
            tool.to_uppercase()
        ),
        hint: String::new(),
    })
}

impl SshConfig {
    fn ssh_binary(&self) -> io::Result<PathBuf> {
        resolve_binary(
            self.ssh_binary.as_ref(),
            std::env::var("HERMES_SSH_BINARY").ok(),
            "ssh",
        )
        .ok_or_else(|| ssh_available_error("ssh"))
    }

    fn scp_binary(&self) -> io::Result<PathBuf> {
        resolve_binary(
            self.scp_binary.as_ref(),
            std::env::var("HERMES_SCP_BINARY").ok(),
            "scp",
        )
        .ok_or_else(|| ssh_available_error("scp"))
    }
}

fn remote_script(spec: &CommandSpec, cwd: &str) -> String {
    let script = format!(
        "builtin cd -- {} 2>/dev/null || exit 126\n{}",
        shell_quote(cwd),
        spec.command
    );
    format!(
        "bash {} -c {}",
        if spec.login { "-l" } else { "" },
        shell_quote(&script)
    )
}

fn remote_cwd(config: &SshConfig, spec: &CommandSpec) -> String {
    let requested = spec.cwd.display().to_string();
    if requested.is_empty() || requested == "." {
        config.cwd.clone()
    } else {
        requested
    }
}

fn ssh_command(
    config: &SshConfig,
    control_dir: &Path,
    spec: &CommandSpec,
) -> io::Result<tokio::process::Command> {
    config.validate().map_err(io::Error::other)?;
    let binary = config.ssh_binary()?;
    let send_env: Vec<String> = spec.env.iter().map(|(key, _)| key.clone()).collect();
    let script = remote_script(spec, &remote_cwd(config, spec));
    let mut args = ssh_command_args_in(control_dir, config, &send_env, &[]);
    args.push(script);
    let mut command = tokio::process::Command::new(binary);
    command
        .args(&args)
        .stdin(if spec.stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    if !spec.env.is_empty() {
        command.envs(spec.env.iter().map(|(key, value)| (key, value)));
    }
    for key in &spec.env_remove {
        command.env_remove(key);
    }
    Ok(command)
}

struct GroupKill(Option<u32>);

impl GroupKill {
    fn kill(&self) {
        if let Some(pid) = self.0 {
            signal_local(pid, Signal::Kill)
        }
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        self.kill();
    }
}

fn signal_local(pid: u32, signal: Signal) {
    #[cfg(unix)]
    crate::local::signal_group(pid, signal);
    #[cfg(not(unix))]
    {
        let _ = (pid, signal);
    }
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

/// Probe reachability with `echo 'SSH connection established'` (`_establish_connection`).
pub async fn probe_connection(config: &SshConfig) -> Result<(), ExecError> {
    config.validate()?;
    let spec = CommandSpec {
        command: "echo 'SSH connection established'".to_owned(),
        cwd: PathBuf::from(&config.cwd),
        timeout: 15,
        ..CommandSpec::default()
    };
    let backend = SshBackend::new(config.clone());
    let outcome = backend.run(&spec).await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            backend.cleanup().await;
            return Err(match error.downcast::<ExecError>() {
                Ok(error) => error,
                Err(error) => ExecError::Unavailable {
                    reason: format!("SSH connection failed: {error}"),
                    hint: format!(
                        "Check that {} is up, sshd is running on port {}, and {} can log in with the configured key, then retry — the connection is re-established automatically.",
                        config.host, config.port, config.user
                    ),
                },
            });
        }
    };
    backend.cleanup().await;
    if outcome.exit_code == 124 {
        return Err(ExecError::Unavailable {
            reason: format!(
                "SSH connection to {}@{} timed out",
                config.user, config.host
            ),
            hint: format!(
                "Check that {} is up and reachable on port {} and that sshd is running, then retry.",
                config.host, config.port
            ),
        });
    }
    if outcome.exit_code != 0 {
        return Err(ExecError::Unavailable {
            reason: format!("SSH connection failed: {}", outcome.output.trim()),
            hint: format!(
                "Check that {} is up, sshd is running on port {}, and {} can log in with the configured key, then retry — the connection is re-established automatically.",
                config.host, config.port, config.user
            ),
        });
    }
    Ok(())
}

/// Optional `scp` upload step (`_scp_upload` CLI shape).
pub fn scp_upload_args(
    config: &SshConfig,
    host_path: &str,
    remote_path: &str,
) -> Result<Vec<String>, ExecError> {
    let _ = config
        .scp_binary()
        .map_err(|error| match error.downcast::<ExecError>() {
            Ok(error) => error,
            Err(error) => ExecError::Unavailable {
                reason: error.to_string(),
                hint: String::new(),
            },
        })?;
    #[cfg(not(windows))]
    let control = control_socket_path(config, &[]);
    let mut args = Vec::new();
    #[cfg(not(windows))]
    args.extend([
        "-o".to_owned(),
        format!("ControlPath={}", control.display()),
    ]);
    if config.port != 22 {
        args.extend(["-P".to_owned(), config.port.to_string()]);
    }
    if !config.key_path.is_empty() {
        args.extend(["-i".to_owned(), config.key_path.clone()]);
    }
    args.extend(ssh_option_args(config));
    args.push(host_path.to_owned());
    args.push(format!("{}:{remote_path}", config.target()));
    Ok(args)
}

fn scp_upload_args_with_control(
    control_dir: &Path,
    config: &SshConfig,
    host_path: &str,
    remote_path: &str,
) -> Vec<String> {
    let control = control_socket_path_in(control_dir, config, &[]);
    let mut args = Vec::new();
    #[cfg(not(windows))]
    args.extend([
        "-o".to_owned(),
        format!("ControlPath={}", control.display()),
    ]);
    let _ = &control;
    if config.port != 22 {
        args.extend(["-P".to_owned(), config.port.to_string()]);
    }
    if !config.key_path.is_empty() {
        args.extend(["-i".to_owned(), config.key_path.clone()]);
    }
    args.extend(ssh_option_args(config));
    args.push(host_path.to_owned());
    args.push(format!("{}:{remote_path}", config.target()));
    args
}

/// SSH transport used by [`FileSyncManager`]: uploads via scp, bulk upload/download via tar over
/// ssh, deletes via `rm -f`. Tests inject fake `ssh`/`scp` binaries.
pub struct SshTransport {
    config: SshConfig,
    ssh_binary: PathBuf,
    scp_binary: PathBuf,
    control_dir: PathBuf,
}

impl SshTransport {
    pub fn new(config: SshConfig, control_dir: PathBuf) -> io::Result<Self> {
        config.validate().map_err(io::Error::other)?;
        let ssh_binary = resolve_binary(
            config.ssh_binary.as_ref(),
            std::env::var("HERMES_SSH_BINARY").ok(),
            "ssh",
        )
        .ok_or_else(|| ssh_available_error("ssh"))?;
        let scp_binary = resolve_binary(
            config.scp_binary.as_ref(),
            std::env::var("HERMES_SCP_BINARY").ok(),
            "scp",
        )
        .ok_or_else(|| ssh_available_error("scp"))?;
        Ok(Self {
            config,
            ssh_binary,
            scp_binary,
            control_dir,
        })
    }

    fn ssh_args(&self, remote_command: &str) -> Vec<String> {
        let mut args = ssh_command_args_in(&self.control_dir, &self.config, &[], &[]);
        args.push(remote_command.to_owned());
        args
    }

    async fn run_ssh_checked(&self, remote_command: &str, timeout: Duration) -> io::Result<String> {
        let (code, stdout, stderr) = run_command_capture(
            &self.ssh_binary,
            &self.ssh_args(remote_command),
            timeout,
            None,
        )
        .await?;
        if code != 0 {
            let detail = stderr.trim();
            let detail = if detail.is_empty() {
                stdout.trim()
            } else {
                detail
            };
            return Err(io::Error::other(format!(
                "ssh remote command failed (rc={code}): {detail}"
            )));
        }
        Ok(stdout)
    }

    pub async fn remote_home(&self) -> String {
        match self
            .run_ssh_checked("echo $HOME", Duration::from_secs(10))
            .await
        {
            Ok(stdout) => parse_remote_home(&stdout, &self.config.user),
            Err(_) => fallback_remote_home(&self.config.user),
        }
    }

    pub async fn ensure_remote_dirs(&self) -> io::Result<String> {
        let home = self.remote_home().await;
        let base = format!("{home}/.hermes");
        let dirs = vec![
            base.clone(),
            format!("{base}/skills"),
            format!("{base}/credentials"),
            format!("{base}/cache"),
        ];
        self.run_ssh_checked(&quoted_mkdir_command(&dirs), Duration::from_secs(30))
            .await?;
        Ok(home)
    }

    pub async fn scp_upload(&self, host_path: &str, remote_path: &str) -> io::Result<()> {
        let parent = Path::new(remote_path)
            .parent()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !parent.is_empty() {
            self.run_ssh_checked(&quoted_mkdir_command(&[parent]), Duration::from_secs(10))
                .await?;
        }
        let args =
            scp_upload_args_with_control(&self.control_dir, &self.config, host_path, remote_path);
        let (code, _stdout, stderr) =
            run_command_capture(&self.scp_binary, &args, Duration::from_secs(30), None).await?;
        if code != 0 {
            return Err(io::Error::other(format!("scp failed: {}", stderr.trim())));
        }
        Ok(())
    }

    pub async fn ssh_delete(&self, remote_paths: &[String]) -> io::Result<()> {
        if remote_paths.is_empty() {
            return Ok(());
        }
        self.run_ssh_checked(&quoted_rm_command(remote_paths), Duration::from_secs(10))
            .await
            .map(|_| ())
    }

    pub async fn ssh_bulk_upload(&self, files: &[(String, String)]) -> io::Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let home = self.remote_home().await;
        let base = format!("{home}/.hermes");
        let parents = unique_parent_dirs(files);
        if !parents.is_empty() {
            self.run_ssh_checked(&quoted_mkdir_command(&parents), Duration::from_secs(30))
                .await?;
        }
        let mut staged = Vec::new();
        for (host_path, remote_path) in files {
            let Some(relative) = relative_under_base(remote_path, &base) else {
                return Err(io::Error::other(format!(
                    "remote path {remote_path:?} is not under sync base {base:?}"
                )));
            };
            if relative == "." || relative.starts_with("../") {
                return Err(io::Error::other(format!(
                    "remote path {remote_path:?} escapes sync base {base:?}"
                )));
            }
            staged.push((PathBuf::from(host_path), relative));
        }
        let archive = build_tar_archive(&staged)?;
        let remote = format!("tar xf - --no-overwrite-dir -C {}", shell_quote(&base));
        let args = self.ssh_args(&remote);
        let (code, _stdout, stderr) = run_command_capture(
            &self.ssh_binary,
            &args,
            Duration::from_secs(120),
            Some(&archive),
        )
        .await?;
        if code != 0 {
            return Err(io::Error::other(format!(
                "tar extract over SSH failed (rc={code}): {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    pub async fn ssh_bulk_download(&self, dest: &Path) -> io::Result<()> {
        let home = self.remote_home().await;
        let rel_base = format!("{home}/.hermes");
        let rel_base = rel_base.trim_start_matches('/');
        let remote = format!("tar cf - --exclude='*.sock' -C / {}", shell_quote(rel_base));
        let args = self.ssh_args(&remote);
        let (code, stderr) =
            run_command_to_file(&self.ssh_binary, &args, dest, Duration::from_secs(120)).await?;
        if code != 0 {
            let stderr = String::from_utf8_lossy(&stderr);
            let lines: Vec<&str> = stderr
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            let tolerated = code == 2
                && !lines.is_empty()
                && lines.iter().all(|line| line.ends_with(": socket ignored"));
            if !tolerated {
                return Err(io::Error::other(format!(
                    "SSH bulk download failed: {}",
                    stderr.trim()
                )));
            }
        }
        Ok(())
    }
}

#[async_trait]
impl SyncTransport for SshTransport {
    async fn upload(&self, host_path: &Path, remote_path: &str) -> io::Result<()> {
        self.scp_upload(&host_path.to_string_lossy(), remote_path)
            .await
    }

    async fn delete(&self, remote_paths: &[String]) -> io::Result<()> {
        self.ssh_delete(remote_paths).await
    }

    async fn bulk_upload(&self, files: &[(PathBuf, String)]) -> io::Result<()> {
        let pairs: Vec<(String, String)> = files
            .iter()
            .map(|(host, remote)| (host.to_string_lossy().into_owned(), remote.clone()))
            .collect();
        self.ssh_bulk_upload(&pairs).await
    }

    async fn bulk_download(&self, dest: &Path) -> io::Result<()> {
        self.ssh_bulk_download(dest).await
    }
}

async fn run_command_capture(
    binary: &Path,
    args: &[String],
    timeout: Duration,
    stdin_data: Option<&[u8]>,
) -> io::Result<(i64, String, String)> {
    let mut command = tokio::process::Command::new(binary);
    command
        .args(args)
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    if let Some(data) = stdin_data
        && let Some(mut stdin) = child.stdin.take()
    {
        let data = data.to_vec();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(&data).await;
            let _ = stdin.shutdown().await;
        });
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_reader = tokio::spawn(async move {
        let mut bytes = Vec::new();
        if let Some(mut stream) = stdout {
            let _ = stream.read_to_end(&mut bytes).await;
        }
        bytes
    });
    let err_reader = tokio::spawn(async move {
        let mut bytes = Vec::new();
        if let Some(mut stream) = stderr {
            let _ = stream.read_to_end(&mut bytes).await;
        }
        bytes
    });
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => status?,
        Err(_) => {
            let _ = child.kill().await;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ssh command timed out",
            ));
        }
    };
    let stdout = out_reader.await.unwrap_or_default();
    let stderr = err_reader.await.unwrap_or_default();
    Ok((
        exit_code(status),
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    ))
}

async fn run_command_to_file(
    binary: &Path,
    args: &[String],
    dest: &Path,
    timeout: Duration,
) -> io::Result<(i64, Vec<u8>)> {
    let mut command = tokio::process::Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("ssh stdout missing"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("ssh stderr missing"))?;
    let mut output = std::fs::File::create(dest)?;
    let write = tokio::spawn(async move {
        use std::io::Write;
        let mut buffer = vec![0u8; 65536];
        loop {
            match stdout.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if output.write_all(&buffer[..count]).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let error_reader = tokio::spawn(async move {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes).await;
        bytes
    });
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => status?,
        Err(_) => {
            let _ = child.kill().await;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ssh bulk download timed out",
            ));
        }
    };
    let _ = write.await;
    let stderr = error_reader.await.unwrap_or_default();
    Ok((exit_code(status), stderr))
}

#[derive(Clone, Debug)]
struct ProfileSyncConfig {
    profile: PathBuf,
    credential_files: Vec<String>,
    max_bytes: u64,
}

pub struct SshBackend {
    config: SshConfig,
    control: Mutex<Option<ControlSocketDir>>,
    remote_home: Mutex<Option<String>>,
    sync_manager: Mutex<Option<Arc<FileSyncManager>>>,
    profile_sync: Mutex<Option<ProfileSyncConfig>>,
    sync_lock: tokio::sync::Mutex<()>,
}

impl SshBackend {
    pub fn new(config: SshConfig) -> Self {
        Self {
            config,
            control: Mutex::new(None),
            remote_home: Mutex::new(None),
            sync_manager: Mutex::new(None),
            profile_sync: Mutex::new(None),
            sync_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Auto-sync profile skills, credential files and cache dirs under the detected remote
    /// `~/.hermes` tree before commands and pull changed remote files back on cleanup.
    pub fn with_profile_sync(
        self,
        profile: PathBuf,
        credential_files: Vec<String>,
        max_bytes: u64,
    ) -> Self {
        if let Ok(mut guard) = self.profile_sync.lock() {
            *guard = Some(ProfileSyncConfig {
                profile,
                credential_files,
                max_bytes,
            });
        }
        self
    }

    pub fn config(&self) -> &SshConfig {
        &self.config
    }

    pub fn check_requirements(&self) -> Result<(), ExecError> {
        self.config.validate()?;
        self.config.ssh_binary().map_err(requirement_error)?;
        self.config.scp_binary().map_err(requirement_error)?;
        Ok(())
    }

    fn control_dir(&self) -> io::Result<ControlSocketDir> {
        if let Ok(guard) = self.control.lock()
            && let Some(dir) = guard.as_ref()
        {
            return Ok(dir.clone());
        }
        let opened = open_control_dir(&self.config)?;
        if let Ok(mut guard) = self.control.lock() {
            *guard = Some(opened.clone());
        }
        Ok(opened)
    }

    fn ssh_command(&self, spec: &CommandSpec) -> io::Result<tokio::process::Command> {
        let control = self.control_dir()?;
        ssh_command(&self.config, &control.path, spec)
    }

    /// Inject the file sync manager whose pre-command sync and teardown sync-back run around
    /// remote execution (`_before_execute` / `cleanup`).
    pub fn set_sync_manager(&self, manager: Arc<FileSyncManager>) {
        if let Ok(mut guard) = self.sync_manager.lock() {
            *guard = Some(manager);
        }
    }

    pub fn sync_manager(&self) -> Option<Arc<FileSyncManager>> {
        self.sync_manager
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Build an SSH sync transport bound to this backend's control directory.
    pub fn sync_transport(&self) -> io::Result<Arc<dyn SyncTransport>> {
        let control = self.control_dir()?;
        Ok(Arc::new(SshTransport::new(
            self.config.clone(),
            control.path,
        )?))
    }

    /// Detect (and cache) the remote user's home directory over SSH.
    pub async fn remote_home(&self) -> String {
        if let Ok(guard) = self.remote_home.lock()
            && let Some(home) = guard.as_ref()
        {
            return home.clone();
        }
        let control = match self.control_dir() {
            Ok(control) => control,
            Err(_) => return fallback_remote_home(&self.config.user),
        };
        let transport = match SshTransport::new(self.config.clone(), control.path) {
            Ok(transport) => transport,
            Err(_) => return fallback_remote_home(&self.config.user),
        };
        let home = transport.remote_home().await;
        if let Ok(mut guard) = self.remote_home.lock() {
            *guard = Some(home.clone());
        }
        home
    }

    pub async fn ensure_remote_dirs(&self) -> io::Result<String> {
        let control = self.control_dir()?;
        let transport = SshTransport::new(self.config.clone(), control.path)?;
        transport.ensure_remote_dirs().await
    }

    pub async fn scp_upload(&self, host_path: &str, remote_path: &str) -> io::Result<()> {
        let control = self.control_dir()?;
        let transport = SshTransport::new(self.config.clone(), control.path)?;
        transport.scp_upload(host_path, remote_path).await
    }

    pub async fn ssh_bulk_upload(&self, files: &[(String, String)]) -> io::Result<()> {
        let control = self.control_dir()?;
        let transport = SshTransport::new(self.config.clone(), control.path)?;
        transport.ssh_bulk_upload(files).await
    }

    pub async fn ssh_bulk_download(&self, dest: &Path) -> io::Result<()> {
        let control = self.control_dir()?;
        let transport = SshTransport::new(self.config.clone(), control.path)?;
        transport.ssh_bulk_download(dest).await
    }

    pub async fn ssh_delete(&self, remote_paths: &[String]) -> io::Result<()> {
        let control = self.control_dir()?;
        let transport = SshTransport::new(self.config.clone(), control.path)?;
        transport.ssh_delete(remote_paths).await
    }

    /// Build a [`FileSyncManager`] for host->remote state files under the detected remote home.
    pub async fn file_sync_manager(
        &self,
        get_files: impl Fn() -> Vec<(String, String)> + Send + Sync + 'static,
    ) -> io::Result<Arc<FileSyncManager>> {
        let transport = self.sync_transport()?;
        Ok(Arc::new(
            FileSyncManager::new(get_files, transport)
                .with_max_bytes(self.config.sync_back_max_bytes),
        ))
    }

    async fn ensure_profile_sync(&self) -> Option<Arc<FileSyncManager>> {
        if let Some(manager) = self.sync_manager() {
            return Some(manager);
        }
        let config = self
            .profile_sync
            .lock()
            .ok()
            .and_then(|guard| guard.clone())?;
        let _guard = self.sync_lock.lock().await;
        if let Some(manager) = self.sync_manager() {
            return Some(manager);
        }
        let home = match self.ensure_remote_dirs().await {
            Ok(home) => home,
            Err(_) => self.remote_home().await,
        };
        let remote_base = format!("{}/.hermes", home.trim_end_matches('/'));
        let Ok(transport) = self.sync_transport() else {
            return None;
        };
        let plan = crate::remote::profile_sync::profile_sync_plan(
            &config.profile,
            &remote_base,
            &config.credential_files,
            crate::remote::profile_sync::now_secs(),
        );
        let profile = config.profile.clone();
        let credentials = config.credential_files.clone();
        let base = remote_base.clone();
        let mut manager = FileSyncManager::new(
            move || {
                crate::remote::profile_sync::profile_sync_plan(
                    &profile,
                    &base,
                    &credentials,
                    crate::remote::profile_sync::now_secs(),
                )
                .files
            },
            transport,
        )
        .with_max_bytes(config.max_bytes);
        manager.set_upload_only_host_paths(plan.upload_only);
        let manager = Arc::new(manager);
        self.set_sync_manager(Arc::clone(&manager));
        Some(manager)
    }

    async fn close_master(&self, socket: &Path) {
        let Ok(binary) = self.config.ssh_binary() else {
            return;
        };
        let args = ssh_close_master_args(&self.config, socket);
        let Ok(mut command) = tokio::process::Command::new(binary)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            return;
        };
        let _ = tokio::time::timeout(Duration::from_secs(5), command.wait()).await;
    }

    /// Close every ControlMaster socket for this target and drop a private fallback directory.
    pub async fn close_control_masters(&self) {
        let control = self.control.lock().ok().and_then(|guard| guard.clone());
        let Some(control) = control else {
            return;
        };
        for socket in control_sockets_in(&control.path, &self.config) {
            self.close_master(&socket).await;
            let _ = fs::remove_file(&socket);
        }
        if control.owned {
            let _ = fs::remove_dir_all(&control.path);
        }
    }
}

fn requirement_error(error: io::Error) -> ExecError {
    if let Some(inner) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ExecError>())
    {
        return inner.clone();
    }
    ExecError::Unavailable {
        reason: error.to_string(),
        hint: String::new(),
    }
}

#[async_trait]
impl ExecBackend for SshBackend {
    fn name(&self) -> &'static str {
        "ssh"
    }

    async fn run(&self, spec: &CommandSpec) -> io::Result<RawOutcome> {
        if let Some(manager) = self.ensure_profile_sync().await {
            // Rate-limited internally; failures roll back and never block the command.
            let _ = manager.sync(false).await;
        }
        let mut child = self.ssh_command(spec)?.spawn()?;
        let group = GroupKill(child.id());
        let writer = match (spec.stdin_data.clone(), child.stdin.take()) {
            (Some(data), Some(mut stdin)) => Some(tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(data.as_bytes()).await;
                let _ = stdin.shutdown().await;
            })),
            _ => None,
        };
        let collector = std::sync::Arc::new(std::sync::Mutex::new(Collector::with_spill(
            spec.spill_path.clone(),
        )));
        let mut readers = Vec::new();
        if let Some(mut stdout) = child.stdout.take() {
            let collector = std::sync::Arc::clone(&collector);
            readers.push(tokio::spawn(async move {
                let mut buffer = vec![0u8; 8192];
                loop {
                    match stdout.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            if let Ok(mut collector) = collector.lock() {
                                collector.push(&buffer[..count]);
                            }
                        }
                    }
                }
            }));
        }
        if let Some(mut stderr) = child.stderr.take() {
            let collector = std::sync::Arc::clone(&collector);
            readers.push(tokio::spawn(async move {
                let mut buffer = vec![0u8; 8192];
                loop {
                    match stderr.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            if let Ok(mut collector) = collector.lock() {
                                collector.push(&buffer[..count]);
                            }
                        }
                    }
                }
            }));
        }
        let waited = tokio::time::timeout(Duration::from_secs(spec.timeout), child.wait()).await;
        let (exit, suffix) = match waited {
            Ok(status) => (exit_code(status?), String::new()),
            Err(_) => {
                group.kill();
                let _ = child.wait().await;
                (
                    124,
                    format!("\n[Command timed out after {}s]", spec.timeout),
                )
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

    fn spawn(&self, spec: &CommandSpec) -> io::Result<Spawned> {
        let mut command = self.ssh_command(spec)?;
        let mut child = command.spawn()?;
        let pid = child.id().unwrap_or(0);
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
        signal_local(pid, signal);
    }

    fn map_cwd(&self, host: &Path) -> PathBuf {
        let subprocess_home = std::env::var_os("HERMES_HOME")
            .map(PathBuf::from)
            .map(|home| home.join("home"));
        let real_home = std::env::var_os("HOME").map(PathBuf::from);
        let coerced = coerce_ssh_remote_cwd(
            &host.display().to_string(),
            "ssh",
            subprocess_home.as_deref(),
            real_home.as_deref(),
        );
        PathBuf::from(coerced)
    }

    fn initial_cwd(&self) -> Option<PathBuf> {
        let cwd = self.config.cwd.trim();
        if cwd.is_empty() {
            Some(PathBuf::from("~"))
        } else {
            Some(PathBuf::from(cwd))
        }
    }

    async fn cleanup(&self) {
        if let Some(manager) = self.sync_manager() {
            let _ = manager.sync_back().await;
        }
        self.close_control_masters().await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn config() -> SshConfig {
        SshConfig {
            host: "box.example".into(),
            user: "dev".into(),
            port: 2222,
            key_path: "/keys/id".into(),
            cwd: "~".into(),
            persistent: true,
            ssh_binary: None,
            scp_binary: None,
            control_dir: Some(PathBuf::from("/tmp/hermes-ssh-test")),
            ..SshConfig::default()
        }
    }

    #[test]
    fn command_args_match_upstream_flags_and_shape() {
        let args = ssh_command_args(&config(), &["TOKEN".into(), "A".into()], &[]);
        let joined = args.join(" ");
        assert!(joined.contains("-o ControlMaster=auto"), "{joined}");
        assert!(joined.contains("-o ControlPersist=300"), "{joined}");
        assert!(joined.contains("-o BatchMode=yes"), "{joined}");
        assert!(
            joined.contains("-o StrictHostKeyChecking=accept-new"),
            "{joined}"
        );
        assert!(joined.contains("-o SendEnv=A -o SendEnv=TOKEN"), "{joined}");
        assert!(joined.contains("-p 2222"), "{joined}");
        assert!(joined.contains("-i /keys/id"), "{joined}");
        assert!(args.iter().any(|arg| arg == "dev@box.example"));
        let socket = control_socket_path(&config(), &[]);
        assert!(socket.to_string_lossy().contains("hermes-ssh-test"));
        assert!(socket.to_string_lossy().ends_with(".sock"));
        // SendEnv variants get a distinct socket prefix sibling.
        let variant = control_socket_path(&config(), &["TOKEN".into()]);
        assert_ne!(socket, variant);
        assert_eq!(socket.parent(), variant.parent());
        // Default port/key flags are omitted.
        let mut plain = config();
        plain.port = 22;
        plain.key_path.clear();
        let args = ssh_command_args(&plain, &[], &[]);
        assert!(!args.contains(&"-p".to_owned()));
        assert!(!args.contains(&"-i".to_owned()));

        // Agent/extra options apply to ssh and scp argument vectors.
        let mut opted = config();
        opted.identity_agent = "/run/ssh-agent.sock".into();
        opted.extra_options = vec![
            "ServerAliveInterval=30".into(),
            "UserKnownHostsFile=/dev/null".into(),
        ];
        let args = ssh_command_args(&opted, &[], &[]);
        let joined = args.join(" ");
        assert!(
            joined.contains("-o IdentityAgent=/run/ssh-agent.sock"),
            "{joined}"
        );
        assert!(joined.contains("-o ServerAliveInterval=30"), "{joined}");
        assert!(
            joined.contains("-o UserKnownHostsFile=/dev/null"),
            "{joined}"
        );
        let scp = scp_upload_args_with_control(Path::new("/tmp"), &opted, "/h/a", "/r/a");
        let joined = scp.join(" ");
        assert!(
            joined.contains("-o IdentityAgent=/run/ssh-agent.sock"),
            "{joined}"
        );
        assert!(joined.contains("-o ServerAliveInterval=30"), "{joined}");
    }

    #[test]
    fn initial_remote_cwd_comes_from_config() {
        let backend = SshBackend::new(config());
        assert_eq!(backend.initial_cwd(), Some(PathBuf::from("~")));
        let mut remote = config();
        remote.cwd = "/srv/app".into();
        assert_eq!(
            SshBackend::new(remote).initial_cwd(),
            Some(PathBuf::from("/srv/app"))
        );
    }

    #[test]
    fn cwd_coercion_rewrites_subprocess_home_only_for_ssh() {
        let home = Path::new("/opt/data/home");
        let real = Path::new("/root");
        assert_eq!(
            coerce_ssh_remote_cwd("/opt/data/home/work", "ssh", Some(home), Some(real)),
            "~/work"
        );
        assert_eq!(
            coerce_ssh_remote_cwd("/opt/data/home", "ssh", Some(home), Some(real)),
            "~"
        );
        assert_eq!(
            coerce_ssh_remote_cwd("/srv/app", "ssh", Some(home), Some(real)),
            "/srv/app"
        );
        assert_eq!(
            coerce_ssh_remote_cwd("~/.config", "ssh", Some(home), Some(real)),
            "~/.config"
        );
        assert_eq!(
            coerce_ssh_remote_cwd("/opt/data/home/work", "docker", Some(home), Some(real)),
            "/opt/data/home/work"
        );
        // When the subprocess home IS the real home, remote matching paths are left alone.
        assert_eq!(
            coerce_ssh_remote_cwd("/root/work", "ssh", Some(real), Some(real)),
            "/root/work"
        );
    }

    #[test]
    fn unconfigured_ssh_reports_requirement_error() {
        let mut broken = config();
        broken.host.clear();
        let error = broken.validate().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("SSH host and user are not configured")
        );
    }

    #[tokio::test]
    async fn fake_ssh_cli_executes_remote_command_and_forwards_env() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let fake = dir.path().join("fake-ssh");
        let script = format!(
            "#!/bin/sh\n{{ printf 'CALL'; for a in \"$@\"; do printf '\\0%s' \"$a\"; done; printf '\\n'; }} >> '{}'\nfor last; do :; done\nexec bash -c \"$last\"\n",
            log.display()
        );
        std::fs::write(&fake, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = config();
        cfg.ssh_binary = Some(fake);
        cfg.cwd = dir.path().to_string_lossy().into_owned();
        let backend = SshBackend::new(cfg);
        let outcome = backend
            .run(&CommandSpec {
                command: "printf '%s:%s' \"$FROM_SSH\" \"$PWD\"".to_owned(),
                cwd: PathBuf::from(&backend.config().cwd),
                env: vec![("FROM_SSH".into(), "sent".into())],
                timeout: 5,
                ..CommandSpec::default()
            })
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, 0);
        let cwd_output = outcome.output.strip_prefix("sent:").unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        assert_eq!(std::fs::canonicalize(cwd_output).unwrap(), canonical);
        let logged = std::fs::read_to_string(log).unwrap();
        assert!(logged.contains("dev@box.example"), "{logged}");
        assert!(logged.contains("SendEnv=FROM_SSH"), "{logged}");
        assert!(
            logged.contains("StrictHostKeyChecking=accept-new"),
            "{logged}"
        );
    }

    #[tokio::test]
    async fn missing_ssh_binary_is_unavailable_error() {
        let mut cfg = config();
        cfg.ssh_binary = Some(PathBuf::from("/nonexistent/ssh-binary"));
        let backend = SshBackend::new(cfg);
        let error = backend
            .run(&CommandSpec {
                command: "true".into(),
                cwd: PathBuf::from("/"),
                timeout: 1,
                ..CommandSpec::default()
            })
            .await
            .unwrap_err();
        let inner = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<ExecError>());
        assert!(
            matches!(inner, Some(ExecError::Unavailable { .. })),
            "{error}"
        );
    }

    fn short_tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("hssh-test-")
            .tempdir_in("/tmp")
            .unwrap()
    }

    #[test]
    fn control_dir_skips_squatted_names_and_falls_back_private() {
        let root = short_tempdir();
        let uid = rustix::process::geteuid().as_raw();
        let victim = root.path().join("victim");
        fs::create_dir(&victim).unwrap();
        let squatted = root.path().join(format!("hermes-ssh-{uid}"));
        std::os::unix::fs::symlink(&victim, &squatted).unwrap();
        let resolved = resolve_control_dir_with(None, &[root.path().to_path_buf()], uid).unwrap();
        assert!(resolved.owned, "{resolved:?}");
        assert_ne!(resolved.path, squatted);
        assert!(resolved.path.starts_with(root.path()));
        assert!(resolved.path.as_os_str().len() <= CONTROL_DIR_MAX_BYTES);
        assert!(is_private_owned_dir(&resolved.path));
        assert_eq!(fs::read_dir(&victim).unwrap().count(), 0);
        fs::remove_dir_all(&resolved.path).unwrap();

        fs::remove_file(&squatted).unwrap();
        fs::create_dir(&squatted).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&squatted, fs::Permissions::from_mode(0o700)).unwrap();
        let reused = resolve_control_dir_with(None, &[root.path().to_path_buf()], uid).unwrap();
        assert!(!reused.owned);
        assert_eq!(reused.path, squatted);
    }

    #[test]
    fn control_dir_prefers_private_runtime_dir_and_skips_long_roots() {
        let runtime = short_tempdir();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let root = short_tempdir();
        let uid = rustix::process::geteuid().as_raw();
        let deep = root
            .path()
            .join("x".repeat(80))
            .join("hermes-ssh-root-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx");
        fs::create_dir_all(&deep).unwrap();
        let resolved = resolve_control_dir_with(
            Some(runtime.path()),
            &[deep.clone(), root.path().to_path_buf()],
            uid,
        )
        .unwrap();
        assert_eq!(resolved.path, runtime.path().join("hermes-ssh"));
        assert!(!resolved.owned);
        assert!(is_private_owned_dir(&resolved.path));
        assert!(resolved.path.as_os_str().len() <= CONTROL_DIR_MAX_BYTES);

        // A world-readable XDG_RUNTIME_DIR is ignored; the short root is used instead.
        let public_runtime = short_tempdir();
        fs::set_permissions(public_runtime.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let resolved = resolve_control_dir_with(
            Some(public_runtime.path()),
            &[root.path().to_path_buf()],
            uid,
        )
        .unwrap();
        assert_ne!(resolved.path, public_runtime.path().join("hermes-ssh"));
        assert!(resolved.path.starts_with(root.path()));
    }

    #[tokio::test]
    async fn cleanup_closes_control_master_sockets_and_removes_them() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let fake = dir.path().join("fake-ssh");
        let script = format!(
            "#!/bin/sh\n{{ printf 'CALL'; for a in \"$@\"; do printf '\\0%s' \"$a\"; done; printf '\\n'; }} >> '{}'\ncase \" $* \" in *\" -O exit \"*) exit 0;; esac\nfor last; do :; done\nexec bash -c \"$last\"\n",
            log.display()
        );
        fs::write(&fake, script).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let control = dir.path().join("control");
        let mut cfg = config();
        cfg.ssh_binary = Some(fake);
        cfg.control_dir = Some(control.clone());
        cfg.cwd = dir.path().to_string_lossy().into_owned();
        let backend = SshBackend::new(cfg.clone());
        let outcome = backend
            .run(&CommandSpec {
                command: "echo ok".into(),
                cwd: PathBuf::from(&cfg.cwd),
                timeout: 5,
                env: vec![("TOKEN".into(), "x".into())],
                ..CommandSpec::default()
            })
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, 0);
        let plain = control_socket_path(&cfg, &[]);
        let sibling = control_socket_path(&cfg, &["TOKEN".into()]);
        fs::write(&plain, "").unwrap();
        fs::write(&sibling, "").unwrap();
        backend.cleanup().await;
        assert!(!plain.exists(), "plain socket removed");
        assert!(!sibling.exists(), "SendEnv sibling socket removed");
        assert!(control.is_dir(), "shared control dir is kept");
        let logged = fs::read_to_string(&log).unwrap();
        assert_eq!(logged.matches("-O\0exit").count(), 2, "{logged}");
        assert!(logged.contains("dev@box.example"), "{logged}");
    }

    fn write_fake_cli(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test]
    async fn fake_ssh_cli_detects_home_runs_scp_tar_sync_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let ssh_log = dir.path().join("ssh.log");
        let scp_log = dir.path().join("scp.log");
        let uploaded_tar = dir.path().join("uploaded.tar");
        let download_tar = dir.path().join("download.tar");
        let download_stage = dir.path().join("stage");
        fs::create_dir_all(download_stage.join("home/alice/.hermes")).unwrap();
        fs::write(
            download_stage.join("home/alice/.hermes/remote.txt"),
            "from-remote",
        )
        .unwrap();
        let bytes = build_tar_archive(&[(
            download_stage.join("home/alice/.hermes/remote.txt"),
            "home/alice/.hermes/remote.txt".to_owned(),
        )])
        .unwrap();
        fs::write(&download_tar, bytes).unwrap();
        let fake_ssh = dir.path().join("fake-ssh");
        write_fake_cli(
            &fake_ssh,
            &format!(
                "#!/bin/sh\n{{ printf 'CALL'; for a in \"$@\"; do printf '\\0%s' \"$a\"; done; printf '\\n'; }} >> '{log}'\ncase \" $* \" in *' -O exit '*) exit 0;; esac\nlast=\"\"; for a in \"$@\"; do last=\"$a\"; done\ncase \"$last\" in\n  'echo $HOME') echo /home/alice ;;\n  'mkdir -p '*|'rm -f '*) exit 0 ;;\n  'tar xf -'*) cat > '{uploaded}' ;;\n  'tar cf -'*) cat '{download}'; echo 'tar: home/alice/.hermes/gateway.sock: socket ignored' >&2; exit 2 ;;\n  *) exit 1 ;;\nesac\n",
                log = ssh_log.display(),
                uploaded = uploaded_tar.display(),
                download = download_tar.display(),
            ),
        );
        let fake_scp = dir.path().join("fake-scp");
        write_fake_cli(
            &fake_scp,
            &format!(
                "#!/bin/sh\n{{ printf 'CALL'; for a in \"$@\"; do printf '\\0%s' \"$a\"; done; printf '\\n'; }} >> '{log}'\nexit 0\n",
                log = scp_log.display()
            ),
        );
        let mut cfg = config();
        cfg.ssh_binary = Some(fake_ssh);
        cfg.scp_binary = Some(fake_scp);
        cfg.control_dir = Some(dir.path().join("control"));
        let backend = SshBackend::new(cfg);
        assert_eq!(backend.remote_home().await, "/home/alice");
        assert_eq!(backend.ensure_remote_dirs().await.unwrap(), "/home/alice");
        let source = dir.path().join("local.txt");
        fs::write(&source, "hello").unwrap();
        backend
            .scp_upload(
                &source.to_string_lossy(),
                "/home/alice/.hermes/skills/local.txt",
            )
            .await
            .unwrap();
        let scp_called = fs::read_to_string(&scp_log).unwrap();
        assert!(
            scp_called.contains("/home/alice/.hermes/skills/local.txt"),
            "{scp_called}"
        );
        assert!(scp_called.contains("dev@box.example"), "{scp_called}");

        backend
            .ssh_bulk_upload(&[(
                source.to_string_lossy().into_owned(),
                "/home/alice/.hermes/skills/a.txt".to_owned(),
            )])
            .await
            .unwrap();
        let staged = dir.path().join("extracted");
        fs::create_dir_all(&staged).unwrap();
        crate::remote::ssh_sync::extract_tar_safely(&uploaded_tar, &staged).unwrap();
        assert_eq!(
            fs::read_to_string(staged.join("skills/a.txt")).unwrap(),
            "hello"
        );
        // Escaping the sync base is refused before invoking ssh.
        assert!(
            backend
                .ssh_bulk_upload(&[(
                    source.to_string_lossy().into_owned(),
                    "/tmp/escape.txt".to_owned()
                )])
                .await
                .is_err()
        );

        let dest = dir.path().join("download-output.tar");
        backend.ssh_bulk_download(&dest).await.unwrap();
        assert!(dest.exists());
        backend
            .ssh_delete(&["/home/alice/.hermes/skills/a.txt".to_owned()])
            .await
            .unwrap();
        let ssh_calls = fs::read_to_string(&ssh_log).unwrap();
        assert!(
            ssh_calls.contains("rm -f /home/alice/.hermes/skills/a.txt"),
            "{ssh_calls}"
        );
        assert!(
            ssh_calls.contains("tar cf - --exclude='*.sock'"),
            "{ssh_calls}"
        );
        assert!(ssh_calls.contains("echo $HOME"), "{ssh_calls}");
    }

    #[tokio::test]
    async fn remote_home_falls_back_when_probe_fails() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake-ssh-fail");
        write_fake_cli(&fake, "#!/bin/sh\nexit 1\n");
        let mut cfg = config();
        cfg.ssh_binary = Some(fake.clone());
        cfg.control_dir = Some(dir.path().join("control"));
        let backend = SshBackend::new(cfg.clone());
        assert_eq!(backend.remote_home().await, "/home/dev");
        cfg.user = "root".to_owned();
        let root_backend = SshBackend::new(cfg);
        assert_eq!(root_backend.remote_home().await, "/root");
    }

    #[tokio::test]
    async fn profile_sync_uploads_skills_and_credentials_under_remote_home() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir_all(profile.join("skills/demo")).unwrap();
        fs::write(profile.join("skills/demo/SKILL.md"), "# demo skill").unwrap();
        fs::write(profile.join("oauth.json"), "{\"token\":\"synth\"}").unwrap();
        let uploaded = dir.path().join("uploaded.tar");
        let log = dir.path().join("ssh.log");
        let fake_ssh = dir.path().join("fake-ssh-sync");
        write_fake_cli(
            &fake_ssh,
            &format!(
                "#!/bin/sh\n{{ printf 'CALL'; for a in \"$@\"; do printf '\\0%s' \"$a\"; done; printf '\\n'; }} >> '{log}'\nlast=\"\"; for a in \"$@\"; do last=\"$a\"; done\ncase \"$last\" in\n  'echo $HOME') echo /home/alice ;;\n  'mkdir -p '*|'rm -f '*) exit 0 ;;\n  'tar xf -'*) cat > '{uploaded}' ;;\n  *) exec bash -c \"$last\" ;;\nesac\n",
                log = log.display(),
                uploaded = uploaded.display(),
            ),
        );
        let mut cfg = config();
        cfg.ssh_binary = Some(fake_ssh);
        cfg.control_dir = Some(dir.path().join("control"));
        cfg.cwd = dir.path().to_string_lossy().into_owned();
        let backend = SshBackend::new(cfg).with_profile_sync(
            profile.clone(),
            vec!["oauth.json".to_owned()],
            1024 * 1024,
        );
        let outcome = backend
            .run(&CommandSpec {
                command: "echo synced".into(),
                cwd: PathBuf::from(dir.path()),
                timeout: 5,
                ..CommandSpec::default()
            })
            .await
            .unwrap();
        assert_eq!(outcome.exit_code, 0, "{outcome:?}");
        let stage = dir.path().join("extract");
        fs::create_dir_all(&stage).unwrap();
        crate::remote::ssh_sync::extract_tar_safely(&uploaded, &stage).unwrap();
        assert_eq!(
            fs::read_to_string(stage.join("skills/demo/SKILL.md")).unwrap(),
            "# demo skill"
        );
        assert_eq!(
            fs::read_to_string(stage.join("oauth.json")).unwrap(),
            "{\"token\":\"synth\"}"
        );
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("echo $HOME"), "{calls}");
        assert!(calls.contains("mkdir -p /home/alice/.hermes"), "{calls}");
        assert!(calls.contains("tar xf - --no-overwrite-dir"), "{calls}");
    }

    #[tokio::test]
    async fn probe_connection_reports_timeout_with_retry_hint() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake-ssh-timeout");
        fs::write(&fake, "#!/bin/sh\nexit 124\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut cfg = config();
        cfg.ssh_binary = Some(fake);
        cfg.control_dir = Some(dir.path().join("control"));
        let error = probe_connection(&cfg).await.unwrap_err();
        let ExecError::Unavailable { reason, hint } = error else {
            panic!("expected unavailable error");
        };
        assert!(
            reason.contains("SSH connection to dev@box.example timed out"),
            "{reason}"
        );
        assert!(hint.contains("reachable on port 2222"), "{hint}");
        assert!(hint.contains("sshd is running"), "{hint}");
    }
}

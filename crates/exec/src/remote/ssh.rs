//! The `ssh` backend (upstream `terminal_backends/ssh.py`): spawn-per-call remote shell over the
//! OpenSSH CLI with ControlMaster connection reuse, optional scp/sftp file sync, and cwd coercion.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::backend::{CommandSpec, ExecBackend, ExecError, RawOutcome, Signal, Spawned};
use crate::capture::Collector;
use crate::shell_state::shell_quote;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshConfig {
    pub host: String,
    pub user: String,
    pub port: u16,
    pub key_path: String,
    pub cwd: String,
    pub persistent: bool,
    pub ssh_binary: Option<PathBuf>,
    pub scp_binary: Option<PathBuf>,
    /// Override for the ControlMaster socket dir (tests use a temp dir).
    pub control_dir: Option<PathBuf>,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            user: String::new(),
            port: 22,
            key_path: String::new(),
            cwd: "~".to_owned(),
            persistent: true,
            ssh_binary: None,
            scp_binary: None,
            control_dir: None,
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

/// Deterministic ControlMaster socket path: short enough for macOS's 104-byte `sun_path` limit
/// and stable across reconnects.
pub fn control_socket_path(config: &SshConfig, send_env: &[String]) -> PathBuf {
    let dir = config
        .control_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("hermes-ssh"));
    let key = format!("{}@{}:{}", config.user, config.host, config.port);
    let target = sha256_prefix(&key, 16);
    if send_env.is_empty() {
        dir.join(format!("{target}.sock"))
    } else {
        let names = sha256_prefix(&send_env.join(" "), 8);
        dir.join(format!("{}{}.sock", &target[..8], names))
    }
}

/// The OpenSSH argument vector (`ssh` executable excluded), mirroring upstream `_build_ssh_command`.
pub fn ssh_command_args(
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
        let socket = control_socket_path(config, &send_env);
        args.extend([
            "-o".to_owned(),
            format!("ControlPath={}", socket.display()),
            "-o".to_owned(),
            "ControlMaster=auto".to_owned(),
            "-o".to_owned(),
            "ControlPersist=300".to_owned(),
        ]);
    }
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
    args.extend(extra_args.iter().cloned());
    args.push(config.target());
    args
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

fn ssh_command(config: &SshConfig, spec: &CommandSpec) -> io::Result<tokio::process::Command> {
    config.validate().map_err(io::Error::other)?;
    let binary = config.ssh_binary()?;
    let send_env: Vec<String> = spec.env.iter().map(|(key, _)| key.clone()).collect();
    let script = remote_script(spec, &remote_cwd(config, spec));
    let mut args = ssh_command_args(config, &send_env, &[]);
    args.push(script);
    let mut command = tokio::process::Command::new(binary);
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    if !spec.env.is_empty() {
        command.envs(spec.env.iter().map(|(key, value)| (key, value)));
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
    let outcome = backend
        .run(&spec)
        .await
        .map_err(|error| match error.downcast::<ExecError>() {
            Ok(error) => error,
            Err(error) => ExecError::Unavailable {
                reason: format!("SSH connection failed: {error}"),
                hint: format!(
                    "Check that {} is up, sshd is running on port {}, and {} can log in with the configured key, then retry — the connection is re-established automatically.",
                    config.host, config.port, config.user
                ),
            },
        })?;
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
    args.push(host_path.to_owned());
    args.push(format!("{}:{remote_path}", config.target()));
    Ok(args)
}

pub struct SshBackend {
    config: SshConfig,
}

impl SshBackend {
    pub fn new(config: SshConfig) -> Self {
        Self { config }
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
        let mut child = ssh_command(&self.config, spec)?.spawn()?;
        let group = GroupKill(child.id());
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
        let mut command = ssh_command(&self.config, spec)?;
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
        let coerced = coerce_ssh_remote_cwd(
            &host.display().to_string(),
            "ssh",
            std::env::var_os("HOME").map(PathBuf::from).as_deref(),
            std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        );
        PathBuf::from(coerced)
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
}

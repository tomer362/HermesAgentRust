//! cua-driver daemon + macOS CuaDriver.app launch seams (upstream
//! `tools/computer_use/cua_backend_daemon.py` and `cua_backend.py` daemon status).
//!
//! Bounded, deterministic contracts for the private embedded daemon: serve-argument
//! construction, LaunchServices attribution via `CuaDriver.app`, strict code-signature
//! identity validation, and `cua-driver status` socket liveness probes. Spawning the daemon is
//! left to hosts; every external probe goes through the injectable [`DriverRunner`].

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::computer_use::driver::{CUA_DRIVER_BUNDLE_ID, DriverRunner, sanitized_cua_env};

pub const CUA_DRIVER_TEAM_IDS: [&str; 2] = ["4YEC26S9KF", "YCK386LBJ7"];

/// Resolve the `CuaDriver.app` bundle carrying `driver_cmd` (derived from the resolved binary
/// path only — no `/Applications` fallback that could be a different install).
pub fn resolve_cua_driver_app_path(driver_cmd: &str) -> Option<PathBuf> {
    let resolved = std::fs::canonicalize(driver_cmd).unwrap_or_else(|_| PathBuf::from(driver_cmd));
    let text = resolved.to_string_lossy();
    // Normalize separators only for matching; slice the original string so the returned bundle
    // keeps the platform's native (and Windows verbatim) path spelling.
    let normalized = text.replace('\\', "/");
    let start = normalized.find(".app/Contents/MacOS/")?;
    let bundle = PathBuf::from(&text[..start + ".app".len()]);
    let executable = bundle.join("Contents/MacOS/cua-driver");
    is_executable(&executable).then_some(bundle)
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SignatureFields {
    pub identifier: String,
    pub team_identifier: String,
}

/// Parse `codesign -dv` stderr lines (`Key=value`; the first occurrence of a key wins).
pub fn parse_codesign_output(output: &str) -> SignatureFields {
    let mut fields = SignatureFields::default();
    let mut saw_identifier = false;
    let mut saw_team = false;
    for line in output.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim().to_owned();
        if key == "Identifier" && !saw_identifier {
            fields.identifier = value;
            saw_identifier = true;
        } else if key == "TeamIdentifier" && !saw_team {
            fields.team_identifier = value;
            saw_team = true;
        }
    }
    fields
}

/// Validate parsed code-signature fields for the private daemon launch. Fails closed unless the
/// identifier is exactly `com.trycua.driver` and the team identifier is an official team, or an
/// unsigned/ad-hoc build is explicitly allowed via `computer_use.allow_unsigned_driver`.
pub fn validate_cua_driver_signature(
    fields: &SignatureFields,
    allow_unsigned_driver: bool,
) -> Result<(), String> {
    if fields.identifier != CUA_DRIVER_BUNDLE_ID {
        return Err(format!(
            "CuaDriver.app has identifier {:?}, expected {:?}; refusing to launch it.",
            fields.identifier, CUA_DRIVER_BUNDLE_ID
        ));
    }
    let team = fields.team_identifier.as_str();
    if CUA_DRIVER_TEAM_IDS.contains(&team) {
        return Ok(());
    }
    if matches!(team, "" | "not set") && allow_unsigned_driver {
        return Ok(());
    }
    Err(format!(
        "CuaDriver.app is signed by team {team:?}, expected one of {CUA_DRIVER_TEAM_IDS:?}; refusing to launch it. (Set computer_use.allow_unsigned_driver: true in config.yaml only for local unsigned driver builds.)"
    ))
}

/// Verify `app_path` with `codesign -dv` through the injectable runner and validate its identity.
pub fn validate_cua_driver_app(
    app_path: &Path,
    runner: &dyn DriverRunner,
    allow_unsigned_driver: bool,
) -> Result<(), String> {
    let app = app_path.to_string_lossy();
    let output = runner
        .run(
            "codesign",
            &["-dv", app.as_ref()],
            Duration::from_secs(15),
            &[],
        )
        .map_err(|error| format!("could not verify CuaDriver.app signature: {error}"))?;
    if output.status != 0 {
        return Err(format!(
            "CuaDriver.app at {} is not code-signed; refusing to launch it ({})",
            app_path.display(),
            output.stderr.trim()
        ));
    }
    let fields = parse_codesign_output(&format!("{}\n{}", output.stderr, output.stdout));
    validate_cua_driver_signature(&fields, allow_unsigned_driver)
}

/// Build the private-daemon `serve` arguments for a non-standard permission mode.
/// `bounded` requires an existing capability manifest; `unrestricted` adds the explicit
/// approval-bypass flag. `manifest_applies` mirrors upstream's v3/manifest-mode gate.
pub fn build_embedded_serve_args(
    permission_mode: &str,
    socket_path: &str,
    capability_manifest: Option<&Path>,
    manifest_applies: bool,
) -> Result<Vec<String>, String> {
    if !matches!(permission_mode, "unrestricted" | "bounded") {
        return Err(
            "embedded permission override supports unrestricted or bounded only".to_owned(),
        );
    }
    let manifest = capability_manifest
        .map(|path| path.to_path_buf())
        .filter(|path| !path.as_os_str().is_empty());
    if permission_mode == "bounded" && manifest.is_none() {
        return Err("bounded permission mode requires computer_use.capability_manifest".to_owned());
    }
    if let Some(path) = &manifest
        && !path.is_file()
    {
        return Err(format!("capability manifest not found: {}", path.display()));
    }
    let mut args = vec![
        "serve".to_owned(),
        "--embedded".to_owned(),
        "--socket".to_owned(),
        socket_path.to_owned(),
        "--no-permissions-gate".to_owned(),
        "--permission-mode".to_owned(),
        permission_mode.to_owned(),
    ];
    if permission_mode == "unrestricted" {
        args.push("--dangerously-bypass-approvals".to_owned());
    }
    if manifest_applies && let Some(path) = manifest {
        args.push("--capability-manifest".to_owned());
        args.push(path.display().to_string());
        args.push("--approve-capability-manifest".to_owned());
    }
    Ok(args)
}

/// Build the private-daemon spawn argv. Non-macOS runs the resolved driver directly; macOS
/// launches `CuaDriver.app` through LaunchServices so TCC grants stay attributed to
/// `com.trycua.driver`.
pub fn embedded_daemon_spawn_command(
    driver_cmd: &Path,
    serve_args: &[String],
    platform: &str,
    app_path: Option<&Path>,
) -> Result<Vec<String>, String> {
    if platform != "darwin" {
        let mut command = vec![driver_cmd.display().to_string()];
        command.extend(serve_args.iter().cloned());
        return Ok(command);
    }
    let resolved = match app_path {
        Some(path) => path.to_path_buf(),
        None => resolve_cua_driver_app_path(&driver_cmd.to_string_lossy()).ok_or_else(|| {
            "CuaDriver.app is required for private computer-use sessions on macOS. Run `hermes computer-use install` to restore it.".to_owned()
        })?,
    };
    let mut command = vec![
        "/usr/bin/open".to_owned(),
        "-n".to_owned(),
        "-g".to_owned(),
        "-a".to_owned(),
        resolved.display().to_string(),
        "--args".to_owned(),
    ];
    command.extend(serve_args.iter().cloned());
    Ok(command)
}

/// `cua-driver status [--socket PATH]` socket liveness: `Some(true)` when the daemon answers
/// (exit 0), `Some(false)` when the CLI says it is not running, `None` when the probe itself
/// failed (unknown).
pub fn cua_daemon_listening(
    runner: &dyn DriverRunner,
    binary: &str,
    socket_path: Option<&str>,
) -> Option<bool> {
    let mut args: Vec<&str> = vec!["status"];
    if let Some(socket) = socket_path {
        args.push("--socket");
        args.push(socket);
    }
    let output = runner
        .run(binary, &args, Duration::from_secs(3), &[])
        .ok()?;
    if output.status == 0 {
        return Some(true);
    }
    let combined = format!("{}\n{}", output.stdout, output.stderr).to_ascii_lowercase();
    if combined.contains("not running") {
        Some(false)
    } else {
        None
    }
}

/// Daemon unit record parsed from a Linux systemd user unit or XDG autostart entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonUnit {
    pub kind: String,
    pub unit: String,
    pub exec_target: String,
    pub runs_serve: bool,
    pub socket: Option<String>,
}

pub fn daemon_units_json(units: &[DaemonUnit]) -> Value {
    Value::Array(
        units
            .iter()
            .map(|unit| {
                json!({
                    "kind": unit.kind,
                    "unit": unit.unit,
                    "exec_target": unit.exec_target,
                    "runs_serve": unit.runs_serve,
                    "socket": unit.socket,
                })
            })
            .collect(),
    )
}

/// Injectable process handle for the private embedded daemon. Production wraps
/// `std::process::Child`; tests return a scripted fake so no daemon is ever spawned.
pub trait DaemonProcess: Send + Sync {
    fn poll(&self) -> Option<i32>;
    fn terminate(&self) -> Result<(), String>;
    fn kill(&self) -> Result<(), String>;
    fn stderr_tail(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Injectable spawner for the private embedded daemon.
pub trait DaemonSpawner: Send + Sync {
    fn spawn(
        &self,
        command: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Arc<dyn DaemonProcess>, String>;
}

struct SystemDaemonProcess {
    pid: u32,
    child: Mutex<Child>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

impl DaemonProcess for SystemDaemonProcess {
    fn poll(&self) -> Option<i32> {
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match child.try_wait() {
            Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
            _ => None,
        }
    }

    fn terminate(&self) -> Result<(), String> {
        #[cfg(unix)]
        {
            // Negative pid targets the process group created by the spawner.
            let status = Command::new("kill")
                .arg("-TERM")
                .arg(format!("-{}", self.pid))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|error| format!("could not terminate daemon pid {}: {error}", self.pid))?;
            if status.success() {
                Ok(())
            } else {
                self.kill()
            }
        }
        #[cfg(not(unix))]
        {
            self.kill()
        }
    }

    fn kill(&self) -> Result<(), String> {
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match child.kill() {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
            Err(error) => Err(format!("could not kill daemon pid {}: {error}", self.pid)),
        }
    }

    fn stderr_tail(&self) -> Vec<String> {
        self.stderr_tail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

/// Production daemon spawner: new process group on Unix, sanitized env, stderr tail drained
/// into a bounded deque for startup diagnostics.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemDaemonSpawner;

impl DaemonSpawner for SystemDaemonSpawner {
    fn spawn(
        &self,
        command: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Arc<dyn DaemonProcess>, String> {
        let Some(program) = command.first() else {
            return Err("daemon command is empty".to_owned());
        };
        let mut cmd = Command::new(program);
        cmd.args(&command[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .env_clear();
        for (key, value) in env {
            cmd.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .map_err(|error| format!("failed to spawn {program}: {error}"))?;
        let pid = child.id();
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(stderr) = child.stderr.take() {
            let tail = Arc::clone(&tail);
            std::thread::spawn(move || {
                use std::io::BufRead as _;
                let reader = std::io::BufReader::new(stderr);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    let text = line.trim().to_owned();
                    if text.is_empty() {
                        continue;
                    }
                    let mut tail = tail.lock().unwrap_or_else(|p| p.into_inner());
                    if tail.len() >= 20 {
                        tail.pop_front();
                    }
                    tail.push_back(text);
                }
            });
        }
        Ok(Arc::new(SystemDaemonProcess {
            pid,
            child: Mutex::new(child),
            stderr_tail: tail,
        }))
    }
}

/// Configuration for one private embedded cua-driver daemon (upstream `_EmbeddedCuaDaemon`).
#[derive(Clone, Debug)]
pub struct EmbeddedDaemonConfig {
    pub driver_cmd: PathBuf,
    pub permission_mode: String,
    pub socket_path: PathBuf,
    pub capability_manifest: Option<PathBuf>,
    pub manifest_applies: bool,
    pub platform: String,
    pub app_path: Option<PathBuf>,
    /// Resolved MCP invocation args (`cua-driver manifest`'s `mcp_invocation.args`); the proxy
    /// invocation appends `--embedded --socket <socket>`.
    pub mcp_args: Vec<String>,
    /// Append `--no-overlay` to the private daemon's serve args (cursor-overlay policy applied
    /// by the host after probing driver support).
    pub no_overlay: bool,
}

impl EmbeddedDaemonConfig {
    /// Default per-process socket path (`~tmp/hermes-cua-<token>.sock`, named pipe on Windows).
    pub fn default_socket_path() -> PathBuf {
        let token = &uuid::Uuid::new_v4().simple().to_string()[..12];
        if cfg!(windows) {
            PathBuf::from(format!(r"\\.\pipe\hermes-cua-{token}"))
        } else {
            std::env::temp_dir().join(format!("hc-{token}.sock"))
        }
    }

    pub fn new(
        driver_cmd: PathBuf,
        permission_mode: &str,
        capability_manifest: Option<PathBuf>,
        manifest_applies: bool,
        platform: &str,
        app_path: Option<PathBuf>,
    ) -> Result<Self, String> {
        if !matches!(permission_mode, "unrestricted" | "bounded") {
            return Err(
                "embedded permission override supports unrestricted or bounded only".to_owned(),
            );
        }
        let capability_manifest = capability_manifest
            .filter(|path| !path.as_os_str().is_empty())
            .map(|path| {
                let expanded = if let Some(rest) = path.to_string_lossy().strip_prefix("~/")
                    && let Some(home) =
                        std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
                {
                    PathBuf::from(home).join(rest)
                } else {
                    path
                };
                if expanded.is_absolute() {
                    expanded
                } else {
                    std::env::current_dir()
                        .map(|cwd| cwd.join(&expanded))
                        .unwrap_or(expanded)
                }
            });
        if capability_manifest.is_none() && permission_mode == "bounded" {
            return Err(
                "bounded permission mode requires computer_use.capability_manifest".to_owned(),
            );
        }
        if let Some(manifest) = &capability_manifest
            && !manifest.is_file()
        {
            return Err(format!(
                "capability manifest not found: {}",
                manifest.display()
            ));
        }
        Ok(Self {
            driver_cmd,
            permission_mode: permission_mode.to_owned(),
            socket_path: Self::default_socket_path(),
            capability_manifest,
            manifest_applies,
            platform: platform.to_owned(),
            app_path,
            mcp_args: Vec::new(),
            no_overlay: false,
        })
    }

    pub fn with_socket_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.socket_path = path.into();
        self
    }

    pub fn with_mcp_args(mut self, args: Vec<String>) -> Self {
        self.mcp_args = args;
        self
    }

    pub fn with_no_overlay(mut self, no_overlay: bool) -> Self {
        self.no_overlay = no_overlay;
        self
    }
}

/// Private embedded daemon lifecycle: spawn argv/env, readiness polling through `cua-driver
/// status --socket`, MCP proxy invocation, and graceful-stop/kill/socket-reap cleanup.
pub struct EmbeddedDaemon {
    config: EmbeddedDaemonConfig,
    process: Option<Arc<dyn DaemonProcess>>,
    owns_runtime: bool,
    running: bool,
}

impl EmbeddedDaemon {
    pub fn new(config: EmbeddedDaemonConfig) -> Self {
        Self {
            config,
            process: None,
            owns_runtime: false,
            running: false,
        }
    }

    pub fn config(&self) -> &EmbeddedDaemonConfig {
        &self.config
    }

    pub fn socket_path(&self) -> &Path {
        &self.config.socket_path
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Child environment: sanitized driver env + immutable permission mode (and explicit
    /// approval bypass only for `unrestricted`).
    pub fn child_env(&self) -> BTreeMap<String, String> {
        let mut env = sanitized_cua_env();
        env.insert(
            "CUA_DRIVER_PERMISSION_MODE".to_owned(),
            self.config.permission_mode.clone(),
        );
        if self.config.permission_mode == "unrestricted" {
            env.insert(
                "CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS".to_owned(),
                "1".to_owned(),
            );
        }
        env
    }

    pub fn serve_args(&self) -> Result<Vec<String>, String> {
        let mut args = build_embedded_serve_args(
            &self.config.permission_mode,
            &self.config.socket_path.to_string_lossy(),
            self.config.capability_manifest.as_deref(),
            self.config.manifest_applies,
        )?;
        if self.config.no_overlay {
            args.push("--no-overlay".to_owned());
        }
        Ok(args)
    }

    pub fn spawn_command(&self) -> Result<Vec<String>, String> {
        let args = self.serve_args()?;
        embedded_daemon_spawn_command(
            &self.config.driver_cmd,
            &args,
            &self.config.platform,
            self.config.app_path.as_deref(),
        )
    }

    fn driver_command_string(&self) -> String {
        self.config.driver_cmd.to_string_lossy().into_owned()
    }

    /// Start the daemon and wait for its socket to accept connections. `attempts` bounds the
    /// readiness polls (production passes 150 ≈ 15s; tests pass a small count with a no-op
    /// sleep). A process that exits during startup fails immediately with its stderr tail.
    pub fn start_with(
        &mut self,
        spawner: &dyn DaemonSpawner,
        runner: &dyn DriverRunner,
        sleep: &dyn Fn(Duration),
        attempts: usize,
    ) -> Result<(), String> {
        if self.running {
            return Ok(());
        }
        let command = self.spawn_command()?;
        let env = self.child_env();
        let process = spawner.spawn(&command, &env)?;
        self.process = Some(Arc::clone(&process));
        self.owns_runtime = true;
        let driver_cmd = self.driver_command_string();
        let socket = self.config.socket_path.to_string_lossy().into_owned();
        for _ in 0..attempts.max(1) {
            if let Some(code) = process.poll()
                && !(self.config.platform == "darwin" && code == 0)
            {
                let tail = process.stderr_tail().join("; ");
                self.process = None;
                self.owns_runtime = false;
                return Err(format!(
                    "embedded cua-driver exited during startup: {}",
                    if tail.is_empty() {
                        "no diagnostic output".to_owned()
                    } else {
                        tail
                    }
                ));
            }
            if cua_daemon_listening(runner, &driver_cmd, Some(&socket)) == Some(true) {
                self.running = true;
                return Ok(());
            }
            sleep(Duration::from_millis(100));
        }
        let _ = self.stop_with(runner, sleep, 1);
        Err("embedded cua-driver startup timed out: daemon did not become ready".to_owned())
    }

    /// Production [`Self::start_with`] using the system spawner/runner and 100ms polls.
    pub fn start(&mut self) -> Result<(), String> {
        let spawner = SystemDaemonSpawner;
        let runner = crate::computer_use::driver::SystemDriverRunner;
        self.start_with(&spawner, &runner, &std::thread::sleep, 150)
    }

    /// MCP proxy invocation for the running daemon: the resolved manifest MCP command/args plus
    /// `--embedded --socket <socket>`.
    pub fn proxy_invocation(&self) -> Result<(String, Vec<String>), String> {
        if !self.running {
            return Err("embedded cua-driver daemon is not running".to_owned());
        }
        let mut args = self.config.mcp_args.clone();
        args.push("--embedded".to_owned());
        args.push("--socket".to_owned());
        args.push(self.config.socket_path.to_string_lossy().into_owned());
        Ok((self.driver_command_string(), args))
    }

    /// Best-effort `cua-driver stop --socket`, graceful terminate wait (bounded polls), kill
    /// fallback, then remove the Unix socket file. Idempotent.
    pub fn stop_with(
        &mut self,
        runner: &dyn DriverRunner,
        sleep: &dyn Fn(Duration),
        attempts: usize,
    ) -> Result<(), String> {
        let process = self.process.take();
        let owns_runtime = std::mem::take(&mut self.owns_runtime);
        self.running = false;
        let driver_cmd = self.driver_command_string();
        let socket = self.config.socket_path.to_string_lossy().into_owned();
        let env: Vec<(String, String)> = self.child_env().into_iter().collect();
        if owns_runtime {
            let _ = runner.run(
                &driver_cmd,
                &["stop", "--socket", &socket],
                Duration::from_secs(3),
                &env,
            );
        }
        if let Some(process) = process
            && process.poll().is_none()
        {
            let _ = process.terminate();
            for _ in 0..attempts.max(1) {
                if process.poll().is_some() {
                    break;
                }
                sleep(Duration::from_millis(100));
            }
            if process.poll().is_none() {
                let _ = process.kill();
                let _ = process.poll();
            }
        }
        if !self.config.platform.eq_ignore_ascii_case("win32")
            && !self.config.platform.eq_ignore_ascii_case("windows")
            && self.config.socket_path.exists()
        {
            let _ = std::fs::remove_file(&self.config.socket_path);
        }
        Ok(())
    }

    /// Production [`Self::stop_with`] (5s graceful wait at 100ms polls ≈ 50 attempts).
    pub fn stop(&mut self) -> Result<(), String> {
        let runner = crate::computer_use::driver::SystemDriverRunner;
        self.stop_with(&runner, &std::thread::sleep, 50)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer_use::driver::CommandOutput;

    type Reply = (Vec<&'static str>, Result<CommandOutput, String>);

    struct FakeRunner {
        replies: std::sync::Mutex<Vec<Reply>>,
        calls: std::sync::Mutex<Vec<(String, Vec<String>)>>,
    }

    impl FakeRunner {
        fn new(replies: Vec<(Vec<&'static str>, Result<CommandOutput, String>)>) -> Self {
            Self {
                replies: std::sync::Mutex::new(replies),
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl DriverRunner for FakeRunner {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout: Duration,
            _env: &[(String, String)],
        ) -> Result<CommandOutput, String> {
            self.calls.lock().unwrap().push((
                program.to_owned(),
                args.iter().map(|arg| (*arg).to_owned()).collect(),
            ));
            let mut replies = self.replies.lock().unwrap();
            if replies.is_empty() {
                return Err("no reply".to_owned());
            }
            let (_, reply) = replies.remove(0);
            reply
        }
    }

    fn output(status: i32, stdout: &str, stderr: &str) -> CommandOutput {
        CommandOutput {
            status,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        }
    }

    #[test]
    fn codesign_identity_rules_match_official_teams_and_unsigned_opt_in() {
        let official = parse_codesign_output(
            "Identifier=com.trycua.driver\nTeamIdentifier=4YEC26S9KF\nIdentifier=ignored",
        );
        assert_eq!(official.identifier, CUA_DRIVER_BUNDLE_ID);
        assert_eq!(official.team_identifier, "4YEC26S9KF");
        assert!(validate_cua_driver_signature(&official, false).is_ok());

        let wrong_id = SignatureFields {
            identifier: "com.trycua.driver.beta".to_owned(),
            team_identifier: "4YEC26S9KF".to_owned(),
        };
        assert!(
            validate_cua_driver_signature(&wrong_id, true)
                .unwrap_err()
                .contains("identifier")
        );
        let unsigned = SignatureFields {
            identifier: CUA_DRIVER_BUNDLE_ID.to_owned(),
            team_identifier: "not set".to_owned(),
        };
        assert!(validate_cua_driver_signature(&unsigned, false).is_err());
        assert!(validate_cua_driver_signature(&unsigned, true).is_ok());
        let wrong_team = SignatureFields {
            identifier: CUA_DRIVER_BUNDLE_ID.to_owned(),
            team_identifier: "EVILTEAM".to_owned(),
        };
        assert!(
            validate_cua_driver_signature(&wrong_team, true)
                .unwrap_err()
                .contains("EVILTEAM")
        );
    }

    #[test]
    fn app_validation_and_launchservices_argv_are_deterministic() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("CuaDriver.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        let executable = app.join("Contents/MacOS/cua-driver");
        std::fs::write(&executable, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let canonical_app = std::fs::canonicalize(&app).unwrap();
        assert_eq!(
            resolve_cua_driver_app_path(&executable.to_string_lossy()),
            Some(canonical_app.clone())
        );
        let runner = FakeRunner::new(vec![(
            vec!["-dv"],
            Ok(output(
                0,
                "",
                "Identifier=com.trycua.driver\nTeamIdentifier=YCK386LBJ7\n",
            )),
        )]);
        validate_cua_driver_app(&app, &runner, false).unwrap();
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls[0].0, "codesign");
        assert_eq!(calls[0].1[0], "-dv");

        let args = build_embedded_serve_args("unrestricted", "/tmp/x.sock", None, false).unwrap();
        assert!(args.contains(&"serve".to_owned()));
        assert!(args.contains(&"--dangerously-bypass-approvals".to_owned()));
        assert!(build_embedded_serve_args("bounded", "/tmp/x.sock", None, false).is_err());
        let manifest = temp.path().join("manifest.json");
        std::fs::write(&manifest, "{}").unwrap();
        let bounded =
            build_embedded_serve_args("bounded", "/tmp/x.sock", Some(&manifest), true).unwrap();
        assert!(bounded.contains(&"--capability-manifest".to_owned()));
        assert!(bounded.contains(&"--approve-capability-manifest".to_owned()));
        assert!(build_embedded_serve_args("standard", "/tmp/x.sock", None, false).is_err());

        let direct = embedded_daemon_spawn_command(
            Path::new("/usr/local/bin/cua-driver"),
            &args,
            "linux",
            None,
        )
        .unwrap();
        assert_eq!(direct[0], "/usr/local/bin/cua-driver");
        let mac = embedded_daemon_spawn_command(&executable, &args, "darwin", Some(&app)).unwrap();
        let prefix: Vec<&str> = mac[..6].iter().map(String::as_str).collect();
        assert_eq!(
            prefix.as_slice(),
            &[
                "/usr/bin/open",
                "-n",
                "-g",
                "-a",
                app.to_string_lossy().as_ref(),
                "--args"
            ]
        );
        assert_eq!(mac[6], "serve");
    }

    #[derive(Default)]
    struct FakeProcess {
        poll: Mutex<Option<i32>>,
        exit_on_terminate: bool,
        terminated: std::sync::atomic::AtomicBool,
        killed: std::sync::atomic::AtomicBool,
        stderr_tail: Vec<String>,
    }

    impl DaemonProcess for FakeProcess {
        fn poll(&self) -> Option<i32> {
            *self.poll.lock().unwrap()
        }

        fn terminate(&self) -> Result<(), String> {
            self.terminated
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if self.exit_on_terminate {
                *self.poll.lock().unwrap() = Some(0);
            }
            Ok(())
        }

        fn kill(&self) -> Result<(), String> {
            self.killed.store(true, std::sync::atomic::Ordering::SeqCst);
            *self.poll.lock().unwrap() = Some(-9);
            Ok(())
        }

        fn stderr_tail(&self) -> Vec<String> {
            self.stderr_tail.clone()
        }
    }

    type SpawnRecord = (Vec<String>, BTreeMap<String, String>);

    struct FakeSpawner {
        process: Arc<FakeProcess>,
        spawned: Mutex<Vec<SpawnRecord>>,
    }

    impl DaemonSpawner for FakeSpawner {
        fn spawn(
            &self,
            command: &[String],
            env: &BTreeMap<String, String>,
        ) -> Result<Arc<dyn DaemonProcess>, String> {
            self.spawned
                .lock()
                .unwrap()
                .push((command.to_vec(), env.clone()));
            Ok(self.process.clone())
        }
    }

    fn temp_socket(temp: &tempfile::TempDir) -> PathBuf {
        temp.path().join("hc-test.sock")
    }

    #[test]
    fn embedded_daemon_spawns_ready_serves_proxy_and_reaps_socket() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp_socket(&temp);
        let manifest = temp.path().join("manifest.json");
        std::fs::write(&manifest, "{}").unwrap();
        let config = EmbeddedDaemonConfig::new(
            PathBuf::from("/usr/local/bin/cua-driver"),
            "bounded",
            Some(manifest.clone()),
            true,
            "linux",
            None,
        )
        .unwrap()
        .with_socket_path(&socket)
        .with_no_overlay(true)
        .with_mcp_args(vec![
            "mcp".to_owned(),
            "--socket".to_owned(),
            "mcp.sock".to_owned(),
        ]);
        let process = Arc::new(FakeProcess::default());
        let spawner = FakeSpawner {
            process: Arc::clone(&process),
            spawned: Mutex::new(Vec::new()),
        };
        let runner = FakeRunner::new(vec![(vec![], Ok(output(0, "ok", "")))]);
        let mut daemon = EmbeddedDaemon::new(config);
        let noop = |_duration: Duration| {};
        daemon.start_with(&spawner, &runner, &noop, 2).unwrap();
        assert!(daemon.is_running());
        {
            let spawned = spawner.spawned.lock().unwrap();
            assert_eq!(spawned.len(), 1);
            let (command, env) = &spawned[0];
            assert_eq!(command[0], "/usr/local/bin/cua-driver");
            assert!(command.contains(&"serve".to_owned()));
            assert!(command.contains(&"--embedded".to_owned()));
            assert!(command.contains(&"--capability-manifest".to_owned()));
            assert!(command.contains(&"--approve-capability-manifest".to_owned()));
            assert!(command.contains(&"--no-overlay".to_owned()));
            assert_eq!(
                env.get("CUA_DRIVER_PERMISSION_MODE").map(String::as_str),
                Some("bounded")
            );
            assert!(!env.contains_key("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS"));
            assert_eq!(
                env.get("CUA_DRIVER_TELEMETRY").map(String::as_str),
                Some("false")
            );
        }
        let (program, args) = daemon.proxy_invocation().unwrap();
        assert_eq!(program, "/usr/local/bin/cua-driver");
        assert_eq!(
            args,
            vec![
                "mcp".to_owned(),
                "--socket".to_owned(),
                "mcp.sock".to_owned(),
                "--embedded".to_owned(),
                "--socket".to_owned(),
                socket.to_string_lossy().into_owned(),
            ]
        );
        // Simulate the daemon's socket file so stop reaps it.
        std::fs::write(&socket, b"sock").unwrap();
        *process.poll.lock().unwrap() = None;
        // Poll stays None through the single attempt, so the kill fallback runs.
        let runner = FakeRunner::new(vec![(vec!["stop"], Ok(output(0, "stopped", "")))]);
        daemon.stop_with(&runner, &noop, 1).unwrap();
        assert!(!daemon.is_running());
        assert!(process.terminated.load(std::sync::atomic::Ordering::SeqCst));
        assert!(process.killed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!socket.exists());
        drop(temp);
    }

    #[test]
    fn embedded_daemon_reports_early_exit_and_times_out_cleanly() {
        let temp = tempfile::tempdir().unwrap();
        let config = EmbeddedDaemonConfig::new(
            PathBuf::from("/usr/local/bin/cua-driver"),
            "unrestricted",
            None,
            false,
            "linux",
            None,
        )
        .unwrap()
        .with_socket_path(temp_socket(&temp));
        let exiting = Arc::new(FakeProcess {
            poll: Mutex::new(Some(7)),
            stderr_tail: vec!["boom".to_owned()],
            ..FakeProcess::default()
        });
        let spawner = FakeSpawner {
            process: Arc::clone(&exiting),
            spawned: Mutex::new(Vec::new()),
        };
        let runner = FakeRunner::new(vec![]);
        let noop = |_duration: Duration| {};
        let mut daemon = EmbeddedDaemon::new(config.clone());
        let error = daemon.start_with(&spawner, &runner, &noop, 2).unwrap_err();
        assert!(error.contains("exited during startup"), "{error}");
        assert!(error.contains("boom"), "{error}");
        assert!(!daemon.is_running());

        let never_ready = Arc::new(FakeProcess::default());
        let spawner = FakeSpawner {
            process: Arc::clone(&never_ready),
            spawned: Mutex::new(Vec::new()),
        };
        let runner = FakeRunner::new(vec![
            (vec!["status"], Ok(output(1, "", "daemon not running"))),
            (vec!["status"], Ok(output(1, "", "daemon not running"))),
            (vec!["stop"], Ok(output(0, "", ""))),
        ]);
        let mut daemon = EmbeddedDaemon::new(config);
        let error = daemon.start_with(&spawner, &runner, &noop, 2).unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(!daemon.is_running());
        assert!(
            never_ready
                .terminated
                .load(std::sync::atomic::Ordering::SeqCst)
        );
        assert!(never_ready.killed.load(std::sync::atomic::Ordering::SeqCst));
        drop(temp);
    }

    #[test]
    fn daemon_liveness_reports_true_false_and_unknown() {
        let runner = FakeRunner::new(vec![
            (vec![], Ok(output(0, "ok", ""))),
            (vec![], Ok(output(1, "", "daemon not running"))),
            (vec![], Ok(output(1, "", "weird failure"))),
        ]);
        assert_eq!(
            cua_daemon_listening(&runner, "cua-driver", Some("/tmp/a.sock")),
            Some(true)
        );
        assert_eq!(
            cua_daemon_listening(&runner, "cua-driver", None),
            Some(false)
        );
        assert_eq!(cua_daemon_listening(&runner, "cua-driver", None), None);
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls[0].1, vec!["status", "--socket", "/tmp/a.sock"]);
        assert_eq!(calls[1].1, vec!["status"]);
    }
}

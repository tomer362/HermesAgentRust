//! cua-driver binary resolution, manifest runtime contract and MCP invocation discovery.
//!
//! Mirrors upstream `tools/computer_use/cua_backend_driver.py`: `HERMES_CUA_DRIVER_CMD` overrides
//! a managed `cua-driver` on PATH; the 0.20+ runtime contract is checked from
//! `cua-driver manifest` (semantic version, `mcp_invocation`, required subcommand flags);
//! `mcp_invocation` supplies the stdio MCP command/args with `["mcp"]` fallback for older
//! drivers. Child processes never inherit provider API keys/secrets.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::computer_use::daemon::{resolve_cua_driver_app_path, validate_cua_driver_app};
use crate::media::profile_env;
use hermes_config::browser::ComputerUseSettings;

pub const CUA_DRIVER_CMD_ENV: &str = "HERMES_CUA_DRIVER_CMD";
pub const CUA_DRIVER_DEFAULT_CMD: &str = "cua-driver";
pub const CUA_DRIVER_RUNTIME_CONTRACT_MIN: (u64, u64, u64) = (0, 20, 0);
pub const CUA_DRIVER_BUNDLE_ID: &str = "com.trycua.driver";

/// Key order feeds the "manifest is missing" text, matching upstream.
pub const CUA_DRIVER_RUNTIME_CONTRACT_ARGS: [(&str, &[&str]); 3] = [
    ("mcp", &["--socket", "--grant"]),
    (
        "serve",
        &[
            "--socket",
            "--permission-mode",
            "--capability-manifest",
            "--approve-capability-manifest",
            "--embedded",
        ],
    ),
    ("stop", &["--socket"]),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Injectable command runner for driver probes (deterministic tests supply canned output).
pub trait DriverRunner: Send + Sync {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
        env: &[(String, String)],
    ) -> Result<CommandOutput, String>;
}

/// Production runner with bounded wait + kill timeout and injected child environment.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemDriverRunner;

impl DriverRunner for SystemDriverRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
        env: &[(String, String)],
    ) -> Result<CommandOutput, String> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child_env = sanitized_cua_env();
        for (key, value) in env {
            child_env.insert(key.clone(), value.clone());
        }
        command.env_clear();
        for (key, value) in child_env {
            command.env(key, value);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("failed to spawn {program}: {error}"))?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdout_reader = std::thread::spawn(move || {
            let mut buffer = Vec::new();
            if let Some(mut stdout) = stdout {
                let _ = stdout.read_to_end(&mut buffer);
            }
            String::from_utf8_lossy(&buffer).into_owned()
        });
        let stderr_reader = std::thread::spawn(move || {
            let mut buffer = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_end(&mut buffer);
            }
            String::from_utf8_lossy(&buffer).into_owned()
        });
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        break Err(format!(
                            "{program} timed out after {}s",
                            timeout.as_secs_f64()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => break Err(format!("wait on {program} failed: {error}")),
            }
        };
        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        let status = status?;
        Ok(CommandOutput {
            status: status.code().unwrap_or(-1),
            stdout,
            stderr,
        })
    }
}

/// Environment handed to cua-driver children: provider secrets and API keys removed.
pub fn sanitized_cua_env() -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (key, value) in std::env::vars() {
        let upper = key.to_ascii_uppercase();
        let sensitive = upper.ends_with("_API_KEY")
            || upper.ends_with("_TOKEN")
            || upper.ends_with("_SECRET")
            || upper.ends_with("_PASSWORD")
            || matches!(
                upper.as_str(),
                "OPENAI_API_KEY"
                    | "ANTHROPIC_API_KEY"
                    | "OPENROUTER_API_KEY"
                    | "NOUS_API_KEY"
                    | "GEMINI_API_KEY"
                    | "GROQ_API_KEY"
                    | "XAI_API_KEY"
                    | "FIRECRAWL_API_KEY"
                    | "BROWSER_USE_API_KEY"
                    | "BROWSERBASE_API_KEY"
            );
        if !sensitive {
            env.insert(key, value);
        }
    }
    env.insert("CUA_DRIVER_TELEMETRY".to_owned(), "false".to_owned());
    env
}

fn is_executable_file(path: &Path) -> bool {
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

fn expand_home(raw: &str, profile: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) =
            profile_env(profile, "HOME").or_else(|| profile_env(profile, "USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(trimmed)
}

/// Resolve the cua-driver command without installing: explicit override / `HERMES_CUA_DRIVER_CMD`
/// > `cua-driver` on PATH. Returns `None` when no local driver is selected.
pub fn resolve_cua_driver_cmd(profile: &Path, override_cmd: Option<&str>) -> Option<PathBuf> {
    let configured = override_cmd
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| profile_env(profile, CUA_DRIVER_CMD_ENV));
    let lookup = |name: &str| profile_env(profile, name);
    match configured {
        Some(configured) => {
            let expanded = expand_home(&configured, profile);
            if configured.contains('/') || configured.contains('\\') {
                return is_executable_file(&expanded).then_some(expanded);
            }
            crate::post_setup::resolve_executable(&configured, &lookup)
        }
        None => crate::post_setup::resolve_executable(CUA_DRIVER_DEFAULT_CMD, &lookup),
    }
}

pub fn cua_driver_binary_available(profile: &Path, override_cmd: Option<&str>) -> bool {
    resolve_cua_driver_cmd(profile, override_cmd).is_some()
}

pub fn cua_driver_install_hint() -> String {
    "cua-driver is not installed. Install the pinned driver with:\n  hermes computer-use install\nOr run `hermes tools` and enable the Computer Use toolset to install it automatically.".to_owned()
}

fn driver_json(
    runner: &dyn DriverRunner,
    driver_cmd: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<Value> {
    let output = runner.run(driver_cmd, args, timeout, &[]).ok()?;
    if output.status != 0 {
        return None;
    }
    let text = output.stdout.trim();
    if text.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Some(Value::Object(map)),
        _ => None,
    }
}

fn valid_mcp_args(invocation: Option<&Value>) -> Option<Vec<String>> {
    let args = invocation?.get("args")?.as_array()?;
    args.iter()
        .map(|value| value.as_str().map(str::to_owned))
        .collect()
}

fn valid_mcp_invocation(invocation: Option<&Value>) -> Option<Vec<String>> {
    valid_mcp_args(invocation)
}

fn parse_semver(text: &str) -> Option<(u64, u64, u64)> {
    let trimmed = text.trim().strip_prefix('v').unwrap_or(text.trim());
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Why a parsed manifest fails the 0.20 contract, or `""` when it passes.
pub fn manifest_contract_reason(manifest: Option<&Value>) -> String {
    let Some(manifest) = manifest.filter(|value| value.is_object()) else {
        return "driver manifest is missing or invalid".to_owned();
    };
    let version_text = manifest
        .get("binary_version")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let Some(version) = parse_semver(version_text) else {
        return "driver manifest does not report a semantic version".to_owned();
    };
    if version < CUA_DRIVER_RUNTIME_CONTRACT_MIN {
        return "Hermes computer use requires cua-driver 0.20.0 or newer".to_owned();
    }
    if valid_mcp_args(manifest.get("mcp_invocation")).is_none() {
        return "driver manifest does not provide an MCP launch command".to_owned();
    }
    let mut advertised: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for command in manifest
        .get("subcommands")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = command.get("name").and_then(Value::as_str) else {
            continue;
        };
        let args = command
            .get("args")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|arg| arg.get("name").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        advertised.insert(name.to_owned(), args);
    }
    let mut missing = Vec::new();
    for (command, required) in CUA_DRIVER_RUNTIME_CONTRACT_ARGS {
        let mut have = advertised.get(command).cloned().unwrap_or_default();
        have.sort();
        let mut required = required.to_vec();
        required.sort_unstable();
        for flag in required {
            if !have.iter().any(|entry| entry == flag) {
                missing.push(format!("{command} {flag}"));
            }
        }
    }
    if missing.is_empty() {
        String::new()
    } else {
        format!("driver manifest is missing: {}", missing.join(", "))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeContractStatus {
    pub ready: bool,
    pub binary: Option<String>,
    pub version: Option<String>,
    pub reason: String,
}

/// Report whether a local driver can host Hermes' 0.20 integration (runs `manifest`).
pub fn cua_driver_runtime_contract_status(
    profile: &Path,
    runner: &dyn DriverRunner,
    override_cmd: Option<&str>,
) -> RuntimeContractStatus {
    let resolved = resolve_cua_driver_cmd(profile, override_cmd);
    let Some(resolved) = resolved else {
        return RuntimeContractStatus {
            ready: false,
            binary: None,
            version: None,
            reason: "cua-driver is not installed".to_owned(),
        };
    };
    let binary = resolved.to_string_lossy().into_owned();
    let timeout = if cfg!(windows) {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(5)
    };
    let manifest = match runner.run(&binary, &["manifest"], timeout, &[]) {
        Ok(output) if output.status != 0 => {
            let source = if output.stderr.trim().is_empty() {
                output.stdout
            } else {
                output.stderr
            };
            let last = source
                .trim()
                .lines()
                .last()
                .unwrap_or("manifest command failed");
            let reason = format!(
                "manifest check failed: {}",
                last.chars().take(200).collect::<String>()
            );
            return RuntimeContractStatus {
                ready: false,
                binary: Some(binary),
                version: None,
                reason,
            };
        }
        Ok(output) => {
            let text = output.stdout.trim();
            if text.is_empty() {
                None
            } else {
                match serde_json::from_str::<Value>(text) {
                    Ok(Value::Object(map)) => Some(Value::Object(map)),
                    _ => None,
                }
            }
        }
        Err(error) => {
            return RuntimeContractStatus {
                ready: false,
                binary: Some(binary),
                version: None,
                reason: format!("manifest check failed: {error}"),
            };
        }
    };
    let reason = manifest_contract_reason(manifest.as_ref());
    let version = manifest
        .as_ref()
        .and_then(|value| value.get("binary_version"))
        .and_then(Value::as_str)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    RuntimeContractStatus {
        ready: reason.is_empty(),
        binary: Some(binary),
        version,
        reason,
    }
}

/// Platform/environment inputs for the cursor-overlay policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverlayEnvironment {
    pub platform: String,
    pub display: bool,
    pub wayland_display: bool,
    pub xdg_session_type: String,
    pub wsl: bool,
}

impl OverlayEnvironment {
    pub fn from_process() -> Self {
        let platform = if cfg!(target_os = "macos") {
            "darwin"
        } else if cfg!(windows) {
            "win32"
        } else {
            "linux"
        };
        let env_nonempty = |name: &str| {
            std::env::var(name)
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
        };
        let wsl = std::env::var("WSL_DISTRO_NAME").is_ok_and(|value| !value.trim().is_empty())
            || std::fs::read_to_string("/proc/version")
                .map(|text| {
                    let lower = text.to_ascii_lowercase();
                    lower.contains("microsoft") || lower.contains("wsl")
                })
                .unwrap_or(false);
        Self {
            platform: platform.to_owned(),
            display: env_nonempty("DISPLAY"),
            wayland_display: env_nonempty("WAYLAND_DISPLAY"),
            xdg_session_type: std::env::var("XDG_SESSION_TYPE").unwrap_or_default(),
            wsl,
        }
    }
}

/// `computer_use.no_overlay`: explicit config wins; otherwise off on macOS (cursor-overlay
/// redraw loop can peg a core), headless/WSL2/X11 Linux; on for Windows and Linux Wayland.
pub fn should_disable_overlay(settings: &ComputerUseSettings, env: &OverlayEnvironment) -> bool {
    if let Some(value) = settings.no_overlay {
        return value;
    }
    if env.platform == "darwin" {
        return true;
    }
    if env.platform == "linux" {
        if env.wsl || !env.display {
            return true;
        }
        return env.xdg_session_type != "wayland" && !env.wayland_display;
    }
    false
}

/// True when `<driver> --help` advertises `--no-overlay` (older drivers reject unknown flags).
pub fn driver_supports_no_overlay(runner: &dyn DriverRunner, driver_cmd: &str) -> bool {
    let Ok(output) = runner.run(driver_cmd, &["--help"], Duration::from_secs(5), &[]) else {
        return false;
    };
    format!("{}\n{}", output.stdout, output.stderr).contains("--no-overlay")
}

/// Resolve the stdio MCP invocation `(command, args)` via `cua-driver manifest`, falling back to
/// `(driver_cmd, ["mcp"])` on older drivers or discovery failures. Appends `--no-overlay` when
/// the overlay policy is on and the resolved driver's help advertises the flag.
pub fn resolve_mcp_invocation(
    profile: &Path,
    runner: &Arc<dyn DriverRunner>,
    override_cmd: Option<&str>,
) -> Result<(String, Vec<String>), String> {
    let resolved =
        resolve_cua_driver_cmd(profile, override_cmd).ok_or_else(cua_driver_install_hint)?;
    let driver_cmd = resolved.to_string_lossy().into_owned();
    let manifest = driver_json(
        runner.as_ref(),
        &driver_cmd,
        &["manifest"],
        Duration::from_secs(6),
    );
    let invocation = manifest
        .as_ref()
        .and_then(|value| value.get("mcp_invocation"));
    let mut args = valid_mcp_invocation(invocation).unwrap_or_else(|| vec!["mcp".to_owned()]);
    let command = invocation
        .and_then(|value| value.get("command"))
        .and_then(Value::as_str)
        .filter(|command| command.contains('/') || command.contains('\\'))
        .map(str::to_owned)
        .unwrap_or(driver_cmd);
    let settings = ComputerUseSettings::parse(
        &crate::profile_config::read_config(profile).unwrap_or_default(),
    )
    .unwrap_or_default();
    if should_disable_overlay(&settings, &OverlayEnvironment::from_process())
        && driver_supports_no_overlay(runner.as_ref(), &command)
    {
        args.push("--no-overlay".to_owned());
    }
    Ok((command, args))
}

/// Outcome of the bounded `hermes computer-use install` host validation/repair flow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallOutcome {
    pub ok: bool,
    pub message: String,
    pub hints: Vec<String>,
}

impl InstallOutcome {
    fn ok(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            hints: Vec::new(),
        }
    }

    fn fail(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            hints: vec![hint.into()],
        }
    }
}

/// Validate/repair the selected cua-driver for an explicit install/upgrade command.
/// Hermes PM package acquisition is not ported: an existing binary (or explicit
/// `HERMES_CUA_DRIVER_CMD` override, which is validated and never replaced) must satisfy the
/// 0.20 runtime contract; on macOS the signed `CuaDriver.app` bundle is validated and
/// LaunchServices-registered. `platform` is injectable for deterministic tests.
pub fn install_cua_driver_for_platform(
    profile: &Path,
    runner: &dyn DriverRunner,
    override_cmd: Option<&str>,
    upgrade: bool,
    platform: &str,
) -> InstallOutcome {
    let configured = override_cmd
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| profile_env(profile, CUA_DRIVER_CMD_ENV));
    let resolved = match &configured {
        Some(override_value) => match resolve_cua_driver_cmd(profile, Some(override_value)) {
            Some(path) => path,
            None => {
                return InstallOutcome::fail(
                    format!(
                        "HERMES_CUA_DRIVER_CMD does not resolve to an executable: {override_value}"
                    ),
                    "Fix or unset the override before running computer-use install.",
                );
            }
        },
        None => match resolve_cua_driver_cmd(profile, None) {
            Some(path) => path,
            None => {
                return InstallOutcome::fail(
                    "PM did not select a usable cua-driver executable.",
                    "Install cua-driver yourself and put it on PATH or set HERMES_CUA_DRIVER_CMD; Hermes PM package acquisition is not ported.",
                );
            }
        },
    };
    let binary = resolved.to_string_lossy().into_owned();
    let contract = cua_driver_runtime_contract_status(profile, runner, Some(&binary));
    if !contract.ready {
        let reason = if contract.reason.is_empty() {
            "unknown error".to_owned()
        } else {
            contract.reason.clone()
        };
        let hint = if configured.is_some() {
            "Update the binary selected by HERMES_CUA_DRIVER_CMD, or unset the override."
        } else {
            "Run: hermes computer-use doctor"
        };
        return InstallOutcome::fail(
            format!("cua-driver runtime contract is unusable: {reason}."),
            hint,
        );
    }
    if platform == "darwin" {
        let Some(app) = resolve_cua_driver_app_path(&binary) else {
            return InstallOutcome::fail(
                "macOS computer use requires the signed CuaDriver.app, not a bare binary.",
                "The PM cua-driver package must include its signed macOS app bundle.",
            );
        };
        let settings = ComputerUseSettings::parse(
            &crate::profile_config::read_config(profile).unwrap_or_default(),
        )
        .unwrap_or_default();
        if let Err(error) = validate_cua_driver_app(&app, runner, settings.allow_unsigned_driver) {
            return InstallOutcome::fail(
                format!("cua-driver macOS app registration failed: {error}"),
                "Use an official signed CuaDriver.app, or set computer_use.allow_unsigned_driver for local builds.",
            );
        }
        let app_text = app.to_string_lossy().into_owned();
        let lsregister = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
        match runner.run(lsregister, &["-f", &app_text], Duration::from_secs(15), &[]) {
            Ok(output) if output.status == 0 => {}
            Ok(output) => {
                let tail = if output.stderr.trim().is_empty() {
                    output.stdout.trim()
                } else {
                    output.stderr.trim()
                };
                return InstallOutcome::fail(
                    format!(
                        "cua-driver macOS app registration failed: {}",
                        tail.lines().last().unwrap_or("lsregister failed")
                    ),
                    "Run `hermes computer-use doctor` and check the CuaDriver.app bundle.",
                );
            }
            Err(error) => {
                return InstallOutcome::fail(
                    format!("cua-driver macOS app registration failed: {error}"),
                    "Run `hermes computer-use doctor` and check the CuaDriver.app bundle.",
                );
            }
        }
    }
    let version = contract.version.as_deref().unwrap_or("unknown version");
    let mut message = format!("cua-driver ready: {version}.");
    if upgrade && configured.is_none() {
        message.push_str(" PM package upgrade reconciliation is external in this port.");
    }
    InstallOutcome::ok(message)
}

/// Production [`install_cua_driver_for_platform`] for the host OS.
pub fn install_cua_driver_with(
    profile: &Path,
    runner: &dyn DriverRunner,
    override_cmd: Option<&str>,
    upgrade: bool,
) -> InstallOutcome {
    let platform = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(windows) {
        "win32"
    } else {
        "linux"
    };
    install_cua_driver_for_platform(profile, runner, override_cmd, upgrade, platform)
}

/// Permission mode validated against `computer_use.permission_mode`.
pub fn permission_mode(settings: &ComputerUseSettings) -> &str {
    match settings.permission_mode.as_str() {
        "bounded" => "bounded",
        "unrestricted" => "unrestricted",
        _ => "standard",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeRunner {
        outputs: Mutex<Vec<(String, Result<CommandOutput, String>)>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeRunner {
        fn new(outputs: Vec<Result<CommandOutput, String>>) -> Self {
            Self {
                outputs: Mutex::new(
                    outputs
                        .into_iter()
                        .enumerate()
                        .map(|(index, output)| (format!("run-{index}"), output))
                        .collect(),
                ),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl DriverRunner for FakeRunner {
        fn run(
            &self,
            _program: &str,
            args: &[&str],
            _timeout: Duration,
            _env: &[(String, String)],
        ) -> Result<CommandOutput, String> {
            self.calls.lock().unwrap().push(args.join(" "));
            let mut outputs = self.outputs.lock().unwrap();
            if outputs.is_empty() {
                return Err("no scripted output".to_owned());
            }
            let (_, output) = outputs.remove(0);
            output
        }
    }

    fn manifest(version: &str) -> Value {
        serde_json::json!({
            "binary_version": version,
            "mcp_invocation": {"command": "cua-driver", "args": ["mcp"]},
            "subcommands": [
                {"name": "mcp", "args": [{"name": "--socket"}, {"name": "--grant"}]},
                {"name": "serve", "args": [
                    {"name": "--socket"}, {"name": "--permission-mode"},
                    {"name": "--capability-manifest"}, {"name": "--approve-capability-manifest"},
                    {"name": "--embedded"}]},
                {"name": "stop", "args": [{"name": "--socket"}]}
            ]
        })
    }

    #[test]
    fn manifest_contract_checks_version_launch_and_required_flags() {
        assert!(manifest_contract_reason(Some(&manifest("0.20.0"))).is_empty());
        assert!(manifest_contract_reason(Some(&manifest("v0.21.3-beta.1"))).is_empty());
        assert!(manifest_contract_reason(Some(&manifest("0.19.9"))).contains("0.20.0 or newer"));
        assert!(manifest_contract_reason(Some(&manifest("dev"))).contains("semantic version"));
        assert!(manifest_contract_reason(None).contains("missing"));
        let mut no_mcp = manifest("0.20.0");
        no_mcp.as_object_mut().unwrap().remove("mcp_invocation");
        assert!(manifest_contract_reason(Some(&no_mcp)).contains("MCP launch command"));
        let mut missing = manifest("0.20.0");
        missing["subcommands"][0]["args"] = serde_json::json!([{"name": "--socket"}]);
        assert!(manifest_contract_reason(Some(&missing)).contains("mcp --grant"));
    }

    #[test]
    fn status_and_invocation_use_manifest_and_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let binary = temp.path().join("cua-driver");
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runner = FakeRunner::new(vec![Ok(CommandOutput {
            status: 0,
            stdout: manifest("0.21.0").to_string(),
            stderr: String::new(),
        })]);
        let status =
            cua_driver_runtime_contract_status(&profile, &runner, Some(&binary.to_string_lossy()));
        assert!(status.ready, "{:?}", status.reason);
        assert_eq!(status.version.as_deref(), Some("0.21.0"));
        let runner: Arc<dyn DriverRunner> = Arc::new(FakeRunner::new(vec![Err("boom".to_owned())]));
        let (command, args) =
            resolve_mcp_invocation(&profile, &runner, Some(&binary.to_string_lossy())).unwrap();
        assert_eq!(command, binary.to_string_lossy());
        assert_eq!(args, vec!["mcp".to_owned()]);
        let runner = FakeRunner::new(vec![Ok(CommandOutput {
            status: 1,
            stdout: String::new(),
            stderr: "bad flag".to_owned(),
        })]);
        let status =
            cua_driver_runtime_contract_status(&profile, &runner, Some(&binary.to_string_lossy()));
        assert!(!status.ready);
        assert!(
            status.reason.contains("manifest check failed: bad flag"),
            "{}",
            status.reason
        );
    }

    #[test]
    fn overlay_policy_and_resolve_mcp_invocation_flag() {
        let settings_auto = ComputerUseSettings::default();
        let env = |platform: &str, display, wayland_display, xdg: &str, wsl| OverlayEnvironment {
            platform: platform.to_owned(),
            display,
            wayland_display,
            xdg_session_type: xdg.to_owned(),
            wsl,
        };
        assert!(should_disable_overlay(
            &settings_auto,
            &env("darwin", true, false, "aqua", false)
        ));
        assert!(should_disable_overlay(
            &settings_auto,
            &env("linux", false, false, "wayland", false)
        ));
        assert!(should_disable_overlay(
            &settings_auto,
            &env("linux", true, true, "wayland", true)
        ));
        assert!(should_disable_overlay(
            &settings_auto,
            &env("linux", true, false, "x11", false)
        ));
        assert!(!should_disable_overlay(
            &settings_auto,
            &env("linux", true, true, "wayland", false)
        ));
        assert!(!should_disable_overlay(
            &settings_auto,
            &env("win32", true, false, "", false)
        ));
        let explicit_keep = ComputerUseSettings {
            no_overlay: Some(false),
            ..ComputerUseSettings::default()
        };
        assert!(!should_disable_overlay(
            &explicit_keep,
            &env("darwin", true, false, "aqua", false)
        ));
        let explicit_disable = ComputerUseSettings {
            no_overlay: Some(true),
            ..ComputerUseSettings::default()
        };
        assert!(should_disable_overlay(
            &explicit_disable,
            &env("win32", true, false, "", false)
        ));

        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            profile.join("config.yaml"),
            "computer_use:\n  no_overlay: true\n",
        )
        .unwrap();
        let binary = temp.path().join("cua-driver");
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let binary_text = binary.to_string_lossy().into_owned();
        let runner: Arc<dyn DriverRunner> = Arc::new(FakeRunner::new(vec![
            Ok(CommandOutput {
                status: 0,
                stdout: manifest("0.21.0").to_string(),
                stderr: String::new(),
            }),
            Ok(CommandOutput {
                status: 0,
                stdout: "usage: cua-driver mcp [--no-overlay]\n".to_owned(),
                stderr: String::new(),
            }),
        ]));
        let (_command, args) =
            resolve_mcp_invocation(&profile, &runner, Some(&binary_text)).unwrap();
        assert_eq!(args, vec!["mcp".to_owned(), "--no-overlay".to_owned()]);

        // A driver that does not advertise the flag keeps the plain invocation.
        let runner: Arc<dyn DriverRunner> = Arc::new(FakeRunner::new(vec![
            Ok(CommandOutput {
                status: 0,
                stdout: manifest("0.21.0").to_string(),
                stderr: String::new(),
            }),
            Ok(CommandOutput {
                status: 0,
                stdout: "usage: cua-driver mcp\n".to_owned(),
                stderr: String::new(),
            }),
        ]));
        let (_command, args) =
            resolve_mcp_invocation(&profile, &runner, Some(&binary_text)).unwrap();
        assert_eq!(args, vec!["mcp".to_owned()]);
    }

    #[test]
    fn install_validates_override_contract_and_macos_app_bundle() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join(".env"), "PATH=/nonexistent\n").unwrap();
        let binary = temp.path().join("cua-driver");
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let binary_text = binary.to_string_lossy().into_owned();

        // Broken explicit override is refused and never replaced.
        let runner = FakeRunner::new(vec![]);
        let missing_override = temp.path().join("no-such-cua-driver");
        let outcome = install_cua_driver_for_platform(
            &profile,
            &runner,
            Some(&missing_override.to_string_lossy()),
            false,
            "linux",
        );
        assert!(!outcome.ok);
        assert!(
            outcome
                .message
                .contains("does not resolve to an executable")
        );
        assert!(
            outcome
                .hints
                .iter()
                .any(|hint| hint.contains("Fix or unset"))
        );

        // No override and nothing on PATH: PM acquisition is not ported, fail closed.
        let outcome = install_cua_driver_for_platform(&profile, &runner, None, false, "linux");
        assert!(!outcome.ok);
        assert!(
            outcome
                .message
                .contains("PM did not select a usable cua-driver")
        );

        // Valid override + manifest contract succeeds.
        let runner = FakeRunner::new(vec![Ok(CommandOutput {
            status: 0,
            stdout: manifest("0.21.0").to_string(),
            stderr: String::new(),
        })]);
        let outcome =
            install_cua_driver_for_platform(&profile, &runner, Some(&binary_text), false, "linux");
        assert!(outcome.ok, "{outcome:?}");
        assert!(outcome.message.contains("cua-driver ready: 0.21.0"));

        // Unusable runtime contract names the reason and points at the override.
        let runner = FakeRunner::new(vec![Ok(CommandOutput {
            status: 1,
            stdout: String::new(),
            stderr: "bad flag".to_owned(),
        })]);
        let outcome =
            install_cua_driver_for_platform(&profile, &runner, Some(&binary_text), false, "linux");
        assert!(!outcome.ok);
        assert!(outcome.message.contains("runtime contract is unusable"));
        assert!(outcome.message.contains("bad flag"), "{}", outcome.message);
        assert!(
            outcome
                .hints
                .iter()
                .any(|hint| hint.contains("HERMES_CUA_DRIVER_CMD"))
        );

        // macOS requires CuaDriver.app, then validates the signature and registers it.
        let runner = FakeRunner::new(vec![Ok(CommandOutput {
            status: 0,
            stdout: manifest("0.22.0").to_string(),
            stderr: String::new(),
        })]);
        let bare =
            install_cua_driver_for_platform(&profile, &runner, Some(&binary_text), false, "darwin");
        assert!(!bare.ok);
        assert!(
            bare.message.contains("signed CuaDriver.app"),
            "{}",
            bare.message
        );

        let app = temp.path().join("CuaDriver.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        let app_binary = app.join("Contents/MacOS/cua-driver");
        std::fs::write(&app_binary, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&app_binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runner = FakeRunner::new(vec![
            Ok(CommandOutput {
                status: 0,
                stdout: manifest("0.22.0").to_string(),
                stderr: String::new(),
            }),
            Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: "Identifier=com.trycua.driver\nTeamIdentifier=4YEC26S9KF\n".to_owned(),
            }),
            Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            }),
        ]);
        let outcome = install_cua_driver_for_platform(
            &profile,
            &runner,
            Some(&app_binary.to_string_lossy()),
            true,
            "darwin",
        );
        assert!(outcome.ok, "{outcome:?}");
        assert!(outcome.message.contains("cua-driver ready: 0.22.0"));
        let calls = runner.calls.lock().unwrap();
        assert!(calls.iter().any(|call| call == "manifest"));
        assert!(calls.iter().any(|call| call.starts_with("-dv")));
        assert!(calls.iter().any(|call| call.starts_with("-f")));
    }

    #[test]
    fn sanitized_env_strips_provider_secrets() {
        let env = sanitized_cua_env();
        assert_eq!(
            env.get("CUA_DRIVER_TELEMETRY").map(String::as_str),
            Some("false")
        );
        for key in env.keys() {
            let upper = key.to_ascii_uppercase();
            assert!(!upper.ends_with("_API_KEY"), "{key}");
        }
    }
}

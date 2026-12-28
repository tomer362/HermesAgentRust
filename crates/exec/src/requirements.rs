//! Terminal backend requirement checks (upstream `terminal_backends/backends.py`) and Modal
//! backend selection helpers (`tools/tool_backend_helpers.py`). Checks are driven by an
//! injectable [`RequirementProbe`] so tests can supply fake CLIs/credentials without touching the
//! host environment.

use std::path::{Path, PathBuf};

use hermes_config::terminal::TerminalConfig;

use crate::backend::{BACKEND_NAMES, ExecError};
use crate::docker::{docker_runtime_name, docker_runtime_start_hint};
use crate::remote::vercel::{DEFAULT_DISK_MB, SUPPORTED_RUNTIMES, is_supported_runtime};

pub const DEFAULT_MODAL_MODE: &str = "auto";
pub const VALID_MODAL_MODES: [&str; 3] = ["auto", "direct", "managed"];

/// Host probes used by the requirement checkers. Implementations are cheap and side-effect free
/// (except the binary version probe, which runs the resolved executable with `version`).
pub trait RequirementProbe {
    fn env(&self, name: &str) -> Option<String>;
    fn find_binary(&self, name: &str) -> Option<PathBuf>;
    /// True when `<binary> <arg>` exits 0.
    fn probe_binary(&self, binary: &Path, arg: &str) -> bool;
    /// True when the Python SDK module is importable.
    fn has_module(&self, _module: &str) -> bool {
        false
    }
    /// True when an injected runner/adapter exists for this backend (tests / custom hosts).
    fn has_runner(&self, _backend: &str) -> bool {
        false
    }
    /// Resolve the Docker/Podman executable (`find_docker` install-location fallback on hosts).
    fn find_docker(&self) -> Option<PathBuf> {
        self.find_binary("docker").or_else(|| self.find_binary("podman"))
    }
    fn home_file_exists(&self, relative: &str) -> bool {
        home_dir().join(relative).exists()
    }
    fn managed_tools_enabled(&self) -> bool {
        false
    }
    fn managed_gateway_ready(&self, _vendor: &str) -> bool {
        false
    }
}

/// Probe against the real process environment, PATH and profile home.
#[derive(Default)]
pub struct HostProbe;

impl RequirementProbe for HostProbe {
    fn env(&self, name: &str) -> Option<String> {
        hermes_config::credentials::get(name).or_else(|| std::env::var(name).ok())
    }

    fn find_binary(&self, name: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| is_executable(candidate))
    }

    fn probe_binary(&self, binary: &Path, arg: &str) -> bool {
        std::process::Command::new(binary)
            .arg(arg)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn find_docker(&self) -> Option<PathBuf> {
        crate::docker::find_docker()
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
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

fn unavailable(reason: impl Into<String>) -> ExecError {
    ExecError::Unavailable {
        reason: reason.into(),
        hint: String::new(),
    }
}

/// `coerce_modal_mode`: an invalid/absent mode falls back to `auto`.
pub fn coerce_modal_mode(value: Option<&str>) -> String {
    let mode = value.unwrap_or(DEFAULT_MODAL_MODE).trim().to_lowercase();
    if mode.is_empty() {
        DEFAULT_MODAL_MODE.to_owned()
    } else if VALID_MODAL_MODES.contains(&mode.as_str()) {
        mode
    } else {
        DEFAULT_MODAL_MODE.to_owned()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModalBackendState {
    pub requested_mode: String,
    pub mode: String,
    pub has_direct: bool,
    pub managed_ready: bool,
    pub managed_mode_blocked: bool,
    pub selected_backend: Option<String>,
}

/// `resolve_modal_backend_state`: `direct`/`managed` are exclusive; `auto` prefers managed when
/// available, else direct.
pub fn resolve_modal_backend_state(
    modal_mode: Option<&str>,
    has_direct: bool,
    managed_ready: bool,
    managed_enabled: Option<bool>,
) -> ModalBackendState {
    let requested_mode = coerce_modal_mode(modal_mode);
    let managed_enabled = managed_enabled.unwrap_or(false);
    let managed_ok = managed_enabled && managed_ready;
    let selected_backend = match requested_mode.as_str() {
        "managed" => managed_ok.then(|| "managed".to_owned()),
        "direct" => has_direct.then(|| "direct".to_owned()),
        _ => {
            if managed_ok {
                Some("managed".to_owned())
            } else if has_direct {
                Some("direct".to_owned())
            } else {
                None
            }
        }
    };
    let managed_mode_blocked = requested_mode == "managed" && !managed_enabled;
    ModalBackendState {
        mode: requested_mode.clone(),
        requested_mode,
        has_direct,
        managed_ready,
        managed_mode_blocked,
        selected_backend,
    }
}

pub fn has_direct_modal_credentials(probe: &dyn RequirementProbe) -> bool {
    let non_empty = |name: &str| {
        probe
            .env(name)
            .is_some_and(|value| !value.trim().is_empty())
    };
    if non_empty("MODAL_TOKEN_ID") && non_empty("MODAL_TOKEN_SECRET") {
        return true;
    }
    probe.home_file_exists(".modal.toml")
}

pub fn nous_tool_gateway_unavailable_message(capability: &str) -> String {
    format!(
        "{capability} is unavailable. Run `hermes model` to refresh your Nous Portal login and billing status."
    )
}

/// `(log message, error message)` for a modal state with no selected backend.
pub fn modal_unavailable_reason(
    state: &ModalBackendState,
    managed_enabled: bool,
) -> (String, String) {
    let gateway = nous_tool_gateway_unavailable_message("managed Modal execution");
    if state.managed_mode_blocked || state.mode == "managed" {
        let tail = if state.managed_mode_blocked {
            format!(
                "Nous Tool Gateway access is not currently available and no direct Modal credentials/config were found. {gateway} Choose TERMINAL_MODAL_MODE=direct/auto to use direct Modal credentials."
            )
        } else {
            format!("the managed tool gateway is unavailable. {gateway}")
        };
        return (
            format!("Modal backend selected with TERMINAL_MODAL_MODE=managed, but {tail}"),
            format!("Modal backend is configured for managed mode, but {tail}"),
        );
    }
    if state.mode == "direct" {
        let missing = "no direct Modal credentials/config were found";
        return (
            format!(
                "Modal backend selected with TERMINAL_MODAL_MODE=direct, but {missing}. Configure Modal or choose TERMINAL_MODAL_MODE={}.",
                if managed_enabled {
                    "managed/auto"
                } else {
                    "auto"
                }
            ),
            format!("Modal backend is configured for direct mode, but {missing}."),
        );
    }
    let found = if managed_enabled {
        "or managed tool gateway was found"
    } else {
        "was found"
    };
    let fix = if managed_enabled {
        ", set up the managed gateway, or"
    } else {
        " or"
    };
    (
        format!(
            "Modal backend selected but no direct Modal credentials/config {found}. Configure Modal{fix} choose a different TERMINAL_ENV."
        ),
        format!("Modal backend selected but no direct Modal credentials/config {found}."),
    )
}

fn check_modal(config: &TerminalConfig, probe: &dyn RequirementProbe) -> Result<(), ExecError> {
    let managed_enabled = probe.managed_tools_enabled();
    let has_direct = has_direct_modal_credentials(probe);
    let managed_ready = probe.managed_gateway_ready("modal");
    let state = resolve_modal_backend_state(
        Some(&config.modal_mode),
        has_direct,
        managed_ready,
        Some(managed_enabled),
    );
    if state.selected_backend.as_deref() == Some("managed") {
        if !probe.has_runner("modal") && !probe.has_module("modal") {
            return Err(unavailable(
                "modal is required for direct modal terminal backend. Run hermes setup terminal and select Modal.",
            ));
        }
        return Ok(());
    }
    if state.selected_backend.as_deref() != Some("direct") {
        return Err(unavailable(
            modal_unavailable_reason(&state, managed_enabled).0,
        ));
    }
    if !probe.has_module("modal") && !probe.has_runner("modal") {
        return Err(unavailable(
            "modal is required for direct modal terminal backend. Run hermes setup terminal and select Modal.",
        ));
    }
    Ok(())
}

fn check_vercel(config: &TerminalConfig, probe: &dyn RequirementProbe) -> Result<(), ExecError> {
    let runtime = config.vercel_runtime.trim();
    if !is_supported_runtime(runtime) {
        return Err(unavailable(format!(
            "Vercel Sandbox runtime {runtime:?} is not supported. Set TERMINAL_VERCEL_RUNTIME to one of: {}.",
            SUPPORTED_RUNTIMES.join(", ")
        )));
    }
    if config.container_disk != 0 && config.container_disk != DEFAULT_DISK_MB {
        return Err(unavailable(format!(
            "Vercel Sandbox does not support custom TERMINAL_CONTAINER_DISK={}. Use the default shared setting ({} MB).",
            config.container_disk, DEFAULT_DISK_MB
        )));
    }
    if !probe.has_module("vercel") && !probe.has_runner("vercel_sandbox") {
        return Err(unavailable(
            "vercel is required for the Vercel Sandbox terminal backend. Run hermes setup terminal and select Vercel Sandbox.",
        ));
    }
    let non_empty = |name: &str| {
        probe
            .env(name)
            .is_some_and(|value| !value.trim().is_empty())
    };
    if non_empty("VERCEL_OIDC_TOKEN") {
        return Ok(());
    }
    let present = [
        non_empty("VERCEL_TOKEN"),
        non_empty("VERCEL_PROJECT_ID"),
        non_empty("VERCEL_TEAM_ID"),
    ];
    if present.iter().all(|flag| *flag) {
        return Ok(());
    }
    let head = if present.iter().any(|flag| *flag) {
        "selected with token auth, but VERCEL_TOKEN, VERCEL_PROJECT_ID, and VERCEL_TEAM_ID must all be set together."
    } else {
        "selected but no supported auth configuration was found. Set VERCEL_TOKEN, VERCEL_PROJECT_ID, and VERCEL_TEAM_ID for normal use."
    };
    Err(unavailable(format!(
        "Vercel Sandbox backend {head} VERCEL_OIDC_TOKEN is supported for one-off local development only."
    )))
}

fn check_ssh(config: &TerminalConfig, probe: &dyn RequirementProbe) -> Result<(), ExecError> {
    if config.ssh_host.trim().is_empty() || config.ssh_user.trim().is_empty() {
        return Err(unavailable(
            "the SSH host and user are not configured (TERMINAL_SSH_HOST / TERMINAL_SSH_USER); run `hermes setup terminal` to enter them or pick the 'local' backend",
        ));
    }
    for tool in ["ssh", "scp"] {
        if probe.find_binary(tool).is_none() {
            return Err(unavailable(format!(
                "{} is not installed or not in PATH. Install OpenSSH client: apt install openssh-client",
                tool.to_uppercase()
            )));
        }
    }
    Ok(())
}

fn check_daytona(config: &TerminalConfig, probe: &dyn RequirementProbe) -> Result<(), ExecError> {
    let _ = config;
    let has_key = probe
        .env("DAYTONA_API_KEY")
        .is_some_and(|value| !value.trim().is_empty());
    if !has_key {
        return Err(ExecError::Unavailable {
            reason: "the 'daytona' backend is missing its API key or SDK".to_owned(),
            hint: String::new(),
        });
    }
    if !probe.has_runner("daytona") && !probe.has_module("daytona") {
        return Err(ExecError::Unavailable {
            reason: "the 'daytona' backend is missing its API key or SDK".to_owned(),
            hint: String::new(),
        });
    }
    Ok(())
}

fn check_docker(probe: &dyn RequirementProbe) -> Result<(), ExecError> {
    let Some(docker) = probe.find_docker() else {
        return Err(ExecError::Unavailable {
            reason: "Docker is not installed — no docker executable in PATH or the usual install locations".to_owned(),
            hint: "Install Docker or Podman, or run `hermes setup terminal` to switch backend.".to_owned(),
        });
    };
    if !probe.probe_binary(&docker, "version") {
        let runtime = docker_runtime_name(&docker);
        let hint = docker_runtime_start_hint(&docker);
        let reason = if runtime == "Docker" {
            format!(
                "Docker is installed but the Docker daemon is not running (`{} version` failed)",
                docker.display()
            )
        } else {
            format!(
                "{runtime} is installed but not reachable (`{} version` failed)",
                docker.display()
            )
        };
        return Err(ExecError::Unavailable {
            reason,
            hint: format!(
                "{}{}, or run `hermes setup terminal` to switch backend.",
                hint[..1].to_uppercase(),
                &hint[1..]
            ),
        });
    }
    Ok(())
}

/// Structured requirement status for doctor and `hermes tools terminal`: the backend, whether
/// it can start, the plain-language unavailable reason + hint, and non-secret selection details
/// (Modal direct/managed selection, Vercel auth shape, SSH target, Daytona key/SDK state).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequirementReport {
    pub backend: String,
    pub available: bool,
    pub reason: Option<String>,
    pub hint: Option<String>,
    pub details: Vec<(String, String)>,
}

impl RequirementReport {
    /// Human-readable detail lines (`Key: value`) for diagnostics.
    pub fn detail_lines(&self) -> Vec<String> {
        self.details
            .iter()
            .map(|(label, value)| format!("{label}: {value}"))
            .collect()
    }
}

fn modal_state_for(config: &TerminalConfig, probe: &dyn RequirementProbe) -> ModalBackendState {
    let managed_enabled = probe.managed_tools_enabled();
    let has_direct = has_direct_modal_credentials(probe);
    let managed_ready = probe.managed_gateway_ready("modal");
    resolve_modal_backend_state(
        Some(&config.modal_mode),
        has_direct,
        managed_ready,
        Some(managed_enabled),
    )
}

fn requirement_details(
    name: &str,
    config: &TerminalConfig,
    probe: &dyn RequirementProbe,
) -> Vec<(String, String)> {
    let key_state = |present: bool| {
        if present {
            "set".to_owned()
        } else {
            "not set".to_owned()
        }
    };
    match name {
        "local" => vec![("Backend".into(), "local (host execution)".into())],
        "ssh" => {
            let target = if config.ssh_host.trim().is_empty() || config.ssh_user.trim().is_empty() {
                "(not configured)".to_owned()
            } else {
                format!(
                    "{}@{}:{}",
                    config.ssh_user.trim(),
                    config.ssh_host.trim(),
                    config.ssh_port
                )
            };
            let key = if config.ssh_key.trim().is_empty() {
                "default ssh agent/config".to_owned()
            } else {
                config.ssh_key.trim().to_owned()
            };
            let mut details = vec![
                ("SSH target".into(), target),
                ("SSH key".into(), key),
                (
                    "SSH client".into(),
                    format!(
                        "ssh {}, scp {}",
                        if probe.find_binary("ssh").is_some() {
                            "found"
                        } else {
                            "missing"
                        },
                        if probe.find_binary("scp").is_some() {
                            "found"
                        } else {
                            "missing"
                        }
                    ),
                ),
            ];
            if !config.ssh_agent.trim().is_empty() {
                details.push((
                    "SSH agent".into(),
                    config.ssh_agent.trim().to_owned(),
                ));
            }
            if !config.ssh_options.is_empty() {
                details.push(("SSH options".into(), config.ssh_options.join(", ")));
            }
            details
        }
        "modal" => {
            let state = modal_state_for(config, probe);
            let selected = state
                .selected_backend
                .clone()
                .unwrap_or_else(|| "unavailable".to_owned());
            vec![
                (
                    "Modal selection".into(),
                    format!("{selected} (requested mode: {})", state.requested_mode),
                ),
                (
                    "Modal credentials".into(),
                    format!(
                        "direct {}; managed gateway {}",
                        if state.has_direct { "found" } else { "missing" },
                        if state.managed_ready && probe.managed_tools_enabled() {
                            "ready"
                        } else if state.managed_ready {
                            "not enabled"
                        } else {
                            "unavailable"
                        }
                    ),
                ),
                (
                    "Modal SDK/runner".into(),
                    if probe.has_module("modal") || probe.has_runner("modal") {
                        "available".into()
                    } else {
                        "missing".into()
                    },
                ),
            ]
        }
        "daytona" => vec![
            (
                "Daytona API key".into(),
                key_state(
                    probe
                        .env("DAYTONA_API_KEY")
                        .is_some_and(|value| !value.trim().is_empty()),
                ),
            ),
            (
                "Daytona SDK/runner".into(),
                if probe.has_module("daytona") || probe.has_runner("daytona") {
                    "available".into()
                } else {
                    "missing".into()
                },
            ),
        ],
        "vercel_sandbox" => {
            let non_empty = |name: &str| {
                probe
                    .env(name)
                    .is_some_and(|value| !value.trim().is_empty())
            };
            let oidc = non_empty("VERCEL_OIDC_TOKEN");
            let tuple = [
                non_empty("VERCEL_TOKEN"),
                non_empty("VERCEL_PROJECT_ID"),
                non_empty("VERCEL_TEAM_ID"),
            ];
            let auth = if oidc {
                "OIDC token".to_owned()
            } else if tuple.iter().all(|present| *present) {
                "VERCEL_TOKEN/PROJECT_ID/TEAM_ID tuple".to_owned()
            } else if tuple.iter().any(|present| *present) {
                format!(
                    "partial token tuple ({}/3 set)",
                    tuple.iter().filter(|present| **present).count()
                )
            } else {
                "no supported auth configuration".to_owned()
            };
            let runtime = if config.vercel_runtime.trim().is_empty() {
                "(default image)".to_owned()
            } else {
                config.vercel_runtime.trim().to_owned()
            };
            vec![
                ("Vercel auth".into(), auth),
                ("Vercel runtime".into(), runtime),
                (
                    "Vercel SDK/runner".into(),
                    if probe.has_module("vercel") || probe.has_runner("vercel_sandbox") {
                        "available".into()
                    } else {
                        "missing".into()
                    },
                ),
            ]
        }
        "docker" => vec![
            (
                "Docker CLI".into(),
                if let Some(docker) = probe.find_docker() {
                    format!(
                        "found ({}, daemon probe runs on requirement check)",
                        docker_runtime_name(&docker)
                    )
                } else {
                    "missing".into()
                },
            ),
            ("Docker image".into(), config.docker_image.clone()),
        ],
        other => vec![("Backend".into(), other.to_owned())],
    }
}

/// Run the requirement check with an injectable probe and attach selection details.
pub fn check_requirement_report_with(
    name: &str,
    config: &TerminalConfig,
    probe: &dyn RequirementProbe,
) -> RequirementReport {
    let name = name.trim();
    let name = if name.is_empty() { "local" } else { name };
    let verdict = check_requirements_with(name, config, probe);
    let (available, reason, hint) = match verdict {
        Ok(()) => (true, None, None),
        Err(ExecError::Unavailable { reason, hint }) => (false, Some(reason), Some(hint)),
        Err(other) => (false, Some(other.to_string()), Some(String::new())),
    };
    RequirementReport {
        backend: name.to_owned(),
        available,
        reason,
        hint,
        details: requirement_details(name, config, probe),
    }
}

/// Run the requirement checker for `name` with `config` and `probe`.
pub fn check_requirements_with(
    name: &str,
    config: &TerminalConfig,
    probe: &dyn RequirementProbe,
) -> Result<(), ExecError> {
    let name = name.trim();
    let name = if name.is_empty() { "local" } else { name };
    match name {
        "local" => Ok(()),
        "docker" => check_docker(probe),
        "ssh" => check_ssh(config, probe),
        "modal" => check_modal(config, probe),
        "vercel_sandbox" => check_vercel(config, probe),
        "daytona" => check_daytona(config, probe),
        other if BACKEND_NAMES.contains(&other) => Err(unavailable(format!(
            "the {other:?} backend is not available"
        ))),
        other => Err(ExecError::Unknown(other.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct FakeProbe {
        env: BTreeMap<String, String>,
        binaries: BTreeMap<String, bool>,
        modules: Vec<String>,
        runners: Vec<String>,
        modal_toml: bool,
        managed_enabled: bool,
        managed_ready: bool,
        probe_results: BTreeMap<String, bool>,
    }

    impl RequirementProbe for FakeProbe {
        fn env(&self, name: &str) -> Option<String> {
            self.env.get(name).cloned()
        }
        fn find_binary(&self, name: &str) -> Option<PathBuf> {
            self.binaries
                .get(name)
                .copied()
                .unwrap_or(false)
                .then(|| PathBuf::from(format!("/fake/{name}")))
        }
        fn probe_binary(&self, binary: &Path, arg: &str) -> bool {
            self.probe_results
                .get(&format!("{} {arg}", binary.display()))
                .copied()
                .unwrap_or(false)
        }
        fn has_module(&self, module: &str) -> bool {
            self.modules.iter().any(|name| name == module)
        }
        fn has_runner(&self, backend: &str) -> bool {
            self.runners.iter().any(|name| name == backend)
        }
        fn home_file_exists(&self, relative: &str) -> bool {
            relative == ".modal.toml" && self.modal_toml
        }
        fn managed_tools_enabled(&self) -> bool {
            self.managed_enabled
        }
        fn managed_gateway_ready(&self, _vendor: &str) -> bool {
            self.managed_ready
        }
    }

    #[test]
    fn modal_mode_selection_matches_upstream_rules() {
        assert_eq!(coerce_modal_mode(Some("DIRECT")), "direct");
        assert_eq!(coerce_modal_mode(Some("bogus")), "auto");
        assert_eq!(coerce_modal_mode(None), "auto");
        let state = resolve_modal_backend_state(Some("auto"), true, true, Some(true));
        assert_eq!(state.selected_backend.as_deref(), Some("managed"));
        let state = resolve_modal_backend_state(Some("auto"), true, false, Some(true));
        assert_eq!(state.selected_backend.as_deref(), Some("direct"));
        let state = resolve_modal_backend_state(Some("managed"), true, false, Some(false));
        assert_eq!(state.selected_backend, None);
        assert!(state.managed_mode_blocked);
        let state = resolve_modal_backend_state(Some("direct"), false, true, Some(true));
        assert_eq!(state.selected_backend, None);
        assert!(!state.managed_mode_blocked);
    }

    #[test]
    fn ssh_requires_host_and_user() {
        let mut probe = FakeProbe::default();
        let config = TerminalConfig::default();
        let error = check_requirements_with("ssh", &config, &probe).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("SSH host and user are not configured")
        );
        let config = TerminalConfig {
            ssh_host: "box".into(),
            ssh_user: "dev".into(),
            ssh_port: 2222,
            ssh_agent: "/run/agent.sock".into(),
            ssh_options: vec!["ServerAliveInterval=30".into()],
            ..TerminalConfig::default()
        };
        let error = check_requirements_with("ssh", &config, &probe).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("SSH is not installed or not in PATH")
        );
        assert!(error.to_string().contains("apt install openssh-client"));
        probe.binaries.insert("ssh".into(), true);
        let error = check_requirements_with("ssh", &config, &probe).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("SCP is not installed or not in PATH")
        );
        probe.binaries.insert("scp".into(), true);
        assert!(check_requirements_with("ssh", &config, &probe).is_ok());

        let report = check_requirement_report_with("ssh", &config, &probe);
        assert!(report.available);
        assert!(report.reason.is_none());
        assert!(
            report
                .detail_lines()
                .iter()
                .any(|line| line == "SSH target: dev@box:2222"),
            "{:?}",
            report.details
        );
        assert!(
            report
                .detail_lines()
                .iter()
                .any(|line| line == "SSH client: ssh found, scp found"),
            "{:?}",
            report.details
        );
        assert!(
            report
                .detail_lines()
                .iter()
                .any(|line| line == "SSH agent: /run/agent.sock"),
            "{:?}",
            report.details
        );
        assert!(
            report
                .detail_lines()
                .iter()
                .any(|line| line == "SSH options: ServerAliveInterval=30"),
            "{:?}",
            report.details
        );
    }

    #[test]
    fn docker_requirements_use_injectable_binary_and_version_probe() {
        let config = TerminalConfig::default();
        let probe = FakeProbe::default();
        let error = check_requirements_with("docker", &config, &probe).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Docker is not installed — no docker executable"),
            "{error}"
        );
        let mut stopped = FakeProbe::default();
        stopped.binaries.insert("docker".into(), true);
        let error = check_requirements_with("docker", &config, &stopped).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Docker daemon is not running"),
            "{error}"
        );
        let report = check_requirement_report_with("docker", &config, &stopped);
        assert!(!report.available);
        assert!(
            report
                .detail_lines()
                .iter()
                .any(|line| line == "Docker CLI: found (Docker, daemon probe runs on requirement check)"),
            "{:?}",
            report.details
        );
        let mut ready = FakeProbe::default();
        ready.binaries.insert("podman".into(), true);
        ready
            .probe_results
            .insert("/fake/podman version".into(), true);
        assert!(check_requirements_with("docker", &config, &ready).is_ok());
        let report = check_requirement_report_with("docker", &config, &ready);
        assert!(report.available);
        assert!(
            report
                .detail_lines()
                .iter()
                .any(|line| line.starts_with("Docker CLI: found (Podman,")),
            "{:?}",
            report.details
        );
    }

    #[test]
    fn requirement_report_surfaces_selection_and_auth_details() {
        let mut modal_probe = FakeProbe {
            managed_enabled: true,
            managed_ready: true,
            runners: vec!["modal".into()],
            ..FakeProbe::default()
        };
        modal_probe.env.insert("MODAL_TOKEN_ID".into(), "id".into());
        modal_probe
            .env
            .insert("MODAL_TOKEN_SECRET".into(), "sec".into());
        let config = TerminalConfig::default();
        let report = check_requirement_report_with("modal", &config, &modal_probe);
        assert!(report.available);
        assert!(
            report
                .detail_lines()
                .iter()
                .any(|line| line == "Modal selection: managed (requested mode: auto)"),
            "{:?}",
            report.details
        );

        let mut vercel = FakeProbe {
            runners: vec!["vercel_sandbox".into()],
            ..FakeProbe::default()
        };
        vercel.env.insert("VERCEL_OIDC_TOKEN".into(), "oidc".into());
        let report = check_requirement_report_with("vercel_sandbox", &config, &vercel);
        assert!(report.available);
        assert!(
            report
                .detail_lines()
                .iter()
                .any(|line| line == "Vercel auth: OIDC token"),
            "{:?}",
            report.details
        );
        assert!(
            report
                .detail_lines()
                .iter()
                .any(|line| line == "Vercel SDK/runner: available"),
            "{:?}",
            report.details
        );

        let report = check_requirement_report_with("daytona", &config, &FakeProbe::default());
        assert!(!report.available);
        assert!(
            report
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("missing its API key or SDK"))
        );
        assert!(
            report
                .detail_lines()
                .iter()
                .any(|line| line == "Daytona API key: not set"),
            "{:?}",
            report.details
        );

        let local = check_requirement_report_with("", &config, &FakeProbe::default());
        assert!(local.available);
        assert_eq!(local.backend, "local");
    }

    #[test]
    fn modal_requirements_report_managed_direct_missing_credentials_and_sdk() {
        let config = TerminalConfig::default();
        let mut probe = FakeProbe::default();
        // auto, no credentials or gateway.
        let error = check_requirements_with("modal", &config, &probe).unwrap_err();
        assert!(
            error.to_string().contains(
                "Modal backend selected but no direct Modal credentials/config was found"
            ),
            "{error}"
        );
        // managed without gateway access says why.
        let managed = TerminalConfig {
            modal_mode: "managed".into(),
            ..TerminalConfig::default()
        };
        let error = check_requirements_with("modal", &managed, &probe).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Nous Tool Gateway access is not currently available"),
            "{error}"
        );
        // direct mode without credentials.
        let direct = TerminalConfig {
            modal_mode: "direct".into(),
            ..TerminalConfig::default()
        };
        let error = check_requirements_with("modal", &direct, &probe).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Modal backend selected with TERMINAL_MODAL_MODE=direct, but no direct Modal credentials/config were found"),
            "{error}"
        );
        // direct credentials but no SDK/runner.
        probe.env.insert("MODAL_TOKEN_ID".into(), "id".into());
        probe.env.insert("MODAL_TOKEN_SECRET".into(), "sec".into());
        let error = check_requirements_with("modal", &direct, &probe).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("modal is required for direct modal terminal backend"),
            "{error}"
        );
        // Toll the modal.toml login as direct credentials too.
        let mut toml = FakeProbe {
            modal_toml: true,
            ..FakeProbe::default()
        };
        let error = check_requirements_with("modal", &direct, &toml).unwrap_err();
        assert!(error.to_string().contains("modal is required"), "{error}");
        toml.modules.push("modal".into());
        assert!(check_requirements_with("modal", &direct, &toml).is_ok());
        // Managed ready + injected runner passes.
        let managed_probe = FakeProbe {
            managed_enabled: true,
            managed_ready: true,
            runners: vec!["modal".into()],
            ..FakeProbe::default()
        };
        assert!(check_requirements_with("modal", &managed, &managed_probe).is_ok());
    }

    #[test]
    fn vercel_checks_runtime_disk_sdk_then_auth() {
        let probe = FakeProbe::default();
        let config = TerminalConfig::default();
        let error = check_requirements_with("vercel_sandbox", &config, &probe).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("vercel is required for the Vercel Sandbox terminal backend"),
            "{error}"
        );
        let bad_runtime = TerminalConfig {
            vercel_runtime: "node20".into(),
            ..TerminalConfig::default()
        };
        let error = check_requirements_with("vercel_sandbox", &bad_runtime, &probe).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Vercel Sandbox runtime \"node20\" is not supported"),
            "{error}"
        );
        let bad_disk = TerminalConfig {
            container_disk: 8192,
            ..TerminalConfig::default()
        };
        let error = check_requirements_with("vercel_sandbox", &bad_disk, &probe).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not support custom TERMINAL_CONTAINER_DISK=8192"),
            "{error}"
        );
        let mut sdk = FakeProbe::default();
        sdk.modules.push("vercel".into());
        let error = check_requirements_with("vercel_sandbox", &config, &sdk).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no supported auth configuration was found"),
            "{error}"
        );
        // Partial token tuple reports the together message.
        let mut partial = FakeProbe::default();
        partial.modules.push("vercel".into());
        partial.env.insert("VERCEL_TOKEN".into(), "t".into());
        let error = check_requirements_with("vercel_sandbox", &config, &partial).unwrap_err();
        assert!(
            error.to_string().contains("must all be set together"),
            "{error}"
        );
        partial.env.insert("VERCEL_PROJECT_ID".into(), "p".into());
        partial.env.insert("VERCEL_TEAM_ID".into(), "team".into());
        assert!(check_requirements_with("vercel_sandbox", &config, &partial).is_ok());
        // OIDC is accepted; whitespace runtime is blank.
        let mut oidc = FakeProbe::default();
        oidc.runners.push("vercel_sandbox".into());
        oidc.env.insert("VERCEL_OIDC_TOKEN".into(), "oidc".into());
        let blank = TerminalConfig {
            vercel_runtime: "   ".into(),
            ..TerminalConfig::default()
        };
        assert!(check_requirements_with("vercel_sandbox", &blank, &oidc).is_ok());
    }

    #[test]
    fn daytona_requires_api_key_and_runner_or_sdk() {
        let config = TerminalConfig::default();
        let mut probe = FakeProbe::default();
        let error = check_requirements_with("daytona", &config, &probe).unwrap_err();
        assert!(error.to_string().contains("missing its API key or SDK"));
        probe.env.insert("DAYTONA_API_KEY".into(), "key".into());
        let error = check_requirements_with("daytona", &config, &probe).unwrap_err();
        assert!(error.to_string().contains("missing its API key or SDK"));
        probe.runners.push("daytona".into());
        assert!(check_requirements_with("daytona", &config, &probe).is_ok());
    }

    #[test]
    fn unknown_backend_is_rejected() {
        let error =
            check_requirements_with("bogus", &TerminalConfig::default(), &FakeProbe::default())
                .unwrap_err();
        assert!(matches!(error, ExecError::Unknown(_)));
    }
}

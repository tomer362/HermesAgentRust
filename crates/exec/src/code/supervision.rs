//! Gateway supervision identity seams (`gateway/restart.py`, `hermes_cli/profiles.py`).
//!
//! Upstream gates `execute_code`'s lifecycle guard on `_is_supervised_gateway_process`: the
//! process must carry `_HERMES_GATEWAY=1`, be a supervised launch (launchd `XPC_SERVICE_NAME` /
//! forwarded `HERMES_LAUNCHD_LABEL`, systemd `INVOCATION_ID`, s6, an external-supervisor marker,
//! or the generalized `HERMES_SUPERVISED_CHILD` launcher marker), and own the live gateway PID
//! file. `hermes -p <profile> gateway restart` is blocked only when the named profile is the one
//! running the guard, resolved from the bound home override, `HERMES_PROFILE_NAME`/
//! `HERMES_PROFILE`, or the profile directory layout. All inputs (environment map, platform,
//! PID ownership, filesystem resolution) are explicit/injectable so tests need no real service
//! manager, process table or filesystem.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const EXTERNAL_GATEWAY_SUPERVISOR_ENV: &str = "HERMES_GATEWAY_EXTERNAL_SUPERVISOR";
pub const LAUNCHD_LABEL_ENV: &str = "HERMES_LAUNCHD_LABEL";
pub const SUPERVISED_CHILD_ENV: &str = "HERMES_SUPERVISED_CHILD";
pub const GATEWAY_ENV_MARKER: &str = "_HERMES_GATEWAY";
pub const LAUNCHD_XPC_ENV: &str = "XPC_SERVICE_NAME";
pub const SYSTEMD_INVOCATION_ENV: &str = "INVOCATION_ID";
pub const S6_SUPERVISED_ENV: &str = "HERMES_S6_SUPERVISED_CHILD";
const PROFILE_ID_MAX_LEN: usize = 64;

/// The supervisor identity detected from a process environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GatewaySupervisor {
    Launchd(String),
    Systemd(String),
    S6,
    External,
    SupervisedChild,
}

impl GatewaySupervisor {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Launchd(_) => "launchd",
            Self::Systemd(_) => "systemd",
            Self::S6 => "s6",
            Self::External => "external",
            Self::SupervisedChild => "supervised-child",
        }
    }

    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Launchd(label) | Self::Systemd(label) => Some(label),
            Self::S6 | Self::External | Self::SupervisedChild => None,
        }
    }
}

fn truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn non_empty<'a>(environ: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    environ
        .get(key)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

/// Upstream `launchd_job_label`: an `ai.hermes.*` job label from launchd's own
/// `XPC_SERVICE_NAME` or the stderr-wrapper's forwarded `HERMES_LAUNCHD_LABEL`. App-coalition
/// labels (`application.*`, exported into IDE terminals) are not Hermes jobs.
pub fn launchd_job_label(environ: &BTreeMap<String, String>) -> Option<String> {
    for key in [LAUNCHD_XPC_ENV, LAUNCHD_LABEL_ENV] {
        let label = environ.get(key).map(|value| value.trim()).unwrap_or("");
        if label.starts_with("ai.hermes") {
            return Some(label.to_owned());
        }
    }
    None
}

/// Upstream `launchd_service_label`: launchd is darwin-only; a leaked label elsewhere is ignored.
pub fn launchd_service_label(environ: &BTreeMap<String, String>, platform: &str) -> Option<String> {
    (platform == "darwin")
        .then(|| launchd_job_label(environ))
        .flatten()
}

/// Upstream `is_gateway_supervisor_process`: markers of a manager with a restart policy.
/// `HERMES_SUPERVISED_CHILD` is deliberately excluded (Windows Scheduled Task has no restart
/// policy; it marks a supervised launch only).
pub fn is_gateway_supervisor_process(environ: &BTreeMap<String, String>) -> bool {
    let xpc = environ
        .get(LAUNCHD_XPC_ENV)
        .map(String::as_str)
        .unwrap_or("");
    non_empty(environ, SYSTEMD_INVOCATION_ENV).is_some()
        || non_empty(environ, S6_SUPERVISED_ENV).is_some()
        || (!xpc.is_empty() && xpc != "0")
        || launchd_job_label(environ).is_some()
        || environ
            .get(EXTERNAL_GATEWAY_SUPERVISOR_ENV)
            .is_some_and(|value| truthy(value))
}

/// Upstream `is_supervised_gateway_launch`: a generated service/launcher started this gateway.
pub fn is_supervised_gateway_launch(environ: &BTreeMap<String, String>) -> bool {
    non_empty(environ, SUPERVISED_CHILD_ENV).is_some() || is_gateway_supervisor_process(environ)
}

/// Detect the concrete supervisor identity, if any (for diagnostics). Mirrors the upstream
/// marker precedence but also reports non-`ai.hermes` launchd job labels and the supervised-child
/// launcher marker.
pub fn detect_gateway_supervisor(
    environ: &BTreeMap<String, String>,
    platform: &str,
) -> Option<GatewaySupervisor> {
    if let Some(label) = launchd_job_label(environ) {
        return Some(GatewaySupervisor::Launchd(label));
    }
    if let Some(invocation) = non_empty(environ, SYSTEMD_INVOCATION_ENV) {
        return Some(GatewaySupervisor::Systemd(invocation.to_owned()));
    }
    if non_empty(environ, S6_SUPERVISED_ENV).is_some() {
        return Some(GatewaySupervisor::S6);
    }
    if environ
        .get(EXTERNAL_GATEWAY_SUPERVISOR_ENV)
        .is_some_and(|value| truthy(value))
    {
        return Some(GatewaySupervisor::External);
    }
    if non_empty(environ, SUPERVISED_CHILD_ENV).is_some() {
        return Some(GatewaySupervisor::SupervisedChild);
    }
    if platform == "darwin"
        && let Some(xpc) = non_empty(environ, LAUNCHD_XPC_ENV)
        && xpc != "0"
    {
        return Some(GatewaySupervisor::Launchd(xpc.to_owned()));
    }
    None
}

/// PID-file ownership inputs for [`gateway_supervised_with`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GatewayPidOwnership {
    pub current_pid: u32,
    pub pid_file_pid: Option<u32>,
    pub pid_alive: bool,
}

/// Whether this process is the live supervised gateway itself.
///
/// Upstream requires `_HERMES_GATEWAY=1` plus a supervised launch marker plus live PID-file
/// ownership. The port's gateway does not stamp `_HERMES_GATEWAY`; when that marker is absent,
/// PID-file ownership remains the identity (preserving the existing port behavior), while an
/// inherited `_HERMES_GATEWAY=1` from a CLI/terminal child requires the full upstream launch
/// check so unrelated children are never treated as the supervised gateway.
pub fn gateway_supervised_with(
    environ: &BTreeMap<String, String>,
    ownership: GatewayPidOwnership,
) -> bool {
    if ownership.pid_file_pid != Some(ownership.current_pid) || !ownership.pid_alive {
        return false;
    }
    if environ.get(GATEWAY_ENV_MARKER).map(String::as_str) == Some("1") {
        return is_supervised_gateway_launch(environ);
    }
    true
}

/// Upstream `_PROFILE_ID_RE`-shape validation.
fn valid_profile_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= PROFILE_ID_MAX_LEN
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn same_resolved_path(left: &Path, right: &Path) -> bool {
    left.components().eq(right.components())
}

/// Default Hermes home (`~/.hermes`) from an injectable environment map.
pub fn default_hermes_home(environ: &BTreeMap<String, String>) -> Option<PathBuf> {
    environ
        .get("HOME")
        .or_else(|| environ.get("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(|home| Path::new(home).join(".hermes"))
}

/// Upstream `current_profile_name`: bound `HERMES_HOME` override first; otherwise the launcher
/// env pin (`HERMES_PROFILE_NAME`/`HERMES_PROFILE`) then the profile derived from the active
/// Hermes home (`default`, `profiles/<name>`, or `custom`).
pub fn current_profile_name_with(
    environ: &BTreeMap<String, String>,
    profile_home: Option<&Path>,
    default_home: Option<&Path>,
    home_override: Option<&Path>,
    resolve: &dyn Fn(&Path) -> PathBuf,
) -> Option<String> {
    if home_override.is_none() {
        for key in ["HERMES_PROFILE_NAME", "HERMES_PROFILE"] {
            if let Some(value) = environ
                .get(key)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
            {
                return Some(value.to_owned());
            }
        }
    }
    let home = home_override
        .or(profile_home)
        .or_else(|| environ.get("HERMES_HOME").map(Path::new))
        .or(default_home)?;
    let resolved = resolve(home);
    if let Some(default_home) = default_home
        && same_resolved_path(&resolved, &resolve(default_home))
    {
        return Some("default".to_owned());
    }
    if resolved
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("profiles")
        && let Some(name) = resolved.file_name().and_then(|name| name.to_str())
        && valid_profile_name(name)
    {
        return Some(name.to_owned());
    }
    Some("custom".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn launchd_labels_only_match_hermes_jobs_and_service_requires_darwin() {
        let direct = env(&[("XPC_SERVICE_NAME", "ai.hermes.gateway")]);
        let grandchild = env(&[
            ("XPC_SERVICE_NAME", "0"),
            (LAUNCHD_LABEL_ENV, "ai.hermes.gateway"),
        ]);
        let ide = env(&[
            ("XPC_SERVICE_NAME", "0"),
            (LAUNCHD_LABEL_ENV, "application.com.example.ide.123"),
        ]);
        assert_eq!(
            launchd_job_label(&direct).as_deref(),
            Some("ai.hermes.gateway")
        );
        assert_eq!(
            launchd_job_label(&grandchild).as_deref(),
            Some("ai.hermes.gateway")
        );
        assert_eq!(launchd_job_label(&ide), None);
        assert_eq!(launchd_job_label(&env(&[("XPC_SERVICE_NAME", "0")])), None);
        assert_eq!(
            launchd_service_label(&grandchild, "darwin").as_deref(),
            Some("ai.hermes.gateway")
        );
        assert_eq!(launchd_service_label(&grandchild, "linux"), None);
        assert!(is_gateway_supervisor_process(&direct));
        assert!(is_gateway_supervisor_process(&grandchild));
        assert!(!is_gateway_supervisor_process(&env(&[(
            "XPC_SERVICE_NAME",
            "0"
        )])));
        assert!(!is_gateway_supervisor_process(&ide));
    }

    #[test]
    fn supervisor_markers_distinguish_restart_route_from_supervised_launch() {
        let task = env(&[(SUPERVISED_CHILD_ENV, "1")]);
        assert!(is_supervised_gateway_launch(&task));
        assert!(!is_gateway_supervisor_process(&task));
        assert!(!is_supervised_gateway_launch(&env(&[])));
        assert!(is_supervised_gateway_launch(&env(&[(
            SYSTEMD_INVOCATION_ENV,
            "abc"
        )])));
        assert!(is_gateway_supervisor_process(&env(&[(
            SYSTEMD_INVOCATION_ENV,
            "abc"
        )])));
        assert!(is_gateway_supervisor_process(&env(&[(
            S6_SUPERVISED_ENV,
            "1"
        )])));
        assert!(is_gateway_supervisor_process(&env(&[(
            EXTERNAL_GATEWAY_SUPERVISOR_ENV,
            "true"
        )])));
        assert!(!is_gateway_supervisor_process(&env(&[(
            EXTERNAL_GATEWAY_SUPERVISOR_ENV,
            "false"
        )])));
        assert_eq!(
            detect_gateway_supervisor(
                &env(&[
                    (SYSTEMD_INVOCATION_ENV, "unit-invocation"),
                    (SUPERVISED_CHILD_ENV, "1")
                ]),
                "linux"
            ),
            Some(GatewaySupervisor::Systemd("unit-invocation".to_owned()))
        );
        assert_eq!(
            detect_gateway_supervisor(&env(&[(LAUNCHD_LABEL_ENV, "ai.hermes.gateway")]), "darwin"),
            Some(GatewaySupervisor::Launchd("ai.hermes.gateway".to_owned()))
        );
        assert_eq!(
            detect_gateway_supervisor(&task, "win32"),
            Some(GatewaySupervisor::SupervisedChild)
        );
    }

    #[test]
    fn supervised_gateway_requires_live_pid_ownership_and_launch_markers_when_marked() {
        let owned = GatewayPidOwnership {
            current_pid: 42,
            pid_file_pid: Some(42),
            pid_alive: true,
        };
        let not_owned = GatewayPidOwnership {
            current_pid: 42,
            pid_file_pid: Some(7),
            pid_alive: true,
        };
        let stale = GatewayPidOwnership {
            current_pid: 42,
            pid_file_pid: Some(42),
            pid_alive: false,
        };
        // Legacy port gateway (no `_HERMES_GATEWAY`): PID-file ownership is the identity.
        assert!(gateway_supervised_with(&env(&[]), owned));
        assert!(!gateway_supervised_with(&env(&[]), not_owned));
        assert!(!gateway_supervised_with(&env(&[]), stale));

        let marked = env(&[(GATEWAY_ENV_MARKER, "1"), (SUPERVISED_CHILD_ENV, "1")]);
        assert!(gateway_supervised_with(&marked, owned));
        assert!(!gateway_supervised_with(&marked, not_owned));
        // Inherited `_HERMES_GATEWAY=1` without a launch marker is a CLI child, not the gateway.
        let inherited = env(&[(GATEWAY_ENV_MARKER, "1")]);
        assert!(!gateway_supervised_with(&inherited, owned));
        let systemd = env(&[
            (GATEWAY_ENV_MARKER, "1"),
            (SYSTEMD_INVOCATION_ENV, "invocation-1"),
        ]);
        assert!(gateway_supervised_with(&systemd, owned));
        let launchd = env(&[
            (GATEWAY_ENV_MARKER, "1"),
            (LAUNCHD_LABEL_ENV, "ai.hermes.gateway"),
        ]);
        assert!(gateway_supervised_with(&launchd, owned));
    }

    #[test]
    fn profile_names_follow_override_pin_and_home_layout() {
        let resolve = |path: &Path| path.to_path_buf();
        let default_home = Path::new("/home/user/.hermes");
        assert_eq!(
            current_profile_name_with(
                &env(&[("HERMES_PROFILE_NAME", "zeus")]),
                None,
                Some(default_home),
                None,
                &resolve
            )
            .as_deref(),
            Some("zeus")
        );
        assert_eq!(
            current_profile_name_with(
                &env(&[("HERMES_PROFILE", "zeus")]),
                Some(Path::new("/home/user/.hermes/profiles/venus")),
                Some(default_home),
                Some(Path::new("/home/user/.hermes/profiles/venus")),
                &resolve
            )
            .as_deref(),
            Some("venus"),
            "bound home override wins over the launch env pin"
        );
        assert_eq!(
            current_profile_name_with(
                &env(&[]),
                Some(Path::new("/home/user/.hermes")),
                Some(default_home),
                None,
                &resolve
            )
            .as_deref(),
            Some("default")
        );
        assert_eq!(
            current_profile_name_with(
                &env(&[]),
                Some(Path::new("/home/user/.hermes/profiles/work")),
                Some(default_home),
                None,
                &resolve
            )
            .as_deref(),
            Some("work")
        );
        assert_eq!(
            current_profile_name_with(
                &env(&[]),
                Some(Path::new("/tmp/scratch/profile")),
                Some(default_home),
                None,
                &resolve
            )
            .as_deref(),
            Some("custom")
        );
        assert_eq!(
            current_profile_name_with(
                &env(&[]),
                Some(Path::new("/home/user/.hermes/profiles/weird/name")),
                Some(default_home),
                None,
                &resolve
            )
            .as_deref(),
            Some("custom")
        );
        assert_eq!(
            default_hermes_home(&env(&[("HOME", "/home/user")])),
            Some(PathBuf::from("/home/user/.hermes"))
        );
    }
}

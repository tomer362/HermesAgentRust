//! `hermes status --full` gateway service snapshot (`hermes_cli/status.py::_render_gateway`).
//!
//! The port has no daemon service manager of its own; this derives a read-only snapshot from the
//! profile pid file and any installed service definition (launchd / systemd / Windows / s6) using
//! the shared `gateway_service` context. Rendering is pure so tests can check every verdict row
//! without touching the host service manager.

use std::path::Path;

use crate::gateway_service::paths::{
    ServiceBackend, ServiceContext, TargetOs, profile_name_for_root, state_root_for_profile,
};
use crate::gateway_service::{service_installed, service_running};
use hermes_tools::redact::redact_sensitive_text;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GatewayServiceSnapshot {
    pub running: bool,
    pub manager: String,
    pub pids: Vec<u32>,
    pub service_installed: bool,
    pub service_running: Option<bool>,
    pub served_by_multiplexer: bool,
    pub served_secondaries: Vec<String>,
}

fn host_backend() -> ServiceBackend {
    match TargetOs::detect() {
        TargetOs::Windows => ServiceBackend::Windows,
        TargetOs::MacOs => ServiceBackend::Launchd,
        TargetOs::Linux => {
            if crate::gateway_service::supervision::s6_running_default() {
                ServiceBackend::S6
            } else {
                ServiceBackend::Systemd
            }
        }
    }
}

fn manager_label(backend: ServiceBackend, system: bool) -> &'static str {
    match backend {
        ServiceBackend::Launchd => "launchd",
        ServiceBackend::Systemd if system => "systemd",
        ServiceBackend::Systemd => "systemd (user)",
        ServiceBackend::Windows => "Windows Task Scheduler",
        ServiceBackend::S6 => "s6",
    }
}

/// Read the live profile's gateway service snapshot without mutating state.
pub(crate) fn snapshot(root: &Path) -> GatewayServiceSnapshot {
    let pid = hermes_config::gateway_pid::read(root).filter(hermes_config::gateway_pid::alive);
    let pids: Vec<u32> = pid.iter().map(|record| record.pid).collect();
    let running = !pids.is_empty();
    let state_root = state_root_for_profile(root);
    let profile = profile_name_for_root(root);
    let backend = host_backend();
    let context = ServiceContext::from_environment(
        &state_root,
        root,
        profile.as_deref(),
        Some(backend),
        false,
        None,
    );
    let installed = service_installed(&context);
    let service_running = installed.then(|| {
        let runner = crate::gateway_service::cli::real_runner();
        service_running(&context, &runner)
    });
    snapshot_from_parts(
        running,
        pids,
        manager_label(backend, false).to_owned(),
        installed,
        service_running,
    )
}

fn snapshot_from_parts(
    running: bool,
    pids: Vec<u32>,
    manager: String,
    service_installed: bool,
    service_running: Option<Option<bool>>,
) -> GatewayServiceSnapshot {
    GatewayServiceSnapshot {
        running,
        manager,
        pids,
        service_installed,
        service_running: service_running.flatten(),
        served_by_multiplexer: false,
        served_secondaries: Vec::new(),
    }
}

/// Render the upstream `Gateway Service` rows (`Status`, `Manager`, `PID(s)`, `Service`).
pub(crate) fn render_rows(snapshot: &GatewayServiceSnapshot) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    if !snapshot.running && snapshot.served_by_multiplexer {
        rows.push((
            "Status:".to_owned(),
            "\u{2713} running (via the default-profile multiplexer)".to_owned(),
        ));
        rows.push((
            "Manage with:".to_owned(),
            "hermes gateway status   # from the default profile".to_owned(),
        ));
        return rows;
    }
    rows.push((
        "Status:".to_owned(),
        if snapshot.running {
            "\u{2713} running".to_owned()
        } else {
            "\u{2717} stopped".to_owned()
        },
    ));
    rows.push((
        "Manager:".to_owned(),
        redact_sensitive_text(&snapshot.manager, true),
    ));
    if !snapshot.pids.is_empty() {
        rows.push((
            "PID(s):".to_owned(),
            snapshot
                .pids
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    if snapshot.running && !snapshot.served_secondaries.is_empty() {
        rows.push((
            "Serves:".to_owned(),
            snapshot
                .served_secondaries
                .iter()
                .map(|name| redact_sensitive_text(name, true))
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    if snapshot.service_installed {
        match snapshot.service_running {
            Some(false) if snapshot.running => rows.push((
                "Service:".to_owned(),
                "installed but not managing the current running gateway".to_owned(),
            )),
            Some(false) => rows.push(("Service:".to_owned(), "installed but stopped".to_owned())),
            _ => {}
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_service_rows_cover_running_stopped_and_service_verdicts() {
        let running = snapshot_from_parts(true, vec![4242], "launchd".to_owned(), false, None);
        assert_eq!(
            render_rows(&running),
            vec![
                ("Status:".to_owned(), "\u{2713} running".to_owned()),
                ("Manager:".to_owned(), "launchd".to_owned()),
                ("PID(s):".to_owned(), "4242".to_owned()),
            ]
        );

        let stopped = snapshot_from_parts(
            false,
            Vec::new(),
            "systemd (user)".to_owned(),
            true,
            Some(Some(false)),
        );
        assert_eq!(
            render_rows(&stopped),
            vec![
                ("Status:".to_owned(), "\u{2717} stopped".to_owned()),
                ("Manager:".to_owned(), "systemd (user)".to_owned()),
                ("Service:".to_owned(), "installed but stopped".to_owned()),
            ]
        );

        let mismatch = snapshot_from_parts(
            true,
            vec![7],
            "systemd (user)".to_owned(),
            true,
            Some(Some(false)),
        );
        let rows = render_rows(&mismatch);
        assert!(
            rows.contains(&(
                "Service:".to_owned(),
                "installed but not managing the current running gateway".to_owned()
            )),
            "{rows:?}"
        );

        let mut multiplexed =
            snapshot_from_parts(false, Vec::new(), "launchd".to_owned(), false, None);
        multiplexed.served_by_multiplexer = true;
        let rows = render_rows(&multiplexed);
        assert_eq!(
            rows[0].1,
            "\u{2713} running (via the default-profile multiplexer)"
        );
    }

    #[test]
    fn snapshot_has_no_pids_or_service_when_profile_is_idle() {
        let temp = tempfile::tempdir().unwrap();
        let snapshot = snapshot(temp.path());
        assert!(!snapshot.running, "{snapshot:?}");
        assert!(snapshot.pids.is_empty());
    }
}

//! Service-manager detection and supervision diagnostics for s6 and Windows, shared by
//! `hermes doctor` and tests. Upstream references: `hermes_cli/doctor_platform.py`
//! (`_check_s6_supervision`, `_check_windows_gateway_autostart`) and
//! `hermes_cli/service_manager.py` (`detect_service_manager`, `S6ServiceManager`,
//! `s6_service_up`).

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::CommandRunner;
use super::paths::{ServiceBackend, ServiceContext, TargetOs};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckLevel {
    Ok,
    Info,
    Warn,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SupervisionCheck {
    pub name: String,
    pub level: CheckLevel,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SupervisionReport {
    pub manager: String,
    pub checks: Vec<SupervisionCheck>,
    pub issues: Vec<String>,
}

impl SupervisionReport {
    fn push(&mut self, name: &str, level: CheckLevel, detail: impl Into<String>) {
        self.checks.push(SupervisionCheck {
            name: name.to_owned(),
            level,
            detail: detail.into(),
        });
    }
}

/// True when `/proc/1/comm` is `s6-svscan` and the s6 basedir exists (upstream `_s6_running`).
pub fn s6_running_with(proc_comm: &Path, basedir: &Path) -> bool {
    fs::read_to_string(proc_comm).is_ok_and(|comm| comm.trim() == "s6-svscan") && basedir.is_dir()
}

/// Host s6 detection using the real `/proc/1/comm` + `/run/s6/basedir` probes.
pub fn s6_running_default() -> bool {
    s6_running_with(Path::new("/proc/1/comm"), Path::new("/run/s6/basedir"))
}

/// Detect the host service manager with an injectable runner (for Linux systemd availability).
pub fn detect_service_manager(
    runner: &dyn CommandRunner,
    os: TargetOs,
    proc_comm: &Path,
    basedir: &Path,
) -> Option<ServiceBackend> {
    if s6_running_with(proc_comm, basedir) {
        return Some(ServiceBackend::S6);
    }
    match os {
        TargetOs::Windows => Some(ServiceBackend::Windows),
        TargetOs::MacOs => Some(ServiceBackend::Launchd),
        TargetOs::Linux => runner
            .run("systemctl", &["--version".to_owned()])
            .ok()
            .filter(|output| output.success)
            .map(|_| ServiceBackend::Systemd),
    }
}

fn s6_service_up(runner: &dyn CommandRunner, service_dir: &Path) -> bool {
    runner
        .run(
            "/command/s6-svstat",
            &[
                "-o".to_owned(),
                "up".to_owned(),
                service_dir.display().to_string(),
            ],
        )
        .is_ok_and(|output| output.success && output.stdout.trim() == "true")
}

/// Upstream `_check_s6_supervision`: static services live in the root scandir; per-profile gateway
/// slots live in the unprivileged dynamic scandir.
pub fn check_s6(
    runner: &dyn CommandRunner,
    static_scandir: &Path,
    dynamic_scandir: &Path,
    profile: &str,
) -> SupervisionReport {
    let mut report = SupervisionReport {
        manager: "s6".to_owned(),
        checks: Vec::new(),
        issues: Vec::new(),
    };
    for static_name in ["main-hermes", "dashboard"] {
        let up = s6_service_up(runner, &static_scandir.join(static_name));
        if up {
            report.push(static_name, CheckLevel::Ok, "up");
        } else {
            report.push(
                static_name,
                CheckLevel::Info,
                "down (expected if not enabled via env)",
            );
        }
    }

    let mut slots: Vec<String> = Vec::new();
    match fs::read_dir(dynamic_scandir) {
        Ok(entries) => {
            for entry in entries.filter_map(Result::ok) {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("gateway-")
                    && !name.starts_with('.')
                    && entry.file_type().is_ok_and(|kind| kind.is_dir())
                {
                    slots.push(name.trim_start_matches("gateway-").to_owned());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            report.push(
                "s6 service scandir",
                CheckLevel::Warn,
                format!("could not read {}: {error}", dynamic_scandir.display()),
            );
            report.issues.push(format!(
                "Inspect the s6 service directory: {}",
                dynamic_scandir.display()
            ));
            return report;
        }
    }
    slots.sort();
    slots.dedup();

    if slots.is_empty() {
        report.push(
            "Gateway slots",
            CheckLevel::Info,
            "No gateway registered yet — run `hermes gateway install`",
        );
        if profile != "default" {
            report.push(
                &format!("profile {profile}"),
                CheckLevel::Info,
                "no s6 gateway slot is registered for this profile",
            );
        }
        return report;
    }

    let mut up_slots = Vec::new();
    for slot in &slots {
        let service_name = format!("gateway-{slot}");
        let up = s6_service_up(runner, &dynamic_scandir.join(&service_name));
        if up {
            up_slots.push(slot.clone());
            report.push(&service_name, CheckLevel::Ok, "up");
        } else {
            report.push(&service_name, CheckLevel::Info, "down");
        }
    }
    if up_slots.is_empty() {
        report.push(
            "Gateway slots",
            CheckLevel::Warn,
            format!(
                "No gateway slot is up (0/{} supervision slots: {})",
                slots.len(),
                slots.join(", ")
            ),
        );
        report
            .issues
            .push("Start the gateway service: hermes gateway start".to_owned());
    } else {
        report.push(
            "Gateway slots",
            CheckLevel::Ok,
            format!(
                "{}/{} supervision slot(s) up: {}",
                up_slots.len(),
                slots.len(),
                up_slots.join(", ")
            ),
        );
    }
    if !slots.iter().any(|slot| slot == profile) {
        report.push(
            &format!("profile {profile}"),
            CheckLevel::Info,
            format!(
                "no s6 gateway slot for this profile (registered: {})",
                slots.join(", ")
            ),
        );
    }
    report
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsSupervisionPaths {
    pub task_name: String,
    pub startup_entry: PathBuf,
    pub legacy_startup_entry: PathBuf,
}

impl WindowsSupervisionPaths {
    pub fn from_context(ctx: &ServiceContext) -> Self {
        Self {
            task_name: ctx.windows_task_name(),
            startup_entry: ctx.windows_startup_entry_path(),
            legacy_startup_entry: ctx.windows_legacy_startup_entry_path(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowsTaskState {
    pub registered: bool,
    pub status: Option<String>,
}

/// Query `schtasks` registration + status for the profile's Scheduled Task.
pub fn query_windows_task(runner: &dyn CommandRunner, task_name: &str) -> WindowsTaskState {
    let args = vec![
        "/Query".to_owned(),
        "/TN".to_owned(),
        task_name.to_owned(),
        "/V".to_owned(),
        "/FO".to_owned(),
        "LIST".to_owned(),
    ];
    let Ok(output) = runner.run("schtasks", &args) else {
        return WindowsTaskState::default();
    };
    if !output.success {
        return WindowsTaskState::default();
    }
    let status = output.stdout.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        let key = key.trim().to_ascii_lowercase();
        if key == "status" {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        } else {
            None
        }
    });
    WindowsTaskState {
        registered: true,
        status,
    }
}

/// Upstream `_check_windows_gateway_autostart`: a Scheduled Task and a Startup-folder entry side
/// by side launch the gateway twice.
pub fn check_windows(
    runner: &dyn CommandRunner,
    paths: &WindowsSupervisionPaths,
) -> SupervisionReport {
    let mut report = SupervisionReport {
        manager: "windows".to_owned(),
        checks: Vec::new(),
        issues: Vec::new(),
    };
    let task = query_windows_task(runner, &paths.task_name);
    if task.registered {
        report.push(
            &format!("Scheduled Task registered: {}", paths.task_name),
            CheckLevel::Ok,
            "Task Scheduler supervisor",
        );
        if let Some(status) = &task.status {
            let level = if status.eq_ignore_ascii_case("running") {
                CheckLevel::Ok
            } else {
                CheckLevel::Info
            };
            report.push("Task status", level, status.clone());
        }
    }
    let startup = paths.startup_entry.is_file();
    let legacy = paths.legacy_startup_entry.is_file();
    if task.registered && (startup || legacy) {
        let mut redundant = Vec::new();
        if startup {
            redundant.push(paths.startup_entry.display().to_string());
        }
        if legacy {
            redundant.push(paths.legacy_startup_entry.display().to_string());
        }
        report.push(
            "Redundant gateway login item",
            CheckLevel::Warn,
            format!("({})", redundant.join(", ")),
        );
        report.issues.push(
            "Remove duplicate Windows gateway autostart entries: hermes doctor --fix".to_owned(),
        );
    } else if startup || legacy {
        let path = if startup {
            &paths.startup_entry
        } else {
            &paths.legacy_startup_entry
        };
        report.push(
            &format!("Windows login item installed: {}", path.display()),
            CheckLevel::Ok,
            "Startup folder fallback",
        );
    } else if !task.registered {
        report.push(
            "Gateway service not installed",
            CheckLevel::Info,
            "run `hermes gateway install`",
        );
    }
    report
}

/// Remove Startup-folder entries when the Scheduled Task is the active supervisor; returns removed
/// paths. Refuses when no task is registered so a fallback-only install is never deleted.
pub fn fix_windows_autostart(
    runner: &dyn CommandRunner,
    paths: &WindowsSupervisionPaths,
) -> Result<Vec<String>, String> {
    let state = query_windows_task(runner, &paths.task_name);
    if !state.registered {
        return Err(
            "Scheduled Task is not registered; keeping the Startup folder entry".to_owned(),
        );
    }
    let mut removed = Vec::new();
    for path in [&paths.startup_entry, &paths.legacy_startup_entry] {
        match fs::remove_file(path) {
            Ok(()) => removed.push(path.display().to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("remove {}: {error}", path.display())),
        }
    }
    Ok(removed)
}

/// Build the doctor report for the host's relevant supervisor, or `None` when neither s6 nor
/// Windows supervision applies (preserves existing doctor output on other hosts).
pub fn doctor_report(
    ctx: &ServiceContext,
    runner: &dyn CommandRunner,
) -> Option<SupervisionReport> {
    if ctx.os == TargetOs::Windows {
        return Some(check_windows(
            runner,
            &WindowsSupervisionPaths::from_context(ctx),
        ));
    }
    if s6_running_default() {
        let profile = ctx.profile.as_deref().unwrap_or("default");
        return Some(check_s6(
            runner,
            &ctx.s6_static_scandir,
            &ctx.s6_scandir,
            profile,
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway_service::{CommandOutput, paths::ServiceContext};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        responses: Mutex<Vec<(String, bool, String)>>,
    }

    impl FakeRunner {
        fn respond(&self, program: &str, success: bool, stdout: &str) {
            self.responses
                .lock()
                .unwrap()
                .push((program.to_owned(), success, stdout.to_owned()));
        }

        fn calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, String> {
            self.calls
                .lock()
                .unwrap()
                .push((program.to_owned(), args.to_vec()));
            let response = {
                let mut responses = self.responses.lock().unwrap();
                responses
                    .iter()
                    .position(|(name, _, _)| name == program)
                    .map(|index| responses.remove(index))
            };
            if let Some((_, success, stdout)) = response {
                return Ok(CommandOutput {
                    code: Some(if success { 0 } else { 1 }),
                    success,
                    stdout,
                    stderr: String::new(),
                });
            }
            Ok(CommandOutput {
                code: Some(1),
                success: false,
                stdout: String::new(),
                stderr: "missing".to_owned(),
            })
        }
    }

    #[test]
    fn s6_check_reads_static_services_and_dynamic_slots_separately() {
        let dir = tempfile::tempdir().unwrap();
        let static_dir = dir.path().join("service");
        let dynamic_dir = dir.path().join("hermes-service");
        fs::create_dir_all(&static_dir).unwrap();
        fs::create_dir_all(dynamic_dir.join("gateway-coder")).unwrap();
        fs::create_dir_all(dynamic_dir.join("gateway-ops")).unwrap();

        let runner = FakeRunner::default();
        // Static main-hermes/dashboard responses, then per-slot responses in call order.
        runner.respond("/command/s6-svstat", true, "true\n");
        runner.respond("/command/s6-svstat", true, "true\n");
        runner.respond("/command/s6-svstat", true, "true\n");
        runner.respond("/command/s6-svstat", true, "false\n");

        let report = check_s6(&runner, &static_dir, &dynamic_dir, "coder");
        assert_eq!(report.manager, "s6");
        assert!(report.checks.iter().any(|check| check.name == "main-hermes"
            && check.detail == "up"
            && check.level == CheckLevel::Ok));
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.name == "gateway-coder" && check.level == CheckLevel::Ok)
        );
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.name == "gateway-ops" && check.level == CheckLevel::Info)
        );
        assert!(report.issues.is_empty());

        let calls = runner.calls();
        assert_eq!(
            calls[0].1.last().unwrap(),
            &static_dir.join("main-hermes").display().to_string()
        );
        assert_eq!(
            calls[1].1.last().unwrap(),
            &static_dir.join("dashboard").display().to_string()
        );
        assert!(
            calls[2..].iter().all(|(_, args)| args
                .last()
                .unwrap()
                .starts_with(&dynamic_dir.display().to_string())),
            "{calls:?}"
        );
        // The dynamic scandir is separate from the root-supervised scandir.
        assert!(!dynamic_dir.starts_with(&static_dir));
    }

    #[test]
    fn s6_check_warns_when_slots_exist_but_none_are_up() {
        let dir = tempfile::tempdir().unwrap();
        let static_dir = dir.path().join("service");
        let dynamic_dir = dir.path().join("hermes-service");
        fs::create_dir_all(&static_dir).unwrap();
        fs::create_dir_all(dynamic_dir.join("gateway-coder")).unwrap();

        let runner = FakeRunner::default();
        // main-hermes down, dashboard down, slot down.
        runner.respond("/command/s6-svstat", false, "");
        runner.respond("/command/s6-svstat", false, "");
        runner.respond("/command/s6-svstat", true, "false\n");
        let report = check_s6(&runner, &static_dir, &dynamic_dir, "coder");
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.level == CheckLevel::Warn && check.name == "Gateway slots")
        );
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.contains("hermes gateway start"))
        );
    }

    #[test]
    fn s6_check_reports_missing_slots_and_failed_scandir() {
        let dir = tempfile::tempdir().unwrap();
        let static_dir = dir.path().join("service");
        fs::create_dir_all(&static_dir).unwrap();
        let runner = FakeRunner::default();
        runner.respond("/command/s6-svstat", true, "true\n");
        runner.respond("/command/s6-svstat", true, "true\n");
        let missing = dir.path().join("absent");
        let report = check_s6(&runner, &static_dir, &missing, "coder");
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.detail.contains("No gateway registered"))
        );

        let file_as_dir = dir.path().join("not-a-dir");
        fs::write(&file_as_dir, b"x").unwrap();
        let report = check_s6(&runner, &static_dir, &file_as_dir, "default");
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.level == CheckLevel::Warn)
        );
    }

    #[test]
    fn windows_check_flags_redundant_autostart_and_fix_removes_startup_entry() {
        let dir = tempfile::tempdir().unwrap();
        let startup = dir.path().join("Startup/Hermes_Gateway.vbs");
        let legacy = dir.path().join("Startup/Hermes_Gateway.cmd");
        fs::create_dir_all(startup.parent().unwrap()).unwrap();
        fs::write(&startup, "vbs").unwrap();
        fs::write(&legacy, "cmd").unwrap();
        let paths = WindowsSupervisionPaths {
            task_name: "Hermes_Gateway".to_owned(),
            startup_entry: startup.clone(),
            legacy_startup_entry: legacy.clone(),
        };
        let runner = FakeRunner::default();
        runner.respond(
            "schtasks",
            true,
            "TaskName: \\Hermes_Gateway\nStatus: Running\n",
        );
        let report = check_windows(&runner, &paths);
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.level == CheckLevel::Warn
                    && check.name == "Redundant gateway login item")
        );
        assert_eq!(report.issues.len(), 1);
        assert!(report.issues[0].contains("hermes doctor --fix"));

        runner.respond(
            "schtasks",
            true,
            "TaskName: \\Hermes_Gateway\nStatus: Running\n",
        );
        let removed = fix_windows_autostart(&runner, &paths).unwrap();
        assert_eq!(removed.len(), 2);
        assert!(!startup.exists());
        assert!(!legacy.exists());
    }

    #[test]
    fn windows_fix_refuses_when_only_startup_entry_exists() {
        let dir = tempfile::tempdir().unwrap();
        let startup = dir.path().join("Startup/Hermes_Gateway.vbs");
        fs::create_dir_all(startup.parent().unwrap()).unwrap();
        fs::write(&startup, "vbs").unwrap();
        let paths = WindowsSupervisionPaths {
            task_name: "Hermes_Gateway".to_owned(),
            startup_entry: startup.clone(),
            legacy_startup_entry: dir.path().join("Startup/Hermes_Gateway.cmd"),
        };
        let runner = FakeRunner::default(); // schtasks query fails
        let report = check_windows(&runner, &paths);
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.name.starts_with("Windows login item installed"))
        );
        assert!(fix_windows_autostart(&runner, &paths).is_err());
        assert!(startup.exists());
    }

    #[test]
    fn detect_service_manager_uses_injectable_runner_and_probes() {
        let dir = tempfile::tempdir().unwrap();
        let comm = dir.path().join("comm");
        let basedir = dir.path().join("basedir");
        fs::write(&comm, "s6-svscan\n").unwrap();
        fs::create_dir_all(&basedir).unwrap();
        let runner = FakeRunner::default();
        assert_eq!(
            detect_service_manager(&runner, TargetOs::Linux, &comm, &basedir),
            Some(ServiceBackend::S6)
        );
        assert_eq!(
            detect_service_manager(
                &runner,
                TargetOs::MacOs,
                &dir.path().join("missing"),
                &basedir
            ),
            Some(ServiceBackend::Launchd)
        );
        assert_eq!(
            detect_service_manager(
                &runner,
                TargetOs::Windows,
                &dir.path().join("missing"),
                &basedir
            ),
            Some(ServiceBackend::Windows)
        );
        // Without systemctl available, Linux detection returns None.
        assert_eq!(
            detect_service_manager(
                &runner,
                TargetOs::Linux,
                &dir.path().join("missing"),
                &basedir
            ),
            None
        );
        let runner = FakeRunner::default();
        runner.respond("systemctl", true, "systemd 255\n");
        assert_eq!(
            detect_service_manager(
                &runner,
                TargetOs::Linux,
                &dir.path().join("missing"),
                &basedir
            ),
            Some(ServiceBackend::Systemd)
        );
    }

    #[test]
    fn doctor_report_is_none_off_s6_and_windows() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles/coder");
        fs::create_dir_all(&root).unwrap();
        let ctx = ServiceContext {
            backend: ServiceBackend::Launchd,
            os: TargetOs::MacOs,
            system: false,
            run_as_user: None,
            state_root: dir.path().to_path_buf(),
            profile_root: root,
            profile: Some("coder".to_owned()),
            account_home: dir.path().join("home"),
            executable: dir.path().join("hermes"),
            xdg_config_home: None,
            appdata: None,
            s6_scandir: dir.path().join("s6"),
            s6_static_scandir: dir.path().join("s6-static"),
            uid: Some(501),
            path_env: "/usr/bin:/bin".to_owned(),
            overlay: BTreeMap::new(),
        };
        assert!(doctor_report(&ctx, &FakeRunner::default()).is_none());
    }
}

//! Legacy pre-rename `hermes.service` detection and `hermes gateway migrate-legacy` planning.
//!
//! Ports the bounded slice of upstream `hermes_cli/gateway.py` (`_find_legacy_hermes_units`,
//! `remove_legacy_hermes_units`, `get_installed_systemd_scopes`) with the same explicit unit-name
//! allowlist and ExecStart marker guard so profile/third-party units are never touched.

use std::fs;
use std::path::PathBuf;

use serde::Serialize;

use super::paths::ServiceContext;
use super::{CommandRunner, PlanStep, ServicePlan, apply_plan};

pub const LEGACY_SERVICE_NAMES: [&str; 1] = ["hermes.service"];
pub const LEGACY_UNIT_EXECSTART_MARKERS: [&str; 5] = [
    "hermes_cli.main gateway",
    "hermes_cli/main.py gateway",
    "gateway/run.py",
    " hermes gateway ",
    "/hermes gateway ",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LegacyUnit {
    pub name: String,
    pub path: PathBuf,
    pub system: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LegacyOutcome {
    pub removed: Vec<PathBuf>,
    pub remaining: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

fn system_unit_dir() -> PathBuf {
    std::env::var_os("HERMES_SYSTEMD_SYSTEM_DIR")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("/etc/systemd/system"))
}

pub fn user_unit_dir(ctx: &ServiceContext) -> PathBuf {
    ctx.xdg_config_home
        .clone()
        .unwrap_or_else(|| ctx.account_home.join(".config"))
        .join("systemd")
        .join("user")
}

pub fn legacy_unit_search_paths(ctx: &ServiceContext) -> Vec<(bool, PathBuf)> {
    vec![(false, user_unit_dir(ctx)), (true, system_unit_dir())]
}

/// `[(unit_name, unit_path, is_system)]` for legacy gateway units (explicit name + marker guard).
pub fn find_legacy_units(ctx: &ServiceContext) -> Vec<LegacyUnit> {
    let mut found = Vec::new();
    for (system, base) in legacy_unit_search_paths(ctx) {
        for name in LEGACY_SERVICE_NAMES {
            let path = base.join(name);
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            let text = text.trim_start_matches('\u{feff}');
            if LEGACY_UNIT_EXECSTART_MARKERS
                .iter()
                .any(|marker| text.contains(marker))
            {
                found.push(LegacyUnit {
                    name: name.to_owned(),
                    path,
                    system,
                });
            }
        }
    }
    found
}

pub fn has_legacy_units(ctx: &ServiceContext) -> bool {
    !find_legacy_units(ctx).is_empty()
}

/// Installed gateway systemd scopes (`["user"]`, `["system"]`, or both).
pub fn installed_systemd_scopes(ctx: &ServiceContext) -> Vec<&'static str> {
    let user = user_unit_dir(ctx).join(format!("{}.service", ctx.service_name()));
    let system = system_unit_dir().join(format!("{}.service", ctx.service_name()));
    let mut scopes = Vec::new();
    if user.exists() {
        scopes.push("user");
    }
    if system.exists() && system != user {
        scopes.push("system");
    }
    scopes
}

pub fn has_conflicting_systemd_units(ctx: &ServiceContext) -> bool {
    installed_systemd_scopes(ctx).len() > 1
}

pub fn scope_conflict_warning(ctx: &ServiceContext) -> Option<String> {
    if !has_conflicting_systemd_units(ctx) {
        return None;
    }
    let scopes = installed_systemd_scopes(ctx);
    Some(format!(
        "Both user and system gateway services are installed ({}). Keep one: `hermes gateway uninstall` or `sudo hermes gateway uninstall --system`.",
        scopes.join(" + ")
    ))
}

/// Declarative plan for one scope's legacy units (stop/disable/remove + daemon-reload).
pub fn plan_remove_legacy_units(
    ctx: &ServiceContext,
    units: &[LegacyUnit],
    system: bool,
) -> ServicePlan {
    let mut steps = Vec::new();
    for unit in units.iter().filter(|unit| unit.system == system) {
        let mut prefix: Vec<String> = Vec::new();
        if !system {
            prefix.push("--user".to_owned());
        }
        for (verb, label) in [
            ("stop", "stop legacy unit"),
            ("disable", "disable legacy unit"),
        ] {
            let mut args = prefix.clone();
            args.push(verb.to_owned());
            args.push(unit.name.clone());
            steps.push(PlanStep::Run {
                program: "systemctl".to_owned(),
                args,
                allow_failure: false,
                label: label.to_owned(),
            });
        }
        steps.push(PlanStep::RemovePath {
            path: unit.path.clone(),
            recursive: false,
        });
    }
    if !steps.is_empty() {
        let mut args: Vec<String> = Vec::new();
        if !system {
            args.push("--user".to_owned());
        }
        args.push("daemon-reload".to_owned());
        steps.push(PlanStep::Run {
            program: "systemctl".to_owned(),
            args,
            allow_failure: true,
            label: "reload systemd units".to_owned(),
        });
    }
    ServicePlan {
        action: "migrate-legacy".to_owned(),
        backend: ctx.backend,
        system,
        dry_run: true,
        summary: if system {
            "Remove legacy system-scope hermes.service unit(s)".to_owned()
        } else {
            "Remove legacy user-scope hermes.service unit(s)".to_owned()
        },
        steps,
    }
}

/// Stop, disable and remove legacy units. System-scope units require uid 0; without root they are
/// reported as remaining with the same sudo remediation upstream prints.
pub fn remove_legacy_units(
    ctx: &ServiceContext,
    units: &[LegacyUnit],
    uid: u32,
    runner: &dyn CommandRunner,
) -> LegacyOutcome {
    let mut outcome = LegacyOutcome::default();
    let user_units: Vec<LegacyUnit> = units.iter().filter(|unit| !unit.system).cloned().collect();
    let system_units: Vec<LegacyUnit> = units.iter().filter(|unit| unit.system).cloned().collect();
    if !user_units.is_empty() {
        let plan = plan_remove_legacy_units(ctx, &user_units, false);
        match apply_plan(&plan, runner) {
            Ok(_) => outcome
                .removed
                .extend(user_units.iter().map(|unit| unit.path.clone())),
            Err(error) => {
                outcome
                    .warnings
                    .push(format!("Could not remove legacy user unit(s): {error}"));
                outcome
                    .remaining
                    .extend(user_units.iter().map(|unit| unit.path.clone()));
            }
        }
    }
    if !system_units.is_empty() {
        if uid != 0 {
            outcome.warnings.push(
                "System-scope legacy units require root to remove. Re-run with: sudo hermes gateway migrate-legacy"
                    .to_owned(),
            );
            outcome
                .remaining
                .extend(system_units.iter().map(|unit| unit.path.clone()));
        } else {
            let plan = plan_remove_legacy_units(ctx, &system_units, true);
            match apply_plan(&plan, runner) {
                Ok(_) => outcome
                    .removed
                    .extend(system_units.iter().map(|unit| unit.path.clone())),
                Err(error) => {
                    outcome
                        .warnings
                        .push(format!("Could not remove legacy system unit(s): {error}"));
                    outcome
                        .remaining
                        .extend(system_units.iter().map(|unit| unit.path.clone()));
                }
            }
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway_service::CommandOutput;
    use crate::gateway_service::paths::{ServiceBackend, TargetOs};
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        fail_program: Mutex<Option<String>>,
    }

    impl FakeRunner {
        fn calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &self,
            program: &str,
            args: &[String],
        ) -> std::result::Result<CommandOutput, String> {
            self.calls
                .lock()
                .unwrap()
                .push((program.to_owned(), args.to_vec()));
            if self.fail_program.lock().unwrap().as_deref() == Some(program) {
                return Ok(CommandOutput {
                    code: Some(1),
                    success: false,
                    stdout: String::new(),
                    stderr: "denied".to_owned(),
                });
            }
            Ok(CommandOutput {
                code: Some(0),
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    fn context(root: &Path) -> ServiceContext {
        ServiceContext {
            backend: ServiceBackend::Systemd,
            os: TargetOs::Linux,
            system: false,
            run_as_user: None,
            state_root: root.to_path_buf(),
            profile_root: root.to_path_buf(),
            profile: None,
            account_home: root.join("account"),
            executable: root.join("bin/hermes"),
            xdg_config_home: Some(root.join("xdg")),
            appdata: None,
            s6_scandir: root.join("s6"),
            s6_static_scandir: root.join("s6-static"),
            uid: Some(501),
            path_env: "/usr/bin:/bin".to_owned(),
            overlay: BTreeMap::new(),
        }
    }

    #[test]
    fn discovery_uses_explicit_name_and_execstart_marker() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let user_dir = user_unit_dir(&ctx);
        fs::create_dir_all(&user_dir).unwrap();
        fs::write(
            user_dir.join("hermes.service"),
            "[Service]\nExecStart=/usr/bin/hermes gateway run\n",
        )
        .unwrap();
        // A third-party hermes.service without the marker is ignored.
        let other = dir.path().join("other");
        fs::create_dir_all(&other).unwrap();
        let mut other_ctx = context(&other);
        other_ctx.xdg_config_home = Some(other.join("xdg"));
        let other_dir = user_unit_dir(&other_ctx);
        fs::create_dir_all(&other_dir).unwrap();
        fs::write(
            other_dir.join("hermes.service"),
            "[Service]\nExecStart=/bin/echo hi\n",
        )
        .unwrap();
        assert!(find_legacy_units(&other_ctx).is_empty());
        let units = find_legacy_units(&ctx);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].name, "hermes.service");
        assert!(!units[0].system);
    }

    #[test]
    fn removal_plan_stops_disables_removes_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let user_dir = user_unit_dir(&ctx);
        fs::create_dir_all(&user_dir).unwrap();
        let path = user_dir.join("hermes.service");
        fs::write(&path, "ExecStart=/usr/bin/hermes gateway run\n").unwrap();
        let units = find_legacy_units(&ctx);
        let plan = plan_remove_legacy_units(&ctx, &units, false);
        assert_eq!(plan.action, "migrate-legacy");
        assert!(
            plan.describe()
                .iter()
                .any(|line| line.contains("systemctl --user stop hermes.service")),
            "{:?}",
            plan.describe()
        );
        let runner = FakeRunner::default();
        let outcome = remove_legacy_units(&ctx, &units, 501, &runner);
        assert_eq!(outcome.removed, vec![path.clone()]);
        assert!(outcome.remaining.is_empty());
        assert!(!path.exists());
        let calls = runner.calls();
        assert_eq!(calls[0].0, "systemctl");
        assert_eq!(calls[0].1, vec!["--user", "stop", "hermes.service"]);
        assert_eq!(calls[1].1, vec!["--user", "disable", "hermes.service"]);
        assert_eq!(calls[2].1, vec!["--user", "daemon-reload"]);
    }

    #[test]
    fn system_units_need_root_and_failed_stop_leaves_unit_remaining() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let system_dir = dir.path().join("system-systemd");
        let path = system_dir.join("hermes.service");
        fs::create_dir_all(&system_dir).unwrap();
        fs::write(&path, "ExecStart=/opt/hermes gateway run\n").unwrap();
        // The path lookup honours HERMES_SYSTEMD_SYSTEM_DIR; use explicit units for deterministic tests.
        let units = vec![LegacyUnit {
            name: "hermes.service".to_owned(),
            path: path.clone(),
            system: true,
        }];
        let runner = FakeRunner::default();
        let outcome = remove_legacy_units(&ctx, &units, 501, &runner);
        assert!(outcome.removed.is_empty());
        assert_eq!(outcome.remaining, vec![path.clone()]);
        assert!(outcome.warnings[0].contains("require root"));
        assert!(path.exists());

        let runner = FakeRunner::default();
        *runner.fail_program.lock().unwrap() = Some("systemctl".to_owned());
        let outcome = remove_legacy_units(&ctx, &units, 0, &runner);
        assert!(outcome.removed.is_empty());
        assert_eq!(outcome.remaining, vec![path.clone()]);
        assert!(path.exists());
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("Could not remove"))
        );
    }

    #[test]
    fn conflicting_scopes_are_detected() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let user_dir = user_unit_dir(&ctx);
        fs::create_dir_all(&user_dir).unwrap();
        fs::write(user_dir.join("hermes-gateway.service"), "unit").unwrap();
        assert_eq!(installed_systemd_scopes(&ctx), vec!["user"]);
        assert!(!has_conflicting_systemd_units(&ctx));
        assert!(scope_conflict_warning(&ctx).is_none());
    }
}

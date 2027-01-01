//! CLI orchestration and rendering for `hermes gateway install|uninstall|setup`.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

use anyhow::Result;
use hermes_config::managed;
use serde_json::json;

use super::paths::{ServiceBackend, ServiceContext};
use super::{
    CommandRunner, InstallOptions, SystemCommandRunner, apply_plan, definition_is_current,
    definition_path, plan_install, plan_start, plan_uninstall, plan_windows_startup_fallback,
    service_installed, service_running, windows_access_denied, windows_install_should_fall_back,
};

/// Upstream `gateway_setup_service.SERVICE_INSTALL_QUESTION`.
pub const SERVICE_INSTALL_QUESTION: &str = "Install the gateway service so Hermes starts automatically at login and keeps scheduled jobs and messaging available?";

/// Injectable interactive prompt boundary for `gateway setup` TTY consent.
pub trait SetupConsole {
    fn is_tty(&self) -> bool;
    fn prompt_yes_no(&self, question: &str, default: bool) -> bool;
}

/// Production stdin/stdout console.
pub struct SystemSetupConsole;

impl SetupConsole for SystemSetupConsole {
    fn is_tty(&self) -> bool {
        io::stdin().is_terminal()
    }

    fn prompt_yes_no(&self, question: &str, default: bool) -> bool {
        let hint = if default { "[Y/n]" } else { "[y/N]" };
        print!("{question} {hint} ");
        let _ = io::stdout().flush();
        let mut answer = String::new();
        match io::stdin().lock().read_line(&mut answer) {
            Ok(0) | Err(_) => default,
            Ok(_) => match answer.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => true,
                "n" | "no" => false,
                "" => default,
                _ => default,
            },
        }
    }
}

#[derive(Clone, Debug)]
pub struct InstallCommand {
    pub force: bool,
    pub system: bool,
    pub dry_run: bool,
    pub no_start_now: bool,
    pub no_start_on_login: bool,
    pub if_missing: bool,
    pub force_unit_path: bool,
    pub backend: Option<ServiceBackend>,
    pub run_as_user: Option<String>,
    pub json: bool,
}

#[derive(Clone, Debug)]
pub struct MigrateLegacyCommand {
    pub dry_run: bool,
    pub yes: bool,
    pub json: bool,
}

#[derive(Clone, Debug)]
pub struct UninstallCommand {
    pub system: bool,
    pub dry_run: bool,
    pub backend: Option<ServiceBackend>,
    pub json: bool,
}

#[derive(Clone, Debug)]
pub struct SetupCommand {
    pub install: bool,
    pub decline: bool,
    pub start: bool,
    pub dry_run: bool,
    pub force: bool,
    pub no_start_now: bool,
    pub system: bool,
    pub backend: Option<ServiceBackend>,
    pub run_as_user: Option<String>,
    pub json: bool,
}

fn context(
    root: &Path,
    state_root: &Path,
    profile: Option<&str>,
    backend: Option<ServiceBackend>,
    system: bool,
    run_as_user: Option<String>,
) -> ServiceContext {
    ServiceContext::from_environment(state_root, root, profile, backend, system, run_as_user)
}

fn refuse_if_managed(root: &Path, action: &str) -> bool {
    if let Some(system) = managed::managed_system_for(root) {
        eprintln!(
            "Cannot {action}: this Hermes installation is managed by {system}.\n  Service definitions are owned by the package manager."
        );
        return true;
    }
    false
}

fn refuse_non_root_system_scope(ctx: &ServiceContext, dry_run: bool, action: &str) -> bool {
    if ctx.system && !dry_run && ctx.uid != Some(0) {
        eprintln!(
            "✗ Gateway service needs root for this scope: `{action} --system` requires root.\n  Re-run with sudo, or use a per-user service without --system."
        );
        return true;
    }
    false
}

fn print_plan_human(plan: &super::ServicePlan) {
    for line in plan.describe() {
        println!("  {line}");
    }
}

fn finish_plan(
    plan: &super::ServicePlan,
    runner: &dyn CommandRunner,
    dry_run: bool,
    json: bool,
    success_summary: &str,
    failure_summary: &str,
) -> Result<i32> {
    if json {
        if dry_run {
            let value = json!({
                "ok": true,
                "dry_run": true,
                "plan": plan,
            });
            println!("{}", serde_json::to_string_pretty(&value)?);
            return Ok(0);
        }
        match apply_plan(plan, runner) {
            Ok(outcome) => {
                let value = json!({
                    "ok": true,
                    "dry_run": false,
                    "plan": plan,
                    "executed": outcome.executed,
                    "ignored_failures": outcome.ignored_failures,
                });
                println!("{}", serde_json::to_string_pretty(&value)?);
                Ok(0)
            }
            Err(error) => {
                let value = json!({
                    "ok": false,
                    "dry_run": false,
                    "plan": plan,
                    "error": error,
                });
                println!("{}", serde_json::to_string_pretty(&value)?);
                Ok(1)
            }
        }
    } else {
        print_plan_human(plan);
        if dry_run {
            println!("Dry run: no files or commands changed.");
            return Ok(0);
        }
        match apply_plan(plan, runner) {
            Ok(outcome) => {
                println!(
                    "✓ {success_summary} ({} step(s) applied, {} best-effort failure(s) ignored)",
                    outcome.executed, outcome.ignored_failures
                );
                Ok(0)
            }
            Err(error) => {
                eprintln!("✗ {failure_summary}: {error}");
                Ok(1)
            }
        }
    }
}

/// Apply an install plan, degrading to the Windows Startup-folder fallback when Scheduled Task
/// creation is denied or times out (upstream `_install_startup_fallback` + UAC guidance).
fn finish_install_plan(
    ctx: &ServiceContext,
    plan: &super::ServicePlan,
    runner: &dyn CommandRunner,
    dry_run: bool,
    json: bool,
    success_summary: &str,
    failure_summary: &str,
) -> Result<i32> {
    if ctx.backend != ServiceBackend::Windows || dry_run {
        return finish_plan(
            plan,
            runner,
            dry_run,
            json,
            success_summary,
            failure_summary,
        );
    }
    if json {
        match apply_plan(plan, runner) {
            Ok(outcome) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "dry_run": false,
                        "plan": plan,
                        "executed": outcome.executed,
                        "ignored_failures": outcome.ignored_failures,
                    }))?
                );
                Ok(0)
            }
            Err(error) if windows_install_should_fall_back(&error) => {
                if windows_access_denied(&error) {
                    eprintln!(
                        "⚠ Scheduled Task install needs administrator approval (UAC). Falling back to the Startup folder."
                    );
                }
                let fallback = plan_windows_startup_fallback(ctx);
                match apply_plan(&fallback, runner) {
                    Ok(outcome) => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "dry_run": false,
                                "plan": fallback,
                                "fallback_from": error,
                                "executed": outcome.executed,
                                "ignored_failures": outcome.ignored_failures,
                            }))?
                        );
                        Ok(0)
                    }
                    Err(fallback_error) => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": false,
                                "dry_run": false,
                                "plan": fallback,
                                "error": fallback_error,
                            }))?
                        );
                        Ok(1)
                    }
                }
            }
            Err(error) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": false,
                        "dry_run": false,
                        "plan": plan,
                        "error": error,
                    }))?
                );
                Ok(1)
            }
        }
    } else {
        match apply_plan(plan, runner) {
            Ok(outcome) => {
                println!(
                    "✓ {success_summary} ({} step(s) applied, {} best-effort failure(s) ignored)",
                    outcome.executed, outcome.ignored_failures
                );
                Ok(0)
            }
            Err(error) if windows_install_should_fall_back(&error) => {
                let first_line = error.lines().next().unwrap_or(&error);
                println!(
                    "↻ Scheduled Task install blocked ({first_line}) — using Startup folder fallback"
                );
                if windows_access_denied(&error) {
                    println!(
                        "  Approve the Windows UAC prompt or run this command from an elevated terminal to create the Scheduled Task."
                    );
                }
                let fallback = plan_windows_startup_fallback(ctx);
                print_plan_human(&fallback);
                match apply_plan(&fallback, runner) {
                    Ok(outcome) => {
                        println!(
                            "✓ Windows Startup-folder fallback installed ({} step(s) applied)",
                            outcome.executed
                        );
                        println!("  Start it with `hermes gateway start` when ready.");
                        Ok(0)
                    }
                    Err(fallback_error) => {
                        eprintln!("✗ {failure_summary}: {fallback_error}");
                        Ok(1)
                    }
                }
            }
            Err(error) => {
                eprintln!("✗ {failure_summary}: {error}");
                Ok(1)
            }
        }
    }
}

fn record_choice(root: &Path, choice: &str) -> Result<()> {
    hermes_config::profile_config::set_config_value(
        root,
        "gateway",
        "service_install_choice",
        choice,
    )
}

fn effective_choice(root: &Path) -> Option<String> {
    crate::profiles::read_config(root)
        .ok()
        .and_then(|source| hermes_config::document::merged_config(&source).ok())
        .and_then(|config| {
            hermes_config::document::get_path(&config, "gateway.service_install_choice")
                .ok()
                .flatten()
                .and_then(|value| value.as_str().map(str::to_owned))
        })
}

pub fn run_install(
    root: &Path,
    state_root: &Path,
    profile: Option<&str>,
    options: &InstallCommand,
    runner: &dyn CommandRunner,
) -> Result<i32> {
    if refuse_if_managed(root, "install gateway service") {
        return Ok(0);
    }
    let ctx = context(
        root,
        state_root,
        profile,
        options.backend,
        options.system,
        options.run_as_user.clone(),
    );
    if refuse_non_root_system_scope(&ctx, options.dry_run, "install") {
        return Ok(1);
    }
    if options.if_missing {
        if service_installed(&ctx) {
            println!("✓ Gateway service already installed");
            return Ok(0);
        }
        let choice = effective_choice(root);
        if choice.as_deref() == Some("decline") {
            println!(
                "Gateway service skipped (declined in setup). Install it any time: hermes gateway install"
            );
            return Ok(0);
        }
        let explicit = options.backend.is_some()
            || options.force
            || options.system
            || options.run_as_user.is_some()
            || options.no_start_now
            || options.no_start_on_login
            || options.force_unit_path;
        if choice.as_deref() != Some("install") && !explicit {
            println!("Gateway service not installed. Run: hermes gateway setup --install");
            return Ok(0);
        }
    }
    if !options.json && super::legacy::has_legacy_units(&ctx) {
        let legacy = super::legacy::find_legacy_units(&ctx);
        {
            println!("\u{26a0} Legacy Hermes gateway unit(s) detected from an older install:");
            for unit in &legacy {
                println!(
                    "    {}  ({} scope)",
                    unit.path.display(),
                    if unit.system { "system" } else { "user" }
                );
            }
            println!("  Remove them with: hermes gateway migrate-legacy");
        }
    }
    let plan = match plan_install(
        &ctx,
        InstallOptions {
            force: options.force,
            start_now: !options.no_start_now,
            start_on_login: !options.no_start_on_login,
            force_unit_path: options.force_unit_path,
        },
    ) {
        Ok(plan) => plan,
        Err(error) => {
            if options.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"ok": false, "error": error}))?
                );
            } else {
                eprintln!("✗ Gateway service install refused: {error}");
            }
            return Ok(1);
        }
    };
    let code = finish_install_plan(
        &ctx,
        &plan,
        runner,
        options.dry_run,
        options.json,
        "Gateway service installed",
        "Gateway service install failed",
    )?;
    if code == 0
        && !options.dry_run
        && service_installed(&ctx)
        && let Err(error) = record_choice(root, "install")
    {
        eprintln!("warning: could not record gateway.service_install_choice: {error}");
    }
    Ok(code)
}

pub fn run_uninstall(
    root: &Path,
    state_root: &Path,
    profile: Option<&str>,
    options: &UninstallCommand,
    runner: &dyn CommandRunner,
) -> Result<i32> {
    if refuse_if_managed(root, "uninstall gateway service") {
        return Ok(0);
    }
    if std::env::var_os("HERMES_SUPERVISED_CHILD").is_some()
        || std::env::var_os("HERMES_S6_SUPERVISED_CHILD").is_some()
    {
        eprintln!(
            "Refusing to uninstall the gateway from inside the gateway process.\n  Run this command from a shell outside the running gateway."
        );
        return Ok(1);
    }
    let ctx = context(
        root,
        state_root,
        profile,
        options.backend,
        options.system,
        None,
    );
    if refuse_non_root_system_scope(&ctx, options.dry_run, "uninstall") {
        return Ok(1);
    }
    let plan = match plan_uninstall(&ctx) {
        Ok(plan) => plan,
        Err(error) => {
            if options.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"ok": false, "error": error}))?
                );
            } else {
                eprintln!("✗ Gateway service uninstall refused: {error}");
            }
            return Ok(1);
        }
    };
    finish_plan(
        &plan,
        runner,
        options.dry_run,
        options.json,
        "Gateway service uninstalled",
        "Gateway service uninstall failed",
    )
}

pub fn run_setup(
    root: &Path,
    state_root: &Path,
    profile: Option<&str>,
    options: &SetupCommand,
    runner: &dyn CommandRunner,
) -> Result<i32> {
    let console = SystemSetupConsole;
    run_setup_with_console(root, state_root, profile, options, runner, &console)
}

/// `gateway setup` with an injectable console (tests drive TTY consent through a scripted
/// prompt while production wiring reads stdin).
pub fn run_setup_with_console(
    root: &Path,
    state_root: &Path,
    profile: Option<&str>,
    options: &SetupCommand,
    runner: &dyn CommandRunner,
    console: &dyn SetupConsole,
) -> Result<i32> {
    if refuse_if_managed(root, "run gateway setup") {
        return Ok(0);
    }
    let ctx = context(
        root,
        state_root,
        profile,
        options.backend,
        options.system,
        options.run_as_user.clone(),
    );
    run_setup_context(root, &ctx, options, runner, console)
}

fn run_setup_context(
    root: &Path,
    ctx: &ServiceContext,
    options: &SetupCommand,
    runner: &dyn CommandRunner,
    console: &dyn SetupConsole,
) -> Result<i32> {
    if options.decline {
        record_choice(root, "decline")?;
        println!(
            "Gateway service skipped (declined in setup). Install it any time: hermes gateway install"
        );
        return Ok(0);
    }
    if options.start {
        if refuse_non_root_system_scope(ctx, options.dry_run, "start") {
            return Ok(1);
        }
        if !service_installed(ctx) {
            eprintln!("Gateway service is not installed. Run: hermes gateway setup --install");
            return Ok(1);
        }
        let plan = match plan_start(ctx) {
            Ok(plan) => plan,
            Err(error) => {
                eprintln!("✗ Gateway service start refused: {error}");
                return Ok(1);
            }
        };
        return finish_plan(
            &plan,
            runner,
            options.dry_run,
            options.json,
            "Gateway service started",
            "Gateway service start failed",
        );
    }
    if options.install {
        if refuse_non_root_system_scope(ctx, options.dry_run, "install") {
            return Ok(1);
        }
        let plan = match plan_install(
            ctx,
            InstallOptions {
                force: options.force,
                start_now: !options.no_start_now,
                start_on_login: true,
                force_unit_path: false,
            },
        ) {
            Ok(plan) => plan,
            Err(error) => {
                if options.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({"ok": false, "error": error}))?
                    );
                } else {
                    eprintln!("✗ Gateway service install refused: {error}");
                }
                return Ok(1);
            }
        };
        let code = finish_install_plan(
            ctx,
            &plan,
            runner,
            options.dry_run,
            options.json,
            "Gateway service installed",
            "Gateway service install failed",
        )?;
        if code == 0 && !options.dry_run {
            record_choice(root, "install")?;
        }
        return Ok(code);
    }
    let installed = service_installed(ctx);
    let running = installed.then(|| service_running(ctx, runner)).flatten();
    let current = installed.then(|| definition_is_current(ctx));
    if !installed && !options.json && console.is_tty() {
        let proceed = match effective_choice(root).as_deref() {
            Some("install") => true,
            Some("decline") => {
                println!(
                    "Gateway service skipped (declined in setup). Install it any time: hermes gateway install"
                );
                false
            }
            _ => {
                let yes = console.prompt_yes_no(SERVICE_INSTALL_QUESTION, false);
                record_choice(root, if yes { "install" } else { "decline" })?;
                if !yes {
                    println!(
                        "Gateway service skipped (declined in setup). Install it any time: hermes gateway install"
                    );
                }
                yes
            }
        };
        if proceed {
            if refuse_non_root_system_scope(ctx, options.dry_run, "install") {
                return Ok(1);
            }
            let plan = match plan_install(
                ctx,
                InstallOptions {
                    force: options.force,
                    start_now: !options.no_start_now,
                    start_on_login: true,
                    force_unit_path: false,
                },
            ) {
                Ok(plan) => plan,
                Err(error) => {
                    eprintln!("✗ Gateway service install refused: {error}");
                    return Ok(1);
                }
            };
            let code = finish_install_plan(
                ctx,
                &plan,
                runner,
                options.dry_run,
                options.json,
                "Gateway service installed",
                "Gateway service install failed",
            )?;
            if code == 0 && !options.dry_run {
                record_choice(root, "install")?;
            }
            return Ok(code);
        }
    }
    if options.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "backend": ctx.backend.label(),
                "system": ctx.system,
                "definition": definition_path(ctx).display().to_string(),
                "installed": installed,
                "current": current,
                "running": running,
                "overlay": ctx.overlay,
            }))?
        );
        return Ok(0);
    }
    println!("Gateway service");
    println!("  Backend:     {}", ctx.backend.label());
    println!(
        "  Scope:       {}",
        if ctx.system { "system" } else { "user" }
    );
    println!("  Definition:  {}", definition_path(ctx).display());
    println!("  Installed:   {}", if installed { "yes" } else { "no" });
    if let Some(current) = current {
        println!(
            "  Outdated:    {}",
            if current {
                "no"
            } else {
                "yes (run `hermes gateway install` to repair)"
            }
        );
    }
    println!(
        "  Running:     {}",
        match running {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        }
    );
    if !ctx.overlay.is_empty() {
        let pairs: Vec<String> = ctx
            .overlay
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        println!("  Overlay:     {}", pairs.join(", "));
    }
    if let Some(warning) = super::legacy::scope_conflict_warning(ctx) {
        println!("  \u{26a0} {warning}");
    }
    if !installed {
        println!();
        println!("Install with:  hermes gateway setup --install");
        println!("Or:            hermes gateway install");
    } else if running != Some(true) {
        println!();
        println!("Start with:    hermes gateway start");
    }
    Ok(0)
}

/// `hermes gateway migrate-legacy`: stop, disable and remove legacy `hermes.service` units.
pub fn run_migrate_legacy(
    root: &Path,
    state_root: &Path,
    profile: Option<&str>,
    options: &MigrateLegacyCommand,
    runner: &dyn CommandRunner,
) -> Result<i32> {
    if refuse_if_managed(root, "migrate legacy gateway services") {
        return Ok(0);
    }
    let ctx = context(root, state_root, profile, None, false, None);
    let units = super::legacy::find_legacy_units(&ctx);
    if units.is_empty() {
        if options.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"ok": true, "units": [], "removed": []}))?
            );
        } else {
            println!("No legacy Hermes gateway units found.");
        }
        return Ok(0);
    }
    if options.dry_run {
        let user_plan = super::legacy::plan_remove_legacy_units(&ctx, &units, false);
        let system_plan = super::legacy::plan_remove_legacy_units(&ctx, &units, true);
        if options.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ok": true,
                    "dry_run": true,
                    "units": units,
                    "plans": [user_plan, system_plan],
                }))?
            );
        } else {
            println!("\nLegacy Hermes gateway unit(s) found:");
            for unit in &units {
                println!(
                    "  {}  ({} scope)",
                    unit.path.display(),
                    if unit.system { "system" } else { "user" }
                );
            }
            for line in user_plan
                .describe()
                .into_iter()
                .chain(system_plan.describe())
            {
                println!("  {line}");
            }
            println!("(dry-run — nothing removed)");
        }
        return Ok(0);
    }
    if !options.yes {
        println!("\nLegacy Hermes gateway unit(s) found:");
        for unit in &units {
            println!(
                "  {}  ({} scope)",
                unit.path.display(),
                if unit.system { "system" } else { "user" }
            );
        }
        print!("\nRemove these legacy units? [Y/n] ");
        let _ = io::stdout().flush();
        let mut answer = String::new();
        let read = io::stdin().lock().read_line(&mut answer);
        let answer = answer.trim().to_ascii_lowercase();
        if read.is_ok() && matches!(answer.as_str(), "n" | "no") {
            println!("Skipped. Run again with: hermes gateway migrate-legacy");
            return Ok(0);
        }
    }
    let uid = ctx.uid.unwrap_or(0);
    let outcome = super::legacy::remove_legacy_units(&ctx, &units, uid, runner);
    if options.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": outcome.remaining.is_empty(),
                "units": units,
                "removed": outcome.removed,
                "remaining": outcome.remaining,
                "warnings": outcome.warnings,
            }))?
        );
    } else {
        for path in &outcome.removed {
            println!("  \u{2713} Removed {}", path.display());
        }
        for warning in &outcome.warnings {
            println!("  \u{26a0} {warning}");
        }
        if outcome.remaining.is_empty() {
            println!("Removed {} legacy unit(s).", outcome.removed.len());
        } else {
            println!(
                "{} legacy unit(s) still present — see messages above.",
                outcome.remaining.len()
            );
        }
    }
    Ok(0)
}

/// Convenience wrapper used by tests.
pub fn real_runner() -> SystemCommandRunner {
    SystemCommandRunner
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway_service::CommandOutput;
    use crate::gateway_service::paths::TargetOs;
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;

    struct RecordingRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        fail_schtasks: bool,
    }

    impl CommandRunner for RecordingRunner {
        fn run(&self, program: &str, args: &[String]) -> Result<CommandOutput, String> {
            self.calls
                .lock()
                .unwrap()
                .push((program.to_owned(), args.to_vec()));
            if self.fail_schtasks && program == "schtasks" {
                return Ok(CommandOutput {
                    code: Some(1),
                    success: false,
                    stdout: String::new(),
                    stderr: "ERROR: Access is denied.".to_owned(),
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

    struct ScriptedConsole {
        tty: bool,
        answer: bool,
        prompts: Cell<usize>,
    }

    impl SetupConsole for ScriptedConsole {
        fn is_tty(&self) -> bool {
            self.tty
        }

        fn prompt_yes_no(&self, question: &str, default: bool) -> bool {
            assert!(
                question.contains("Install the gateway service"),
                "{question}"
            );
            assert!(!default);
            self.prompts.set(self.prompts.get() + 1);
            self.answer
        }
    }

    fn setup_context(
        backend: ServiceBackend,
        root: &Path,
        state_root: &Path,
        profile: Option<&str>,
    ) -> ServiceContext {
        let profile_root = match profile {
            Some(name) => state_root.join("profiles").join(name),
            None => state_root.to_path_buf(),
        };
        ServiceContext {
            backend,
            os: match backend {
                ServiceBackend::Launchd => TargetOs::MacOs,
                ServiceBackend::Windows => TargetOs::Windows,
                _ => TargetOs::Linux,
            },
            system: false,
            run_as_user: None,
            state_root: state_root.to_path_buf(),
            profile_root,
            profile: profile.map(str::to_owned),
            account_home: root.join("home"),
            executable: root.join("bin/hermes"),
            xdg_config_home: Some(root.join("xdg")),
            appdata: Some(root.join("appdata")),
            s6_scandir: root.join("s6"),
            s6_static_scandir: root.join("s6-static"),
            uid: Some(501),
            path_env: "/usr/bin:/bin".to_owned(),
            overlay: BTreeMap::new(),
        }
    }

    fn setup_options(backend: ServiceBackend) -> SetupCommand {
        SetupCommand {
            install: false,
            decline: false,
            start: false,
            dry_run: false,
            force: false,
            no_start_now: false,
            system: false,
            backend: Some(backend),
            run_as_user: None,
            json: false,
        }
    }

    fn seed_profile(state_root: &Path, root: &Path) -> PathBuf {
        let profile = state_root.join("profiles/coder");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("config.yaml"), "model:\n  default: test\n").unwrap();
        let _ = root;
        profile
    }

    #[test]
    fn setup_tty_consent_installs_and_records_install_choice() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let state_root = root.join("state");
        let profile = seed_profile(&state_root, root);
        let ctx = setup_context(ServiceBackend::Systemd, root, &state_root, Some("coder"));
        let runner = RecordingRunner {
            calls: Mutex::new(Vec::new()),
            fail_schtasks: false,
        };
        let console = ScriptedConsole {
            tty: true,
            answer: true,
            prompts: Cell::new(0),
        };
        let code = run_setup_context(
            &profile,
            &ctx,
            &setup_options(ServiceBackend::Systemd),
            &runner,
            &console,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(console.prompts.get(), 1);
        assert!(ctx.systemd_unit_path().is_file());
        let config = fs::read_to_string(profile.join("config.yaml")).unwrap();
        assert!(
            config.contains("service_install_choice: install"),
            "{config}"
        );
        let calls = runner.calls.lock().unwrap();
        assert!(
            calls.iter().any(|(program, args)| program == "systemctl"
                && args.contains(&"daemon-reload".to_owned())),
            "{calls:?}"
        );
    }

    #[test]
    fn setup_tty_decline_records_decline_without_writing_service() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let state_root = root.join("state");
        let profile = seed_profile(&state_root, root);
        let ctx = setup_context(ServiceBackend::Launchd, root, &state_root, Some("coder"));
        let runner = RecordingRunner {
            calls: Mutex::new(Vec::new()),
            fail_schtasks: false,
        };
        let console = ScriptedConsole {
            tty: true,
            answer: false,
            prompts: Cell::new(0),
        };
        let code = run_setup_context(
            &profile,
            &ctx,
            &setup_options(ServiceBackend::Launchd),
            &runner,
            &console,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(console.prompts.get(), 1);
        assert!(!ctx.launchd_plist_path().exists());
        let config = fs::read_to_string(profile.join("config.yaml")).unwrap();
        assert!(
            config.contains("service_install_choice: decline"),
            "{config}"
        );
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn setup_non_tty_reports_status_without_prompting_or_recording_choice() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let state_root = root.join("state");
        let profile = seed_profile(&state_root, root);
        let ctx = setup_context(ServiceBackend::Systemd, root, &state_root, Some("coder"));
        let runner = RecordingRunner {
            calls: Mutex::new(Vec::new()),
            fail_schtasks: false,
        };
        let console = ScriptedConsole {
            tty: false,
            answer: true,
            prompts: Cell::new(0),
        };
        let code = run_setup_context(
            &profile,
            &ctx,
            &setup_options(ServiceBackend::Systemd),
            &runner,
            &console,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(console.prompts.get(), 0);
        let config = fs::read_to_string(profile.join("config.yaml")).unwrap();
        assert!(!config.contains("service_install_choice"), "{config}");
    }

    #[test]
    fn setup_install_records_saved_install_choice_without_prompt_and_windows_uac_falls_back() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let state_root = root.join("state");
        let profile = seed_profile(&state_root, root);
        fs::write(
            profile.join("config.yaml"),
            "model:\n  default: test\ngateway:\n  service_install_choice: install\n",
        )
        .unwrap();
        let ctx = setup_context(ServiceBackend::Windows, root, &state_root, Some("coder"));
        let runner = RecordingRunner {
            calls: Mutex::new(Vec::new()),
            fail_schtasks: true,
        };
        let console = ScriptedConsole {
            tty: true,
            answer: false,
            prompts: Cell::new(0),
        };
        let mut options = setup_options(ServiceBackend::Windows);
        options.install = true;
        let code = run_setup_context(&profile, &ctx, &options, &runner, &console).unwrap();
        assert_eq!(code, 0);
        assert_eq!(console.prompts.get(), 0);
        assert!(ctx.windows_startup_entry_path().is_file());
        let startup = fs::read_to_string(ctx.windows_startup_entry_path()).unwrap();
        assert!(startup.contains("wscript.exe"), "{startup}");
        let calls = runner.calls.lock().unwrap();
        assert!(
            calls.iter().any(
                |(program, args)| program == "schtasks" && args.contains(&"/Create".to_owned())
            ),
            "{calls:?}"
        );
        assert_eq!(calls.len(), 1, "{calls:?}");
    }
}

//! CLI orchestration and rendering for `hermes gateway install|uninstall|setup`.

use std::path::Path;

use anyhow::Result;
use hermes_config::managed;
use serde_json::json;

use super::paths::{ServiceBackend, ServiceContext};
use super::{
    CommandRunner, InstallOptions, SystemCommandRunner, apply_plan, definition_path, plan_install,
    plan_start, plan_uninstall, service_installed, service_running,
};

#[derive(Clone, Debug)]
pub struct InstallCommand {
    pub force: bool,
    pub system: bool,
    pub dry_run: bool,
    pub no_start_now: bool,
    pub no_start_on_login: bool,
    pub if_missing: bool,
    pub backend: Option<ServiceBackend>,
    pub run_as_user: Option<String>,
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
            || options.no_start_on_login;
        if choice.as_deref() != Some("install") && !explicit {
            println!("Gateway service not installed. Run: hermes gateway setup --install");
            return Ok(0);
        }
    }
    let plan = match plan_install(
        &ctx,
        InstallOptions {
            force: options.force,
            start_now: !options.no_start_now,
            start_on_login: !options.no_start_on_login,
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
    let code = finish_plan(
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
    if options.decline {
        record_choice(root, "decline")?;
        println!(
            "Gateway service skipped (declined in setup). Install it any time: hermes gateway install"
        );
        return Ok(0);
    }
    if options.start {
        if !service_installed(&ctx) {
            eprintln!("Gateway service is not installed. Run: hermes gateway setup --install");
            return Ok(1);
        }
        let plan = match plan_start(&ctx) {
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
        let plan = match plan_install(
            &ctx,
            InstallOptions {
                force: options.force,
                start_now: !options.no_start_now,
                start_on_login: true,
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
        let code = finish_plan(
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
    let installed = service_installed(&ctx);
    let running = installed.then(|| service_running(&ctx, runner)).flatten();
    if options.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "backend": ctx.backend.label(),
                "system": ctx.system,
                "definition": definition_path(&ctx).display().to_string(),
                "installed": installed,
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
    println!("  Definition:  {}", definition_path(&ctx).display());
    println!("  Installed:   {}", if installed { "yes" } else { "no" });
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

/// Convenience wrapper used by tests.
pub fn real_runner() -> SystemCommandRunner {
    SystemCommandRunner
}

//! `hermes computer-use` — cua-driver status, doctor health matrix and permission helpers.
//!
//! Bounded port of `hermes_cli/subcommands/computer_use.py`: `status` reports the selected
//! cua-driver path, runtime contract checks and TCC/health readiness; `permissions status`
//! reports the normalized permission payload and `permissions grant` launches the driver's
//! LaunchServices request; `doctor` drives `health_report` over stdio MCP with a composite
//! probe fallback. `install` remains upstream/desktop-specific and fails closed.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail};
use clap::Subcommand;
use hermes_config::browser::ComputerUseSettings;
use hermes_tools::computer_use::doctor::{
    DoctorEnvironment, build_doctor_report, render_doctor_text, stdio_transport_opener,
};
use hermes_tools::computer_use::driver::{
    DriverRunner, SystemDriverRunner, install_cua_driver_with, resolve_cua_driver_cmd,
};
use hermes_tools::computer_use::permissions::{
    ComputerUseStatus, TCC_FIELDS, computer_use_status, permission_capabilities,
    request_permissions_grant, stale_tcc_grant_hint,
};
use serde_json::Value;

#[derive(Subcommand)]
pub enum ComputerUseAction {
    /// Check the selected cua-driver and its runtime contract/readiness.
    Status {
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check or (unsupported) grant macOS Accessibility + Screen Recording.
    Permissions {
        #[command(subcommand)]
        action: Option<PermissionsAction>,
    },
    /// Install or repair the cua-driver binary (not ported).
    Install {
        /// Reconcile cua-driver with the pinned package (not ported).
        #[arg(long)]
        upgrade: bool,
    },
    /// Run cua-driver's health_report check matrix (falls back to composite probes).
    Doctor {
        /// Emit JSON.
        #[arg(long)]
        json: bool,
        /// Run only the listed checks (repeatable).
        #[arg(long, action = clap::ArgAction::Append)]
        include: Vec<String>,
        /// Skip the listed checks (repeatable; wins over --include).
        #[arg(long, action = clap::ArgAction::Append)]
        skip: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum PermissionsAction {
    /// Report Accessibility + Screen Recording grant state (read-only).
    Status {
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Request the grants (opens macOS LaunchServices dialog; not ported).
    Grant,
}

fn profile_settings(profile: &Path) -> ComputerUseSettings {
    ComputerUseSettings::parse(
        &hermes_tools::profile_config::read_config(profile).unwrap_or_default(),
    )
    .unwrap_or_default()
}

fn glyph(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "\u{2705}",
        Some(false) => "\u{274c}",
        None => "\u{2022}",
    }
}

fn exit_for(status: &ComputerUseStatus) {
    if status.ready != Some(true) {
        std::process::exit(1);
    }
}

fn print_status(profile: &Path, status: &ComputerUseStatus, json_output: bool) -> Result<()> {
    let settings = profile_settings(profile);
    let capabilities = permission_capabilities(profile, &settings);
    if json_output {
        let mut payload = serde_json::to_value(status)?;
        if let Value::Object(map) = &mut payload {
            map.insert("permission_capabilities".to_owned(), capabilities);
        }
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }
    if !status.platform_supported {
        println!("Computer Use is not supported on {}.", status.platform);
        return Ok(());
    }
    if !status.installed {
        println!("cua-driver: not installed");
        println!("  Run: hermes computer-use install");
    } else {
        println!(
            "cua-driver: {} ({})",
            status.version.as_deref().unwrap_or("installed"),
            status.platform
        );
        if status.can_grant {
            println!("  {} Accessibility", glyph(status.accessibility));
            println!("  {} Screen Recording", glyph(status.screen_recording));
            if status.ready != Some(true) {
                println!("  Grant: hermes computer-use permissions grant");
                let missing: Vec<&str> = TCC_FIELDS
                    .iter()
                    .copied()
                    .filter(|field| {
                        let value = match *field {
                            "accessibility" => status.accessibility,
                            _ => status.screen_recording,
                        };
                        value == Some(false)
                    })
                    .collect();
                let hint = stale_tcc_grant_hint(&missing);
                if !hint.is_empty() {
                    println!("  {hint}");
                }
            }
        } else {
            println!(
                "  {} driver health (no permission toggles on {})",
                glyph(status.ready),
                status.platform
            );
        }
        for check in &status.checks {
            if check.status != "ok" {
                println!("  \u{26a0} {}: {}", check.label, check.message);
            }
        }
        if let Some(error) = &status.error {
            println!("  \u{26a0} {error}");
        }
    }
    println!(
        "  permission mode: {} (manifest {})",
        capabilities["permission_mode"]
            .as_str()
            .unwrap_or("standard"),
        if capabilities["capability_manifest_ok"].as_bool() == Some(true) {
            "ok"
        } else {
            "missing/invalid"
        }
    );
    Ok(())
}

fn print_permissions(status: &ComputerUseStatus, json_output: bool) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(status)?);
        return Ok(());
    }
    if !status.platform_supported {
        println!("Computer Use is not supported on {}.", status.platform);
        return Ok(());
    }
    if !status.installed {
        println!("cua-driver: not installed. Run: hermes computer-use install");
        return Ok(());
    }
    println!(
        "cua-driver: {} ({})",
        status.version.as_deref().unwrap_or("installed"),
        status.platform
    );
    if status.can_grant {
        println!("  {} Accessibility", glyph(status.accessibility));
        println!("  {} Screen Recording", glyph(status.screen_recording));
        if status.ready != Some(true) {
            println!("  Grant: hermes computer-use permissions grant");
        }
    } else {
        println!(
            "  {} driver health (no permission toggles on {})",
            glyph(status.ready),
            status.platform
        );
    }
    for check in &status.checks {
        if check.status != "ok" {
            println!("  \u{26a0} {}: {}", check.label, check.message);
        }
    }
    if let Some(error) = &status.error {
        println!("  \u{26a0} {error}");
    }
    Ok(())
}

pub fn run(profile: &Path, action: Option<ComputerUseAction>) -> Result<()> {
    let runner = SystemDriverRunner;
    match action {
        Some(ComputerUseAction::Status { json }) => {
            let status = computer_use_status(profile, &runner, None);
            print_status(profile, &status, json)?;
            exit_for(&status);
            Ok(())
        }
        Some(ComputerUseAction::Permissions { action }) => match action {
            Some(PermissionsAction::Status { json }) => {
                let status = computer_use_status(profile, &runner, None);
                print_permissions(&status, json)?;
                exit_for(&status);
                Ok(())
            }
            Some(PermissionsAction::Grant) => {
                if cfg!(not(target_os = "macos")) {
                    println!(
                        "Computer Use permissions are a macOS concept; nothing to grant here."
                    );
                    std::process::exit(64);
                }
                println!(
                    "Requesting Accessibility + Screen Recording for CuaDriver.\nmacOS will show a dialog attributed to CuaDriver (com.trycua.driver) — approve it, then return here."
                );
                let outcome = request_permissions_grant(profile, &runner, None);
                if outcome.binary_missing {
                    println!("cua-driver: not installed. Run: hermes computer-use install");
                    std::process::exit(2);
                }
                if !outcome.stdout.is_empty() {
                    print!("{}", outcome.stdout);
                    if !outcome.stdout.ends_with('\n') {
                        println!();
                    }
                }
                if !outcome.stderr.is_empty() {
                    eprint!("{}", outcome.stderr);
                    if !outcome.stderr.ends_with('\n') {
                        eprintln!();
                    }
                }
                std::process::exit(outcome.status);
            }
            None => {
                bail!("hermes computer-use permissions requires a subcommand: `status` or `grant`.")
            }
        },
        Some(ComputerUseAction::Install { upgrade }) => {
            let outcome = install_cua_driver_with(profile, &runner, None, upgrade);
            println!("{}", outcome.message);
            for hint in &outcome.hints {
                println!("  {hint}");
            }
            if !outcome.ok {
                std::process::exit(1);
            }
            Ok(())
        }
        Some(ComputerUseAction::Doctor {
            json,
            include,
            skip,
        }) => {
            let Some(binary) = resolve_cua_driver_cmd(profile, None) else {
                println!(
                    "cua-driver: not installed (looked for 'cua-driver (PATH and canonical install paths)').\n  Run: hermes computer-use install"
                );
                std::process::exit(2);
            };
            let binary_text = binary.to_string_lossy().into_owned();
            let runner: Arc<dyn DriverRunner> = Arc::new(SystemDriverRunner);
            let (_, mut opener) = match stdio_transport_opener(profile, &runner, None) {
                Ok(value) => value,
                Err(error) => {
                    eprintln!("cua-driver health_report failed: {error}");
                    std::process::exit(2);
                }
            };
            let platform = hermes_tools::computer_use::permissions::platform_name();
            let home = std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            let environment = DoctorEnvironment::from_process(&platform, &home);
            match build_doctor_report(
                &binary_text,
                &environment,
                runner.as_ref(),
                &mut opener,
                &include,
                &skip,
            ) {
                Ok(outcome) => {
                    if json {
                        match serde_json::to_string_pretty(&outcome.json_payload()) {
                            Ok(text) => println!("{text}"),
                            Err(error) => {
                                eprintln!("cua-driver health_report failed: {error}");
                                std::process::exit(2);
                            }
                        }
                    } else {
                        println!("{}", render_doctor_text(&outcome, false));
                    }
                    std::process::exit(outcome.exit_code());
                }
                Err(error) => {
                    eprintln!("cua-driver health_report failed: {error}");
                    std::process::exit(2);
                }
            }
        }
        None => bail!(
            "hermes computer-use requires a subcommand: `status`, `doctor`, `permissions status` or `permissions grant` (install remains unsupported)."
        ),
    }
}

//! `hermes computer-use` — cua-driver status and permission capability checks.
//!
//! Bounded port of `hermes_cli/subcommands/computer_use.py`: `status` reports the selected
//! cua-driver path, runtime contract checks and TCC/health readiness; `permissions status`
//! reports the normalized permission payload. `install`, `doctor` (health_report MCP) and
//! `permissions grant` remain upstream/desktop-specific and fail closed with explicit parity
//! errors.

use std::path::Path;

use anyhow::{Result, bail};
use clap::Subcommand;
use hermes_config::browser::ComputerUseSettings;
use hermes_tools::computer_use::driver::SystemDriverRunner;
use hermes_tools::computer_use::permissions::{
    ComputerUseStatus, TCC_FIELDS, computer_use_status, permission_capabilities,
    stale_tcc_grant_hint,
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
    /// Run cua-driver's health_report check matrix (not ported).
    Doctor {
        /// Emit JSON.
        #[arg(long)]
        json: bool,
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
                bail!(
                    "hermes computer-use permissions grant is not supported by this port yet: launching CuaDriver via LaunchServices is not ported."
                )
            }
            None => {
                bail!("hermes computer-use permissions requires a subcommand: `status` or `grant`.")
            }
        },
        Some(ComputerUseAction::Install { .. }) => bail!(
            "hermes computer-use install is not supported by this port yet: the pinned cua-driver package installer is not ported. Install cua-driver yourself and set HERMES_CUA_DRIVER_CMD, or use `hermes tools post-setup cua_driver` to check the install."
        ),
        Some(ComputerUseAction::Doctor { .. }) => bail!(
            "hermes computer-use doctor is not supported by this port yet: driving cua-driver's health_report MCP tool is not ported; use `hermes computer-use status --json` for the runtime contract and health checks."
        ),
        None => bail!(
            "hermes computer-use requires a subcommand: `status`, `permissions status` (install/doctor are not supported by this port yet)."
        ),
    }
}

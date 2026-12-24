//! `hermes browser` — live CDP connect/status helpers plus real-profile parity errors.
//!
//! Upstream `hermes_cli/subcommands/browser.py` only exposes `close-profile`/`export-signins`
//! (still unported: platform/desktop specific). This port adds bounded operator commands for
//! the live `/browser connect` override registry:
//! - `hermes browser connect [url]` validates/probes a CDP endpoint, publishes the profile's
//!   live override and persists `browser.cdp_url` for later processes.
//! - `hermes browser disconnect` clears the live override and `browser.cdp_url`.
//! - `hermes browser status [--json]` reports endpoint source, engine, cloud provider and launch
//!   records.

use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use hermes_config::document as doc;
use hermes_tools::browser;
use hermes_tools::browser::overrides::DEFAULT_BROWSER_CDP_URL;
use serde_json::Value;

#[derive(Subcommand)]
pub enum BrowserAction {
    /// Close the browser locking your real profile (destructive; loses unsaved tabs).
    CloseProfile {
        /// Override the detected default browser (chrome/edge/brave/brave-origin/chromium).
        #[arg(long)]
        browser: Option<String>,
    },
    /// Desktop-only plumbing to export preview sign-ins from the real profile.
    ExportSignins {
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Connect browser tools to a running Chromium-family CDP endpoint (default: 127.0.0.1:9222).
    Connect {
        /// CDP endpoint URL or host:port (ws(s)://.../devtools/browser/<id> kept verbatim).
        url: Option<String>,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Disconnect the live CDP override and clear browser.cdp_url.
    Disconnect,
    /// Show the configured/live CDP endpoint, engine, cloud provider and launch records.
    Status {
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
}

pub async fn run(profile: &Path, action: Option<BrowserAction>) -> Result<()> {
    match action {
        Some(BrowserAction::CloseProfile { .. }) => bail!(
            "hermes browser close-profile is not supported by this port yet: terminating a browser process holding the real profile is not ported."
        ),
        Some(BrowserAction::ExportSignins { .. }) => bail!(
            "hermes browser export-signins is not supported by this port yet: exporting desktop preview sign-ins requires the desktop browser plumbing."
        ),
        Some(BrowserAction::Connect { url, json }) => {
            let raw = url.unwrap_or_else(|| DEFAULT_BROWSER_CDP_URL.to_owned());
            let effective = browser::connect_live_endpoint(profile, &raw)
                .await
                .map_err(anyhow::Error::msg)?;
            persist_config_url(profile, Some(&effective)).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&browser::status_snapshot(profile))?
                );
            } else {
                println!("✓ Connected browser tools to {effective}");
                println!("   endpoint: {effective}");
            }
            Ok(())
        }
        Some(BrowserAction::Disconnect) => {
            browser::disconnect_live_endpoint(profile);
            persist_config_url(profile, None).await?;
            println!("✓ Disconnected browser tools (reverted to configured/default mode)");
            Ok(())
        }
        Some(BrowserAction::Status { json }) => {
            let snapshot = browser::status_snapshot(profile);
            if json {
                println!("{}", serde_json::to_string_pretty(&snapshot)?);
                return Ok(());
            }
            if let Some(endpoint) = snapshot["configured_url"]
                .as_str()
                .filter(|value| !value.is_empty())
            {
                println!(
                    "Browser tools connected ({})",
                    snapshot["source"].as_str().unwrap_or("unknown")
                );
                println!("   endpoint: {endpoint}");
            } else {
                println!(
                    "No CDP endpoint configured (engine: {}, cloud_provider: {})",
                    snapshot["engine"].as_str().unwrap_or("auto"),
                    snapshot["cloud_provider"].as_str().unwrap_or("")
                );
            }
            if let Some(engine) = snapshot["engine"]
                .as_str()
                .filter(|value| *value == "lightpanda")
            {
                println!("   engine: {engine} (spawns `lightpanda serve` per session)");
            }
            let records = snapshot["launch_records"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if !records.is_empty() {
                println!("   launch records: {}", records.len());
            }
            Ok(())
        }
        None => bail!(
            "hermes browser requires a subcommand: `connect`, `disconnect`, `status`, `close-profile` or `export-signins` (real-profile close-profile/export-signins helpers are not supported by this port yet)."
        ),
    }
}

async fn persist_config_url(profile: &Path, url: Option<&str>) -> Result<()> {
    let raw = hermes_tools::profile_config::read_config(profile).unwrap_or_default();
    let updated = match url {
        Some(url) => doc::set_text(
            &raw,
            "browser.cdp_url",
            &Value::String(url.to_owned()),
            false,
        )
        .context("write browser.cdp_url")?,
        None => match doc::unset_text(&raw, "browser.cdp_url")? {
            Some(next) => next,
            None => return Ok(()),
        },
    };
    crate::config_cmd::write_config(profile, &updated)
}

//! `hermes browser` — real-profile browsing helpers.
//!
//! Upstream `hermes_cli/subcommands/browser.py` closes the browser process tree holding the
//! default profile or exports desktop preview sign-ins. Both are platform/desktop specific and
//! remain unported; the command surface stays reachable with explicit parity errors.

use anyhow::{Result, bail};
use clap::Subcommand;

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
}

pub fn run(action: Option<BrowserAction>) -> Result<()> {
    match action {
        Some(BrowserAction::CloseProfile { .. }) => bail!(
            "hermes browser close-profile is not supported by this port yet: terminating a browser process holding the real profile is not ported."
        ),
        Some(BrowserAction::ExportSignins { .. }) => bail!(
            "hermes browser export-signins is not supported by this port yet: exporting desktop preview sign-ins requires the desktop browser plumbing."
        ),
        None => bail!(
            "hermes browser requires a subcommand: `close-profile` or `export-signins` (browser helpers are not supported by this port yet)."
        ),
    }
}

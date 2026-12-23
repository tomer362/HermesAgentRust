//! `hermes connectors` — hosted app connector accounts.
//!
//! Upstream `hermes_cli/subcommands/connectors.py` + `connectors_cmd.py` drive the Nous Portal
//! managed connector client. That hosted client is not ported, so every action answers an
//! explicit parity error while keeping the command, subcommands and aliases discoverable.

use anyhow::{Result, bail};
use clap::Subcommand;

#[derive(Subcommand)]
pub enum ConnectorsAction {
    /// Show every connector and whether it is connected.
    #[command(visible_alias = "ls")]
    List,
    /// Show connected accounts.
    Accounts {
        /// Only show accounts of this app.
        app: Option<String>,
        /// Also show retired accounts.
        #[arg(long)]
        all: bool,
    },
    /// Connect an app account in your browser.
    Connect {
        /// App to connect, for example gmail.
        app: String,
        /// Name for a new account (or the account to repair with --reconnect).
        #[arg(long)]
        alias: Option<String>,
        /// Repair an account that stopped working.
        #[arg(long)]
        reconnect: bool,
        /// With --reconnect, sign in again even if the account is connected.
        #[arg(long)]
        force: bool,
    },
    /// Rename an account.
    Rename {
        /// App the account belongs to.
        app: String,
        /// Current name or label of the account.
        name: String,
        /// New name for the account.
        #[arg(long)]
        to: String,
    },
    /// Remove an account.
    Disconnect {
        /// App the account belongs to.
        app: String,
        /// Name or label of the account to remove.
        #[arg(long)]
        alias: Option<String>,
        /// Skip the confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

pub fn run(_root: &std::path::Path, action: Option<ConnectorsAction>) -> Result<()> {
    let verb = match &action {
        None => "connectors",
        Some(ConnectorsAction::List) => "connectors list",
        Some(ConnectorsAction::Accounts { .. }) => "connectors accounts",
        Some(ConnectorsAction::Connect { .. }) => "connectors connect",
        Some(ConnectorsAction::Rename { .. }) => "connectors rename",
        Some(ConnectorsAction::Disconnect { .. }) => "connectors disconnect",
    };
    bail!(
        "hermes {verb} is not supported by this port yet: hosted app connectors need the Nous Portal managed connector client."
    )
}

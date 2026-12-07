//! `hermes pairing`: list, approve, revoke and clear DM pairing requests, as upstream
//! `hermes_cli/pairing.py`. The store is the selected profile's `platforms/pairing/`.

use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result};
use clap::Subcommand;
use hermes_gateway::pairing::PairingStore;

#[derive(Subcommand)]
pub enum PairingAction {
    /// Show pending pairing requests and approved users.
    List,
    /// Approve a request id (from `pairing list`) or the code the bot sent the user.
    Approve { platform: String, code: String },
    /// Revoke a user's access.
    Revoke { platform: String, user_id: String },
    /// Clear all pending pairing requests.
    ClearPending,
}

fn pad(text: &str, width: usize) -> String {
    format!("{text:<width$}")
}

pub fn run(root: &Path, profile: Option<&str>, action: PairingAction) -> Result<()> {
    let store = PairingStore::open(root, profile).context("open the pairing store")?;
    let mut out = io::stdout().lock();
    match action {
        PairingAction::List => list(&store, &mut out)?,
        PairingAction::Approve { platform, code } => {
            let platform = platform.trim().to_lowercase();
            let code = code.trim();
            let approval = if PairingStore::looks_like_request_id(code) {
                store.approve_request(&platform, code)?
            } else {
                store.approve_code(&platform, &code.to_uppercase())?
            };
            if let Some(approval) = approval {
                let display = if approval.user_name.is_empty() {
                    approval.user_id.clone()
                } else {
                    format!("{} ({})", approval.user_name, approval.user_id)
                };
                writeln!(
                    out,
                    "\n  Approved! User {display} on {platform} can now use the bot~"
                )?;
                writeln!(
                    out,
                    "  They'll be recognized automatically on their next message.\n"
                )?;
            } else if let Some(minutes) = store.lockout_remaining_minutes(&platform) {
                writeln!(
                    out,
                    "\n  Platform '{platform}' is locked out after too many failed approval attempts."
                )?;
                writeln!(out, "  Lockout clears in ~{minutes} minute(s).")?;
                writeln!(
                    out,
                    "  To reset sooner, delete the '_lockout:{platform}' entry from {}\n",
                    store.dir().join("_rate_limits.json").display()
                )?;
            } else {
                writeln!(
                    out,
                    "\n  Pairing request or code '{code}' not found or expired for platform '{platform}'."
                )?;
                writeln!(
                    out,
                    "  Run 'hermes pairing list' to see pending requests.\n"
                )?;
            }
        }
        PairingAction::Revoke { platform, user_id } => {
            let platform = platform.trim().to_lowercase();
            if store.revoke(&platform, &user_id)? {
                writeln!(
                    out,
                    "\n  Revoked access for user {user_id} on {platform}.\n"
                )?;
            } else {
                writeln!(
                    out,
                    "\n  User {user_id} not found in approved list for {platform}.\n"
                )?;
            }
        }
        PairingAction::ClearPending => {
            let count = store.clear_pending(None)?;
            if count > 0 {
                writeln!(out, "\n  Cleared {count} pending pairing request(s).\n")?;
            } else {
                writeln!(out, "\n  No pending requests to clear.\n")?;
            }
        }
    }
    Ok(())
}

fn list(store: &PairingStore, out: &mut impl Write) -> Result<()> {
    let pending = store.list_pending(None)?;
    let approved = store.list_approved(None);
    if pending.is_empty() && approved.is_empty() {
        writeln!(out, "No pairing data found. No one has tried to pair yet~")?;
        return Ok(());
    }
    if pending.is_empty() {
        writeln!(out, "\n  No pending pairing requests.")?;
    } else {
        writeln!(out, "\n  Pending Pairing Requests ({}):", pending.len())?;
        writeln!(
            out,
            "  {} {} {} {} Age",
            pad("Platform", 12),
            pad("Request ID", 18),
            pad("User ID", 20),
            pad("Name", 20)
        )?;
        writeln!(
            out,
            "  {} {} {} {} ---",
            pad("--------", 12),
            pad("----------", 18),
            pad("-------", 20),
            pad("----", 20)
        )?;
        for request in &pending {
            let id = if request.request_id.is_empty() {
                "-"
            } else {
                &request.request_id
            };
            writeln!(
                out,
                "  {} {} {} {} {}m ago",
                pad(&request.platform, 12),
                pad(id, 18),
                pad(&request.user_id, 20),
                pad(&request.user_name, 20),
                request.age_minutes
            )?;
        }
        writeln!(
            out,
            "\n  Approve with: hermes pairing approve <platform> <request-id>"
        )?;
        writeln!(
            out,
            "  The code the bot DM'd the user also works if they relay it."
        )?;
    }
    if approved.is_empty() {
        writeln!(out, "\n  No approved users.")?;
    } else {
        writeln!(out, "\n  Approved Users ({}):", approved.len())?;
        writeln!(
            out,
            "  {} {} {}",
            pad("Platform", 12),
            pad("User ID", 20),
            pad("Name", 20)
        )?;
        writeln!(
            out,
            "  {} {} {}",
            pad("--------", 12),
            pad("-------", 20),
            pad("----", 20)
        )?;
        for user in &approved {
            writeln!(
                out,
                "  {} {} {}",
                pad(&user.platform, 12),
                pad(&user.user_id, 20),
                pad(&user.user_name, 20)
            )?;
        }
    }
    writeln!(out)?;
    Ok(())
}

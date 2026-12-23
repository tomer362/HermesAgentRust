//! `hermes vault` — non-interactive management of the local encrypted profile vault.
//!
//! Mirrors the bounded local-store slice of upstream `hermes_cli/vault.py` and
//! `agent/vault_store.py`: owner-only encrypted files under `<profile>/vault/`, metadata-only
//! listing, explicit value retrieval, removal, and a fail-closed lock/unlock marker. The
//! interactive add wizard, OS keychain migration and browser-autofill metadata are recorded
//! gaps in `SECRETS_VAULT_PARITY.md`.

use std::io::{IsTerminal, Read};
use std::path::Path;

use anyhow::{Result, bail};
use clap::Subcommand;
use hermes_config::credentials;
use hermes_config::vault::{VaultStatus, VaultStore, generate_secret};
use serde_json::json;

#[derive(Subcommand)]
pub enum VaultAction {
    /// Create the vault directory, 0600 key and encrypted empty store.
    Init,
    /// Show vault health, lock state, item count and key permissions (no values).
    Status {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List stored secret names and metadata (never values).
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Store or replace a secret.
    Set {
        name: String,
        /// Secret value (prefer --stdin or --value-env to keep it out of process argv).
        #[arg(value_name = "VALUE")]
        positional_value: Option<String>,
        /// Secret value.
        #[arg(long = "value")]
        value: Option<String>,
        /// Read the value from stdin (trailing CR/LF trimmed).
        #[arg(long)]
        stdin: bool,
        /// Read the value from a profile/process environment variable.
        #[arg(long)]
        value_env: Option<String>,
        /// Generate a random 32-byte hex value.
        #[arg(long)]
        generate: bool,
    },
    /// Print one secret value to stdout.
    Get { name: String },
    /// Remove one secret.
    Remove { name: String },
    /// Lock the vault: reads/writes/resolution fail closed until unlock verifies the key.
    Lock,
    /// Verify the key can decrypt the vault and remove the lock marker.
    Unlock,
}

pub(crate) fn read_secret_input(
    positional: Option<String>,
    flag: Option<String>,
    stdin: bool,
    value_env: Option<&str>,
    generate: bool,
) -> Result<String> {
    let sources = usize::from(positional.is_some())
        + usize::from(flag.is_some())
        + usize::from(stdin)
        + usize::from(value_env.is_some())
        + usize::from(generate);
    if sources > 1 {
        bail!(
            "provide exactly one secret source (--value, --stdin, --value-env, --generate, or positional)"
        );
    }
    let value = if generate {
        generate_secret(32).map_err(|error| anyhow::anyhow!(error))?
    } else if let Some(name) = value_env {
        let value = credentials::get(name)
            .or_else(|| std::env::var(name).ok())
            .ok_or_else(|| anyhow::anyhow!("environment variable '{name}' is not set"))?;
        value
    } else if stdin || (positional.is_none() && flag.is_none() && !std::io::stdin().is_terminal()) {
        let mut buffer = String::new();
        std::io::stdin()
            .read_to_string(&mut buffer)
            .map_err(|error| anyhow::anyhow!("read secret from stdin: {error}"))?;
        buffer.trim_end_matches(['\r', '\n']).to_owned()
    } else if let Some(value) = flag.or(positional) {
        value
    } else {
        bail!("no secret value provided (use --value, --stdin, --value-env, or --generate)");
    };
    if value.is_empty() {
        bail!("secret value is empty");
    }
    Ok(value)
}

fn print_status(status: &VaultStatus) {
    println!(
        "Vault: {}",
        if status.initialized {
            "initialized"
        } else {
            "not initialized"
        }
    );
    if !status.initialized {
        return;
    }
    println!("Locked: {}", if status.locked { "yes" } else { "no" });
    match status.item_count {
        Some(count) => println!("Items: {count}"),
        None if status.locked => println!("Items: (locked)"),
        None => println!("Items: (unavailable)"),
    }
    match (&status.error, status.healthy) {
        (Some(error), _) => println!("Health: error ({error})"),
        (None, Some(true)) => println!("Health: ok"),
        _ => {}
    }
    let mode = status
        .key_mode
        .map(|mode| format!("{:04o}", mode))
        .unwrap_or_else(|| "n/a".to_owned());
    println!(
        "Key: {} ({})",
        status.key_path.display(),
        if status.key_present {
            format!("0600 check: {mode}")
        } else {
            "missing".to_owned()
        }
    );
    println!("Data: {}", status.vault_path.display());
}

pub fn run(root: &Path, action: Option<VaultAction>) -> Result<()> {
    let store = VaultStore::new(root);
    match action.unwrap_or(VaultAction::List { json: false }) {
        VaultAction::Init => {
            let before = store.status().map_err(|error| anyhow::anyhow!(error))?;
            let status = store.init().map_err(|error| anyhow::anyhow!(error))?;
            if before.initialized {
                println!(
                    "Vault already initialized: {}",
                    store.vault_path().display()
                );
            } else {
                println!("Initialized vault at {}", store.vault_path().display());
            }
            if let Some(mode) = status.key_mode {
                println!("Key: {} ({:04o})", status.key_path.display(), mode);
            }
        }
        VaultAction::Status { json } => {
            let status = store.status().map_err(|error| anyhow::anyhow!(error))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "initialized": status.initialized,
                        "locked": status.locked,
                        "item_count": status.item_count,
                        "healthy": status.healthy,
                        "error": status.error,
                        "key_present": status.key_present,
                        "key_mode": status.key_mode,
                        "key_path": status.key_path,
                        "vault_path": status.vault_path,
                    }))?
                );
            } else {
                print_status(&status);
            }
        }
        VaultAction::List { json } => {
            let entries = store.list().map_err(|error| anyhow::anyhow!(error))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "items": entries.iter().map(|entry| json!({
                            "name": entry.name,
                            "reference": format!("${{vault:{}}}", entry.name),
                            "created_at": entry.created_at,
                            "updated_at": entry.updated_at,
                        })).collect::<Vec<_>>(),
                    }))?
                );
            } else if entries.is_empty() {
                println!("Vault is empty.");
            } else {
                for entry in entries {
                    println!("{}\t${{vault:{}}}", entry.name, entry.name);
                }
            }
        }
        VaultAction::Set {
            name,
            positional_value,
            value,
            stdin,
            value_env,
            generate,
        } => {
            let value = read_secret_input(
                positional_value,
                value,
                stdin,
                value_env.as_deref(),
                generate,
            )?;
            store
                .set(&name, &value)
                .map_err(|error| anyhow::anyhow!(error))?;
            println!("Stored secret '{name}' in the profile vault");
        }
        VaultAction::Get { name } => {
            let value = store
                .require(&name)
                .map_err(|error| anyhow::anyhow!(error))?;
            println!("{value}");
        }
        VaultAction::Remove { name } => {
            if store
                .remove(&name)
                .map_err(|error| anyhow::anyhow!(error))?
            {
                println!("Removed secret '{name}' from the profile vault");
            } else {
                bail!("vault secret '{name}' is missing");
            }
        }
        VaultAction::Lock => {
            store.lock().map_err(|error| anyhow::anyhow!(error))?;
            println!("Vault locked");
        }
        VaultAction::Unlock => {
            store.unlock().map_err(|error| anyhow::anyhow!(error))?;
            println!("Vault unlocked");
        }
    }
    Ok(())
}

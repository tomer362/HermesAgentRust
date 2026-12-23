//! `hermes secrets` — non-interactive profile-vault secret management and reference resolution.
//!
//! Mirrors the local profile-backed slice of upstream `hermes_cli/secrets_cli.py` (list/set/
//! remove/token rotation) plus explicit `${vault:NAME}` / `${secret:NAME}` reference resolution.
//! External Bitwarden/1Password backends and their setup/sync flows remain recorded gaps in
//! `docs/parity/SECRETS_VAULT_PARITY.md`.

use std::path::Path;

use anyhow::{Result, bail};
use clap::Subcommand;
use hermes_config::secret_refs::{self, SecretResolver};
use hermes_config::vault::{VaultStore, generate_secret, register_secret_value};
use serde_json::json;

use crate::vault_cmd::read_secret_input;

#[derive(Subcommand)]
pub enum SecretsAction {
    /// List stored secret names (never values).
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Store or replace a secret in the profile vault.
    Set {
        name: String,
        #[arg(value_name = "VALUE")]
        positional_value: Option<String>,
        #[arg(long = "value")]
        value: Option<String>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        value_env: Option<String>,
        #[arg(long)]
        generate: bool,
    },
    /// Remove a secret from the profile vault.
    Remove { name: String },
    /// Replace an existing secret (fails if it does not exist).
    Rotate {
        name: String,
        #[arg(value_name = "VALUE")]
        positional_value: Option<String>,
        #[arg(long = "value")]
        value: Option<String>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        value_env: Option<String>,
        #[arg(long)]
        generate: bool,
    },
    /// Resolve a `${VAR}`, `${env:VAR}`, `${vault:NAME}` or `${secret:NAME}` reference.
    Resolve {
        reference: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

pub fn run(root: &Path, action: SecretsAction) -> Result<()> {
    let store = VaultStore::new(root);
    match action {
        SecretsAction::List { json } => {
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
                println!("No secrets stored in the profile vault.");
            } else {
                for entry in entries {
                    println!("{}\t${{vault:{}}}", entry.name, entry.name);
                }
            }
        }
        SecretsAction::Set {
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
        SecretsAction::Remove { name } => {
            if store
                .remove(&name)
                .map_err(|error| anyhow::anyhow!(error))?
            {
                println!("Removed secret '{name}' from the profile vault");
            } else {
                bail!("vault secret '{name}' is missing");
            }
        }
        SecretsAction::Rotate {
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
                .rotate(&name, &value)
                .map_err(|error| anyhow::anyhow!(error))?;
            println!("Rotated secret '{name}' in the profile vault");
        }
        SecretsAction::Resolve { reference, json } => {
            let trimmed = reference.trim();
            if !trimmed.contains("${") {
                bail!("expected a secret reference (for example ${{vault:NAME}} or ${{env:NAME}})");
            }
            let resolver = SecretResolver::for_profile(root);
            let resolved = resolver
                .resolve_text(trimmed)
                .map_err(|error| anyhow::anyhow!(error))?;
            if resolved == trimmed || resolved.contains("${") {
                // An unresolved environment/external placeholder is not a resolved secret.
                let unresolved = secret_refs::check_vault_references(Some(root), &json!(trimmed));
                if let Some((_, _, error)) = unresolved.first() {
                    bail!("{error}");
                }
                bail!("secret reference could not be resolved");
            }
            register_secret_value(&resolved);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "reference": trimmed,
                        "value": resolved,
                    }))?
                );
            } else {
                println!("{resolved}");
            }
        }
    }
    Ok(())
}

/// Generate helper exposed for tests that need a deterministic non-empty value without shelling
/// out; production `--generate` uses the vault's 32-byte secure random source.
#[allow(dead_code)]
pub fn generated_value() -> Result<String> {
    generate_secret(32).map_err(|error| anyhow::anyhow!(error))
}

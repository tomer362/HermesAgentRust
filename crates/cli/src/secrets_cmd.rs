//! `hermes secrets` — non-interactive profile-vault secret management, external source selectors
//! and reference resolution.
//!
//! Mirrors the local profile-backed slice of upstream `hermes_cli/secrets_cli.py` plus external
//! secret sources (Bitwarden Secrets Manager, 1Password, helper command): `sources` reports
//! configured backends, `sync [--source NAME] [--apply]` previews/applies their KEY=VALUE results
//! without printing values, and `resolve` handles `${VAR}`, `${env:VAR}`, `${vault:NAME}`,
//! `${secret:NAME}` plus direct `${bws:KEY}` / `${op:ENV}` / `${command:KEY}` references.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use clap::Subcommand;
use hermes_config::secret_refs::{self, SecretResolver};
use hermes_config::secret_sources::{self, SecretSourceRegistry};
use hermes_config::vault::{VaultStore, generate_secret, register_secret_value};
use serde_json::json;

use crate::vault_cmd::read_secret_input;

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Subcommand)]
pub enum SecretsAction {
    /// List stored secret names (never values).
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List registered external secret sources and their static configuration health.
    Sources {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Preview or apply configured external secret sources (names only, never values).
    Sync {
        /// Restrict to one source (`bitwarden`, `onepassword` or `command`).
        #[arg(long)]
        source: Option<String>,
        /// Publish applied values into this process (default: dry-run).
        #[arg(long)]
        apply: bool,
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
    /// Resolve a `${VAR}`, `${env:VAR}`, `${vault:NAME}`, `${secret:NAME}` or external
    /// `${bws:KEY}` / `${op:ENV}` / `${command:KEY}` reference.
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
        SecretsAction::Sources { json } => {
            let registry = SecretSourceRegistry::builtin();
            let raw = secret_sources::secrets_section_for_profile(root);
            let env = secret_sources::profile_environment(root);
            let diagnostics =
                secret_sources::diagnose_sources(&raw, root, env, &registry, now_unix());
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "sources": diagnostics.iter().map(|diagnostic| json!({
                            "name": diagnostic.name,
                            "label": diagnostic.label,
                            "enabled": diagnostic.enabled,
                            "ok": diagnostic.ok,
                            "messages": diagnostic.messages,
                        })).collect::<Vec<_>>(),
                        "applied": secret_sources::applied_secret_names(root),
                    }))?
                );
            } else if diagnostics.is_empty() {
                println!("No external secret sources registered.");
            } else {
                for diagnostic in diagnostics {
                    println!(
                        "{}\t{}\tenabled={}\t{}",
                        diagnostic.name,
                        diagnostic.label,
                        diagnostic.enabled,
                        if diagnostic.ok {
                            "ok".to_owned()
                        } else {
                            diagnostic.messages.join("; ")
                        }
                    );
                }
            }
        }
        SecretsAction::Sync {
            source,
            apply,
            json,
        } => {
            let registry = SecretSourceRegistry::builtin();
            if let Some(selector) = source.as_deref()
                && registry.get(selector).is_none()
            {
                bail!(
                    "unknown secret source '{selector}' (known: {})",
                    registry
                        .descriptors()
                        .iter()
                        .map(|descriptor| descriptor.name.clone())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            let now = now_unix();
            let report = if apply {
                secret_sources::hydrate_with_registry(root, &registry, now, source.as_deref())
                    .report
            } else {
                secret_sources::run_sources(root, &registry, now, source.as_deref()).0
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "applied_mode": apply,
                        "sources": report.sources.iter().map(|entry| json!({
                            "name": entry.name,
                            "label": entry.label,
                            "ok": entry.result.ok(),
                            "error": entry.result.error,
                            "error_kind": entry.result.error_kind.map(|kind| kind.as_str()),
                            "binary": entry.result.binary_path,
                            "applied": entry.applied,
                            "skipped_existing": entry.skipped_existing,
                            "skipped_claimed": entry.skipped_claimed,
                            "skipped_protected": entry.skipped_protected,
                            "skipped_invalid": entry.skipped_invalid,
                            "warnings": entry.result.warnings,
                        })).collect::<Vec<_>>(),
                        "conflicts": report.conflicts,
                    }))?
                );
            } else if report.sources.is_empty() {
                println!("No enabled external secret sources.");
            } else {
                for entry in &report.sources {
                    if entry.result.ok() {
                        println!(
                            "{}: {} applied, {} existing, {} claimed",
                            entry.label,
                            entry.applied.len(),
                            entry.skipped_existing.len(),
                            entry.skipped_claimed.len()
                        );
                    } else {
                        println!(
                            "{}: failed ({}{})",
                            entry.label,
                            entry
                                .result
                                .error_kind
                                .map(|kind| format!("{}: ", kind.as_str()))
                                .unwrap_or_default(),
                            entry.result.error.clone().unwrap_or_default()
                        );
                    }
                    for warning in &entry.result.warnings {
                        println!("  warning: {warning}");
                    }
                }
                for conflict in &report.conflicts {
                    println!("  conflict: {conflict}");
                }
                if apply {
                    println!(
                        "Applied {} secret(s) into this process.",
                        report.provenance.len()
                    );
                } else {
                    println!(
                        "Dry-run: {} secret(s) would apply. Re-run with --apply to publish them in this process.",
                        report.provenance.len()
                    );
                }
            }
        }
        SecretsAction::Resolve { reference, json } => {
            let trimmed = reference.trim();
            if !trimmed.contains("${") {
                bail!("expected a secret reference (for example ${{vault:NAME}} or ${{env:NAME}})");
            }
            let registry = SecretSourceRegistry::builtin();
            let resolved = if secret_sources::external_reference_parts(trimmed).is_some() {
                secret_sources::resolve_external_reference(root, trimmed, &registry, now_unix())
                    .map_err(|error| anyhow::anyhow!(error))?
            } else {
                secret_sources::hydrate_profile_secret_sources(root);
                let resolver = SecretResolver::for_profile(root);
                let resolved = resolver
                    .resolve_text(trimmed)
                    .map_err(|error| anyhow::anyhow!(error))?;
                if resolved == trimmed || resolved.contains("${") {
                    // An unresolved environment/external placeholder is not a resolved secret.
                    let unresolved =
                        secret_refs::check_vault_references(Some(root), &json!(trimmed));
                    if let Some((_, _, error)) = unresolved.first() {
                        bail!("{error}");
                    }
                    bail!("secret reference could not be resolved");
                }
                resolved
            };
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

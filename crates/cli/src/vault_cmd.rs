//! `hermes vault` — non-interactive management of the local encrypted profile vault.
//!
//! Mirrors the bounded local-store slice of upstream `hermes_cli/vault.py` and
//! `agent/vault_store.py`: owner-only encrypted files under `<profile>/vault/`, metadata-only
//! listing, login/payment/address autofill items with origin/identifier metadata, explicit value
//! retrieval for generic named secrets, removal, source toggles, key storage migration and a
//! fail-closed lock/unlock marker. The interactive add wizard and browser autofill metadata from
//! plugin/external backends are recorded gaps in `docs/parity/SECRETS_VAULT_PARITY.md`.

use std::io::{IsTerminal, Read};
use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use hermes_config::credentials;
use hermes_config::vault::{VaultRuntime, VaultStatus, VaultStore, generate_secret};
use serde_json::{Map, Value, json};

#[derive(Subcommand)]
pub enum VaultAction {
    /// Create the vault directory, 0600 key (or keychain entry) and encrypted empty store.
    Init,
    /// Show vault health, lock state, item count and key permissions (no values).
    Status {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List stored secret names and autofill item metadata (never values).
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Store or replace a generic named secret.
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
    /// Print one generic secret value to stdout.
    Get { name: String },
    /// Remove one generic named secret.
    Remove { name: String },
    /// Add a login, payment or address autofill item (password/card values from stdin/env only).
    Add {
        /// Item kind: login, payment or address.
        #[arg(long, default_value = "login")]
        kind: String,
        /// Visible item label.
        #[arg(long)]
        label: String,
        /// Exact site origin the item may be filled on (required for login).
        #[arg(long)]
        origin: Option<String>,
        /// Login identifier type: email, phone or username.
        #[arg(long, default_value = "email")]
        identifier_type: String,
        /// Login identifier (visible metadata; not a secret).
        #[arg(long)]
        identifier: Option<String>,
        /// Read the login password from stdin (trailing CR/LF trimmed).
        #[arg(long)]
        password_stdin: bool,
        /// Read the login password from a profile/process environment variable.
        #[arg(long)]
        password_env: Option<String>,
        /// Generate a random 32-byte hex login password.
        #[arg(long)]
        generate_password: bool,
        /// Read an authenticator seed/otpauth URL from a profile/process environment variable.
        #[arg(long)]
        otp_secret_env: Option<String>,
        /// Payment/address field as KEY=VALUE (repeatable).
        #[arg(long = "field", value_name = "KEY=VALUE")]
        fields: Vec<String>,
    },
    /// Remove one autofill item by handle (see `hermes vault list`).
    Rm { handle: String },
    /// Show detected external login managers or toggle one on/off.
    Sources {
        /// Enable a detected manager (onepassword | bitwarden).
        #[arg(long, conflicts_with = "disable")]
        enable: Option<String>,
        /// Stop using a manager (onepassword | bitwarden).
        #[arg(long, conflicts_with = "enable")]
        disable: Option<String>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show where the vault key lives or migrate it between vault.key and the OS keychain.
    Key {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<VaultKeyAction>,
    },
    /// Lock the vault: reads/writes/resolution fail closed until unlock verifies the key.
    Lock,
    /// Verify the key can decrypt the vault and remove the lock marker.
    Unlock,
}

#[derive(Subcommand)]
pub enum VaultKeyAction {
    /// Move the vault key to the OS keychain or back to vault.key (verified before removal).
    Migrate {
        /// Destination for the key: keychain or file.
        #[arg(long)]
        to: String,
    },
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
        credentials::get(name)
            .or_else(|| std::env::var(name).ok())
            .ok_or_else(|| anyhow::anyhow!("environment variable '{name}' is not set"))?
    } else if stdin || (positional.is_none() && flag.is_none() && !std::io::stdin().is_terminal()) {
        read_stdin_value()?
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

fn read_stdin_value() -> Result<String> {
    let mut buffer = String::new();
    std::io::stdin()
        .read_to_string(&mut buffer)
        .map_err(|error| anyhow::anyhow!("read secret from stdin: {error}"))?;
    Ok(buffer.trim_end_matches(['\r', '\n']).to_owned())
}

fn read_env(name: &str, label: &str) -> Result<String> {
    credentials::get(name)
        .or_else(|| std::env::var(name).ok())
        .ok_or_else(|| anyhow::anyhow!("environment variable '{name}' is not set for {label}"))
}

fn print_status(status: &VaultStatus, store: &VaultStore) {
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
    let location = store.key_location();
    if location.storage == "keychain" {
        println!(
            "Key: OS keychain (service {}, account {})",
            location.service.as_deref().unwrap_or("?"),
            location.account.as_deref().unwrap_or("?")
        );
    } else {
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
    }
    println!("Data: {}", status.vault_path.display());
}

fn set_key_storage(root: &Path, target: &str) -> Result<()> {
    let raw = hermes_config::profile_config::read_config(root).context("read profile config")?;
    let parsed = hermes_config::document::parse_document(&raw).unwrap_or_else(|_| json!({}));
    let vault_is_object = parsed.get("vault").is_none_or(Value::is_object);
    let updated = if vault_is_object {
        hermes_config::document::set_text(
            &raw,
            "vault.key_storage",
            &Value::String(target.to_owned()),
            false,
        )
        .context("write vault.key_storage")?
    } else {
        let mut vault = parsed
            .get("vault")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        vault.insert("key_storage".to_owned(), Value::String(target.to_owned()));
        hermes_config::document::set_text(&raw, "vault", &Value::Object(vault), true)
            .context("write vault section")?
    };
    crate::config_cmd::write_config(root, &updated)
}

#[allow(clippy::too_many_arguments)]
fn build_add_secret(
    action_kind: &str,
    identifier_type: &str,
    identifier: Option<&str>,
    password_stdin: bool,
    password_env: Option<&str>,
    generate_password: bool,
    otp_secret_env: Option<&str>,
    fields: &[String],
) -> Result<Value> {
    let kind = action_kind.trim().to_ascii_lowercase();
    let mut secret = Map::new();
    if kind == "login" {
        let identifier = identifier
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("login items require --identifier"))?;
        let sources = usize::from(password_stdin)
            + usize::from(password_env.is_some())
            + usize::from(generate_password);
        if sources > 1 {
            bail!(
                "provide exactly one password source (--password-stdin, --password-env or --generate-password)"
            );
        }
        let password = if generate_password {
            generate_secret(32).map_err(|error| anyhow::anyhow!(error))?
        } else if let Some(name) = password_env {
            read_env(name, "password")?
        } else if password_stdin || !std::io::stdin().is_terminal() {
            read_stdin_value()?
        } else {
            bail!(
                "no password provided (use --password-stdin, --password-env or --generate-password; passwords are never accepted in argv)"
            );
        };
        if password.is_empty() {
            bail!("secret value is empty");
        }
        secret.insert(
            "identifier_type".to_owned(),
            Value::String(identifier_type.trim().to_ascii_lowercase()),
        );
        secret.insert(
            "identifier".to_owned(),
            Value::String(identifier.to_owned()),
        );
        secret.insert("password".to_owned(), Value::String(password));
        if let Some(name) = otp_secret_env {
            let otp = read_env(name, "authenticator key")?;
            if !otp.trim().is_empty() {
                secret.insert("otp_secret".to_owned(), Value::String(otp));
            }
        }
    } else {
        for field in fields {
            let Some((key, value)) = field.split_once('=') else {
                bail!("--field expects KEY=VALUE, got a value without '='");
            };
            let key = key.trim();
            if key.is_empty() {
                bail!("--field expects a non-empty field name");
            }
            secret.insert(key.to_owned(), Value::String(value.to_owned()));
        }
    }
    Ok(Value::Object(secret))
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
            } else if let Some(account) = store.key_location().account {
                println!("Key: OS keychain (account {account})");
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
                        "keyref_present": status.keyref_present,
                        "keyref_mode": status.keyref_mode,
                        "key_path": status.key_path,
                        "vault_path": status.vault_path,
                        "key_location": store.key_location().to_json(),
                    }))?
                );
            } else {
                print_status(&status, &store);
            }
        }
        VaultAction::List { json } => {
            let entries = store.list().map_err(|error| anyhow::anyhow!(error))?;
            let items = store.list_items().map_err(|error| anyhow::anyhow!(error))?;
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
                        "autofill": items.iter().map(|item| item.to_json()).collect::<Vec<_>>(),
                    }))?
                );
            } else if entries.is_empty() && items.is_empty() {
                println!("Vault is empty.");
            } else {
                for entry in entries {
                    println!("{}\t${{vault:{}}}", entry.name, entry.name);
                }
                for item in items {
                    let mut line = format!("{}\t{}\t{}", item.id, item.kind, item.label);
                    if let Some(origin) = &item.origin {
                        line.push_str(&format!("\t{origin}"));
                    }
                    if let Some(identifier) = &item.identifier {
                        line.push_str(&format!("\t{identifier}"));
                    }
                    if item.has_otp {
                        line.push_str("\totp");
                    }
                    println!("{line}");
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
        VaultAction::Add {
            kind,
            label,
            origin,
            identifier_type,
            identifier,
            password_stdin,
            password_env,
            generate_password,
            otp_secret_env,
            fields,
        } => {
            let secret = build_add_secret(
                &kind,
                &identifier_type,
                identifier.as_deref(),
                password_stdin,
                password_env.as_deref(),
                generate_password,
                otp_secret_env.as_deref(),
                &fields,
            )?;
            let meta = store
                .add_item(&kind, &label, &secret, origin.as_deref())
                .map_err(|error| anyhow::anyhow!(error))?;
            println!(
                "Stored {} item {} ({}{})",
                meta.kind,
                meta.id,
                meta.origin.as_deref().unwrap_or("-"),
                meta.identifier
                    .as_ref()
                    .map(|value| format!(", {value}"))
                    .unwrap_or_default()
            );
        }
        VaultAction::Rm { handle } => {
            if store
                .remove_item(&handle)
                .map_err(|error| anyhow::anyhow!(error))?
            {
                println!("Removed vault item {handle}");
            } else {
                bail!("vault item '{handle}' is missing");
            }
        }
        VaultAction::Sources {
            enable,
            disable,
            json,
        } => {
            let runtime = VaultRuntime::new();
            if let Some(name) = enable.as_deref() {
                runtime
                    .set_source_enabled(root, name, true)
                    .map_err(|error| anyhow::anyhow!(error))?;
                println!("{name} on for browser logins.");
            }
            if let Some(name) = disable.as_deref() {
                runtime
                    .set_source_enabled(root, name, false)
                    .map_err(|error| anyhow::anyhow!(error))?;
                println!("{name} off for browser logins.");
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "sources": runtime.sources(root).iter().map(|row| row.to_json()).collect::<Vec<_>>(),
                    }))?
                );
            } else if enable.is_none() && disable.is_none() {
                for row in runtime.sources(root) {
                    let status = if row.enabled {
                        "detected".to_owned()
                    } else if row.installed {
                        format!(
                            "turned off (`hermes vault sources --enable {}` to use it)",
                            row.name
                        )
                    } else {
                        "not installed".to_owned()
                    };
                    println!("  {:<14} {}", row.display_name, status);
                }
                println!(
                    "External managers are picked up when their CLI is installed and signed in."
                );
            }
        }
        VaultAction::Key { json, action } => match action {
            Some(VaultKeyAction::Migrate { to }) => {
                let target = to.trim().to_ascii_lowercase();
                if target != "keychain" && target != "file" {
                    bail!("unknown key storage target '{to}' (expected keychain or file)");
                }
                let moved = store
                    .migrate_key(&target)
                    .map_err(|error| anyhow::anyhow!(error))?;
                set_key_storage(root, &target)?;
                if store.key_location().storage == "none" {
                    println!(
                        "No vault key exists yet. The first saved item creates one in {} (vault.key_storage = {target}).",
                        if target == "keychain" {
                            "the OS keychain"
                        } else {
                            "vault.key"
                        }
                    );
                } else if target == "keychain" {
                    println!(
                        "Vault key moved to the OS keychain ({})",
                        store.keychain_label()
                    );
                    println!("vault.key was removed after the keychain copy decrypted the vault.");
                } else {
                    println!("Vault key moved to {} (0600).", store.key_path().display());
                    if store.key_location().keychain_entry_left.is_some() {
                        println!(
                            "The keychain copy could not be removed yet; run this command again when the keychain is reachable."
                        );
                    } else {
                        println!("Keychain entry removed.");
                    }
                }
                let _ = moved;
            }
            None => {
                let location = store.key_location();
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "location": location.to_json(),
                            "configured_key_storage": store.configured_key_storage(),
                            "keychain": store.keychain_label(),
                        }))?
                    );
                } else {
                    match location.storage.as_str() {
                        "file" => println!(
                            "Vault key: file {} (0600, beside the encrypted vault)",
                            location.path.display()
                        ),
                        "keychain" => println!(
                            "Vault key: OS keychain service {:?}, account {:?}",
                            location.service.as_deref().unwrap_or(""),
                            location.account.as_deref().unwrap_or("")
                        ),
                        _ => println!("Vault key: none yet (created with the first saved item)"),
                    }
                    println!(
                        "New vaults use: vault.key_storage = {}",
                        store.configured_key_storage()
                    );
                    println!("OS keychain here: {}", store.keychain_label());
                }
            }
        },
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

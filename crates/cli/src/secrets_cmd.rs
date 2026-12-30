//! `hermes secrets` — non-interactive profile-vault secret management, external source selectors
//! and reference resolution.
//!
//! Mirrors the local profile-backed slice of upstream `hermes_cli/secrets_cli.py` plus external
//! secret sources (Bitwarden Secrets Manager, 1Password, helper command): `sources` reports
//! configured backends, `sync [--source NAME] [--apply]` previews/applies their KEY=VALUE results
//! without printing values, and `resolve` handles `${VAR}`, `${env:VAR}`, `${vault:NAME}`,
//! `${secret:NAME}` plus direct `${bws:KEY}` / `${op:ENV}` / `${command:KEY}` references.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use hermes_config::secret_refs::{self, SecretResolver};
use hermes_config::secret_sources::command::SystemCommandRunner;
use hermes_config::secret_sources::{
    self, SecretSourceRegistry, bitwarden as bw_source, onepassword as op_source,
};
use hermes_config::vault::{VaultStore, generate_secret, register_secret_value};
use serde_json::{Map, Value, json};

use crate::vault_cmd::read_secret_input;

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Subcommand)]
pub enum BitwardenAction {
    /// Show configuration, binary/token status and whether the integration is enabled.
    Status {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Verify an access token, store it in the profile `.env` and enable Bitwarden.
    Setup {
        /// Machine-account access token (stored in `.env`, never in config.yaml).
        #[arg(long)]
        access_token: String,
        /// Bitwarden project UUID to fetch secrets from.
        #[arg(long)]
        project_id: String,
        /// Optional Bitwarden server URL (US/EU cloud or self-hosted https endpoint).
        #[arg(long)]
        server_url: Option<String>,
        /// Optional pinned path to the `bws` binary.
        #[arg(long)]
        binary_path: Option<String>,
        /// Store without probing Bitwarden first (not recommended).
        #[arg(long)]
        no_verify: bool,
    },
    /// Rotate the access token: validate the new one and store it only after it passes.
    Token {
        /// New access token.
        #[arg(long)]
        access_token: String,
        /// Store without probing Bitwarden first (not recommended).
        #[arg(long)]
        no_verify: bool,
    },
    /// Fetch secrets now and report names/statuses (dry-run unless --apply).
    Sync {
        /// Publish resolved values into this process (default dry-run).
        #[arg(long)]
        apply: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Turn off the Bitwarden integration.
    Disable,
    /// Verify the configured `bws` binary (this build does not auto-download binaries).
    Install {
        /// Report the existing binary path.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
pub enum OnePasswordAction {
    /// Show configuration, binary/token status and mapped op:// references.
    Status {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Verify/probe `op`, configure token env/account/path and enable 1Password.
    Setup {
        /// Service-account token to verify and store in `.env`.
        #[arg(long)]
        token: Option<String>,
        /// Env var holding a service-account token (default OP_SERVICE_ACCOUNT_TOKEN).
        #[arg(long)]
        token_env: Option<String>,
        /// 1Password account shorthand or sign-in address.
        #[arg(long)]
        account: Option<String>,
        /// Absolute path to the `op` binary.
        #[arg(long)]
        binary_path: Option<String>,
        /// Skip the `op whoami` probe.
        #[arg(long)]
        no_verify: bool,
    },
    /// Rotate the service-account token: verify with `op whoami` and only then store it.
    Token {
        /// New service-account token.
        #[arg(long)]
        token: String,
        /// Store without probing 1Password first (not recommended).
        #[arg(long)]
        no_verify: bool,
    },
    /// Map an env var to an op:// reference.
    Set {
        /// Environment variable name, e.g. OPENAI_API_KEY.
        env_var: String,
        /// 1Password reference, e.g. op://Private/OpenAI/api key.
        reference: String,
    },
    /// Remove an env-var -> op:// reference mapping.
    Remove {
        /// Environment variable name to unmap.
        env_var: String,
    },
    /// Resolve references now and report names/statuses (dry-run unless --apply).
    Sync {
        /// Publish resolved values into this process (default dry-run).
        #[arg(long)]
        apply: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Turn off the 1Password integration.
    Disable,
}

#[derive(Subcommand)]
pub enum SecretsAction {
    /// Bitwarden Secrets Manager integration.
    #[command(name = "bitwarden", alias = "bw")]
    Bitwarden {
        #[command(subcommand)]
        action: BitwardenAction,
    },
    /// 1Password op:// secret source integration.
    #[command(name = "onepassword", alias = "op", alias = "1password")]
    OnePassword {
        #[command(subcommand)]
        action: OnePasswordAction,
    },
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

fn section_value(root: &Path, source: &str) -> Value {
    secret_sources::secrets_section_for_profile(root)
        .get(source)
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}))
}

fn cfg_string(cfg: &Value, key: &str) -> String {
    cfg.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn cfg_enabled(cfg: &Value) -> bool {
    cfg.get("enabled").and_then(Value::as_bool).unwrap_or(false)
}

fn write_config_edits(root: &Path, sets: &[(&str, Value)], unsets: &[&str]) -> Result<()> {
    let mut raw =
        hermes_config::profile_config::read_config(root).context("read profile config")?;
    let coerce_prefix = |raw: &mut String, path: &str| -> Result<()> {
        let parts: Vec<&str> = path.split('.').filter(|part| !part.is_empty()).collect();
        for depth in 1..parts.len() {
            let prefix = parts[..depth].join(".");
            let parsed = hermes_config::document::parse_document(raw)?;
            let mut node = Some(&parsed);
            for part in &parts[..depth] {
                node = node.and_then(|value| value.get(*part));
            }
            if let Some(value) = node {
                if value.is_object() {
                    if value.as_object().is_some_and(Map::is_empty)
                        && let Some(updated) = hermes_config::document::unset_text(raw, &prefix)?
                    {
                        *raw = updated;
                    }
                } else if !value.is_null() {
                    *raw = hermes_config::document::set_text(raw, &prefix, &json!({}), true)
                        .with_context(|| format!("coerce {prefix}"))?;
                }
            }
        }
        Ok(())
    };
    for (path, value) in sets {
        coerce_prefix(&mut raw, path)?;
        raw = hermes_config::document::set_text(&raw, path, value, false)
            .with_context(|| format!("write {path}"))?;
    }
    for path in unsets {
        if let Some(updated) = hermes_config::document::unset_text(&raw, path)? {
            raw = updated;
        }
    }
    crate::config_cmd::write_config(root, &raw)
}

fn save_env_secret(root: &Path, key: &str, value: &str) -> Result<()> {
    hermes_config::env_file::set_env_value(root, key, value)
        .with_context(|| format!("store {key} in profile .env"))
}

fn clear_source_caches(root: &Path, basename: &str) {
    let _ = std::fs::remove_file(root.join(basename));
    let _ = std::fs::remove_file(root.join("cache").join(basename));
}

fn default_bitwarden_token_env(cfg: &Value) -> String {
    let configured = cfg_string(cfg, "access_token_env");
    if configured.is_empty() {
        "BWS_ACCESS_TOKEN".to_owned()
    } else {
        configured
    }
}

fn default_onepassword_token_env(cfg: &Value) -> String {
    let configured = cfg_string(cfg, "service_account_token_env");
    if configured.is_empty() {
        "OP_SERVICE_ACCOUNT_TOKEN".to_owned()
    } else {
        configured
    }
}

fn resolve_secret_sync(
    root: &Path,
    source: Option<&str>,
    apply: bool,
    json_output: bool,
) -> Result<()> {
    let registry = SecretSourceRegistry::builtin();
    if let Some(selector) = source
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
        secret_sources::hydrate_with_registry(root, &registry, now, source).report
    } else {
        secret_sources::run_sources(root, &registry, now, source).0
    };
    if json_output {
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
    Ok(())
}

fn bitwarden_binary(cfg: &Value, override_path: Option<&str>) -> Option<PathBuf> {
    let explicit = override_path
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| cfg_string(cfg, "binary_path"));
    bw_source::find_binary(&explicit)
}

fn run_bitwarden(root: &Path, action: BitwardenAction) -> Result<()> {
    match action {
        BitwardenAction::Status { json: json_output } => {
            let cfg = section_value(root, "bitwarden");
            let token_env = default_bitwarden_token_env(&cfg);
            let env = secret_sources::profile_environment(root);
            let token_set = env
                .get(&token_env)
                .is_some_and(|value| !value.trim().is_empty());
            let binary = bitwarden_binary(&cfg, None);
            if json_output {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "enabled": cfg_enabled(&cfg),
                        "token_env": token_env,
                        "token_set": token_set,
                        "project_id": cfg_string(&cfg, "project_id"),
                        "server_url": cfg_string(&cfg, "server_url"),
                        "binary_present": binary.is_some(),
                        "binary": binary.as_ref().map(|path| path.display().to_string()),
                        "override_existing": cfg.get("override_existing").and_then(Value::as_bool).unwrap_or(true),
                        "cache_ttl_seconds": cfg.get("cache_ttl_seconds").and_then(Value::as_i64).unwrap_or(300),
                        "encrypted_cache": cfg.get("encrypted_cache").cloned().unwrap_or_else(|| json!({"enabled": false, "max_stale_seconds": 0})),
                    }))?
                );
            } else {
                println!("Bitwarden Secrets Manager");
                println!(
                    "  Enabled: {}",
                    if cfg_enabled(&cfg) { "yes" } else { "no" }
                );
                println!("  Token env var: {token_env}");
                println!("  Token in env: {}", if token_set { "yes" } else { "no" });
                let project = cfg_string(&cfg, "project_id");
                println!(
                    "  Project ID: {}",
                    if project.is_empty() {
                        "(unset)"
                    } else {
                        &project
                    }
                );
                let server = cfg_string(&cfg, "server_url");
                println!(
                    "  Server URL: {}",
                    if server.is_empty() {
                        "default (US Cloud)"
                    } else {
                        &server
                    }
                );
                println!(
                    "  bws binary: {}",
                    binary
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "not installed".to_owned())
                );
                if !cfg_enabled(&cfg) {
                    println!("  Run `hermes secrets bitwarden setup` to enable.");
                }
            }
            Ok(())
        }
        BitwardenAction::Setup {
            access_token,
            project_id,
            server_url,
            binary_path,
            no_verify,
        } => {
            let cfg = section_value(root, "bitwarden");
            let token_env = default_bitwarden_token_env(&cfg);
            let access_token = access_token.trim().to_owned();
            if access_token.is_empty() {
                bail!("access token is empty");
            }
            let project_id = bw_source::validate_project_id(&project_id)
                .map_err(|error| anyhow::anyhow!(error))?;
            let server_url = bw_source::validate_server_url(server_url.as_deref().unwrap_or(""))
                .map_err(|error| anyhow::anyhow!(error))?;
            let binary = bitwarden_binary(&cfg, binary_path.as_deref()).ok_or_else(|| {
                anyhow::anyhow!(
                    "bws binary not found — install bws or pass --binary-path to its executable"
                )
            })?;
            if !no_verify {
                let env = secret_sources::profile_environment(root);
                let projects = bw_source::verify_access_token(
                    Arc::new(SystemCommandRunner),
                    &binary,
                    &access_token,
                    &server_url,
                    &env,
                )
                .map_err(|error| anyhow::anyhow!(error))?;
                println!("Token accepted ({projects} project(s) visible).");
            }
            save_env_secret(root, &token_env, &access_token)?;
            let mut sets: Vec<(&str, Value)> = vec![
                ("secrets.bitwarden.enabled", json!(true)),
                ("secrets.bitwarden.access_token_env", json!(token_env)),
                ("secrets.bitwarden.project_id", json!(project_id)),
                ("secrets.bitwarden.server_url", json!(server_url)),
            ];
            if let Some(path) = binary_path
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                sets.push(("secrets.bitwarden.binary_path", json!(path)));
            }
            if cfg.get("cache_ttl_seconds").is_none() {
                sets.push(("secrets.bitwarden.cache_ttl_seconds", json!(300)));
            }
            if cfg.get("override_existing").is_none() {
                sets.push(("secrets.bitwarden.override_existing", json!(true)));
            }
            if cfg.get("auto_install").is_none() {
                sets.push(("secrets.bitwarden.auto_install", json!(true)));
            }
            write_config_edits(root, &sets, &[])?;
            println!("Bitwarden Secrets Manager is enabled.");
            println!("  Token stored in the profile .env as {token_env} (not shown).");
            println!("  Status:  hermes secrets bitwarden status");
            Ok(())
        }
        BitwardenAction::Token {
            access_token,
            no_verify,
        } => {
            let cfg = section_value(root, "bitwarden");
            let token_env = default_bitwarden_token_env(&cfg);
            let access_token = access_token.trim().to_owned();
            if access_token.is_empty() {
                bail!("access token is empty");
            }
            if !no_verify {
                let binary = bitwarden_binary(&cfg, None).ok_or_else(|| {
                    anyhow::anyhow!(
                        "bws binary not available — cannot verify; re-run with --no-verify to store anyway"
                    )
                })?;
                let env = secret_sources::profile_environment(root);
                let server_url = cfg_string(&cfg, "server_url");
                let projects = bw_source::verify_access_token(
                    Arc::new(SystemCommandRunner),
                    &binary,
                    &access_token,
                    &server_url,
                    &env,
                )
                .map_err(|error| anyhow::anyhow!(error))?;
                println!("Token accepted ({projects} project(s) visible).");
            }
            save_env_secret(root, &token_env, &access_token)?;
            clear_source_caches(root, "bws_cache.json");
            clear_source_caches(root, "bws_cache.enc.json");
            println!(
                "Stored {token_env} in profile .env; takes effect on the next Hermes invocation."
            );
            Ok(())
        }
        BitwardenAction::Sync { apply, json } => {
            resolve_secret_sync(root, Some("bitwarden"), apply, json)
        }
        BitwardenAction::Disable => {
            write_config_edits(root, &[("secrets.bitwarden.enabled", json!(false))], &[])?;
            println!(
                "Disabled. Bitwarden secrets will not be pulled on the next Hermes invocation. The access token is left in .env."
            );
            Ok(())
        }
        BitwardenAction::Install { force: _ } => {
            let cfg = section_value(root, "bitwarden");
            if let Some(binary) = bitwarden_binary(&cfg, None) {
                println!("bws binary: {}", binary.display());
                Ok(())
            } else {
                bail!(
                    "automatic bws installation is not available in this build (no network downloads); install bws from your package manager or release artifact, or configure --binary-path"
                )
            }
        }
    }
}

fn onepassword_binary(cfg: &Value, override_path: Option<&str>) -> Option<PathBuf> {
    let explicit = override_path
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| cfg_string(cfg, "binary_path"));
    op_source::find_binary(&explicit)
}

fn run_onepassword(root: &Path, action: OnePasswordAction) -> Result<()> {
    match action {
        OnePasswordAction::Status { json: json_output } => {
            let cfg = section_value(root, "onepassword");
            let token_env = default_onepassword_token_env(&cfg);
            let env = secret_sources::profile_environment(root);
            let token_set = env
                .get(&token_env)
                .is_some_and(|value| !value.trim().is_empty());
            let binary = onepassword_binary(&cfg, None);
            let references: Map<String, Value> = cfg
                .get("env")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if json_output {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "enabled": cfg_enabled(&cfg),
                        "account": cfg_string(&cfg, "account"),
                        "token_env": token_env,
                        "token_set": token_set,
                        "binary_present": binary.is_some(),
                        "binary": binary.as_ref().map(|path| path.display().to_string()),
                        "references": references,
                    }))?
                );
            } else {
                println!("1Password secret source");
                println!(
                    "  Enabled: {}",
                    if cfg_enabled(&cfg) { "yes" } else { "no" }
                );
                let account = cfg_string(&cfg, "account");
                println!(
                    "  Account: {}",
                    if account.is_empty() {
                        "default"
                    } else {
                        &account
                    }
                );
                println!("  Token env var: {token_env}");
                println!("  Token in env: {}", if token_set { "yes" } else { "no" });
                println!(
                    "  op binary: {}",
                    binary
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "not found".to_owned())
                );
                println!("  References: {}", references.len());
                for (name, reference) in &references {
                    println!(
                        "    {name} -> {}",
                        reference.as_str().unwrap_or("(invalid)")
                    );
                }
                if !cfg_enabled(&cfg) {
                    println!("  Run `hermes secrets onepassword setup` to enable.");
                }
            }
            Ok(())
        }
        OnePasswordAction::Setup {
            token,
            token_env,
            account,
            binary_path,
            no_verify,
        } => {
            let cfg = section_value(root, "onepassword");
            let token_env = token_env
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| default_onepassword_token_env(&cfg));
            hermes_config::env_file::validate_env_key(&token_env)?;
            let binary = onepassword_binary(&cfg, binary_path.as_deref()).ok_or_else(|| {
                anyhow::anyhow!(
                    "op CLI not found — install it (https://developer.1password.com/docs/cli/get-started/) or pass --binary-path"
                )
            })?;
            let account_value = account
                .as_deref()
                .map(str::trim)
                .map(str::to_owned)
                .unwrap_or_else(|| cfg_string(&cfg, "account"));
            let env = secret_sources::profile_environment(root);
            let token_value = token
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let existing_token = env
                .get(&token_env)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            if let Some(token_value) = token_value.as_deref() {
                if !no_verify {
                    let identity = op_source::probe_whoami(
                        Arc::new(SystemCommandRunner),
                        &binary,
                        &account_value,
                        token_value,
                        &env,
                    )
                    .map_err(|error| anyhow::anyhow!(error))?;
                    println!("Token accepted ({identity}).");
                }
                save_env_secret(root, &token_env, token_value)?;
            } else if existing_token.is_none() && !no_verify {
                let identity =
                    op_source::probe_whoami(Arc::new(SystemCommandRunner), &binary, &account_value, "", &env)
                        .map_err(|error| {
                            anyhow::anyhow!(
                                "no service-account token provided and no active op session ({error}); pass --token or set {token_env}"
                            )
                        })?;
                println!("Using existing op session ({identity}).");
            }
            let mut sets: Vec<(&str, Value)> = vec![
                ("secrets.onepassword.enabled", json!(true)),
                (
                    "secrets.onepassword.service_account_token_env",
                    json!(token_env),
                ),
            ];
            if !account_value.is_empty() {
                sets.push(("secrets.onepassword.account", json!(account_value)));
            }
            if let Some(path) = binary_path
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                sets.push(("secrets.onepassword.binary_path", json!(path)));
            }
            if cfg.get("cache_ttl_seconds").is_none() {
                sets.push(("secrets.onepassword.cache_ttl_seconds", json!(300)));
            }
            if cfg.get("override_existing").is_none() {
                sets.push(("secrets.onepassword.override_existing", json!(true)));
            }
            write_config_edits(root, &sets, &[])?;
            println!("1Password secret source is enabled.");
            println!(
                "  Map credentials: hermes secrets onepassword set OPENAI_API_KEY \"op://Private/OpenAI/api key\""
            );
            Ok(())
        }
        OnePasswordAction::Token { token, no_verify } => {
            let cfg = section_value(root, "onepassword");
            let token_env = default_onepassword_token_env(&cfg);
            let token = token.trim().to_owned();
            if token.is_empty() {
                bail!("service-account token is empty");
            }
            if !no_verify {
                let binary = onepassword_binary(&cfg, None).ok_or_else(|| {
                    anyhow::anyhow!(
                        "op CLI not found — install it or re-run with --no-verify to store anyway"
                    )
                })?;
                let env = secret_sources::profile_environment(root);
                let account = cfg_string(&cfg, "account");
                let identity = op_source::probe_whoami(
                    Arc::new(SystemCommandRunner),
                    &binary,
                    &account,
                    &token,
                    &env,
                )
                .map_err(|error| anyhow::anyhow!(error))?;
                println!("Token accepted ({identity}).");
            }
            save_env_secret(root, &token_env, &token)?;
            clear_source_caches(root, "op_cache.json");
            println!(
                "Stored {token_env} in profile .env; takes effect on the next Hermes invocation."
            );
            Ok(())
        }
        OnePasswordAction::Set { env_var, reference } => {
            let env_var = env_var.trim();
            if !secret_sources::is_valid_env_name(env_var) {
                bail!("{env_var:?} is not a valid environment variable name");
            }
            let map = json!({env_var: reference});
            let (valid, warnings) = op_source::validate_references(Some(&map));
            let Some(validated) = valid.get(env_var) else {
                bail!(
                    "{}",
                    warnings
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "not an op:// secret reference".to_owned())
                );
            };
            write_config_edits(
                root,
                &[(
                    &format!("secrets.onepassword.env.{env_var}"),
                    json!(validated),
                )],
                &[],
            )?;
            println!("Mapped {env_var} -> {validated}");
            Ok(())
        }
        OnePasswordAction::Remove { env_var } => {
            let env_var = env_var.trim();
            let cfg = section_value(root, "onepassword");
            let mapped = cfg
                .get("env")
                .and_then(Value::as_object)
                .is_some_and(|map| map.contains_key(env_var));
            if !mapped {
                bail!("{env_var} is not mapped");
            }
            write_config_edits(root, &[], &[&format!("secrets.onepassword.env.{env_var}")])?;
            println!("Removed mapping for {env_var}");
            Ok(())
        }
        OnePasswordAction::Sync { apply, json } => {
            resolve_secret_sync(root, Some("onepassword"), apply, json)
        }
        OnePasswordAction::Disable => {
            write_config_edits(root, &[("secrets.onepassword.enabled", json!(false))], &[])?;
            println!(
                "Disabled. 1Password references will not be resolved on the next Hermes invocation; mappings are left in config.yaml."
            );
            Ok(())
        }
    }
}

pub fn run(root: &Path, action: SecretsAction) -> Result<()> {
    let store = VaultStore::new(root);
    match action {
        SecretsAction::Bitwarden { action } => {
            run_bitwarden(root, action)?;
        }
        SecretsAction::OnePassword { action } => {
            run_onepassword(root, action)?;
        }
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
            resolve_secret_sync(root, source.as_deref(), apply, json)?;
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

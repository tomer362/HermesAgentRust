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
use hermes_config::secret_sources::bws_install::{
    BwsDownloader, BwsInstaller, ZipBwsExtractor, find_binary_for_profile,
};
use hermes_config::secret_sources::command::{CommandRunner, SystemCommandRunner};
use hermes_config::secret_sources::{
    self, SecretSource, SecretSourceRegistry, bitwarden as bw_source, onepassword as op_source,
};
use hermes_config::vault::{VaultStore, generate_secret, register_secret_value};
use serde_json::{Map, Value, json};

use crate::secret_prompt::{PromptError, SecretPrompt, TerminalPrompt};
use crate::vault_cmd::read_secret_input;

struct CliBwsDownloader;

impl BwsDownloader for CliBwsDownloader {
    fn download(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        let bytes = crate::plugin_download::fetch_archive_bytes(url)
            .map_err(|error| format!("bws archive download failed: {error}"))?;
        if bytes.len() > max_bytes {
            return Err(format!("bws archive exceeds the {max_bytes} byte limit"));
        }
        Ok(bytes)
    }
}

fn cli_bws_installer(runner: Arc<dyn CommandRunner>) -> Arc<BwsInstaller> {
    Arc::new(BwsInstaller::new(
        Arc::new(CliBwsDownloader),
        Arc::new(ZipBwsExtractor),
        runner,
    ))
}

/// Injectable CLI seams: prompt/terminal surface, executable runner and pinned `bws` installer.
struct SecretCliSeams {
    prompt: Arc<dyn SecretPrompt>,
    runner: Arc<dyn CommandRunner>,
    installer: Arc<BwsInstaller>,
}

impl Default for SecretCliSeams {
    fn default() -> Self {
        let runner: Arc<dyn CommandRunner> = Arc::new(SystemCommandRunner);
        Self {
            prompt: Arc::new(TerminalPrompt::new()),
            installer: cli_bws_installer(Arc::clone(&runner)),
            runner,
        }
    }
}

fn prompt_failure(error: PromptError) -> anyhow::Error {
    anyhow::anyhow!("{error}")
}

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
        /// Machine-account access token (stored in `.env`, never in config.yaml). Prompted on a TTY when omitted.
        #[arg(long)]
        access_token: Option<String>,
        /// Bitwarden project UUID to fetch secrets from. Prompted on a TTY when omitted.
        #[arg(long)]
        project_id: Option<String>,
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
        /// New access token (default: masked terminal prompt).
        #[arg(long)]
        access_token: Option<String>,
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
    /// Install or repair the pinned `bws` binary in the profile tool store.
    Install {
        /// Verify and replace an existing managed copy.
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
        /// New service-account token (default: masked terminal prompt).
        #[arg(long)]
        token: Option<String>,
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

fn bitwarden_binary(root: &Path, cfg: &Value, override_path: Option<&str>) -> Option<PathBuf> {
    let explicit = override_path
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| cfg_string(cfg, "binary_path"));
    find_binary_for_profile(root, &explicit)
}

const BWS_NOT_BSM_TOKEN_WARNING: &str = "Warning: token doesn't start with '0.' — usually that means you pasted something other than a BSM access token.";

fn resolve_setup_binary(
    root: &Path,
    cfg: &Value,
    seams: &SecretCliSeams,
    override_path: Option<&str>,
) -> Result<PathBuf> {
    if let Some(explicit) = override_path.map(str::trim).filter(|path| !path.is_empty()) {
        let candidate = PathBuf::from(explicit);
        if !candidate.is_file() {
            bail!("{explicit} is not an executable bws binary.");
        }
        return Ok(candidate);
    }
    if let Some(binary) = bitwarden_binary(root, cfg, None) {
        return Ok(binary);
    }
    let installed = seams.installer.install(root, false).map_err(|error| {
        anyhow::anyhow!(
            "Could not install bws: {error}\n  Manual install: https://github.com/bitwarden/sdk-sm/releases"
        )
    })?;
    Ok(installed.path)
}

fn resolve_bitwarden_server_url(
    root: &Path,
    cfg: &Value,
    requested: Option<&str>,
    prompt: &dyn SecretPrompt,
) -> Result<String> {
    if let Some(candidate) = requested.map(str::trim).filter(|value| !value.is_empty()) {
        return bw_source::validate_server_url(candidate).map_err(|error| anyhow::anyhow!(error));
    }
    let env = secret_sources::profile_environment(root);
    if let Some(env_url) = env
        .get("BWS_SERVER_URL")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        println!("Detected BWS_SERVER_URL={env_url} in your shell — using it.");
        return bw_source::validate_server_url(env_url).map_err(|error| anyhow::anyhow!(error));
    }
    let mut existing = cfg_string(cfg, "server_url");
    if !existing.is_empty() {
        match bw_source::validate_server_url(&existing) {
            Ok(validated) => existing = validated,
            Err(error) => {
                println!("Ignoring stored server_url: {error}");
                existing.clear();
            }
        }
    }
    if !prompt.is_tty() {
        return Ok(String::new());
    }
    if !existing.is_empty() {
        println!(
            "Existing config: {existing}. Press Enter to keep, or pick a different option below."
        );
    }
    let presets: [(&str, &str); 2] = [
        ("US Cloud  (https://vault.bitwarden.com — bws default)", ""),
        (
            "EU Cloud  (https://vault.bitwarden.eu)",
            "https://vault.bitwarden.eu",
        ),
    ];
    prompt.write_line("  #   Region / endpoint");
    for (index, (label, _)) in presets.iter().enumerate() {
        prompt.write_line(&format!("  {}   {}", index + 1, label));
    }
    prompt.write_line("  3   Self-hosted / custom URL");
    let prompt_text = if existing.is_empty() {
        "  Select region [1-3]: ".to_owned()
    } else {
        "  Select region [1-3] (Enter to keep current): ".to_owned()
    };
    let choice = prompt
        .select_index(
            &prompt_text,
            3,
            !existing.is_empty(),
            Some("  Enter a number."),
        )
        .map_err(prompt_failure)?;
    if choice == 0 {
        return Ok(existing);
    }
    if choice <= presets.len() {
        return Ok(presets[choice - 1].1.to_owned());
    }
    loop {
        let custom = prompt
            .line("  Enter your Bitwarden server URL (e.g. https://vault.example.com): ")
            .map_err(prompt_failure)?;
        if custom.trim().is_empty() {
            bail!("Empty URL, aborting.");
        }
        match bw_source::validate_server_url(custom.trim()) {
            Ok(validated) => return Ok(validated),
            Err(error) => prompt.write_line(&format!("  {error}")),
        }
    }
}

fn choose_bitwarden_project(
    root: &Path,
    seams: &SecretCliSeams,
    binary: &Path,
    access_token: &str,
    server_url: &str,
    requested: Option<&str>,
    prompt: &dyn SecretPrompt,
) -> Result<String> {
    if let Some(project_id) = requested.map(str::trim).filter(|value| !value.is_empty()) {
        return bw_source::validate_project_id(project_id).map_err(|error| anyhow::anyhow!(error));
    }
    if !prompt.is_tty() {
        bail!("--project-id is required in non-interactive mode");
    }
    let env = secret_sources::profile_environment(root);
    let projects = bw_source::list_projects(
        Arc::clone(&seams.runner),
        binary,
        access_token,
        server_url,
        &env,
    )
    .map_err(|error| anyhow::anyhow!(error))?;
    if projects.is_empty() {
        bail!(
            "No projects visible to this machine account. In the Bitwarden web app, open the machine account → Projects tab and grant it access to at least one project."
        );
    }
    prompt.write_line("  #   Name   ID");
    for (index, project) in projects.iter().enumerate() {
        prompt.write_line(&format!(
            "  {}   {}   {}",
            index + 1,
            project.name,
            project.id
        ));
    }
    let index = prompt
        .select_index(
            &format!("  Select project [1-{}]: ", projects.len()),
            projects.len(),
            false,
            Some("  Enter a number."),
        )
        .map_err(prompt_failure)?;
    Ok(projects[index - 1].id.clone())
}

fn run_bitwarden(root: &Path, action: BitwardenAction, seams: &SecretCliSeams) -> Result<()> {
    match action {
        BitwardenAction::Status { json: json_output } => {
            let cfg = section_value(root, "bitwarden");
            let token_env = default_bitwarden_token_env(&cfg);
            let env = secret_sources::profile_environment(root);
            let token_set = env
                .get(&token_env)
                .is_some_and(|value| !value.trim().is_empty());
            let binary = bitwarden_binary(root, &cfg, None);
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
            let prompt = seams.prompt.as_ref();
            let interactive = prompt.is_tty();
            let provided_token = access_token
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let provided_project = project_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            if !interactive {
                let mut missing = Vec::new();
                if provided_token.is_none() {
                    missing.push("--access-token");
                }
                if provided_project.is_none() {
                    missing.push("--project-id");
                }
                if !missing.is_empty() {
                    bail!(
                        "Non-interactive mode (no TTY) requires all setup flags. Missing: {}\n\n  Usage:\n    hermes secrets bitwarden setup --access-token '0.xxx' --project-id '<uuid>' --server-url 'https://vault.bitwarden.com'",
                        missing.join(", ")
                    );
                }
            }
            let binary = resolve_setup_binary(root, &cfg, seams, binary_path.as_deref())?;
            let access_token = match provided_token {
                Some(token) => token,
                None => {
                    prompt
                        .write_line(
                            "Create an access token: Bitwarden web app → Secrets Manager → Machine accounts → Access tokens.",
                        );
                    let token = prompt
                        .masked_secret(&format!("  Paste access token ({token_env}): "))
                        .map_err(prompt_failure)?
                        .trim()
                        .to_owned();
                    if token.is_empty() {
                        bail!("Empty token, aborting.");
                    }
                    if !token.starts_with("0.") {
                        println!("  {BWS_NOT_BSM_TOKEN_WARNING} Continuing anyway.");
                    }
                    token
                }
            };
            let server_url =
                resolve_bitwarden_server_url(root, &cfg, server_url.as_deref(), prompt)?;
            if interactive {
                if server_url.is_empty() {
                    println!("  using bws default (US Cloud, https://vault.bitwarden.com)");
                } else {
                    println!("  using {server_url}");
                }
            }
            let project_id = choose_bitwarden_project(
                root,
                seams,
                &binary,
                &access_token,
                &server_url,
                provided_project.as_deref(),
                prompt,
            )?;
            if !no_verify {
                if interactive {
                    // Test-fetch before persisting so a bad token or project never replaces a
                    // working `.env` token.
                    let source = bw_source::BitwardenSource::with_seams(
                        Arc::clone(&seams.runner),
                        Some(binary.clone()),
                        Arc::new(|_| {}),
                    );
                    let mut env = secret_sources::profile_environment(root);
                    env.insert(token_env.clone(), access_token.clone());
                    if !server_url.is_empty() {
                        env.insert("BWS_SERVER_URL".to_owned(), server_url.clone());
                    }
                    let fetch_cfg = json!({
                        "enabled": true,
                        "project_id": project_id,
                        "server_url": server_url,
                        "access_token_env": token_env,
                        "cache_ttl_seconds": 0
                    });
                    let result = source.fetch(
                        &fetch_cfg,
                        &secret_sources::FetchContext::new(root, env, now_unix()),
                    );
                    if let Some(error) = result.error {
                        bail!("Fetch failed: {error}");
                    }
                    if result.secrets.is_empty() {
                        println!("Fetch succeeded but the project has no secrets.");
                    } else {
                        println!(
                            "Fetch succeeded ({} secret(s) visible).",
                            result.secrets.len()
                        );
                    }
                } else {
                    let env = secret_sources::profile_environment(root);
                    let projects = bw_source::verify_access_token(
                        Arc::clone(&seams.runner),
                        &binary,
                        &access_token,
                        &server_url,
                        &env,
                    )
                    .map_err(|error| anyhow::anyhow!(error))?;
                    println!("Token accepted ({projects} project(s) visible).");
                }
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
            let prompt = seams.prompt.as_ref();
            let access_token = match access_token
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
            {
                Some(token) => token,
                None => {
                    if !prompt.is_tty() {
                        bail!("No TTY — pass the token with --access-token.");
                    }
                    println!(
                        "Create a new token in the Bitwarden web app:\n  Secrets Manager → Machine accounts → [your account] → Access tokens → Create access token"
                    );
                    let token = prompt
                        .masked_secret(&format!("Paste new access token ({token_env}): "))
                        .map_err(prompt_failure)?
                        .trim()
                        .to_owned();
                    if token.is_empty() {
                        bail!("Empty token, aborting.");
                    }
                    if !token.starts_with("0.") {
                        println!("{BWS_NOT_BSM_TOKEN_WARNING}");
                    }
                    token
                }
            };
            if !no_verify {
                let binary = match bitwarden_binary(root, &cfg, None) {
                    Some(binary) => binary,
                    None => seams.installer.install(root, false).map(|installed| installed.path).map_err(|_| {
                        anyhow::anyhow!(
                            "bws binary not available — cannot verify.  Re-run with --no-verify to store anyway"
                        )
                    })?,
                };
                println!("Verifying against Bitwarden…");
                let env = secret_sources::profile_environment(root);
                let server_url = cfg_string(&cfg, "server_url");
                let projects = bw_source::list_projects(
                    Arc::clone(&seams.runner),
                    &binary,
                    &access_token,
                    &server_url,
                    &env,
                )
                .map_err(|error| {
                    anyhow::anyhow!("Token verification failed: {error} — nothing was changed.")
                })?;
                println!(
                    "Token accepted ({} project{} visible).",
                    projects.len(),
                    if projects.len() == 1 { "" } else { "s" }
                );
                let configured_project = cfg_string(&cfg, "project_id");
                if !configured_project.is_empty()
                    && !projects.is_empty()
                    && !projects
                        .iter()
                        .any(|project| project.id == configured_project)
                {
                    println!(
                        "Warning: configured project {configured_project} is not visible to this machine account."
                    );
                }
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
        BitwardenAction::Install { force } => {
            let cfg = section_value(root, "bitwarden");
            if !force && let Some(binary) = bitwarden_binary(root, &cfg, None) {
                println!("bws binary: {}", binary.display());
                return Ok(());
            }
            let installed = seams
                .installer
                .install(root, force)
                .map_err(|error| anyhow::anyhow!("Install failed: {error}"))?;
            println!(
                "bws binary: {}  ({})",
                installed.path.display(),
                installed.probe
            );
            Ok(())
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

fn run_onepassword(root: &Path, action: OnePasswordAction, seams: &SecretCliSeams) -> Result<()> {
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
                        Arc::clone(&seams.runner),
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
                    op_source::probe_whoami(Arc::clone(&seams.runner), &binary, &account_value, "", &env)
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
            let prompt = seams.prompt.as_ref();
            let token = match token
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
            {
                Some(token) => token,
                None => {
                    if !prompt.is_tty() {
                        bail!("No TTY — pass the token with --token.");
                    }
                    println!(
                        "Create a new service-account token at https://my.1password.com → Developer → Service Accounts."
                    );
                    let token = prompt
                        .masked_secret(&format!("Paste new token ({token_env}): "))
                        .map_err(prompt_failure)?
                        .trim()
                        .to_owned();
                    if token.is_empty() {
                        bail!("Empty token, aborting.");
                    }
                    token
                }
            };
            if !no_verify {
                let binary = onepassword_binary(&cfg, None).ok_or_else(|| {
                    anyhow::anyhow!(
                        "op CLI not found — install it or re-run with --no-verify to store anyway"
                    )
                })?;
                let env = secret_sources::profile_environment(root);
                let account = cfg_string(&cfg, "account");
                let identity = op_source::probe_whoami(
                    Arc::clone(&seams.runner),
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
    run_with_seams(root, action, &SecretCliSeams::default())
}

fn run_with_seams(root: &Path, action: SecretsAction, seams: &SecretCliSeams) -> Result<()> {
    // Source verbs and top-level sync start the profile's configured secret-source helpers and
    // read config.yaml again; a profile a plugin runs elsewhere is that backend's to resolve.
    if matches!(
        &action,
        SecretsAction::Bitwarden { .. }
            | SecretsAction::OnePassword { .. }
            | SecretsAction::Sync { .. }
    ) && let Some(entry) = hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(root)
    {
        eprintln!("{}", entry.message());
        std::process::exit(1);
    }
    let store = VaultStore::new(root);
    match action {
        SecretsAction::Bitwarden { action } => {
            run_bitwarden(root, action, seams)?;
        }
        SecretsAction::OnePassword { action } => {
            run_onepassword(root, action, seams)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_config::secret_sources::command::{CommandOutput, CommandRequest};
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct FakePrompt {
        tty: bool,
        secrets: Mutex<VecDeque<Result<String, PromptError>>>,
        lines: Mutex<VecDeque<Result<String, PromptError>>>,
        writes: Mutex<Vec<String>>,
    }

    impl FakePrompt {
        fn tty() -> Arc<Self> {
            Arc::new(Self {
                tty: true,
                secrets: Mutex::new(VecDeque::new()),
                lines: Mutex::new(VecDeque::new()),
                writes: Mutex::new(Vec::new()),
            })
        }

        fn non_tty() -> Arc<Self> {
            Arc::new(Self {
                tty: false,
                secrets: Mutex::new(VecDeque::new()),
                lines: Mutex::new(VecDeque::new()),
                writes: Mutex::new(Vec::new()),
            })
        }

        fn secret(&self, value: &str) {
            self.secrets.lock().unwrap().push_back(Ok(value.to_owned()));
        }

        fn line(&self, value: &str) {
            self.lines.lock().unwrap().push_back(Ok(value.to_owned()));
        }
    }

    impl SecretPrompt for FakePrompt {
        fn is_tty(&self) -> bool {
            self.tty
        }

        fn masked_secret(&self, _prompt: &str) -> Result<String, PromptError> {
            self.secrets
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(PromptError::Eof))
        }

        fn line(&self, _prompt: &str) -> Result<String, PromptError> {
            self.lines
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(PromptError::Eof))
        }

        fn write_line(&self, text: &str) {
            self.writes.lock().unwrap().push(text.to_owned());
        }
    }

    #[derive(Default)]
    struct FakeRunner {
        replies: Mutex<VecDeque<CommandOutput>>,
        requests: Mutex<Vec<CommandRequest>>,
    }

    impl FakeRunner {
        fn new(replies: Vec<CommandOutput>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                requests: Mutex::new(Vec::new()),
            })
        }
    }

    fn output(status: i32, stdout: &str, stderr: &str) -> CommandOutput {
        CommandOutput {
            status,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
            timed_out: false,
            stdout_capped: false,
            stderr_capped: false,
            spawn_error: None,
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, request: &CommandRequest) -> CommandOutput {
            self.requests.lock().unwrap().push(request.clone());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| output(1, "", "unexpected call"))
        }
    }

    fn seams(prompt: Arc<dyn SecretPrompt>, runner: Arc<FakeRunner>) -> SecretCliSeams {
        let runner: Arc<dyn CommandRunner> = runner;
        SecretCliSeams {
            prompt,
            installer: cli_bws_installer(Arc::clone(&runner)),
            runner,
        }
    }

    fn seed(root: &Path, config: &str, env: &str) {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("config.yaml"), config).unwrap();
        std::fs::write(root.join(".env"), env).unwrap();
    }

    fn configured(profile: &Path, key: &str) -> Value {
        let source = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
        hermes_config::document::parse_document(&source).unwrap()[key].clone()
    }

    #[test]
    fn bitwarden_setup_interactive_wizard_prompts_region_project_and_test_fetches() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        seed(
            profile,
            "model:\n  default: safe-model\n",
            "BWS_ACCESS_TOKEN=old-token\n",
        );
        let fake_bws = profile.join("bws-test-bin");
        std::fs::write(&fake_bws, "#!/bin/sh\n").unwrap();
        let project_id = "12345678-1234-1234-1234-123456789abc";
        let runner = FakeRunner::new(vec![
            output(
                0,
                &format!("[{{\"id\":\"{project_id}\",\"name\":\"Production\"}}]"),
                "",
            ),
            output(0, r#"[{"key":"BW_SECRET","value":"bw-value"}]"#, ""),
        ]);
        let prompt = FakePrompt::tty();
        prompt.secret("0.new-token-value");
        prompt.line("2"); // EU cloud
        prompt.line("1"); // first project
        let action = BitwardenAction::Setup {
            access_token: None,
            project_id: None,
            server_url: None,
            binary_path: Some(fake_bws.display().to_string()),
            no_verify: false,
        };
        run_bitwarden(profile, action, &seams(prompt.clone(), Arc::clone(&runner))).unwrap();

        let env_text = std::fs::read_to_string(profile.join(".env")).unwrap();
        assert!(
            env_text.contains("BWS_ACCESS_TOKEN=0.new-token-value"),
            "{env_text}"
        );
        let config = configured(profile, "secrets");
        assert_eq!(config["bitwarden"]["enabled"], true);
        assert_eq!(config["bitwarden"]["project_id"], project_id);
        assert_eq!(
            config["bitwarden"]["server_url"],
            "https://vault.bitwarden.eu"
        );
        assert_eq!(
            config["bitwarden"]["binary_path"],
            fake_bws.display().to_string()
        );
        let requests = runner.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].args[..2],
            ["project".to_owned(), "list".to_owned()]
        );
        assert_eq!(
            requests[0].env.get("BWS_ACCESS_TOKEN").map(String::as_str),
            Some("0.new-token-value")
        );
        assert_eq!(
            requests[0].env.get("BWS_SERVER_URL").map(String::as_str),
            Some("https://vault.bitwarden.eu")
        );
        assert!(!requests[0].args.iter().any(|arg| arg.contains("new-token")));
        assert_eq!(
            requests[1].args[..2],
            ["secret".to_owned(), "list".to_owned()]
        );
        assert_eq!(
            requests[1].args.last().map(String::as_str),
            Some(project_id)
        );
        assert!(
            prompt
                .writes
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains("Production"))
        );
    }

    #[test]
    fn bitwarden_interactive_failed_fetch_does_not_replace_existing_token_or_enable() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        seed(
            profile,
            "model:\n  default: safe-model\nsecrets:\n  bitwarden:\n    enabled: false\n",
            "BWS_ACCESS_TOKEN=0.old-token-value\n",
        );
        let fake_bws = profile.join("bws-test-bin");
        std::fs::write(&fake_bws, "#!/bin/sh\n").unwrap();
        let project_id = "12345678-1234-1234-1234-123456789abc";
        let runner = FakeRunner::new(vec![
            output(
                0,
                &format!("[{{\"id\":\"{project_id}\",\"name\":\"Production\"}}]"),
                "",
            ),
            output(1, "", "[401 Unauthorized] invalid_token"),
        ]);
        let prompt = FakePrompt::tty();
        prompt.secret("0.bad-pasted-token");
        prompt.line("1");
        prompt.line("1");
        let action = BitwardenAction::Setup {
            access_token: None,
            project_id: None,
            server_url: Some("https://vault.bitwarden.com".to_owned()),
            binary_path: Some(fake_bws.display().to_string()),
            no_verify: false,
        };
        let error = run_bitwarden(profile, action, &seams(prompt, runner)).unwrap_err();
        assert!(error.to_string().contains("Fetch failed"), "{error}");
        let env_text = std::fs::read_to_string(profile.join(".env")).unwrap();
        assert!(
            env_text.contains("BWS_ACCESS_TOKEN=0.old-token-value"),
            "{env_text}"
        );
        assert!(!env_text.contains("bad-pasted-token"), "{env_text}");
        assert_eq!(
            configured(profile, "secrets")["bitwarden"]["enabled"],
            false
        );
    }

    #[test]
    fn non_interactive_setup_and_token_require_flags_without_tty() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        seed(profile, "model:\n  default: safe-model\n", "");
        let runner = FakeRunner::new(Vec::new());
        let action = BitwardenAction::Setup {
            access_token: None,
            project_id: None,
            server_url: None,
            binary_path: None,
            no_verify: true,
        };
        let error = run_bitwarden(
            profile,
            action,
            &seams(FakePrompt::non_tty(), Arc::clone(&runner)),
        )
        .unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains("--access-token") && text.contains("--project-id"),
            "{text}"
        );

        let error = run_bitwarden(
            profile,
            BitwardenAction::Token {
                access_token: None,
                no_verify: true,
            },
            &seams(FakePrompt::non_tty(), Arc::clone(&runner)),
        )
        .unwrap_err();
        assert!(error.to_string().contains("No TTY"), "{error}");

        let error = run_onepassword(
            profile,
            OnePasswordAction::Token {
                token: None,
                no_verify: true,
            },
            &seams(FakePrompt::non_tty(), runner),
        )
        .unwrap_err();
        assert!(error.to_string().contains("No TTY"), "{error}");
    }

    #[test]
    fn bitwarden_and_onepassword_token_rotation_prompt_masked_and_store() {
        let temp = tempfile::tempdir().unwrap();
        let bitwarden_profile = temp.path().join("bitwarden-profile");
        seed(&bitwarden_profile, "model:\n  default: safe-model\n", "");
        let fake_bws = bitwarden_profile.join("bws");
        std::fs::write(&fake_bws, "#!/bin/sh\n").unwrap();
        let project_id = "12345678-1234-1234-1234-123456789abc";
        seed(
            &bitwarden_profile,
            &format!(
                "model:\n  default: safe-model\nsecrets:\n  bitwarden:\n    enabled: true\n    project_id: {project_id}\n    binary_path: {}\n",
                fake_bws.display()
            ),
            "",
        );
        let runner = FakeRunner::new(vec![output(
            0,
            &format!("[{{\"id\":\"{project_id}\",\"name\":\"Production\"}}]"),
            "",
        )]);
        let prompt = FakePrompt::tty();
        prompt.secret("0.rotated-token-value");
        run_bitwarden(
            &bitwarden_profile,
            BitwardenAction::Token {
                access_token: None,
                no_verify: false,
            },
            &seams(prompt, Arc::clone(&runner)),
        )
        .unwrap();
        let env_text = std::fs::read_to_string(bitwarden_profile.join(".env")).unwrap();
        assert!(env_text.contains("BWS_ACCESS_TOKEN=0.rotated-token-value"));
        let request = &runner.requests.lock().unwrap()[0];
        assert_eq!(request.program, fake_bws.display().to_string());
        assert_eq!(
            request.env.get("BWS_ACCESS_TOKEN").map(String::as_str),
            Some("0.rotated-token-value")
        );

        let op_profile = temp.path().join("op-profile");
        seed(&op_profile, "model:\n  default: safe-model\n", "");
        let fake_op = op_profile.join("op");
        std::fs::write(&fake_op, "#!/bin/sh\n").unwrap();
        seed(
            &op_profile,
            &format!(
                "model:\n  default: safe-model\nsecrets:\n  onepassword:\n    enabled: true\n    binary_path: {}\n",
                fake_op.display()
            ),
            "",
        );
        let op_runner = FakeRunner::new(vec![output(0, "account: tester@example.test\n", "")]);
        let prompt = FakePrompt::tty();
        prompt.secret("op_rotated_token");
        run_onepassword(
            &op_profile,
            OnePasswordAction::Token {
                token: None,
                no_verify: false,
            },
            &seams(prompt, Arc::clone(&op_runner)),
        )
        .unwrap();
        let env_text = std::fs::read_to_string(op_profile.join(".env")).unwrap();
        assert!(env_text.contains("OP_SERVICE_ACCOUNT_TOKEN=op_rotated_token"));
        let request = &op_runner.requests.lock().unwrap()[0];
        assert_eq!(request.program, fake_op.display().to_string());
        assert_eq!(request.args, vec!["whoami".to_owned()]);
    }
}

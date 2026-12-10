//! `hermes auth`: manage pooled provider credentials, as upstream `hermes_cli/auth_commands.py`.
//!
//! `add` stores an API key (or, for `nous`, runs the portal's device-code login), `list` shows
//! every pool with each entry's status, `remove` and `reset` take an index, entry id or exact
//! label, and `refresh` renews a pooled OAuth login. Entries live in the profile's `auth.json`
//! under `credential_pool.<provider>`.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

use anyhow::{Result, bail};
use clap::{Subcommand, ValueEnum};
use hermes_config::model::ModelConfig;
use hermes_providers::oauth;
use hermes_providers::pool::{
    self, AUTH_TYPE_OAUTH, Credential, Pool, STATUS_DEAD, STATUS_EXHAUSTED, Strategy,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum AuthType {
    Oauth,
    #[value(name = "api-key", alias = "api_key")]
    ApiKey,
}

#[derive(Subcommand)]
pub enum AuthAction {
    /// Add a pooled credential.
    Add {
        /// Provider id (for example: openrouter, anthropic, nous, or a custom provider).
        provider: String,
        /// Credential type to add.
        #[arg(long = "type", value_enum)]
        auth_type: Option<AuthType>,
        /// Optional display label.
        #[arg(long)]
        label: Option<String>,
        /// API key value (otherwise read from standard input).
        #[arg(long)]
        api_key: Option<String>,
        /// Place the new credential at this priority (0 = tried first under fill_first);
        /// appends last when omitted.
        #[arg(long)]
        priority: Option<i64>,
        /// Nous portal base URL.
        #[arg(long)]
        portal_url: Option<String>,
        /// Nous inference base URL.
        #[arg(long)]
        inference_url: Option<String>,
    },
    /// List pooled credentials.
    List {
        /// Optional provider filter.
        provider: Option<String>,
    },
    /// Remove a pooled credential by index, id, or label.
    Remove { provider: String, target: String },
    /// Clear exhaustion status for a provider's credentials (all, or one target).
    Reset {
        provider: String,
        target: Option<String>,
    },
    /// Move a pooled credential to a priority (0 = tried first under fill_first).
    Priority {
        provider: String,
        /// Credential index, entry id, or exact label.
        target: String,
        /// New priority; the others are renumbered.
        #[arg(allow_negative_numbers = true)]
        priority: i64,
    },
    /// Log out a provider and clear stored auth state.
    Logout { provider: String },
    /// Refresh a pooled OAuth credential's tokens and clear its cooldown.
    Refresh {
        provider: String,
        target: Option<String>,
    },
}

/// Providers whose `auth add` defaults to OAuth (the ones this port can log in to).
const OAUTH_DEFAULT_PROVIDERS: [&str; 1] = ["nous"];

fn unknown_provider(provider: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "Unknown provider '{provider}'. Run `hermes auth` to see the provider list, or `hermes model` to pick one interactively."
    )
}

/// The pool key `provider` names: a configured custom provider's key, else the built-in's
/// canonical name. `listed` also accepts any key `auth.json` already holds.
fn pool_key(root: &Path, provider: &str, listed: bool) -> Result<String> {
    let raw = provider.trim();
    if raw.is_empty() {
        bail!("Provider is required.");
    }
    let text = hermes_config::profile_config::read_config(root)?;
    let config = ModelConfig::parse(&text)?;
    if let Some(entry) = hermes_providers::custom::find(&config.custom_providers, raw) {
        return Ok(pool::custom_pool_key(
            &entry.name,
            entry.provider_key.as_deref(),
        ));
    }
    let normalized = hermes_config::providers::normalize_name(raw);
    if let Some(profile) = hermes_providers::registry::route_profile(&normalized) {
        return Ok(profile.name.to_owned());
    }
    if listed {
        let stored = Pool::stored_keys(root)?;
        if let Some(key) = stored
            .into_iter()
            .find(|key| key == raw || *key == normalized)
        {
            return Ok(key);
        }
    }
    Err(unknown_provider(raw))
}

fn load(root: &Path, provider: &str) -> Result<Pool> {
    Ok(Pool::load(
        root,
        provider,
        Strategy::for_profile(root, provider),
    )?)
}

fn display_source(source: &str) -> &str {
    source.strip_prefix("manual:").unwrap_or(source)
}

/// `_format_wait`: the two largest units, e.g. `3h 2m`.
pub fn format_wait(seconds: f64) -> String {
    let remaining = seconds.max(0.0).ceil() as u64;
    let (minutes, secs) = (remaining / 60, remaining % 60);
    let (hours, minutes) = (minutes / 60, minutes % 60);
    let (days, hours) = (hours / 24, hours % 24);
    let parts = [(days, "d"), (hours, "h"), (minutes, "m"), (secs, "s")];
    let first = parts.iter().position(|(value, _)| *value != 0).unwrap_or(3);
    parts[first..(first + 2).min(4)]
        .iter()
        .map(|(value, unit)| format!("{value}{unit}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// (label, show the retry window, HTTP codes, reason tokens, message tokens): first match wins.
type ExhaustedClass = (
    &'static str,
    bool,
    &'static [u16],
    &'static [&'static str],
    &'static [&'static str],
);

/// `_classify_exhausted_status`: (label, show the retry window).
fn classify(entry: &Credential) -> (&'static str, bool) {
    let code = entry.last_error_code;
    let reason = entry
        .last_error_reason
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let message = entry
        .last_error_message
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let classes: [ExhaustedClass; 2] = [
        (
            "rate-limited",
            true,
            &[429],
            &["rate_limit", "usage_limit", "quota", "exhausted"],
            &["rate limit", "usage limit", "quota", "too many requests"],
        ),
        (
            "auth failed",
            false,
            &[401, 403],
            &[
                "invalid_token",
                "invalid_grant",
                "unauthorized",
                "forbidden",
                "auth",
            ],
            &[
                "unauthorized",
                "forbidden",
                "expired",
                "revoked",
                "invalid token",
                "authentication",
            ],
        ),
    ];
    for (label, window, codes, reasons, messages) in classes {
        if code.is_some_and(|code| codes.contains(&code))
            || reasons.iter().any(|token| reason.contains(token))
            || messages.iter().any(|token| message.contains(token))
        {
            return (label, window);
        }
    }
    ("exhausted", true)
}

/// `_format_exhausted_status`.
fn status_text(entry: &Credential, now: f64) -> String {
    let reason = entry
        .last_error_reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty());
    if entry.last_status.as_deref() == Some(STATUS_DEAD) {
        let reason = reason
            .map(|reason| format!(" {reason}"))
            .unwrap_or_default();
        return format!(" signed out{reason} (left rotation; sign in again)");
    }
    if entry.last_status.as_deref() != Some(STATUS_EXHAUSTED) {
        return String::new();
    }
    let (label, window) = classify(entry);
    let reason = reason
        .map(|reason| format!(" {reason}"))
        .unwrap_or_default();
    let code = entry
        .last_error_code
        .filter(|code| *code != 0)
        .map(|code| format!(" ({code})"))
        .unwrap_or_default();
    let head = format!(" {label}{reason}{code}");
    if !window {
        return format!("{head} (re-auth may be required)");
    }
    let Some(until) = entry.exhausted_until(false) else {
        return head;
    };
    let remaining = (until - now).max(0.0).ceil();
    if remaining <= 0.0 {
        return format!("{head} (ready to retry)");
    }
    format!("{head} ({} left)", format_wait(remaining))
}

fn read_key(out: &mut dyn Write) -> Result<Option<String>> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        write!(out, "Paste your API key: ")?;
        out.flush()?;
    }
    let mut line = String::new();
    stdin.lock().read_line(&mut line)?;
    let line = line.trim().to_owned();
    Ok((!line.is_empty()).then_some(line))
}

/// `_report_priority`: the effective priority, and why it differs from the request.
fn report_move(
    root: &Path,
    out: &mut dyn Write,
    pool: &mut Pool,
    provider: &str,
    id: &str,
    requested: i64,
    (verb, preposition): (&str, &str),
) -> Result<()> {
    let Some(moved) = pool.move_entry(id, requested)? else {
        bail!("No credential matching \"{id}\" for provider {provider}.");
    };
    writeln!(
        out,
        "{verb} {provider} credential \"{}\" {preposition} priority {} (#{} in `hermes auth list {provider}`)",
        moved.label,
        moved.priority,
        moved.priority + 1
    )?;
    let size = pool.entries().len();
    if moved.priority != requested {
        let reason = if requested < 0 || usize::try_from(requested).is_ok_and(|at| at >= size) {
            format!("the pool has {size} credentials, so it was clamped")
        } else {
            "anthropic keeps manually added credentials ahead of seeded ones".to_owned()
        };
        eprintln!(
            "note: requested priority {requested}; effective priority is {} because {reason}.",
            moved.priority
        );
    }
    let strategy = Strategy::for_profile(root, provider);
    if strategy != Strategy::FillFirst {
        eprintln!(
            "note: {provider} uses the {} strategy; priority only orders fill_first selection.",
            strategy.name()
        );
    }
    Ok(())
}

/// `_remove_env_source`: removing an `env:<VAR>` credential clears the variable from `.env`.
fn remove_env_source(
    root: &Path,
    out: &mut dyn Write,
    provider: &str,
    removed: &Credential,
) -> Result<()> {
    let Some(variable) = removed
        .source
        .strip_prefix("env:")
        .filter(|v| !v.is_empty())
    else {
        return Ok(());
    };
    let in_process = std::env::var_os(variable).is_some_and(|value| !value.is_empty());
    let in_dotenv = std::fs::read_to_string(root.join(".env")).is_ok_and(|text| {
        text.lines()
            .any(|line| line.trim().starts_with(&format!("{variable}=")))
    });
    if crate::config_cmd::unset_env_value(root, variable).unwrap_or(false) {
        writeln!(out, "Cleared {variable} from .env")?;
    }
    if in_process && !in_dotenv {
        writeln!(
            out,
            "Note: {variable} is still set in your shell environment (not in ~/.hermes/.env)."
        )?;
        writeln!(
            out,
            "  Unset it there (shell profile, systemd EnvironmentFile, launchd plist, etc.) or it will keep being visible to Hermes."
        )?;
        writeln!(
            out,
            "  The pool entry is now suppressed - Hermes will ignore {variable} until you run `hermes auth add {provider}`."
        )?;
    }
    Ok(())
}

/// `PROVIDER_REGISTRY` display names for the providers `hermes logout` names.
fn registry_name(provider: &str) -> Option<&'static str> {
    const NAMES: [(&str, &str); 38] = [
        ("nous", "Nous Portal"),
        ("openai-codex", "OpenAI Codex"),
        ("openai-api", "OpenAI API"),
        ("xai-oauth", "xAI Grok OAuth (SuperGrok / Premium+)"),
        ("qwen-oauth", "Qwen OAuth"),
        ("minimax-oauth", "MiniMax (OAuth \u{b7} minimax.io)"),
        ("lmstudio", "LM Studio"),
        ("zai", "Z.AI / GLM"),
        ("kimi-coding", "Kimi / Moonshot"),
        ("kimi-coding-cn", "Kimi / Moonshot (China)"),
        ("stepfun", "StepFun Step Plan"),
        ("arcee", "Arcee AI"),
        ("gmi", "GMI Cloud"),
        ("actual", "Actual Computer"),
        ("minimax", "MiniMax"),
        ("anthropic", "Anthropic"),
        ("alibaba", "Qwen Cloud"),
        ("alibaba-coding-plan", "Alibaba Cloud (Coding Plan)"),
        ("minimax-cn", "MiniMax (China)"),
        ("deepseek", "DeepSeek"),
        ("xai", "xAI"),
        ("nvidia", "NVIDIA NIM"),
        ("ai-gateway", "Vercel AI Gateway"),
        ("opencode-zen", "OpenCode Zen"),
        ("opencode-go", "OpenCode Go"),
        ("kilocode", "Kilo Code"),
        ("huggingface", "Hugging Face"),
        ("xiaomi", "Xiaomi MiMo"),
        ("tencent-tokenhub", "Tencent TokenHub"),
        ("tencent-tokenplan", "Tencent TokenPlan"),
        ("ollama-cloud", "Ollama Cloud"),
        ("bedrock", "AWS Bedrock"),
        ("vertex", "Google Vertex AI"),
        ("azure-foundry", "Azure Foundry"),
        ("meta-ai", "Meta AI"),
        ("router", "Router"),
        ("copilot", "GitHub Copilot"),
        ("gemini", "Google AI Studio"),
    ];
    NAMES
        .iter()
        .find(|(id, _)| *id == provider)
        .map(|(_, name)| *name)
}

/// `is_known_auth_provider`: a registry id, or a built-in route the port resolves to one.
fn known_auth_provider(provider: &str) -> bool {
    let normalized = provider.trim().to_lowercase();
    registry_name(&normalized).is_some()
        || hermes_providers::registry::route_profile(&hermes_config::providers::normalize_name(
            &normalized,
        ))
        .is_some()
}

/// `OAUTH_PROVIDER_FLOWS[...].logout_from_config`.
const LOGOUT_FROM_CONFIG: [&str; 3] = ["nous", "openai-codex", "xai-oauth"];

fn config_provider(root: &Path) -> Option<String> {
    let text = hermes_config::profile_config::read_config(root).ok()?;
    let config = hermes_config::document::parse_document(&text).ok()?;
    hermes_config::document::get_path(&config, "model.provider")
        .ok()
        .flatten()
        .and_then(serde_json::Value::as_str)
        .map(|provider| provider.trim().to_lowercase())
        .filter(|provider| !provider.is_empty())
}

/// `_reset_config_provider`: `model.provider` back to auto (a present `base_url` to OpenRouter).
fn reset_config_provider(root: &Path) -> Result<()> {
    let source = hermes_config::profile_config::read_config(root)?;
    if source.trim().is_empty() {
        return Ok(());
    }
    let config = hermes_config::document::parse_document(&source)?;
    if !hermes_config::document::get_path(&config, "model")
        .ok()
        .flatten()
        .is_some_and(serde_json::Value::is_object)
    {
        return Ok(());
    }
    let mut updated = hermes_config::document::set_text(
        &source,
        "model.provider",
        &serde_json::Value::String("auto".to_owned()),
        false,
    )?;
    if hermes_config::document::get_path(&config, "model.base_url")
        .ok()
        .flatten()
        .is_some()
    {
        updated = hermes_config::document::set_text(
            &updated,
            "model.base_url",
            &serde_json::Value::String("https://openrouter.ai/api/v1".to_owned()),
            false,
        )?;
    }
    crate::config_cmd::write_config(root, &updated)
}

/// `hermes logout [--provider P]` / `hermes auth logout P`: `auth.logout_command`.
pub fn logout(root: &Path, provider: Option<&str>, validated: bool) -> Result<()> {
    let provider = provider
        .map(str::trim)
        .filter(|provider| !provider.is_empty());
    if let Some(provider) = provider
        && !validated
        && !known_auth_provider(provider)
    {
        println!("Unknown provider: {provider}");
        std::process::exit(1);
    }
    let target = match provider {
        Some(provider) => Some(provider.to_lowercase()),
        None => pool::active_provider(root)?.or_else(|| {
            config_provider(root).filter(|name| LOGOUT_FROM_CONFIG.contains(&name.as_str()))
        }),
    };
    let Some(target) = target else {
        println!("No provider is currently logged in.");
        return Ok(());
    };
    let reset_config =
        registry_name(&target).is_some() && config_provider(root).as_deref() == Some(&target);
    let name = registry_name(&target).unwrap_or(&target).to_owned();
    let cleared =
        pool::clear_provider_auth(root, Some(&target))?.is_some_and(|(_, cleared)| cleared);
    if !(cleared || reset_config) {
        println!("No auth state found for {name}.");
        return Ok(());
    }
    if reset_config {
        reset_config_provider(root)?;
    }
    println!("Logged out of {name}.");
    if !reset_config {
        println!("Model provider configuration was unchanged.");
    } else if hermes_config::credentials::get("OPENROUTER_API_KEY").is_some_and(|k| !k.is_empty()) {
        println!("Hermes will use OpenRouter for inference.");
    } else {
        println!("Run `hermes model` or configure an API key to use Hermes.");
    }
    Ok(())
}

/// `login_command`: removed upstream; points at `auth`, `model` and `setup`.
pub fn login() {
    println!(
        "The 'hermes login' command has been removed.\nUse 'hermes auth' to manage credentials,\n'hermes model' to select a provider, or 'hermes setup' for full setup."
    );
}

pub async fn run(root: &Path, action: AuthAction) -> Result<()> {
    let mut out = io::stdout().lock();
    let now = pool::now();
    match action {
        AuthAction::Add {
            provider,
            auth_type,
            label,
            api_key,
            priority,
            portal_url,
            inference_url,
        } => {
            let key = pool_key(root, &provider, false)?;
            let custom = !OAUTH_DEFAULT_PROVIDERS.contains(&key.as_str());
            let auth_type = auth_type.unwrap_or(if custom {
                AuthType::ApiKey
            } else {
                AuthType::Oauth
            });
            let mut pool = load(root, &key)?;
            let added_id;
            match auth_type {
                AuthType::ApiKey => {
                    let token = match api_key.map(|key| key.trim().to_owned()) {
                        Some(token) if !token.is_empty() => token,
                        _ => read_key(&mut out)?
                            .ok_or_else(|| anyhow::anyhow!("No API key provided."))?,
                    };
                    let label = label
                        .map(|label| label.trim().to_owned())
                        .filter(|label| !label.is_empty())
                        .unwrap_or_else(|| format!("api-key-{}", pool.entries().len() + 1));
                    let added = pool.add(Credential::api_key(label.clone(), token, None))?;
                    added_id = added.id;
                    writeln!(
                        out,
                        "Added {key} credential #{}: \"{label}\"",
                        pool.entries().len()
                    )?;
                }
                AuthType::Oauth if key == "nous" => {
                    let portal = portal_url
                        .or_else(|| hermes_config::credentials::secret("HERMES_PORTAL_BASE_URL"))
                        .or_else(|| hermes_config::credentials::secret("NOUS_PORTAL_BASE_URL"))
                        .unwrap_or_else(|| oauth::DEFAULT_NOUS_PORTAL_URL.to_owned());
                    let inference = inference_url
                        .or_else(|| hermes_config::credentials::secret("NOUS_INFERENCE_BASE_URL"))
                        .unwrap_or_else(|| oauth::DEFAULT_NOUS_INFERENCE_URL.to_owned());
                    let credential = oauth::nous_device_login(
                        &portal,
                        &inference,
                        label,
                        pool.entries().len() + 1,
                        &mut out,
                    )
                    .await
                    .map_err(|error| anyhow::anyhow!("Login failed: {error}"))?;
                    let saved = pool.add(credential)?;
                    added_id = saved.id.clone();
                    writeln!(
                        out,
                        "Saved {key} OAuth device-code credentials: \"{}\"",
                        saved.label
                    )?;
                }
                AuthType::Oauth => bail!(
                    "OAuth login for {key} is not available in this port; add an API key with `hermes auth add {key} --type api-key`."
                ),
            }
            if let Some(requested) = priority {
                let id = added_id;
                let mut placed = load(root, &key)?;
                report_move(
                    root,
                    &mut out,
                    &mut placed,
                    &key,
                    &id,
                    requested,
                    ("Placed", "at"),
                )?;
            }
        }
        AuthAction::Priority {
            provider,
            target,
            priority,
        } => {
            let key = pool_key(root, &provider, true)?;
            let mut pool = load(root, &key)?;
            let index = pool
                .resolve_target(&target)
                .map_err(|error| anyhow::anyhow!("{error} Provider: {key}."))?;
            let id = pool.entries()[index].id.clone();
            report_move(
                root,
                &mut out,
                &mut pool,
                &key,
                &id,
                priority,
                ("Set", "to"),
            )?;
        }
        AuthAction::Logout { provider } => {
            let key = pool_key(root, &provider, true)?;
            out.flush()?;
            logout(root, Some(&key), true)?;
        }
        AuthAction::List { provider } => {
            let keys = match provider.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
                Some(provider) => vec![pool_key(root, provider, true)?],
                None => Pool::stored_keys(root)?,
            };
            for key in keys {
                let pool = load(root, &key)?;
                if pool.is_empty() {
                    continue;
                }
                let current = pool.peek(now).map(|entry| entry.id.clone());
                writeln!(out, "{key} ({} credentials):", pool.entries().len())?;
                for (index, entry) in pool.entries().iter().enumerate() {
                    let marker = if current.as_deref() == Some(entry.id.as_str()) {
                        "← "
                    } else {
                        "  "
                    };
                    let row = format!(
                        "  #{}  {:<20} {:<7} id={} priority={} {}{} {marker}",
                        index + 1,
                        entry.label,
                        entry.auth_type,
                        entry.id,
                        entry.priority,
                        display_source(&entry.source),
                        status_text(entry, now),
                    );
                    writeln!(out, "{}", row.trim_end())?;
                }
                writeln!(out)?;
            }
        }
        AuthAction::Remove { provider, target } => {
            let key = pool_key(root, &provider, true)?;
            let mut pool = load(root, &key)?;
            let index = pool
                .resolve_target(&target)
                .map_err(|error| anyhow::anyhow!("{error} Provider: {key}."))?;
            let Some(removed) = pool.remove_index(index)? else {
                bail!("No credential matching \"{target}\" for provider {key}.");
            };
            writeln!(
                out,
                "Removed {key} credential #{} ({})",
                index + 1,
                removed.label
            )?;
            remove_env_source(root, &mut out, &key, &removed)?;
        }
        AuthAction::Reset { provider, target } => {
            let key = pool_key(root, &provider, true)?;
            let mut pool = load(root, &key)?;
            match target.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                None => {
                    let count = pool.reset_statuses(None)?;
                    writeln!(out, "Reset status on {count} {key} credentials")?;
                }
                Some(target) => {
                    let index = pool
                        .resolve_target(target)
                        .map_err(|error| anyhow::anyhow!("{error} Provider: {key}."))?;
                    pool.reset_statuses(Some(index))?;
                    let label = pool
                        .entries()
                        .get(index)
                        .map(|entry| entry.label.clone())
                        .unwrap_or_default();
                    writeln!(
                        out,
                        "Reset status on {key} credential #{} ({label})",
                        index + 1
                    )?;
                }
            }
        }
        AuthAction::Refresh { provider, target } => {
            let key = pool_key(root, &provider, true)?;
            let mut pool = load(root, &key)?;
            let entries = pool.entries();
            if entries.is_empty() {
                bail!("No {key} credentials in the pool.");
            }
            let index = match target.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                None if entries.len() == 1 => 0,
                None => bail!(
                    "{key} has {} credentials; pass an index, entry id, or exact label (see `hermes auth list {key}`).",
                    entries.len()
                ),
                Some(target) => pool
                    .resolve_target(target)
                    .map_err(|error| anyhow::anyhow!("{error} Provider: {key}."))?,
            };
            let matched = entries[index].clone();
            if matched.auth_type != AUTH_TYPE_OAUTH || oauth::refresh_portal(&matched).is_none() {
                bail!(
                    "{key} credential #{} ({}) is not a refreshable OAuth credential.",
                    index + 1,
                    matched.label
                );
            }
            match oauth::refresh_credential(&matched).await {
                Ok(refreshed) => {
                    pool.update(&refreshed)?;
                    writeln!(
                        out,
                        "Refreshed {key} credential #{} ({}); status: ok",
                        index + 1,
                        refreshed.label
                    )?;
                }
                Err(error) => {
                    if error.terminal {
                        let mut dead = matched.clone();
                        dead.last_status = Some(STATUS_DEAD.to_owned());
                        dead.last_status_at = Some(now);
                        dead.last_error_reason = error.code.clone();
                        dead.last_error_message = Some(error.message.clone());
                        pool.update(&dead)?;
                    }
                    bail!(
                        "Could not renew the {key} sign-in for credential #{} ({}); the saved session is no longer valid. Sign in again with `hermes auth add {key} --type oauth`.\n  Details: {error}",
                        index + 1,
                        matched.label
                    );
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::format_wait;

    #[test]
    fn formats_the_two_largest_units() {
        assert_eq!(format_wait(0.0), "0s");
        assert_eq!(format_wait(59.2), "1m 0s");
        assert_eq!(format_wait(3600.0 * 3.0 + 120.0), "3h 2m");
        assert_eq!(format_wait(86400.0 * 364.0 + 3600.0 * 23.0), "364d 23h");
        assert_eq!(format_wait(42.0), "42s");
    }
}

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

pub async fn run(root: &Path, action: AuthAction) -> Result<()> {
    let mut out = io::stdout().lock();
    let now = pool::now();
    match action {
        AuthAction::Add {
            provider,
            auth_type,
            label,
            api_key,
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
                    pool.add(Credential::api_key(label.clone(), token, None))?;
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

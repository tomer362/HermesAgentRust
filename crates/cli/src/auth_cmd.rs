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
use hermes_providers::oauth::store::ActiveMode;
use hermes_providers::oauth::{
    self, anthropic, codex, minimax, nous, openrouter, qwen, store, xai,
};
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
        /// Do not auto-open a browser for OAuth login.
        #[arg(long)]
        no_browser: bool,
        /// Prefer the browser PKCE login for OpenAI Codex (falls back to device code).
        #[arg(long)]
        browser: bool,
        /// Import an existing unexpired Codex CLI login (`$CODEX_HOME/auth.json` / `~/.codex/auth.json`).
        #[arg(long)]
        from_cli: bool,
        /// MiniMax OAuth region (`global` or `cn`).
        #[arg(long)]
        region: Option<String>,
        /// OAuth client id override (Nous login).
        #[arg(long)]
        client_id: Option<String>,
        /// OAuth scope override (Nous login).
        #[arg(long)]
        scope: Option<String>,
        /// OAuth/network timeout in seconds.
        #[arg(long)]
        timeout: Option<f64>,
        /// Nous portal base URL.
        #[arg(long)]
        portal_url: Option<String>,
        /// Nous inference base URL.
        #[arg(long)]
        inference_url: Option<String>,
        /// Path to CA bundle PEM file for OAuth TLS verification.
        #[arg(long)]
        ca_bundle: Option<String>,
        /// Disable TLS verification for OAuth login (testing only).
        #[arg(long)]
        insecure: bool,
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
    /// Show auth status for a provider.
    Status { provider: String },
    /// Log out a provider and clear stored auth state.
    Logout {
        provider: String,
        /// Target account subject ID (for multi-account providers).
        #[arg(long)]
        sub: Option<String>,
    },
    /// Revoke provider account access and clear local credentials.
    Disconnect {
        provider: String,
        /// Target account subject ID (for multi-account providers).
        #[arg(long)]
        sub: Option<String>,
    },
    /// Sign in with a Nous account, keeping your connectors.
    Upgrade {
        /// Do not auto-open a browser for sign-in.
        #[arg(long)]
        no_browser: bool,
        /// Network timeout in seconds.
        #[arg(long)]
        timeout: Option<f64>,
    },
    /// Refresh a pooled OAuth credential's tokens and clear its cooldown.
    Refresh {
        provider: String,
        target: Option<String>,
    },
}

/// `auth.codex_login_flow`: `browser` only when configured, else the device-code default.
fn codex_login_flow(root: &Path) -> String {
    let flow = hermes_config::profile_config::read_config(root)
        .ok()
        .and_then(|text| hermes_config::document::parse_document(&text).ok())
        .and_then(|config| {
            hermes_config::document::get_path(&config, "auth.codex_login_flow")
                .ok()
                .flatten()
                .and_then(|value| value.as_str().map(|text| text.trim().to_lowercase()))
        })
        .unwrap_or_else(|| "device_code".to_owned());
    if flow == "browser" {
        flow
    } else {
        "device_code".to_owned()
    }
}

/// `_OAUTH_DEFAULT_PROVIDERS`: providers whose `auth add` defaults to OAuth.
const OAUTH_DEFAULT_PROVIDERS: [&str; 6] = [
    "anthropic",
    "nous",
    "openai-codex",
    "xai-oauth",
    "qwen-oauth",
    "minimax-oauth",
];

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
    let config = ModelConfig::parse_for_profile(root, &text)?;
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
    let lowered = raw.to_ascii_lowercase();
    let oauth = if lowered == "codex" || lowered == "openai_codex" {
        Some("openai-codex")
    } else {
        hermes_providers::registry::OAUTH_REGISTRY
            .iter()
            .find(|(id, _)| *id == lowered)
            .map(|(id, _)| *id)
    };
    if let Some(id) = oauth {
        return Ok(id.to_owned());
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

/// `_remove_env_source`: removing an `env:<VAR>` credential clears the variable from `.env`
/// and suppresses the source so it is not re-seeded.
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
    pool::suppress_credential_source(root, provider, &removed.source)?;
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
            "  The pool entry is now suppressed \u{2014} Hermes will ignore {variable} until you run `hermes auth add {provider}`."
        )?;
    } else {
        writeln!(
            out,
            "Suppressed env:{variable} \u{2014} it will not be re-seeded even if the variable is re-exported later."
        )?;
    }
    Ok(())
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

/// `_ask`: stripped stdin line, `None` on EOF.
fn ask_line(prompt: &str, out: &mut dyn Write) -> Option<String> {
    let _ = write!(out, "{prompt}");
    let _ = out.flush();
    let mut line = String::new();
    match io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_owned()),
    }
}

/// `_prompt_yes_no` with a default: EOF counts as the default.
fn prompt_yes_no(prompt: &str, default_yes: bool, out: &mut dyn Write) -> bool {
    match ask_line(prompt, out) {
        None => default_yes,
        Some(answer) => {
            let answer = answer.to_ascii_lowercase();
            if default_yes {
                matches!(answer.as_str(), "" | "y" | "yes")
            } else {
                matches!(answer.as_str(), "y" | "yes")
            }
        }
    }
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
pub fn logout(
    root: &Path,
    state_root: &Path,
    provider: Option<&str>,
    validated: bool,
) -> Result<()> {
    let provider = provider
        .map(str::trim)
        .filter(|provider| !provider.is_empty());
    if let Some(provider) = provider
        && !validated
        && !hermes_providers::registry::is_known_auth_provider(provider)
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
    if target == "nous" && is_guest_state(&provider_state(root, "nous")) {
        // Free tier is not a login; nothing is cleared.
        println!("{FREE_TIER_NOT_SIGNED_IN}");
        return Ok(());
    }
    let reset_config = hermes_providers::registry::registry_display_name(&target).is_some()
        && config_provider(root).as_deref() == Some(&target);
    let name = hermes_providers::registry::registry_display_name(&target)
        .unwrap_or(&target)
        .to_owned();
    let cleared =
        pool::clear_provider_auth(root, Some(&target))?.is_some_and(|(_, cleared)| cleared);
    if !(cleared || reset_config) {
        println!("No auth state found for {name}.");
        return Ok(());
    }
    if target == "nous" {
        // A profile logout must not be re-adopted from the cross-profile store on the next boot.
        nous::clear_shared_state(state_root);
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

const FREE_TIER_NOT_SIGNED_IN: &str = "You're not signed in. Free inference and connectors are always on. Run `hermes auth` to sign in with a Nous account.";
const FREE_TIER_LABEL: &str = "Nous \u{b7} free tier";
const GUEST_MODEL: &str = "nous/welcome";
const UPGRADE_HINT: &str =
    "Run `hermes auth upgrade` to sign in with a Nous account, or /login inside a chat.";

/// The `--timeout` / `--no-browser` knobs: `timeout_seconds or 15`, and no browser on a remote
/// session (`upgrade_guest`, anon_sign_in_cli.py:81).
fn login_options(
    timeout: Option<f64>,
    no_browser: bool,
    client_id: Option<String>,
    scope: Option<String>,
    ca_bundle: Option<String>,
    insecure: bool,
) -> oauth::LoginOptions {
    oauth::LoginOptions {
        timeout_seconds: timeout.filter(|t| *t > 0.0).unwrap_or(15.0),
        open_browser: !no_browser && !oauth::is_remote_session() && io::stdout().is_terminal(),
        client_id,
        scope,
        ca_bundle: ca_bundle
            .map(|path| path.trim().to_owned())
            .filter(|path| !path.is_empty()),
        insecure,
    }
}

/// `get_provider_auth_state`: `providers.<provider>` of the profile's `auth.json`.
fn provider_state(root: &Path, provider: &str) -> serde_json::Value {
    std::fs::read_to_string(pool::auth_path(root))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|document| document["providers"].get(provider).cloned())
        .unwrap_or(serde_json::Value::Null)
}

/// `is_guest_state`: the free tier's anonymous credential.
fn is_guest_state(state: &serde_json::Value) -> bool {
    state["auth_method"].as_str() == Some("anonymous")
}

/// `hermes auth status <provider>`: `auth_status_command` over the port's `get_auth_status`
/// (Nous from the auth store or pool; every direct-key provider from its env variables or pool).
async fn status(root: &Path, out: &mut dyn Write, provider: &str) -> Result<()> {
    let pool = Pool::load(root, provider, Strategy::for_profile(root, provider))?;
    let state = provider_state(root, provider);
    let oauth_entry = pool
        .entries()
        .iter()
        .find(|entry| entry.auth_type == AUTH_TYPE_OAUTH);
    let oauth_state_token = |keys: &[&str], nested: bool| -> bool {
        if nested {
            keys.iter().any(|key| {
                state["tokens"][*key]
                    .as_str()
                    .is_some_and(|token| !token.trim().is_empty())
            })
        } else {
            keys.iter().any(|key| {
                state[*key]
                    .as_str()
                    .is_some_and(|token| !token.trim().is_empty())
            })
        }
    };
    let qwen_status = if provider == "qwen-oauth" && oauth_entry.is_none() {
        let (logged_in, credentials, error) = qwen::auth_status().await;
        Some((logged_in, credentials, error))
    } else {
        None
    };
    let (logged_in, free_tier) = if provider == "nous" {
        let free = is_guest_state(&state);
        let account =
            !free && (oauth_state_token(&["access_token"], false) || oauth_entry.is_some());
        (account, free)
    } else if let Some((logged_in, _, _)) = &qwen_status {
        (*logged_in, false)
    } else if let Some(profile) = hermes_providers::registry::route_profile(provider) {
        let mut variables = vec![profile.key_env];
        variables.extend(hermes_providers::registry::credential_envs(profile));
        let from_env = variables
            .iter()
            .any(|variable| hermes_config::credentials::secret(variable).is_some());
        let no_auth = !hermes_providers::registry::requires_credential(profile);
        let from_state = oauth_state_token(&["access_token", "agent_key"], false)
            || oauth_state_token(&["access_token"], true);
        let ambient_claude = provider == "anthropic"
            && anthropic::read_claude_code_credentials()
                .is_some_and(|credentials| credentials.is_valid());
        (
            from_env || !pool.is_empty() || no_auth || from_state || ambient_claude,
            false,
        )
    } else {
        let from_state = oauth_state_token(&["access_token", "agent_key"], false)
            || oauth_state_token(&["access_token"], true);
        (!pool.is_empty() || from_state, false)
    };
    if free_tier {
        writeln!(out, "{provider}: {FREE_TIER_LABEL} \u{b7} {GUEST_MODEL}")?;
        writeln!(out, "  {UPGRADE_HINT}")?;
        return Ok(());
    }
    if !logged_in {
        // The status dict's `error`: why every pooled credential is unusable, when one says.
        let reason = qwen_status
            .as_ref()
            .and_then(|(_, _, error)| error.clone())
            .or_else(|| {
                pool.entries()
                    .iter()
                    .filter(|entry| entry.last_status.as_deref() == Some(STATUS_DEAD))
                    .find_map(|entry| {
                        entry
                            .last_error_message
                            .as_deref()
                            .or(entry.last_error_reason.as_deref())
                    })
                    .map(str::to_owned)
            })
            .map(|reason| reason.trim().to_owned())
            .filter(|reason| !reason.is_empty());
        match reason {
            Some(reason)
                if !pool.is_empty()
                    && pool
                        .entries()
                        .iter()
                        .all(|e| e.last_status.as_deref() == Some(STATUS_DEAD)) =>
            {
                writeln!(out, "{provider}: logged out ({reason})")?;
            }
            Some(reason) if provider == "qwen-oauth" => {
                writeln!(out, "{provider}: logged out ({reason})")?;
            }
            _ => writeln!(out, "{provider}: logged out")?,
        }
        return Ok(());
    }
    writeln!(out, "{provider}: logged in")?;
    // `auth_type`, `client_id`, `redirect_uri`, `scope`, `expires_at`, `api_base_url`.
    if let Some(entry) = oauth_entry {
        let pkce = anthropic::is_pkce_credential(entry);
        let extra = |key: &str| {
            entry
                .extra
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        let fields = [
            ("auth_type", Some(entry.auth_type.clone())),
            (
                "client_id",
                extra("client_id").or_else(|| pkce.then(|| anthropic::CLIENT_ID.to_owned())),
            ),
            (
                "redirect_uri",
                pkce.then(|| anthropic::REDIRECT_URI.to_owned()),
            ),
            (
                "scope",
                extra("scope").or_else(|| pkce.then(|| anthropic::SCOPES.to_owned())),
            ),
            ("expires_at", entry.expires_at.clone()),
            (
                "api_base_url",
                entry
                    .inference_base_url
                    .clone()
                    .or_else(|| entry.base_url.clone()),
            ),
        ];
        for (key, value) in fields {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                writeln!(out, "  {key}: {value}")?;
            }
        }
    } else if state.is_object() {
        let text = |key: &str| {
            state
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        };
        let tokens = &state["tokens"];
        let token_text = |key: &str| {
            tokens
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        };
        let fields = [
            ("auth_type", Some("oauth".to_owned())),
            (
                "client_id",
                text("client_id")
                    .or_else(|| (provider == "xai-oauth").then(|| xai::CLIENT_ID.to_owned()))
                    .or_else(|| {
                        (provider == "minimax-oauth").then(|| minimax::CLIENT_ID.to_owned())
                    }),
            ),
            (
                "scope",
                text("scope")
                    .or_else(|| (provider == "xai-oauth").then(|| xai::SCOPE.to_owned()))
                    .or_else(|| (provider == "minimax-oauth").then(|| minimax::SCOPE.to_owned())),
            ),
            ("expires_at", text("expires_at")),
            (
                "api_base_url",
                text("inference_base_url")
                    .or_else(|| text("base_url"))
                    .or_else(|| token_text("base_url")),
            ),
        ];
        for (key, value) in fields {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                writeln!(out, "  {key}: {value}")?;
            }
        }
    } else if let Some((_, Some(credentials), _)) = qwen_status {
        writeln!(out, "  auth_type: oauth")?;
        writeln!(out, "  client_id: {}", qwen::CLIENT_ID)?;
        if let Some(expires_at) = credentials
            .expires_at_ms
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|at| at.to_rfc3339())
        {
            writeln!(out, "  expires_at: {expires_at}")?;
        }
        writeln!(out, "  api_base_url: {}", credentials.base_url)?;
    }
    if provider == "nous"
        && state.is_object()
        && nous::grant_expiring(&state)
        && let Some(expires_at) = nous::grant_expires_at(&state)
    {
        let approved = state
            .get("grant_obtained_at")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let origin = match approved {
            Some(approved) => format!("device-code grant, approved {approved}"),
            None => "reported by Nous Portal".to_owned(),
        };
        writeln!(
            out,
            "  grant expires: {expires_at} ({origin}) \u{2014} re-login soon with `hermes auth add {provider} --type oauth`"
        )?;
    }
    Ok(())
}

/// `hermes auth upgrade`: `upgrade_guest` / `run_sign_in` as a plain Nous device-code login.
/// Returns the exit code. The free tier's connector handoff and guest minting are not ported.
async fn upgrade(
    root: &Path,
    out: &mut dyn Write,
    timeout: Option<f64>,
    no_browser: bool,
) -> Result<i32> {
    let state = provider_state(root, "nous");
    let pool = load(root, "nous")?;
    let signed_in = !is_guest_state(&state)
        && (state["access_token"]
            .as_str()
            .is_some_and(|t| !t.is_empty())
            || pool
                .entries()
                .iter()
                .any(|entry| entry.auth_type == AUTH_TYPE_OAUTH));
    if signed_in {
        writeln!(out, "Already signed in.")?;
        return Ok(0);
    }
    writeln!(
        out,
        "Sign in with a Nous account to unlock more models and tools."
    )?;
    let portal = hermes_config::credentials::secret("HERMES_PORTAL_BASE_URL")
        .or_else(|| hermes_config::credentials::secret("NOUS_PORTAL_BASE_URL"))
        .unwrap_or_else(|| oauth::DEFAULT_NOUS_PORTAL_URL.to_owned());
    let inference = hermes_config::credentials::secret("NOUS_INFERENCE_BASE_URL")
        .unwrap_or_else(|| oauth::DEFAULT_NOUS_INFERENCE_URL.to_owned());
    let mut pool = pool;
    let options = login_options(timeout, no_browser, None, None, None, false);
    match oauth::nous_device_login_with(
        &portal,
        &inference,
        None,
        pool.entries().len() + 1,
        out,
        options,
    )
    .await
    {
        Ok(credential) => {
            nous::save_login_state(root, &credential, ActiveMode::Set)?;
            pool.add(credential)?;
            writeln!(out, "Signed in.")?;
            Ok(0)
        }
        Err(error) if error.message.starts_with("Timed out") => {
            writeln!(
                out,
                "That sign-in link has expired. Start again whenever you're ready."
            )?;
            Ok(1)
        }
        Err(error) => {
            writeln!(out, "Sign-in failed: {error}")?;
            Ok(1)
        }
    }
}

pub async fn run(root: &Path, state_root: &Path, action: AuthAction) -> Result<()> {
    let mut out = io::stdout().lock();
    let now = pool::now();
    match action {
        AuthAction::Add {
            provider,
            auth_type,
            label,
            api_key,
            priority,
            no_browser,
            browser,
            from_cli,
            region,
            client_id,
            scope,
            timeout,
            portal_url,
            inference_url,
            ca_bundle,
            insecure,
        } => {
            let key = pool_key(root, &provider, false)?;
            let custom = !OAUTH_DEFAULT_PROVIDERS.contains(&key.as_str());
            let auth_type = auth_type.unwrap_or(if custom {
                AuthType::ApiKey
            } else {
                AuthType::Oauth
            });
            let mut pool = load(root, &key)?;
            let was_empty = pool.is_empty();
            if !key.starts_with(pool::CUSTOM_POOL_PREFIX) {
                // `_unsuppress_provider_sources`: re-adding a credential re-enables every source.
                for source in pool::suppressed_sources(root, &key)? {
                    pool::unsuppress_credential_source(root, &key, &source)?;
                }
            }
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
                    let mut imported = None;
                    if let Some(shared_state) = nous::read_shared_state(root)
                        && !nous::is_guest_state(&shared_state)
                        && !nous::grant_expiring(&shared_state)
                    {
                        let path = nous::shared_store_path(root);
                        writeln!(out)?;
                        writeln!(
                            out,
                            "Found existing Nous OAuth credentials at {}",
                            path.display()
                        )?;
                        if prompt_yes_no("Import these credentials? [Y/n]: ", true, &mut out) {
                            writeln!(out, "Rehydrating Nous session from shared credentials...")?;
                            out.flush()?;
                            match nous::import_shared_credential(root, timeout.unwrap_or(15.0))
                                .await
                            {
                                Ok(mut credential) => {
                                    if let Some(custom_label) = label
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|label| !label.is_empty())
                                    {
                                        credential.label = custom_label.to_owned();
                                    } else if credential.label.trim().is_empty()
                                        || credential.label == "nous"
                                    {
                                        credential.label = pool::label_from_token(
                                            &credential.access_token,
                                            &format!("nous-oauth-{}", pool.entries().len() + 1),
                                        );
                                    }
                                    nous::save_login_state(root, &credential, ActiveMode::Set)?;
                                    imported = Some(pool.add(credential)?);
                                }
                                Err(_) => {
                                    writeln!(
                                        out,
                                        "Could not refresh shared credentials \u{2014} falling back to device-code login."
                                    )?;
                                }
                            }
                        }
                    }
                    if let Some(saved) = imported {
                        added_id = saved.id.clone();
                        writeln!(out, "Imported {key} OAuth credentials: \"{}\"", saved.label)?;
                    } else {
                        let portal = portal_url
                            .or_else(|| {
                                hermes_config::credentials::secret("HERMES_PORTAL_BASE_URL")
                            })
                            .or_else(|| hermes_config::credentials::secret("NOUS_PORTAL_BASE_URL"))
                            .unwrap_or_else(|| oauth::DEFAULT_NOUS_PORTAL_URL.to_owned());
                        let inference = inference_url
                            .or_else(|| {
                                hermes_config::credentials::secret("NOUS_INFERENCE_BASE_URL")
                            })
                            .unwrap_or_else(|| oauth::DEFAULT_NOUS_INFERENCE_URL.to_owned());
                        let credential = oauth::nous_device_login_with(
                            &portal,
                            &inference,
                            label,
                            pool.entries().len() + 1,
                            &mut out,
                            login_options(
                                timeout, no_browser, client_id, scope, ca_bundle, insecure,
                            ),
                        )
                        .await
                        .map_err(|error| anyhow::anyhow!("Login failed: {error}"))?;
                        nous::save_login_state(root, &credential, ActiveMode::Set)?;
                        let saved = pool.add(credential)?;
                        added_id = saved.id.clone();
                        writeln!(
                            out,
                            "Saved {key} OAuth device-code credentials: \"{}\"",
                            saved.label
                        )?;
                    }
                }
                AuthType::Oauth if key == "anthropic" => {
                    let urls = anthropic::default_token_urls();
                    let browser = !no_browser && io::stdout().is_terminal();
                    let stdin = io::stdin();
                    let state = anthropic::login(&mut stdin.lock(), &mut out, &urls, browser)
                        .await
                        .map_err(|error| anyhow::anyhow!("Login failed: {error}"))?
                        .ok_or_else(|| {
                            anyhow::anyhow!("Anthropic OAuth login did not return credentials.")
                        })?;
                    let label = label
                        .map(|label| label.trim().to_owned())
                        .filter(|label| !label.is_empty())
                        .unwrap_or_else(|| {
                            pool::label_from_token(
                                &state.access_token,
                                &format!("anthropic-oauth-{}", pool.entries().len() + 1),
                            )
                        });
                    let saved = pool.add(anthropic::pool_credential(&state, label))?;
                    added_id = saved.id.clone();
                    writeln!(
                        out,
                        "Added anthropic OAuth credential #{}: \"{}\"",
                        pool.entries().len(),
                        saved.label
                    )?;
                }
                AuthType::Oauth if key == "openai-codex" => {
                    let mut imported_from_cli = false;
                    let login = if from_cli {
                        let (path, login) = codex::cli_import_login().ok_or_else(|| {
                            let path = codex::cli_auth_path()
                                .map(|path| path.display().to_string())
                                .unwrap_or_else(|| "~/.codex/auth.json".to_owned());
                            anyhow::anyhow!("No unexpired Codex CLI credentials found at {path}.")
                        })?;
                        writeln!(
                            out,
                            "Imported Codex CLI credentials from {}",
                            path.display()
                        )?;
                        imported_from_cli = true;
                        login
                    } else {
                        let configured = codex_login_flow(root);
                        let want_browser = browser || configured == "browser";
                        let mut browser_login = None;
                        if want_browser {
                            match codex::browser_login(
                                &mut out,
                                !no_browser && io::stdout().is_terminal(),
                                timeout,
                            )
                            .await
                            {
                                Ok(value) => browser_login = Some(value),
                                Err(error)
                                    if error.code.as_deref() == Some(codex::PORT_BUSY_CODE) =>
                                {
                                    writeln!(out, "{error}")?;
                                    writeln!(out)?;
                                }
                                Err(error) => {
                                    return Err(anyhow::anyhow!("Login failed: {error}"));
                                }
                            }
                        }
                        match browser_login {
                            Some(login) => login,
                            None => codex::device_code_login(&mut out)
                                .await
                                .map_err(|error| anyhow::anyhow!("Login failed: {error}"))?,
                        }
                    };
                    let label = label
                        .map(|label| label.trim().to_owned())
                        .filter(|label| !label.is_empty())
                        .unwrap_or_else(|| {
                            pool::label_from_token(
                                &login.access_token,
                                &format!("openai-codex-oauth-{}", pool.entries().len() + 1),
                            )
                        });
                    if imported_from_cli {
                        codex::save_provider_state(
                            root,
                            &login,
                            Some(&label),
                            if was_empty {
                                ActiveMode::IfUnset
                            } else {
                                ActiveMode::Keep
                            },
                        )?;
                    } else if was_empty {
                        store::mark_provider_active_if_unset(root, "openai-codex")?;
                    }
                    let saved = pool.add(codex::pool_credential(&login, label))?;
                    added_id = saved.id.clone();
                    writeln!(
                        out,
                        "Added {key} OAuth credential #{}: \"{}\"",
                        pool.entries().len(),
                        saved.label
                    )?;
                }
                AuthType::Oauth if key == "xai-oauth" => {
                    let login = xai::device_code_login(timeout.unwrap_or(20.0), &mut out)
                        .await
                        .map_err(|error| anyhow::anyhow!("Login failed: {error}"))?;
                    let label = label
                        .map(|label| label.trim().to_owned())
                        .filter(|label| !label.is_empty())
                        .unwrap_or_else(|| {
                            pool::label_from_token(
                                &login.access_token,
                                &format!("xai-oauth-oauth-{}", pool.entries().len() + 1),
                            )
                        });
                    xai::save_provider_state(
                        root,
                        &login,
                        if was_empty {
                            ActiveMode::IfUnset
                        } else {
                            ActiveMode::Keep
                        },
                    )?;
                    let saved = pool.add(xai::pool_credential(&login, label))?;
                    added_id = saved.id.clone();
                    writeln!(
                        out,
                        "Added {key} OAuth credential #{}: \"{}\"",
                        pool.entries().len(),
                        saved.label
                    )?;
                }
                AuthType::Oauth if key == "minimax-oauth" => {
                    let login =
                        minimax::login(region.as_deref(), timeout.unwrap_or(15.0), &mut out)
                            .await
                            .map_err(|error| anyhow::anyhow!("Login failed: {error}"))?;
                    let label = label
                        .map(|label| label.trim().to_owned())
                        .filter(|label| !label.is_empty())
                        .unwrap_or_else(|| {
                            pool::label_from_token(
                                &login.access_token,
                                &format!("minimax-oauth-oauth-{}", pool.entries().len() + 1),
                            )
                        });
                    minimax::save_provider_state(root, &login, ActiveMode::Set)?;
                    let saved = pool.add(minimax::pool_credential(&login, label))?;
                    added_id = saved.id.clone();
                    writeln!(
                        out,
                        "Added {key} OAuth credential #{}: \"{}\"",
                        pool.entries().len(),
                        saved.label
                    )?;
                }
                AuthType::Oauth if key == "openrouter" => {
                    let browser = !no_browser && io::stdout().is_terminal();
                    let api_key = openrouter::login(browser, timeout.unwrap_or(300.0), &mut out)
                        .await
                        .map_err(|error| anyhow::anyhow!("Login failed: {error}"))?;
                    let label = label
                        .map(|label| label.trim().to_owned())
                        .filter(|label| !label.is_empty())
                        .unwrap_or_else(|| {
                            pool::label_from_token(
                                &api_key,
                                &format!("openrouter-oauth-{}", pool.entries().len() + 1),
                            )
                        });
                    let saved = pool.add(openrouter::pool_credential(&api_key, label))?;
                    added_id = saved.id.clone();
                    writeln!(
                        out,
                        "Added {key} OAuth credential #{}: \"{}\"",
                        pool.entries().len(),
                        saved.label
                    )?;
                }
                AuthType::Oauth if key == "qwen-oauth" => {
                    let credentials = qwen::resolve_credentials(false, false)
                        .await
                        .map_err(|error| anyhow::anyhow!("Login failed: {error}"))?;
                    let label = label
                        .map(|label| label.trim().to_owned())
                        .filter(|label| !label.is_empty())
                        .unwrap_or_else(|| {
                            pool::label_from_token(
                                &credentials.access_token,
                                &format!("qwen-oauth-oauth-{}", pool.entries().len() + 1),
                            )
                        });
                    let state = serde_json::json!({"base_url": credentials.base_url});
                    store::save_provider_state(root, "qwen-oauth", &state, ActiveMode::Set)?;
                    let saved = pool.add(qwen::pool_credential(&credentials, label))?;
                    added_id = saved.id.clone();
                    writeln!(
                        out,
                        "Added {key} OAuth credential #{}: \"{}\"",
                        pool.entries().len(),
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
        AuthAction::Logout { provider, sub } => {
            let key = pool_key(root, &provider, true)?;
            if let Some(sub) = sub.as_deref().map(str::trim).filter(|sub| !sub.is_empty()) {
                // The built-in logout clears the provider's whole credential set.
                bail!(
                    "Provider '{key}' does not support targeted logout with --sub {sub:?}; nothing was changed. Use `hermes auth remove {key} <target>` to remove one credential, or run `hermes auth logout {key}` without --sub to log out entirely."
                );
            }
            out.flush()?;
            logout(root, state_root, Some(&key), true)?;
        }
        AuthAction::Disconnect { provider, .. } => {
            let raw = provider.trim().to_owned();
            let name = pool_key(root, &raw, true).unwrap_or_else(|_| raw.clone());
            bail!(
                "Provider '{name}' does not support remote account disconnection via `hermes auth disconnect`. Use `hermes auth logout {name}` instead."
            );
        }
        AuthAction::Status { provider } => {
            let key = pool_key(root, &provider, true)?;
            status(root, &mut out, &key).await?;
        }
        AuthAction::Upgrade {
            timeout,
            no_browser,
        } => {
            let code = upgrade(root, &mut out, timeout, no_browser).await?;
            if code != 0 {
                out.flush()?;
                std::process::exit(code);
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
            if matched.auth_type != AUTH_TYPE_OAUTH || !oauth::can_refresh(&matched) {
                bail!(
                    "{key} credential #{} ({}) is not a refreshable OAuth credential.",
                    index + 1,
                    matched.label
                );
            }
            match oauth::refresh_credential_for_root(Some(root), &matched).await {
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

//! Interactive provider/model setup flows for `hermes model`, `hermes fallback add` and
//! `hermes setup model` (upstream `hermes_cli/main.py:select_provider_and_model` and
//! `hermes_cli/model_setup_flows*.py`).
//!
//! The flow owns provider selection (numbered rows plus provider aliases and actions), provider
//! authentication (API-key prompts for key-backed providers and bounded Nous Portal device-code
//! login), saved custom endpoints, model selection, config model aliases and the post-pick
//! reasoning-effort prompt. It returns a [`Selection`] and never writes the primary `model:`
//! section itself, so `fallback add` can reuse the same picker without mutating the primary route.

mod aux_config;

use std::collections::HashSet;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_config::model::ModelConfig;
use hermes_config::providers::CustomProvider;
use hermes_config::secret_refs;
use hermes_providers::endpoint_probe::{self, EndpointProbeRunner, HttpEndpointProbeRunner};
use hermes_providers::oauth::store::ActiveMode;
use hermes_providers::oauth::{self, anthropic, nous};
use hermes_providers::picker::{self, PickerChoice, ProviderOptionRow};
use hermes_providers::pool::{Pool, Strategy};
use hermes_providers::registry;
use hermes_providers::{catalog, custom as custom_providers, provider_data};
use serde_json::{Map, Value, json};

use crate::config_cmd;
use crate::prompt::Console;

/// Nous Portal OAuth flags accepted by `hermes model` (`hermes_cli/subcommands/model.py`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NousLoginOptions {
    pub portal_url: Option<String>,
    pub inference_url: Option<String>,
    pub client_id: Option<String>,
    pub scope: Option<String>,
    pub no_browser: bool,
    pub timeout: Option<f64>,
    /// Accepted for CLI compatibility; the shared OAuth client owns its trust store.
    pub ca_bundle: Option<String>,
    /// Accepted for CLI compatibility; upstream marks this testing-only.
    pub insecure: bool,
}

/// Interactive knobs shared by `hermes model` and `hermes fallback add`.
#[derive(Clone, Debug, PartialEq)]
pub struct FlowSettings {
    pub refresh: bool,
    pub ask_reasoning: bool,
    pub nous: NousLoginOptions,
}

impl Default for FlowSettings {
    fn default() -> Self {
        Self {
            refresh: false,
            ask_reasoning: true,
            nous: NousLoginOptions::default(),
        }
    }
}

/// What the interactive flow produced. Credentials/custom endpoints are already persisted as
/// side effects by the flow; the caller decides whether to write the primary `model:` section.
#[derive(Clone, Debug, PartialEq)]
pub struct Selection {
    pub provider: String,
    pub model: String,
    pub base_url: Option<String>,
    pub api_mode: Option<String>,
    pub api_key: Option<String>,
    pub reasoning_effort: Option<String>,
}

impl Selection {
    pub fn route(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            base_url: None,
            api_mode: None,
            api_key: None,
            reasoning_effort: None,
        }
    }
}

enum MenuEntry {
    Provider(ProviderOptionRow),
    CustomEndpoint,
    RemoveCustom,
    Reasoning,
    AuxConfig,
    Cancel,
}

struct MenuRow {
    entry: MenuEntry,
    label: String,
    aliases: Vec<String>,
}

struct AliasTarget {
    model: String,
    provider: String,
    base_url: String,
    api_key: String,
    key_env: String,
}

struct ApiModeChoice {
    value: &'static str,
    label: &'static str,
    description: &'static str,
    answers: &'static [&'static str],
}

const CUSTOM_API_MODES: [ApiModeChoice; 4] = [
    ApiModeChoice {
        value: "",
        label: "Auto-detect",
        description: "Use Hermes URL heuristics; best for standard OpenAI-compatible endpoints.",
        answers: &["1", "auto", "detect", "auto-detect"],
    },
    ApiModeChoice {
        value: "chat_completions",
        label: "Chat Completions",
        description: "Use /chat/completions for standard OpenAI-compatible servers.",
        answers: &["2", "chat", "chat_completions", "completions"],
    },
    ApiModeChoice {
        value: "codex_responses",
        label: "Responses / Codex",
        description: "Use /responses for Codex-compatible tool-calling backends.",
        answers: &["3", "responses", "codex", "codex_responses"],
    },
    ApiModeChoice {
        value: "anthropic_messages",
        label: "Anthropic Messages",
        description: "Use /v1/messages for Anthropic-compatible endpoints.",
        answers: &["4", "anthropic", "anthropic_messages", "messages"],
    },
];

const REASONING_LEVELS: [&str; 7] = ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

/// Bounded timeout for the custom-endpoint `/models` verification probe.
const CUSTOM_ENDPOINT_PROBE_TIMEOUT_SECONDS: f64 = 5.0;

/// Run the interactive picker. All prompts go through `console`; returns `None` on cancel/EOF
/// or when the chosen provider has no usable flow (e.g. a logged-out OAuth provider).
#[allow(clippy::too_many_arguments)]
pub async fn select(
    root: &Path,
    source: &str,
    merged: &Value,
    config: &ModelConfig,
    current_model: &str,
    current_provider: &str,
    settings: &FlowSettings,
    console: &mut Console<'_>,
) -> Result<Option<Selection>> {
    let rows = crate::model_cmd::collect_rows(
        root,
        config,
        merged,
        current_provider,
        current_model,
        settings.refresh,
    )
    .await?;
    let rows = picker::finalize_rows(rows);
    let aux_rows = rows.clone();
    let menu = build_menu(rows, config, source);
    let default = menu
        .iter()
        .position(|row| matches!(&row.entry, MenuEntry::Provider(provider) if provider.is_current))
        .unwrap_or(0);
    let Some(index) = choose_provider(console, &menu, default) else {
        return Ok(None);
    };
    match &menu[index].entry {
        MenuEntry::Cancel => Ok(None),
        MenuEntry::AuxConfig => {
            aux_config::run(root, &aux_rows, console)?;
            Ok(None)
        }
        MenuEntry::Reasoning => {
            let provider = current_provider.to_owned();
            let effort = ask_reasoning_effort(console, merged, current_model, &provider);
            Ok(effort.map(|effort| Selection {
                provider,
                model: String::new(),
                base_url: None,
                api_mode: None,
                api_key: None,
                reasoning_effort: Some(effort),
            }))
        }
        MenuEntry::RemoveCustom => {
            remove_custom_provider(root, source, console)?;
            Ok(None)
        }
        MenuEntry::CustomEndpoint => {
            pick_custom_endpoint(
                root,
                source,
                merged,
                config,
                current_model,
                settings,
                console,
            )
            .await
        }
        MenuEntry::Provider(row) => {
            pick_provider_row(
                root,
                source,
                merged,
                config,
                row,
                current_model,
                current_provider,
                settings,
                console,
            )
            .await
        }
    }
}

fn build_menu(rows: Vec<ProviderOptionRow>, config: &ModelConfig, source: &str) -> Vec<MenuRow> {
    let mut menu = Vec::new();
    for row in rows {
        let auth = if row.authenticated || row.slug == "moa" {
            if row.authenticated {
                "  (authenticated)"
            } else {
                ""
            }
        } else {
            "  (not configured)"
        };
        let current = if row.is_current {
            "  \u{2190} current"
        } else {
            ""
        };
        let label = format!("{} ({}){auth}{current}", row.label, row.slug);
        let mut aliases = vec![row.slug.to_ascii_lowercase()];
        add_provider_aliases(&row.slug, &mut aliases);
        if row.is_user_defined {
            aliases.push(row.label.to_ascii_lowercase());
            aliases.push(row.slug.to_ascii_lowercase().replace(' ', "-"));
            aliases.push(format!(
                "custom:{}",
                row.slug.to_ascii_lowercase().replace(' ', "-")
            ));
        }
        menu.push(MenuRow {
            entry: MenuEntry::Provider(row),
            label,
            aliases,
        });
    }
    menu.push(MenuRow {
        entry: MenuEntry::CustomEndpoint,
        label: "Custom endpoint (enter URL manually)".to_owned(),
        aliases: vec![
            "custom".to_owned(),
            "custom-endpoint".to_owned(),
            "custom_url".to_owned(),
        ],
    });
    let has_legacy_custom = doc::parse_document(source)
        .ok()
        .and_then(|config| {
            config
                .get("custom_providers")
                .and_then(Value::as_array)
                .cloned()
        })
        .is_some_and(|entries| !entries.is_empty());
    if has_legacy_custom {
        menu.push(MenuRow {
            entry: MenuEntry::RemoveCustom,
            label: "Remove a saved custom provider".to_owned(),
            aliases: vec!["remove-custom".to_owned(), "remove_custom".to_owned()],
        });
    }
    menu.push(MenuRow {
        entry: MenuEntry::Reasoning,
        label: "Reasoning effort for the current model...".to_owned(),
        aliases: vec!["reasoning".to_owned()],
    });
    menu.push(MenuRow {
        entry: MenuEntry::AuxConfig,
        label: "Configure auxiliary models...".to_owned(),
        aliases: vec![
            "aux-config".to_owned(),
            "aux_config".to_owned(),
            "auxiliary".to_owned(),
            "aux".to_owned(),
        ],
    });
    menu.push(MenuRow {
        entry: MenuEntry::Cancel,
        label: "Leave unchanged".to_owned(),
        aliases: vec!["cancel".to_owned(), "leave".to_owned(), "skip".to_owned()],
    });
    let _ = config;
    menu
}

fn add_provider_aliases(slug: &str, out: &mut Vec<String>) {
    let canonical = catalog::normalize_provider(slug);
    out.push(canonical.clone());
    if let Some(profile) = registry::profile(&canonical) {
        for alias in profile.aliases {
            out.push((*alias).to_owned());
        }
    }
    for (alias, target) in catalog::PROVIDER_ALIASES {
        if *target == canonical || *target == slug {
            out.push((*alias).to_owned());
        }
    }
    if let Some(data) = provider_data::provider_data(&canonical) {
        out.push(data.name.to_ascii_lowercase());
    }
}

fn choose_provider(console: &mut Console<'_>, menu: &[MenuRow], default: usize) -> Option<usize> {
    if menu.is_empty() {
        return None;
    }
    let default = default.min(menu.len() - 1);
    console.line("Select a provider:");
    for (index, row) in menu.iter().enumerate() {
        console.line(format!("  {}. {}", index + 1, row.label));
    }
    console.blank();
    loop {
        let prompt = format!(
            "Choice [1-{}] (default {}; or type a provider alias): ",
            menu.len(),
            default + 1
        );
        let answer = console.ask(&prompt)?;
        if answer.is_empty() {
            return Some(default);
        }
        if let Ok(number) = answer.parse::<usize>() {
            if (1..=menu.len()).contains(&number) {
                return Some(number - 1);
            }
            console.line(format!("Please enter 1-{}", menu.len()));
            continue;
        }
        let wanted = answer.trim().to_ascii_lowercase();
        let normalized = catalog::normalize_provider(&wanted);
        if let Some(index) = menu.iter().position(|row| {
            row.aliases
                .iter()
                .any(|alias| alias == &wanted || alias == &normalized)
        }) {
            return Some(index);
        }
        console.line("Please enter a number or provider name");
    }
}

#[allow(clippy::too_many_arguments)]
async fn pick_provider_row(
    root: &Path,
    source: &str,
    merged: &Value,
    config: &ModelConfig,
    row: &ProviderOptionRow,
    current_model: &str,
    current_provider: &str,
    settings: &FlowSettings,
    console: &mut Console<'_>,
) -> Result<Option<Selection>> {
    if row.slug == "custom" {
        return pick_custom_endpoint(
            root,
            source,
            merged,
            config,
            current_model,
            settings,
            console,
        )
        .await;
    }
    if row.slug == "moa" {
        return pick_moa_preset(root, merged, settings.ask_reasoning, console);
    }
    if row.is_user_defined {
        return pick_named_custom(
            root,
            source,
            merged,
            config,
            row,
            current_model,
            settings,
            console,
        );
    }
    let slug = catalog::normalize_provider(&row.slug);
    let label = if row.label.is_empty() {
        catalog::provider_label(&slug)
    } else {
        row.label.clone()
    };

    if slug == "anthropic" {
        if !ensure_anthropic_credentials(root, console)? {
            return Ok(None);
        }
    } else if is_oauth_provider(&slug) {
        if slug == "nous" {
            if !nous_logged_in(root) {
                console.line("Not logged into Nous Portal. Starting login...");
                if !login_nous(root, &settings.nous, console).await? {
                    return Ok(None);
                }
            }
        } else if !row.authenticated {
            console.line(format!(
                "Not logged into {label}. Run `hermes auth add {slug}` to sign in."
            ));
            return Ok(None);
        }
    } else if provider_requires_credential(&slug) && !ensure_api_key(root, &slug, &label, console)?
    {
        return Ok(None);
    }

    let models = provider_models(root, &slug, &row.models).await;
    let picked = match choose_model(
        console,
        &models,
        current_model,
        merged,
        current_provider,
        root,
        &slug,
    ) {
        Some(Pick::Model(model)) => model,
        Some(Pick::Alias(selection)) => {
            let mut selection = selection;
            if settings.ask_reasoning {
                selection.reasoning_effort =
                    ask_reasoning_effort(console, merged, &selection.model, &selection.provider);
            }
            return Ok(Some(selection));
        }
        None => return Ok(None),
    };
    let provider = slug.clone();
    let mut selection = Selection {
        provider: provider.clone(),
        model: picked,
        base_url: crate::model_cmd::default_base_url(root, &provider, config),
        api_mode: crate::model_cmd::default_api_mode(&provider),
        api_key: None,
        reasoning_effort: None,
    };
    normalize_base_url(&mut selection);
    if settings.ask_reasoning {
        selection.reasoning_effort =
            ask_reasoning_effort(console, merged, &selection.model, &selection.provider);
    }
    Ok(Some(selection))
}

fn normalize_base_url(selection: &mut Selection) {
    if let Some(base_url) = selection.base_url.as_mut() {
        let trimmed = base_url.trim().trim_end_matches('/').to_owned();
        if trimmed.is_empty() {
            selection.base_url = None;
        } else {
            *base_url = trimmed;
        }
    }
}

async fn provider_models(root: &Path, slug: &str, listed: &[String]) -> Vec<String> {
    let models: Vec<String> = if !listed.is_empty() {
        listed.to_vec()
    } else {
        let curated = catalog::static_catalog(slug);
        if !curated.is_empty() {
            curated.iter().map(|model| (*model).to_owned()).collect()
        } else {
            hermes_providers::live_catalog::static_fallback_models(slug)
        }
    };
    if catalog::normalize_provider(slug) == "nous"
        && let Some(allowed) = hermes_providers::live_pricing::nous_policy_allowed_ids(root).await
    {
        return hermes_providers::live_pricing::restrict_to_nous_policy(
            &models,
            Some(&allowed),
            true,
        );
    }
    models
}

fn provider_requires_credential(slug: &str) -> bool {
    registry::profile(slug).is_none_or(registry::requires_credential)
}

fn is_oauth_provider(slug: &str) -> bool {
    registry::OAUTH_REGISTRY.iter().any(|(id, _)| *id == slug)
}

fn provider_key_env(slug: &str) -> Option<String> {
    if let Some(profile) = registry::profile(slug) {
        let env = profile.key_env.trim();
        if !env.is_empty() {
            return Some(env.to_owned());
        }
    }
    provider_data::provider_data(slug)
        .and_then(|data| data.env_vars.first())
        .map(|env| (*env).to_owned())
        .filter(|env| !env.trim().is_empty())
}

fn ensure_api_key(root: &Path, slug: &str, label: &str, console: &mut Console<'_>) -> Result<bool> {
    let Some(key_env) = provider_key_env(slug) else {
        console.line(format!(
            "No {label} credentials are configured and no API key variable is known."
        ));
        return Ok(false);
    };
    let existing = hermes_config::credentials::secret(&key_env)
        .or_else(|| {
            registry::profile(slug).and_then(|profile| {
                registry::credential_envs(profile)
                    .iter()
                    .find_map(|name| hermes_config::credentials::secret(name))
            })
        })
        .unwrap_or_default();
    let pooled = Pool::load(root, slug, Strategy::for_profile(root, slug)).is_ok_and(|pool| {
        pool.entries()
            .iter()
            .any(|entry| !entry.source.starts_with("env:"))
    });
    if existing.is_empty() {
        if pooled {
            console.line(format!("  Using pooled credentials for {label}."));
            console.blank();
            return Ok(true);
        }
        console.line(format!("No {label} API key configured."));
        let lmstudio_default = slug == "lmstudio";
        let prompt = if lmstudio_default {
            format!(
                "{key_env} (Enter for no-auth default '{}'): ",
                custom_providers::LMSTUDIO_NOAUTH_PLACEHOLDER
            )
        } else {
            format!("{key_env} (or Enter to cancel): ")
        };
        let Some(entered) = console.ask_secret(&prompt) else {
            console.line("Cancelled.");
            return Ok(false);
        };
        let key = if entered.is_empty() && lmstudio_default {
            custom_providers::LMSTUDIO_NOAUTH_PLACEHOLDER.to_owned()
        } else {
            entered
        };
        if key.is_empty() {
            console.line("Cancelled.");
            return Ok(false);
        }
        config_cmd::set_env_value(root, &key_env, &key)?;
        console.line("API key saved.");
        console.blank();
        return Ok(true);
    }
    let masked = existing.chars().take(8).collect::<String>();
    console.line(format!("  {label} API key: {masked}... \u{2713}"));
    // Ambient process-environment keys are not rewritten by the picker (and asking would break
    // scripted flows that set the key externally); stored profile `.env` keys get the upstream
    // Keep/Replace/Clear menu.
    let stored_in_profile = crate::config_cmd::env_file_value(root, &key_env)
        .is_some_and(|value| !value.trim().is_empty());
    if !stored_in_profile {
        console.blank();
        return Ok(true);
    }
    let menu = if pooled {
        "  [K]eep / [R]eplace (default K): "
    } else {
        "  [K]eep / [R]eplace / [C]lear (default K): "
    };
    let Some(raw_choice) = console.ask(menu) else {
        return Ok(true);
    };
    let lower = raw_choice.to_lowercase();
    if lower.is_empty() || lower.starts_with('k') {
        console.blank();
        return Ok(true);
    }
    if lower.starts_with('r') {
        let Some(new_key) = console.ask_secret(&format!("{key_env} (or Enter to cancel): ")) else {
            console.line("  No change.");
            return Ok(true);
        };
        if new_key.is_empty() {
            console.line("  No change.");
            return Ok(true);
        }
        config_cmd::set_env_value(root, &key_env, &new_key)?;
        console.line("  API key updated.");
        console.blank();
        return Ok(true);
    }
    if lower.starts_with('c') && !pooled {
        config_cmd::set_env_value(root, &key_env, "")?;
        console.line(format!(
            "  API key cleared.  Re-run `hermes setup` to configure {label} again."
        ));
        return Ok(false);
    }
    // Any other answer (upstream: Keep) may be the next scripted menu's choice; hand it to the
    // following prompt instead of swallowing it.
    console.push_back(raw_choice);
    console.blank();
    Ok(true)
}

fn nous_logged_in(root: &Path) -> bool {
    let state =
        hermes_providers::oauth::store::load_provider_state(root, "nous").unwrap_or(Value::Null);
    if nous::is_guest_state(&state) {
        return false;
    }
    let token = state
        .get("access_token")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
        || state
            .get("tokens")
            .and_then(|tokens| tokens.get("access_token"))
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
    if token {
        return true;
    }
    Pool::load(root, "nous", Strategy::for_profile(root, "nous")).is_ok_and(|pool| {
        pool.entries()
            .iter()
            .any(|entry| entry.auth_type == hermes_providers::pool::AUTH_TYPE_OAUTH)
    })
}

fn nous_login_options(server: &NousLoginOptions) -> oauth::LoginOptions {
    oauth::LoginOptions {
        timeout_seconds: server
            .timeout
            .filter(|timeout| timeout.is_finite() && *timeout > 0.0)
            .unwrap_or(15.0),
        open_browser: !server.no_browser
            && !oauth::is_remote_session()
            && std::io::stdout().is_terminal(),
        client_id: server
            .client_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        scope: server
            .scope
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        ca_bundle: server
            .ca_bundle
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        insecure: server.insecure,
    }
}

fn nous_login_urls(server: &NousLoginOptions) -> (String, String) {
    let portal = server
        .portal_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| hermes_config::credentials::secret("HERMES_PORTAL_BASE_URL"))
        .or_else(|| hermes_config::credentials::secret("NOUS_PORTAL_BASE_URL"))
        .unwrap_or_else(|| oauth::DEFAULT_NOUS_PORTAL_URL.to_owned());
    let inference = server
        .inference_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| hermes_config::credentials::secret("NOUS_INFERENCE_BASE_URL"))
        .unwrap_or_else(|| oauth::DEFAULT_NOUS_INFERENCE_URL.to_owned());
    (
        portal.trim_end_matches('/').to_owned(),
        inference.trim_end_matches('/').to_owned(),
    )
}

async fn login_nous(
    root: &Path,
    server: &NousLoginOptions,
    console: &mut Console<'_>,
) -> Result<bool> {
    let (portal, inference) = nous_login_urls(server);
    let position = Pool::load(root, "nous", Strategy::for_profile(root, "nous"))
        .map(|pool| pool.entries().len() + 1)
        .unwrap_or(1);
    match oauth::nous_device_login_with(
        &portal,
        &inference,
        None,
        position,
        console,
        nous_login_options(server),
    )
    .await
    {
        Ok(credential) => {
            let mut pool = Pool::load(root, "nous", Strategy::for_profile(root, "nous"))?;
            pool.add(credential.clone())
                .context("save Nous credential")?;
            nous::save_login_state(root, &credential, ActiveMode::Set)
                .context("save Nous login state")?;
            console.line(format!("Signed in to Nous Portal: {}", credential.label));
            Ok(true)
        }
        Err(error) => {
            console.line(format!("Login failed: {error}"));
            Ok(false)
        }
    }
}

fn pick_moa_preset(
    root: &Path,
    merged: &Value,
    ask_reasoning: bool,
    console: &mut Console<'_>,
) -> Result<Option<Selection>> {
    let presets = crate::moa_cmd::picker_presets(root)?;
    if presets.is_empty() {
        console.line("No MoA presets configured. Run `hermes moa configure <name>` first.");
        return Ok(None);
    }
    let mut rows = Vec::new();
    let mut default = 0;
    for (index, preset) in presets.iter().enumerate() {
        let suffix = if preset.is_default {
            "  \u{2190} default"
        } else {
            ""
        };
        rows.push(format!(
            "{}  (acting: {}:{}, {} refs){suffix}",
            preset.name,
            preset.aggregator_provider,
            preset.aggregator_model,
            preset.reference_count
        ));
        if preset.is_default {
            default = index;
        }
    }
    let Some(index) = console.choose("Select a Mixture of Agents preset:", &rows, default) else {
        return Ok(None);
    };
    let preset = &presets[index];
    let mut selection = Selection::route("moa", preset.name.clone());
    if ask_reasoning {
        selection.reasoning_effort = ask_reasoning_effort(console, merged, &preset.name, "moa");
    }
    Ok(Some(selection))
}

fn custom_provider_slug(name: &str, provider_key: Option<&str>) -> String {
    let identity = provider_key
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .unwrap_or_else(|| name.trim());
    let normalized = identity.to_lowercase().replace(' ', "-");
    if normalized.starts_with("custom:") {
        normalized
    } else {
        format!("custom:{normalized}")
    }
}

fn raw_custom_entry<'a>(raw: &'a Value, entry: &CustomProvider) -> Option<&'a Value> {
    if let Some(key) = entry.provider_key.as_deref()
        && let Some(value) = raw
            .get("providers")
            .and_then(Value::as_object)
            .and_then(|providers| providers.get(key))
    {
        return Some(value);
    }
    raw.get("custom_providers")
        .and_then(Value::as_array)
        .and_then(|entries| {
            entries.iter().find(|candidate| {
                candidate
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.trim().eq_ignore_ascii_case(&entry.name))
                    || candidate
                        .get("base_url")
                        .and_then(Value::as_str)
                        .is_some_and(|base| {
                            base.trim().trim_end_matches('/')
                                == entry.base_url.trim().trim_end_matches('/')
                        })
            })
        })
}

fn configured_api_key_value(raw_entry: Option<&Value>, entry: &CustomProvider) -> Option<String> {
    let raw_api_key = raw_entry
        .and_then(|value| value.get("api_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(raw) = raw_api_key {
        if secret_refs::is_env_reference(&Value::String(raw.to_owned())) {
            return Some(raw.to_owned());
        }
        return Some(raw.to_owned());
    }
    let key_env = raw_entry
        .and_then(|value| value.get("key_env").or_else(|| value.get("api_key_env")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| entry.key_env.clone());
    if let Some(key_env) = key_env {
        return Some(format!("${{{key_env}}}"));
    }
    entry
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[allow(clippy::too_many_arguments)]
fn pick_named_custom(
    root: &Path,
    _source: &str,
    merged: &Value,
    config: &ModelConfig,
    row: &ProviderOptionRow,
    current_model: &str,
    settings: &FlowSettings,
    console: &mut Console<'_>,
) -> Result<Option<Selection>> {
    let Some(entry) = custom_providers::find(&config.custom_providers, &row.slug).or_else(|| {
        config.custom_providers.entries.iter().find(|entry| {
            entry.name.eq_ignore_ascii_case(&row.label)
                || entry.name.eq_ignore_ascii_case(&row.slug)
                || entry
                    .provider_key
                    .as_deref()
                    .is_some_and(|key| key.eq_ignore_ascii_case(&row.slug))
        })
    }) else {
        console.line(format!(
            "Warning: the selected saved custom provider '{}' is no longer available. It may have been removed from config.yaml. No change.",
            row.label
        ));
        return Ok(None);
    };
    let saved_model = entry.model.clone().unwrap_or_default();
    console.line(format!("  Provider: {}", entry.name));
    console.line(format!("  URL:      {}", entry.base_url));
    if !saved_model.is_empty() {
        console.line(format!("  Current:  {saved_model}"));
    }
    console.blank();
    let mut models = Vec::new();
    if !saved_model.trim().is_empty() {
        models.push(saved_model.clone());
    }
    for model in entry.models.keys() {
        if !models.iter().any(|existing| existing == model) {
            models.push(model.clone());
        }
    }
    for model in &row.models {
        if !models.iter().any(|existing| existing == model) {
            models.push(model.clone());
        }
    }
    let current = if saved_model.is_empty() {
        current_model
    } else {
        &saved_model
    };
    let picked = match choose_model(
        console, &models, current, merged, &row.slug, root, &row.slug,
    ) {
        Some(Pick::Model(model)) => model,
        Some(Pick::Alias(selection)) => {
            let mut selection = selection;
            if settings.ask_reasoning {
                selection.reasoning_effort =
                    ask_reasoning_effort(console, merged, &selection.model, &selection.provider);
            }
            return Ok(Some(selection));
        }
        None => return Ok(None),
    };
    let fresh = crate::profiles::read_config(root)?;
    let raw = doc::parse_document(&fresh).unwrap_or(Value::Null);
    let raw_entry = raw_custom_entry(&raw, entry);
    let (provider, base_url, api_key) = if let Some(key) = entry.provider_key.clone() {
        let updated = doc::set_text(
            &fresh,
            &format!("providers.{}.default_model", key.replace('.', "\\.")),
            &Value::String(picked.clone()),
            false,
        )
        .context("save custom provider default_model")?;
        config_cmd::write_config(root, &updated)?;
        (custom_provider_slug(&entry.name, Some(&key)), None, None)
    } else {
        save_legacy_custom_model(root, &fresh, entry, raw_entry, &picked)?;
        let base_url = raw_entry
            .and_then(|value| {
                value
                    .get("base_url")
                    .or_else(|| value.get("url"))
                    .or_else(|| value.get("api"))
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| value.trim_end_matches('/').to_owned())
            .or_else(|| Some(entry.base_url.trim_end_matches('/').to_owned()));
        (
            "custom".to_owned(),
            base_url,
            configured_api_key_value(raw_entry, entry),
        )
    };
    let mut selection = Selection {
        provider,
        model: picked,
        base_url,
        api_mode: entry.api_mode.clone(),
        api_key,
        reasoning_effort: None,
    };
    if settings.ask_reasoning {
        selection.reasoning_effort =
            ask_reasoning_effort(console, merged, &selection.model, &selection.provider);
    }
    Ok(Some(selection))
}

fn save_legacy_custom_model(
    root: &Path,
    source: &str,
    entry: &CustomProvider,
    raw_entry: Option<&Value>,
    model: &str,
) -> Result<()> {
    let raw = doc::parse_document(source)?;
    let Some(list) = raw.get("custom_providers").and_then(Value::as_array) else {
        return Ok(());
    };
    let Some(index) = list.iter().position(|candidate| {
        candidate
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| name.trim().eq_ignore_ascii_case(&entry.name))
            || candidate
                .get("base_url")
                .and_then(Value::as_str)
                .is_some_and(|base| {
                    base.trim().trim_end_matches('/') == entry.base_url.trim().trim_end_matches('/')
                })
    }) else {
        let _ = raw_entry;
        return Ok(());
    };
    let updated = doc::set_text(
        source,
        &format!("custom_providers.{index}.model"),
        &Value::String(model.to_owned()),
        false,
    )
    .context("save legacy custom provider model")?;
    config_cmd::write_config(root, &updated)?;
    Ok(())
}

fn format_context_length(tokens: u64) -> String {
    for (unit, divisor) in [("M", 1_000_000.0), ("K", 1_000.0)] {
        if tokens as f64 >= divisor {
            let value = tokens as f64 / divisor;
            let rounded = value.round();
            return if (value - rounded).abs() < 0.05 {
                format!("{rounded:.0}{unit}")
            } else {
                format!("{value:.1}{unit}")
            };
        }
    }
    tokens.to_string()
}

/// `_report_context_length_detection`: feedback only after a blank custom-endpoint context prompt
/// (the resolved value is not written to config, which would freeze a probe result into an
/// override). Uses the offline resolver, so it never performs an extra network probe.
fn report_context_length_detection(console: &mut Console<'_>, model_name: &str, base_url: &str) {
    let detected = hermes_providers::context_lengths::get_model_context_length(
        model_name, "custom", base_url, None,
    );
    let fallback = hermes_providers::context_lengths::DEFAULT_FALLBACK_CONTEXT;
    if detected != 0 && detected != fallback {
        console.line(format!(
            "  Context length auto-detected: {} tokens",
            format_context_length(detected)
        ));
    } else {
        console.line(format!(
            "  Context length: not detected \u{2014} using the default {} tokens (set model.context_length in config.yaml to override)",
            format_context_length(fallback)
        ));
    }
}

fn parse_context_length(text: &str, console: &mut Console<'_>) -> Option<u64> {
    let cleaned = text.trim();
    if cleaned.is_empty() {
        return None;
    }
    let number = cleaned.replace(',', "").replace(['k', 'K'], "000");
    match number.parse::<i64>() {
        Ok(value) if value > 0 => Some(value as u64),
        Ok(_) => None,
        Err(_) => {
            console.line(format!(
                "Invalid context length: {cleaned} \u{2014} will auto-detect."
            ));
            None
        }
    }
}

fn same_base_url_origin(left: &str, right: &str) -> bool {
    fn origin(url: &str) -> Option<(String, String, Option<u16>)> {
        let (scheme, rest) = url.trim().split_once("://")?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let (host, port) = if authority.starts_with('[') {
            let end = authority.find(']')?;
            let host = authority[..=end].to_ascii_lowercase();
            let port = authority[end + 1..]
                .strip_prefix(':')
                .and_then(|port| port.parse::<u16>().ok());
            (host, port)
        } else if let Some((host, port)) = authority.rsplit_once(':') {
            if port.chars().all(|ch| ch.is_ascii_digit()) && !port.is_empty() {
                (host.to_ascii_lowercase(), port.parse::<u16>().ok())
            } else {
                (authority.to_ascii_lowercase(), None)
            }
        } else {
            (authority.to_ascii_lowercase(), None)
        };
        let scheme = scheme.to_ascii_lowercase();
        let port = port.or(match scheme.as_str() {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        });
        Some((scheme, host, port))
    }
    match (origin(left), origin(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

pub(crate) fn auto_provider_name(base_url: &str) -> String {
    let without_scheme = base_url
        .trim()
        .replace("https://", "")
        .replace("http://", "");
    let trimmed = without_scheme.trim_end_matches('/');
    let trimmed = trimmed
        .strip_suffix("/v1")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    let host = trimmed.split('/').next().unwrap_or("").to_lowercase();
    if host.contains("localhost") || host.contains("127.0.0.1") {
        return format!("Local ({host})");
    }
    if host.contains("runpod") {
        return format!("RunPod ({host})");
    }
    let mut chars = host.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => "Custom".to_owned(),
    }
}

fn prompt_custom_api_mode(
    base_url: &str,
    current_api_mode: &str,
    console: &mut Console<'_>,
) -> Option<String> {
    let detected = hermes_providers::ApiMode::infer_from_url(base_url)
        .wire_name()
        .to_owned();
    let current = current_api_mode.trim().to_lowercase();
    let default_mode = if current.is_empty() {
        detected.clone()
    } else {
        current.clone()
    };
    console.line("Select API compatibility mode:");
    for (index, mode) in CUSTOM_API_MODES.iter().enumerate() {
        let mut markers = Vec::new();
        if mode.value == detected {
            markers.push("detected");
        }
        if mode.value == default_mode {
            markers.push("current");
        }
        let suffix = if markers.is_empty() {
            String::new()
        } else {
            format!(" [{}]", markers.join(" / "))
        };
        console.line(format!("  {}. {}{}", index + 1, mode.label, suffix));
        console.line(format!("     {}", mode.description));
    }
    let Some(raw) = console.ask("Choice [1-4, Enter to keep current/detected]: ") else {
        console.line("\nCancelled.");
        return None;
    };
    let raw = raw.to_lowercase();
    if raw.is_empty() {
        return if default_mode.is_empty() {
            None
        } else {
            Some(default_mode)
        };
    }
    if let Some(mode) = CUSTOM_API_MODES
        .iter()
        .find(|mode| mode.answers.contains(&raw.as_str()))
    {
        return if mode.value.is_empty() {
            None
        } else {
            Some(mode.value.to_owned())
        };
    }
    console.line(format!(
        "Invalid API mode choice: {raw}. Falling back to auto-detect."
    ));
    None
}

fn anthropic_env_credential() -> Option<String> {
    [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
    ]
    .iter()
    .find_map(|name| {
        hermes_config::credentials::secret(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

fn anthropic_pool_has_credentials(root: &Path) -> bool {
    Pool::load(root, "anthropic", Strategy::for_profile(root, "anthropic")).is_ok_and(|pool| {
        pool.entries()
            .iter()
            .any(|entry| !entry.source.starts_with("env:"))
    })
}

fn anthropic_claude_code_available() -> bool {
    anthropic::read_claude_code_credentials().is_some_and(|credentials| {
        credentials.is_valid()
            || credentials
                .refresh_token
                .as_deref()
                .is_some_and(|token| !token.trim().is_empty())
    })
}

fn save_anthropic_oauth_token(root: &Path, token: &str) -> Result<()> {
    config_cmd::set_env_value(root, "ANTHROPIC_TOKEN", token)?;
    config_cmd::set_env_value(root, "ANTHROPIC_API_KEY", "")?;
    Ok(())
}

fn use_anthropic_claude_code_credentials(root: &Path) -> Result<()> {
    config_cmd::set_env_value(root, "ANTHROPIC_TOKEN", "")?;
    config_cmd::set_env_value(root, "ANTHROPIC_API_KEY", "")?;
    Ok(())
}

fn save_anthropic_api_key(root: &Path, api_key: &str) -> Result<()> {
    config_cmd::set_env_value(root, "ANTHROPIC_API_KEY", api_key)?;
    config_cmd::set_env_value(root, "ANTHROPIC_TOKEN", "")?;
    Ok(())
}

enum AnthropicCredentialChoice {
    Use,
    Reauth,
    Cancel,
}

/// `_prompt_auth_credentials_choice`: numbered reuse/reauthenticate/cancel menu, defaulting to
/// reuse on blank or EOF like upstream's non-curses fallback.
fn prompt_auth_credentials_choice(
    console: &mut Console<'_>,
    title: &str,
) -> AnthropicCredentialChoice {
    let rows = [
        "Use existing credentials",
        "Reauthenticate (new OAuth login)",
        "Cancel",
    ];
    console.line(title);
    for (index, row) in rows.iter().enumerate() {
        let marker = if index == 0 { "\u{2192}" } else { " " };
        console.line(format!("  {marker} {}. {row}", index + 1));
    }
    console.blank();
    match console
        .ask("  Choice [1/2/3]: ")
        .unwrap_or_default()
        .as_str()
    {
        "2" => AnthropicCredentialChoice::Reauth,
        "3" => AnthropicCredentialChoice::Cancel,
        _ => AnthropicCredentialChoice::Use,
    }
}

fn executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !path.is_file() {
            return false;
        }
        path.metadata()
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn claude_cli_lookup(
    override_path: Option<&str>,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(value) = override_path
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let path = PathBuf::from(value);
        if executable_file(&path) {
            return Some(path);
        }
        if path.components().count() == 1 {
            return path_env.and_then(|paths| {
                std::env::split_paths(paths)
                    .map(|dir| dir.join(value))
                    .find(|candidate| executable_file(candidate))
            });
        }
        return None;
    }
    let path_env = path_env?;
    let names: &[&str] = if cfg!(windows) {
        &["claude.exe", "claude.cmd", "claude.bat", "claude"]
    } else {
        &["claude"]
    };
    for dir in std::env::split_paths(path_env) {
        for name in names {
            let candidate = dir.join(name);
            if executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn anthropic_claude_cli() -> Option<PathBuf> {
    let override_path = std::env::var("HERMES_CLAUDE_BIN").ok();
    claude_cli_lookup(
        override_path.as_deref(),
        std::env::var_os("PATH").as_deref(),
    )
}

/// Bounded Claude setup-token flow: link an existing valid Claude Code login when present,
/// run `claude setup-token` on an interactive terminal when the CLI is installed, otherwise
/// guide installation and accept a pasted `sk-ant-oat...` setup-token.
fn anthropic_oauth_flow(root: &Path, console: &mut Console<'_>) -> Result<bool> {
    if anthropic_claude_code_available() {
        use_anthropic_claude_code_credentials(root)?;
        console.line("  \u{2713} Claude Code credentials linked.");
        console.line(format!(
            "    Hermes will use Claude's credential store directly instead of copying a setup-token into {}/.env.",
            root.display()
        ));
        return Ok(true);
    }
    let claude = anthropic_claude_cli();
    if let Some(claude) = claude
        && (console.is_tty() || std::env::var_os("HERMES_CLAUDE_BIN").is_some())
    {
        console.line("  Running 'claude setup-token' \u{2014} follow the prompts below.");
        console.line("  A browser window will open for you to authorize access.");
        console.blank();
        let launched = std::process::Command::new(&claude)
            .arg("setup-token")
            .status();
        if let Ok(status) = launched {
            if !status.success() {
                console.line(format!(
                    "  'claude setup-token' exited with {}.",
                    status.code().unwrap_or(-1)
                ));
            }
            if anthropic_claude_code_available() {
                use_anthropic_claude_code_credentials(root)?;
                console.line("  \u{2713} Claude Code credentials linked.");
                console.line(format!(
                    "    Hermes will use Claude's credential store directly instead of copying a setup-token into {}/.env.",
                    root.display()
                ));
                return Ok(true);
            }
        }
        console.blank();
        console.line("  If the setup-token was displayed above, paste it here:");
        console.blank();
        let Some(token) = console.ask_secret("  Paste setup-token (or Enter to cancel): ") else {
            return Ok(false);
        };
        let token = token.trim();
        if token.is_empty() {
            console.line("  \u{26a0} Could not detect saved credentials.");
            return Ok(false);
        }
        save_anthropic_oauth_token(root, token)?;
        console.line("  \u{2713} Setup-token saved.");
        return Ok(true);
    }
    console.blank();
    console.line("  The 'claude' CLI is required for OAuth login.");
    console.blank();
    console.line("  To install and authenticate:");
    console.blank();
    console.line("    1. Install Claude Code:  npm install -g @anthropic-ai/claude-code");
    console.line("    2. Run:                  claude setup-token");
    console.line("    3. Follow the browser prompts to authorize");
    console.line("    4. Re-run:               hermes model");
    console.blank();
    console.line("  Or paste an existing setup-token now (sk-ant-oat-...):");
    console.blank();
    let Some(token) = console.ask_secret("  Setup-token (or Enter to cancel): ") else {
        console.line("  Cancelled \u{2014} install Claude Code and try again.");
        return Ok(false);
    };
    let token = token.trim();
    if token.is_empty() {
        console.line("  Cancelled \u{2014} install Claude Code and try again.");
        return Ok(false);
    }
    save_anthropic_oauth_token(root, token)?;
    console.line("  \u{2713} Setup-token saved.");
    Ok(true)
}

fn anthropic_authenticate(root: &Path, console: &mut Console<'_>) -> Result<bool> {
    console.blank();
    console.line("  Choose authentication method:");
    console.blank();
    console.line("    1. Claude Pro/Max subscription (OAuth login)");
    console.line("    2. Anthropic API key (pay-per-token)");
    console.line("    3. Cancel");
    console.blank();
    let choice = console.ask("  Choice [1/2/3]: ").unwrap_or_default();
    match choice.trim() {
        "1" => anthropic_oauth_flow(root, console),
        "2" => {
            console.blank();
            console.line("  Get an API key at: https://platform.claude.com/settings/keys");
            console.blank();
            let Some(api_key) = console.ask_secret("  API key (sk-ant-...): ") else {
                console.line("  Cancelled.");
                return Ok(false);
            };
            let api_key = api_key.trim();
            if api_key.is_empty() {
                console.line("  Cancelled.");
                return Ok(false);
            }
            save_anthropic_api_key(root, api_key)?;
            console.line("  \u{2713} API key saved.");
            Ok(true)
        }
        _ => {
            console.line("  No change.");
            Ok(false)
        }
    }
}

/// Anthropic provider auth menu (`_model_flow_anthropic` + `_anthropic_authenticate`):
/// reuse existing env/pool/Claude Code credentials, or authenticate via subscription OAuth
/// (Claude Code link / pasted setup-token) or an API key.
fn ensure_anthropic_credentials(root: &Path, console: &mut Console<'_>) -> Result<bool> {
    let existing = anthropic_env_credential();
    let claude_code = anthropic_claude_code_available();
    let pooled = anthropic_pool_has_credentials(root);
    let has_creds = existing.is_some() || claude_code || pooled;
    let mut needs_auth = !has_creds;
    if has_creds {
        if let Some(key) = &existing {
            let prefix: String = key.chars().take(12).collect();
            console.line(format!("  Anthropic credentials: {prefix}... \u{2713}"));
        } else if claude_code {
            console.line("  Claude Code credentials: \u{2713} (auto-detected)");
        } else {
            console.line("  Anthropic credentials: \u{2713} (credential pool)");
        }
        console.blank();
        match prompt_auth_credentials_choice(console, "Anthropic credentials:") {
            AnthropicCredentialChoice::Cancel => return Ok(false),
            AnthropicCredentialChoice::Reauth => needs_auth = true,
            AnthropicCredentialChoice::Use => {}
        }
    }
    if needs_auth && !anthropic_authenticate(root, console)? {
        return Ok(false);
    }
    console.blank();
    Ok(true)
}

enum DetectedModelChoice {
    Model(String),
    Cancel,
}

/// Model-name step of the custom endpoint flow: confirm/choose from probed `/models` results,
/// falling back to the existing manual prompt when the endpoint could not be verified.
fn pick_detected_model(
    detected: &[String],
    current_model: &str,
    console: &mut Console<'_>,
    manual_prompt: &str,
) -> DetectedModelChoice {
    match detected.len() {
        1 => {
            let model = &detected[0];
            console.line(format!("  Detected model: {model}"));
            let Some(answer) = console.ask("  Use this model? [Y/n]: ") else {
                console.line("\nCancelled.");
                return DetectedModelChoice::Cancel;
            };
            if matches!(answer.to_lowercase().as_str(), "" | "y" | "yes") {
                return DetectedModelChoice::Model(model.clone());
            }
            match console.ask(manual_prompt) {
                Some(input) => DetectedModelChoice::Model(if input.is_empty() {
                    current_model.to_owned()
                } else {
                    input
                }),
                None => {
                    console.line("\nCancelled.");
                    DetectedModelChoice::Cancel
                }
            }
        }
        count if count > 1 => {
            console.line("  Available models:");
            for (index, model) in detected.iter().enumerate() {
                console.line(format!("    {}. {model}", index + 1));
            }
            let Some(pick) = console.ask(&format!("  Select model [1-{count}] or type name: "))
            else {
                console.line("\nCancelled.");
                return DetectedModelChoice::Cancel;
            };
            match pick.parse::<usize>() {
                Ok(number) if (1..=count).contains(&number) => {
                    DetectedModelChoice::Model(detected[number - 1].clone())
                }
                _ => DetectedModelChoice::Model(pick),
            }
        }
        _ => match console.ask(manual_prompt) {
            Some(input) => DetectedModelChoice::Model(if input.is_empty() {
                current_model.to_owned()
            } else {
                input
            }),
            None => {
                console.line("\nCancelled.");
                DetectedModelChoice::Cancel
            }
        },
    }
}

async fn pick_custom_endpoint(
    root: &Path,
    source: &str,
    merged: &Value,
    config: &ModelConfig,
    current_model: &str,
    settings: &FlowSettings,
    console: &mut Console<'_>,
) -> Result<Option<Selection>> {
    pick_custom_endpoint_with_runner(
        root,
        source,
        merged,
        config,
        current_model,
        settings,
        console,
        &HttpEndpointProbeRunner,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn pick_custom_endpoint_with_runner(
    root: &Path,
    _source: &str,
    merged: &Value,
    config: &ModelConfig,
    current_model: &str,
    settings: &FlowSettings,
    console: &mut Console<'_>,
    probe_runner: &dyn EndpointProbeRunner,
) -> Result<Option<Selection>> {
    let env = ProfileEnv::load(root);
    let current_url = env
        .resolve("OPENAI_BASE_URL", |name| std::env::var(name).ok())
        .or_else(|| config.base_url.clone())
        .unwrap_or_default();
    let current_key = env
        .resolve("OPENAI_API_KEY", |name| std::env::var(name).ok())
        .unwrap_or_default();
    console.line("Custom OpenAI-compatible endpoint configuration:");
    if !current_url.is_empty() {
        console.line(format!("  Current URL: {current_url}"));
    }
    if !current_key.is_empty() {
        let prefix = current_key.chars().take(8).collect::<String>();
        console.line(format!("  Current key: {prefix}..."));
    }
    console.blank();
    let url_prompt = if current_url.is_empty() {
        "API base URL [e.g. https://api.example.com/v1]: ".to_owned()
    } else {
        format!("API base URL [{current_url}]: ")
    };
    let Some(base_url_input) = console.ask(&url_prompt) else {
        console.line("\nCancelled.");
        return Ok(None);
    };
    let base_url = if base_url_input.is_empty() {
        current_url.clone()
    } else {
        base_url_input
    };
    if base_url.is_empty() {
        console.line("No URL provided. Cancelled.");
        return Ok(None);
    }
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        console.line(format!(
            "Invalid URL: {base_url} (must start with http:// or https://)"
        ));
        return Ok(None);
    }
    let key_prompt = if current_key.is_empty() {
        "API key [optional]: ".to_owned()
    } else {
        let prefix = current_key.chars().take(8).collect::<String>();
        format!("API key [{prefix}...]: ")
    };
    let Some(key_input) = console.ask_secret(&key_prompt) else {
        console.line("\nCancelled.");
        return Ok(None);
    };
    let same_origin = same_base_url_origin(&current_url, &base_url);
    let key_input_was_empty = key_input.is_empty();
    let mut effective_key = if !key_input_was_empty {
        key_input
    } else if same_origin {
        current_key.clone()
    } else {
        String::new()
    };
    if key_input_was_empty && !same_origin && !current_key.is_empty() {
        let old_origin = current_url
            .split_once("://")
            .map(|(scheme, rest)| {
                format!(
                    "{scheme}://{}",
                    rest.split('/')
                        .next()
                        .unwrap_or("")
                        .rsplit_once('@')
                        .map_or(rest.split('/').next().unwrap_or(""), |(_, host)| host)
                )
            })
            .unwrap_or_default();
        let new_origin = base_url
            .split_once("://")
            .map(|(scheme, rest)| {
                format!(
                    "{scheme}://{}",
                    rest.split('/')
                        .next()
                        .unwrap_or("")
                        .rsplit_once('@')
                        .map_or(rest.split('/').next().unwrap_or(""), |(_, host)| host)
                )
            })
            .unwrap_or_default();
        console.line(format!(
            "  The saved key is for {old_origin}; it is not sent to {new_origin}."
        ));
        let Some(entered) =
            console.ask_secret(&format!("API key for {new_origin} [blank = no key]: "))
        else {
            console.line("\nCancelled.");
            return Ok(None);
        };
        effective_key = entered;
    }

    let mut effective_url = base_url.clone();
    let lower = effective_url.trim_end_matches('/').to_lowercase();
    let looks_local = [
        "localhost",
        "127.0.0.1",
        "0.0.0.0",
        ":11434",
        ":8080",
        ":5000",
    ]
    .iter()
    .any(|host| lower.contains(host));
    if looks_local && !lower.ends_with("/v1") {
        console.line("  Hint: Did you mean to add /v1 at the end?");
        console.line("  Most local model servers (Ollama, vLLM, llama.cpp) require it.");
        console.line(format!("  e.g. {}/v1", effective_url.trim_end_matches('/')));
        let add_v1 = match console.ask("  Add /v1? [Y/n]: ") {
            None => false,
            Some(answer) => matches!(answer.to_lowercase().as_str(), "" | "y" | "yes"),
        };
        if add_v1 {
            effective_url = format!("{}/v1", effective_url.trim_end_matches('/'));
            console.line(format!("  Updated URL: {effective_url}"));
        }
        console.blank();
    }

    let probe = endpoint_probe::probe_api_models_with(
        probe_runner,
        &effective_key,
        &effective_url,
        CUSTOM_ENDPOINT_PROBE_TIMEOUT_SECONDS,
        None,
    )
    .await;
    let detected_models = probe.models.clone().unwrap_or_default();
    if probe.used_fallback
        && let Some(resolved) = probe.resolved_base_url.as_deref()
    {
        console.line(format!(
            "Warning: endpoint verification worked at {}/models, not the exact URL you entered. Saving the working base URL instead.",
            resolved.trim_end_matches('/')
        ));
        effective_url = resolved.trim_end_matches('/').to_owned();
    } else if let Some(models) = &probe.models {
        let probed = probe
            .probed_url
            .as_deref()
            .unwrap_or(effective_url.as_str());
        console.line(format!(
            "Verified endpoint via {probed} ({} model(s) visible)",
            models.len()
        ));
    } else {
        let probed = probe
            .probed_url
            .clone()
            .unwrap_or_else(|| format!("{}/models", effective_url.trim_end_matches('/')));
        console.line(format!(
            "Warning: could not verify this endpoint via {probed}. Hermes will still save it."
        ));
        if let Some(suggested) = probe
            .suggested_base_url
            .as_deref()
            .filter(|suggested| !suggested.is_empty() && *suggested != effective_url)
        {
            if suggested.ends_with("/v1") {
                console.line(format!(
                    "  If this server expects /v1 in the path, try base URL: {suggested}"
                ));
            } else {
                console.line(format!(
                    "  If /v1 should not be in the base URL, try: {suggested}"
                ));
            }
        }
    }

    let current_api_mode = config.api_mode.clone().unwrap_or_default();
    let api_mode = prompt_custom_api_mode(&effective_url, &current_api_mode, console);
    let displayed_mode = api_mode.as_deref().unwrap_or("auto-detect");
    console.line(format!("  API mode: {displayed_mode}"));

    let model_prompt = if current_model.is_empty() {
        "Model name (e.g. gpt-4, llama-3-70b): ".to_owned()
    } else {
        format!("Model name (e.g. gpt-4, llama-3-70b) [{current_model}]: ")
    };
    let model_name =
        match pick_detected_model(&detected_models, current_model, console, &model_prompt) {
            DetectedModelChoice::Model(model) => model,
            DetectedModelChoice::Cancel => return Ok(None),
        };
    let Some(context_input) =
        console.ask("Context length in tokens [leave blank for auto-detect]: ")
    else {
        console.line("\nCancelled.");
        return Ok(None);
    };
    let context_length = parse_context_length(&context_input, console);
    let default_name = auto_provider_name(&effective_url);
    let Some(display_input) = console.ask(&format!("Display name [{default_name}]: ")) else {
        console.line("\nCancelled.");
        return Ok(None);
    };
    if context_length.is_none() && !model_name.trim().is_empty() {
        report_context_length_detection(console, &model_name, &effective_url);
    }
    let display_name = if display_input.is_empty() {
        default_name
    } else {
        display_input
    };

    let mut key_env = None;
    if !effective_key.trim().is_empty() {
        let raw_now =
            doc::parse_document(&crate::profiles::read_config(root)?).unwrap_or_else(|_| json!({}));
        let shared_envs = secret_refs::shared_endpoint_key_envs(&raw_now, &effective_url);
        let env_name = secret_refs::known_endpoint_key_env(&raw_now, &effective_url)
            .unwrap_or_else(|| secret_refs::endpoint_api_key_env(&effective_url));
        if secret_refs::other_endpoint_reads(&raw_now, &env_name, &effective_url, None) {
            let current = config_cmd::env_file_value(root, &env_name)
                .or_else(|| hermes_config::credentials::secret(&env_name));
            if current
                .as_deref()
                .map(str::trim)
                .is_some_and(|current| !current.is_empty() && current != effective_key.trim())
            {
                console.line(format!(
                    "  \u{2717} refusing to overwrite {env_name}: another endpoint in config.yaml reads it and it holds a different key"
                ));
                return Ok(None);
            }
        }
        config_cmd::set_env_value(root, &env_name, effective_key.trim())?;
        console.line(format!("  API key saved to .env as {env_name}"));
        if shared_envs.iter().any(|old| old != &env_name) {
            let fresh_text = crate::profiles::read_config(root)?;
            let mut updated = fresh_text.clone();
            for old in &shared_envs {
                if old != &env_name {
                    updated = secret_refs::repoint_endpoint_key_env_text(
                        &updated,
                        &effective_url,
                        old,
                        &env_name,
                    )?;
                }
            }
            if updated != fresh_text {
                config_cmd::write_config(root, &updated)?;
            }
        }
        key_env = Some(env_name);
    }
    let fresh = crate::profiles::read_config(root)?;
    save_custom_endpoint(
        root,
        &fresh,
        &display_name,
        &effective_url,
        key_env.as_deref(),
        if model_name.is_empty() {
            None
        } else {
            Some(model_name.as_str())
        },
        context_length,
        api_mode.as_deref(),
    )?;
    if model_name.is_empty() {
        console.line("Endpoint saved. Use `/model` in chat or `hermes model` to set a model.");
        return Ok(None);
    }
    let api_key = key_env
        .as_deref()
        .map(|env_name| format!("${{{env_name}}}"));
    let reasoning_effort = if settings.ask_reasoning {
        ask_reasoning_effort(console, merged, &model_name, "custom")
    } else {
        None
    };
    Ok(Some(Selection {
        provider: "custom".to_owned(),
        model: model_name,
        base_url: Some(effective_url.trim_end_matches('/').to_owned()),
        api_mode,
        api_key,
        reasoning_effort,
    }))
}

#[allow(clippy::too_many_arguments)]
fn save_custom_endpoint(
    root: &Path,
    source: &str,
    display_name: &str,
    base_url: &str,
    key_env: Option<&str>,
    model: Option<&str>,
    context_length: Option<u64>,
    api_mode: Option<&str>,
) -> Result<()> {
    let raw = doc::parse_document(source).unwrap_or_else(|_| json!({}));
    let mut providers = raw
        .get("custom_providers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let target = base_url.trim().trim_end_matches('/');
    let existing = providers.iter_mut().find(|entry| {
        entry
            .get("base_url")
            .and_then(Value::as_str)
            .is_some_and(|base| base.trim().trim_end_matches('/') == target)
    });
    if let Some(entry) = existing {
        let map = entry
            .as_object_mut()
            .context("custom provider entry must be a map")?;
        if let Some(model) = model {
            map.insert("model".to_owned(), Value::String(model.to_owned()));
            if let Some(context_length) = context_length {
                let models = map
                    .entry("models".to_owned())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(models) = models.as_object_mut() {
                    models.insert(model.to_owned(), json!({"context_length": context_length}));
                }
            }
        }
        if let Some(api_mode) = api_mode {
            map.insert("api_mode".to_owned(), Value::String(api_mode.to_owned()));
        } else {
            map.remove("api_mode");
        }
        if let Some(key_env) = key_env {
            map.insert("key_env".to_owned(), Value::String(key_env.to_owned()));
            map.remove("api_key");
        }
    } else {
        let mut entry = Map::new();
        entry.insert("name".to_owned(), Value::String(display_name.to_owned()));
        entry.insert("base_url".to_owned(), Value::String(base_url.to_owned()));
        if let Some(key_env) = key_env {
            entry.insert("key_env".to_owned(), Value::String(key_env.to_owned()));
        }
        if let Some(model) = model {
            entry.insert("model".to_owned(), Value::String(model.to_owned()));
        }
        if let Some(api_mode) = api_mode {
            entry.insert("api_mode".to_owned(), Value::String(api_mode.to_owned()));
        }
        if let (Some(model), Some(context_length)) = (model, context_length) {
            entry.insert(
                "models".to_owned(),
                json!({model: {"context_length": context_length}}),
            );
        }
        providers.push(Value::Object(entry));
    }
    let updated = doc::set_text(source, "custom_providers", &Value::Array(providers), false)
        .context("save custom_providers")?;
    config_cmd::write_config(root, &updated)?;
    Ok(())
}

fn remove_custom_provider(root: &Path, source: &str, console: &mut Console<'_>) -> Result<()> {
    let raw = doc::parse_document(source)?;
    let Some(providers) = raw.get("custom_providers").and_then(Value::as_array) else {
        console.line("No custom providers configured.");
        return Ok(());
    };
    if providers.is_empty() {
        console.line("No custom providers configured.");
        return Ok(());
    }
    let mut rows = Vec::new();
    for entry in providers {
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unnamed");
        let base_url = entry
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace("https://", "")
            .replace("http://", "")
            .trim_end_matches('/')
            .to_owned();
        rows.push(format!("{name} ({base_url})"));
    }
    rows.push("Cancel".to_owned());
    let Some(index) = console.choose("Remove a custom provider:", &rows, 0) else {
        console.line("No change.");
        return Ok(());
    };
    if index >= providers.len() {
        console.line("No change.");
        return Ok(());
    }
    let removed_name = providers[index]
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("unnamed")
        .to_owned();
    let mut remaining = providers.clone();
    remaining.remove(index);
    let updated = doc::set_text(source, "custom_providers", &Value::Array(remaining), false)
        .context("remove custom provider")?;
    config_cmd::write_config(root, &updated)?;
    console.line(format!(
        "\u{2705} Removed \"{removed_name}\" from custom providers."
    ));
    Ok(())
}

enum Pick {
    Model(String),
    Alias(Selection),
}

/// Cached per-Mtok pricing rows for `models` of `provider` (`models_dev` disk cache only — the
/// interactive picker never dials the network). Empty object when the catalog is cold.
pub(super) fn pricing_for_models(
    root: &Path,
    merged: &Value,
    provider: &str,
    models: &[String],
) -> Value {
    let registry =
        hermes_providers::models_dev::load_models_dev_from_config_swr_default(root, merged, false);
    hermes_providers::catalog_metadata::pricing_map(&registry, provider, models, Some(merged))
}

fn nous_account_is_free_tier(root: &Path) -> bool {
    let state =
        hermes_providers::oauth::store::load_provider_state(root, "nous").unwrap_or(Value::Null);
    let anonymous = state
        .get("account_tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|tier| tier.eq_ignore_ascii_case("anonymous"));
    let paid_service_access = state.get("paid_service_access").and_then(Value::as_bool);
    let is_free_tier = state.get("is_free_tier").and_then(Value::as_bool) == Some(true);
    anonymous || paid_service_access == Some(false) || is_free_tier
}

fn nous_portal_url(root: &Path) -> String {
    hermes_providers::oauth::store::load_provider_state(root, "nous")
        .and_then(|state| {
            state
                .get("portal_base_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| hermes_config::credentials::secret("HERMES_PORTAL_BASE_URL"))
        .or_else(|| hermes_config::credentials::secret("NOUS_PORTAL_BASE_URL"))
        .unwrap_or_else(|| oauth::DEFAULT_NOUS_PORTAL_URL.to_owned())
}

fn choose_model(
    console: &mut Console<'_>,
    models: &[String],
    current: &str,
    merged: &Value,
    current_provider: &str,
    root: &Path,
    pricing_provider: &str,
) -> Option<Pick> {
    let ordered = picker::picker_order(models, current);
    let pricing = pricing_for_models(root, merged, pricing_provider, &ordered);
    let (ordered, unavailable) = if catalog::normalize_provider(pricing_provider) == "nous"
        && nous_account_is_free_tier(root)
    {
        picker::partition_models_by_tier(&ordered, &pricing, true)
    } else {
        (ordered, Vec::new())
    };
    let portal_url = nous_portal_url(root);
    let menu = picker::render_numbered_menu_with_pricing_and_unavailable(
        &ordered,
        current,
        "Select default model:",
        Some(&pricing),
        &unavailable,
        &portal_url,
        "",
    );
    console.print(format_args!("{menu}"));
    if ordered.is_empty() && !unavailable.is_empty() {
        console.line("No free models currently available.");
        console.line(format!(
            "Upgrade at {} to access paid models.",
            portal_url.trim_end_matches('/')
        ));
        return None;
    }
    loop {
        let prompt = format!("Choice [1-{}] (default: skip): ", ordered.len() + 2);
        let answer = console.ask(&prompt)?;
        match picker::parse_choice(&answer, ordered.len()) {
            PickerChoice::Model(index) => {
                if let Some(model) = ordered.get(index) {
                    return Some(Pick::Model(model.clone()));
                }
                return None;
            }
            PickerChoice::Custom => {
                if let Some(selection) = prompt_custom_model(console, merged, current_provider) {
                    return Some(selection);
                }
                return None;
            }
            PickerChoice::Skip => return None,
            PickerChoice::Invalid => {
                if let Some(alias) = resolve_model_alias(merged, &answer, current_provider) {
                    return Some(Pick::Alias(alias_selection(alias, current_provider)));
                }
                if answer.trim().parse::<usize>().is_ok() {
                    console.line(format!("Please enter 1-{}", ordered.len() + 2));
                } else {
                    console.line("Please enter a number");
                }
            }
        }
    }
}

fn prompt_custom_model(
    console: &mut Console<'_>,
    merged: &Value,
    current_provider: &str,
) -> Option<Pick> {
    let aliases = model_alias_names(merged);
    if !aliases.is_empty() {
        console.line(format!("  Known model aliases: {}", aliases.join(", ")));
    }
    let prompt = if aliases.is_empty() {
        "Enter model name: ".to_owned()
    } else {
        "Enter model name or alias: ".to_owned()
    };
    let answer = console.ask(&prompt)?;
    if answer.is_empty() {
        return None;
    }
    if let Some(alias) = resolve_model_alias(merged, &answer, current_provider) {
        return Some(Pick::Alias(alias_selection(alias, current_provider)));
    }
    Some(Pick::Model(answer))
}

fn alias_selection(alias: AliasTarget, current_provider: &str) -> Selection {
    let base_url = if alias.base_url.trim().is_empty() {
        None
    } else {
        Some(alias.base_url.trim().trim_end_matches('/').to_owned())
    };
    let provider = if base_url.is_some() {
        "custom".to_owned()
    } else if !alias.provider.trim().is_empty() {
        alias.provider.trim().to_owned()
    } else if !current_provider.trim().is_empty() {
        current_provider.trim().to_owned()
    } else {
        "custom".to_owned()
    };
    let api_key = {
        let trimmed = alias.api_key.trim();
        if !trimmed.is_empty() {
            Some(trimmed.to_owned())
        } else {
            let env = alias.key_env.trim();
            (!env.is_empty()).then(|| format!("${{{env}}}"))
        }
    };
    Selection {
        provider,
        model: alias.model,
        base_url,
        api_mode: None,
        api_key,
        reasoning_effort: None,
    }
}

fn model_alias_names(merged: &Value) -> Vec<String> {
    let mut names = Vec::new();
    for (section, nested) in [("model_aliases", false), ("model.aliases", true)] {
        let value = if nested {
            doc::get_path(merged, section).ok().flatten()
        } else {
            merged.get(section)
        };
        if let Some(map) = value.and_then(Value::as_object) {
            for key in map.keys() {
                if !names.iter().any(|name| name == key) {
                    names.push(key.clone());
                }
            }
        }
    }
    names.sort();
    names
}

fn lookup_alias_map(map: &Map<String, Value>, key: &str) -> Option<Value> {
    map.get(key).cloned().or_else(|| {
        map.iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.clone())
    })
}

fn alias_from_value(
    value: &Value,
    fallback_provider: &str,
    require_object: bool,
) -> Option<AliasTarget> {
    if let Some(object) = value.as_object() {
        let text = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned()
        };
        let model = text("model");
        if model.is_empty() {
            return None;
        }
        let mut provider = text("provider");
        if provider.is_empty() {
            provider = if text("base_url").is_empty() {
                fallback_provider.to_owned()
            } else {
                "custom".to_owned()
            };
        }
        return Some(AliasTarget {
            model,
            provider,
            base_url: text("base_url"),
            api_key: text("api_key"),
            key_env: text("key_env"),
        });
    }
    if require_object {
        return None;
    }
    let text = value.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let (provider, model) = match text.split_once('/') {
        Some((provider, model)) => (provider.trim().to_owned(), model.trim().to_owned()),
        None => (fallback_provider.to_owned(), text.to_owned()),
    };
    if model.is_empty() {
        return None;
    }
    Some(AliasTarget {
        model,
        provider,
        base_url: String::new(),
        api_key: String::new(),
        key_env: String::new(),
    })
}

fn resolve_model_alias(
    merged: &Value,
    raw_input: &str,
    current_provider: &str,
) -> Option<AliasTarget> {
    let key = raw_input.trim().to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }
    let model_section = merged.get("model").and_then(Value::as_object);
    let current_provider = if current_provider.trim().is_empty() {
        model_section
            .and_then(|model| model.get("provider"))
            .and_then(Value::as_str)
            .unwrap_or("")
    } else {
        current_provider
    };
    if let Some(top) = merged.get("model_aliases").and_then(Value::as_object)
        && let Some(value) = lookup_alias_map(top, &key)
        && let Some(alias) = alias_from_value(&value, current_provider, true)
    {
        return Some(alias);
    }
    let aliases = model_section
        .and_then(|model| model.get("aliases"))
        .and_then(Value::as_object);
    if let Some(map) = aliases
        && let Some(value) = lookup_alias_map(map, &key)
    {
        return alias_from_value(&value, current_provider, false);
    }
    None
}

fn current_reasoning_effort(merged: &Value) -> String {
    let value = doc::get_path(merged, "agent.reasoning_effort")
        .ok()
        .flatten();
    match value {
        Some(Value::String(text)) => text.trim().to_lowercase(),
        Some(Value::Bool(false)) => "none".to_owned(),
        Some(Value::Object(map)) => {
            if map.get("enabled").and_then(Value::as_bool) == Some(false) {
                "none".to_owned()
            } else {
                map.get("effort")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .map(str::to_lowercase)
                    .unwrap_or_default()
            }
        }
        _ => String::new(),
    }
}

fn ask_reasoning_effort(
    console: &mut Console<'_>,
    merged: &Value,
    model: &str,
    provider: &str,
) -> Option<String> {
    if let Some(meta) = hermes_providers::capabilities::model_capabilities(provider, model)
        && meta.supports_reasoning == Some(false)
    {
        return None;
    }
    let current = current_reasoning_effort(merged);
    let mut rows = Vec::new();
    for level in REASONING_LEVELS {
        let marker = if level == current {
            "  \u{2190} currently in use"
        } else {
            ""
        };
        rows.push(format!("{level}{marker}"));
    }
    rows.push("Disable reasoning".to_owned());
    rows.push("Skip (keep current)".to_owned());
    console.line("Select reasoning effort:");
    for (index, row) in rows.iter().enumerate() {
        console.line(format!("  {}. {row}", index + 1));
    }
    console.blank();
    loop {
        let prompt = format!("Choice [1-{}] (default: keep current): ", rows.len());
        let answer = console.ask(&prompt)?;
        if answer.is_empty() {
            return None;
        }
        let index = match answer.parse::<usize>() {
            Ok(number) if (1..=rows.len()).contains(&number) => number - 1,
            Ok(_) => {
                console.line(format!("Please enter 1-{}", rows.len()));
                continue;
            }
            Err(_) => {
                console.line("Please enter a number");
                continue;
            }
        };
        if index < REASONING_LEVELS.len() {
            return Some(REASONING_LEVELS[index].to_owned());
        }
        if index == REASONING_LEVELS.len() {
            return Some("none".to_owned());
        }
        return None;
    }
}

/// One-shot `hermes setup --portal`: ensure a Nous login, pick a curated model and return its
/// route selection (the caller persists the `model:` section and can opt into the Tool Gateway).
pub(crate) async fn run_nous_portal(
    root: &Path,
    server: &NousLoginOptions,
    console: &mut Console<'_>,
) -> Result<Option<Selection>> {
    if !nous_logged_in(root) {
        console.line("Not logged into Nous Portal. Starting login...");
        if !login_nous(root, server, console).await? {
            return Ok(None);
        }
    }
    let source = crate::profiles::read_config(root)?;
    let merged = doc::merged_config_for_profile(root, &source).unwrap_or(Value::Null);
    let config = ModelConfig::parse_for_profile(root, &source).unwrap_or_default();
    let models = provider_models(root, "nous", &[]).await;
    let Some(Pick::Model(model)) =
        choose_model(console, &models, "", &merged, "nous", root, "nous")
    else {
        return Ok(None);
    };
    let mut selection = Selection {
        provider: "nous".to_owned(),
        model,
        base_url: crate::model_cmd::default_base_url(root, "nous", &config),
        api_mode: None,
        api_key: None,
        reasoning_effort: None,
    };
    normalize_base_url(&mut selection);
    Ok(Some(selection))
}

/// Excluded provider names configured under `model_catalog.excluded_providers`.
pub(crate) fn excluded_providers(merged: &Value) -> HashSet<String> {
    merged
        .get("model_catalog")
        .and_then(|catalog| catalog.get("excluded_providers"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_ascii_lowercase)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a canonical provider is hidden by `excluded_providers` (by slug or alias).
pub(crate) fn provider_excluded(slug: &str, excluded: &HashSet<String>) -> bool {
    if excluded.is_empty() {
        return false;
    }
    if excluded.contains(&slug.to_ascii_lowercase()) {
        return true;
    }
    if catalog::PROVIDER_ALIASES
        .iter()
        .any(|(alias, target)| *target == slug && excluded.contains(&alias.to_ascii_lowercase()))
    {
        return true;
    }
    registry::profile(slug).is_some_and(|profile| {
        profile
            .aliases
            .iter()
            .any(|alias| excluded.contains(&alias.to_ascii_lowercase()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_length_parses_k_commas_and_rejects_garbage() {
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(std::io::Cursor::new(b"".as_slice())),
                Box::new(&mut output),
            );
            assert_eq!(parse_context_length("128k", &mut console), Some(128_000));
            assert_eq!(parse_context_length("128,000", &mut console), Some(128_000));
            assert_eq!(parse_context_length("", &mut console), None);
            assert_eq!(parse_context_length("0", &mut console), None);
            assert_eq!(parse_context_length("nope", &mut console), None);
        }
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Invalid context length: nope"), "{text}");
    }

    #[test]
    fn context_length_feedback_matches_banner_format_and_offline_resolver() {
        assert_eq!(format_context_length(128_000), "128K");
        assert_eq!(format_context_length(1_048_576), "1M");
        assert_eq!(format_context_length(4_000), "4K");
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(std::io::Cursor::new(b"".as_slice())),
                Box::new(&mut output),
            );
            report_context_length_detection(&mut console, "gpt-4o-mini", "https://x.test/v1");
            report_context_length_detection(&mut console, "unknown-model", "https://x.test/v1");
        }
        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains("Context length auto-detected: 128K tokens"),
            "{text}"
        );
        assert!(
            text.contains("Context length: not detected \u{2014} using the default 256K tokens (set model.context_length in config.yaml to override)"),
            "{text}"
        );
    }

    #[test]
    fn provider_names_and_origins_follow_upstream() {
        assert_eq!(
            auto_provider_name("http://localhost:11434/v1"),
            "Local (localhost:11434)"
        );
        assert_eq!(
            auto_provider_name("https://xyz.runpod.io/v1/"),
            "RunPod (xyz.runpod.io)"
        );
        assert_eq!(
            auto_provider_name("https://api.example.com/v1"),
            "Api.example.com"
        );
        assert!(same_base_url_origin(
            "https://api.example.com/v1",
            "https://api.example.com:443/other"
        ));
        assert!(!same_base_url_origin(
            "https://api.example.com/v1",
            "http://api.example.com/v1"
        ));
        assert!(!same_base_url_origin(
            "https://api.example.com/v1",
            "https://other.example.com/v1"
        ));
    }

    #[test]
    fn nous_login_options_forward_flags_and_defaults() {
        let options = NousLoginOptions {
            portal_url: Some("http://portal.test/".into()),
            inference_url: Some("http://inference.test/v1/".into()),
            client_id: Some("client-x".into()),
            scope: Some("scope-y".into()),
            no_browser: true,
            timeout: Some(2.5),
            ca_bundle: Some(" /etc/ssl/custom.pem ".into()),
            insecure: true,
        };
        let (portal, inference) = nous_login_urls(&options);
        assert_eq!(portal, "http://portal.test");
        assert_eq!(inference, "http://inference.test/v1");
        let login = nous_login_options(&options);
        assert_eq!(login.timeout_seconds, 2.5);
        assert_eq!(login.client_id.as_deref(), Some("client-x"));
        assert_eq!(login.scope.as_deref(), Some("scope-y"));
        assert_eq!(login.ca_bundle.as_deref(), Some("/etc/ssl/custom.pem"));
        assert!(login.insecure);
        assert!(!login.open_browser);
        let defaults = nous_login_options(&NousLoginOptions::default());
        assert_eq!(defaults.timeout_seconds, 15.0);
        assert_eq!(defaults.client_id, None);
        assert_eq!(defaults.ca_bundle, None);
        assert!(!defaults.insecure);
    }

    #[test]
    fn custom_api_mode_answers_map_like_upstream() {
        let input = "3\n";
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(std::io::Cursor::new(input.as_bytes())),
                Box::new(&mut output),
            );
            assert_eq!(
                prompt_custom_api_mode("https://example.test/v1", "", &mut console).as_deref(),
                Some("codex_responses")
            );
        }
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Select API compatibility mode:"), "{text}");
        assert!(text.contains("Responses / Codex"), "{text}");
    }

    #[test]
    fn config_aliases_resolve_top_level_and_model_section_entries() {
        let merged = json!({
            "model": {
                "provider": "openrouter",
                "aliases": {
                    "ds": "deepseek/deepseek-v4-flash",
                    "fast": {"model": "gpt-fast", "provider": "openai-api"}
                }
            },
            "model_aliases": {
                "local": {
                    "model": "qwen3",
                    "provider": "custom",
                    "base_url": "http://localhost:8080/v1",
                    "key_env": "LOCAL_KEY"
                }
            }
        });
        let local = resolve_model_alias(&merged, "local", "openrouter").unwrap();
        assert_eq!(local.model, "qwen3");
        assert_eq!(local.base_url, "http://localhost:8080/v1");
        let local_selection = alias_selection(local, "openrouter");
        assert_eq!(local_selection.provider, "custom");
        assert_eq!(local_selection.api_key.as_deref(), Some("${LOCAL_KEY}"));
        let ds = resolve_model_alias(&merged, "DS", "openrouter").unwrap();
        assert_eq!(ds.provider, "deepseek");
        assert_eq!(ds.model, "deepseek-v4-flash");
        let fast = resolve_model_alias(&merged, "fast", "openrouter").unwrap();
        assert_eq!(fast.provider, "openai-api");
        assert_eq!(fast.model, "gpt-fast");
        assert_eq!(model_alias_names(&merged), ["ds", "fast", "local"]);
    }

    #[test]
    fn scripted_console_drives_select_without_global_stdio() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(
            root.join("config.yaml"),
            "custom_providers:\n  - name: Box\n    base_url: https://box.invalid/v1\n    key_env: BOX_KEY\n    model: box-model\n",
        )
        .unwrap();
        std::fs::write(root.join(".env"), "BOX_KEY=sk-box-key\n").unwrap();
        hermes_config::credentials::activate(root);
        let source = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        let merged = doc::merged_config_for_profile(root, &source).unwrap();
        let config = ModelConfig::parse_for_profile(root, &source).unwrap();
        let mut output = Vec::new();
        let selection = {
            let mut console = Console::from_parts(
                Box::new(std::io::Cursor::new(b"box\n1\n".as_slice())),
                Box::new(&mut output),
            );
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime
                .block_on(select(
                    root,
                    &source,
                    &merged,
                    &config,
                    "old",
                    "",
                    &FlowSettings {
                        refresh: false,
                        ask_reasoning: false,
                        nous: NousLoginOptions::default(),
                    },
                    &mut console,
                ))
                .unwrap()
        }
        .expect("selection");
        assert_eq!(selection.provider, "custom");
        assert_eq!(selection.model, "box-model");
        assert_eq!(
            selection.base_url.as_deref(),
            Some("https://box.invalid/v1")
        );
        assert_eq!(selection.api_key.as_deref(), Some("${BOX_KEY}"));
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Select a provider:"), "{text}");
    }

    #[test]
    fn claude_cli_lookup_uses_override_and_path() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("claude");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let bin_text = bin.display().to_string();
        assert_eq!(claude_cli_lookup(Some(&bin_text), None), Some(bin.clone()));
        let dir = temp.path().as_os_str();
        if cfg!(unix) {
            assert_eq!(claude_cli_lookup(None, Some(dir)), Some(bin.clone()));
            assert_eq!(
                claude_cli_lookup(Some("claude"), Some(dir)),
                Some(bin.clone())
            );
        }
        assert_eq!(claude_cli_lookup(Some("/missing/claude"), None), None);
        assert_eq!(
            claude_cli_lookup(None, Some(std::ffi::OsStr::new(""))),
            None
        );
    }

    #[test]
    fn portal_tier_partition_marks_paid_models_unavailable_for_free_accounts() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(!nous_account_is_free_tier(root));
        std::fs::write(
            root.join("auth.json"),
            r#"{"providers":{"nous":{"access_token":"a","account_tier":"anonymous"}}}"#,
        )
        .unwrap();
        assert!(nous_account_is_free_tier(root));
        let pricing = json!({
            "free-model": {"input": "free", "output": "free", "free": true},
            "paid-model": {"input": "$1.00", "output": "$2.00", "free": false}
        });
        let models = vec!["free-model".to_owned(), "paid-model".to_owned()];
        let (free_selectable, free_unavailable) =
            picker::partition_models_by_tier(&models, &pricing, true);
        assert_eq!(free_selectable, ["free-model"]);
        assert_eq!(free_unavailable, ["paid-model"]);
        let priced_only = json!({"free-model": pricing["free-model"].clone()});
        let (selectable, unavailable) =
            picker::partition_models_by_tier(&models, &priced_only, true);
        assert_eq!(selectable, ["free-model"]);
        assert_eq!(unavailable, ["paid-model"]);
        let (selectable, unavailable) = picker::partition_models_by_tier(&models, &json!({}), true);
        assert_eq!(selectable, models);
        assert!(unavailable.is_empty());
        let (selectable, unavailable) = picker::partition_models_by_tier(&models, &pricing, false);
        assert_eq!(selectable, models);
        assert!(unavailable.is_empty());
        let menu = picker::render_numbered_menu_with_pricing_and_unavailable(
            &free_selectable,
            "",
            "Select default model:",
            Some(&pricing),
            &free_unavailable,
            "https://portal.example/",
            "",
        );
        assert!(menu.contains("free-model"), "{menu}");
        assert!(
            menu.contains(
                "Unavailable models (requires paid tier \u{2014} upgrade at https://portal.example)"
            ),
            "{menu}"
        );
        assert!(menu.contains("      paid-model  $1.00  $2.00"), "{menu}");
        assert!(!menu.contains(". paid-model"), "{menu}");
    }

    #[test]
    fn excluded_providers_match_slug_and_alias() {
        let excluded = excluded_providers(&json!({
            "model_catalog": {"excluded_providers": ["OpenRouter", "or", "deepseek-chat"]}
        }));
        assert!(provider_excluded("openrouter", &excluded));
        assert!(provider_excluded("deepseek", &excluded));
        assert!(!provider_excluded("anthropic", &excluded));
    }

    #[test]
    fn interactive_provider_models_reads_cached_policy_allowlist_from_disk_mirror() {
        use hermes_providers::pricing::PricingEntry;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let base = "https://nous-interactive-mirror.example/v1";
        // Unpadded base64url of `{"policy_present":true}`.
        let token = "h.eyJwb2xpY3lfcHJlc2VudCI6dHJ1ZX0.s";
        let key = token;
        std::fs::write(
            root.join(".env"),
            format!("NOUS_API_KEY={key}\nNOUS_INFERENCE_BASE_URL={base}\n"),
        )
        .unwrap();
        std::fs::write(
            root.join("auth.json"),
            json!({
                "version": 1,
                "providers": {"nous": {"access_token": token}}
            })
            .to_string(),
        )
        .unwrap();
        let scope = hermes_providers::live_pricing::pricing_cache_scope("nous", base, key).unwrap();
        let rows = std::collections::BTreeMap::from([(
            "openai/gpt-6.2-sol".to_owned(),
            PricingEntry {
                prompt: "0.000003".to_owned(),
                completion: "0.000015".to_owned(),
                ..PricingEntry::default()
            },
        )]);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        assert!(hermes_providers::pricing_mirror::store_catalog(
            root,
            &scope,
            key,
            &rows,
            None,
            now,
            Some(300.0),
        ));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let models = runtime.block_on(provider_models(root, "nous", &[]));
        assert_eq!(models, vec!["openai/gpt-6.2-sol".to_owned()]);
    }
}

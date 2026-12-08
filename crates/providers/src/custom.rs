//! Named custom providers (`providers:` / `custom_providers:` config entries) as a model route.
//!
//! Mirrors upstream `runtime_provider_custom._get_named_custom_provider` and
//! `auxiliary_client._resolve_named_custom_branch`: an explicit base URL or key composes over the
//! entry's, the entry's own `api_key` / `key_env` supplies the credential (a placeholder inline
//! key never hides `key_env`), and a route with no resolvable credential carries upstream's
//! `no-key-required` placeholder with a warning. Credentials resolve through
//! `credentials::secret` (the selected profile's `.env`, then the process environment).
//! A configured `key_cmd` is never run: the port has no command token source.

use anyhow::Result;
use hermes_config::model::ModelConfig;
use hermes_config::providers::{CustomProvider, CustomProviders};

use crate::api_mode::ApiMode;
use crate::model::ChatModel;
use hermes_config::credentials;

/// The credential upstream sends when a named custom provider declares none.
const PLACEHOLDER_KEY: &str = "no-key-required";

const PLACEHOLDER_SECRETS: [&str; 11] = [
    "*",
    "**",
    "***",
    "changeme",
    "your_api_key",
    "your_api_key_here",
    "your-api-key",
    "placeholder",
    "example",
    "dummy",
    "null",
];

/// A resolved custom-provider route.
#[derive(Debug)]
pub struct Route {
    pub provider: String,
    pub base_url: String,
    pub model: Option<String>,
    pub mode: ApiMode,
    pub key: String,
    pub headers: Vec<(String, String)>,
    /// The `credential_pool` key whose entries may stand in for `key`.
    pub pool_key: String,
}

/// `has_usable_secret`: not blank, at least four characters, and not a shipped placeholder.
fn usable_secret(value: &str) -> bool {
    let cleaned = value.trim();
    let lowered = cleaned.to_ascii_lowercase();
    let squeezed: String = lowered
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_'))
        .collect();
    let placeholder_prefix = ["sk-", "ghp_", "hf_"].iter().any(|prefix| {
        lowered
            .strip_prefix(prefix)
            .is_some_and(|tail| !tail.is_empty() && tail.chars().all(|c| c == 'x'))
    });
    cleaned.len() >= 4
        && lowered != "none"
        && !PLACEHOLDER_SECRETS.contains(&lowered.as_str())
        && !(lowered.starts_with("your_") && lowered.ends_with("_here"))
        && !placeholder_prefix
        && !(squeezed.chars().all(|c| c == 'x'))
}

/// The entry `name` selects, if any. Built-in names defer to the built-in unless a keyed
/// `providers:` entry spells the name.
pub fn find<'a>(providers: &'a CustomProviders, name: &str) -> Option<&'a CustomProvider> {
    let builtin = crate::registry::is_builtin_name(&hermes_config::providers::normalize_name(name));
    if providers.legacy_is_mapping {
        eprintln!(
            "Warning: custom_providers in config.yaml is a dict, not a list. Each entry must be prefixed with '-' in YAML. Run 'hermes doctor' for details."
        );
    }
    providers.find(name, builtin)
}

/// The entry's own credential: inline `api_key`, then `key_env` (which wins over an unusable
/// inline value), else the placeholder.
fn entry_key(entry: &CustomProvider) -> String {
    let mut key = entry.api_key.clone().unwrap_or_default();
    if let Some(variable) = &entry.key_env
        && !usable_secret(&key)
    {
        match credentials::secret(variable) {
            Some(value) => key = value,
            None => eprintln!(
                "Warning: custom provider '{}': key_env {variable} is set but the variable is empty/unset - unless another credential is configured for it, the request carries the placeholder {PLACEHOLDER_KEY} and the endpoint will reject it",
                entry.name
            ),
        }
    }
    if key.is_empty() {
        eprintln!(
            "Warning: resolve_provider_client: named custom provider '{}' has no resolvable api_key; request will be sent with placeholder {PLACEHOLDER_KEY} and will 401 on auth-required endpoints",
            entry.name
        );
        return PLACEHOLDER_KEY.to_owned();
    }
    key
}

/// Resolve `entry` into a route. `explicit_*` values come from the caller (a CLI flag or an
/// `auxiliary.<task>` setting) and win over the entry's own.
pub fn route(
    entry: &CustomProvider,
    explicit_base_url: Option<&str>,
    explicit_key: Option<String>,
    explicit_mode: Option<ApiMode>,
    explicit_mode_text: Option<&str>,
) -> Route {
    let base_url = explicit_base_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .unwrap_or(&entry.base_url)
        .trim_end_matches('/')
        .to_owned();
    let key = explicit_key
        .filter(|key| !key.trim().is_empty())
        .unwrap_or_else(|| entry_key(entry));
    // An unrecognised `api_mode` is ignored, like upstream's `_parse_api_mode`, so the URL decides.
    let configured =
        |text: Option<&str>| text.and_then(|text| ApiMode::configured(Some(text)).ok());
    let mode = explicit_mode
        .or_else(|| configured(explicit_mode_text))
        .or_else(|| configured(entry.api_mode.as_deref()))
        .unwrap_or_else(|| ApiMode::infer_from_url(&base_url));
    Route {
        provider: entry.name.clone(),
        base_url,
        model: entry.model.clone(),
        mode,
        key,
        headers: entry.extra_headers.clone(),
        pool_key: crate::pool::custom_pool_key(&entry.name, entry.provider_key.as_deref()),
    }
}

/// The route `model.provider` names when it selects a custom entry, with the caller's explicit
/// `--base-url` and `--api-mode` composed over it. Anything else (unset, `auto`, a built-in or
/// an unknown name) leaves the plain `model.base_url` route in charge.
pub fn main_route(
    config: &ModelConfig,
    explicit_base_url: Option<&str>,
    explicit_mode: Option<ApiMode>,
) -> Option<Route> {
    let entry = find(&config.custom_providers, config.provider.as_deref()?)?;
    Some(route(entry, explicit_base_url, None, explicit_mode, None))
}

/// The credential upstream sends to a no-auth LM Studio server (`auth_constants.py`).
const LMSTUDIO_NOAUTH_PLACEHOLDER: &str = "dummy-lm-api-key";

/// The endpoint a built-in route uses: the provider's base-URL variable, else its default.
fn route_base_url(profile: &crate::registry::ProviderProfile) -> String {
    let url = profile
        .route_base_url_env
        .and_then(credentials::secret)
        .map(|url| url.trim_end_matches('/').to_owned())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| profile.base_url.to_owned());
    if profile.name == "lmstudio" {
        crate::registry::normalize_lmstudio_base_url(&url)
    } else {
        url
    }
}

/// The route a built-in `--provider` slug or alias selects: the provider's public endpoint and
/// the key its standard variable resolves to (`OPENROUTER_BASE_URL` overrides the endpoint).
/// `Ok(None)` when the name is not a built-in; an error when its credential is missing.
pub fn builtin_route(name: &str) -> Result<Option<Route>, String> {
    // Upstream's alias table for the built-in direct providers: `hermes_cli.providers`
    // (`openai` is a legacy alias of `openrouter`) and `auth._PROVIDER_ALIASES` (`claude`).
    let normalized = hermes_config::providers::normalize_name(name);
    let Some(profile) = crate::registry::route_profile(&normalized) else {
        return Ok(None);
    };
    let canonical = profile.name;
    let mut variables = vec![profile.key_env];
    variables.extend(crate::registry::credential_envs(profile).iter().copied());
    let found = variables
        .iter()
        .find_map(|variable| credentials::secret(variable).filter(|key| usable_secret(key)));
    let key = match found {
        Some(key) => key,
        // Upstream `resolve_api_key_provider_credentials`: no-auth LM Studio gets a placeholder.
        None if !crate::registry::requires_credential(profile) => {
            LMSTUDIO_NOAUTH_PLACEHOLDER.to_owned()
        }
        None => {
            return Err(format!(
                "No credentials found for provider '{canonical}'. Set {}.",
                variables.join(" or ")
            ));
        }
    };
    let base_url = route_base_url(profile);
    let mode = crate::registry::declared_api_mode(profile)
        .unwrap_or_else(|| ApiMode::infer_from_url(&base_url));
    Ok(Some(Route {
        provider: canonical.to_owned(),
        base_url,
        model: None,
        mode,
        key,
        headers: Vec::new(),
        pool_key: canonical.to_owned(),
    }))
}

/// [`builtin_route`], except that a provider whose pool in `profile_root` holds credentials needs
/// no key variable: the pool supplies the key when the client is built.
pub fn builtin_route_pooled(
    name: &str,
    profile_root: &std::path::Path,
) -> Result<Option<Route>, String> {
    match builtin_route(name) {
        Err(error) => {
            let normalized = hermes_config::providers::normalize_name(name);
            let Some(profile) = crate::registry::route_profile(&normalized) else {
                return Err(error);
            };
            let pooled = crate::pool::Pool::load(
                profile_root,
                profile.name,
                crate::pool::Strategy::FillFirst,
            )
            .is_ok_and(|pool| pool.peek(crate::pool::now()).is_some());
            if !pooled {
                return Err(error);
            }
            let base_url = route_base_url(profile);
            let mode = crate::registry::declared_api_mode(profile)
                .unwrap_or_else(|| ApiMode::infer_from_url(&base_url));
            Ok(Some(Route {
                provider: profile.name.to_owned(),
                mode,
                base_url,
                model: None,
                key: String::new(),
                headers: Vec::new(),
                pool_key: profile.name.to_owned(),
            }))
        }
        found => found,
    }
}

pub use crate::registry::Build;

/// The client for `args.mode`, shared by startup and the interactive `/model` switch.
pub fn build(args: Build<'_>) -> Result<ChatModel> {
    crate::registry::transport(args.mode).build(args)
}

/// Give `model` the route's credential and `extra_headers`.
pub fn finish(model: ChatModel, route: &Route) -> Result<ChatModel> {
    let transport = crate::registry::transport(route.mode);
    let model = transport.with_key(model, route.key.clone())?;
    transport.with_headers(model, &route.headers)
}

#[cfg(test)]
mod tests {
    use super::{builtin_route, usable_secret};

    #[test]
    fn lmstudio_route_needs_no_api_key() {
        let route = builtin_route("lm-studio").unwrap().expect("built-in");
        assert_eq!(route.provider, "lmstudio");
        assert!(!route.key.is_empty());
        assert!(route.base_url.ends_with("/v1"));
        assert_eq!(route.mode, crate::api_mode::ApiMode::ChatCompletions);
    }

    #[test]
    fn rejects_blank_short_and_placeholder_secrets() {
        for bad in [
            "",
            "abc",
            "changeme",
            "None",
            "sk-xxxx",
            "your_key_here",
            "xxxx-xxxx",
        ] {
            assert!(!usable_secret(bad), "{bad}");
        }
        assert!(usable_secret("sk-live-abc123"));
    }
}

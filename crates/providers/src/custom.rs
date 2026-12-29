//! Named custom providers (`providers:` / `custom_providers:` config entries) as a model route.
//!
//! Mirrors upstream `runtime_provider_custom._get_named_custom_provider` and
//! `auxiliary_client._resolve_named_custom_branch`: an explicit base URL or key composes over the
//! entry's, the entry's own `api_key` / `key_env` supplies the credential (a placeholder inline
//! key never hides `key_env`), and a route with no resolvable credential carries upstream's
//! `no-key-required` placeholder with a warning. Credentials resolve through
//! `credentials::secret` (the selected profile's `.env`, then the process environment).
//! `key_cmd` runs a per-request token source, entry `extra_body` merges into every request
//! body, TLS settings configure the HTTP client, and `session_affinity_header` carries the
//! normalized conversation key.

use std::sync::{Arc, OnceLock};

use anyhow::Result;
use hermes_config::model::ModelConfig;
use hermes_config::providers::{CustomProvider, CustomProviders};

use crate::api_mode::ApiMode;
use crate::key_cmd::{CommandTokenSource, build_command_token_provider};
use crate::model::ChatModel;
use crate::tls::TlsConfig;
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
#[derive(Clone, Debug)]
pub struct Route {
    pub provider: String,
    pub base_url: String,
    pub model: Option<String>,
    pub mode: ApiMode,
    pub key: String,
    /// A `key_cmd` token source, which supplies the bearer per request.
    pub key_source: Option<Arc<CommandTokenSource>>,
    pub headers: Vec<(String, String)>,
    pub extra_body: Option<serde_json::Value>,
    pub tls: TlsConfig,
    pub session_affinity_header: Option<String>,
    /// The normalized conversation affinity key when a session id is bound.
    pub affinity_key: Option<String>,
    /// The `credential_pool` key whose entries may stand in for `key`.
    pub pool_key: String,
}

impl Route {
    /// Bind the conversation session id used by `session_affinity_header` (cron session ids
    /// collapse to the stable job scope, as upstream's `_cache_scope_from_session_id`).
    #[must_use]
    pub fn with_session_id(mut self, session_id: Option<&str>) -> Self {
        if self.session_affinity_header.is_some()
            && let Some(scope) = session_id.map(affinity_key_from_session)
            && !scope.is_empty()
        {
            self.affinity_key = Some(scope);
        }
        self
    }

    fn effective_headers(&self) -> Vec<(String, String)> {
        let mut headers = Vec::with_capacity(self.headers.len() + 1);
        if let (Some(name), Some(key)) = (&self.session_affinity_header, &self.affinity_key) {
            let present = self
                .headers
                .iter()
                .any(|(existing, _)| existing.eq_ignore_ascii_case(name));
            if !present {
                headers.push((name.clone(), key.clone()));
            }
        }
        headers.extend(self.headers.iter().cloned());
        headers
    }
}

/// Normalize a physical session id into a stable logical affinity key.
pub fn affinity_key_from_session(session_id: &str) -> String {
    static CRON: OnceLock<regex::Regex> = OnceLock::new();
    let cron = CRON
        .get_or_init(|| regex::Regex::new(r"^(cron_.+)_\d{8}_\d{6}$").expect("cron session regex"));
    let sid = session_id.trim();
    cron.captures(sid)
        .and_then(|captures| captures.get(1))
        .map_or_else(|| sid.to_owned(), |scope| scope.as_str().to_owned())
}

/// `has_usable_secret`: not blank, at least four characters, and not a shipped placeholder.
pub(crate) fn usable_secret(value: &str) -> bool {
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
/// inline value), then `key_cmd` (which beats static credentials with a per-request token
/// source), else the placeholder.
fn entry_key(entry: &CustomProvider) -> (String, Option<Arc<CommandTokenSource>>) {
    let mut key = entry.api_key.clone().unwrap_or_default();
    let mut unset_key_env = None;
    if let Some(variable) = &entry.key_env
        && !usable_secret(&key)
    {
        match credentials::secret(variable) {
            Some(value) => key = value,
            None => unset_key_env = Some(variable.clone()),
        }
    }
    if let Some(command) = entry
        .key_cmd
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        && let Some(source) = build_command_token_provider(command, &entry.name)
    {
        return (String::new(), Some(source));
    }
    if let Some(variable) = unset_key_env {
        eprintln!(
            "Warning: custom provider '{}': key_env {variable} is set but the variable is empty/unset - unless another credential is configured for it, the request carries the placeholder {PLACEHOLDER_KEY} and the endpoint will reject it",
            entry.name
        );
    }
    if key.is_empty() {
        eprintln!(
            "Warning: resolve_provider_client: named custom provider '{}' has no resolvable api_key; request will be sent with placeholder {PLACEHOLDER_KEY} and will 401 on auth-required endpoints",
            entry.name
        );
        return (PLACEHOLDER_KEY.to_owned(), None);
    }
    (key, None)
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
    let (key, key_source) = match explicit_key.filter(|key| !key.trim().is_empty()) {
        Some(key) => (key, None),
        None => entry_key(entry),
    };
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
        key_source,
        headers: entry.extra_headers.clone(),
        extra_body: entry.extra_body.clone(),
        tls: TlsConfig::from_provider(entry.ssl_ca_cert.as_deref(), entry.ssl_verify.as_ref()),
        session_affinity_header: entry.session_affinity_header.clone(),
        affinity_key: None,
        pool_key: crate::pool::custom_pool_key(&entry.name, entry.provider_key.as_deref()),
    }
}

fn plugin_route(
    profile: crate::registry::PluginProviderProfile,
    config: &ModelConfig,
    explicit_base_url: Option<&str>,
    explicit_mode: Option<ApiMode>,
) -> Route {
    let base_url = explicit_base_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .unwrap_or(&profile.base_url)
        .trim_end_matches('/')
        .to_owned();
    let mode = explicit_mode
        .or_else(|| {
            profile
                .api_mode
                .as_deref()
                .and_then(|value| ApiMode::configured(Some(value)).ok())
        })
        .unwrap_or_else(|| ApiMode::infer_from_url(&base_url));
    let key = profile
        .key_env
        .as_deref()
        .and_then(credentials::secret)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            eprintln!(
                "Warning: plugin provider '{}' has no resolvable credential{}; request will be sent with placeholder {PLACEHOLDER_KEY}",
                profile.name,
                profile
                    .key_env
                    .as_deref()
                    .map(|env| format!(" ({env})"))
                    .unwrap_or_default()
            );
            PLACEHOLDER_KEY.to_owned()
        });
    Route {
        provider: profile.name.clone(),
        base_url,
        model: profile.model.or_else(|| config.model.clone()),
        mode,
        key,
        key_source: None,
        headers: Vec::new(),
        extra_body: None,
        tls: TlsConfig::from_provider(None, None),
        session_affinity_header: None,
        affinity_key: None,
        pool_key: crate::pool::custom_pool_key(&profile.name, None),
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
    if let Some(entry) = find(&config.custom_providers, config.provider.as_deref()?) {
        return Some(route(entry, explicit_base_url, None, explicit_mode, None));
    }
    let provider = config.provider.as_deref()?.trim();
    if provider.is_empty() || provider.eq_ignore_ascii_case("auto") {
        return None;
    }
    let normalized = hermes_config::providers::normalize_name(provider);
    if let Some(plugin) = crate::registry::plugin_profile(&normalized) {
        return Some(plugin_route(
            plugin,
            config,
            explicit_base_url,
            explicit_mode,
        ));
    }
    let profile = crate::registry::route_profile(&normalized)?;
    if !matches!(
        profile.name,
        "bedrock" | "gemini" | "vertex" | "azure-foundry"
    ) {
        return None;
    }
    let base_url = explicit_base_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| url.to_owned())
        .or_else(|| {
            config
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| match profile.name {
            "bedrock" => Some(crate::native::resolve_bedrock_base_url(
                None,
                &config.native,
            )),
            "gemini" | "vertex" => Some(crate::native::resolve_gemini_route_base_url(
                Some(profile.name),
                None,
                &config.native,
            )),
            "azure-foundry" => credentials::secret("AZURE_FOUNDRY_BASE_URL")
                .map(|url| url.trim_end_matches('/').to_owned())
                .filter(|url| !url.is_empty()),
            _ => None,
        })?;
    if profile.name == "azure-foundry" && base_url.trim().is_empty() {
        return None;
    }
    let mode = explicit_mode
        .or_else(|| {
            ApiMode::resolve_for(
                Some(profile.name),
                None,
                config.api_mode.as_deref(),
                &base_url,
                config.model.as_deref(),
            )
            .ok()
        })
        .unwrap_or_else(|| {
            crate::registry::declared_api_mode(profile)
                .unwrap_or_else(|| ApiMode::infer_from_url(&base_url))
        });
    let key = match profile.name {
        "bedrock" => match crate::native::resolve_aws_auth(&config.native, None, &base_url) {
            Ok(crate::native::AwsAuth::Bearer(token)) => token,
            Ok(crate::native::AwsAuth::SigV4 { .. }) => "aws-sdk".to_owned(),
            Err(_) => "aws-sdk".to_owned(),
        },
        "gemini" | "vertex" => {
            crate::native::gemini_route_key(Some(profile.name), &base_url, &config.native)
        }
        "azure-foundry" => azure_foundry_key(config),
        _ => String::new(),
    };
    let model = config.model.clone().or_else(|| {
        (profile.name == "azure-foundry")
            .then(|| config.native.deployment.clone())
            .flatten()
    });
    Some(Route {
        provider: profile.name.to_owned(),
        base_url: base_url.trim_end_matches('/').to_owned(),
        model,
        mode,
        key,
        key_source: None,
        headers: Vec::new(),
        extra_body: None,
        tls: TlsConfig::default(),
        session_affinity_header: None,
        affinity_key: None,
        pool_key: profile.name.to_owned(),
    })
}

fn azure_foundry_key(config: &ModelConfig) -> String {
    let native = &config.native;
    let explicit = native
        .api_key
        .clone()
        .or_else(|| native.key_env.as_deref().and_then(credentials::secret));
    if crate::native::azure_uses_bearer_auth(native) {
        explicit
            .or_else(|| credentials::secret("AZURE_FOUNDRY_ACCESS_TOKEN"))
            .or_else(|| credentials::secret("AZURE_ACCESS_TOKEN"))
            .unwrap_or_default()
    } else {
        explicit
            .or_else(|| credentials::secret("AZURE_FOUNDRY_API_KEY"))
            .unwrap_or_default()
    }
}

/// The credential upstream sends to a no-auth LM Studio server (`auth_constants.py`).
pub const LMSTUDIO_NOAUTH_PLACEHOLDER: &str = "dummy-lm-api-key";

/// The endpoint a built-in route uses: the provider's credential-derived runtime base URL
/// (Kimi Code keys, LM Studio normalization, Actual `/v1`, cached Z.AI detection), then its
/// base-URL variable, else its default.
fn route_base_url(profile: &crate::registry::ProviderProfile, api_key: Option<&str>) -> String {
    if profile.name == "bedrock" {
        return crate::native::resolve_bedrock_base_url(
            None,
            &hermes_config::model::NativeConfig::default(),
        );
    }
    if matches!(profile.name, "gemini" | "vertex") {
        return crate::native::resolve_gemini_route_base_url(
            Some(profile.name),
            None,
            &hermes_config::model::NativeConfig::default(),
        );
    }
    let env_url = profile
        .route_base_url_env
        .or(profile.aux_base_url_env)
        .and_then(credentials::secret)
        .unwrap_or_default();
    crate::route_settings::runtime_base_url(
        Some(profile.name),
        api_key.unwrap_or(""),
        profile.base_url,
        &env_url,
    )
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
    let base_url = route_base_url(profile, found.as_deref());
    if canonical == "azure-foundry" && base_url.trim().is_empty() {
        return Err(
            "Azure Foundry requires a base URL. Set model.base_url or AZURE_FOUNDRY_BASE_URL."
                .to_owned(),
        );
    }
    let key = if canonical == "bedrock" {
        match crate::native::resolve_aws_auth(
            &hermes_config::model::NativeConfig::default(),
            found.as_deref(),
            &base_url,
        ) {
            Ok(crate::native::AwsAuth::Bearer(token)) => token,
            Ok(crate::native::AwsAuth::SigV4 { .. }) => "aws-sdk".to_owned(),
            Err(message) => return Err(message),
        }
    } else if canonical == "azure-foundry" {
        found
            .or_else(|| credentials::secret("AZURE_FOUNDRY_ACCESS_TOKEN"))
            .or_else(|| credentials::secret("AZURE_ACCESS_TOKEN"))
            .unwrap_or_default()
    } else if matches!(canonical, "gemini" | "vertex") {
        if let Some(key) = found {
            key
        } else {
            let route_key = crate::native::gemini_route_key(
                Some(canonical),
                &base_url,
                &hermes_config::model::NativeConfig::default(),
            );
            if route_key.is_empty() {
                return Err(format!(
                    "No credentials found for provider '{canonical}'. Set {}.",
                    variables.join(" or ")
                ));
            }
            route_key
        }
    } else {
        match found {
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
        }
    };
    let mode = crate::registry::declared_api_mode(profile)
        .unwrap_or_else(|| ApiMode::infer_from_url(&base_url));
    Ok(Some(Route {
        provider: canonical.to_owned(),
        base_url,
        model: None,
        mode,
        key,
        key_source: None,
        headers: Vec::new(),
        extra_body: None,
        tls: TlsConfig::default(),
        session_affinity_header: None,
        affinity_key: None,
        pool_key: canonical.to_owned(),
    }))
}

/// Canonical OAuth provider id for a configured `model.provider` spelling, if it names one of
/// the stored-login providers.
pub fn oauth_provider_id(provider: &str) -> Option<&'static str> {
    let normalized = hermes_config::providers::normalize_name(provider);
    match normalized.as_str() {
        "nous" | "nous-portal" | "nousresearch" => Some("nous"),
        "openai-codex" | "openai_codex" | "codex" | "chatgpt" | "chatgpt-codex" => {
            Some("openai-codex")
        }
        "xai-oauth" | "grok-oauth" | "x-ai-oauth" | "xai-grok-oauth" => Some("xai-oauth"),
        "minimax-oauth" | "minimax_oauth" | "minimax-portal" | "minimax-global" => {
            Some("minimax-oauth")
        }
        "qwen-oauth" | "qwen_oauth" | "qwen-cli" | "qwen-portal" => Some("qwen-oauth"),
        _ => crate::registry::route_profile(&normalized)
            .map(|profile| profile.name)
            .filter(|name| {
                matches!(
                    *name,
                    "nous" | "openai-codex" | "xai-oauth" | "minimax-oauth" | "qwen-oauth"
                )
            }),
    }
}

fn oauth_provider_base_url(canonical: &str, stored: Option<&str>) -> Option<String> {
    let env = match canonical {
        "nous" => credentials::secret("NOUS_INFERENCE_BASE_URL"),
        "openai-codex" => credentials::secret("HERMES_CODEX_BASE_URL"),
        "xai-oauth" => credentials::secret("HERMES_XAI_BASE_URL")
            .or_else(|| credentials::secret("XAI_BASE_URL")),
        "minimax-oauth" => credentials::secret("HERMES_MINIMAX_BASE_URL"),
        "qwen-oauth" => credentials::secret("HERMES_QWEN_BASE_URL"),
        _ => None,
    };
    let default = match canonical {
        "nous" => Some(crate::oauth::DEFAULT_NOUS_INFERENCE_URL.to_owned()),
        "openai-codex" => Some(crate::oauth::codex::base_url()),
        "xai-oauth" => Some(crate::oauth::xai::DEFAULT_BASE_URL.to_owned()),
        "minimax-oauth" => Some(crate::oauth::minimax::GLOBAL_INFERENCE.to_owned()),
        "qwen-oauth" => Some(crate::oauth::qwen::base_url()),
        _ => None,
    }
    .or_else(|| crate::registry::profile(canonical).map(|profile| profile.base_url.to_owned()));
    let raw = env
        .or_else(|| {
            stored
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_owned)
        })
        .or(default)?;
    if canonical == "xai-oauth" {
        Some(crate::oauth::xai::validate_inference_base_url(
            &raw,
            crate::oauth::xai::DEFAULT_BASE_URL,
        ))
    } else {
        let trimmed = raw.trim_end_matches('/');
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }
}

/// A main model route for a stored OAuth login (`nous`, `openai-codex`, `xai-oauth`,
/// `minimax-oauth`, `qwen-oauth`): the configured provider's endpoint, stored inference URL or
/// provider default, paired with the credential pool/singleton keys the caller attaches.
pub fn oauth_main_route(
    profile_root: Option<&std::path::Path>,
    config: &ModelConfig,
    explicit_base_url: Option<&str>,
    explicit_mode: Option<ApiMode>,
) -> Option<Route> {
    let provider = config.provider.as_deref()?.trim();
    if provider.is_empty() || provider.eq_ignore_ascii_case("auto") {
        return None;
    }
    let canonical = oauth_provider_id(provider)?;
    let stored_base = profile_root.and_then(|root| crate::oauth::stored_base_url(root, canonical));
    let base_url = explicit_base_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| url.trim_end_matches('/').to_owned())
        .or_else(|| {
            config
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(|url| url.trim_end_matches('/').to_owned())
        })
        .or_else(|| oauth_provider_base_url(canonical, stored_base.as_deref()))?;
    let mode = explicit_mode
        .or_else(|| {
            config
                .api_mode
                .as_deref()
                .and_then(|text| ApiMode::configured(Some(text)).ok())
        })
        .unwrap_or_else(|| match canonical {
            "openai-codex" | "xai-oauth" => ApiMode::CodexResponses,
            "minimax-oauth" => ApiMode::AnthropicMessages,
            _ => ApiMode::infer_from_url(&base_url),
        });
    Some(Route {
        provider: canonical.to_owned(),
        base_url,
        model: config.model.clone(),
        mode,
        key: String::new(),
        key_source: None,
        headers: Vec::new(),
        extra_body: None,
        tls: TlsConfig::default(),
        session_affinity_header: None,
        affinity_key: None,
        pool_key: canonical.to_owned(),
    })
}

/// [`main_route`] plus the stored-OAuth-provider route fallback, used by chat/gateway/cron/RPC
/// builders when config names an OAuth provider without an explicit base URL.
pub fn main_route_for_profile(
    profile_root: Option<&std::path::Path>,
    config: &ModelConfig,
    explicit_base_url: Option<&str>,
    explicit_mode: Option<ApiMode>,
) -> Option<Route> {
    main_route(config, explicit_base_url, explicit_mode)
        .or_else(|| oauth_main_route(profile_root, config, explicit_base_url, explicit_mode))
}

/// [`builtin_route`], except that a provider whose pool in `profile_root` holds credentials needs
/// no key variable: the pool supplies the key when the client is built.
pub fn builtin_route_pooled(
    name: &str,
    profile_root: &std::path::Path,
) -> Result<Option<Route>, String> {
    if let Some(canonical) = oauth_provider_id(name) {
        let stored = crate::oauth::stored_credential(profile_root, canonical);
        let pooled =
            crate::pool::Pool::load(profile_root, canonical, crate::pool::Strategy::FillFirst)
                .is_ok_and(|pool| pool.peek(crate::pool::now()).is_some());
        if stored.is_some() || pooled {
            let stored_base = crate::oauth::stored_base_url(profile_root, canonical);
            let Some(base_url) = oauth_provider_base_url(canonical, stored_base.as_deref()) else {
                return Ok(None);
            };
            let mode = match canonical {
                "openai-codex" | "xai-oauth" => ApiMode::CodexResponses,
                "minimax-oauth" => ApiMode::AnthropicMessages,
                _ => ApiMode::infer_from_url(&base_url),
            };
            return Ok(Some(Route {
                provider: canonical.to_owned(),
                mode,
                base_url,
                model: None,
                key: String::new(),
                key_source: None,
                headers: Vec::new(),
                extra_body: None,
                tls: TlsConfig::default(),
                session_affinity_header: None,
                affinity_key: None,
                pool_key: canonical.to_owned(),
            }));
        }
    }
    match builtin_route(name) {
        Err(error) => {
            let normalized = hermes_config::providers::normalize_name(name);
            let Some(profile) = crate::registry::route_profile(&normalized) else {
                return Err(error);
            };
            let pool = crate::pool::Pool::load(
                profile_root,
                profile.name,
                crate::pool::Strategy::FillFirst,
            )
            .ok();
            let peeked = pool
                .as_ref()
                .and_then(|pool| pool.peek(crate::pool::now()).cloned());
            let Some(peeked) = peeked else {
                return Err(error);
            };
            let base_url = route_base_url(profile, Some(peeked.runtime_key()));
            let mode = crate::registry::declared_api_mode(profile)
                .unwrap_or_else(|| ApiMode::infer_from_url(&base_url));
            Ok(Some(Route {
                provider: profile.name.to_owned(),
                mode,
                base_url,
                model: None,
                key: String::new(),
                key_source: None,
                headers: Vec::new(),
                extra_body: None,
                tls: TlsConfig::default(),
                session_affinity_header: None,
                affinity_key: None,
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

/// Give `model` the route's credential, `extra_headers`, `extra_body` and TLS settings.
pub fn finish(model: ChatModel, route: &Route) -> Result<ChatModel> {
    let transport = crate::registry::transport(route.mode);
    let model = match &route.key_source {
        Some(source) => transport
            .with_key(model, String::new())?
            .with_key_source(source.clone()),
        None if route.key.is_empty() => model,
        None => transport.with_key(model, route.key.clone())?,
    };
    let headers = route.effective_headers();
    let model = transport.with_headers(model, &headers)?;
    model
        .with_extra_body(route.extra_body.clone())
        .with_tls(&route.tls)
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
    fn route_carries_key_cmd_extra_body_tls_and_session_affinity() {
        let config = hermes_config::model::ModelConfig::parse(
            "providers:\n  box:\n    api: https://box.test/v1\n    api_key: stale-key\n    key_cmd: echo minted-token\n    extra_body: {user: proxy-user}\n    ssl_ca_cert: /tmp/missing-ca.pem\n    ssl_verify: false\n    session_affinity_header: x-litellm-session-id\n",
        )
        .unwrap();
        let entry = super::find(&config.custom_providers, "box").unwrap();
        let route = super::route(entry, None, None, None, None)
            .with_session_id(Some("cron_job_1_20260102_030405"));
        assert!(route.key.is_empty());
        assert_eq!(
            route.key_source.as_ref().unwrap().token().unwrap(),
            "minted-token"
        );
        assert_eq!(
            route.extra_body,
            Some(serde_json::json!({"user": "proxy-user"}))
        );
        assert!(route.tls.insecure);
        assert_eq!(route.tls.ca_bundle.as_deref(), Some("/tmp/missing-ca.pem"));
        assert_eq!(
            route.effective_headers(),
            [("x-litellm-session-id".to_owned(), "cron_job_1".to_owned())]
        );
    }

    #[test]
    fn explicit_route_key_beats_key_cmd_and_keeps_explicit_headers() {
        let config = hermes_config::model::ModelConfig::parse(
            "providers:\n  box:\n    api: https://box.test/v1\n    key_cmd: echo minted-token\n    session_affinity_header: x-session\n    extra_headers: {x-session: pinned, x-team: blue}\n",
        )
        .unwrap();
        let entry = super::find(&config.custom_providers, "box").unwrap();
        let route = super::route(entry, None, Some("explicit-key".into()), None, None)
            .with_session_id(Some("sess-A"));
        assert_eq!(route.key, "explicit-key");
        assert!(route.key_source.is_none());
        let headers = route.effective_headers();
        assert_eq!(
            headers,
            [
                ("x-session".to_owned(), "pinned".to_owned()),
                ("x-team".to_owned(), "blue".to_owned())
            ]
        );
    }

    #[test]
    fn cron_session_ids_collapse_to_the_job_scope() {
        assert_eq!(
            super::affinity_key_from_session("cron_job_123_20260102_030405"),
            "cron_job_123"
        );
        assert_eq!(super::affinity_key_from_session("sess-A"), "sess-A");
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

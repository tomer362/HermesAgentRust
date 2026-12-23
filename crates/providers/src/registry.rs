//! The provider registry seam, modelled on upstream `providers/base.py` + the plugin registry.
//!
//! Two tables drive provider selection, so adding a provider or wire protocol means adding a
//! module and one table entry rather than editing a central `match`:
//!
//! * [`ProviderProfile`] (one module under `profiles/`): a direct provider's name, endpoint,
//!   credential variable and aliases, listed in [`crate::profiles::ALL`].
//! * [`Transport`] (one module under `transports/`): how an [`ApiMode`] builds and authorizes a
//!   wire client, listed in [`crate::transports::ALL`].

use std::sync::{Mutex, OnceLock};

use anyhow::Result;

use crate::api_mode::ApiMode;
use crate::model::ChatModel;

/// A built-in direct provider.
#[derive(Debug)]
pub struct ProviderProfile {
    pub name: &'static str,
    /// The `PROVIDER_REGISTRY` display name (`hermes_cli/auth.py`); `None` for providers upstream
    /// keeps outside that registry.
    pub display_name: Option<&'static str>,
    /// Extra spellings that select this provider as a `--provider` route.
    pub aliases: &'static [&'static str],
    /// When set, a `--provider` route naming this provider resolves to the named profile instead
    /// (upstream treats `openai` as a legacy alias of `openrouter`).
    pub route_as: Option<&'static str>,
    pub base_url: &'static str,
    pub key_env: &'static str,
    /// Variable that overrides `base_url` for an `auxiliary.<task>` route.
    pub aux_base_url_env: Option<&'static str>,
    /// Variable that overrides `base_url` for a `--provider` route.
    pub route_base_url_env: Option<&'static str>,
}

/// How an [`ApiMode`] builds and authorizes its wire client.
pub trait Transport: Sync {
    fn mode(&self) -> ApiMode;

    /// A client with the caller's full configuration.
    fn build(&self, args: Build<'_>) -> Result<ChatModel>;

    /// A plain (non-streaming, uncached) client, as `auxiliary.<task>` routes use.
    fn plain(
        &self,
        base_url: &str,
        model: String,
        definitions: Vec<serde_json::Value>,
        system_prompt: Option<String>,
    ) -> Result<ChatModel>;

    fn with_key(&self, model: ChatModel, key: String) -> Result<ChatModel>;

    fn with_headers(&self, model: ChatModel, headers: &[(String, String)]) -> Result<ChatModel>;
}

/// What [`Transport::build`] needs to construct a wire client for a route.
pub struct Build<'a> {
    pub base_url: &'a str,
    pub model: String,
    pub mode: ApiMode,
    pub stream: bool,
    pub definitions: Vec<serde_json::Value>,
    pub system_prompt: Option<String>,
    /// Stable system prefix (`build_system_prompt_parts()["stable"]`) for an early breakpoint.
    pub static_system_prefix: Option<String>,
    /// The prompt built once per session, before any API-time ephemeral tail.
    pub session_system_prompt: Option<String>,
    /// Configured/inferred provider name for route TTL overrides and ceilings.
    pub provider: Option<&'a str>,
    /// Session source label (`cli`, `cron`, `api_server`, `oneshot`, ...) for `auto` tier choice.
    pub session_source: Option<&'a str>,
    /// Custom-provider entries for per-model `prompt_caching` capabilities.
    pub custom_providers: Option<&'a hermes_config::providers::CustomProviders>,
    pub cache_ttl: hermes_config::model::CacheTtl,
    pub route_ttl_ceilings: &'a hermes_config::model::CacheTtlCeilings,
    pub reasoning: Option<hermes_config::model::ReasoningConfig>,
}

/// The transport that speaks `mode`.
pub fn transport(mode: ApiMode) -> &'static dyn Transport {
    crate::transports::ALL
        .iter()
        .copied()
        .find(|transport| transport.mode() == mode)
        .expect("every ApiMode has a registered transport")
}

/// The built-in provider spelled exactly `name`.
pub fn profile(name: &str) -> Option<&'static ProviderProfile> {
    crate::profiles::ALL
        .iter()
        .copied()
        .find(|profile| profile.name == name)
}

/// A data-only model provider profile registered by a plugin host (`ctx.register_provider`).
/// Plugin profiles never shadow built-ins; they are consulted after configured `custom_providers`
/// and before native route fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginProviderProfile {
    pub owner: String,
    pub name: String,
    pub base_url: String,
    pub key_env: Option<String>,
    pub aliases: Vec<String>,
    pub api_mode: Option<String>,
    pub display_name: Option<String>,
    pub model: Option<String>,
}

fn plugin_profile_store() -> &'static Mutex<Vec<PluginProviderProfile>> {
    static STORE: OnceLock<Mutex<Vec<PluginProviderProfile>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(Vec::new()))
}

fn valid_plugin_provider_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

fn valid_plugin_env(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Replace `owner`'s registered plugin provider profiles. Fail-closed: invalid fields, built-in
/// name/alias collisions and collisions with another owner's plugin profiles reject the whole
/// batch without mutating the registry.
pub fn register_plugin_profiles(
    owner: &str,
    profiles: Vec<PluginProviderProfile>,
) -> Result<(), String> {
    let owner = owner.trim();
    if owner.is_empty() {
        return Err("plugin provider owner must not be empty".to_owned());
    }
    let mut normalized = Vec::new();
    for profile in profiles {
        let name = profile.name.trim().to_ascii_lowercase();
        if !valid_plugin_provider_name(&name) {
            return Err(format!("invalid plugin provider name {:?}", profile.name));
        }
        if is_builtin_name(&name)
            || crate::profiles::ALL
                .iter()
                .any(|builtin| builtin.aliases.contains(&name.as_str()))
        {
            return Err(format!(
                "plugin provider '{name}' collides with a built-in provider"
            ));
        }
        let base_url = profile.base_url.trim().trim_end_matches('/').to_owned();
        if !(base_url.starts_with("https://") || base_url.starts_with("http://"))
            || base_url.len() > 2048
        {
            return Err(format!(
                "plugin provider '{name}' base_url must be an http(s) URL"
            ));
        }
        let key_env = profile
            .key_env
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if let Some(env) = &key_env
            && !valid_plugin_env(env)
        {
            return Err(format!("plugin provider '{name}' has invalid key_env"));
        }
        let mut aliases = Vec::new();
        for alias in profile.aliases {
            let alias = alias.trim().to_ascii_lowercase();
            if alias.is_empty() || alias == name {
                continue;
            }
            if !valid_plugin_provider_name(&alias)
                || is_builtin_name(&alias)
                || crate::profiles::ALL
                    .iter()
                    .any(|builtin| builtin.aliases.contains(&alias.as_str()))
            {
                return Err(format!(
                    "plugin provider '{name}' alias '{alias}' is invalid or collides with a built-in provider"
                ));
            }
            if !aliases.contains(&alias) {
                aliases.push(alias);
            }
        }
        let api_mode = profile
            .api_mode
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty());
        if let Some(mode) = &api_mode
            && ApiMode::configured(Some(mode)).is_err()
        {
            return Err(format!(
                "plugin provider '{name}' has unsupported api_mode '{mode}'"
            ));
        }
        normalized.push(PluginProviderProfile {
            owner: owner.to_owned(),
            name,
            base_url,
            key_env,
            aliases,
            api_mode,
            display_name: profile
                .display_name
                .map(|value| value.trim().chars().take(128).collect())
                .filter(|value: &String| !value.is_empty()),
            model: profile
                .model
                .map(|value| value.trim().chars().take(256).collect())
                .filter(|value: &String| !value.is_empty()),
        });
    }
    let mut store = plugin_profile_store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let other = store.iter().filter(|profile| profile.owner != owner);
    for profile in &normalized {
        for existing in other.clone() {
            if existing.name == profile.name
                || existing.aliases.iter().any(|alias| alias == &profile.name)
                || profile.aliases.iter().any(|alias| alias == &existing.name)
                || profile
                    .aliases
                    .iter()
                    .any(|alias| existing.aliases.contains(alias))
            {
                return Err(format!(
                    "plugin provider '{}' collides with plugin provider '{}' from plugin '{}'",
                    profile.name, existing.name, existing.owner
                ));
            }
        }
        if let Some(first) = normalized.iter().find(|candidate| {
            candidate.name == profile.name
                || candidate.aliases.contains(&profile.name)
                || profile.aliases.contains(&candidate.name)
                || profile
                    .aliases
                    .iter()
                    .any(|alias| candidate.aliases.contains(alias))
        }) && !std::ptr::eq(first, profile)
        {
            return Err(format!(
                "plugin provider '{}' collides with another provider in the batch",
                profile.name
            ));
        }
    }
    store.retain(|profile| profile.owner != owner);
    store.extend(normalized);
    Ok(())
}

pub fn unregister_plugin_profiles(owner: &str) {
    plugin_profile_store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|profile| profile.owner != owner);
}

pub fn plugin_profiles() -> Vec<PluginProviderProfile> {
    plugin_profile_store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Resolve a plugin-registered provider by normalized name or alias.
pub fn plugin_profile(name: &str) -> Option<PluginProviderProfile> {
    let name = name.trim().to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    plugin_profile_store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|profile| profile.name == name || profile.aliases.contains(&name))
        .cloned()
}

/// The built-in provider a `--provider` slug or alias selects (`name` already normalized).
pub fn route_profile(name: &str) -> Option<&'static ProviderProfile> {
    let found = crate::profiles::ALL
        .iter()
        .copied()
        .find(|profile| profile.name == name || profile.aliases.contains(&name))?;
    match found.route_as {
        Some(target) => profile(target),
        None => Some(found),
    }
}

/// Extra credential variables a provider accepts after its primary `key_env`, in upstream's
/// `env_vars` order (`plugins/model-providers/{meta-ai,router}/__init__.py`).
pub fn credential_envs(profile: &ProviderProfile) -> &'static [&'static str] {
    match profile.name {
        "meta-ai" => &["META_API_KEY", "META_MODEL_API_KEY"],
        "router" => &["ROUTER_API_KEY"],
        "commandcode" | "commandcode-anthropic" => &["COMMANDCODE_API_KEY"],
        "kimi-coding" => &["KIMI_CODING_API_KEY"],
        "kimi-coding-cn" => &["KIMI_CN_API_KEY"],
        "alibaba-coding-plan" | "alibaba-coding-plan-cn" => &["DASHSCOPE_API_KEY"],
        "alibaba-token-plan" | "alibaba-token-plan-cn" => &["ALIBABA_TOKEN_PLAN_API_KEY"],
        "anthropic" => &["ANTHROPIC_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"],
        "zai" => &["ZAI_API_KEY", "Z_AI_API_KEY"],
        "stepfun" => &["STEPFUN_API_KEY"],
        "nebius-token-factory" => &["NEBIUS_TOKEN_FACTORY_API_KEY"],
        "gemini" => &["GEMINI_API_KEY"],
        "vertex" => &[
            "GOOGLE_OAUTH_ACCESS_TOKEN",
            "GOOGLE_API_KEY",
            "GEMINI_API_KEY",
        ],
        "bedrock" => &["AWS_BEARER_TOKEN_BEDROCK"],
        _ => &[],
    }
}

/// LM Studio's local server accepts requests without a credential (`hermes_cli/auth.py`).
pub fn requires_credential(profile: &ProviderProfile) -> bool {
    profile.name != "lmstudio"
}

/// The wire protocol a provider declares (`api_mode=` in its upstream profile).
pub fn declared_api_mode(profile: &ProviderProfile) -> Option<ApiMode> {
    match profile.name {
        "meta-ai" | "router" | "xai" | "openai-api" => Some(ApiMode::CodexResponses),
        "anthropic" | "commandcode-anthropic" => Some(ApiMode::AnthropicMessages),
        "bedrock" => Some(ApiMode::BedrockConverse),
        "gemini" | "vertex" => Some(ApiMode::GeminiNative),
        _ => None,
    }
}

/// `normalize_lmstudio_runtime_base_url`: the OpenAI-compatible root, whichever of
/// `/api/v1`, `/api` or `/v1` the user pasted.
pub fn normalize_lmstudio_base_url(base_url: &str) -> String {
    let mut root = base_url.trim().trim_end_matches('/');
    for suffix in ["/api/v1", "/api", "/v1"] {
        if let Some(stripped) = root.strip_suffix(suffix) {
            root = stripped.trim_end_matches('/');
            break;
        }
    }
    let root = if root.is_empty() {
        "http://127.0.0.1:1234"
    } else {
        root
    };
    format!("{root}/v1")
}

/// Whether `name` (already normalized) is a built-in provider name.
pub fn is_builtin_name(name: &str) -> bool {
    profile(name).is_some()
}

/// The hostname of a base URL (no scheme, port or path), lowercased.
pub fn base_url_hostname(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim();
    let (_, rest) = trimmed.split_once("://").unwrap_or(("", trimmed));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if authority.is_empty() {
        return None;
    }
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

fn host_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// `profile_for_host`: the built-in provider whose endpoint host serves `base_url`.
/// LM Studio's display URL is loopback-only and upstream leaves its profile `hostnames` empty so
/// every local server is not misclassified as LM Studio; keep loopback unclaimed here too.
pub fn profile_for_host(base_url: &str) -> Option<&'static ProviderProfile> {
    let host = base_url_hostname(base_url)?;
    crate::profiles::ALL.iter().copied().find(|profile| {
        profile.name != "lmstudio"
            && base_url_hostname(profile.base_url)
                .is_some_and(|domain| host_matches(&host, &domain))
    })
}

/// `_infer_provider_from_url`: the canonical provider serving `base_url`, if known.
pub fn infer_provider_from_url(base_url: &str) -> Option<&'static ProviderProfile> {
    profile_for_host(base_url)
}

/// Upstream profile's `prompt_cache_max_ttl` (Nous Portal keeps the 1h tier).
pub fn prompt_cache_max_ttl(profile: &ProviderProfile) -> Option<&'static str> {
    match profile.name {
        "nous" => Some("1h"),
        _ => None,
    }
}

/// Upstream profile's `prompt_cache_markers_from_catalog` (Nous Portal prices cache writes).
pub fn prompt_cache_markers_from_catalog(profile: &ProviderProfile) -> bool {
    profile.name == "nous"
}

/// `PROVIDER_REGISTRY` rows that are OAuth flows rather than direct-key profiles:
/// `(id, display name)` (`hermes_cli/auth.py` `_REGISTRY_ROWS`).
pub const OAUTH_REGISTRY: &[(&str, &str)] = &[
    ("nous", "Nous Portal"),
    ("openai-codex", "OpenAI Codex"),
    ("xai-oauth", "xAI Grok OAuth (SuperGrok / Premium+)"),
    ("qwen-oauth", "Qwen OAuth"),
    ("minimax-oauth", "MiniMax (OAuth \u{b7} minimax.io)"),
];

/// `get_auth_provider_display_name`'s registry lookup: the display name of a `PROVIDER_REGISTRY`
/// id, if it has one.
pub fn registry_display_name(id: &str) -> Option<&'static str> {
    OAUTH_REGISTRY
        .iter()
        .find(|(name, _)| *name == id)
        .map(|(_, name)| *name)
        .or_else(|| profile(id).and_then(|profile| profile.display_name))
}

/// `is_known_auth_provider`: a registry id or a built-in provider route.
pub fn is_known_auth_provider(id: &str) -> bool {
    let normalized = id.trim().to_lowercase();
    registry_display_name(&normalized).is_some()
        || route_profile(&hermes_config::providers::normalize_name(&normalized)).is_some()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn builtin_profiles_have_unique_names_and_routable_aliases() {
        let mut names = HashSet::new();
        let mut aliases = HashSet::new();
        for profile in crate::profiles::ALL {
            assert!(
                !profile.base_url.trim().is_empty() || profile.name == "azure-foundry",
                "{} has no base URL",
                profile.name
            );
            assert!(
                !profile.key_env.trim().is_empty(),
                "{} has no key env",
                profile.name
            );
            assert!(
                names.insert(profile.name),
                "duplicate provider name {}",
                profile.name
            );
            for alias in profile.aliases {
                assert!(
                    aliases.insert(*alias),
                    "duplicate provider alias {alias} on {}",
                    profile.name
                );
            }
            assert_eq!(
                route_profile(profile.name).expect("name resolves").name,
                profile.route_as.unwrap_or(profile.name)
            );
            for alias in profile.aliases {
                assert_eq!(
                    route_profile(alias).expect("alias resolves").name,
                    profile.route_as.unwrap_or(profile.name)
                );
            }
        }
    }

    #[test]
    fn provider_hosts_select_the_upstream_wire_mode() {
        for (name, expected) in [
            ("deepseek", ApiMode::ChatCompletions),
            ("fireworks", ApiMode::ChatCompletions),
            ("nvidia", ApiMode::ChatCompletions),
            ("huggingface", ApiMode::ChatCompletions),
            ("ollama-cloud", ApiMode::ChatCompletions),
            ("alibaba", ApiMode::ChatCompletions),
            ("zai", ApiMode::ChatCompletions),
            ("minimax", ApiMode::AnthropicMessages),
            ("minimax-cn", ApiMode::AnthropicMessages),
            ("xiaomi", ApiMode::ChatCompletions),
            ("novita", ApiMode::ChatCompletions),
            ("xai", ApiMode::CodexResponses),
            ("meta-ai", ApiMode::CodexResponses),
            ("router", ApiMode::CodexResponses),
            ("lmstudio", ApiMode::ChatCompletions),
        ] {
            let profile = profile(name).expect("registered provider");
            assert_eq!(
                ApiMode::infer_from_url(profile.base_url),
                expected,
                "{name} mode"
            );
        }
    }
}

#[cfg(test)]
mod upstream_tests {
    use super::*;

    #[test]
    fn aliases_credentials_and_modes_match_upstream_profiles() {
        assert_eq!(route_profile("lm-studio").unwrap().name, "lmstudio");
        assert_eq!(route_profile("lm_studio").unwrap().name, "lmstudio");
        assert_eq!(route_profile("or").unwrap().name, "openrouter");
        assert_eq!(route_profile("claude-oauth").unwrap().name, "anthropic");
        assert_eq!(route_profile("muse-spark").unwrap().name, "meta-ai");
        assert_eq!(route_profile("ramp").unwrap().name, "router");
        assert!(credential_envs(profile("meta-ai").unwrap()).contains(&"META_API_KEY"));
        assert!(credential_envs(profile("router").unwrap()).contains(&"ROUTER_API_KEY"));
        assert!(!requires_credential(profile("lmstudio").unwrap()));
        for name in ["meta-ai", "router", "xai"] {
            assert_eq!(
                declared_api_mode(profile(name).unwrap()),
                Some(ApiMode::CodexResponses)
            );
        }
    }

    #[test]
    fn native_profiles_route_aliases_and_declare_wire_modes() {
        for (alias, canonical, mode) in [
            ("aws", "bedrock", ApiMode::BedrockConverse),
            ("aws-bedrock", "bedrock", ApiMode::BedrockConverse),
            ("google", "gemini", ApiMode::GeminiNative),
            ("google-vertex", "vertex", ApiMode::GeminiNative),
            ("vertexai", "vertex", ApiMode::GeminiNative),
            ("azure", "azure-foundry", ApiMode::ChatCompletions),
        ] {
            let profile = route_profile(alias).expect("native profile alias");
            assert_eq!(profile.name, canonical, "{alias}");
            if canonical != "azure-foundry" {
                assert_eq!(
                    declared_api_mode(profile),
                    Some(mode),
                    "{alias} declared mode"
                );
            } else {
                assert_eq!(declared_api_mode(profile), None);
                assert!(profile.base_url.is_empty());
            }
        }
        assert!(credential_envs(profile("gemini").unwrap()).contains(&"GEMINI_API_KEY"));
        assert_eq!(profile("vertex").unwrap().key_env, "VERTEX_ACCESS_TOKEN");
        assert!(credential_envs(profile("vertex").unwrap()).contains(&"GOOGLE_OAUTH_ACCESS_TOKEN"));
        assert_eq!(
            profile("bedrock").unwrap().key_env,
            "AWS_BEARER_TOKEN_BEDROCK"
        );
    }

    #[test]
    fn lmstudio_base_url_normalizes_like_upstream() {
        for (given, want) in [
            ("http://127.0.0.1:1234/api/v1", "http://127.0.0.1:1234/v1"),
            ("http://host:1234/api", "http://host:1234/v1"),
            ("http://host:1234/v1/", "http://host:1234/v1"),
            ("http://host:1234", "http://host:1234/v1"),
            ("", "http://127.0.0.1:1234/v1"),
        ] {
            assert_eq!(normalize_lmstudio_base_url(given), want, "{given}");
        }
    }
}

#[cfg(test)]
mod plugin_provider_tests {
    use super::*;

    #[test]
    fn plugin_profiles_register_resolve_alias_route_and_unregister() {
        let owner = "test-plugin-owner";
        let profile = PluginProviderProfile {
            owner: owner.to_owned(),
            name: "plugdemo".to_owned(),
            base_url: "https://api.plugdemo.invalid/v1/".to_owned(),
            key_env: None,
            aliases: vec!["plug-alt".to_owned()],
            api_mode: Some("chat_completions".to_owned()),
            display_name: Some("Plug Demo".to_owned()),
            model: Some("plug-model".to_owned()),
        };
        register_plugin_profiles(owner, vec![profile]).unwrap();
        let found = plugin_profile("plugdemo").expect("registered");
        assert_eq!(found.base_url, "https://api.plugdemo.invalid/v1");
        assert_eq!(plugin_profile("plug-alt").unwrap().name, "plugdemo");
        let mut config = hermes_config::model::ModelConfig::default();
        config.provider = Some("plug-alt".to_owned());
        let route = crate::custom::main_route(&config, None, None).expect("plugin route");
        assert_eq!(route.provider, "plugdemo");
        assert_eq!(route.base_url, "https://api.plugdemo.invalid/v1");
        assert_eq!(route.model.as_deref(), Some("plug-model"));
        assert_eq!(route.mode, ApiMode::ChatCompletions);
        assert_eq!(
            route.pool_key,
            crate::pool::custom_pool_key("plugdemo", None)
        );
        unregister_plugin_profiles(owner);
        assert!(plugin_profile("plugdemo").is_none());
        assert!(crate::custom::main_route(&config, None, None).is_none());
    }

    #[test]
    fn plugin_profiles_are_validated_and_never_shadow_builtins_or_other_owners() {
        let invalid = |name: &str, base_url: &str, key_env: Option<&str>| PluginProviderProfile {
            owner: "test-owner-a".to_owned(),
            name: name.to_owned(),
            base_url: base_url.to_owned(),
            key_env: key_env.map(str::to_owned),
            aliases: Vec::new(),
            api_mode: None,
            display_name: None,
            model: None,
        };
        assert!(
            register_plugin_profiles("", vec![invalid("x", "https://x.invalid", None)]).is_err()
        );
        assert!(
            register_plugin_profiles(
                "test-owner-a",
                vec![invalid("Bad Name", "https://x.invalid", None)]
            )
            .is_err()
        );
        assert!(
            register_plugin_profiles("test-owner-a", vec![invalid("ok", "ftp://x.invalid", None)])
                .is_err()
        );
        assert!(
            register_plugin_profiles(
                "test-owner-a",
                vec![invalid("ok", "https://x.invalid", Some("bad-env"))]
            )
            .is_err()
        );
        assert!(
            register_plugin_profiles(
                "test-owner-a",
                vec![invalid("openrouter", "https://x.invalid", None)]
            )
            .is_err()
        );
        register_plugin_profiles(
            "test-owner-a",
            vec![invalid("collide", "https://a.invalid", None)],
        )
        .unwrap();
        let other = PluginProviderProfile {
            owner: "test-owner-b".to_owned(),
            ..invalid("collide", "https://b.invalid", None)
        };
        assert!(register_plugin_profiles("test-owner-b", vec![other]).is_err());
        unregister_plugin_profiles("test-owner-a");
        unregister_plugin_profiles("test-owner-b");
    }
}

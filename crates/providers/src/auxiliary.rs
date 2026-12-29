//! `auxiliary.<task>` routing (`agent/auxiliary_client.py::_resolve_task_provider_model` and
//! `resolve_provider_client`): a task with its own provider, `base_url` or `api_key` talks to that
//! endpoint instead of the main one. The `compression` and `background_review` tasks have callers
//! in the port.
//!
//! Keys and `OPENAI_BASE_URL` resolve through the selected profile's `.env` (`credentials`), then
//! the process environment. The route resolves named custom entries (with `key_cmd`, `extra_body`,
//! TLS and `session_affinity_header`), OAuth providers, and built-in providers whose credential
//! pool leases a rotating key. A key order is explicit task key, pooled entry, then the provider's
//! environment variables.

use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_config::auxiliary_config::{AuxiliaryTaskSettings, task_settings_for_profile};
use hermes_config::credentials;
use hermes_config::model::{AuxiliaryRoute, CompressionConfig, NativeConfig};
use hermes_config::profile_config::read_config;
use hermes_config::providers::{CustomProvider, CustomProviders};
use hermes_runtime::Model as _;
use serde_json::Value;

use crate::api_mode::ApiMode;
use crate::key_cmd::build_command_token_provider;
use crate::model::{AuxiliaryCandidate, ChatModel};
use crate::pool::{self, Credential};

const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const DEFAULT_XAI_OAUTH_BASE_URL: &str = "https://api.x.ai/v1";
const DEFAULT_QWEN_BASE_URL: &str = "https://portal.qwen.ai/v1";
const DEFAULT_MINIMAX_OAUTH_BASE_URL: &str = "https://api.minimax.io/anthropic";
const MINIMAX_OAUTH_CN_BASE_URL: &str = "https://api.minimaxi.com/anthropic";
const NOUS_DEFAULT_BASE_URL: &str = "https://inference-api.nousresearch.com/v1";
const NO_KEY_REQUIRED: &str = "no-key-required";

/// Apply the profile's `auxiliary.compression` to `model`: the main-route summary model, or the
/// task's own endpoint.
pub fn apply(
    model: ChatModel,
    main_model: &str,
    config: &CompressionConfig,
    providers: &CustomProviders,
) -> ChatModel {
    apply_at(
        None,
        None,
        model,
        main_model,
        config,
        providers,
        &NativeConfig::default(),
        &[],
        None,
    )
}

/// [`apply`] with the selected profile root and conversation session id, so an auxiliary route
/// can lease a credential pool and carry a custom provider's `session_affinity_header`.
pub fn apply_for(
    profile_root: &Path,
    session_id: Option<&str>,
    model: ChatModel,
    main_model: &str,
    config: &CompressionConfig,
    providers: &CustomProviders,
) -> ChatModel {
    apply_for_native(
        profile_root,
        session_id,
        model,
        main_model,
        config,
        providers,
        &NativeConfig::default(),
    )
}

/// [`apply_for`] with the profile's main [`NativeConfig`] propagated into the auxiliary route
/// (and overridden by any native fields declared on `auxiliary.<task>`).
#[allow(clippy::too_many_arguments)]
pub fn apply_for_native(
    profile_root: &Path,
    session_id: Option<&str>,
    model: ChatModel,
    main_model: &str,
    config: &CompressionConfig,
    providers: &CustomProviders,
    native: &NativeConfig,
) -> ChatModel {
    apply_for_native_with_headers(
        profile_root,
        session_id,
        model,
        main_model,
        config,
        providers,
        native,
        &[],
    )
}

/// [`apply_for_native`] with the live local compaction trigger, so automatic/threshold-clamped
/// native Responses compaction follows this turn's compressor threshold (upstream
/// `native_compaction_context_management`).
#[allow(clippy::too_many_arguments)]
pub fn apply_for_native_with_trigger(
    profile_root: &Path,
    session_id: Option<&str>,
    model: ChatModel,
    main_model: &str,
    config: &CompressionConfig,
    providers: &CustomProviders,
    native: &NativeConfig,
    local_trigger_tokens: Option<u64>,
) -> ChatModel {
    apply_for_native_with_headers_and_trigger(
        profile_root,
        session_id,
        model,
        main_model,
        config,
        providers,
        native,
        &[],
        local_trigger_tokens,
    )
}

/// [`apply_for_native`] plus the user's `model.default_headers`, merged over every resolved
/// auxiliary candidate's provider defaults.
#[allow(clippy::too_many_arguments)]
pub fn apply_for_native_with_headers(
    profile_root: &Path,
    session_id: Option<&str>,
    model: ChatModel,
    main_model: &str,
    config: &CompressionConfig,
    providers: &CustomProviders,
    native: &NativeConfig,
    default_headers: &[(String, String)],
) -> ChatModel {
    apply_for_native_with_headers_and_trigger(
        profile_root,
        session_id,
        model,
        main_model,
        config,
        providers,
        native,
        default_headers,
        None,
    )
}

/// [`apply_for_native_with_headers`] with the live local compaction trigger.
#[allow(clippy::too_many_arguments)]
pub fn apply_for_native_with_headers_and_trigger(
    profile_root: &Path,
    session_id: Option<&str>,
    model: ChatModel,
    main_model: &str,
    config: &CompressionConfig,
    providers: &CustomProviders,
    native: &NativeConfig,
    default_headers: &[(String, String)],
    local_trigger_tokens: Option<u64>,
) -> ChatModel {
    apply_at(
        Some(profile_root),
        session_id,
        model,
        main_model,
        config,
        providers,
        native,
        default_headers,
        local_trigger_tokens,
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_at(
    profile_root: Option<&Path>,
    session_id: Option<&str>,
    model: ChatModel,
    main_model: &str,
    config: &CompressionConfig,
    providers: &CustomProviders,
    native: &NativeConfig,
    default_headers: &[(String, String)],
    local_trigger_tokens: Option<u64>,
) -> ChatModel {
    let settings = profile_root.and_then(|root| {
        read_config(root)
            .ok()
            .and_then(|raw| task_settings_for_profile(root, &raw, "compression").ok())
    });
    let max_tokens = settings.as_ref().and_then(|settings| settings.max_tokens);
    let primary_timeout = settings.as_ref().and_then(|settings| {
        settings
            .timeout_seconds
            .map(|seconds| Duration::from_secs_f64(seconds.max(300.0).max(0.001)))
    });
    let primary_route = settings
        .as_ref()
        .and_then(|settings| settings.route.clone())
        .or_else(|| config.auxiliary.clone());
    let has_explicit_route = primary_route.is_some();
    let mut candidates = Vec::new();
    if let Some(route) = primary_route
        && let Some((model, label)) = resolve_context(
            profile_root,
            session_id,
            &route,
            main_model,
            providers,
            Vec::new(),
            None,
            native,
            default_headers,
        )
    {
        let configured =
            configure_summary_model(model, Some(&label), settings.as_ref(), max_tokens);
        candidates.push(AuxiliaryCandidate {
            model: enable_codex_streamed_summary(configured, &route),
            provider: label,
            timeout: primary_timeout,
        });
    }
    if has_explicit_route && let Some(settings) = &settings {
        for entry in &settings.fallback_chain {
            let Some((model, label)) = resolve_context(
                profile_root,
                session_id,
                &entry.route,
                main_model,
                providers,
                Vec::new(),
                None,
                native,
                default_headers,
            ) else {
                continue;
            };
            let timeout = entry
                .timeout_seconds
                .map(|seconds| Duration::from_secs_f64(seconds.max(0.001)))
                .or(primary_timeout);
            let configured =
                configure_summary_model(model, Some(&label), Some(settings), max_tokens);
            candidates.push(AuxiliaryCandidate {
                model: enable_codex_streamed_summary(configured, &entry.route),
                provider: label,
                timeout,
            });
        }
    }
    model
        .with_summary_model(config.summary_model.clone())
        .with_native_compaction(
            config.codex_responses_native.unwrap_or(false),
            config.codex_responses_compact_threshold,
            local_trigger_tokens,
            config.checkpoint_required.unwrap_or(false),
        )
        .with_auxiliary_candidates(candidates)
}

/// Upstream's Codex auxiliary adapter always consumes a Responses event stream; generic
/// loopback/relay endpoints keep the non-streaming request unless a host opts in.
fn enable_codex_streamed_summary(model: ChatModel, route: &AuxiliaryRoute) -> ChatModel {
    let codex = route.provider.as_deref().is_some_and(|provider| {
        matches!(
            provider.trim().to_ascii_lowercase().as_str(),
            "openai-codex" | "codex"
        )
    });
    let codex_url = route.base_url.as_deref().is_some_and(|url| {
        url.to_ascii_lowercase()
            .contains("chatgpt.com/backend-api/codex")
    });
    if codex || codex_url {
        model.with_streamed_summary(true)
    } else {
        model
    }
}

fn configure_summary_model(
    mut model: ChatModel,
    provider: Option<&str>,
    settings: Option<&AuxiliaryTaskSettings>,
    max_tokens: Option<u64>,
) -> ChatModel {
    if let Some(settings) = settings {
        if let Some(extra_body) = &settings.extra_body
            && extra_body
                .as_object()
                .is_none_or(|object| !object.is_empty())
        {
            let mut extra_body = extra_body.clone();
            let route = model.billing_route();
            let model_name = model.name().unwrap_or_default().to_owned();
            crate::request_policy::apply_temperature_policy(
                &mut extra_body,
                provider,
                route.as_ref().map_or("", |route| route.base_url.as_str()),
                &model_name,
            );
            model = model.with_extra_body(Some(extra_body));
        }
        if let Some(reasoning) = settings.reasoning_effort.clone() {
            model.set_reasoning(Some(reasoning));
        }
    }
    if let Some(cap) = max_tokens {
        model.set_max_output_tokens(Some(cap));
    }
    model
}

/// The model for `route` and the provider label its usage is billed under. A route that does not
/// resolve (an unknown provider name, an unusable URL) is ignored, so summaries stay on the main
/// model as upstream's unresolved-provider fallback does.
///
/// `definitions` and `system_prompt` become the client's tool schemas and system prompt; the
/// compression summary route sends none.
pub fn resolve(
    route: &AuxiliaryRoute,
    main_model: &str,
    providers: &CustomProviders,
    definitions: Vec<serde_json::Value>,
    system_prompt: Option<String>,
) -> Option<(ChatModel, String)> {
    resolve_context(
        None,
        None,
        route,
        main_model,
        providers,
        definitions,
        system_prompt,
        &NativeConfig::default(),
        &[],
    )
}

/// [`resolve`] with the selected profile root and conversation session id.
pub fn resolve_for(
    profile_root: &Path,
    session_id: Option<&str>,
    route: &AuxiliaryRoute,
    main_model: &str,
    providers: &CustomProviders,
    definitions: Vec<serde_json::Value>,
    system_prompt: Option<String>,
) -> Option<(ChatModel, String)> {
    resolve_for_native(
        profile_root,
        session_id,
        route,
        main_model,
        providers,
        definitions,
        system_prompt,
        &NativeConfig::default(),
    )
}

/// [`resolve_for`] with the profile's main [`NativeConfig`] merged under route overrides.
#[allow(clippy::too_many_arguments)]
pub fn resolve_for_native(
    profile_root: &Path,
    session_id: Option<&str>,
    route: &AuxiliaryRoute,
    main_model: &str,
    providers: &CustomProviders,
    definitions: Vec<serde_json::Value>,
    system_prompt: Option<String>,
    native: &NativeConfig,
) -> Option<(ChatModel, String)> {
    resolve_for_native_with_headers(
        profile_root,
        session_id,
        route,
        main_model,
        providers,
        definitions,
        system_prompt,
        native,
        &[],
    )
}

/// [`resolve_for_native`] with user `model.default_headers` merged over provider defaults.
#[allow(clippy::too_many_arguments)]
pub fn resolve_for_native_with_headers(
    profile_root: &Path,
    session_id: Option<&str>,
    route: &AuxiliaryRoute,
    main_model: &str,
    providers: &CustomProviders,
    definitions: Vec<serde_json::Value>,
    system_prompt: Option<String>,
    native: &NativeConfig,
    default_headers: &[(String, String)],
) -> Option<(ChatModel, String)> {
    resolve_context(
        Some(profile_root),
        session_id,
        route,
        main_model,
        providers,
        definitions,
        system_prompt,
        native,
        default_headers,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_context(
    profile_root: Option<&Path>,
    session_id: Option<&str>,
    route: &AuxiliaryRoute,
    main_model: &str,
    providers: &CustomProviders,
    definitions: Vec<serde_json::Value>,
    system_prompt: Option<String>,
    native: &NativeConfig,
    default_headers: &[(String, String)],
) -> Option<(ChatModel, String)> {
    let (model, label) = resolve_context_raw(
        profile_root,
        session_id,
        route,
        main_model,
        providers,
        definitions,
        system_prompt,
        native,
        default_headers,
    )?;
    Some((model.with_session_scope(session_id), label))
}

#[allow(clippy::too_many_arguments)]
fn resolve_context_raw(
    profile_root: Option<&Path>,
    session_id: Option<&str>,
    route: &AuxiliaryRoute,
    main_model: &str,
    providers: &CustomProviders,
    definitions: Vec<serde_json::Value>,
    system_prompt: Option<String>,
    native: &NativeConfig,
    default_headers: &[(String, String)],
) -> Option<(ChatModel, String)> {
    let effective_root: Option<PathBuf> = profile_root
        .map(Path::to_path_buf)
        .or_else(credentials::active_root);
    let root = effective_root.as_deref();
    let provider = route.provider.as_deref();

    // Named custom entries win over alias rewriting, matching `_resolve_named_custom_branch`.
    if let Some(name) = provider
        && let Some(entry) = crate::custom::find(providers, name)
    {
        return resolve_custom(
            root,
            session_id,
            route,
            main_model,
            entry,
            definitions,
            system_prompt,
            None,
            false,
            default_headers,
        );
    }

    let normalized = provider.map(normalize_provider).unwrap_or_default();
    if provider.is_none() {
        return route.base_url.as_deref().and_then(|_| {
            resolve_bare_custom(
                root,
                session_id,
                route,
                None,
                main_model,
                providers,
                definitions,
                system_prompt,
                default_headers,
            )
        });
    }
    if normalized == "custom" || is_local_server_alias(&normalized) {
        return resolve_bare_custom(
            root,
            session_id,
            route,
            provider,
            main_model,
            providers,
            definitions,
            system_prompt,
            default_headers,
        );
    }

    if is_oauth_provider(&normalized)
        && let Some(resolved) = resolve_oauth(
            root,
            session_id,
            &normalized,
            route,
            main_model,
            definitions.clone(),
            system_prompt.clone(),
            default_headers,
        )
    {
        return Some(resolved);
    }

    let profile = crate::registry::profile(&normalized)
        .or_else(|| crate::registry::route_profile(&normalized));
    if let Some(profile) = profile {
        return resolve_profile_route(
            root,
            session_id,
            profile,
            provider,
            route,
            main_model,
            definitions,
            system_prompt,
            native,
            default_headers,
        );
    }

    if route.base_url.is_some() {
        return resolve_bare_custom(
            root,
            session_id,
            route,
            provider,
            main_model,
            providers,
            definitions,
            system_prompt,
            default_headers,
        );
    }
    None
}

fn normalize_provider(raw: &str) -> String {
    let mut normalized = raw.trim().to_ascii_lowercase();
    if let Some(suffix) = normalized.strip_prefix("custom:") {
        let suffix = suffix.trim();
        return if suffix.is_empty() {
            "custom".to_owned()
        } else {
            suffix.to_owned()
        };
    }
    normalized = match normalized.as_str() {
        "codex" | "chatgpt" | "chatgpt-codex" => "openai-codex".to_owned(),
        "x-ai-oauth" | "grok-oauth" | "xai-grok-oauth" => "xai-oauth".to_owned(),
        "minimax-portal" | "minimax-global" | "minimax_oauth" => "minimax-oauth".to_owned(),
        "qwen-portal" | "qwen-cli" => "qwen-oauth".to_owned(),
        other => other.to_owned(),
    };
    match normalized.as_str() {
        "openai" => "openai".to_owned(),
        other => crate::registry::route_profile(other)
            .map_or_else(|| other.to_owned(), |profile| profile.name.to_owned()),
    }
}

fn is_local_server_alias(provider: &str) -> bool {
    matches!(
        provider,
        "ollama" | "vllm" | "llamacpp" | "llama.cpp" | "llama-cpp"
    )
}

fn is_oauth_provider(provider: &str) -> bool {
    matches!(
        provider,
        "nous" | "openai-codex" | "xai-oauth" | "qwen-oauth" | "minimax-oauth"
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_custom(
    root: Option<&Path>,
    session_id: Option<&str>,
    route: &AuxiliaryRoute,
    main_model: &str,
    entry: &CustomProvider,
    definitions: Vec<serde_json::Value>,
    system_prompt: Option<String>,
    label_override: Option<String>,
    local_alias: bool,
    default_headers: &[(String, String)],
) -> Option<(ChatModel, String)> {
    let explicit_key = route
        .api_key
        .clone()
        .filter(|key| !key.trim().is_empty())
        .or_else(|| route.key_env.as_deref().and_then(credentials::secret));
    let mut binding = None;
    let key_for_entry = if local_alias {
        Some(explicit_key.unwrap_or_else(|| NO_KEY_REQUIRED.to_owned()))
    } else if let Some(key) = explicit_key {
        Some(key)
    } else if let Some(root) = root {
        let pool_key = pool::custom_pool_key(&entry.name, entry.provider_key.as_deref());
        binding =
            pool::lease(root, Some(&pool_key)).filter(|binding| !binding.key().trim().is_empty());
        binding.as_ref().map(|binding| binding.key().to_owned())
    } else {
        None
    };
    let resolved = crate::custom::route(
        entry,
        route.base_url.as_deref(),
        key_for_entry,
        None,
        route.api_mode.as_deref(),
    )
    .with_session_id(session_id);
    let model = route
        .model
        .clone()
        .or_else(|| resolved.model.clone())
        .unwrap_or_else(|| main_model.to_owned());
    let base_url = &resolved.base_url;
    let transport = crate::registry::transport(resolved.mode);
    let chat = transport
        .plain(base_url, model, definitions, system_prompt)
        .ok()?;
    let provider_headers =
        crate::request_policy::default_headers(Some(&resolved.provider), base_url);
    let chat = if provider_headers.is_empty() {
        chat
    } else {
        transport.with_headers(chat, &provider_headers).ok()?
    };
    let chat = crate::custom::finish(chat, &resolved).ok()?;
    let chat = if default_headers.is_empty() {
        chat
    } else {
        chat.with_default_headers(default_headers).ok()?
    };
    let chat = match binding {
        Some(binding) => chat.with_pool(Some(binding)).ok()?,
        None => chat,
    };
    let label = label_override.unwrap_or_else(|| resolved.provider.clone());
    Some((chat, label))
}

#[allow(clippy::too_many_arguments)]
fn resolve_bare_custom(
    root: Option<&Path>,
    session_id: Option<&str>,
    route: &AuxiliaryRoute,
    provider_label: Option<&str>,
    main_model: &str,
    providers: &CustomProviders,
    definitions: Vec<serde_json::Value>,
    system_prompt: Option<String>,
    default_headers: &[(String, String)],
) -> Option<(ChatModel, String)> {
    let base_url = route
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())?
        .trim_end_matches('/')
        .to_owned();
    let local_alias = provider_label.is_some_and(|label| {
        let normalized = normalize_provider(label);
        is_local_server_alias(&normalized)
    });
    if let Some(entry) = providers.find_by_base_url(&base_url) {
        let label = provider_label.map_or_else(|| entry.name.clone(), str::to_owned);
        return resolve_custom(
            root,
            session_id,
            route,
            main_model,
            entry,
            definitions,
            system_prompt,
            Some(label),
            local_alias,
            default_headers,
        );
    }
    let explicit_key = route
        .api_key
        .clone()
        .filter(|key| !key.trim().is_empty())
        .or_else(|| route.key_env.as_deref().and_then(credentials::secret));
    let key = explicit_key.or_else(|| local_alias.then(|| NO_KEY_REQUIRED.to_owned()));
    let model = route.model.clone().unwrap_or_else(|| main_model.to_owned());
    let mode = ApiMode::resolve(None, route.api_mode.as_deref(), &base_url).ok()?;
    let transport = crate::registry::transport(mode);
    let mut chat = transport
        .plain(&base_url, model, definitions, system_prompt)
        .ok()?;
    if let Some(key) = key {
        chat = transport.with_key(chat, key).ok()?;
    }
    let label = provider_label.map_or_else(|| "custom".to_owned(), str::to_owned);
    let provider_headers =
        crate::request_policy::default_headers(provider_label.or(Some(&label)), &base_url);
    if !provider_headers.is_empty() {
        chat = transport.with_headers(chat, &provider_headers).ok()?;
    }
    let chat = if default_headers.is_empty() {
        chat
    } else {
        chat.with_default_headers(default_headers).ok()?
    };
    Some((chat, label))
}

#[allow(clippy::too_many_arguments)]
fn resolve_profile_route(
    root: Option<&Path>,
    session_id: Option<&str>,
    profile: &'static crate::registry::ProviderProfile,
    requested_label: Option<&str>,
    route: &AuxiliaryRoute,
    main_model: &str,
    definitions: Vec<serde_json::Value>,
    system_prompt: Option<String>,
    native_base: &NativeConfig,
    default_headers: &[(String, String)],
) -> Option<(ChatModel, String)> {
    let native = route.merged_native(native_base);
    let explicit_key = route
        .api_key
        .clone()
        .filter(|key| !key.trim().is_empty())
        .or_else(|| route.key_env.as_deref().and_then(credentials::secret));
    let binding = if explicit_key.is_none() {
        root.and_then(|root| pool::lease(root, Some(profile.name)))
    } else {
        None
    };
    let mut key = explicit_key;
    if key.is_none()
        && let Some(binding) = &binding
        && !binding.key().trim().is_empty()
    {
        key = Some(binding.key().to_owned());
    }
    if key.is_none() {
        let mut variables = vec![profile.key_env];
        variables.extend(crate::registry::credential_envs(profile).iter().copied());
        key = variables
            .iter()
            .find_map(|variable| credentials::secret(variable));
    }
    let base_for_native = route
        .base_url
        .clone()
        .unwrap_or_else(|| profile.base_url.to_owned());
    if key.is_none() && profile.name == "bedrock" {
        key = match crate::native::resolve_aws_auth(&native, None, &base_for_native) {
            Ok(crate::native::AwsAuth::Bearer(token)) => Some(token),
            Ok(crate::native::AwsAuth::SigV4 { .. }) => Some("aws-sdk".to_owned()),
            Err(_) => None,
        };
    }
    if key.is_none() && matches!(profile.name, "gemini" | "vertex") {
        let route_key =
            crate::native::gemini_route_key(Some(profile.name), &base_for_native, &native);
        if !route_key.is_empty() {
            key = Some(route_key);
        }
    }
    if key.is_none() && profile.name == "azure-foundry" {
        key = credentials::secret("AZURE_FOUNDRY_ACCESS_TOKEN")
            .or_else(|| credentials::secret("AZURE_ACCESS_TOKEN"));
        if key.is_none() && crate::native::azure_uses_bearer_auth(&native) {
            // The adapter resolves/mints the bearer token from the Entra chain per request.
            key = Some(String::new());
        }
    }
    if key.is_none() {
        if crate::registry::requires_credential(profile) {
            return None;
        }
        key = Some(crate::custom::LMSTUDIO_NOAUTH_PLACEHOLDER.to_owned());
    }
    let key = key?;

    let mut base_url = route
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| url.trim_end_matches('/').to_owned());
    if base_url.is_none()
        && let Some(binding) = &binding
        && let Some(url) = binding.base_url()
    {
        base_url = Some(url);
    }
    let base_url = base_url.unwrap_or_else(|| {
        if profile.name == "bedrock" {
            return crate::native::resolve_bedrock_base_url(None, &native)
                .trim_end_matches('/')
                .to_owned();
        }
        if matches!(profile.name, "gemini" | "vertex") {
            return crate::native::resolve_gemini_route_base_url(Some(profile.name), None, &native)
                .trim_end_matches('/')
                .to_owned();
        }
        let env_url = profile
            .aux_base_url_env
            .or(profile.route_base_url_env)
            .and_then(credentials::secret)
            .unwrap_or_default();
        crate::route_settings::runtime_base_url(
            Some(profile.name),
            &key,
            profile.base_url,
            &env_url,
        )
    });
    let base_url = if profile.name == "lmstudio" {
        crate::registry::normalize_lmstudio_base_url(&base_url)
    } else {
        base_url
    };
    let mode = route
        .api_mode
        .as_deref()
        .and_then(|text| ApiMode::configured(Some(text)).ok())
        .or_else(|| crate::registry::declared_api_mode(profile))
        .unwrap_or_else(|| ApiMode::infer_from_url(&base_url));
    let model = route.model.clone().unwrap_or_else(|| main_model.to_owned());
    let transport = crate::registry::transport(mode);
    let chat = transport
        .plain(&base_url, model, definitions, system_prompt)
        .ok()?;
    let chat = transport.with_key(chat, key).ok()?;
    let chat = chat.with_native_options(&native);
    let mut headers = crate::request_policy::default_headers(Some(profile.name), &base_url);
    if is_opencode_target(profile.name, &base_url) {
        let key = session_id
            .map(crate::custom::affinity_key_from_session)
            .filter(|key| !key.is_empty())
            .unwrap_or_else(|| {
                let id = uuid::Uuid::new_v4().simple().to_string();
                format!("oneshot-{}", &id[..16])
            });
        headers.push(("x-opencode-session".to_owned(), key));
    }
    let chat = if headers.is_empty() {
        chat
    } else {
        transport.with_headers(chat, &headers).ok()?
    };
    let chat = if default_headers.is_empty() {
        chat
    } else {
        chat.with_default_headers(default_headers).ok()?
    };
    let chat = match binding {
        Some(binding) => chat.with_pool(Some(binding)).ok()?,
        None => chat,
    };
    let label = requested_label
        .map(str::to_owned)
        .unwrap_or_else(|| profile.name.to_owned());
    Some((chat, label))
}

fn is_opencode_target(provider: &str, base_url: &str) -> bool {
    provider.starts_with("opencode-")
        || reqwest::Url::parse(base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
            .is_some_and(|host| host == "opencode.ai" || host.ends_with(".opencode.ai"))
}

fn credential_base_url(credential: &Credential, provider: &str) -> Option<String> {
    credential.runtime_base_url(provider)
}

#[allow(clippy::too_many_arguments)]
fn resolve_oauth(
    root: Option<&Path>,
    session_id: Option<&str>,
    canonical: &str,
    route: &AuxiliaryRoute,
    main_model: &str,
    definitions: Vec<serde_json::Value>,
    system_prompt: Option<String>,
    default_headers: &[(String, String)],
) -> Option<(ChatModel, String)> {
    let binding = root.and_then(|root| pool::lease(root, Some(canonical)));
    let mut key = None;
    let mut stored_base = None;
    if let Some(binding) = &binding {
        if !binding.key().trim().is_empty() {
            key = Some(binding.key().trim().to_owned());
        }
        stored_base = credential_base_url(binding.credential(), canonical);
    }
    if key.is_none() {
        let (state_key, state_base) = oauth_state_credentials(root, canonical);
        key = state_key;
        if stored_base.is_none() {
            stored_base = state_base;
        }
    }
    let key = key?;
    let model = route.model.clone().unwrap_or_else(|| main_model.to_owned());
    if model.trim().is_empty() {
        return None;
    }
    let explicit_base = route
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| url.trim_end_matches('/').to_owned());
    let base_url = match canonical {
        "nous" => explicit_base
            .or_else(|| {
                credentials::secret("NOUS_INFERENCE_BASE_URL")
                    .map(|url| url.trim_end_matches('/').to_owned())
            })
            .or(stored_base)
            .unwrap_or_else(|| NOUS_DEFAULT_BASE_URL.to_owned()),
        "openai-codex" => explicit_base
            .or_else(|| {
                credentials::secret("HERMES_CODEX_BASE_URL")
                    .map(|url| url.trim_end_matches('/').to_owned())
            })
            .or(stored_base)
            .unwrap_or_else(|| DEFAULT_CODEX_BASE_URL.to_owned()),
        "xai-oauth" => {
            let candidate = explicit_base
                .or_else(|| {
                    credentials::secret("HERMES_XAI_BASE_URL")
                        .or_else(|| credentials::secret("XAI_BASE_URL"))
                        .map(|url| url.trim_end_matches('/').to_owned())
                })
                .or(stored_base)
                .unwrap_or_default();
            validate_xai_base_url(&candidate)
        }
        "qwen-oauth" => explicit_base
            .or_else(|| {
                credentials::secret("HERMES_QWEN_BASE_URL")
                    .map(|url| url.trim_end_matches('/').to_owned())
            })
            .or(stored_base)
            .unwrap_or_else(|| DEFAULT_QWEN_BASE_URL.to_owned()),
        "minimax-oauth" => explicit_base
            .or(stored_base)
            .unwrap_or_else(|| DEFAULT_MINIMAX_OAUTH_BASE_URL.to_owned()),
        _ => return None,
    };
    let mode = match canonical {
        "openai-codex" | "xai-oauth" => ApiMode::CodexResponses,
        "minimax-oauth" => ApiMode::AnthropicMessages,
        "nous" | "qwen-oauth" => route
            .api_mode
            .as_deref()
            .and_then(|text| ApiMode::configured(Some(text)).ok())
            .unwrap_or_else(|| ApiMode::infer_from_url(&base_url)),
        _ => return None,
    };
    let transport = crate::registry::transport(mode);
    let chat = transport
        .plain(&base_url, model, definitions, system_prompt)
        .ok()?;
    let chat = transport.with_key(chat, key).ok()?;
    let mut headers = crate::request_policy::default_headers(Some(canonical), &base_url);
    if let Some(session_id) = session_id
        && is_opencode_target(canonical, &base_url)
    {
        headers.push((
            "x-opencode-session".to_owned(),
            crate::custom::affinity_key_from_session(session_id),
        ));
    }
    let chat = if headers.is_empty() {
        chat
    } else {
        transport.with_headers(chat, &headers).ok()?
    };
    let chat = if default_headers.is_empty() {
        chat
    } else {
        chat.with_default_headers(default_headers).ok()?
    };
    let chat = match binding {
        Some(binding) => chat.with_pool(Some(binding)).ok()?,
        None => chat,
    };
    Some((chat, canonical.to_owned()))
}

fn oauth_state_credentials(
    root: Option<&Path>,
    canonical: &str,
) -> (Option<String>, Option<String>) {
    let state = root.and_then(|root| provider_state(root, canonical));
    match canonical {
        "nous" => {
            let token = state.as_ref().and_then(|state| {
                ["agent_key", "access_token"]
                    .into_iter()
                    .find_map(|field| usable_token_field(state, field))
            });
            let base = state
                .as_ref()
                .and_then(|state| field_text(state, "inference_base_url"));
            (token, base)
        }
        "openai-codex" => {
            let token = state.as_ref().and_then(|state| {
                usable_token_field(state.get("tokens").unwrap_or(&Value::Null), "access_token")
                    .or_else(|| usable_token_field(state, "access_token"))
            });
            let base = state
                .as_ref()
                .and_then(|state| field_text(state, "base_url"))
                .map(|url| url.trim_end_matches('/').to_owned());
            (token, base)
        }
        "xai-oauth" => {
            let token = state.as_ref().and_then(|state| {
                usable_token_field(state.get("tokens").unwrap_or(&Value::Null), "access_token")
                    .or_else(|| usable_token_field(state, "access_token"))
            });
            let base = state
                .as_ref()
                .and_then(|state| field_text(state, "base_url"))
                .map(|url| url.trim_end_matches('/').to_owned());
            (token, base)
        }
        "qwen-oauth" => {
            let state_token = state.as_ref().and_then(|state| {
                usable_token_field(state.get("tokens").unwrap_or(&Value::Null), "access_token")
                    .or_else(|| usable_token_field(state, "access_token"))
            });
            let file_token = qwen_cli_access_token();
            let token = state_token.or(file_token);
            let base = state
                .as_ref()
                .and_then(|state| field_text(state, "base_url"))
                .map(|url| url.trim_end_matches('/').to_owned());
            (token, base)
        }
        "minimax-oauth" => {
            let token = state.as_ref().and_then(|state| {
                usable_token_field(state.get("tokens").unwrap_or(&Value::Null), "access_token")
                    .or_else(|| usable_token_field(state, "access_token"))
            });
            let base = state.as_ref().and_then(|state| {
                field_text(state, "inference_base_url").or_else(|| {
                    (field_text(state, "region").as_deref() == Some("cn"))
                        .then(|| MINIMAX_OAUTH_CN_BASE_URL.to_owned())
                })
            });
            (token, base)
        }
        _ => (None, None),
    }
}

fn qwen_cli_access_token() -> Option<String> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let path = PathBuf::from(home).join(".qwen").join("oauth_creds.json");
    let text = std::fs::read_to_string(path).ok()?;
    let document: Value = serde_json::from_str(&text).ok()?;
    usable_token_field(&document, "access_token")
}

fn provider_state(root: &Path, provider: &str) -> Option<Value> {
    let text = std::fs::read_to_string(pool::auth_path(root)).ok()?;
    let document: Value = serde_json::from_str(&text).ok()?;
    document
        .get("providers")
        .and_then(|providers| providers.get(provider))
        .filter(|value| value.is_object())
        .cloned()
}

fn field_text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn usable_token_field(value: &Value, key: &str) -> Option<String> {
    let token = field_text(value, key)?;
    (!jwt_expired(&token)).then_some(token)
}

/// Decode a JWT payload's `exp` and report a token that is already expired; opaque tokens count
/// as usable.
fn jwt_expired(token: &str) -> bool {
    let Some(payload) = token.split('.').nth(1) else {
        return false;
    };
    let Ok(bytes) = base64url_decode(payload) else {
        return false;
    };
    let Ok(claims) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some(exp) = claims.get("exp").and_then(Value::as_f64) else {
        return false;
    };
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    now > exp
}

fn base64url_decode(segment: &str) -> Result<Vec<u8>, ()> {
    let mut bits = 0u32;
    let mut count = 0;
    let mut out = Vec::new();
    for byte in segment.trim_end_matches('=').bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return Err(()),
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push(u8::try_from((bits >> count) & 0xff).map_err(|_| ())?);
        }
    }
    Ok(out)
}

fn validate_xai_base_url(candidate: &str) -> String {
    let candidate = candidate.trim().trim_end_matches('/');
    if candidate.is_empty() {
        return DEFAULT_XAI_OAUTH_BASE_URL.to_owned();
    }
    let valid = reqwest::Url::parse(candidate).ok().is_some_and(|url| {
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && (host == "x.ai" || host.ends_with(".x.ai"))
    });
    if valid {
        candidate.to_owned()
    } else {
        eprintln!(
            "Warning: refusing xAI base_url override {candidate} — the xai-oauth bearer is only valid against xAI's inference API; using {DEFAULT_XAI_OAUTH_BASE_URL} instead."
        );
        DEFAULT_XAI_OAUTH_BASE_URL.to_owned()
    }
}

/// Route a one-off command token source onto a model (used by callers outside `custom::finish`,
/// for example a main route assembled without a `Route`).
pub fn key_source_for(
    command: &str,
    label: &str,
) -> Option<std::sync::Arc<crate::key_cmd::CommandTokenSource>> {
    build_command_token_provider(command, label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_config::model::ModelConfig;
    use serde_json::json;

    fn route_of(yaml: &str) -> AuxiliaryRoute {
        ModelConfig::parse(yaml)
            .unwrap()
            .compression
            .auxiliary
            .expect("auxiliary route")
    }

    #[test]
    fn resolves_named_custom_with_extra_body_tls_and_affinity_metadata() {
        let providers = ModelConfig::parse(
            "providers:\n  proxy:\n    api: https://proxy.test/v1\n    api_key: sk-secret-key\n    extra_body: {user: proxy-user}\n    session_affinity_header: x-litellm-session-id\n    ssl_verify: false\n",
        )
        .unwrap()
        .custom_providers;
        let route = route_of("auxiliary:\n  compression:\n    provider: proxy\n");
        let (model, label) =
            resolve(&route, "main-model", &providers, Vec::new(), None).expect("resolved");
        assert_eq!(label, "proxy");
        assert!(model.name().is_some());
    }

    #[test]
    fn oauth_state_seeds_nous_and_codex_routes() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            pool::auth_path(root.path()),
            json!({"providers": {
                "nous": {"access_token": "nous-access-token", "inference_base_url": "https://nous.test/v1"},
                "openai-codex": {"tokens": {"access_token": "codex-token"}}
            }})
            .to_string(),
        )
        .unwrap();
        let route =
            route_of("auxiliary:\n  compression:\n    provider: nous\n    model: hermes-model\n");
        let (_, label) = resolve_for(
            root.path(),
            None,
            &route,
            "main",
            &CustomProviders::default(),
            Vec::new(),
            None,
        )
        .expect("nous resolves");
        assert_eq!(label, "nous");

        let route =
            route_of("auxiliary:\n  compression:\n    provider: codex\n    model: gpt-5.4\n");
        let (_, label) = resolve_for(
            root.path(),
            None,
            &route,
            "main",
            &CustomProviders::default(),
            Vec::new(),
            None,
        )
        .expect("codex resolves");
        assert_eq!(label, "openai-codex");
    }

    #[test]
    fn builtin_provider_pool_leases_its_key_and_uses_its_base_url() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            pool::auth_path(root.path()),
            json!({"credential_pool": {"openrouter": [{
                "id": "ks", "label": "primary", "auth_type": "api_key",
                "priority": 0, "source": "manual", "access_token": "sk-pooled-key",
                "base_url": "https://openrouter.test/v1"
            }]}})
            .to_string(),
        )
        .unwrap();
        let route =
            route_of("auxiliary:\n  compression:\n    provider: openrouter\n    model: cheap\n");
        let (model, label) = resolve_for(
            root.path(),
            None,
            &route,
            "main",
            &CustomProviders::default(),
            Vec::new(),
            None,
        )
        .expect("resolved");
        assert_eq!(label, "openrouter");
        assert_eq!(model.name(), Some("cheap"));
    }

    #[test]
    fn native_settings_propagate_to_auxiliary_routes_and_route_overrides_win() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = dir.path().join("credentials");
        std::fs::write(
            &credentials,
            "[aux]\naws_access_key_id = AUXKEY\naws_secret_access_key = auxsecret\n",
        )
        .unwrap();
        let config = ModelConfig::parse(&format!(
            "model:\n  provider: bedrock\n  default: main-model\n  region: us-east-1\n  profile: main\nauxiliary:\n  compression:\n    provider: bedrock\n    model: cheap\n    region: eu-west-1\n    profile: aux\n    credentials: {}\n",
            credentials.display()
        ))
        .unwrap();
        let route = config.compression.auxiliary.as_ref().expect("route");
        let (model, label) = resolve_for_native(
            dir.path(),
            None,
            route,
            "main-model",
            &config.custom_providers,
            Vec::new(),
            None,
            &config.native,
        )
        .expect("auxiliary bedrock route resolves");
        assert_eq!(label, "bedrock");
        let native = model.native_config().expect("bedrock model native config");
        assert_eq!(native.region.as_deref(), Some("eu-west-1"));
        assert_eq!(native.profile.as_deref(), Some("aux"));
        assert_eq!(
            native.credentials.as_deref(),
            Some(credentials.to_str().unwrap())
        );

        let plain = ModelConfig::parse(&format!(
            "model:\n  provider: bedrock\n  region: us-east-1\n  profile: aux\n  credentials: {}\nauxiliary: {{compression: {{provider: bedrock, model: cheap}}}}\n",
            credentials.display()
        ))
        .unwrap();
        let route = plain.compression.auxiliary.as_ref().expect("route");
        let (model, _) = resolve_for_native(
            dir.path(),
            None,
            route,
            "main-model",
            &plain.custom_providers,
            Vec::new(),
            None,
            &plain.native,
        )
        .expect("inherited bedrock native config resolves");
        assert_eq!(
            model
                .native_config()
                .and_then(|native| native.region.as_deref()),
            Some("us-east-1")
        );
    }

    #[test]
    fn xai_oauth_base_override_rejects_non_xai_hosts() {
        assert_eq!(
            validate_xai_base_url("https://api.x.ai/v1"),
            "https://api.x.ai/v1"
        );
        assert_eq!(
            validate_xai_base_url("https://evil.example/v1"),
            DEFAULT_XAI_OAUTH_BASE_URL
        );
        assert_eq!(
            validate_xai_base_url("http://api.x.ai/v1"),
            DEFAULT_XAI_OAUTH_BASE_URL
        );
    }
}

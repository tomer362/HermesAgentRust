//! Azure Foundry / Azure OpenAI request shaping shared by the OpenAI-compatible adapters.
//!
//! `model.provider: azure-foundry` (or any `*.azure.com` endpoint) changes three details:
//! authentication uses `api-key` for OpenAI-style API-key calls (or `Authorization: Bearer`
//! for Entra ID and the Anthropic-compatible route), the per-resource `api-version` query is
//! preserved/attached, and a configured deployment names the model (and the legacy
//! `/openai/deployments/{deployment}/…` path when the endpoint is not a `/v1` base).

use anyhow::Result;
use reqwest::Url;

use hermes_config::model::NativeConfig;

use crate::api_mode::ApiMode;

pub(super) const DEFAULT_AZURE_ANTHROPIC_VERSION: &str = "2025-04-15";
const DEFAULT_AZURE_OPENAI_VERSION: &str = "2025-04-01-preview";

pub(super) fn is_azure_foundry(provider: Option<&str>, base_url: &str) -> bool {
    if let Some(provider) = provider {
        let normalized = hermes_config::providers::normalize_name(provider.trim());
        if normalized == "azure-foundry" {
            return true;
        }
        let resolved = crate::request_policy::resolve_profile_name(Some(provider), base_url);
        if resolved.as_deref() == Some("azure-foundry") {
            return true;
        }
    }
    let Ok(url) = Url::parse(base_url.trim()) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    host == "azure.com" || host.ends_with(".azure.com")
}

pub(super) fn auth_mode(native: &NativeConfig) -> String {
    native
        .auth_mode
        .as_deref()
        .unwrap_or("api_key")
        .trim()
        .to_ascii_lowercase()
}

/// Whether an Azure OpenAI-style call should send `Authorization: Bearer` rather than `api-key`.
pub(super) fn uses_bearer_auth(native: &NativeConfig) -> bool {
    matches!(
        auth_mode(native).as_str(),
        "entra_id" | "entra-id" | "entra" | "bearer" | "oauth"
    )
}

/// Effective wire model name: an explicit deployment overrides the configured model name on Azure.
pub(super) fn wire_model(
    provider: Option<&str>,
    base_url: &str,
    model: &str,
    native: &NativeConfig,
    main_model: &str,
) -> String {
    if is_azure_foundry(provider, base_url)
        && model == main_model
        && let Some(deployment) = native
            .deployment
            .as_deref()
            .map(str::trim)
            .filter(|deployment| !deployment.is_empty())
    {
        return deployment.to_owned();
    }
    model.to_owned()
}

fn trim_trailing_slash(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    if path.is_empty() { "/" } else { path }
}

/// Build the Azure endpoint for one resource (`chat/completions`, `responses`, or `messages`).
/// Returns `None` when the configured URL is empty/unparseable.
pub(super) fn endpoint(
    base_url: &str,
    resource: &str,
    mode: ApiMode,
    native: &NativeConfig,
    default_version: Option<&str>,
) -> Result<Url> {
    let mut url = Url::parse(base_url.trim())?;
    let configured_version = url
        .query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case("api-version"))
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty());
    url.set_query(None);
    let base_path = trim_trailing_slash(url.path()).to_owned();
    let mut path = if mode == ApiMode::AnthropicMessages || resource == "v1/messages" {
        let stripped = base_path
            .strip_suffix("/v1")
            .unwrap_or(&base_path)
            .trim_end_matches('/');
        if stripped.is_empty() {
            "/v1/messages".to_owned()
        } else {
            format!("{stripped}/v1/messages")
        }
    } else {
        let deployment = native
            .deployment
            .as_deref()
            .map(str::trim)
            .filter(|deployment| !deployment.is_empty());
        if base_path.contains("/deployments/") || base_path.ends_with("/v1") {
            format!("{base_path}/{resource}")
        } else if let Some(deployment) = deployment {
            if base_path == "/" {
                format!("/openai/deployments/{deployment}/{resource}")
            } else if base_path.to_ascii_lowercase().ends_with("/openai") {
                format!("{base_path}/deployments/{deployment}/{resource}")
            } else {
                format!("{base_path}/{resource}")
            }
        } else if base_path == "/" {
            format!("/{resource}")
        } else {
            format!("{base_path}/{resource}")
        }
    };
    if path.contains("//") {
        path = path.replace("//", "/");
    }
    url.set_path(&path);
    let version = native
        .api_version
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or(configured_version)
        .or_else(|| {
            if default_version.is_some() {
                default_version.map(str::to_owned)
            } else if path.contains("/deployments/") {
                Some(DEFAULT_AZURE_OPENAI_VERSION.to_owned())
            } else {
                None
            }
        });
    if let Some(version) = version {
        url.query_pairs_mut().append_pair("api-version", &version);
    }
    Ok(url)
}

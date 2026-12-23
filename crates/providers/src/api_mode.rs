//! `api_mode` resolution: which wire protocol a route speaks.

use anyhow::Result;
use reqwest::Url;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApiMode {
    ChatCompletions,
    AnthropicMessages,
    CodexResponses,
    BedrockConverse,
    GeminiNative,
}

impl ApiMode {
    /// The `api_mode` spelling stored in config and session rows.
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::AnthropicMessages => "anthropic_messages",
            Self::CodexResponses => "codex_responses",
            Self::BedrockConverse => "bedrock_converse",
            Self::GeminiNative => "gemini_native",
        }
    }

    pub fn resolve(
        cli_mode: Option<Self>,
        configured_mode: Option<&str>,
        base_url: &str,
    ) -> Result<Self> {
        if let Some(mode) = cli_mode {
            return Ok(mode);
        }
        if let Some(mode) = configured_mode {
            return Self::configured(Some(mode));
        }
        Ok(Self::infer_from_url(base_url))
    }

    /// Provider-aware resolution: explicit CLI, then configured `api_mode`, then the provider
    /// profile's declared mode, then URL/endpoint inference. Azure Foundry's GPT-5.x/codex/o-series
    /// deployments upgrade from `chat_completions` to `codex_responses` unless the caller selected
    /// Anthropic Messages.
    pub fn resolve_for(
        provider: Option<&str>,
        cli_mode: Option<Self>,
        configured_mode: Option<&str>,
        base_url: &str,
        model: Option<&str>,
    ) -> Result<Self> {
        if let Some(mode) = cli_mode {
            return Ok(mode);
        }
        if let Some(mode) = configured_mode {
            return Self::configured(Some(mode));
        }
        let profile = provider
            .map(str::trim)
            .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("auto"))
            .map(hermes_config::providers::normalize_name)
            .and_then(|name| {
                crate::registry::route_profile(&name).or_else(|| crate::registry::profile(&name))
            });
        if let Some(profile) = profile {
            if profile.name == "azure-foundry" {
                if path_is_anthropic(base_url) {
                    return Ok(Self::AnthropicMessages);
                }
                if model.is_some_and(azure_model_prefers_responses) {
                    return Ok(Self::CodexResponses);
                }
                return Ok(Self::infer_from_url(base_url));
            }
            if matches!(profile.name, "gemini" | "vertex")
                && is_gemini_openai_compat_base_url(base_url)
            {
                return Ok(Self::ChatCompletions);
            }
            if let Some(mode) = crate::registry::declared_api_mode(profile) {
                return Ok(mode);
            }
        }
        Ok(Self::infer_from_url(base_url))
    }

    pub fn configured(value: Option<&str>) -> Result<Self> {
        match value.map(str::to_ascii_lowercase).as_deref() {
            None
            | Some(
                "chat_completions" | "openai" | "openai_chat" | "openai-chat" | "chat-completions"
                | "chatcompletions",
            ) => Ok(Self::ChatCompletions),
            Some("anthropic_messages" | "anthropic" | "anthropic-messages" | "messages") => {
                Ok(Self::AnthropicMessages)
            }
            Some("codex_responses" | "responses") => Ok(Self::CodexResponses),
            Some(
                "bedrock_converse" | "bedrock-converse" | "bedrock" | "converse" | "aws-bedrock",
            ) => Ok(Self::BedrockConverse),
            Some(
                "gemini_native" | "gemini-native" | "gemini" | "generate_content"
                | "generate-content" | "generatecontent" | "vertex_native" | "vertex-native"
                | "vertex" | "google",
            ) => Ok(Self::GeminiNative),
            _ => anyhow::bail!("unsupported profile model.api_mode"),
        }
    }

    pub fn infer_from_url(base_url: &str) -> Self {
        let Ok(url) = Url::parse(base_url.trim()) else {
            return Self::ChatCompletions;
        };
        let hostname = url
            .host_str()
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        match hostname.as_str() {
            "api.anthropic.com" => return Self::AnthropicMessages,
            "api.x.ai" | "api.meta.ai" | "api.router.com" => return Self::CodexResponses,
            // This host is explicitly pinned to Chat Completions by the upstream helper.
            "api.actual.inc" => return Self::ChatCompletions,
            _ => {}
        }
        if hostname == "api.openai.com" || hostname.ends_with(".api.openai.com") {
            return Self::CodexResponses;
        }
        if hostname == "bedrock-runtime.amazonaws.com"
            || hostname.starts_with("bedrock-runtime.")
                && host_ends_with(&hostname, "amazonaws.com")
        {
            return Self::BedrockConverse;
        }
        if hostname == "generativelanguage.googleapis.com"
            || hostname == "aiplatform.googleapis.com"
            || host_ends_with(&hostname, "aiplatform.googleapis.com")
            || hostname.ends_with("-aiplatform.googleapis.com")
        {
            if is_gemini_openai_compat_base_url(base_url) {
                return Self::ChatCompletions;
            }
            return Self::GeminiNative;
        }
        let path = url.path().to_ascii_lowercase();
        let path = path.trim_end_matches('/');
        if path.ends_with("/anthropic")
            || path.ends_with("/anthropic/v1")
            || (hostname == "api.kimi.com" && path.contains("/coding"))
        {
            return Self::AnthropicMessages;
        }
        Self::ChatCompletions
    }
}

fn host_ends_with(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

pub(crate) fn is_gemini_openai_compat_base_url(base_url: &str) -> bool {
    let normalized = base_url.trim().trim_end_matches('/').to_ascii_lowercase();
    normalized.ends_with("/openai")
}

fn path_is_anthropic(base_url: &str) -> bool {
    let Ok(url) = Url::parse(base_url.trim()) else {
        return false;
    };
    let path = url.path().to_ascii_lowercase();
    let path = path.trim_end_matches('/');
    path.ends_with("/anthropic") || path.contains("/anthropic/")
}

fn azure_model_prefers_responses(model: &str) -> bool {
    let bare = model
        .trim()
        .to_ascii_lowercase()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_owned();
    bare.starts_with("codex")
        || bare.starts_with("gpt-5")
        || ["o1", "o3", "o4"]
            .iter()
            .any(|prefix| bare.starts_with(prefix))
}

#[cfg(test)]
mod api_mode_tests {
    use super::ApiMode;

    #[test]
    fn infers_pinned_native_modes_without_matching_lookalikes_or_path_spoofs() {
        for url in [
            "https://api.anthropic.com/v1",
            "https://gateway.example/anthropic",
            "https://gateway.example/anthropic/v1/",
            "https://api.kimi.com/coding",
        ] {
            assert_eq!(
                ApiMode::infer_from_url(url),
                ApiMode::AnthropicMessages,
                "{url}"
            );
        }
        for url in [
            "https://api.openai.com/v1",
            "https://us.api.openai.com/v1",
            "https://api.x.ai/v1",
            "https://api.meta.ai/v1",
            "https://api.router.com/v1",
        ] {
            assert_eq!(
                ApiMode::infer_from_url(url),
                ApiMode::CodexResponses,
                "{url}"
            );
        }
        for url in [
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            "http://127.0.0.1:9",
        ] {
            let expected = if url.starts_with("https://bedrock") {
                ApiMode::BedrockConverse
            } else {
                ApiMode::ChatCompletions
            };
            assert_eq!(ApiMode::infer_from_url(url), expected, "{url}");
        }
        for url in [
            "https://generativelanguage.googleapis.com/v1beta",
            "https://generativelanguage.googleapis.com/v1beta/openai",
            "https://us-central1-aiplatform.googleapis.com/v1beta1/publishers/google",
        ] {
            let expected = if url.ends_with("/openai") {
                ApiMode::ChatCompletions
            } else {
                ApiMode::GeminiNative
            };
            assert_eq!(ApiMode::infer_from_url(url), expected, "{url}");
        }
        for url in [
            "https://api.actual.inc/v1",
            "https://custom.example/v1",
            "https://api.anthropic.com.attacker.test/v1",
            "https://api.openai.com.attacker.test/v1",
            "https://proxy.example/api.anthropic.com/v1",
            "https://proxy.example/api.openai.com/v1",
            "https://api.kimi.com.attacker.test/coding",
            "https://bedrock-runtime.attacker.test/x",
        ] {
            assert_eq!(
                ApiMode::infer_from_url(url),
                ApiMode::ChatCompletions,
                "{url}"
            );
        }
    }

    #[test]
    fn explicit_cli_and_profile_modes_precede_url_inference() {
        assert_eq!(
            ApiMode::resolve(
                Some(ApiMode::ChatCompletions),
                Some("anthropic"),
                "https://api.openai.com/v1",
            )
            .unwrap(),
            ApiMode::ChatCompletions,
        );
        assert_eq!(
            ApiMode::resolve(None, Some("anthropic"), "https://api.openai.com/v1",).unwrap(),
            ApiMode::AnthropicMessages,
        );
        assert_eq!(
            ApiMode::configured(Some("bedrock_converse")).unwrap(),
            ApiMode::BedrockConverse
        );
        assert_eq!(
            ApiMode::configured(Some("gemini_native")).unwrap(),
            ApiMode::GeminiNative
        );
    }

    #[test]
    fn provider_aware_resolution_selects_native_adapters_and_azure_upgrade() {
        for provider in ["bedrock", "aws"] {
            assert_eq!(
                ApiMode::resolve_for(Some(provider), None, None, "http://127.0.0.1:9", Some("m"))
                    .unwrap(),
                ApiMode::BedrockConverse
            );
        }
        for provider in ["gemini", "google", "vertex", "google-vertex"] {
            assert_eq!(
                ApiMode::resolve_for(Some(provider), None, None, "http://127.0.0.1:9", Some("m"))
                    .unwrap(),
                ApiMode::GeminiNative
            );
        }
        assert_eq!(
            ApiMode::resolve_for(
                Some("gemini"),
                None,
                None,
                "https://generativelanguage.googleapis.com/v1beta/openai",
                Some("m")
            )
            .unwrap(),
            ApiMode::ChatCompletions
        );
        assert_eq!(
            ApiMode::resolve_for(
                Some("azure-foundry"),
                None,
                None,
                "https://r.openai.azure.com/openai/v1",
                Some("gpt-5.4")
            )
            .unwrap(),
            ApiMode::CodexResponses
        );
        assert_eq!(
            ApiMode::resolve_for(
                Some("azure-foundry"),
                None,
                Some("anthropic_messages"),
                "https://r.services.ai.azure.com/anthropic",
                Some("claude-sonnet-4-6")
            )
            .unwrap(),
            ApiMode::AnthropicMessages
        );
        assert_eq!(
            ApiMode::resolve_for(
                Some("azure-foundry"),
                None,
                None,
                "https://r.services.ai.azure.com/anthropic",
                Some("claude-sonnet-4-6")
            )
            .unwrap(),
            ApiMode::AnthropicMessages
        );
    }
}

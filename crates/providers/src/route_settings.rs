//! Provider-derived runtime route settings: credential-derived base URLs, default output caps,
//! fixed/omitted temperature and helper predicates shared by route builders and auxiliary
//! calls (`providers/base.py::runtime_base_url`, `get_max_tokens`, `fixed_temperature` and
//! `agent/auxiliary_client.py::_fixed_temperature_for_model`).

use std::path::Path;

use sha2::{Digest, Sha256};

use crate::provider_data;
use crate::request_policy::resolve_profile_name;

pub const KIMI_CODE_BASE_URL: &str = "https://api.kimi.com/coding";
pub const DEFAULT_ACTUAL_BASE_URL: &str = "https://api.actual.inc/v1";

/// `is_actual_local_base_url`: Actual's loopback local API endpoint.
pub fn is_actual_local_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    matches!(
        url.host_str()
            .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
            .as_deref(),
        Some("localhost" | "127.0.0.1" | "::1" | "0.0.0.0")
    )
}

/// `normalize_actual_base_url`: hosted `api.actual.inc` and the loopback local server both expose
/// a `/v1` OpenAI-compatible surface; other URLs are returned without a trailing slash.
pub fn normalize_actual_base_url(base_url: &str) -> String {
    let url = base_url.trim().trim_end_matches('/');
    if url.is_empty() {
        return DEFAULT_ACTUAL_BASE_URL.to_owned();
    }
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return url.to_owned();
    };
    let host = parsed
        .host_str()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .trim_end_matches('.')
        .to_owned();
    let path = parsed.path().trim_end_matches('/');
    if matches!(path, "" | "/") && (host == "api.actual.inc" || is_actual_local_base_url(url)) {
        return format!("{url}/v1");
    }
    url.to_owned()
}

/// First 16 hex characters of SHA-256, the non-secret key fingerprint used by Z.AI's detected
/// endpoint cache (`auth_zai_kimi.py`).
pub fn secret_key_hash(api_key: &str) -> String {
    let digest = Sha256::digest(api_key.as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Z.AI's cached detected endpoint from `<profile_root>/auth.json` `providers.zai.detected_endpoint`.
pub fn zai_cached_base_url(profile_root: &Path, api_key: &str, default_url: &str) -> String {
    let Ok(text) = std::fs::read_to_string(crate::auth_store::auth_path(profile_root)) else {
        return default_url.to_owned();
    };
    let Ok(document) =
        serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
    else {
        return default_url.to_owned();
    };
    let Some(cached) = document
        .get("providers")
        .and_then(|providers| providers.get("zai"))
        .and_then(|state| state.get("detected_endpoint"))
    else {
        return default_url.to_owned();
    };
    let key_hash = secret_key_hash(api_key);
    let matches_key = cached
        .get("key_hash")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|value| value == key_hash);
    if !matches_key {
        return default_url.to_owned();
    }
    let base_url = cached
        .get("base_url")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(base_url) = base_url else {
        return default_url.to_owned();
    };
    let fresh_order = cached
        .get("probe_order")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|value| value == "coding-first")
        || cached
            .get("endpoint_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| value.starts_with("coding-"));
    let recheck_after = cached
        .get("recheck_after")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0);
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    if fresh_order || recheck_after > now {
        base_url.trim_end_matches('/').to_owned()
    } else {
        default_url.to_owned()
    }
}

/// `ProviderProfile.runtime_base_url`: credential-derived endpoint override, else the configured
/// env URL, else the caller's default. Pure for every provider except Z.AI's cached detection,
/// which reads the active profile's `auth.json` and never performs network I/O.
pub fn runtime_base_url(
    provider: Option<&str>,
    api_key: &str,
    default: &str,
    env_url: &str,
) -> String {
    let env_trimmed = env_url.trim();
    let env_url_clean = env_trimmed.trim_end_matches('/');
    let canonical = resolve_profile_name(
        provider,
        if env_trimmed.is_empty() {
            default
        } else {
            env_trimmed
        },
    );
    match canonical.as_deref() {
        Some("kimi-coding" | "kimi-coding-cn") => {
            if !env_url_clean.is_empty() {
                return env_url_clean.to_owned();
            }
            if api_key.trim().starts_with("sk-kimi-") {
                return KIMI_CODE_BASE_URL.to_owned();
            }
            default.trim().trim_end_matches('/').to_owned()
        }
        Some("lmstudio") => {
            crate::registry::normalize_lmstudio_base_url(if env_url_clean.is_empty() {
                default
            } else {
                env_url_clean
            })
        }
        Some("actual") => normalize_actual_base_url(if env_url_clean.is_empty() {
            default
        } else {
            env_url_clean
        }),
        Some("zai") => {
            if !env_url_clean.is_empty() || api_key.trim().is_empty() {
                return if env_url_clean.is_empty() {
                    default.trim_end_matches('/').to_owned()
                } else {
                    env_url_clean.to_owned()
                };
            }
            match hermes_config::credentials::active_root() {
                Some(root) => zai_cached_base_url(&root, api_key, default),
                None => default.trim_end_matches('/').to_owned(),
            }
        }
        _ => {
            if !env_url_clean.is_empty() {
                env_url_clean.to_owned()
            } else {
                default.trim_end_matches('/').to_owned()
            }
        }
    }
}

/// Bare lowercased model slug with any `vendor/` prefix stripped (`_bare_model`).
pub fn bare_model(model: &str) -> String {
    model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Provider-declared default max output tokens (`ProviderProfile.default_max_tokens` and the
/// OpenCode Go per-model override).
pub fn default_max_tokens(provider: Option<&str>, base_url: &str, model: &str) -> Option<u32> {
    let profile = resolve_profile_name(provider, base_url)?;
    let data = provider_data::provider_data(&profile)
        .or_else(|| provider_data::resolve_provider_data(&profile))?;
    if profile == "opencode-go" && bare_model(model) == "mimo-v2.5-pro" {
        return Some(131_072);
    }
    data.default_max_tokens
}

/// How a provider treats a requested temperature (`fixed_temperature` / OMIT_TEMPERATURE).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TemperaturePolicy {
    /// Pass through the caller's requested temperature, if any.
    Default,
    /// Omit `temperature` entirely (Kimi, OpenAI reasoning families, Gemini 3.6+).
    Omit,
    /// Force this temperature regardless of the caller's value.
    Fixed(f64),
}

/// `gemini_version`: `(major, minor)` of a Gemini id, `(0, 0)` when absent/unversioned.
pub fn gemini_version(model: &str) -> (u64, u64) {
    let bare = crate::native::bare_gemini_model_id(model).to_ascii_lowercase();
    let Some(rest) = bare.strip_prefix("gemini-") else {
        return (0, 0);
    };
    let mut chars = rest.chars().peekable();
    let mut major = String::new();
    while chars.peek().is_some_and(char::is_ascii_digit) {
        major.push(chars.next().unwrap_or_default());
    }
    if major.is_empty() {
        return (0, 0);
    }
    let mut minor = String::new();
    if chars.peek() == Some(&'.') {
        chars.next();
        while chars.peek().is_some_and(char::is_ascii_digit) {
            minor.push(chars.next().unwrap_or_default());
        }
    }
    (major.parse().unwrap_or(0), minor.parse().unwrap_or(0))
}

/// `gemini_sampling_deprecated`: Gemini 3.6+ ignores temperature/top_p/top_k.
pub fn gemini_sampling_deprecated(model: &str) -> bool {
    gemini_version(model) >= (3, 6)
}

/// `_is_kimi_model`: any Kimi / Moonshot model, which manages temperature server-side.
pub fn is_kimi_model(model: &str) -> bool {
    let bare = bare_model(model);
    bare.starts_with("kimi-") || bare == "kimi"
}

/// `_is_openai_default_temperature_only`: reasoning families that reject non-default temperature.
pub fn is_openai_default_temperature_only(model: &str) -> bool {
    let bare = bare_model(model);
    bare.starts_with("gpt-5") && !bare.starts_with("gpt-5-chat")
        || bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
}

/// `_is_arcee_trinity_thinking`.
pub fn is_arcee_trinity_thinking(model: &str) -> bool {
    bare_model(model) == "trinity-large-thinking"
}

/// `fixed_temperature` for a route/model: profile OMIT, Kimi, OpenAI default-only families,
/// Gemini 3.6+ and Arcee Trinity Large Thinking (0.5).
pub fn fixed_temperature(provider: Option<&str>, base_url: &str, model: &str) -> TemperaturePolicy {
    if let Some(profile) = resolve_profile_name(provider, base_url)
        && let Some(data) = provider_data::provider_data(&profile)
        && data.omit_temperature
    {
        return TemperaturePolicy::Omit;
    }
    if is_kimi_model(model)
        || is_openai_default_temperature_only(model)
        || gemini_sampling_deprecated(model)
    {
        return TemperaturePolicy::Omit;
    }
    if is_arcee_trinity_thinking(model) {
        return TemperaturePolicy::Fixed(0.5);
    }
    TemperaturePolicy::Default
}

/// Resolve a caller-requested temperature through the route's fixed/omit policy.
pub fn resolve_temperature(
    provider: Option<&str>,
    base_url: &str,
    model: &str,
    requested: Option<f64>,
) -> Option<f64> {
    match fixed_temperature(provider, base_url, model) {
        TemperaturePolicy::Omit => None,
        TemperaturePolicy::Fixed(value) => Some(value),
        TemperaturePolicy::Default => requested,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kimi_code_keys_route_to_the_coding_endpoint_and_env_wins() {
        assert_eq!(
            runtime_base_url(
                Some("kimi-coding"),
                "sk-kimi-test",
                "https://api.moonshot.ai/v1",
                ""
            ),
            KIMI_CODE_BASE_URL
        );
        assert_eq!(
            runtime_base_url(
                Some("kimi-coding"),
                "legacy-key",
                "https://api.moonshot.ai/v1",
                ""
            ),
            "https://api.moonshot.ai/v1"
        );
        assert_eq!(
            runtime_base_url(
                Some("kimi-coding"),
                "sk-kimi-test",
                "https://api.moonshot.ai/v1",
                "https://proxy.example/v1/"
            ),
            "https://proxy.example/v1"
        );
        assert_eq!(
            runtime_base_url(
                Some("kimi-coding-cn"),
                "sk-kimi-test",
                "https://api.moonshot.cn/v1",
                ""
            ),
            KIMI_CODE_BASE_URL
        );
    }

    #[test]
    fn lmstudio_and_actual_normalize_root_urls() {
        assert_eq!(
            runtime_base_url(
                Some("lmstudio"),
                "",
                "http://127.0.0.1:1234/v1",
                "http://host:1234/api/v1"
            ),
            "http://host:1234/v1"
        );
        assert_eq!(
            normalize_actual_base_url("https://api.actual.inc"),
            DEFAULT_ACTUAL_BASE_URL
        );
        assert_eq!(
            normalize_actual_base_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080/v1"
        );
        assert_eq!(
            normalize_actual_base_url("http://localhost:8080/"),
            "http://localhost:8080/v1"
        );
        assert_eq!(
            normalize_actual_base_url("https://actual.example/v1"),
            "https://actual.example/v1"
        );
    }

    #[test]
    fn zai_cached_endpoint_only_matches_key_hash_and_fresh_order() {
        let dir = tempfile::tempdir().unwrap();
        let key = "glm-cache-test";
        let default = "https://api.z.ai/api/paas/v4";
        std::fs::write(
            crate::auth_store::auth_path(dir.path()),
            serde_json::json!({
                "providers": {
                    "zai": {
                        "detected_endpoint": {
                            "base_url": "https://endpoint.example/v1",
                            "endpoint_id": "cn",
                            "key_hash": secret_key_hash(key),
                            "probe_order": "coding-first",
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            zai_cached_base_url(dir.path(), key, default),
            "https://endpoint.example/v1"
        );
        assert_eq!(zai_cached_base_url(dir.path(), "other", default), default);
        std::fs::write(
            crate::auth_store::auth_path(dir.path()),
            serde_json::json!({
                "providers": {
                    "zai": {
                        "detected_endpoint": {
                            "base_url": "https://stale.example/v1",
                            "endpoint_id": "global",
                            "key_hash": secret_key_hash(key),
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(zai_cached_base_url(dir.path(), key, default), default);
    }

    #[test]
    fn default_max_tokens_matches_provider_profiles_and_overrides() {
        assert_eq!(
            default_max_tokens(Some("kimi-coding"), "https://api.moonshot.ai/v1", "kimi-k3"),
            Some(32_000)
        );
        assert_eq!(
            default_max_tokens(Some("meta-ai"), "https://api.meta.ai/v1", "muse-spark-1.2"),
            Some(16_384)
        );
        assert_eq!(
            default_max_tokens(Some("nvidia"), "https://integrate.api.nvidia.com/v1", "m"),
            Some(16_384)
        );
        assert_eq!(
            default_max_tokens(Some("qwen-oauth"), "https://portal.qwen.ai/v1", "qwen"),
            Some(65_536)
        );
        assert_eq!(
            default_max_tokens(
                Some("opencode-go"),
                "https://opencode.ai/zen/go/v1",
                "mimo-v2.5-pro"
            ),
            Some(131_072)
        );
        assert_eq!(
            default_max_tokens(Some("openrouter"), "https://openrouter.ai/api/v1", "m"),
            None
        );
    }

    #[test]
    fn temperature_policy_matches_upstream_families() {
        assert_eq!(
            fixed_temperature(Some("kimi-coding"), "https://api.moonshot.ai/v1", "kimi-k3"),
            TemperaturePolicy::Omit
        );
        assert_eq!(
            fixed_temperature(
                Some("openrouter"),
                "https://openrouter.ai/api/v1",
                "openai/gpt-5.4"
            ),
            TemperaturePolicy::Omit
        );
        assert_eq!(
            fixed_temperature(
                Some("openrouter"),
                "https://openrouter.ai/api/v1",
                "openai/gpt-5-chat"
            ),
            TemperaturePolicy::Default
        );
        assert_eq!(
            fixed_temperature(
                Some("gemini"),
                "https://generativelanguage.googleapis.com/v1beta",
                "gemini-3.6-flash"
            ),
            TemperaturePolicy::Omit
        );
        assert_eq!(
            fixed_temperature(
                Some("gemini"),
                "https://generativelanguage.googleapis.com/v1beta",
                "gemini-3.5-flash"
            ),
            TemperaturePolicy::Default
        );
        assert_eq!(
            fixed_temperature(
                Some("arcee"),
                "https://api.arcee.ai/api/v1",
                "trinity-large-thinking"
            ),
            TemperaturePolicy::Fixed(0.5)
        );
        assert_eq!(
            resolve_temperature(
                Some("openrouter"),
                "https://openrouter.ai/api/v1",
                "openai/gpt-5",
                Some(0.7)
            ),
            None
        );
        assert_eq!(
            resolve_temperature(
                Some("arcee"),
                "https://api.arcee.ai/api/v1",
                "trinity-large-thinking",
                Some(0.7)
            ),
            Some(0.5)
        );
        assert_eq!(
            resolve_temperature(
                Some("deepseek"),
                "https://api.deepseek.com/v1",
                "deepseek-v4",
                Some(0.7)
            ),
            Some(0.7)
        );
    }
}

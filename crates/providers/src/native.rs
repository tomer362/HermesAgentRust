//! Shared credential and endpoint resolution for the native cloud adapters.
//!
//! * AWS Bedrock: `AWS_BEARER_TOKEN_BEDROCK` API-key bearer, or SigV4 credentials from the
//!   process environment / `~/.aws/credentials` + `~/.aws/config` profile selection.
//! * Google Gemini/Vertex: API-key (`GOOGLE_API_KEY` / `GEMINI_API_KEY`) or bearer
//!   (`VERTEX_ACCESS_TOKEN` / `GOOGLE_OAUTH_ACCESS_TOKEN` / inline credential) plus Gemini URL
//!   normalization (AI Studio `/v1beta`, Vertex express `/v1beta1/publishers/google`).
//!
//! Nothing in this module logs credentials or writes them to disk.

use std::collections::BTreeMap;
use std::path::Path;

use hermes_config::credentials;
use hermes_config::model::NativeConfig;

#[derive(Clone, Debug)]
pub enum AwsAuth {
    Bearer(String),
    SigV4 {
        access_key: String,
        secret_key: String,
        session_token: Option<String>,
        region: String,
    },
}

impl AwsAuth {
    pub fn region(&self) -> &str {
        match self {
            Self::Bearer(_) => "",
            Self::SigV4 { region, .. } => region,
        }
    }
}

fn clean(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn parse_ini(text: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(inner) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            current = Some(inner.trim().to_owned());
            continue;
        }
        let Some(section) = current.as_ref() else {
            continue;
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim().trim_matches('"').trim_matches('\'').to_owned();
        sections
            .entry(section.clone())
            .or_default()
            .insert(key, value);
    }
    sections
}

fn read_ini(path: &Path) -> BTreeMap<String, BTreeMap<String, String>> {
    std::fs::read_to_string(path)
        .map(|text| parse_ini(&text))
        .unwrap_or_default()
}

fn expand_home(path: &str) -> std::path::PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return std::path::PathBuf::from(home).join(rest);
    }
    std::path::PathBuf::from(path)
}

fn aws_profile_name(native: &NativeConfig) -> String {
    clean(native.profile.clone())
        .or_else(|| credentials::secret("AWS_PROFILE"))
        .unwrap_or_else(|| "default".to_owned())
}

fn aws_config_region(
    file: &BTreeMap<String, BTreeMap<String, String>>,
    profile: &str,
) -> Option<String> {
    let key = if profile == "default" {
        "default".to_owned()
    } else {
        format!("profile {profile}")
    };
    file.get(&key)
        .or_else(|| file.get(profile))
        .and_then(|section| section.get("region"))
        .cloned()
}

/// Extract a region from a `bedrock-runtime.<region>.amazonaws.com` endpoint.
pub fn bedrock_region_from_url(base_url: &str) -> Option<String> {
    let host = crate::registry::base_url_hostname(base_url)?;
    let rest = host.strip_prefix("bedrock-runtime.")?;
    let region = rest.strip_suffix(".amazonaws.com")?;
    (!region.is_empty()).then(|| region.to_owned())
}

pub fn resolve_aws_region(native: &NativeConfig, base_url: &str) -> String {
    let profile = aws_profile_name(native);
    let config_path = clean(credentials::secret("AWS_CONFIG_FILE"))
        .map(|path| expand_home(&path))
        .unwrap_or_else(|| expand_home("~/.aws/config"));
    clean(native.region.clone())
        .or_else(|| credentials::secret("AWS_REGION"))
        .or_else(|| credentials::secret("AWS_DEFAULT_REGION"))
        .or_else(|| aws_config_region(&read_ini(&config_path), &profile))
        .or_else(|| bedrock_region_from_url(base_url))
        .unwrap_or_else(|| "us-east-1".to_owned())
}

/// The runtime base URL for a Bedrock route: an explicit override (used verbatim), else the
/// profile default adjusted to the resolved region.
pub fn resolve_bedrock_base_url(explicit: Option<&str>, native: &NativeConfig) -> String {
    if let Some(url) = explicit.map(str::trim).filter(|url| !url.is_empty()) {
        return url.trim_end_matches('/').to_owned();
    }
    if let Some(url) = clean(credentials::secret("BEDROCK_BASE_URL")) {
        return url.trim_end_matches('/').to_owned();
    }
    let region = resolve_aws_region(native, "");
    format!("https://bedrock-runtime.{region}.amazonaws.com")
}

fn aws_file_credentials(native: &NativeConfig) -> Option<(String, String, Option<String>)> {
    let profile = aws_profile_name(native);
    let explicit_path = clean(native.credentials.clone()).map(|path| expand_home(&path));
    let credentials_path = explicit_path.or_else(|| {
        clean(credentials::secret("AWS_SHARED_CREDENTIALS_FILE")).map(|path| expand_home(&path))
    });
    let credentials_path = credentials_path.unwrap_or_else(|| expand_home("~/.aws/credentials"));
    let file = read_ini(&credentials_path);
    let section = file
        .get(&profile)
        .or_else(|| file.get(&format!("profile {profile}")))?;
    let access = section.get("aws_access_key_id")?.trim().to_owned();
    let secret = section.get("aws_secret_access_key")?.trim().to_owned();
    if access.is_empty() || secret.is_empty() {
        return None;
    }
    let token = section
        .get("aws_session_token")
        .or_else(|| section.get("aws_security_token"))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    Some((access, secret, token))
}

/// Resolve Bedrock auth. `inline_key` is a route credential (usually the Bedrock API key).
pub fn resolve_aws_auth(
    native: &NativeConfig,
    inline_key: Option<&str>,
    base_url: &str,
) -> Result<AwsAuth, String> {
    let bearer = clean(inline_key.map(str::to_owned))
        .or_else(|| clean(native.api_key.clone()))
        .or_else(|| {
            native
                .key_env
                .as_deref()
                .and_then(credentials::secret)
                .and_then(|value| clean(Some(value)))
        })
        .or_else(|| credentials::secret("AWS_BEARER_TOKEN_BEDROCK"));
    if let Some(token) = bearer {
        if token != "aws-sdk" && token != "no-key-required" {
            return Ok(AwsAuth::Bearer(token));
        }
    }
    if let (Some(access), Some(secret)) = (
        clean(credentials::secret("AWS_ACCESS_KEY_ID")),
        clean(credentials::secret("AWS_SECRET_ACCESS_KEY")),
    ) {
        let session_token = credentials::secret("AWS_SESSION_TOKEN");
        return Ok(AwsAuth::SigV4 {
            access_key: access,
            secret_key: secret,
            session_token,
            region: resolve_aws_region(native, base_url),
        });
    }
    if let Some((access_key, secret_key, session_token)) = aws_file_credentials(native) {
        return Ok(AwsAuth::SigV4 {
            access_key,
            secret_key,
            session_token,
            region: resolve_aws_region(native, base_url),
        });
    }
    Err(
        "No AWS credentials available for Bedrock. Set AWS_BEARER_TOKEN_BEDROCK, AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY, or AWS_PROFILE (with ~/.aws/credentials), or configure model.api_key / model.credentials / model.profile."
            .to_owned(),
    )
}

#[derive(Clone, Debug)]
pub enum GeminiAuth {
    ApiKey(String),
    Bearer(String),
}

impl GeminiAuth {
    pub fn expose(&self) -> &str {
        match self {
            Self::ApiKey(value) | Self::Bearer(value) => value,
        }
    }
}

pub fn bare_gemini_model_id(model: &str) -> String {
    let trimmed = model.trim();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["google/", "gemini/"] {
        if lower.starts_with(prefix) {
            return trimmed[prefix.len()..].trim().to_owned();
        }
    }
    trimmed.to_owned()
}

fn is_version_segment(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix('v') else {
        return false;
    };
    let Some(first) = rest.chars().next() else {
        return false;
    };
    first.is_ascii_digit() && rest.chars().all(|c| c.is_ascii_alphanumeric())
}

fn is_aiplatform_host(host: &str) -> bool {
    host == "aiplatform.googleapis.com"
        || host.ends_with(".aiplatform.googleapis.com")
        || host.ends_with("-aiplatform.googleapis.com")
}

/// Normalize a Gemini/Vertex base URL the way upstream `normalize_gemini_base_url` does:
/// AI Studio gets `/v1beta`, Vertex express gets `/v1beta1/publishers/google`, `/openai`
/// suffixes are removed, and an existing version segment is kept.
pub fn normalize_gemini_base_url(
    provider: Option<&str>,
    base_url: &str,
    native: &NativeConfig,
) -> String {
    let mut trimmed = base_url.trim().trim_end_matches('/').to_owned();
    if trimmed.to_ascii_lowercase().ends_with("/openai") {
        trimmed.truncate(trimmed.len() - "/openai".len());
        trimmed = trimmed.trim_end_matches('/').to_owned();
    }
    let provider_is_vertex = provider
        .map(|provider| {
            let normalized = hermes_config::providers::normalize_name(provider);
            matches!(normalized.as_str(), "vertex" | "google-vertex")
        })
        .unwrap_or(false);
    if trimmed.is_empty() {
        if provider_is_vertex {
            let region = clean(native.region.clone()).unwrap_or_else(|| "global".to_owned());
            if let Some(project) = clean(native.project_id.clone()) {
                let host = if region == "global" {
                    "aiplatform.googleapis.com".to_owned()
                } else {
                    format!("{region}-aiplatform.googleapis.com")
                };
                trimmed = format!("https://{host}/v1beta1/projects/{project}/locations/{region}");
            } else {
                trimmed = "https://aiplatform.googleapis.com".to_owned();
            }
        } else {
            trimmed = "https://generativelanguage.googleapis.com/v1beta".to_owned();
        }
    }
    let Ok(mut url) = reqwest::Url::parse(&trimmed) else {
        return trimmed;
    };
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let mut path = url.path().trim_end_matches('/').to_owned();
    if path.to_ascii_lowercase().ends_with("/endpoints/openapi") {
        path.truncate(path.len() - "/endpoints/openapi".len());
    }
    if path.to_ascii_lowercase().ends_with("/publishers/google") {
        url.set_path(&path);
        return url.as_str().trim_end_matches('/').to_owned();
    }
    if is_aiplatform_host(&host) || (path.contains("/projects/") && path.contains("/locations/")) {
        let has_version = path
            .split('/')
            .any(|segment| !segment.is_empty() && is_version_segment(segment));
        if !has_version {
            if path.contains("/projects/") {
                path = format!("/v1beta1{path}");
            } else if path.is_empty() || path == "/" {
                path = "/v1beta1".to_owned();
            } else {
                path = format!("{}/v1beta1", path.trim_end_matches('/'));
            }
        }
        let combined = format!("{}/publishers/google", path.trim_end_matches('/'));
        url.set_path(&combined);
        return url.as_str().trim_end_matches('/').to_owned();
    }
    let last = url
        .path()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("");
    if is_version_segment(last) {
        return url.as_str().trim_end_matches('/').to_owned();
    }
    let path = format!("{}/v1beta", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url.as_str().trim_end_matches('/').to_owned()
}

fn gemini_credential_from_file(native: &NativeConfig) -> Option<String> {
    let path = clean(native.credentials.clone())?;
    let path = expand_home(&path);
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

fn gather_gemini_key(
    provider: Option<&str>,
    native: &NativeConfig,
    inline_key: Option<&str>,
) -> Option<String> {
    let provider = provider.unwrap_or("").to_ascii_lowercase();
    let is_vertex = matches!(
        hermes_config::providers::normalize_name(provider.as_str()).as_str(),
        "vertex"
    );
    clean(inline_key.map(str::to_owned))
        .or_else(|| clean(native.api_key.clone()))
        .or_else(|| {
            native
                .key_env
                .as_deref()
                .and_then(credentials::secret)
                .and_then(|value| clean(Some(value)))
        })
        .or_else(|| {
            if is_vertex {
                credentials::secret("VERTEX_ACCESS_TOKEN")
                    .or_else(|| credentials::secret("GOOGLE_OAUTH_ACCESS_TOKEN"))
                    .or_else(|| credentials::secret("GOOGLE_API_KEY"))
                    .or_else(|| credentials::secret("GEMINI_API_KEY"))
            } else {
                credentials::secret("GOOGLE_API_KEY")
                    .or_else(|| credentials::secret("GEMINI_API_KEY"))
            }
        })
        .or_else(|| gemini_credential_from_file(native))
}

/// Resolve Gemini/Vertex auth. Explicit `auth_mode` (`api_key` or `bearer`/`oauth`) wins;
/// otherwise AI Studio uses an API key and Vertex selects bearer OAuth tokens or express API keys.
pub fn resolve_gemini_auth(
    provider: Option<&str>,
    base_url: &str,
    native: &NativeConfig,
    inline_key: Option<&str>,
) -> Result<GeminiAuth, String> {
    let key = gather_gemini_key(provider, native, inline_key).ok_or_else(|| {
        "Gemini native client requires an API key or bearer token. Set GOOGLE_API_KEY / GEMINI_API_KEY (AI Studio), or VERTEX_ACCESS_TOKEN / model.api_key (Vertex), or configure model.key_env."
            .to_owned()
    })?;
    let provider_is_vertex = provider
        .map(|provider| hermes_config::providers::normalize_name(provider) == "vertex")
        .unwrap_or(false);
    let mode = native
        .auth_mode
        .as_deref()
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
        .map(str::to_ascii_lowercase);
    let bearer = match mode.as_deref() {
        Some("bearer" | "oauth" | "oauth2" | "access_token" | "entra_id" | "entra") => true,
        Some("api_key" | "api-key" | "key") => false,
        _ => {
            if provider_is_vertex {
                let host = reqwest::Url::parse(base_url)
                    .ok()
                    .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
                    .unwrap_or_default();
                let express = host.contains("aiplatform.googleapis.com")
                    && base_url.to_ascii_lowercase().contains("publishers/google");
                let key_looks_express = key.starts_with("AIza") || key.starts_with("AQ.");
                let key_looks_oauth = key.starts_with("ya29.") || key.starts_with("eyJ");
                if express && key_looks_express {
                    false
                } else if key_looks_oauth {
                    true
                } else if key_looks_express {
                    false
                } else {
                    true
                }
            } else {
                false
            }
        }
    };
    Ok(if bearer {
        GeminiAuth::Bearer(key)
    } else {
        GeminiAuth::ApiKey(key)
    })
}

/// Resolve the Vertex/Google base URL for routes built from profile settings.
pub fn resolve_gemini_route_base_url(
    provider: Option<&str>,
    explicit: Option<&str>,
    native: &NativeConfig,
) -> String {
    let provider_is_vertex = provider
        .map(|provider| hermes_config::providers::normalize_name(provider) == "vertex")
        .unwrap_or(false);
    let env_base = if provider_is_vertex {
        credentials::secret("VERTEX_BASE_URL")
    } else {
        credentials::secret("GEMINI_BASE_URL")
    };
    let base = explicit
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .or(clean(env_base))
        .unwrap_or_default();
    normalize_gemini_base_url(provider, &base, native)
}

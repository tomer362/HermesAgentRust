use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use hermes_config::model::NativeConfig;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde_json::{Value, json};

use super::*;

const GOOGLE_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_REFRESH_LEEWAY_SECONDS: i64 = 300;
const GOOGLE_UNKNOWN_EXPIRY_TTL_SECONDS: i64 = 900;
const GOOGLE_TOKEN_TIMEOUT: Duration = Duration::from_secs(10);
const GOOGLE_METADATA_TIMEOUT: Duration = Duration::from_secs(2);

/// Route-key marker for Vertex routes whose bearer token is minted (and refreshed) per request
/// from a service-account/ADC/metadata source instead of a static string.
pub const GOOGLE_ADC_KEY: &str = "google-adc";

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

struct CachedGoogleToken {
    token: String,
    refresh_at: i64,
}

static CACHE: Mutex<BTreeMap<String, CachedGoogleToken>> = Mutex::new(BTreeMap::new());
static PROJECT_CACHE: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

pub(super) fn clear_cache() {
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    PROJECT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

fn cached_token(
    key: String,
    now: i64,
    load: impl FnOnce() -> Result<(String, Option<i64>), String>,
) -> Result<String, String> {
    {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cache.get(&key) {
            if now < entry.refresh_at {
                return Ok(entry.token.clone());
            }
            cache.remove(&key);
        }
    }
    let (token, expires_at) = load()?;
    let refresh_at = match expires_at {
        Some(expires_at) => {
            if expires_at <= now {
                return Err("Google credential source returned an expired token".to_owned());
            }
            expires_at - GOOGLE_REFRESH_LEEWAY_SECONDS
        }
        None => now + GOOGLE_UNKNOWN_EXPIRY_TTL_SECONDS,
    };
    if refresh_at > now {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.insert(
            key,
            CachedGoogleToken {
                token: token.clone(),
                refresh_at,
            },
        );
    }
    Ok(token)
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

fn resolve_credentials_path(env: &dyn EnvSource, native: &NativeConfig) -> Option<PathBuf> {
    let explicit = clean(native.credentials.clone())
        .map(|path| expand_home_with(env, &path))
        .filter(|path| path.is_file());
    if explicit.is_some() {
        return explicit;
    }
    for variable in ["VERTEX_CREDENTIALS_PATH", "GOOGLE_APPLICATION_CREDENTIALS"] {
        if let Some(path) = clean(env.get(variable))
            .map(|path| expand_home_with(env, &path))
            .filter(|path| path.is_file())
        {
            return Some(path);
        }
    }
    if let Some(home) = env.home() {
        let candidate = home
            .join(".config")
            .join("gcloud")
            .join("application_default_credentials.json");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(appdata) = clean(env.get("APPDATA")) {
        let candidate = PathBuf::from(appdata)
            .join("gcloud")
            .join("application_default_credentials.json");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn read_json_file(path: &Path) -> Option<Value> {
    let text = read_bounded_file(path)?;
    serde_json::from_str(&text).ok()
}

fn project_id_from_file(env: &dyn EnvSource, native: &NativeConfig) -> Option<String> {
    let path = resolve_credentials_path(env, native)?;
    let value = read_json_file(&path)?;
    clean(
        value
            .get("project_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
    )
}

fn resolve_gemini_project_id_with(env: &dyn EnvSource, native: &NativeConfig) -> Option<String> {
    clean(env.get("VERTEX_PROJECT_ID"))
        .or_else(|| clean(native.project_id.clone()))
        .or_else(|| clean(env.get("GOOGLE_CLOUD_PROJECT")))
        .or_else(|| project_id_from_file(env, native))
}

/// Bounded GCE metadata project-id lookup (`computeMetadata/v1/project/project-id`). Uses the
/// configured `GCE_METADATA_HOST` / `GCE_METADATA_IP` override, else the default GCE metadata host
/// with a short timeout; results are cached.
fn metadata_project_id_with(env: &dyn EnvSource, http: &dyn CredentialHttp) -> Option<String> {
    let (base, explicit) = metadata_base(env);
    if let Some(cached) = PROJECT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&base)
        .cloned()
    {
        return Some(cached);
    }
    let url = format!("{base}/computeMetadata/v1/project/project-id");
    let headers = vec![("metadata-flavor".to_owned(), "Google".to_owned())];
    let timeout = if explicit {
        GOOGLE_METADATA_TIMEOUT
    } else {
        Duration::from_secs(1)
    };
    let response = http.request("GET", &url, &headers, None, timeout).ok()?;
    if response.status != 200 {
        return None;
    }
    let project = clean(Some(String::from_utf8_lossy(&response.body).into_owned()))?;
    if project.len() > 256 || project.chars().any(char::is_whitespace) {
        return None;
    }
    PROJECT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(base, project.clone());
    Some(project)
}

fn resolve_gemini_project_id_http_with(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    native: &NativeConfig,
) -> Option<String> {
    resolve_gemini_project_id_with(env, native).or_else(|| metadata_project_id_with(env, http))
}

/// Resolve the Vertex project id: `VERTEX_PROJECT_ID` > config `model.project_id`/`vertex.project_id`
/// > `GOOGLE_CLOUD_PROJECT` > service-account/ADC JSON `project_id` > GCE metadata project-id.
pub fn resolve_gemini_project_id(native: &NativeConfig) -> Option<String> {
    resolve_gemini_project_id_http_with(&ProcessEnv, &RealHttp, native)
}

/// Normalize a Gemini/Vertex base URL the way upstream `normalize_gemini_base_url` does:
/// AI Studio gets `/v1beta`, Vertex express gets `/v1beta1/publishers/google`, `/openai`
/// suffixes are removed, and an existing version segment is kept.
pub fn normalize_gemini_base_url(
    provider: Option<&str>,
    base_url: &str,
    native: &NativeConfig,
) -> String {
    normalize_gemini_base_url_http_with(&ProcessEnv, &RealHttp, provider, base_url, native)
}

fn normalize_gemini_base_url_with(
    env: &dyn EnvSource,
    provider: Option<&str>,
    base_url: &str,
    native: &NativeConfig,
) -> String {
    normalize_gemini_base_url_core(env, provider, base_url, native, &|env, native| {
        resolve_gemini_project_id_with(env, native)
    })
}

fn normalize_gemini_base_url_http_with(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    provider: Option<&str>,
    base_url: &str,
    native: &NativeConfig,
) -> String {
    normalize_gemini_base_url_core(env, provider, base_url, native, &|env, native| {
        resolve_gemini_project_id_http_with(env, http, native)
    })
}

fn normalize_gemini_base_url_core(
    env: &dyn EnvSource,
    provider: Option<&str>,
    base_url: &str,
    native: &NativeConfig,
    project: &dyn Fn(&dyn EnvSource, &NativeConfig) -> Option<String>,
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
            if let Some(project) = project(env, native) {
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

fn static_file_token(env: &dyn EnvSource, native: &NativeConfig) -> Option<String> {
    let path = resolve_credentials_path(env, native)?;
    let value = read_json_file(&path)?;
    clean(
        value
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::to_owned),
    )
}

fn is_vertex_provider(provider: Option<&str>) -> bool {
    provider
        .map(|provider| hermes_config::providers::normalize_name(provider) == "vertex")
        .unwrap_or(false)
}

fn gather_gemini_key(
    env: &dyn EnvSource,
    provider: Option<&str>,
    native: &NativeConfig,
    inline_key: Option<&str>,
) -> Option<String> {
    let provider = provider.unwrap_or("").to_ascii_lowercase();
    let is_vertex = is_vertex_provider(Some(provider.as_str()));
    clean(inline_key.map(str::to_owned))
        .or_else(|| clean(native.api_key.clone()))
        .or_else(|| {
            native
                .key_env
                .as_deref()
                .and_then(|name| env.get(name))
                .and_then(|value| clean(Some(value)))
        })
        .or_else(|| {
            if is_vertex {
                env.get("VERTEX_ACCESS_TOKEN")
                    .or_else(|| env.get("GOOGLE_OAUTH_ACCESS_TOKEN"))
                    .or_else(|| env.get("GOOGLE_API_KEY"))
                    .or_else(|| env.get("GEMINI_API_KEY"))
            } else {
                env.get("GOOGLE_API_KEY")
                    .or_else(|| env.get("GEMINI_API_KEY"))
            }
        })
        .or_else(|| static_file_token(env, native))
}

fn auth_mode(native: &NativeConfig) -> Option<String> {
    native
        .auth_mode
        .as_deref()
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
        .map(str::to_ascii_lowercase)
}

fn is_bearer_mode(mode: Option<&str>) -> bool {
    matches!(
        mode,
        Some("bearer" | "oauth" | "oauth2" | "access_token" | "entra_id" | "entra")
    )
}

fn is_api_key_mode(mode: Option<&str>) -> bool {
    matches!(mode, Some("api_key" | "api-key" | "key"))
}

fn decode_private_key(pem: &str) -> Result<Vec<u8>, String> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(|_| "Google service-account private_key is invalid".to_owned())
}

fn sign_service_account_jwt(
    client_email: &str,
    private_key_pem: &str,
    token_uri: &str,
    key_id: Option<&str>,
    now: i64,
) -> Result<String, String> {
    let header = if let Some(kid) = key_id {
        json!({"alg": "RS256", "typ": "JWT", "kid": kid})
    } else {
        json!({"alg": "RS256", "typ": "JWT"})
    };
    let claims = json!({
        "iss": client_email,
        "scope": GOOGLE_SCOPE,
        "aud": token_uri,
        "iat": now,
        "exp": now + 3600,
    });
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header_b64 = engine.encode(header.to_string());
    let claims_b64 = engine.encode(claims.to_string());
    let signing_input = format!("{header_b64}.{claims_b64}");
    let der = decode_private_key(private_key_pem)?;
    let pkcs1 = private_key_pem.contains("BEGIN RSA PRIVATE KEY");
    let key_pair = if pkcs1 {
        RsaKeyPair::from_der(&der)
    } else {
        RsaKeyPair::from_pkcs8(&der)
    }
    .map_err(|_| "Google service-account private_key is invalid".to_owned())?;
    let rng = SystemRandom::new();
    let mut signature = vec![0_u8; key_pair.public().modulus_len()];
    key_pair
        .sign(
            &RSA_PKCS1_SHA256,
            &rng,
            signing_input.as_bytes(),
            &mut signature,
        )
        .map_err(|_| "Google service-account JWT signing failed".to_owned())?;
    Ok(format!("{signing_input}.{}", engine.encode(signature)))
}

fn parse_google_token_response(
    body: &[u8],
    label: &str,
    now: i64,
) -> Result<(String, Option<i64>), String> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| format!("{label} returned invalid token JSON"))?;
    let token = value
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| format!("{label} returned no access_token"))?
        .to_owned();
    let expires_at = value
        .get("expires_in")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse::<i64>().ok()))
        })
        .map(|seconds| now + seconds)
        .or_else(|| value.get("expires_on").and_then(parse_expiration));
    Ok((token, expires_at))
}

fn parse_expiration(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<i64>().ok())
        })
        .or_else(|| value.as_str().and_then(parse_rfc3339))
}

fn form_body(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", uri_encode(key, true), uri_encode(value, true)))
        .collect::<Vec<_>>()
        .join("&")
}

fn mint_service_account_token(
    http: &dyn CredentialHttp,
    cache_key: String,
    client_email: &str,
    private_key: &str,
    token_uri: &str,
    key_id: Option<&str>,
    now: i64,
) -> Result<String, String> {
    cached_token(cache_key, now, || {
        let assertion =
            sign_service_account_jwt(client_email, private_key, token_uri, key_id, now)?;
        let body = form_body(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:jwt-bearer".to_owned(),
            ),
            ("assertion", assertion),
        ]);
        let headers = vec![(
            "content-type".to_owned(),
            "application/x-www-form-urlencoded".to_owned(),
        )];
        let response = http.request(
            "POST",
            token_uri,
            &headers,
            Some(body.as_bytes()),
            GOOGLE_TOKEN_TIMEOUT,
        )?;
        if response.status != 200 {
            return Err(format!(
                "Google service-account token exchange failed with HTTP {}",
                response.status
            ));
        }
        parse_google_token_response(&response.body, "Google service-account token exchange", now)
    })
}

fn refresh_authorized_user_token(
    http: &dyn CredentialHttp,
    cache_key: String,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
    token_uri: &str,
    now: i64,
) -> Result<String, String> {
    cached_token(cache_key, now, || {
        let body = form_body(&[
            ("grant_type", "refresh_token".to_owned()),
            ("client_id", client_id.to_owned()),
            ("client_secret", client_secret.to_owned()),
            ("refresh_token", refresh_token.to_owned()),
        ]);
        let headers = vec![(
            "content-type".to_owned(),
            "application/x-www-form-urlencoded".to_owned(),
        )];
        let response = http.request(
            "POST",
            token_uri,
            &headers,
            Some(body.as_bytes()),
            GOOGLE_TOKEN_TIMEOUT,
        )?;
        if response.status != 200 {
            return Err(format!(
                "Google ADC token refresh failed with HTTP {}",
                response.status
            ));
        }
        parse_google_token_response(&response.body, "Google ADC token refresh", now)
    })
}

fn external_account_subject_token(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    credential_path: &Path,
    external: &Value,
) -> Result<String, String> {
    let source = external
        .get("credential_source")
        .filter(|value| value.is_object())
        .ok_or_else(|| "Google external-account credential has no credential_source".to_owned())?;
    if let Some(file) = source
        .get("file")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let expanded = expand_home_with(env, file);
        let path = if expanded.is_absolute() || file.starts_with("~/") {
            expanded
        } else {
            let relative = credential_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(file);
            if relative.is_file() {
                relative
            } else {
                expanded
            }
        };
        let token = read_bounded_file(&path)
            .map(|text| text.trim().to_owned())
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                "Google external-account subject token file is missing, empty or unreadable"
                    .to_owned()
            })?;
        return Ok(token);
    }
    if let Some(url) = source
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let parsed = reqwest::Url::parse(url)
            .map_err(|_| "Google external-account subject token URL is invalid".to_owned())?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err("Google external-account subject token URL must be http(s)".to_owned());
        }
        let mut headers = Vec::new();
        if let Some(map) = source.get("headers").and_then(Value::as_object) {
            for (name, value) in map.iter().take(16) {
                if let Some(value) = value.as_str()
                    && !name.trim().is_empty()
                {
                    headers.push((name.trim().to_owned(), value.trim().to_owned()));
                }
            }
        }
        let response = http.request("GET", url, &headers, None, GOOGLE_METADATA_TIMEOUT)?;
        if response.status != 200 {
            return Err(format!(
                "Google external-account subject token URL failed with HTTP {}",
                response.status
            ));
        }
        let body = String::from_utf8_lossy(&response.body).trim().to_owned();
        if let Some(format) = source.get("format").filter(|value| value.is_object())
            && format.get("type").and_then(Value::as_str) == Some("json")
        {
            let field = format
                .get("subject_token_field_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("access_token");
            let value: Value = serde_json::from_str(&body).map_err(|_| {
                "Google external-account subject token URL returned invalid JSON".to_owned()
            })?;
            let token = value
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .ok_or_else(|| {
                    "Google external-account subject token URL returned no subject token field"
                        .to_owned()
                })?;
            return Ok(token.to_owned());
        }
        if body.is_empty() {
            return Err(
                "Google external-account subject token URL returned an empty body".to_owned(),
            );
        }
        return Ok(body);
    }
    Err(
        "Google external-account credential_source must configure a file or url subject token"
            .to_owned(),
    )
}

#[allow(clippy::too_many_arguments)]
fn mint_external_account_token(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    credential_path: &Path,
    value: &Value,
    fingerprint: &str,
    now: i64,
) -> Result<String, String> {
    let audience = value
        .get("audience")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Google external-account credential has no audience".to_owned())?;
    let subject_token_type = value
        .get("subject_token_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("urn:ietf:params:oauth:token-type:jwt");
    let token_url = value
        .get("token_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("https://sts.googleapis.com/v1/token");
    let scope = value
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(GOOGLE_SCOPE);
    let impersonation_url = value
        .get("service_account_impersonation_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    for (label, url) in [
        ("token_url", Some(token_url)),
        ("service_account_impersonation_url", impersonation_url),
    ] {
        if let Some(url) = url {
            let parsed = reqwest::Url::parse(url)
                .map_err(|_| format!("Google external-account {label} is not a valid URL"))?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err(format!("Google external-account {label} must be http(s)"));
            }
        }
    }
    let subject_token = external_account_subject_token(env, http, credential_path, value)?;
    let cache_key = format!(
        "wif:{fingerprint}:{token_url}:{audience}:{}:{}",
        impersonation_url.unwrap_or(""),
        sha256_hex(subject_token.as_bytes())
    );
    cached_token(cache_key, now, || {
        let body = form_body(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange".to_owned(),
            ),
            ("audience", audience.to_owned()),
            ("scope", scope.to_owned()),
            (
                "requested_token_type",
                "urn:ietf:params:oauth:token-type:access_token".to_owned(),
            ),
            ("subject_token_type", subject_token_type.to_owned()),
            ("subject_token", subject_token.clone()),
        ]);
        let headers = vec![(
            "content-type".to_owned(),
            "application/x-www-form-urlencoded".to_owned(),
        )];
        let response = http.request(
            "POST",
            token_url,
            &headers,
            Some(body.as_bytes()),
            GOOGLE_TOKEN_TIMEOUT,
        )?;
        if response.status != 200 {
            return Err(format!(
                "Google workload identity token exchange failed with HTTP {}",
                response.status
            ));
        }
        let (federated, federated_expires) = parse_google_token_response(
            &response.body,
            "Google workload identity token exchange",
            now,
        )?;
        let Some(impersonation_url) = impersonation_url else {
            return Ok((federated, federated_expires));
        };
        let payload = json!({
            "scope": [scope],
            "lifetime": "3600s",
        });
        let headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("authorization".to_owned(), format!("Bearer {federated}")),
        ];
        let response = http.request(
            "POST",
            impersonation_url,
            &headers,
            Some(payload.to_string().as_bytes()),
            GOOGLE_TOKEN_TIMEOUT,
        )?;
        if response.status != 200 {
            return Err(format!(
                "Google service-account impersonation failed with HTTP {}",
                response.status
            ));
        }
        let value: Value = serde_json::from_slice(&response.body)
            .map_err(|_| "Google service-account impersonation returned invalid JSON".to_owned())?;
        let token = value
            .get("accessToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                "Google service-account impersonation returned no accessToken".to_owned()
            })?
            .to_owned();
        let expires_at = value
            .get("expireTime")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339)
            .or(federated_expires);
        Ok((token, expires_at))
    })
}

fn mint_from_credentials_file(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    native: &NativeConfig,
    path: &Path,
    now: i64,
) -> Result<String, String> {
    let text = read_bounded_file(path)
        .ok_or_else(|| "Google credential file could not be read".to_owned())?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|_| "Google credential file is not valid JSON".to_owned())?;
    let fingerprint = sha256_hex(text.as_bytes());
    if value
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("external_account"))
    {
        return mint_external_account_token(env, http, path, &value, &fingerprint, now);
    }
    if value
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("service_account"))
        || (value.get("client_email").is_some() && value.get("private_key").is_some())
    {
        let client_email = value
            .get("client_email")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Google service-account file has no client_email".to_owned())?;
        let private_key = value
            .get("private_key")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| "Google service-account file has no private_key".to_owned())?;
        let token_uri = value
            .get("token_uri")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_TOKEN_URI);
        let key_id = value
            .get("private_key_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let cache_key = format!("sa:{fingerprint}:{token_uri}:{client_email}");
        return mint_service_account_token(
            http,
            cache_key,
            client_email,
            private_key,
            token_uri,
            key_id,
            now,
        );
    }
    if let Some(token) = value
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        return Ok(token.to_owned());
    }
    if value.get("refresh_token").is_some() {
        let client_id = value
            .get("client_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Google ADC file has no client_id".to_owned())?;
        let client_secret = value
            .get("client_secret")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let refresh_token = value
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Google ADC file has no refresh_token".to_owned())?;
        let token_uri = value
            .get("token_uri")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_TOKEN_URI);
        let cache_key = format!("adc:{fingerprint}:{token_uri}:{client_id}");
        return refresh_authorized_user_token(
            http,
            cache_key,
            client_id,
            client_secret,
            refresh_token,
            token_uri,
            now,
        );
    }
    let _ = env;
    let _ = native;
    Err("Google credential file is neither a service account nor an ADC user credential".to_owned())
}

fn metadata_base(env: &dyn EnvSource) -> (String, bool) {
    let host = clean(env.get("GCE_METADATA_HOST")).or_else(|| clean(env.get("GCE_METADATA_IP")));
    match host {
        Some(host) => {
            let base = if host.starts_with("http://") || host.starts_with("https://") {
                host
            } else {
                format!("http://{host}")
            };
            (base.trim_end_matches('/').to_owned(), true)
        }
        None => ("http://metadata.google.internal".to_owned(), false),
    }
}

fn fetch_metadata_token(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    now: i64,
) -> Result<String, String> {
    let (base, explicit) = metadata_base(env);
    let url = format!("{base}/computeMetadata/v1/instance/service-accounts/default/token");
    let timeout = if explicit {
        GOOGLE_METADATA_TIMEOUT
    } else {
        Duration::from_secs(1)
    };
    let key = format!("metadata:{base}");
    cached_token(key, now, || {
        let headers = vec![("metadata-flavor".to_owned(), "Google".to_owned())];
        let response = http.request("GET", &url, &headers, None, timeout)?;
        if response.status != 200 {
            return Err(format!(
                "Google metadata token endpoint failed with HTTP {}",
                response.status
            ));
        }
        parse_google_token_response(&response.body, "Google metadata token endpoint", now)
    })
}

fn dynamic_gemini_token(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    native: &NativeConfig,
    now: i64,
) -> Result<String, String> {
    if let Some(path) = resolve_credentials_path(env, native) {
        return mint_from_credentials_file(env, http, native, &path, now);
    }
    fetch_metadata_token(env, http, now)
}

fn resolve_gemini_auth_with(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    provider: Option<&str>,
    base_url: &str,
    native: &NativeConfig,
    inline_key: Option<&str>,
    now: i64,
) -> Result<GeminiAuth, String> {
    let provider_is_vertex = is_vertex_provider(provider);
    let mode = auth_mode(native);
    let key = gather_gemini_key(env, provider, native, inline_key);
    let key = match key {
        Some(key) => key,
        None => {
            if is_api_key_mode(mode.as_deref()) && !provider_is_vertex {
                return Err(
                    "Gemini native client requires an API key or bearer token. Set GOOGLE_API_KEY / GEMINI_API_KEY (AI Studio), or VERTEX_ACCESS_TOKEN / model.api_key (Vertex), or configure model.key_env."
                        .to_owned(),
                );
            }
            if is_api_key_mode(mode.as_deref()) {
                return Err(
                    "Gemini native client is configured for api_key auth but no API key is available."
                        .to_owned(),
                );
            }
            if provider_is_vertex || is_bearer_mode(mode.as_deref()) {
                let token = dynamic_gemini_token(env, http, native, now).map_err(|error| {
                    format!("Vertex/Google ADC credential resolution failed: {error}")
                })?;
                return Ok(GeminiAuth::Bearer(token));
            }
            return Err(
                "Gemini native client requires an API key or bearer token. Set GOOGLE_API_KEY / GEMINI_API_KEY (AI Studio), or VERTEX_ACCESS_TOKEN / model.api_key (Vertex), or configure model.key_env."
                    .to_owned(),
            );
        }
    };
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
                } else {
                    !key_looks_express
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

/// Resolve Gemini/Vertex auth. Explicit `auth_mode` (`api_key` or `bearer`/`oauth`) wins;
/// otherwise AI Studio uses an API key and Vertex selects bearer OAuth tokens or express API keys.
/// Vertex with no static token mints/reuses a token from a service-account/ADC file or metadata.
pub fn resolve_gemini_auth(
    provider: Option<&str>,
    base_url: &str,
    native: &NativeConfig,
    inline_key: Option<&str>,
) -> Result<GeminiAuth, String> {
    resolve_gemini_auth_with(
        &ProcessEnv,
        &RealHttp,
        provider,
        base_url,
        native,
        inline_key,
        now_unix(),
    )
}

/// Route-key value for a Gemini/Vertex profile route: a static key when one exists, the
/// [`GOOGLE_ADC_KEY`] sentinel when the adapter should mint/refresh from ADC on each request, or
/// empty when no credential source is configured.
pub fn gemini_route_key(provider: Option<&str>, _base_url: &str, native: &NativeConfig) -> String {
    gemini_route_key_with(&ProcessEnv, provider, native)
}

fn gemini_route_key_with(
    env: &dyn EnvSource,
    provider: Option<&str>,
    native: &NativeConfig,
) -> String {
    if let Some(key) = gather_gemini_key(env, provider, native, None) {
        return key;
    }
    if is_api_key_mode(auth_mode(native).as_deref()) {
        return String::new();
    }
    if is_vertex_provider(provider) || is_bearer_mode(auth_mode(native).as_deref()) {
        return GOOGLE_ADC_KEY.to_owned();
    }
    String::new()
}

/// Resolve the Vertex/Google base URL for routes built from profile settings.
pub fn resolve_gemini_route_base_url(
    provider: Option<&str>,
    explicit: Option<&str>,
    native: &NativeConfig,
) -> String {
    let env = ProcessEnv;
    resolve_gemini_route_base_url_http_with(&env, &RealHttp, provider, explicit, native)
}

fn resolve_gemini_route_base_url_http_with(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    provider: Option<&str>,
    explicit: Option<&str>,
    native: &NativeConfig,
) -> String {
    resolve_gemini_route_base_url_impl(env, Some(http), provider, explicit, native)
}

fn resolve_gemini_route_base_url_impl(
    env: &dyn EnvSource,
    http: Option<&dyn CredentialHttp>,
    provider: Option<&str>,
    explicit: Option<&str>,
    native: &NativeConfig,
) -> String {
    let provider_is_vertex = is_vertex_provider(provider);
    let env_base = if provider_is_vertex {
        env.get("VERTEX_BASE_URL")
    } else {
        env.get("GEMINI_BASE_URL")
    };
    let base = explicit
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .or_else(|| clean(env_base))
        .unwrap_or_default();
    match http {
        Some(http) => normalize_gemini_base_url_http_with(env, http, provider, &base, native),
        None => normalize_gemini_base_url_with(env, provider, &base, native),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::test_support::{MapEnv, ScriptedHttp, ok_json, status};
    use serde_json::json;

    const TEST_PRIVATE_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMIIEuwIBADANBgkqhkiG9w0BAQEFAASCBKUwggShAgEAAoIBAQDnbhU/fY6YEv7A\n8723iUJhONygQh6rk3RJ7z5354MJtdgr9hUKYnOYaAcHw6wNuXV1YMMQLELjpWRV\nHZPCS7c03pGiB8joye+mn7ZYHNOfectXO7u6zLzr4RruXESrGGY7UOKO+0g1hWL2\nMqCDvlTXeocgMsKZrgdv8IxY42KefxgGVzEvtaKAAortWc9TQfqGJMUr6AltVLKL\nKuGrKUYOi9HQNYeaTmNhzfb4KUdo2VAncfGyb9ktjSbf2HCyki0tgeS44yHchBDO\nKlHF7X/17iLjyOaKuQz9i0AUSn7MeaO5LJPlyhAUjHllL/Cw0RozZZonKnUNhzBq\npxphQidBAgMBAAECgf86pcr8q/TW1Pl6LEqHmGEaAi7m7dqX4GY31kkeWaz7aPm/\nKj1qxEhG9xXRAeU4FSeO91Z3YsAQsHkcmMI5GrbyzvRY+2AOnh39O7wZ2DRI1bSS\nBrEsRXYa0JDilr9QHH7LyVOgqE1EQukxOuMyf6lAceyMXFC0YUXBOFRYskbrow4e\n7O+1CsPTJCJfXlhS8ESD6eZ7KXDZ5p9ySkF83bbfh9JC/stLrhecaqdpPr1NwNNm\nBCG682bchziSydxFQlZeazD1CdfYVhdKVrazGjsYx87jfJC09QO/B0zg9Ao25/VD\nWjrBmCv5UAyNO+sfwO7aTdj7nxnEkMeWWw4zdwkCgYEA/NUTEAxa+ryvj0InWG9k\nXglcfu4HMhCEfJdoQG5PHT6BB8iC9MwQ+VreUBvS/rO+C3ZLz7Bh7tK6yXw2YIbd\nhIj2WYGcWfcL3VG65k/p0+417+m7hIn/ebcOuP+zIEOplpzsK7A0U9jKi0DvbWhv\nClBu92tsLPrfUVilTPmTnVkCgYEA6lRdD1mykJy6PDs3hmhrTrwwrzouGOoEGu6t\nm7O9Pw053hY7enmAckAec7+iJQAcPLHF1BZyBL68VhUq9M7+tu9++bOoPzsU0NQE\n3EPvOsgLcPP05ul0I32PlMOu35lNpNvjtDwy3/i8af2lv4bXO13VyJFx/Yjf6k4k\nwNmLFCkCgYAPQAbrU+N09kacnH/lDKsAJQ5oNZFHismC/lryb/Tjra54urZzb4+i\nisGYEWWTqWHQLS17dIcjsaBEoPJith/Ma7p4QaIdpxIXImPkmnNfLiIgu3dtEinP\nvKPtsraqPoqPJB32sKUnXY8yAROwBLmV5K4czGT0/ZjUvkUSNIeb2QKBgQCJSFGY\n26kElf15qgu2n9g2MYSoNAKrr/YlvS1SqfO2S85aMVY5Q5Of27a7g0rAOJdSa6gF\nv/yekQwPtqkK8XZCwH74VWu9V6SzT3NlhBtUqbwiOZqB6cWTwUzsD9SUxOC7M+Ps\nRNRdaQEha2u+kIXqDuhfb+6DZbwhLhTUMt8LOQKBgBVzJfHLvWARpmiMWSVx+52Z\n2kwtX2IjQNvyZADXvYEmgOsGaRwTvXhUB5LwmzpRYxxWghZudp/wS9qBg+jwJ2BG\nmKPjXqduwkr7ZhgdR0D6qPL3Ern1mHy/9syMyp9Iwl3OuqxjEUjfle+o5QQRczUs\nX6q1EvdjcteWF3Wx5yIN\n-----END PRIVATE KEY-----\n";

    #[test]
    fn service_account_jwt_exchange_posts_signed_assertion_and_caches() {
        let dir = tempfile::tempdir().unwrap();
        let sa = dir.path().join("sa.json");
        let token_uri = "http://127.0.0.1:9/token";
        std::fs::write(
            &sa,
            json!({
                "type": "service_account",
                "client_email": "hermes@proj.iam.gserviceaccount.com",
                "private_key": TEST_PRIVATE_KEY,
                "private_key_id": "kid-1",
                "token_uri": token_uri,
                "project_id": "proj-from-file"
            })
            .to_string(),
        )
        .unwrap();
        let env = MapEnv::new(&[("GOOGLE_APPLICATION_CREDENTIALS", sa.to_str().unwrap())]);
        let http = ScriptedHttp::new(vec![
            ok_json(json!({"access_token": "sa-token", "expires_in": 3600})),
            Err("should be cached".to_owned()),
        ]);
        let native = NativeConfig {
            region: Some("global".to_owned()),
            ..NativeConfig::default()
        };
        let first = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            1000,
        )
        .unwrap();
        assert!(matches!(first, GeminiAuth::Bearer(token) if token == "sa-token"));
        let requests = http.requests();
        assert_eq!(requests[0].0, "POST");
        assert_eq!(requests[0].1, token_uri);
        let body = String::from_utf8(requests[0].3.clone().unwrap()).unwrap();
        assert!(body.contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer"));
        assert!(body.contains("assertion="));
        let second = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            1001,
        )
        .unwrap();
        assert!(matches!(second, GeminiAuth::Bearer(token) if token == "sa-token"));
        assert_eq!(
            resolve_gemini_project_id_with(&env, &native).as_deref(),
            Some("proj-from-file")
        );
    }

    #[test]
    fn vertex_credentials_path_wins_over_adc_and_refreshes_near_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.json");
        let b = dir.path().join("b.json");
        std::fs::write(&a, json!({"access_token": "from-vertex-path"}).to_string()).unwrap();
        std::fs::write(&b, json!({"access_token": "from-adc-env"}).to_string()).unwrap();
        let env = MapEnv::new(&[
            ("VERTEX_CREDENTIALS_PATH", a.to_str().unwrap()),
            ("GOOGLE_APPLICATION_CREDENTIALS", b.to_str().unwrap()),
        ]);
        let http = ScriptedHttp::new(Vec::new());
        let native = NativeConfig::default();
        let auth = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            10,
        )
        .unwrap();
        assert!(matches!(auth, GeminiAuth::Bearer(token) if token == "from-vertex-path"));

        // New content fingerprint means a fresh exchange; expires_in=1 is already within refresh
        // leeway, so a second call mints again rather than serving a stale cached token.
        let sa = dir.path().join("sa.json");
        let token_uri = "http://127.0.0.1:10/token";
        std::fs::write(
            &sa,
            json!({
                "type": "service_account",
                "client_email": "hermes@proj.iam.gserviceaccount.com",
                "private_key": TEST_PRIVATE_KEY,
                "token_uri": token_uri
            })
            .to_string(),
        )
        .unwrap();
        let env = MapEnv::new(&[("VERTEX_CREDENTIALS_PATH", sa.to_str().unwrap())]);
        let http = ScriptedHttp::new(vec![
            ok_json(json!({"access_token": "short-1", "expires_in": 1})),
            ok_json(json!({"access_token": "short-2", "expires_in": 1})),
        ]);
        let first = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            20,
        )
        .unwrap();
        let second = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            21,
        )
        .unwrap();
        assert!(matches!(first, GeminiAuth::Bearer(token) if token == "short-1"));
        assert!(matches!(second, GeminiAuth::Bearer(token) if token == "short-2"));
        assert_eq!(http.requests().len(), 2);
    }

    #[test]
    fn metadata_fallback_uses_loopback_host_and_token_header() {
        let env = MapEnv::new(&[("GCE_METADATA_HOST", "127.0.0.1:11")]);
        let http = ScriptedHttp::new(vec![
            ok_json(json!({"access_token": "metadata-token", "expires_in": 3600})),
            Err("should be cached".to_owned()),
        ]);
        let native = NativeConfig::default();
        let auth = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            30,
        )
        .unwrap();
        assert!(matches!(auth, GeminiAuth::Bearer(token) if token == "metadata-token"));
        let requests = http.requests();
        assert_eq!(
            requests[0].1,
            "http://127.0.0.1:11/computeMetadata/v1/instance/service-accounts/default/token"
        );
        assert!(
            requests[0]
                .2
                .iter()
                .any(|(key, value)| key == "metadata-flavor" && value == "Google")
        );
        let again = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            31,
        )
        .unwrap();
        assert!(matches!(again, GeminiAuth::Bearer(token) if token == "metadata-token"));
    }

    #[test]
    fn metadata_project_id_lookup_uses_loopback_header_and_caches() {
        // Cache keys include the unique loopback metadata host; clearing the shared cache here
        // would race parallel credential tests.
        let env = MapEnv::new(&[
            ("GCE_METADATA_HOST", "127.0.0.1:29"),
            ("GOOGLE_CLOUD_PROJECT", ""),
        ]);
        let http = ScriptedHttp::new(vec![
            Ok(HttpResponse {
                status: 200,
                body: b"metadata-project\n".to_vec(),
            }),
            Err("should be cached".to_owned()),
        ]);
        let native_cfg = NativeConfig {
            region: Some("us-central1".to_owned()),
            ..NativeConfig::default()
        };
        assert_eq!(
            resolve_gemini_project_id_http_with(&env, &http, &native_cfg).as_deref(),
            Some("metadata-project")
        );
        let requests = http.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].1,
            "http://127.0.0.1:29/computeMetadata/v1/project/project-id"
        );
        assert!(
            requests[0]
                .1
                .contains("/computeMetadata/v1/project/project-id")
        );
        assert!(
            requests[0]
                .2
                .iter()
                .any(|(k, v)| k == "metadata-flavor" && v == "Google")
        );
        assert_eq!(
            resolve_gemini_project_id_http_with(&env, &http, &native_cfg).as_deref(),
            Some("metadata-project")
        );
        assert_eq!(http.requests().len(), 1);
        assert_eq!(
            resolve_gemini_route_base_url_http_with(&env, &http, Some("vertex"), None, &native_cfg),
            "https://us-central1-aiplatform.googleapis.com/v1beta1/projects/metadata-project/locations/us-central1/publishers/google"
        );
    }

    #[test]
    fn api_key_static_precedence_and_failure_redaction() {
        let env = MapEnv::new(&[
            ("GOOGLE_API_KEY", "studio-key"),
            ("VERTEX_ACCESS_TOKEN", "vertex-token"),
        ]);
        let http = ScriptedHttp::new(Vec::new());
        let native = NativeConfig::default();
        let studio = resolve_gemini_auth_with(
            &env,
            &http,
            Some("gemini"),
            "https://generativelanguage.googleapis.com/v1beta",
            &native,
            None,
            40,
        )
        .unwrap();
        assert!(matches!(studio, GeminiAuth::ApiKey(key) if key == "studio-key"));
        let vertex = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            40,
        )
        .unwrap();
        assert!(matches!(vertex, GeminiAuth::Bearer(token) if token == "vertex-token"));

        let dir = tempfile::tempdir().unwrap();
        let sa = dir.path().join("sa.json");
        let token_uri = "http://127.0.0.1:12/token";
        std::fs::write(
            &sa,
            json!({
                "type": "service_account",
                "client_email": "hermes@proj.iam.gserviceaccount.com",
                "private_key": TEST_PRIVATE_KEY,
                "token_uri": token_uri
            })
            .to_string(),
        )
        .unwrap();
        let env = MapEnv::new(&[("VERTEX_CREDENTIALS_PATH", sa.to_str().unwrap())]);
        let http = ScriptedHttp::new(vec![status(500)]);
        let error = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &NativeConfig::default(),
            None,
            50,
        )
        .unwrap_err();
        assert!(!error.contains("super-secret-should-not-leak"));
        assert!(!error.contains("BEGIN PRIVATE KEY"));
        assert!(error.contains("500"));
    }

    #[test]
    fn default_metadata_host_project_lookup_is_bounded_and_cached() {
        // Only clear the fixed default-host project cache key; clearing the shared cache would
        // race parallel credential tests.
        let drop_key = |key: &str| {
            PROJECT_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(key);
        };
        let default_key = "http://metadata.google.internal";
        drop_key(default_key);
        let native = NativeConfig::default();
        let http = ScriptedHttp::new(vec![
            Ok(crate::native::HttpResponse {
                status: 200,
                body: b"metadata-default-project\n".to_vec(),
            }),
            Err("should be cached".to_owned()),
        ]);
        let env = MapEnv::new(&[]);
        assert_eq!(
            resolve_gemini_project_id_http_with(&env, &http, &native).as_deref(),
            Some("metadata-default-project")
        );
        let requests = http.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].1,
            "http://metadata.google.internal/computeMetadata/v1/project/project-id"
        );
        assert!(
            requests[0]
                .2
                .iter()
                .any(|(key, value)| key == "metadata-flavor" && value == "Google")
        );
        assert_eq!(
            resolve_gemini_project_id_http_with(&env, &http, &native).as_deref(),
            Some("metadata-default-project")
        );
        assert_eq!(http.requests().len(), 1);

        drop_key(default_key);
        let failing = ScriptedHttp::new(vec![status(500)]);
        assert!(resolve_gemini_project_id_http_with(&env, &failing, &native).is_none());
        assert_eq!(
            failing.requests()[0].1,
            "http://metadata.google.internal/computeMetadata/v1/project/project-id"
        );
    }

    #[test]
    fn project_id_env_beats_config_and_base_url_is_completed() {
        let env = MapEnv::new(&[("VERTEX_PROJECT_ID", "env-proj")]);
        let native = NativeConfig {
            region: Some("us-central1".to_owned()),
            project_id: Some("config-proj".to_owned()),
            ..NativeConfig::default()
        };
        assert_eq!(
            resolve_gemini_project_id_with(&env, &native).as_deref(),
            Some("env-proj")
        );
        assert_eq!(
            normalize_gemini_base_url_with(&env, Some("vertex"), "", &native),
            "https://us-central1-aiplatform.googleapis.com/v1beta1/projects/env-proj/locations/us-central1/publishers/google"
        );
    }
    #[test]
    fn external_account_workload_identity_exchanges_and_impersonates() {
        let dir = tempfile::tempdir().unwrap();
        let subject = dir.path().join("subject.jwt");
        std::fs::write(&subject, "k8s-subject-token\n").unwrap();
        let adc = dir.path().join("adc.json");
        std::fs::write(
            &adc,
            json!({
                "type": "external_account",
                "audience": "//iam.googleapis.com/projects/1/locations/global/workloadIdentityPools/p/providers/pr",
                "subject_token_type": "urn:ietf:params:oauth:token-type:jwt",
                "token_url": "http://127.0.0.1:31/v1/token",
                "credential_source": {"file": subject.to_str().unwrap()},
                "service_account_impersonation_url": "http://127.0.0.1:31/v1/impersonate",
                "project_id": "wif-project"
            })
            .to_string(),
        )
        .unwrap();
        let env = MapEnv::new(&[("GOOGLE_APPLICATION_CREDENTIALS", adc.to_str().unwrap())]);
        let http = ScriptedHttp::new(vec![
            ok_json(json!({"access_token": "federated-token", "expires_in": 3600})),
            ok_json(json!({
                "accessToken": "impersonated-token",
                "expireTime": "2099-01-01T00:00:00Z"
            })),
            Err("should be cached".to_owned()),
        ]);
        let native = NativeConfig::default();
        let first = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            900,
        )
        .unwrap();
        assert!(matches!(first, GeminiAuth::Bearer(token) if token == "impersonated-token"));
        let requests = http.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0, "POST");
        assert_eq!(requests[0].1, "http://127.0.0.1:31/v1/token");
        let body = String::from_utf8(requests[0].3.clone().unwrap()).unwrap();
        assert!(
            body.contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange")
        );
        assert!(body.contains("subject_token=k8s-subject-token"));
        assert!(body.contains(
            "requested_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token"
        ));
        assert_eq!(requests[1].1, "http://127.0.0.1:31/v1/impersonate");
        assert_eq!(
            requests[1]
                .2
                .iter()
                .find(|(key, _)| key == "authorization")
                .map(|(_, value)| value.as_str()),
            Some("Bearer federated-token")
        );
        let impersonation_body: Value =
            serde_json::from_slice(requests[1].3.as_deref().unwrap()).unwrap();
        assert_eq!(
            impersonation_body["scope"][0],
            "https://www.googleapis.com/auth/cloud-platform"
        );
        let again = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            901,
        )
        .unwrap();
        assert!(matches!(again, GeminiAuth::Bearer(token) if token == "impersonated-token"));
        assert_eq!(
            resolve_gemini_project_id_with(&env, &native).as_deref(),
            Some("wif-project")
        );
    }

    #[test]
    fn external_account_url_subject_token_honors_headers_and_json_format() {
        let dir = tempfile::tempdir().unwrap();
        let adc = dir.path().join("adc.json");
        std::fs::write(
            &adc,
            json!({
                "type": "external_account",
                "audience": "//iam.googleapis.com/projects/2/pools/p/providers/pr",
                "token_url": "http://127.0.0.1:32/v1/token",
                "credential_source": {
                    "url": "http://127.0.0.1:32/subject",
                    "headers": {"Metadata": "true"},
                    "format": {"type": "json", "subject_token_field_name": "token"}
                }
            })
            .to_string(),
        )
        .unwrap();
        let env = MapEnv::new(&[("GOOGLE_APPLICATION_CREDENTIALS", adc.to_str().unwrap())]);
        let http = ScriptedHttp::new(vec![
            ok_json(json!({"token": "url-subject-token"})),
            ok_json(json!({"access_token": "federated-only", "expires_in": 3600})),
        ]);
        let native = NativeConfig::default();
        let auth = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            910,
        )
        .unwrap();
        assert!(matches!(auth, GeminiAuth::Bearer(token) if token == "federated-only"));
        let requests = http.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0, "GET");
        assert_eq!(requests[0].1, "http://127.0.0.1:32/subject");
        assert!(
            requests[0]
                .2
                .iter()
                .any(|(key, value)| key == "Metadata" && value == "true")
        );
        let body = String::from_utf8(requests[1].3.clone().unwrap()).unwrap();
        assert!(body.contains("subject_token=url-subject-token"));
        assert!(body.contains("scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fcloud-platform"));
    }

    #[test]
    fn authorized_user_adc_refreshes_token_via_loopback_token_uri() {
        let dir = tempfile::tempdir().unwrap();
        let adc = dir.path().join("application_default_credentials.json");
        let token_uri = "http://127.0.0.1:13/token";
        std::fs::write(
            &adc,
            json!({
                "type": "authorized_user",
                "client_id": "adc-client",
                "client_secret": "adc-secret",
                "refresh_token": "adc-refresh",
                "token_uri": token_uri
            })
            .to_string(),
        )
        .unwrap();
        let env = MapEnv::new(&[("GOOGLE_APPLICATION_CREDENTIALS", adc.to_str().unwrap())]);
        let http = ScriptedHttp::new(vec![
            ok_json(json!({"access_token": "adc-jwt", "expires_in": 3600})),
            Err("should be cached".to_owned()),
        ]);
        let native = NativeConfig::default();
        let first = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            60,
        )
        .unwrap();
        assert!(matches!(first, GeminiAuth::Bearer(token) if token == "adc-jwt"));
        let requests = http.requests();
        assert_eq!(requests[0].1, token_uri);
        let body = String::from_utf8(requests[0].3.clone().unwrap()).unwrap();
        assert!(body.contains("grant_type=refresh_token"));
        assert!(body.contains("client_id=adc-client"));
        let again = resolve_gemini_auth_with(
            &env,
            &http,
            Some("vertex"),
            "https://aiplatform.googleapis.com",
            &native,
            None,
            61,
        )
        .unwrap();
        assert!(matches!(again, GeminiAuth::Bearer(token) if token == "adc-jwt"));
    }
}

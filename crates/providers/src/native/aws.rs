use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hermes_config::model::NativeConfig;
use serde_json::Value;

use super::*;

const AWS_REFRESH_LEEWAY_SECONDS: i64 = 300;
const AWS_UNKNOWN_EXPIRY_TTL_SECONDS: i64 = 900;
const CREDENTIAL_PROCESS_TIMEOUT_SECONDS: u64 = 15;
const ECS_TIMEOUT: Duration = Duration::from_secs(3);
const IMDS_TIMEOUT: Duration = Duration::from_secs(2);
const STS_TIMEOUT: Duration = Duration::from_secs(10);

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

#[derive(Clone)]
struct SigCredentials {
    access_key: String,
    secret_key: String,
    session_token: Option<String>,
}

struct CachedAwsCredentials {
    credentials: SigCredentials,
    refresh_at: i64,
}

struct LoadedAwsCredentials {
    credentials: SigCredentials,
    expires_at: Option<i64>,
    ttl_if_no_expiry: Option<i64>,
}

static CACHE: Mutex<BTreeMap<String, CachedAwsCredentials>> = Mutex::new(BTreeMap::new());

pub(super) fn clear_cache() {
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

fn cached(
    key: String,
    now: i64,
    load: impl FnOnce() -> Result<LoadedAwsCredentials, String>,
) -> Result<SigCredentials, String> {
    {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cache.get(&key) {
            if now < entry.refresh_at {
                return Ok(entry.credentials.clone());
            }
            cache.remove(&key);
        }
    }
    let LoadedAwsCredentials {
        credentials,
        expires_at,
        ttl_if_no_expiry,
    } = load()?;
    let refresh_at = match expires_at {
        Some(expires_at) => {
            if expires_at <= now {
                return Err("AWS credential source returned expired credentials".to_owned());
            }
            expires_at - AWS_REFRESH_LEEWAY_SECONDS
        }
        None => now + ttl_if_no_expiry.unwrap_or(AWS_UNKNOWN_EXPIRY_TTL_SECONDS),
    };
    if refresh_at > now {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.insert(
            key,
            CachedAwsCredentials {
                credentials: credentials.clone(),
                refresh_at,
            },
        );
    }
    Ok(credentials)
}

fn aws_profile_name(env: &dyn EnvSource, native: &NativeConfig) -> String {
    clean(native.profile.clone())
        .or_else(|| env.get("AWS_PROFILE"))
        .or_else(|| env.get("AWS_DEFAULT_PROFILE"))
        .unwrap_or_else(|| "default".to_owned())
}

fn profile_has_explicit_source(env: &dyn EnvSource, native: &NativeConfig) -> bool {
    clean(native.profile.clone()).is_some()
        || env.get("AWS_PROFILE").is_some()
        || env.get("AWS_DEFAULT_PROFILE").is_some()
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

fn config_path(env: &dyn EnvSource) -> PathBuf {
    clean(env.get("AWS_CONFIG_FILE"))
        .map(|path| expand_home_with(env, &path))
        .unwrap_or_else(|| expand_home_with(env, "~/.aws/config"))
}

fn credentials_path(env: &dyn EnvSource, native: &NativeConfig) -> PathBuf {
    clean(native.credentials.clone())
        .map(|path| expand_home_with(env, &path))
        .or_else(|| {
            clean(env.get("AWS_SHARED_CREDENTIALS_FILE")).map(|path| expand_home_with(env, &path))
        })
        .unwrap_or_else(|| expand_home_with(env, "~/.aws/credentials"))
}

fn resolve_aws_region_with(env: &dyn EnvSource, native: &NativeConfig, base_url: &str) -> String {
    let profile = aws_profile_name(env, native);
    clean(native.region.clone())
        .or_else(|| env.get("AWS_REGION"))
        .or_else(|| env.get("AWS_DEFAULT_REGION"))
        .or_else(|| aws_config_region(&read_ini(&config_path(env)), &profile))
        .or_else(|| bedrock_region_from_url(base_url))
        .unwrap_or_else(|| "us-east-1".to_owned())
}

pub fn resolve_aws_region(native: &NativeConfig, base_url: &str) -> String {
    resolve_aws_region_with(&ProcessEnv, native, base_url)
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

fn env_static_credentials(env: &dyn EnvSource) -> Option<SigCredentials> {
    let access_key = clean(env.get("AWS_ACCESS_KEY_ID"))?;
    let secret_key = clean(env.get("AWS_SECRET_ACCESS_KEY"))?;
    let session_token =
        clean(env.get("AWS_SESSION_TOKEN")).or_else(|| clean(env.get("AWS_SECURITY_TOKEN")));
    Some(SigCredentials {
        access_key,
        secret_key,
        session_token,
    })
}

fn profile_section(
    env: &dyn EnvSource,
    native: &NativeConfig,
    profile: &str,
) -> BTreeMap<String, String> {
    let credentials_file = read_ini(&credentials_path(env, native));
    let config_file = read_ini(&config_path(env));
    let mut merged = BTreeMap::new();
    let config_key = if profile == "default" {
        "default".to_owned()
    } else {
        format!("profile {profile}")
    };
    if let Some(section) = config_file
        .get(&config_key)
        .or_else(|| config_file.get(profile))
    {
        merged.extend(section.clone());
    }
    if let Some(section) = credentials_file
        .get(profile)
        .or_else(|| credentials_file.get(&config_key))
    {
        merged.extend(section.clone());
    }
    merged
}

/// Shared SSO profile fields resolved from `~/.aws/config` (`sso_session` / `sso-session`
/// sections or legacy `sso_start_url` + `sso_region`).
struct SsoProfile {
    start_url: String,
    session_name: Option<String>,
    region: String,
    account_id: String,
    role_name: String,
    endpoint: Option<String>,
}

fn sha1_hex(data: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, data);
    hex_bytes(digest.as_ref())
}

fn parse_sso_expiration_seconds(value: &Value) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(if number > 10_000_000_000 {
            number / 1000
        } else {
            number
        });
    }
    let text = value.as_str()?;
    let trimmed = text.trim();
    if let Ok(number) = trimmed.parse::<i64>() {
        return Some(if number > 10_000_000_000 {
            number / 1000
        } else {
            number
        });
    }
    parse_rfc3339(trimmed)
}

fn sso_cache_dir(env: &dyn EnvSource) -> Option<PathBuf> {
    if let Some(path) = clean(env.get("AWS_SSO_CACHE_DIR")) {
        return Some(expand_home_with(env, &path));
    }
    env.home()
        .map(|home| home.join(".aws").join("sso").join("cache"))
}

fn sso_token_from_value(
    value: &Value,
    expected_start_url: &str,
    now: i64,
) -> Result<Option<String>, ()> {
    let Some(access_token) = value
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
    else {
        return Ok(None);
    };
    if let Some(start_url) = value.get("startUrl").and_then(Value::as_str) {
        if start_url.trim() != expected_start_url {
            return Ok(None);
        }
    } else {
        return Ok(None);
    }
    let expires_at = value
        .get("expiresAt")
        .and_then(parse_sso_expiration_seconds)
        .ok_or(())?;
    if expires_at <= now {
        return Err(());
    }
    Ok(Some(access_token.to_owned()))
}

fn sso_access_token(env: &dyn EnvSource, profile: &SsoProfile, now: i64) -> Result<String, String> {
    let cache_dir = sso_cache_dir(env)
        .ok_or_else(|| "AWS SSO cache directory is unavailable; run `aws sso login`".to_owned())?;
    let mut candidates = vec![format!("{}.json", sha1_hex(profile.start_url.as_bytes()))];
    if let Some(session) = profile.session_name.as_deref() {
        let session_file = format!("{}.json", sha1_hex(session.as_bytes()));
        if !candidates.contains(&session_file) {
            candidates.push(session_file);
        }
    }
    let mut saw_expired = false;
    let mut best: Option<(i64, String)> = None;
    for name in &candidates {
        let path = cache_dir.join(name);
        let Some(text) = read_bounded_file(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        match sso_token_from_value(&value, &profile.start_url, now) {
            Ok(Some(token)) => {
                let expires_at = value
                    .get("expiresAt")
                    .and_then(parse_sso_expiration_seconds)
                    .unwrap_or(i64::MAX);
                if best.as_ref().is_none_or(|(at, _)| expires_at > *at) {
                    best = Some((expires_at, token));
                }
            }
            Err(()) => saw_expired = true,
            Ok(None) => {}
        }
    }
    if best.is_none()
        && let Ok(entries) = std::fs::read_dir(&cache_dir)
    {
        for (index, entry) in entries.flatten().enumerate() {
            if index >= 128 {
                break;
            }
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(text) = read_bounded_file(&path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            match sso_token_from_value(&value, &profile.start_url, now) {
                Ok(Some(token)) => {
                    let expires_at = value
                        .get("expiresAt")
                        .and_then(parse_sso_expiration_seconds)
                        .unwrap_or(i64::MAX);
                    if best.as_ref().is_none_or(|(at, _)| expires_at > *at) {
                        best = Some((expires_at, token));
                    }
                }
                Err(()) => saw_expired = true,
                Ok(None) => {}
            }
        }
    }
    if let Some((_, token)) = best {
        return Ok(token);
    }
    if saw_expired {
        return Err(
            "AWS SSO cached session token is expired; run `aws sso login` to refresh it".to_owned(),
        );
    }
    Err(format!(
        "AWS SSO cached session token for profile '{}' was not found; run `aws sso login` to refresh it",
        profile
            .session_name
            .as_deref()
            .unwrap_or(&profile.account_id)
    ))
}

fn sso_profile(
    env: &dyn EnvSource,
    native: &NativeConfig,
    _profile: &str,
    section: &BTreeMap<String, String>,
) -> Option<SsoProfile> {
    let account_id = profile_value(Some(section), "sso_account_id")?;
    let role_name = profile_value(Some(section), "sso_role_name")?;
    let session_name = profile_value(Some(section), "sso_session");
    let config_file = read_ini(&config_path(env));
    let session_section = session_name.as_deref().and_then(|name| {
        config_file
            .get(&format!("sso-session {name}"))
            .or_else(|| config_file.get(name))
    });
    let start_url = profile_value(Some(section), "sso_start_url")
        .or_else(|| profile_value(session_section, "sso_start_url"))?;
    let region = profile_value(Some(section), "sso_region")
        .or_else(|| profile_value(session_section, "sso_region"))
        .unwrap_or_else(|| resolve_aws_region_with(env, native, ""));
    let endpoint = clean(env.get("AWS_ENDPOINT_URL_SSO"))
        .or_else(|| clean(env.get("AWS_SSO_ENDPOINT")))
        .or_else(|| profile_value(Some(section), "sso_endpoint"))
        .or_else(|| profile_value(session_section, "sso_endpoint"))
        .or_else(|| profile_value(session_section, "endpoint_url"));
    Some(SsoProfile {
        start_url,
        session_name,
        region,
        account_id,
        role_name,
        endpoint,
    })
}

fn sso_role_credentials(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    profile: &SsoProfile,
    now: i64,
) -> Result<SigCredentials, String> {
    let token = sso_access_token(env, profile, now)?;
    let endpoint = profile
        .endpoint
        .clone()
        .unwrap_or_else(|| format!("https://portal.sso.{}.amazonaws.com", profile.region));
    let endpoint = endpoint.trim_end_matches('/').to_owned();
    let cache_key = format!(
        "sso:{}:{}:{}:{}",
        endpoint,
        profile.account_id,
        profile.role_name,
        sha256_hex(token.as_bytes())
    );
    cached(cache_key, now, || {
        let url = format!(
            "{endpoint}/federation/credentials?account_id={}&role_name={}",
            uri_encode(&profile.account_id, true),
            uri_encode(&profile.role_name, true)
        );
        let headers = vec![("x-amz-sso_bearer_token".to_owned(), token.clone())];
        let response = http.request("GET", &url, &headers, None, STS_TIMEOUT)?;
        if response.status != 200 {
            return Err(format!(
                "AWS SSO GetRoleCredentials failed with HTTP {}",
                response.status
            ));
        }
        let value: Value = serde_json::from_slice(&response.body)
            .map_err(|_| "AWS SSO GetRoleCredentials returned invalid JSON".to_owned())?;
        let credentials = value
            .get("roleCredentials")
            .filter(|value| value.is_object())
            .ok_or_else(|| {
                "AWS SSO GetRoleCredentials response had no roleCredentials".to_owned()
            })?;
        let access_key = credentials
            .get("accessKeyId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "AWS SSO GetRoleCredentials response had no accessKeyId".to_owned())?
            .to_owned();
        let secret_key = credentials
            .get("secretAccessKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "AWS SSO GetRoleCredentials response had no secretAccessKey".to_owned())?
            .to_owned();
        let session_token = credentials
            .get("sessionToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let expires_at = credentials
            .get("expiration")
            .and_then(parse_sso_expiration_seconds);
        Ok(LoadedAwsCredentials {
            credentials: SigCredentials {
                access_key,
                secret_key,
                session_token,
            },
            expires_at,
            ttl_if_no_expiry: Some(AWS_UNKNOWN_EXPIRY_TTL_SECONDS),
        })
    })
}

fn run_credential_process(command: &str, profile: &str) -> Result<String, String> {
    let mut process = if cfg!(windows) {
        #[cfg(windows)]
        use std::os::windows::process::CommandExt;
        let mut process = Command::new("cmd");
        process.arg("/C");
        #[cfg(windows)]
        process.raw_arg(command);
        #[cfg(not(windows))]
        process.arg(command);
        process
    } else {
        let mut process = Command::new("/bin/sh");
        process.args(["-c", command]);
        process
    };
    let mut child = process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| {
            format!("AWS credential_process for profile '{profile}' could not be executed")
        })?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(pipe) = pipe {
                let _ = pipe
                    .take((MAX_CREDENTIAL_BODY + 1) as u64)
                    .read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = read(stdout.map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let stderr = read(stderr.map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let deadline = Instant::now() + Duration::from_secs(CREDENTIAL_PROCESS_TIMEOUT_SECONDS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = stdout.join().unwrap_or_default();
                let _err = stderr.join().unwrap_or_default();
                if !status.success() {
                    let code = status
                        .code()
                        .map_or_else(|| "signal".to_owned(), |code| code.to_string());
                    return Err(format!(
                        "AWS credential_process for profile '{profile}' exited {code}"
                    ));
                }
                if out.len() > MAX_CREDENTIAL_BODY {
                    return Err(format!(
                        "AWS credential_process for profile '{profile}' produced too much output"
                    ));
                }
                return Ok(String::from_utf8_lossy(&out).into_owned());
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout.join();
                let _ = stderr.join();
                return Err(format!(
                    "AWS credential_process for profile '{profile}' timed out"
                ));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout.join();
                let _ = stderr.join();
                return Err(format!(
                    "AWS credential_process for profile '{profile}' could not be waited on"
                ));
            }
        }
    }
}

fn parse_expiration(value: &Value) -> Option<i64> {
    value
        .as_str()
        .and_then(parse_rfc3339)
        .or_else(|| value.as_i64())
}

fn parse_credential_process(output: &str, profile: &str) -> Result<LoadedAwsCredentials, String> {
    let value: Value = serde_json::from_str(output.trim()).map_err(|_| {
        format!("AWS credential_process for profile '{profile}' returned invalid JSON")
    })?;
    if value
        .get("Version")
        .and_then(Value::as_i64)
        .is_some_and(|version| version != 1)
    {
        return Err(format!(
            "AWS credential_process for profile '{profile}' returned an unsupported version"
        ));
    }
    let access_key = value
        .get("AccessKeyId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            format!("AWS credential_process for profile '{profile}' returned no AccessKeyId")
        })?
        .to_owned();
    let secret_key = value
        .get("SecretAccessKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            format!("AWS credential_process for profile '{profile}' returned no SecretAccessKey")
        })?
        .to_owned();
    let session_token = value
        .get("SessionToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let expires_at = value.get("Expiration").and_then(parse_expiration);
    Ok(LoadedAwsCredentials {
        credentials: SigCredentials {
            access_key,
            secret_key,
            session_token,
        },
        expires_at,
        ttl_if_no_expiry: Some(AWS_UNKNOWN_EXPIRY_TTL_SECONDS),
    })
}

fn form_encode(value: &str) -> String {
    uri_encode(value, true)
}

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let value = xml[start..end].trim();
    (!value.is_empty()).then(|| value.to_owned())
}

struct StsConfig {
    endpoint: String,
    region: String,
}

/// Sign an AWS service request with Signature Version 4 and return every header to send
/// (lowercased names, including `host`, `x-amz-date`, optional `x-amz-security-token` and
/// `authorization`). Shared by STS exchanges and Google's AWS workload-identity subject token.
#[allow(clippy::too_many_arguments)]
pub(super) fn sigv4_signed_headers(
    method: &str,
    url: &reqwest::Url,
    service: &str,
    region: &str,
    access_key: &str,
    secret_key: &str,
    session_token: Option<&str>,
    extra_headers: &[(String, String)],
    body: &[u8],
    timestamp: chrono::DateTime<chrono::Utc>,
) -> Vec<(String, String)> {
    let host = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
        None => url.host_str().unwrap_or_default().to_owned(),
    };
    let amz_date = timestamp.format("%Y%m%dT%H%M%SZ").to_string();
    let date = timestamp.format("%Y%m%d").to_string();
    let mut signed: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in extra_headers {
        signed.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
    }
    signed.insert("host".to_owned(), host);
    signed.insert("x-amz-date".to_owned(), amz_date.clone());
    if let Some(token) = session_token {
        signed.insert("x-amz-security-token".to_owned(), token.to_owned());
    }
    let canonical_headers: String = signed
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", collapse_whitespace(value)))
        .collect();
    let signed_headers = signed
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request = format!(
        "{method}\n{}\n{}\n{canonical_headers}\n{signed_headers}\n{}",
        canonical_uri(url),
        canonical_query(url),
        hex_sha256(body)
    );
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex_sha256(canonical_request.as_bytes())
    );
    let key = signing_key(secret_key, &date, region, service);
    let signature = hex_bytes(&hmac_sha256(&key, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );
    let mut headers: Vec<(String, String)> = signed.into_iter().collect();
    headers.push(("authorization".to_owned(), authorization));
    headers
}

/// Resolve the configured `DurationSeconds` for `AssumeRoleWithWebIdentity` (default 3600).
fn web_identity_duration(
    env: &dyn EnvSource,
    section: Option<&BTreeMap<String, String>>,
) -> Result<u64, String> {
    let raw = profile_value(section, "duration_seconds")
        .or_else(|| profile_value(section, "web_identity_duration_seconds"))
        .or_else(|| clean(env.get("AWS_ROLE_DURATION_SECONDS")))
        .or_else(|| clean(env.get("AWS_WEB_IDENTITY_DURATION_SECONDS")));
    let Some(raw) = raw else {
        return Ok(3600);
    };
    let value = raw.parse::<u64>().map_err(|_| {
        "AWS web identity DurationSeconds must be an integer between 900 and 43200".to_owned()
    })?;
    if !(900..=43200).contains(&value) {
        return Err(
            "AWS web identity DurationSeconds must be an integer between 900 and 43200".to_owned(),
        );
    }
    Ok(value)
}

fn profile_value(section: Option<&BTreeMap<String, String>>, key: &str) -> Option<String> {
    section
        .and_then(|section| section.get(key))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Resolve STS endpoint and signing region from the standard AWS environment overrides, the
/// active shared-config/credentials profile (`sts_region`, `sts_endpoint` / `endpoint_url`,
/// `sts_regional_endpoints`), and the route configuration.
fn sts_config(
    env: &dyn EnvSource,
    native: &NativeConfig,
    section: Option<&BTreeMap<String, String>>,
) -> StsConfig {
    let region = clean(env.get("AWS_STS_REGION"))
        .or_else(|| profile_value(section, "sts_region"))
        .or_else(|| clean(env.get("AWS_REGION")))
        .or_else(|| clean(env.get("AWS_DEFAULT_REGION")))
        .unwrap_or_else(|| resolve_aws_region_with(env, native, ""));
    let endpoint = clean(env.get("AWS_ENDPOINT_URL_STS"))
        .or_else(|| clean(env.get("AWS_STS_ENDPOINT")))
        .or_else(|| profile_value(section, "sts_endpoint"))
        .or_else(|| profile_value(section, "endpoint_url"))
        .or_else(|| clean(env.get("AWS_ENDPOINT_URL")));
    if let Some(endpoint) = endpoint {
        return StsConfig {
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            region,
        };
    }
    let legacy = clean(env.get("AWS_STS_REGIONAL_ENDPOINTS"))
        .or_else(|| profile_value(section, "sts_regional_endpoints"))
        .is_some_and(|mode| mode.eq_ignore_ascii_case("legacy"));
    let endpoint = if legacy {
        "https://sts.amazonaws.com".to_owned()
    } else {
        format!("https://sts.{region}.amazonaws.com")
    };
    StsConfig { endpoint, region }
}

#[allow(clippy::too_many_arguments)]
fn assume_role(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    native: &NativeConfig,
    source_key: &str,
    source: &SigCredentials,
    role_arn: &str,
    session_name: &str,
    external_id: Option<&str>,
    now: i64,
) -> Result<SigCredentials, String> {
    let section = profile_section(env, native, source_key);
    let StsConfig { endpoint, region } =
        sts_config(env, native, (!section.is_empty()).then_some(&section));
    let cache_key = format!(
        "sts:{}:{}:{}:{}:{}:{}:{}:{}",
        endpoint,
        region,
        role_arn,
        session_name,
        external_id.unwrap_or(""),
        source.access_key,
        source_key,
        sha256_hex(source.secret_key.as_bytes())
    );
    cached(cache_key, now, || {
        let mut pairs = vec![
            ("Action", "AssumeRole"),
            ("Version", "2011-06-15"),
            ("RoleArn", role_arn),
            ("RoleSessionName", session_name),
            ("DurationSeconds", "3600"),
        ];
        if let Some(external_id) = external_id {
            pairs.push(("ExternalId", external_id));
        }
        let body = pairs
            .iter()
            .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        let url =
            reqwest::Url::parse(&endpoint).map_err(|_| "invalid AWS STS endpoint".to_owned())?;
        let host = match url.port() {
            Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
            None => url.host_str().unwrap_or_default().to_owned(),
        };
        let timestamp = chrono::Utc::now();
        let amz_date = timestamp.format("%Y%m%dT%H%M%SZ").to_string();
        let date = timestamp.format("%Y%m%d").to_string();
        let mut signed = vec![
            (
                "content-type".to_owned(),
                "application/x-www-form-urlencoded".to_owned(),
            ),
            ("host".to_owned(), host.clone()),
            ("x-amz-date".to_owned(), amz_date.clone()),
        ];
        if let Some(token) = &source.session_token {
            signed.push(("x-amz-security-token".to_owned(), token.clone()));
        }
        signed.sort_by(|a, b| a.0.cmp(&b.0));
        let canonical_headers: String = signed
            .iter()
            .map(|(name, value)| format!("{name}:{}\n", collapse_whitespace(value)))
            .collect();
        let signed_headers = signed
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(";");
        let canonical_request = format!(
            "POST\n{}\n\n{}\n{}\n{}",
            canonical_uri(&url),
            canonical_headers,
            signed_headers,
            hex_sha256(body.as_bytes())
        );
        let scope = format!("{date}/{region}/sts/aws4_request");
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            hex_sha256(canonical_request.as_bytes())
        );
        let key = signing_key(&source.secret_key, &date, &region, "sts");
        let signature = hex_bytes(&hmac_sha256(&key, string_to_sign.as_bytes()));
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            source.access_key
        );
        let mut headers = vec![
            (
                "content-type".to_owned(),
                "application/x-www-form-urlencoded".to_owned(),
            ),
            ("host".to_owned(), host),
            ("x-amz-date".to_owned(), amz_date),
            ("authorization".to_owned(), authorization),
        ];
        if let Some(token) = &source.session_token {
            headers.push(("x-amz-security-token".to_owned(), token.clone()));
        }
        let response = http.request(
            "POST",
            &endpoint,
            &headers,
            Some(body.as_bytes()),
            STS_TIMEOUT,
        )?;
        if response.status != 200 {
            return Err(format!(
                "AWS STS AssumeRole failed with HTTP {}",
                response.status
            ));
        }
        let xml = String::from_utf8_lossy(&response.body);
        let access_key = xml_tag(&xml, "AccessKeyId")
            .ok_or_else(|| "AWS STS AssumeRole response had no credentials".to_owned())?;
        let secret_key = xml_tag(&xml, "SecretAccessKey")
            .ok_or_else(|| "AWS STS AssumeRole response had no credentials".to_owned())?;
        let session_token = xml_tag(&xml, "SessionToken");
        let expires_at = xml_tag(&xml, "Expiration").and_then(|value| parse_rfc3339(&value));
        Ok(LoadedAwsCredentials {
            credentials: SigCredentials {
                access_key,
                secret_key,
                session_token,
            },
            expires_at,
            ttl_if_no_expiry: Some(AWS_UNKNOWN_EXPIRY_TTL_SECONDS),
        })
    })
}

/// `AssumeRoleWithWebIdentity`: exchange an OIDC web-identity token file for temporary AWS
/// credentials (EKS IRSA / CI workload identity). The STS call is unsigned and cached until the
/// credential expiry.
#[allow(clippy::too_many_arguments)]
fn assume_role_with_web_identity(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    native: &NativeConfig,
    section: Option<&BTreeMap<String, String>>,
    token_path: &Path,
    role_arn: &str,
    session_name: &str,
    now: i64,
) -> Result<SigCredentials, String> {
    let token = read_bounded_file(token_path)
        .map(|text| text.trim().to_owned())
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "AWS web identity token file is missing, empty or unreadable".to_owned())?;
    let duration = web_identity_duration(env, section)?;
    let duration_text = duration.to_string();
    let StsConfig { endpoint, .. } = sts_config(env, native, section);
    let cache_key = format!(
        "web_identity:{}:{}:{}:{}:{}",
        endpoint,
        role_arn,
        session_name,
        duration,
        sha256_hex(token.as_bytes())
    );
    cached(cache_key, now, || {
        let body = [
            ("Action", "AssumeRoleWithWebIdentity"),
            ("Version", "2011-06-15"),
            ("RoleArn", role_arn),
            ("RoleSessionName", session_name),
            ("DurationSeconds", duration_text.as_str()),
            ("WebIdentityToken", token.as_str()),
        ]
        .iter()
        .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
        let url =
            reqwest::Url::parse(&endpoint).map_err(|_| "invalid AWS STS endpoint".to_owned())?;
        let host = match url.port() {
            Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
            None => url.host_str().unwrap_or_default().to_owned(),
        };
        let headers = vec![
            (
                "content-type".to_owned(),
                "application/x-www-form-urlencoded".to_owned(),
            ),
            ("host".to_owned(), host),
        ];
        let response = http.request(
            "POST",
            &endpoint,
            &headers,
            Some(body.as_bytes()),
            STS_TIMEOUT,
        )?;
        if response.status != 200 {
            return Err(format!(
                "AWS STS AssumeRoleWithWebIdentity failed with HTTP {}",
                response.status
            ));
        }
        let xml = String::from_utf8_lossy(&response.body);
        let access_key = xml_tag(&xml, "AccessKeyId")
            .or_else(|| xml_tag(&xml, "AccessKeyID"))
            .ok_or_else(|| {
                "AWS STS AssumeRoleWithWebIdentity response had no credentials".to_owned()
            })?;
        let secret_key = xml_tag(&xml, "SecretAccessKey").ok_or_else(|| {
            "AWS STS AssumeRoleWithWebIdentity response had no credentials".to_owned()
        })?;
        let session_token = xml_tag(&xml, "SessionToken");
        let expires_at = xml_tag(&xml, "Expiration").and_then(|value| parse_rfc3339(&value));
        Ok(LoadedAwsCredentials {
            credentials: SigCredentials {
                access_key,
                secret_key,
                session_token,
            },
            expires_at,
            ttl_if_no_expiry: Some(AWS_UNKNOWN_EXPIRY_TTL_SECONDS),
        })
    })
}

fn resolve_named_profile(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    native: &NativeConfig,
    profile: &str,
    now: i64,
    depth: usize,
) -> Result<SigCredentials, String> {
    if depth > 4 {
        return Err("AWS profile source chain is too deep or cyclic".to_owned());
    }
    let section = profile_section(env, native, profile);
    if section.is_empty() {
        return Err(format!(
            "AWS profile '{profile}' was not found in shared config/credentials files"
        ));
    }
    if let Some(command) = section
        .get("credential_process")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        let key = format!(
            "process:{}:{}:{}",
            profile,
            credentials_path(env, native).display(),
            sha256_hex(command.as_bytes())
        );
        return cached(key, now, || {
            let output = run_credential_process(command, profile)?;
            parse_credential_process(&output, profile)
        });
    }
    if let Some(role_arn) = section
        .get("role_arn")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        if let Some(token_file) = section
            .get("web_identity_token_file")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            let session_name = section
                .get("role_session_name")
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .unwrap_or("hermes-session");
            let path = expand_home_with(env, token_file);
            return assume_role_with_web_identity(
                env,
                http,
                native,
                Some(&section),
                &path,
                role_arn,
                session_name,
                now,
            );
        }
        let source = match section
            .get("source_profile")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            Some(source_profile) => {
                resolve_named_profile(env, http, native, source_profile, now, depth + 1)?
            }
            None => match section
                .get("credential_source")
                .map(|value| value.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("environment") | Some("env") => {
                    env_static_credentials(env).ok_or_else(|| {
                        "AWS assume-role credential_source=Environment but environment keys are missing"
                            .to_owned()
                    })?
                }
                Some("ec2instancemetadata") | Some("ec2") => fetch_imds(env, http, now)?,
                Some("ecscontainer") | Some("ecs") => fetch_ecs(env, http, now)?,
                Some(other) => {
                    return Err(format!(
                        "AWS profile '{profile}' uses unsupported credential_source '{other}'"
                    ));
                }
                None => env_static_credentials(env).ok_or_else(|| {
                    format!(
                        "AWS profile '{profile}' has role_arn but no source_profile or ambient credentials"
                    )
                })?,
            },
        };
        let session_name = section
            .get("role_session_name")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .unwrap_or("hermes-session");
        let external_id = section
            .get("external_id")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty());
        return assume_role(
            env,
            http,
            native,
            profile,
            &source,
            role_arn,
            session_name,
            external_id,
            now,
        );
    }
    if let Some(sso) = sso_profile(env, native, profile, &section) {
        return sso_role_credentials(env, http, &sso, now);
    }
    let access = section
        .get("aws_access_key_id")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    let secret = section
        .get("aws_secret_access_key")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    if let (Some(access), Some(secret)) = (access, secret) {
        let session_token = section
            .get("aws_session_token")
            .or_else(|| section.get("aws_security_token"))
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        return Ok(SigCredentials {
            access_key: access.to_owned(),
            secret_key: secret.to_owned(),
            session_token,
        });
    }
    Err(format!(
        "AWS profile '{profile}' has no usable credentials (set keys, credential_process, or role_arn)"
    ))
}

fn parse_metadata_credentials(
    body: &[u8],
    source_label: &str,
) -> Result<LoadedAwsCredentials, String> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| format!("{source_label} returned invalid credentials JSON"))?;
    if let Some(code) = value.get("Code").and_then(Value::as_str)
        && !code.eq_ignore_ascii_case("Success")
    {
        return Err(format!("{source_label} returned an error status"));
    }
    let access_key = value
        .get("AccessKeyId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{source_label} returned no AccessKeyId"))?
        .to_owned();
    let secret_key = value
        .get("SecretAccessKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{source_label} returned no SecretAccessKey"))?
        .to_owned();
    let session_token = value
        .get("Token")
        .or_else(|| value.get("SessionToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let expires_at = value
        .get("Expiration")
        .and_then(parse_expiration)
        .or_else(|| {
            value
                .get("ExpiresAt")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339)
        });
    Ok(LoadedAwsCredentials {
        credentials: SigCredentials {
            access_key,
            secret_key,
            session_token,
        },
        expires_at,
        ttl_if_no_expiry: Some(AWS_UNKNOWN_EXPIRY_TTL_SECONDS),
    })
}

fn fetch_ecs(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    now: i64,
) -> Result<SigCredentials, String> {
    let endpoint = if let Some(relative) = clean(env.get("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"))
    {
        if !relative.starts_with('/') {
            return Err("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI must start with '/'".to_owned());
        }
        format!("http://169.254.170.2{relative}")
    } else if let Some(full) = clean(env.get("AWS_CONTAINER_CREDENTIALS_FULL_URI")) {
        full
    } else {
        return Err("no ECS credential endpoint configured".to_owned());
    };
    let _url =
        reqwest::Url::parse(&endpoint).map_err(|_| "invalid ECS credential endpoint".to_owned())?;
    let authorization = clean(env.get("AWS_CONTAINER_AUTHORIZATION_TOKEN")).or_else(|| {
        clean(env.get("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE"))
            .map(|path| expand_home_with(env, &path))
            .and_then(|path| read_bounded_file(&path))
            .and_then(|value| clean(Some(value)))
    });
    let key = format!(
        "ecs:{}:{}",
        endpoint,
        sha256_hex(authorization.as_deref().unwrap_or("").as_bytes())
    );
    cached(key, now, || {
        let mut headers = Vec::new();
        if let Some(token) = authorization.as_deref() {
            headers.push(("authorization".to_owned(), token.to_owned()));
        }
        let response = http.request("GET", &endpoint, &headers, None, ECS_TIMEOUT)?;
        if response.status != 200 {
            return Err(format!(
                "AWS ECS credential endpoint failed with HTTP {}",
                response.status
            ));
        }
        parse_metadata_credentials(&response.body, "AWS ECS credential endpoint")
    })
}

fn fetch_imds(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    now: i64,
) -> Result<SigCredentials, String> {
    if env
        .get("AWS_EC2_METADATA_DISABLED")
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
    {
        return Err("AWS EC2 metadata is disabled".to_owned());
    }
    let base = clean(env.get("AWS_EC2_METADATA_SERVICE_ENDPOINT"))
        .or_else(|| clean(env.get("AWS_METADATA_SERVICE_ENDPOINT")))
        .unwrap_or_else(|| "http://169.254.169.254".to_owned());
    let base = base.trim_end_matches('/').to_owned();
    let _base_url =
        reqwest::Url::parse(&base).map_err(|_| "invalid AWS metadata endpoint".to_owned())?;

    // One cache entry per metadata endpoint; the role name and token are resolved inside.
    let key = format!("imds:{base}");
    cached(key, now, || {
        let token_url = format!("{base}/latest/api/token");
        let token_headers = vec![(
            "x-aws-ec2-metadata-token-ttl-seconds".to_owned(),
            "21600".to_owned(),
        )];
        let token = match http.request("PUT", &token_url, &token_headers, None, IMDS_TIMEOUT) {
            Ok(response) if response.status == 200 => {
                let token = String::from_utf8_lossy(&response.body).trim().to_owned();
                (!token.is_empty()).then_some(token)
            }
            Ok(response) if matches!(response.status, 403..=405) => None,
            Ok(response) => {
                return Err(format!(
                    "AWS IMDS token request failed with HTTP {}",
                    response.status
                ));
            }
            Err(error) => return Err(error),
        };
        let mut headers = Vec::new();
        if let Some(token) = token.as_deref() {
            headers.push(("x-aws-ec2-metadata-token".to_owned(), token.to_owned()));
        }
        let roles_url = format!("{base}/latest/meta-data/iam/security-credentials/");
        let response = http.request("GET", &roles_url, &headers, None, IMDS_TIMEOUT)?;
        if response.status != 200 {
            return Err(format!(
                "AWS IMDS role listing failed with HTTP {}",
                response.status
            ));
        }
        let role = String::from_utf8_lossy(&response.body)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .ok_or_else(|| "AWS IMDS returned no instance role".to_owned())?
            .to_owned();
        if role.contains('/') || role.contains('?') || role.contains('#') {
            return Err("AWS IMDS returned an invalid role name".to_owned());
        }
        let credentials_url = format!("{base}/latest/meta-data/iam/security-credentials/{role}");
        let response = http.request("GET", &credentials_url, &headers, None, IMDS_TIMEOUT)?;
        if response.status != 200 {
            return Err(format!(
                "AWS IMDS credential request failed with HTTP {}",
                response.status
            ));
        }
        parse_metadata_credentials(&response.body, "AWS IMDS")
    })
}

fn resolve_aws_auth_with(
    env: &dyn EnvSource,
    http: &dyn CredentialHttp,
    native: &NativeConfig,
    inline_key: Option<&str>,
    base_url: &str,
    now: i64,
) -> Result<AwsAuth, String> {
    let bearer = clean(inline_key.map(str::to_owned))
        .or_else(|| clean(native.api_key.clone()))
        .or_else(|| {
            native
                .key_env
                .as_deref()
                .and_then(|name| env.get(name))
                .and_then(|value| clean(Some(value)))
        })
        .or_else(|| env.get("AWS_BEARER_TOKEN_BEDROCK"));
    if let Some(token) = bearer
        && token != "aws-sdk"
        && token != "no-key-required"
    {
        return Ok(AwsAuth::Bearer(token));
    }
    let region = resolve_aws_region_with(env, native, base_url);
    if let Some(credentials) = env_static_credentials(env) {
        return Ok(AwsAuth::SigV4 {
            access_key: credentials.access_key,
            secret_key: credentials.secret_key,
            session_token: credentials.session_token,
            region,
        });
    }
    if let (Some(token_file), Some(role_arn)) = (
        clean(env.get("AWS_WEB_IDENTITY_TOKEN_FILE")),
        clean(env.get("AWS_ROLE_ARN")),
    ) {
        let session_name =
            clean(env.get("AWS_ROLE_SESSION_NAME")).unwrap_or_else(|| "hermes-session".to_owned());
        let path = expand_home_with(env, &token_file);
        let credentials = assume_role_with_web_identity(
            env,
            http,
            native,
            None,
            &path,
            &role_arn,
            &session_name,
            now,
        )?;
        return Ok(AwsAuth::SigV4 {
            access_key: credentials.access_key,
            secret_key: credentials.secret_key,
            session_token: credentials.session_token,
            region,
        });
    }
    let profile = aws_profile_name(env, native);
    let section_exists = !profile_section(env, native, &profile).is_empty();
    if section_exists || profile_has_explicit_source(env, native) {
        match resolve_named_profile(env, http, native, &profile, now, 0) {
            Ok(credentials) => {
                return Ok(AwsAuth::SigV4 {
                    access_key: credentials.access_key,
                    secret_key: credentials.secret_key,
                    session_token: credentials.session_token,
                    region,
                });
            }
            Err(error) if section_exists => return Err(error),
            Err(_) => {}
        }
    }
    if env.get("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI").is_some()
        || env.get("AWS_CONTAINER_CREDENTIALS_FULL_URI").is_some()
    {
        let credentials = fetch_ecs(env, http, now)?;
        return Ok(AwsAuth::SigV4 {
            access_key: credentials.access_key,
            secret_key: credentials.secret_key,
            session_token: credentials.session_token,
            region,
        });
    }
    match fetch_imds(env, http, now) {
        Ok(credentials) => Ok(AwsAuth::SigV4 {
            access_key: credentials.access_key,
            secret_key: credentials.secret_key,
            session_token: credentials.session_token,
            region,
        }),
        Err(_) => Err(
            "No AWS credentials available for Bedrock. Set AWS_BEARER_TOKEN_BEDROCK, AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY, AWS_PROFILE (shared credentials/config with SSO, credential_process, role_arn, or web_identity_token_file), AWS_WEB_IDENTITY_TOKEN_FILE + AWS_ROLE_ARN, ECS container credentials, or an EC2 instance role, or configure model.api_key / model.credentials / model.profile."
                .to_owned(),
        ),
    }
}

/// Resolve Bedrock auth. `inline_key` is a route credential (usually the Bedrock API key).
pub fn resolve_aws_auth(
    native: &NativeConfig,
    inline_key: Option<&str>,
    base_url: &str,
) -> Result<AwsAuth, String> {
    resolve_aws_auth_with(
        &ProcessEnv,
        &RealHttp,
        native,
        inline_key,
        base_url,
        now_unix(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::test_support::{MapEnv, ScriptedHttp, ok_json, ok_xml, status};
    use serde_json::json;

    fn native() -> NativeConfig {
        NativeConfig {
            region: Some("eu-west-1".to_owned()),
            ..NativeConfig::default()
        }
    }

    fn sig_parts(auth: AwsAuth) -> (String, String, Option<String>, String) {
        match auth {
            AwsAuth::SigV4 {
                access_key,
                secret_key,
                session_token,
                region,
            } => (access_key, secret_key, session_token, region),
            AwsAuth::Bearer(_) => panic!("expected SigV4"),
        }
    }

    #[test]
    fn precedence_bearer_then_env_then_profile() {
        let env = MapEnv::new(&[
            ("AWS_BEARER_TOKEN_BEDROCK", "bearer-key"),
            ("AWS_ACCESS_KEY_ID", "env-access"),
            ("AWS_SECRET_ACCESS_KEY", "env-secret"),
        ]);
        let http = ScriptedHttp::new(Vec::new());
        let auth =
            resolve_aws_auth_with(&env, &http, &native(), None, "http://127.0.0.1", 1).unwrap();
        assert!(matches!(auth, AwsAuth::Bearer(token) if token == "bearer-key"));

        let env = MapEnv::new(&[
            ("AWS_ACCESS_KEY_ID", "env-access"),
            ("AWS_SECRET_ACCESS_KEY", "env-secret"),
        ]);
        let (access, secret, _, region) = sig_parts(
            resolve_aws_auth_with(&env, &http, &native(), None, "http://127.0.0.1", 1).unwrap(),
        );
        assert_eq!(
            (access.as_str(), secret.as_str()),
            ("env-access", "env-secret")
        );
        assert_eq!(region, "eu-west-1");
    }

    #[test]
    fn credential_process_is_cached_and_expiry_refreshes() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = dir.path().join("credentials");
        let command = if cfg!(windows) {
            "echo {\"Version\": 1, \"AccessKeyId\": \"PROCKEY\", \"SecretAccessKey\": \"procsecret\", \"SessionToken\": \"proctoken\", \"Expiration\": \"2099-01-01T00:00:00Z\"}"
        } else {
            "printf '%s' '{\"Version\": 1, \"AccessKeyId\": \"PROCKEY\", \"SecretAccessKey\": \"procsecret\", \"SessionToken\": \"proctoken\", \"Expiration\": \"2099-01-01T00:00:00Z\"}'"
        };
        std::fs::write(
            &credentials,
            format!("[work]\ncredential_process = {command}\n"),
        )
        .unwrap();
        let env = MapEnv::new(&[("AWS_PROFILE", "work")]);
        let native = NativeConfig {
            region: Some("us-west-2".to_owned()),
            credentials: Some(credentials.display().to_string()),
            ..NativeConfig::default()
        };
        let http = ScriptedHttp::new(Vec::new());
        let first =
            resolve_aws_auth_with(&env, &http, &native, None, "http://127.0.0.1", 100).unwrap();
        let second =
            resolve_aws_auth_with(&env, &http, &native, None, "http://127.0.0.1", 100).unwrap();
        let (access, secret, token, _) = sig_parts(first);
        assert_eq!(access, "PROCKEY");
        assert_eq!(secret, "procsecret");
        assert_eq!(token.as_deref(), Some("proctoken"));
        assert!(matches!(second, AwsAuth::SigV4 { .. }));
    }

    #[test]
    fn ecs_credentials_use_loopback_injection_token_and_cache() {
        let env = MapEnv::new(&[
            (
                "AWS_CONTAINER_CREDENTIALS_FULL_URI",
                "http://127.0.0.1:9/creds",
            ),
            ("AWS_CONTAINER_AUTHORIZATION_TOKEN", "ecs-auth-token"),
        ]);
        let http = ScriptedHttp::new(vec![
            ok_json(json!({
                "AccessKeyId": "ECSKEY",
                "SecretAccessKey": "ecssecret",
                "Token": "ecstoken",
                "Expiration": "2099-01-01T00:00:00Z"
            })),
            Err("should not be called twice".to_owned()),
        ]);
        let auth =
            resolve_aws_auth_with(&env, &http, &native(), None, "http://127.0.0.1", 10).unwrap();
        let (access, _, token, _) = sig_parts(auth);
        assert_eq!(access, "ECSKEY");
        assert_eq!(token.as_deref(), Some("ecstoken"));
        let requests = http.requests();
        assert_eq!(requests[0].1, "http://127.0.0.1:9/creds");
        assert!(
            requests[0]
                .2
                .iter()
                .any(|(key, value)| key == "authorization" && value == "ecs-auth-token")
        );
        let again =
            resolve_aws_auth_with(&env, &http, &native(), None, "http://127.0.0.1", 11).unwrap();
        assert!(matches!(again, AwsAuth::SigV4 { .. }));
    }

    #[test]
    fn imds_v2_fetches_token_role_and_credentials() {
        let base = "http://127.0.0.1:10";
        let env = MapEnv::new(&[("AWS_EC2_METADATA_SERVICE_ENDPOINT", base)]);
        let http = ScriptedHttp::new(vec![
            Ok(HttpResponse {
                status: 200,
                body: b"imds-token".to_vec(),
            }),
            Ok(HttpResponse {
                status: 200,
                body: b"hermes-role\n".to_vec(),
            }),
            ok_json(json!({
                "Code": "Success",
                "AccessKeyId": "IMDSKEY",
                "SecretAccessKey": "imdssecret",
                "Token": "imdstoken",
                "Expiration": "2099-01-01T00:00:00Z"
            })),
        ]);
        let auth =
            resolve_aws_auth_with(&env, &http, &native(), None, "http://127.0.0.1", 20).unwrap();
        let (access, _, token, _) = sig_parts(auth);
        assert_eq!(access, "IMDSKEY");
        assert_eq!(token.as_deref(), Some("imdstoken"));
        let requests = http.requests();
        assert_eq!(requests[0].0, "PUT");
        assert_eq!(requests[0].1, format!("{base}/latest/api/token"));
        assert_eq!(
            requests[2].1,
            format!("{base}/latest/meta-data/iam/security-credentials/hermes-role")
        );
        assert!(
            requests[2]
                .2
                .iter()
                .any(|(key, value)| key == "x-aws-ec2-metadata-token" && value == "imds-token")
        );
    }

    #[test]
    fn assume_role_signs_sts_request_and_returns_temporary_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = dir.path().join("credentials");
        std::fs::write(
            &credentials,
            "[base]\naws_access_key_id = BASEKEY\naws_secret_access_key = basesecret\naws_session_token = basetoken\n\n[work]\nrole_arn = arn:aws:iam::123456789012:role/demo\nsource_profile = base\nrole_session_name = hermes-test\n",
        )
        .unwrap();
        let env = MapEnv::new(&[
            ("AWS_PROFILE", "work"),
            ("AWS_ENDPOINT_URL_STS", "http://127.0.0.1:11/sts"),
        ]);
        let native = NativeConfig {
            region: Some("us-east-1".to_owned()),
            credentials: Some(credentials.display().to_string()),
            ..NativeConfig::default()
        };
        let http = ScriptedHttp::new(vec![ok_xml(
            "<AssumeRoleResponse><AssumeRoleResult><Credentials><AccessKeyId>ROLEKEY</AccessKeyId><SecretAccessKey>rolesecret</SecretAccessKey><SessionToken>roletoken</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleResult></AssumeRoleResponse>",
        )]);
        let auth =
            resolve_aws_auth_with(&env, &http, &native, None, "http://127.0.0.1", 30).unwrap();
        let (access, secret, token, _) = sig_parts(auth);
        assert_eq!(access, "ROLEKEY");
        assert_eq!(secret, "rolesecret");
        assert_eq!(token.as_deref(), Some("roletoken"));
        let requests = http.requests();
        assert_eq!(requests[0].1, "http://127.0.0.1:11/sts");
        assert!(
            requests[0]
                .2
                .iter()
                .any(|(key, value)| key == "authorization"
                    && value.starts_with("AWS4-HMAC-SHA256 Credential=BASEKEY/"))
        );
        let body = String::from_utf8(requests[0].3.clone().unwrap()).unwrap();
        assert!(body.contains("Action=AssumeRole"));
        assert!(body.contains("RoleArn=arn%3Aaws%3Aiam%3A%3A123456789012%3Arole%2Fdemo"));
    }

    #[test]
    fn web_identity_profile_and_env_exchange_sts_token_and_cache() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("token");
        std::fs::write(&token_path, "oidc-token-123\n").unwrap();
        let xml = "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult><Credentials><AccessKeyId>WEBKEY</AccessKeyId><SecretAccessKey>websecret</SecretAccessKey><SessionToken>webtoken</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>";
        let http = ScriptedHttp::new(vec![ok_xml(xml), Err("should be cached".to_owned())]);
        let profile_env = MapEnv::new(&[
            (
                "AWS_CONFIG_FILE",
                dir.path().join("config").to_str().unwrap(),
            ),
            (
                "AWS_SHARED_CREDENTIALS_FILE",
                dir.path().join("creds").to_str().unwrap(),
            ),
            ("AWS_ENDPOINT_URL_STS", "http://127.0.0.1:19/sts"),
        ]);
        std::fs::write(
            dir.path().join("config"),
            format!(
                "[work]\nrole_arn = arn:aws:iam::123456789012:role/web\nweb_identity_token_file = {}\nrole_session_name = hermes-web\n",
                token_path.display()
            ),
        )
        .unwrap();
        let native_cfg = NativeConfig {
            profile: Some("work".to_owned()),
            ..native()
        };
        let auth = resolve_aws_auth_with(
            &profile_env,
            &http,
            &native_cfg,
            None,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            1000,
        )
        .unwrap();
        match auth {
            AwsAuth::SigV4 {
                access_key,
                secret_key,
                session_token,
                ..
            } => {
                assert_eq!(access_key, "WEBKEY");
                assert_eq!(secret_key, "websecret");
                assert_eq!(session_token.as_deref(), Some("webtoken"));
            }
            _ => panic!("expected SigV4"),
        }
        let requests = http.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1, "http://127.0.0.1:19/sts");
        let body = String::from_utf8(requests[0].3.clone().unwrap()).unwrap();
        assert!(body.contains("Action=AssumeRoleWithWebIdentity"));
        assert!(body.contains("WebIdentityToken=oidc-token-123"));
        assert!(body.contains("RoleSessionName=hermes-web"));
        // Second call reuses the cached STS credentials without another request.
        let again =
            resolve_named_profile(&profile_env, &http, &native_cfg, "work", 1000, 0).unwrap();
        assert_eq!(again.access_key, "WEBKEY");

        // Environment-driven workload identity works without a shared profile.
        let env_http = ScriptedHttp::new(vec![ok_xml(xml), Err("should be cached".to_owned())]);
        let env = MapEnv::new(&[
            ("AWS_WEB_IDENTITY_TOKEN_FILE", token_path.to_str().unwrap()),
            ("AWS_ROLE_ARN", "arn:aws:iam::123456789012:role/env-web"),
            ("AWS_ROLE_SESSION_NAME", "hermes-env"),
            ("AWS_ENDPOINT_URL_STS", "http://127.0.0.1:20/sts"),
        ]);
        let auth = resolve_aws_auth_with(
            &env,
            &env_http,
            &native(),
            None,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            1000,
        )
        .unwrap();
        assert_eq!(sig_parts(auth).0, "WEBKEY");
        let body = String::from_utf8(env_http.requests()[0].3.clone().unwrap()).unwrap();
        assert!(body.contains("RoleArn=arn%3Aaws%3Aiam%3A%3A123456789012%3Arole%2Fenv-web"));
        assert!(body.contains("RoleSessionName=hermes-env"));
        let again = resolve_aws_auth_with(
            &env,
            &env_http,
            &native(),
            None,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            1000,
        )
        .unwrap();
        assert_eq!(sig_parts(again).0, "WEBKEY");
        assert_eq!(env_http.requests().len(), 1);

        // Missing token file files without echoing token contents.
        let missing = MapEnv::new(&[
            (
                "AWS_WEB_IDENTITY_TOKEN_FILE",
                dir.path().join("missing").to_str().unwrap(),
            ),
            ("AWS_ROLE_ARN", "arn:aws:iam::123456789012:role/env-web"),
        ]);
        let error = resolve_aws_auth_with(
            &missing,
            &ScriptedHttp::new(vec![]),
            &native(),
            None,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            1000,
        )
        .unwrap_err();
        assert!(error.contains("web identity token file"));
    }

    #[test]
    fn sts_profile_region_endpoint_and_legacy_overrides_apply() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("token");
        std::fs::write(&token_path, "oidc-token-override\n").unwrap();
        let xml = "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult><Credentials><AccessKeyId>WEBKEY</AccessKeyId><SecretAccessKey>websecret</SecretAccessKey><SessionToken>webtoken</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>";
        std::fs::write(
            dir.path().join("config"),
            format!(
                "[work]\nrole_arn = arn:aws:iam::123456789012:role/web\nweb_identity_token_file = {}\nsts_region = eu-west-1\nsts_endpoint = http://127.0.0.1:23/sts\n",
                token_path.display()
            ),
        )
        .unwrap();
        let env = MapEnv::new(&[
            (
                "AWS_CONFIG_FILE",
                dir.path().join("config").to_str().unwrap(),
            ),
            (
                "AWS_SHARED_CREDENTIALS_FILE",
                dir.path().join("creds").to_str().unwrap(),
            ),
        ]);
        let http = ScriptedHttp::new(vec![ok_xml(xml)]);
        let native = NativeConfig {
            profile: Some("work".to_owned()),
            ..NativeConfig::default()
        };
        let auth = resolve_aws_auth_with(
            &env,
            &http,
            &native,
            None,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            2000,
        )
        .unwrap();
        assert_eq!(sig_parts(auth).0, "WEBKEY");
        assert_eq!(http.requests()[0].1, "http://127.0.0.1:23/sts");

        // AssumeRole signs with the profile's sts_region and uses its endpoint_url override.
        let credentials = dir.path().join("credentials");
        std::fs::write(
            &credentials,
            "[base]\naws_access_key_id = BASEKEY\naws_secret_access_key = basesecret\n\n[role]\nrole_arn = arn:aws:iam::123456789012:role/demo\nsource_profile = base\nsts_region = ap-southeast-2\nendpoint_url = http://127.0.0.1:24/sts\n",
        )
        .unwrap();
        let env = MapEnv::new(&[
            (
                "AWS_CONFIG_FILE",
                dir.path().join("config").to_str().unwrap(),
            ),
            ("AWS_SHARED_CREDENTIALS_FILE", credentials.to_str().unwrap()),
            ("AWS_PROFILE", "role"),
        ]);
        let http = ScriptedHttp::new(vec![ok_xml(
            "<AssumeRoleResponse><AssumeRoleResult><Credentials><AccessKeyId>ROLEKEY</AccessKeyId><SecretAccessKey>rolesecret</SecretAccessKey><SessionToken>roletoken</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleResult></AssumeRoleResponse>",
        )]);
        let auth = resolve_aws_auth_with(
            &env,
            &http,
            &NativeConfig::default(),
            None,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            2001,
        )
        .unwrap();
        assert_eq!(sig_parts(auth).0, "ROLEKEY");
        let request = &http.requests()[0];
        assert_eq!(request.1, "http://127.0.0.1:24/sts");
        assert!(request.2.iter().any(|(key, value)| key == "authorization"
            && value.contains("/ap-southeast-2/sts/aws4_request")));

        // Legacy regional endpoints resolve to the global STS endpoint unless overridden.
        let section = BTreeMap::from([("sts_regional_endpoints".to_owned(), "legacy".to_owned())]);
        let global = sts_config(
            &MapEnv::new(&[("AWS_STS_REGION", "us-west-2")]),
            &NativeConfig::default(),
            Some(&section),
        );
        assert_eq!(global.endpoint, "https://sts.amazonaws.com");
        assert_eq!(global.region, "us-west-2");
        let regional = sts_config(
            &MapEnv::new(&[("AWS_STS_REGION", "us-west-2")]),
            &NativeConfig::default(),
            None,
        );
        assert_eq!(regional.endpoint, "https://sts.us-west-2.amazonaws.com");
    }

    #[test]
    fn sso_cache_profile_exchanges_cached_token_and_chains_role() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let credentials = dir.path().join("credentials");
        let cache = dir.path().join("sso-cache");
        std::fs::create_dir_all(&cache).unwrap();
        let expires = "2099-01-01T00:00:00Z";
        std::fs::write(
            cache.join("token.json"),
            json!({
                "startUrl": "https://example.awsapps.com/start",
                "accessToken": "sso-cache-token-secret",
                "region": "eu-west-1",
                "expiresAt": expires
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            &config,
            "[sso-session hermes]\nsso_start_url = https://example.awsapps.com/start\nsso_region = eu-west-1\nsso_registration_scopes = sso:account:access\n\n[base]\nsso_session = hermes\nsso_account_id = 123456789012\nsso_role_name = Admin\nregion = eu-west-1\n\n[work]\nrole_arn = arn:aws:iam::999999999999:role/cross\nsource_profile = base\nrole_session_name = hermes-sso\n",
        )
        .unwrap();
        std::fs::write(&credentials, "").unwrap();
        let env = MapEnv::new(&[
            ("AWS_PROFILE", "work"),
            ("AWS_CONFIG_FILE", config.to_str().unwrap()),
            ("AWS_SHARED_CREDENTIALS_FILE", credentials.to_str().unwrap()),
            ("AWS_SSO_CACHE_DIR", cache.to_str().unwrap()),
            ("AWS_ENDPOINT_URL_SSO", "http://127.0.0.1:25/sso"),
            ("AWS_ENDPOINT_URL_STS", "http://127.0.0.1:26/sts"),
        ]);
        let http = ScriptedHttp::new(vec![
            ok_json(json!({
                "roleCredentials": {
                    "accessKeyId": "SSOKEY",
                    "secretAccessKey": "ssosecret",
                    "sessionToken": "ssotoken",
                    "expiration": 4102444800000_i64
                }
            })),
            ok_xml(
                "<AssumeRoleResponse><AssumeRoleResult><Credentials><AccessKeyId>CROSSKEY</AccessKeyId><SecretAccessKey>crosssecret</SecretAccessKey><SessionToken>crosstoken</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleResult></AssumeRoleResponse>",
            ),
        ]);
        let native = NativeConfig {
            profile: Some("work".to_owned()),
            region: Some("eu-west-1".to_owned()),
            ..NativeConfig::default()
        };
        let auth =
            resolve_aws_auth_with(&env, &http, &native, None, "http://127.0.0.1", 3000).unwrap();
        let (access, secret, token, _) = sig_parts(auth);
        assert_eq!(access, "CROSSKEY");
        assert_eq!(secret, "crosssecret");
        assert_eq!(token.as_deref(), Some("crosstoken"));
        let requests = http.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0, "GET");
        assert_eq!(
            requests[0].1,
            "http://127.0.0.1:25/sso/federation/credentials?account_id=123456789012&role_name=Admin"
        );
        assert!(requests[0].2.iter().any(
            |(key, value)| key == "x-amz-sso_bearer_token" && value == "sso-cache-token-secret"
        ));
        assert_eq!(requests[1].1, "http://127.0.0.1:26/sts");
        assert!(
            requests[1]
                .2
                .iter()
                .any(|(key, value)| key == "authorization"
                    && value.starts_with("AWS4-HMAC-SHA256 Credential=SSOKEY/"))
        );
        // A second resolve reuses the cached SSO role credentials without another HTTP call.
        let again =
            resolve_aws_auth_with(&env, &http, &native, None, "http://127.0.0.1", 3001).unwrap();
        assert_eq!(sig_parts(again).0, "CROSSKEY");
        assert_eq!(http.requests().len(), 2);

        // An expired cached token fails closed without echoing the token value.
        std::fs::write(
            cache.join("token.json"),
            json!({
                "startUrl": "https://example.awsapps.com/start",
                "accessToken": "expired-sso-secret-token",
                "region": "eu-west-1",
                "expiresAt": "1970-01-01T00:00:01Z"
            })
            .to_string(),
        )
        .unwrap();
        let legacy_env = MapEnv::new(&[
            ("AWS_PROFILE", "base"),
            ("AWS_CONFIG_FILE", config.to_str().unwrap()),
            ("AWS_SHARED_CREDENTIALS_FILE", credentials.to_str().unwrap()),
            ("AWS_SSO_CACHE_DIR", cache.to_str().unwrap()),
            ("AWS_ENDPOINT_URL_SSO", "http://127.0.0.1:25/sso"),
        ]);
        let error = resolve_aws_auth_with(
            &legacy_env,
            &ScriptedHttp::new(vec![]),
            &NativeConfig {
                profile: Some("base".to_owned()),
                ..NativeConfig::default()
            },
            None,
            "http://127.0.0.1",
            3002,
        )
        .unwrap_err();
        assert!(error.contains("expired"), "{error}");
        assert!(!error.contains("expired-sso-secret-token"), "{error}");
    }

    #[test]
    fn expired_and_failed_credential_sources_redact_secrets() {
        let env = MapEnv::new(&[(
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            "http://127.0.0.1:12/creds",
        )]);
        let http = ScriptedHttp::new(vec![ok_json(json!({
            "AccessKeyId": "OLDKEY",
            "SecretAccessKey": "oldsecret",
            "Token": "oldtoken",
            "Expiration": "1970-01-01T00:00:01Z"
        }))]);
        let error = resolve_aws_auth_with(&env, &http, &native(), None, "http://127.0.0.1", 40)
            .unwrap_err();
        assert!(error.contains("expired"));
        assert!(!error.contains("oldsecret"));
        assert!(!error.contains("oldtoken"));

        let env = MapEnv::new(&[(
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            "http://127.0.0.1:13/creds",
        )]);
        let http = ScriptedHttp::new(vec![status(500)]);
        let error = resolve_aws_auth_with(&env, &http, &native(), None, "http://127.0.0.1", 41)
            .unwrap_err();
        assert!(!error.contains("super-secret-should-not-leak"));
        assert!(error.contains("500") || error.contains("No AWS credentials"));
    }
    #[test]
    fn web_identity_custom_duration_is_validated_and_sent_to_sts() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("token");
        std::fs::write(&token_path, "duration-oidc-token\n").unwrap();
        let xml = "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult><Credentials><AccessKeyId>DURKEY</AccessKeyId><SecretAccessKey>dursecret</SecretAccessKey><SessionToken>durtoken</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>";
        std::fs::write(
            dir.path().join("config"),
            format!(
                "[work]\nrole_arn = arn:aws:iam::123456789012:role/duration\nweb_identity_token_file = {}\nrole_session_name = hermes-duration\nduration_seconds = 7200\n",
                token_path.display()
            ),
        )
        .unwrap();
        let profile_env = MapEnv::new(&[
            (
                "AWS_CONFIG_FILE",
                dir.path().join("config").to_str().unwrap(),
            ),
            (
                "AWS_SHARED_CREDENTIALS_FILE",
                dir.path().join("creds").to_str().unwrap(),
            ),
            ("AWS_ENDPOINT_URL_STS", "http://127.0.0.1:33/sts"),
        ]);
        let http = ScriptedHttp::new(vec![ok_xml(xml)]);
        let native_cfg = NativeConfig {
            profile: Some("work".to_owned()),
            ..native()
        };
        let auth = resolve_aws_auth_with(
            &profile_env,
            &http,
            &native_cfg,
            None,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            4000,
        )
        .unwrap();
        assert_eq!(sig_parts(auth).0, "DURKEY");
        let body = String::from_utf8(http.requests()[0].3.clone().unwrap()).unwrap();
        assert!(body.contains("DurationSeconds=7200"), "{body}");
        assert!(body.contains("RoleSessionName=hermes-duration"), "{body}");

        // Environment override wins when no profile section sets a duration.
        let env_http = ScriptedHttp::new(vec![ok_xml(xml)]);
        let env = MapEnv::new(&[
            ("AWS_WEB_IDENTITY_TOKEN_FILE", token_path.to_str().unwrap()),
            (
                "AWS_ROLE_ARN",
                "arn:aws:iam::123456789012:role/duration-env",
            ),
            ("AWS_ENDPOINT_URL_STS", "http://127.0.0.1:34/sts"),
            ("AWS_ROLE_DURATION_SECONDS", "900"),
        ]);
        let auth = resolve_aws_auth_with(
            &env,
            &env_http,
            &native(),
            None,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            4001,
        )
        .unwrap();
        assert_eq!(sig_parts(auth).0, "DURKEY");
        let body = String::from_utf8(env_http.requests()[0].3.clone().unwrap()).unwrap();
        assert!(body.contains("DurationSeconds=900"), "{body}");

        // Out-of-range / non-numeric durations fail closed before calling STS.
        for bad in ["60", "99999", "nope"] {
            let invalid_http = ScriptedHttp::new(vec![]);
            let invalid = MapEnv::new(&[
                ("AWS_WEB_IDENTITY_TOKEN_FILE", token_path.to_str().unwrap()),
                (
                    "AWS_ROLE_ARN",
                    "arn:aws:iam::123456789012:role/duration-bad",
                ),
                ("AWS_ROLE_DURATION_SECONDS", bad),
            ]);
            let error = resolve_aws_auth_with(
                &invalid,
                &invalid_http,
                &native(),
                None,
                "https://bedrock-runtime.us-east-1.amazonaws.com",
                4002,
            )
            .unwrap_err();
            assert!(error.contains("DurationSeconds"), "{bad}: {error}");
            assert!(invalid_http.requests().is_empty());
        }
    }
}

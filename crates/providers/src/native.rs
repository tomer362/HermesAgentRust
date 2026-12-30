//! Shared credential and endpoint resolution for the native cloud adapters.
//!
//! * AWS Bedrock: Bedrock API-key bearer, environment keys, shared config/credentials profiles
//!   (`credential_process`, `role_arn`/`source_profile` assume-role), ECS task-role endpoint, and
//!   EC2 IMDSv2. Helper HTTP calls are bounded, loopback-injectable through the standard AWS
//!   endpoint override variables, and errors never include credential material.
//! * Google Gemini/Vertex: API key or bearer token, `VERTEX_CREDENTIALS_PATH` /
//!   `GOOGLE_APPLICATION_CREDENTIALS` / well-known ADC files (service-account RS256 JWT exchange,
//!   authorized-user refresh, or a static `access_token`), and the GCE metadata token endpoint.
//! * Microsoft Azure Foundry: explicit bearer/API key, then an injectable Entra chain
//!   (client-secret service principal, workload identity, App Service/legacy/IMDS managed
//!   identity, Azure CLI) with scoped token caching.
//!
//! Nothing in this module logs credentials or writes them to disk. Resolution is synchronous
//! because it runs while building provider requests; HTTP calls run on a short-lived helper
//! thread with an explicit timeout so they are safe from inside a Tokio runtime.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_config::credentials;

mod aws;
mod azure;
mod google;

pub use aws::{
    AwsAuth, bedrock_region_from_url, resolve_aws_auth, resolve_aws_region,
    resolve_bedrock_base_url,
};
pub use azure::{SCOPE_AI_AZURE_DEFAULT, azure_uses_bearer_auth, resolve_azure_bearer_token};
pub use google::{
    GOOGLE_ADC_KEY, GeminiAuth, bare_gemini_model_id, gemini_route_key, normalize_gemini_base_url,
    resolve_gemini_auth, resolve_gemini_project_id, resolve_gemini_route_base_url,
};

const MAX_CREDENTIAL_BODY: usize = 1024 * 1024;

/// Process/profile credential environment. Tests inject a map-backed implementation instead of
/// mutating the process environment.
pub(crate) trait EnvSource: Sync {
    fn get(&self, name: &str) -> Option<String>;
    fn home(&self) -> Option<PathBuf>;
}

pub(crate) struct ProcessEnv;

impl EnvSource for ProcessEnv {
    fn get(&self, name: &str) -> Option<String> {
        credentials::secret(name)
    }

    fn home(&self) -> Option<PathBuf> {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
    }
}

pub(crate) struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Injectable HTTP transport for credential exchanges. `RealHttp` makes a bounded blocking
/// request on a helper thread; tests can provide a scripted implementation.
pub(crate) trait CredentialHttp: Sync {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<HttpResponse, String>;
}

pub(crate) struct RealHttp;

impl CredentialHttp for RealHttp {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<HttpResponse, String> {
        let method = method.to_owned();
        let url = url.to_owned();
        let headers = headers.to_vec();
        let body = body.map(<[u8]>::to_vec);
        std::thread::spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(timeout)
                .build()
                .map_err(|_| "credential request client could not be created".to_owned())?;
            let parsed = reqwest::Method::from_bytes(method.as_bytes())
                .map_err(|_| "invalid credential request method".to_owned())?;
            let mut request = client.request(parsed, &url);
            for (name, value) in &headers {
                request = request.header(name.as_str(), value.as_str());
            }
            if let Some(body) = body {
                request = request.body(body);
            }
            let response = request.send().map_err(|error| {
                if error.is_timeout() {
                    "credential request timed out".to_owned()
                } else if error.is_connect() {
                    "credential endpoint could not be reached".to_owned()
                } else {
                    "credential request failed".to_owned()
                }
            })?;
            let status = response.status().as_u16();
            let mut reader = response.take((MAX_CREDENTIAL_BODY + 1) as u64);
            let mut bytes = Vec::new();
            reader
                .read_to_end(&mut bytes)
                .map_err(|_| "credential response could not be read".to_owned())?;
            if bytes.len() > MAX_CREDENTIAL_BODY {
                return Err("credential response exceeded the size limit".to_owned());
            }
            Ok(HttpResponse {
                status,
                body: bytes,
            })
        })
        .join()
        .map_err(|_| "credential request thread failed".to_owned())?
    }
}

pub(crate) fn clean(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub(crate) fn expand_home_with(env: &dyn EnvSource, path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = env.home()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

pub(crate) fn parse_ini(text: &str) -> BTreeMap<String, BTreeMap<String, String>> {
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
        let value = value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            &value[1..value.len() - 1]
        } else {
            value
        }
        .to_owned();
        sections
            .entry(section.clone())
            .or_default()
            .insert(key, value);
    }
    sections
}

pub(crate) fn read_ini(path: &Path) -> BTreeMap<String, BTreeMap<String, String>> {
    std::fs::read_to_string(path)
        .map(|text| parse_ini(&text))
        .unwrap_or_default()
}

pub(crate) fn read_bounded_file(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_CREDENTIAL_BODY as u64 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

pub(crate) fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

pub(crate) fn parse_rfc3339(value: &str) -> Option<i64> {
    let text = value.trim();
    if text.is_empty() {
        return None;
    }
    let normalized = if text.ends_with('Z') {
        format!("{}+00:00", text.trim_end_matches('Z'))
    } else {
        text.to_owned()
    };
    chrono::DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|value| value.timestamp())
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    let digest = <sha2::Sha256 as sha2::Digest>::digest(data);
    hex_bytes(&digest)
}

/// Drop cached cloud credentials (tests, profile switches).
#[doc(hidden)]
pub fn reset_native_credential_cache() {
    aws::clear_cache();
    google::clear_cache();
    azure::clear_cache();
}

/// Drop cached AWS credentials (used by reactive auth refresh on a 401).
pub(crate) fn clear_aws_cache() {
    aws::clear_cache();
}

// ── AWS SigV4 helpers (shared with the Bedrock adapter and STS calls) ────────

pub(crate) fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn uri_encode(value: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved || (!encode_slash && byte == b'/') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn canonical_uri(url: &reqwest::Url) -> String {
    let path = url.path();
    let path = if path.is_empty() { "/" } else { path };
    uri_encode(path, false)
}

pub(crate) fn canonical_query(url: &reqwest::Url) -> String {
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| (uri_encode(&key, true), uri_encode(&value, true)))
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

pub(crate) fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub(crate) fn hex_sha256(data: &[u8]) -> String {
    let digest = <sha2::Sha256 as sha2::Digest>::digest(data);
    hex_bytes(&digest)
}

pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 64;
    let mut key_block = [0_u8; BLOCK];
    if key.len() > BLOCK {
        let digest = <sha2::Sha256 as sha2::Digest>::digest(key);
        key_block[..digest.len()].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = Vec::with_capacity(BLOCK + data.len());
    let mut outer_pad = Vec::with_capacity(BLOCK + 32);
    for byte in key_block {
        inner_pad.push(byte ^ 0x36);
        outer_pad.push(byte ^ 0x5c);
    }
    inner_pad.extend_from_slice(data);
    let inner = <sha2::Sha256 as sha2::Digest>::digest(&inner_pad);
    outer_pad.extend_from_slice(&inner);
    <sha2::Sha256 as sha2::Digest>::digest(&outer_pad).to_vec()
}

pub(crate) fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> Vec<u8> {
    let k_date = hmac_sha256(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

/// Test support: map-backed environment and scripted HTTP responses. Kept in the crate so
/// native credential tests exercise the same resolution code as production.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    pub struct MapEnv {
        values: BTreeMap<String, String>,
        home: Option<PathBuf>,
    }

    impl MapEnv {
        pub fn new(values: &[(&str, &str)]) -> Self {
            Self {
                values: values
                    .iter()
                    .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                    .collect(),
                home: None,
            }
        }
    }

    impl EnvSource for MapEnv {
        fn get(&self, name: &str) -> Option<String> {
            self.values
                .get(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        }

        fn home(&self) -> Option<PathBuf> {
            self.home.clone()
        }
    }

    pub type RequestRecord = (String, String, Vec<(String, String)>, Option<Vec<u8>>);

    pub struct ScriptedHttp {
        replies: Mutex<VecDeque<Result<HttpResponse, String>>>,
        requests: Mutex<Vec<RequestRecord>>,
    }

    impl ScriptedHttp {
        pub fn new(replies: Vec<Result<HttpResponse, String>>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                requests: Mutex::new(Vec::new()),
            }
        }

        pub fn requests(&self) -> Vec<RequestRecord> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl CredentialHttp for ScriptedHttp {
        fn request(
            &self,
            method: &str,
            url: &str,
            headers: &[(String, String)],
            body: Option<&[u8]>,
            _timeout: Duration,
        ) -> Result<HttpResponse, String> {
            self.requests.lock().unwrap().push((
                method.to_owned(),
                url.to_owned(),
                headers.to_vec(),
                body.map(<[u8]>::to_vec),
            ));
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("no scripted credential response".to_owned()))
        }
    }

    pub fn ok_json(body: serde_json::Value) -> Result<HttpResponse, String> {
        Ok(HttpResponse {
            status: 200,
            body: body.to_string().into_bytes(),
        })
    }

    pub fn ok_xml(body: &str) -> Result<HttpResponse, String> {
        Ok(HttpResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
        })
    }

    pub fn status(code: u16) -> Result<HttpResponse, String> {
        Ok(HttpResponse {
            status: code,
            body: b"{\"secret\":\"super-secret-should-not-leak\"}".to_vec(),
        })
    }
}

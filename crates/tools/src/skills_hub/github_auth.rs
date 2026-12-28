//! GitHub API credential chain (`tools/skills_hub_github.py::GitHubAuth`).
//!
//! Priority: `GITHUB_TOKEN` / `GH_TOKEN` (profile-scoped secret lookup), `gh auth token` (with
//! token env vars stripped so a stale `.env` token cannot mask the CLI login), GitHub App JWT +
//! installation access token, then anonymous. A token GitHub answers with 401 is rejected and the
//! next method is tried, so a revoked `.env` token no longer shadows a working `gh` login or
//! public anonymous access.

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hermes_config::credentials;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde_json::{Value, json};

use super::http::{HubClient, auth_headers};

const APP_TOKEN_LIFETIME_SECS: u64 = 3500;

#[derive(Clone, Debug)]
struct AppCredentials {
    app_id: String,
    key_path: PathBuf,
    installation_id: String,
}

#[derive(Default)]
struct AuthState {
    cached_token: Option<String>,
    cached_method: Option<String>,
    app_expiry: Option<SystemTime>,
    rejected_tokens: BTreeSet<String>,
    rejected_methods: BTreeSet<String>,
    anonymous: bool,
}

struct Inner {
    pat: Option<String>,
    gh_cli: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    app: Option<AppCredentials>,
    http: HubClient,
    api_base: String,
    state: Mutex<AuthState>,
}

/// Shared GitHub credential resolver. Clones share cached/rejected token state.
#[derive(Clone)]
pub struct GitHubAuth {
    inner: Arc<Inner>,
}

impl GitHubAuth {
    /// Production resolver: profile/env PAT, `gh auth token`, GitHub App, anonymous.
    pub fn new(http: HubClient) -> Self {
        let pat = credentials::get("GITHUB_TOKEN")
            .or_else(|| credentials::get("GH_TOKEN"))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let app_id = secret("GITHUB_APP_ID");
        let key_path = secret("GITHUB_APP_PRIVATE_KEY_PATH");
        let installation_id = secret("GITHUB_APP_INSTALLATION_ID");
        let app = match (app_id, key_path, installation_id) {
            (Some(app_id), Some(key_path), Some(installation_id)) => Some(AppCredentials {
                app_id,
                key_path: PathBuf::from(key_path),
                installation_id,
            }),
            _ => None,
        };
        Self {
            inner: Arc::new(Inner {
                pat,
                gh_cli: Arc::new(default_gh_cli_token),
                app,
                http,
                api_base: "https://api.github.com".to_owned(),
                state: Mutex::new(AuthState::default()),
            }),
        }
    }

    /// Disable every ambient credential source (useful for anonymous-only callers/tests).
    pub fn anonymous(http: HubClient) -> Self {
        Self {
            inner: Arc::new(Inner {
                pat: None,
                gh_cli: Arc::new(|| None),
                app: None,
                http,
                api_base: "https://api.github.com".to_owned(),
                state: Mutex::new(AuthState::default()),
            }),
        }
    }

    #[must_use]
    pub fn with_pat_token(self, pat: Option<String>) -> Self {
        let pat = pat
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty());
        if pat.is_none() {
            return self;
        }
        self.with_inner_pat(pat)
    }

    fn with_inner_pat(&self, pat: Option<String>) -> Self {
        Self {
            inner: Arc::new(Inner {
                pat,
                gh_cli: Arc::clone(&self.inner.gh_cli),
                app: self.inner.app.clone(),
                http: self.inner.http.clone(),
                api_base: self.inner.api_base.clone(),
                state: Mutex::new(AuthState::default()),
            }),
        }
    }

    #[must_use]
    pub fn with_gh_cli(
        mut self,
        resolver: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        let inner = Self::clone_inner_without_state(&self);
        let mut inner = inner;
        inner.gh_cli = Arc::new(resolver);
        self.inner = Arc::new(inner);
        self
    }

    #[must_use]
    pub fn with_app_credentials(
        mut self,
        app_id: Option<String>,
        key_path: Option<PathBuf>,
        installation_id: Option<String>,
    ) -> Self {
        let app = match (app_id, key_path, installation_id) {
            (Some(app_id), Some(key_path), Some(installation_id))
                if !app_id.trim().is_empty()
                    && !installation_id.trim().is_empty()
                    && !key_path.as_os_str().is_empty() =>
            {
                Some(AppCredentials {
                    app_id: app_id.trim().to_owned(),
                    key_path,
                    installation_id: installation_id.trim().to_owned(),
                })
            }
            _ => None,
        };
        let mut inner = Self::clone_inner_without_state(&self);
        inner.app = app;
        self.inner = Arc::new(inner);
        self
    }

    #[must_use]
    pub fn with_app_api_base(mut self, api_base: &str) -> Self {
        let mut inner = Self::clone_inner_without_state(&self);
        inner.api_base = api_base.trim_end_matches('/').to_owned();
        self.inner = Arc::new(inner);
        self
    }

    fn clone_inner_without_state(&self) -> Inner {
        Inner {
            pat: self.inner.pat.clone(),
            gh_cli: Arc::clone(&self.inner.gh_cli),
            app: self.inner.app.clone(),
            http: self.inner.http.clone(),
            api_base: self.inner.api_base.clone(),
            state: Mutex::new(AuthState::default()),
        }
    }

    /// Headers for one GitHub request (`Accept` plus `Authorization` when authenticated).
    pub fn headers(&self, accept: &str) -> std::collections::BTreeMap<String, String> {
        let token = self.resolve_token();
        auth_headers(token.as_deref(), accept)
    }

    pub fn auth_method(&self) -> String {
        let _ = self.resolve_token();
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state
            .cached_method
            .clone()
            .unwrap_or_else(|| "anonymous".to_owned())
    }

    /// Human labels for credentials GitHub rejected with 401 during this process.
    pub fn rejected(&self) -> Vec<String> {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut labels = Vec::new();
        for method in &state.rejected_methods {
            labels.push(match method.as_str() {
                "pat" => "GITHUB_TOKEN/GH_TOKEN".to_owned(),
                "gh-cli" => "`gh auth token`".to_owned(),
                "github-app" => "the GitHub App token".to_owned(),
                other => other.to_owned(),
            });
        }
        labels
    }

    /// GitHub answered 401 to `token`: stop sending it and fall through to the next credential
    /// (and finally anonymous).
    pub fn reject(&self, token: &str) {
        let token = token.trim();
        if token.is_empty() {
            return;
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !state.rejected_tokens.insert(token.to_owned()) {
            return;
        }
        if state.cached_token.as_deref() == Some(token) {
            if let Some(method) = state.cached_method.take() {
                state.rejected_methods.insert(method);
            }
            state.cached_token = None;
            state.app_expiry = None;
        }
    }

    fn resolve_token(&self) -> Option<String> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(token) = state.cached_token.clone() {
            let expired = state.cached_method.as_deref() == Some("github-app")
                && state
                    .app_expiry
                    .is_some_and(|expiry| SystemTime::now() >= expiry);
            if !expired {
                return Some(token);
            }
            state.cached_token = None;
            state.cached_method = None;
            state.app_expiry = None;
        }
        if state.anonymous {
            return None;
        }
        for method in ["pat", "gh-cli", "github-app"] {
            if state.rejected_methods.contains(method) {
                continue;
            }
            let token = match method {
                "pat" => self.inner.pat.clone(),
                "gh-cli" => (self.inner.gh_cli)(),
                "github-app" => self.github_app_token(),
                _ => None,
            }
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty());
            let Some(token) = token else {
                continue;
            };
            if state.rejected_tokens.contains(&token) {
                continue;
            }
            state.cached_token = Some(token.clone());
            state.cached_method = Some(method.to_owned());
            if method == "github-app" {
                state.app_expiry =
                    Some(SystemTime::now() + Duration::from_secs(APP_TOKEN_LIFETIME_SECS));
            }
            return Some(token);
        }
        state.anonymous = true;
        None
    }

    fn github_app_token(&self) -> Option<String> {
        let app = self.inner.app.as_ref()?;
        let key_text = fs::read_to_string(&app.key_path).ok()?;
        let jwt = app_jwt(&app.app_id, &key_text, unix_now())?;
        let url = format!(
            "{}/app/installations/{}/access_tokens",
            self.inner.api_base, app.installation_id
        );
        let mut headers = std::collections::BTreeMap::new();
        headers.insert(
            "Accept".to_owned(),
            "application/vnd.github.v3+json".to_owned(),
        );
        headers.insert("Authorization".to_owned(), format!("Bearer {jwt}"));
        headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        let response = self.inner.http.post(&url, &headers, b"{}")?;
        if response.status != 201 {
            return None;
        }
        response
            .json()?
            .get("token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
    }
}

fn secret(name: &str) -> Option<String> {
    credentials::get(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn app_jwt(app_id: &str, key_text: &str, now: u64) -> Option<String> {
    let (pem, pkcs1) = parse_pem(key_text)?;
    let pkcs8 = if pkcs1 { pkcs1_to_pkcs8(&pem)? } else { pem };
    let key_pair = RsaKeyPair::from_pkcs8(&pkcs8).ok()?;
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = serde_json::to_vec(&json!({
        "iat": now.saturating_sub(60),
        "exp": now.saturating_add(600),
        "iss": app_id,
    }))
    .ok()?;
    let payload = URL_SAFE_NO_PAD.encode(claims);
    let signing_input = format!("{header}.{payload}");
    let rng = SystemRandom::new();
    let mut signature = vec![0u8; key_pair.public().modulus_len()];
    key_pair
        .sign(
            &RSA_PKCS1_SHA256,
            &rng,
            signing_input.as_bytes(),
            &mut signature,
        )
        .ok()?;
    Some(format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(signature)
    ))
}

/// `(der, is_pkcs1)` from a PEM private key file.
fn parse_pem(text: &str) -> Option<(Vec<u8>, bool)> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let (start_marker, end_marker, pkcs1) =
        if normalized.contains("-----BEGIN RSA PRIVATE KEY-----") {
            (
                "-----BEGIN RSA PRIVATE KEY-----",
                "-----END RSA PRIVATE KEY-----",
                true,
            )
        } else if normalized.contains("-----BEGIN PRIVATE KEY-----") {
            (
                "-----BEGIN PRIVATE KEY-----",
                "-----END PRIVATE KEY-----",
                false,
            )
        } else {
            return None;
        };
    let start = normalized.find(start_marker)? + start_marker.len();
    let end = normalized[start..].find(end_marker)? + start;
    let body: String = normalized[start..end]
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .ok()?;
    Some((der, pkcs1))
}

fn der_length(length: usize) -> Vec<u8> {
    if length < 0x80 {
        return vec![length as u8];
    }
    let mut bytes = Vec::new();
    let mut value = length;
    while value > 0 {
        bytes.push((value & 0xff) as u8);
        value >>= 8;
    }
    bytes.reverse();
    let mut out = vec![0x80 | bytes.len() as u8];
    out.extend(bytes);
    out
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend(der_length(content.len()));
    out.extend_from_slice(content);
    out
}

/// Wrap a PKCS#1 RSAPrivateKey DER in a PKCS#8 PrivateKeyInfo envelope (ring only accepts PKCS#8).
fn pkcs1_to_pkcs8(pkcs1: &[u8]) -> Option<Vec<u8>> {
    if pkcs1.first() != Some(&0x30) {
        return None;
    }
    let version = [0x02, 0x01, 0x00];
    let mut algorithm = vec![
        0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01,
    ];
    algorithm.extend([0x05, 0x00]);
    let algorithm = der_tlv(0x30, &algorithm);
    let private_key = der_tlv(0x04, pkcs1);
    let mut content = Vec::new();
    content.extend(version);
    content.extend(algorithm);
    content.extend(private_key);
    Some(der_tlv(0x30, &content))
}

/// `_gh_cli_token`: call the GitHub CLI with token env vars stripped and prompting disabled,
/// bounded to 10 seconds; returns `None` when `gh` is absent, logged out or slow.
pub fn default_gh_cli_token() -> Option<String> {
    let mut command = Command::new("gh");
    command
        .args(["auth", "token"])
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    let mut bytes = Vec::new();
                    let _ = pipe.read_to_end(&mut bytes);
                    stdout = String::from_utf8_lossy(&bytes).into_owned();
                }
                let _ = child.wait();
                if !status.success() {
                    return None;
                }
                let token = stdout.trim().to_owned();
                return (!token.is_empty()).then_some(token);
            }
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jwt_signing_and_pkcs1_conversion_accept_a_fixture_key() {
        // Throwaway 2048-bit RSA key generated for this test only.
        let key = include_str!("../../tests/fixtures/github_app_test_key.pem");
        let jwt = app_jwt("42", key, 1_700_000_000).expect("jwt");
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header = URL_SAFE_NO_PAD.decode(parts[0]).unwrap();
        assert!(String::from_utf8_lossy(&header).contains("RS256"));
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["iss"], "42");
        assert_eq!(claims["iat"], 1_699_999_940);
        assert_eq!(claims["exp"], 1_700_000_600);
        let (der, pkcs1) = parse_pem(key).unwrap();
        assert!(pkcs1);
        let wrapped = pkcs1_to_pkcs8(&der).unwrap();
        assert!(RsaKeyPair::from_pkcs8(&wrapped).is_ok());
    }
}

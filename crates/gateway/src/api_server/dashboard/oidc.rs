//! Self-hosted OpenID Connect authorization-code + PKCE login for the dashboard.
//!
//! Bounded port of upstream `plugins/dashboard_auth/self_hosted/` plus the OAuth
//! round-trip routes in `hermes_cli/dashboard_auth/routes.py` and cookie helpers in
//! `hermes_cli/dashboard_auth/cookies.py`: discovery, S256 PKCE + state + nonce cookie,
//! callback validation, token exchange, ID-token claim checks (RS256/384/512 via JWKS
//! when advertised), optional userinfo mapping, and issuance of the same opaque dashboard
//! session cookie used by token login. Logout revokes a refresh token best-effort.

use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use ring::signature::{
    RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_2048_8192_SHA384, RSA_PKCS1_2048_8192_SHA512,
    RsaPublicKeyComponents,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use super::super::GatewayState;
use super::{
    ClientAddr, Identity, attach_cookie, audit, json_error, percent_encode, query_value,
    read_cookie_values, safe_next_target, scheme_is_https,
};
use axum::extract::Extension;

pub(super) const OIDC_PROVIDER: &str = "self-hosted";
const OIDC_COOKIE: &str = "hermes_session_pkce";
const PKCE_TTL_SECONDS: i64 = 10 * 60;
const DISCOVERY_TTL: Duration = Duration::from_secs(3600);
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const JWT_LEEWAY_SECONDS: i64 = 60;
const DEFAULT_SCOPES: &str = "openid profile email";

#[derive(Clone, Debug)]
pub(crate) struct OidcConfig {
    pub(super) issuer: String,
    pub(super) client_id: String,
    pub(super) client_secret: String,
    pub(super) scopes: String,
}

impl OidcConfig {
    pub(super) fn from_environment() -> anyhow::Result<Option<Self>> {
        let issuer = std::env::var("HERMES_DASHBOARD_OIDC_ISSUER")
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let client_id = std::env::var("HERMES_DASHBOARD_OIDC_CLIENT_ID")
            .unwrap_or_default()
            .trim()
            .to_owned();
        if issuer.is_empty() && client_id.is_empty() {
            return Ok(None);
        }
        anyhow::ensure!(
            !issuer.is_empty(),
            "HERMES_DASHBOARD_OIDC_ISSUER is required when OIDC login is configured"
        );
        anyhow::ensure!(
            !client_id.is_empty(),
            "HERMES_DASHBOARD_OIDC_CLIENT_ID is required when OIDC login is configured"
        );
        validate_endpoint(&issuer, "issuer").map_err(anyhow::Error::msg)?;
        let scopes = std::env::var("HERMES_DASHBOARD_OIDC_SCOPES")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_SCOPES.to_owned());
        let client_secret = std::env::var("HERMES_DASHBOARD_OIDC_CLIENT_SECRET")
            .unwrap_or_default()
            .trim()
            .to_owned();
        Ok(Some(Self {
            issuer,
            client_id,
            client_secret,
            scopes,
        }))
    }
}

#[derive(Clone, Debug)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    userinfo_endpoint: Option<String>,
    jwks_uri: Option<String>,
    revocation_endpoint: Option<String>,
    token_auth_methods: Vec<String>,
}

pub(crate) struct OidcClient {
    config: OidcConfig,
    discovery: Mutex<Option<(Instant, Discovery)>>,
    http: reqwest::Client,
}

#[derive(Debug)]
pub(super) enum OidcError {
    Invalid(String),
    Unreachable(String),
}

impl OidcError {
    fn message(&self) -> &str {
        match self {
            Self::Invalid(message) | Self::Unreachable(message) => message,
        }
    }
}

#[derive(Clone, Debug)]
struct LoginStart {
    redirect_url: String,
    state: String,
    nonce: String,
    verifier: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct PkcePayload {
    pub(super) provider: String,
    pub(super) state: String,
    pub(super) nonce: String,
    pub(super) verifier: String,
    #[serde(default)]
    pub(super) next: String,
    pub(super) exp: i64,
}

pub(super) struct OidcSession {
    pub(super) identity: Identity,
    pub(super) refresh_token: Option<String>,
    pub(super) expires_in: u64,
    pub(super) access_token: String,
}

impl OidcClient {
    pub(super) fn new(config: OidcConfig) -> Self {
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            discovery: Mutex::default(),
            http,
        }
    }

    fn cached_discovery(&self) -> Option<Discovery> {
        let cached = self
            .discovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cached
            .as_ref()
            .filter(|(at, _)| at.elapsed() < DISCOVERY_TTL)
            .map(|(_, discovery)| discovery.clone())
    }

    async fn discovery(&self) -> Result<Discovery, OidcError> {
        if let Some(discovery) = self.cached_discovery() {
            return Ok(discovery);
        }
        let discovery = self.fetch_discovery().await?;
        *self
            .discovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((Instant::now(), discovery.clone()));
        Ok(discovery)
    }

    async fn fetch_discovery(&self) -> Result<Discovery, OidcError> {
        let url = format!(
            "{}/.well-known/openid-configuration",
            self.config.issuer.trim_end_matches('/')
        );
        let response = self
            .http
            .get(&url)
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| {
                OidcError::Unreachable(format!("OIDC discovery unreachable: {error}"))
            })?;
        let resolved_origin = url_origin(response.url().as_str());
        if resolved_origin.is_none() || resolved_origin != url_origin(&self.config.issuer) {
            return Err(OidcError::Invalid(format!(
                "OIDC discovery resolved to {response_url}, outside the configured issuer origin",
                response_url = response.url()
            )));
        }
        if !response.status().is_success() {
            return Err(OidcError::Unreachable(format!(
                "OIDC discovery returned {} for {url:?}",
                response.status().as_u16()
            )));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|error| OidcError::Invalid(format!("OIDC discovery non-JSON: {error}")))?;
        let field = |key: &str| {
            body.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned()
        };
        let authorization_endpoint = field("authorization_endpoint");
        let token_endpoint = field("token_endpoint");
        if authorization_endpoint.is_empty() || token_endpoint.is_empty() {
            return Err(OidcError::Invalid(
                "OIDC discovery missing authorization_endpoint or token_endpoint".to_owned(),
            ));
        }
        let advertised_issuer = field("issuer");
        if !advertised_issuer.is_empty()
            && advertised_issuer.trim_end_matches('/') != self.config.issuer.trim_end_matches('/')
        {
            return Err(OidcError::Invalid(format!(
                "OIDC discovery issuer mismatch: document advertises {advertised_issuer:?} but configured issuer is {:?}",
                self.config.issuer
            )));
        }
        let userinfo_endpoint = Some(field("userinfo_endpoint")).filter(|v| !v.is_empty());
        let jwks_uri = Some(field("jwks_uri")).filter(|v| !v.is_empty());
        let revocation_endpoint = Some(field("revocation_endpoint")).filter(|v| !v.is_empty());
        if jwks_uri.is_none() && userinfo_endpoint.is_none() {
            return Err(OidcError::Invalid(
                "OIDC discovery must advertise jwks_uri or userinfo_endpoint".to_owned(),
            ));
        }
        for (name, endpoint) in [
            ("authorization_endpoint", Some(&authorization_endpoint)),
            ("token_endpoint", Some(&token_endpoint)),
            ("userinfo_endpoint", userinfo_endpoint.as_ref()),
            ("jwks_uri", jwks_uri.as_ref()),
            ("revocation_endpoint", revocation_endpoint.as_ref()),
        ] {
            if let Some(endpoint) = endpoint {
                validate_endpoint(endpoint, name).map_err(OidcError::Invalid)?;
            }
        }
        let token_auth_methods = body
            .get("token_endpoint_auth_methods_supported")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Ok(Discovery {
            issuer: if advertised_issuer.is_empty() {
                self.config.issuer.clone()
            } else {
                advertised_issuer
            },
            authorization_endpoint,
            token_endpoint,
            userinfo_endpoint,
            jwks_uri,
            revocation_endpoint,
            token_auth_methods,
        })
    }

    async fn start_login(&self, redirect_uri: &str) -> Result<LoginStart, OidcError> {
        validate_endpoint(redirect_uri, "redirect_uri").map_err(OidcError::Invalid)?;
        let discovery = self.discovery().await?;
        let state = random_token();
        let nonce = random_token();
        let verifier = random_token();
        let challenge = pkce_challenge(&verifier);
        let query = [
            ("response_type", "code"),
            ("client_id", self.config.client_id.as_str()),
            ("redirect_uri", redirect_uri),
            ("scope", self.config.scopes.as_str()),
            ("state", state.as_str()),
            ("nonce", nonce.as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
        ]
        .iter()
        .map(|(key, value)| format!("{key}={}", percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
        let separator = if discovery.authorization_endpoint.contains('?') {
            '&'
        } else {
            '?'
        };
        Ok(LoginStart {
            redirect_url: format!("{}{separator}{query}", discovery.authorization_endpoint),
            state,
            nonce,
            verifier,
        })
    }

    async fn token_post(
        &self,
        discovery: &Discovery,
        mut form: Vec<(String, String)>,
    ) -> Result<Value, OidcError> {
        let mut auth_header: Option<String> = None;
        if !self.config.client_secret.is_empty() {
            let post_only = discovery
                .token_auth_methods
                .iter()
                .any(|m| m == "client_secret_post")
                && !discovery
                    .token_auth_methods
                    .iter()
                    .any(|m| m == "client_secret_basic");
            if post_only {
                form.push((
                    "client_secret".to_owned(),
                    self.config.client_secret.clone(),
                ));
            } else {
                let raw = format!(
                    "{}:{}",
                    percent_encode(&self.config.client_id),
                    percent_encode(&self.config.client_secret)
                );
                auth_header = Some(format!("Basic {}", base64_encode(raw.as_bytes())));
            }
        }
        let encoded = form
            .iter()
            .map(|(key, value)| format!("{key}={}", percent_encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        let mut request = self
            .http
            .post(&discovery.token_endpoint)
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(encoded);
        if let Some(auth) = auth_header {
            request = request.header(header::AUTHORIZATION, auth);
        }
        let response = request.send().await.map_err(|error| {
            OidcError::Unreachable(format!("OIDC token endpoint unreachable: {error}"))
        })?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or_else(|_| json!({}));
        if !status.is_success() {
            let detail = body
                .get("error_description")
                .or_else(|| body.get("error"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("token endpoint returned {}", status.as_u16()));
            return Err(if status.is_client_error() {
                OidcError::Invalid(detail)
            } else {
                OidcError::Unreachable(detail)
            });
        }
        Ok(body)
    }

    async fn identity_from_claims(
        &self,
        discovery: &Discovery,
        claims: &Value,
        access_token: &str,
        expires_in: u64,
    ) -> Result<Identity, OidcError> {
        let id_sub = claims.get("sub").and_then(Value::as_str).unwrap_or("");
        if id_sub.is_empty() {
            return Err(OidcError::Invalid(
                "OIDC ID token missing sub claim".to_owned(),
            ));
        }
        let mut userinfo = Value::Null;
        if let Some(endpoint) = &discovery.userinfo_endpoint {
            if access_token.is_empty() {
                return Err(OidcError::Unreachable(
                    "OIDC token response missing access_token for userinfo lookup".to_owned(),
                ));
            }
            let response = self
                .http
                .get(endpoint)
                .header(header::ACCEPT, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {access_token}"))
                .send()
                .await
                .map_err(|error| {
                    OidcError::Unreachable(format!("OIDC userinfo unreachable: {error}"))
                })?;
            if !response.status().is_success() {
                return Err(OidcError::Unreachable(format!(
                    "OIDC userinfo returned {}",
                    response.status().as_u16()
                )));
            }
            userinfo = response.json().await.map_err(|error| {
                OidcError::Unreachable(format!("OIDC userinfo non-JSON: {error}"))
            })?;
            let info_sub = userinfo.get("sub").and_then(Value::as_str).unwrap_or("");
            if !info_sub.is_empty() && info_sub != id_sub {
                return Err(OidcError::Invalid(
                    "OIDC userinfo sub does not match ID token sub".to_owned(),
                ));
            }
        }
        let pick = |key: &str| -> Option<String> {
            userinfo
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    claims
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                })
        };
        let email = pick("email").unwrap_or_default();
        let display_name = pick("name")
            .or_else(|| pick("preferred_username"))
            .or_else(|| pick("nickname"))
            .unwrap_or_else(|| email.clone());
        let org_id = pick("org_id")
            .or_else(|| pick("organization"))
            .or_else(|| groups_from(&userinfo).or_else(|| groups_from(claims)))
            .unwrap_or_default();
        let now = unix_now();
        let token_exp = claims.get("exp").and_then(Value::as_i64);
        let expires_at = token_exp
            .filter(|exp| *exp > 0)
            .unwrap_or(now + expires_in as i64)
            .max(now);
        Ok(Identity {
            user_id: id_sub.to_owned(),
            email,
            display_name,
            org_id,
            expires_at,
            issuer: discovery.issuer.clone(),
        })
    }

    async fn complete_login(
        &self,
        code: &str,
        verifier: &str,
        expected_nonce: &str,
        redirect_uri: &str,
    ) -> Result<OidcSession, OidcError> {
        let discovery = self.discovery().await?;
        let form = vec![
            ("grant_type".to_owned(), "authorization_code".to_owned()),
            ("code".to_owned(), code.to_owned()),
            ("redirect_uri".to_owned(), redirect_uri.to_owned()),
            ("client_id".to_owned(), self.config.client_id.clone()),
            ("code_verifier".to_owned(), verifier.to_owned()),
        ];
        let body = self.token_post(&discovery, form).await?;
        let id_token = body
            .get("id_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                OidcError::Unreachable(
                    "OIDC token response missing id_token — ensure the 'openid' scope is configured"
                        .to_owned(),
                )
            })?;
        let access_token = body
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let refresh_token = body
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_owned);
        let expires_in = body
            .get("expires_in")
            .and_then(Value::as_u64)
            .filter(|seconds| *seconds > 0)
            .unwrap_or(3600);
        if discovery.jwks_uri.is_none() && discovery.userinfo_endpoint.is_none() {
            return Err(OidcError::Invalid(
                "OIDC provider has neither JWKS nor userinfo endpoint".to_owned(),
            ));
        }
        let claims = self
            .verify_id_token(id_token, &discovery, Some(expected_nonce))
            .await?;
        let identity = self
            .identity_from_claims(&discovery, &claims, &access_token, expires_in)
            .await?;
        Ok(OidcSession {
            identity,
            refresh_token,
            expires_in,
            access_token,
        })
    }

    /// Rotate an expired session's refresh token at the IdP, reusing the previous identity when
    /// the refresh response omits an ID token.
    pub(super) async fn refresh_session(
        &self,
        refresh_token: &str,
        previous_identity: &Identity,
    ) -> Result<OidcSession, OidcError> {
        if refresh_token.is_empty() {
            return Err(OidcError::Invalid("missing refresh token".to_owned()));
        }
        let discovery = self.discovery().await?;
        let form = vec![
            ("grant_type".to_owned(), "refresh_token".to_owned()),
            ("refresh_token".to_owned(), refresh_token.to_owned()),
            ("client_id".to_owned(), self.config.client_id.clone()),
        ];
        let body = self.token_post(&discovery, form).await?;
        let access_token = body
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let rotated = body
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_owned);
        let expires_in = body
            .get("expires_in")
            .and_then(Value::as_u64)
            .filter(|seconds| *seconds > 0)
            .unwrap_or(3600);
        let identity = match body
            .get("id_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
        {
            Some(id_token) => {
                if discovery.jwks_uri.is_none() && discovery.userinfo_endpoint.is_none() {
                    return Err(OidcError::Invalid(
                        "OIDC provider has neither JWKS nor userinfo endpoint".to_owned(),
                    ));
                }
                let claims = self.verify_id_token(id_token, &discovery, None).await?;
                self.identity_from_claims(&discovery, &claims, &access_token, expires_in)
                    .await?
            }
            None => Identity {
                expires_at: unix_now() + expires_in as i64,
                ..previous_identity.clone()
            },
        };
        Ok(OidcSession {
            identity,
            refresh_token: rotated,
            expires_in,
            access_token,
        })
    }

    async fn verify_id_token(
        &self,
        token: &str,
        discovery: &Discovery,
        expected_nonce: Option<&str>,
    ) -> Result<Value, OidcError> {
        let mut parts = token.split('.');
        let header_part = parts
            .next()
            .ok_or_else(|| OidcError::Invalid("malformed ID token".to_owned()))?;
        let payload_part = parts
            .next()
            .ok_or_else(|| OidcError::Invalid("malformed ID token".to_owned()))?;
        let signature_part = parts
            .next()
            .ok_or_else(|| OidcError::Invalid("malformed ID token".to_owned()))?;
        if parts.next().is_some() {
            return Err(OidcError::Invalid("malformed ID token".to_owned()));
        }
        let header_bytes = base64url_decode(header_part)
            .ok_or_else(|| OidcError::Invalid("invalid ID token header".to_owned()))?;
        let payload_bytes = base64url_decode(payload_part)
            .ok_or_else(|| OidcError::Invalid("invalid ID token payload".to_owned()))?;
        let header_value: Value = serde_json::from_slice(&header_bytes)
            .map_err(|_| OidcError::Invalid("invalid ID token header JSON".to_owned()))?;
        let claims: Value = serde_json::from_slice(&payload_bytes)
            .map_err(|_| OidcError::Invalid("invalid ID token payload JSON".to_owned()))?;
        let alg = header_value
            .get("alg")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !matches!(alg, "RS256" | "RS384" | "RS512") {
            return Err(OidcError::Invalid(format!(
                "unsupported ID token alg: {alg}"
            )));
        }
        if let Some(jwks_uri) = &discovery.jwks_uri {
            let signature = base64url_decode(signature_part)
                .ok_or_else(|| OidcError::Invalid("invalid ID token signature".to_owned()))?;
            let keys = self.fetch_jwks(jwks_uri).await?;
            let kid = header_value.get("kid").and_then(Value::as_str);
            let signing_input = format!("{header_part}.{payload_part}");
            let mut verified = false;
            for key in keys {
                if key.kty != "RSA" {
                    continue;
                }
                if let (Some(wanted), Some(candidate)) = (kid, key.kid.as_deref())
                    && wanted != candidate
                {
                    continue;
                }
                let Some(n) = key.n.as_deref().and_then(base64url_decode) else {
                    continue;
                };
                let Some(e) = key.e.as_deref().and_then(base64url_decode) else {
                    continue;
                };
                let components = RsaPublicKeyComponents { n, e };
                let params = match alg {
                    "RS256" => &RSA_PKCS1_2048_8192_SHA256,
                    "RS384" => &RSA_PKCS1_2048_8192_SHA384,
                    _ => &RSA_PKCS1_2048_8192_SHA512,
                };
                if components
                    .verify(params, signing_input.as_bytes(), &signature)
                    .is_ok()
                {
                    verified = true;
                    break;
                }
            }
            if !verified {
                return Err(OidcError::Invalid(
                    "ID token signature verification failed".to_owned(),
                ));
            }
        }
        let now = unix_now();
        let issuer = claims.get("iss").and_then(Value::as_str).unwrap_or("");
        if issuer.trim_end_matches('/') != discovery.issuer.trim_end_matches('/') {
            return Err(OidcError::Invalid(format!(
                "ID token issuer mismatch: {issuer:?}"
            )));
        }
        let audience_ok = match claims.get("aud") {
            Some(Value::String(aud)) => aud == &self.config.client_id,
            Some(Value::Array(items)) => items
                .iter()
                .any(|item| item.as_str() == Some(self.config.client_id.as_str())),
            _ => false,
        };
        if !audience_ok {
            return Err(OidcError::Invalid("ID token audience mismatch".to_owned()));
        }
        let exp = claims
            .get("exp")
            .and_then(Value::as_i64)
            .ok_or_else(|| OidcError::Invalid("ID token missing exp".to_owned()))?;
        if exp + JWT_LEEWAY_SECONDS < now {
            return Err(OidcError::Invalid("ID token expired".to_owned()));
        }
        if let Some(nbf) = claims.get("nbf").and_then(Value::as_i64)
            && nbf - JWT_LEEWAY_SECONDS > now
        {
            return Err(OidcError::Invalid("ID token not yet valid".to_owned()));
        }
        if let Some(iat) = claims.get("iat").and_then(Value::as_i64)
            && iat - JWT_LEEWAY_SECONDS > now
        {
            return Err(OidcError::Invalid(
                "ID token issued in the future".to_owned(),
            ));
        }
        if let Some(expected_nonce) = expected_nonce {
            let nonce = claims.get("nonce").and_then(Value::as_str).unwrap_or("");
            if expected_nonce.is_empty()
                || !bool::from(nonce.as_bytes().ct_eq(expected_nonce.as_bytes()))
            {
                return Err(OidcError::Invalid("ID token nonce mismatch".to_owned()));
            }
        }
        Ok(claims)
    }

    async fn fetch_jwks(&self, url: &str) -> Result<Vec<Jwk>, OidcError> {
        let response = self
            .http
            .get(url)
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| OidcError::Unreachable(format!("OIDC JWKS unreachable: {error}")))?;
        if !response.status().is_success() {
            return Err(OidcError::Unreachable(format!(
                "OIDC JWKS returned {}",
                response.status().as_u16()
            )));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|error| OidcError::Unreachable(format!("OIDC JWKS non-JSON: {error}")))?;
        let keys: Vec<Jwk> = body
            .get("keys")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| serde_json::from_value::<Jwk>(item.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        if keys.is_empty() {
            return Err(OidcError::Invalid(
                "OIDC JWKS contained no usable keys".to_owned(),
            ));
        }
        Ok(keys)
    }

    pub(super) async fn revoke_session(&self, refresh_token: &str) {
        if refresh_token.is_empty() {
            return;
        }
        let Ok(discovery) = self.discovery().await else {
            return;
        };
        let Some(endpoint) = discovery.revocation_endpoint else {
            return;
        };
        let mut form = vec![
            ("token".to_owned(), refresh_token.to_owned()),
            ("token_type_hint".to_owned(), "refresh_token".to_owned()),
            ("client_id".to_owned(), self.config.client_id.clone()),
        ];
        let mut auth_header = None;
        if !self.config.client_secret.is_empty() {
            let post_only = discovery
                .token_auth_methods
                .iter()
                .any(|m| m == "client_secret_post")
                && !discovery
                    .token_auth_methods
                    .iter()
                    .any(|m| m == "client_secret_basic");
            if post_only {
                form.push((
                    "client_secret".to_owned(),
                    self.config.client_secret.clone(),
                ));
            } else {
                let raw = format!(
                    "{}:{}",
                    percent_encode(&self.config.client_id),
                    percent_encode(&self.config.client_secret)
                );
                auth_header = Some(format!("Basic {}", base64_encode(raw.as_bytes())));
            }
        }
        let encoded = form
            .iter()
            .map(|(key, value)| format!("{key}={}", percent_encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        let mut request = self
            .http
            .post(endpoint)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(encoded);
        if let Some(auth) = auth_header {
            request = request.header(header::AUTHORIZATION, auth);
        }
        let _ = request.send().await;
    }
}

#[derive(Deserialize)]
struct Jwk {
    kty: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default)]
    n: Option<String>,
    #[serde(default)]
    e: Option<String>,
}

fn groups_from(claims: &Value) -> Option<String> {
    let groups = claims.get("groups")?.as_array()?;
    if groups.is_empty() {
        return None;
    }
    Some(
        groups
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(","),
    )
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn random_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64url_encode(&digest)
}

pub(super) fn base64url_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut index = 0;
    while index < bytes.len() {
        let b0 = bytes[index];
        let b1 = bytes.get(index + 1).copied().unwrap_or(0);
        let b2 = bytes.get(index + 2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if index + 1 < bytes.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if index + 2 < bytes.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        }
        index += 3;
    }
    out
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let mut values = Vec::with_capacity(input.len());
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            b'=' => continue,
            _ => return None,
        };
        values.push(value);
    }
    if values.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(values.len() * 3 / 4);
    let mut index = 0;
    while index + 1 < values.len() {
        let b0 = values[index];
        let b1 = values[index + 1];
        out.push((b0 << 2) | (b1 >> 4));
        if index + 2 < values.len() {
            let b2 = values[index + 2];
            out.push((b1 << 4) | (b2 >> 2));
            if index + 3 < values.len() {
                let b3 = values[index + 3];
                out.push((b2 << 6) | b3);
            }
        }
        index += 4;
    }
    Some(out)
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut index = 0;
    while index < bytes.len() {
        let b0 = bytes[index];
        let b1 = bytes.get(index + 1).copied().unwrap_or(0);
        let b2 = bytes.get(index + 2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if index + 1 < bytes.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if index + 2 < bytes.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        index += 3;
    }
    out
}

fn validate_endpoint(url: &str, field: &str) -> Result<(), String> {
    let Some((scheme, host, _)) = url_origin(url) else {
        return Err(format!("OIDC {field} must be an absolute URL, got {url:?}"));
    };
    let loopback = matches!(
        host.trim_matches(['[', ']']).to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1"
    );
    if scheme == "https" || (scheme == "http" && loopback) {
        Ok(())
    } else {
        Err(format!(
            "OIDC {field} must be https:// (or http on localhost), got {url:?}"
        ))
    }
}

fn url_origin(url: &str) -> Option<(String, String, u16)> {
    let url = url.trim();
    if url.is_empty()
        || url.bytes().any(|byte| byte <= 0x20 || byte == 0x7f)
        || url.contains(['\\', '#'])
    {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return None;
    }
    let authority = rest.split(['/', '?']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(tail) = authority.strip_prefix('[') {
        let (host, rest) = tail.split_once(']')?;
        if rest.is_empty() {
            (host.to_owned(), None)
        } else {
            (host.to_owned(), Some(rest.strip_prefix(':')?))
        }
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        (host.to_owned(), Some(port))
    } else {
        (authority.to_owned(), None)
    };
    if host.is_empty() || host.contains(['/', '?', '#']) {
        return None;
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let port = match port {
        Some(raw) if !raw.is_empty() && raw.chars().all(|ch| ch.is_ascii_digit()) => {
            raw.parse().ok()?
        }
        Some(_) => return None,
        None => default_port,
    };
    Some((scheme, host.to_ascii_lowercase(), port))
}

fn redirect_uri_for(headers: &HeaderMap) -> Result<String, OidcError> {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|host| {
            !host.is_empty() && !host.contains(['/', '\\', ' ', '\t', '\r', '\n', '@', '?', '#'])
        })
        .ok_or_else(|| OidcError::Invalid("Missing or invalid Host header".to_owned()))?;
    let scheme = if scheme_is_https(headers) {
        "https"
    } else {
        "http"
    };
    Ok(format!("{scheme}://{host}/auth/callback"))
}

fn read_pkce_cookie(headers: &HeaderMap) -> Option<String> {
    let names: &[&str] = if scheme_is_https(headers) {
        &["__Host-hermes_session_pkce"]
    } else {
        &[
            "__Host-hermes_session_pkce",
            "__Secure-hermes_session_pkce",
            OIDC_COOKIE,
        ]
    };
    names
        .iter()
        .flat_map(|name| read_cookie_values(headers, name))
        .next()
}

fn encode_pkce_payload(payload: &PkcePayload) -> String {
    let json = serde_json::to_vec(payload).unwrap_or_default();
    base64url_encode(&json)
}

pub(super) fn decode_pkce_payload(raw: &str) -> Option<PkcePayload> {
    let bytes = base64url_decode(raw)?;
    serde_json::from_slice::<PkcePayload>(&bytes).ok()
}

fn attach_pkce_cookie(response: &mut Response, headers: &HeaderMap, payload: &PkcePayload) {
    let value = encode_pkce_payload(payload);
    let cookie = if scheme_is_https(headers) {
        format!(
            "__Host-{OIDC_COOKIE}={value}; Path=/; Max-Age={PKCE_TTL_SECONDS}; HttpOnly; SameSite=None; Secure"
        )
    } else {
        format!("{OIDC_COOKIE}={value}; Path=/; Max-Age={PKCE_TTL_SECONDS}; HttpOnly; SameSite=Lax")
    };
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}

pub(super) fn clear_pkce_cookie(response: &mut Response) {
    for cookie in [
        format!("{OIDC_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax"),
        format!("__Host-{OIDC_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=None; Secure"),
        format!("__Secure-{OIDC_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=None; Secure"),
    ] {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    left.len() == right.len() && bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

/// `GET /auth/login?provider=self-hosted[&next=...]`: 302 to the IdP with the PKCE cookie.
pub(super) async fn auth_login_start(
    State(state): State<GatewayState>,
    Extension(client): Extension<ClientAddr>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let provider = query_value(uri.query(), "provider").unwrap_or_default();
    if !matches!(provider.as_str(), "" | "self-hosted" | "oidc") {
        audit::log(
            &state.profile_root,
            "login_failure",
            &[
                ("provider", json!(provider)),
                ("reason", json!("unknown_provider")),
                ("ip", json!(client.0)),
            ],
        );
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Provider has no interactive login: {provider:?}"),
        );
    }
    let Some(client_oidc) = state.dashboard.oidc() else {
        return json_error(StatusCode::NOT_FOUND, "Unknown provider: 'self-hosted'");
    };
    let next = query_value(uri.query(), "next")
        .filter(|value| safe_next_target(value))
        .unwrap_or_default();
    let redirect_uri = match redirect_uri_for(&headers) {
        Ok(uri) => uri,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error.message()),
    };
    let started = match client_oidc.start_login(&redirect_uri).await {
        Ok(started) => started,
        Err(error) => {
            audit::log(
                &state.profile_root,
                "login_failure",
                &[
                    ("provider", json!(OIDC_PROVIDER)),
                    ("reason", json!("provider_unreachable")),
                    ("ip", json!(client.0)),
                ],
            );
            let status = match error {
                OidcError::Invalid(_) => StatusCode::BAD_REQUEST,
                OidcError::Unreachable(_) => StatusCode::SERVICE_UNAVAILABLE,
            };
            return json_error(status, error.message().to_owned());
        }
    };
    audit::log(
        &state.profile_root,
        "login_start",
        &[("provider", json!(OIDC_PROVIDER)), ("ip", json!(client.0))],
    );
    let payload = PkcePayload {
        provider: OIDC_PROVIDER.to_owned(),
        state: started.state,
        nonce: started.nonce,
        verifier: started.verifier,
        next,
        exp: unix_now() + PKCE_TTL_SECONDS,
    };
    let mut response = (
        StatusCode::FOUND,
        [(header::LOCATION, started.redirect_url)],
    )
        .into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    attach_pkce_cookie(&mut response, &headers, &payload);
    response
}

/// `GET /auth/callback?code=...&state=...`: verify the PKCE cookie state, exchange the code
/// with the stored verifier, verify the ID token and userinfo, mint the dashboard session.
pub(super) async fn auth_callback(
    State(state): State<GatewayState>,
    Extension(client): Extension<ClientAddr>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let query = uri.query();
    if let Some(error) = query_value(query, "error").filter(|value| !value.is_empty()) {
        let description = query_value(query, "error_description").unwrap_or_default();
        audit::log(
            &state.profile_root,
            "login_failure",
            &[
                ("provider", json!(OIDC_PROVIDER)),
                ("reason", json!("provider_error")),
                ("ip", json!(client.0)),
            ],
        );
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("OAuth error from provider: {error} ({description})"),
        );
    }
    let Some(raw_cookie) = read_pkce_cookie(&headers) else {
        return json_error(StatusCode::BAD_REQUEST, "Missing PKCE state cookie");
    };
    let Some(payload) = decode_pkce_payload(&raw_cookie) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid PKCE state cookie");
    };
    if payload.exp <= unix_now() {
        let mut response = json_error(StatusCode::BAD_REQUEST, "OAuth state expired");
        clear_pkce_cookie(&mut response);
        return response;
    }
    if payload.provider != OIDC_PROVIDER {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Unknown provider in cookie: {:?}", payload.provider),
        );
    }
    let callback_state = query_value(query, "state").unwrap_or_default();
    if callback_state.is_empty() || !constant_time_eq(&callback_state, &payload.state) {
        let mut response = json_error(
            StatusCode::BAD_REQUEST,
            "OAuth state mismatch (CSRF check failed)",
        );
        clear_pkce_cookie(&mut response);
        return response;
    }
    let code = query_value(query, "code").unwrap_or_default();
    if code.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "Missing authorization code");
    }
    let Some(client_oidc) = state.dashboard.oidc() else {
        return json_error(StatusCode::BAD_REQUEST, "OIDC provider is not configured");
    };
    let redirect_uri = match redirect_uri_for(&headers) {
        Ok(uri) => uri,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error.message()),
    };
    let session = match client_oidc
        .complete_login(&code, &payload.verifier, &payload.nonce, &redirect_uri)
        .await
    {
        Ok(session) => session,
        Err(error) => {
            audit::log(
                &state.profile_root,
                "login_failure",
                &[
                    ("provider", json!(OIDC_PROVIDER)),
                    (
                        "reason",
                        json!(match error {
                            OidcError::Invalid(_) => "invalid_code",
                            OidcError::Unreachable(_) => "provider_unreachable",
                        }),
                    ),
                    ("ip", json!(client.0)),
                ],
            );
            let status = match error {
                OidcError::Invalid(_) => StatusCode::BAD_REQUEST,
                OidcError::Unreachable(_) => StatusCode::SERVICE_UNAVAILABLE,
            };
            return json_error(status, error.message().to_owned());
        }
    };
    let _ = &session.access_token;
    audit::log(
        &state.profile_root,
        "login_success",
        &[
            ("provider", json!(OIDC_PROVIDER)),
            ("user_id", json!(session.identity.user_id)),
            ("email", json!(session.identity.email)),
            ("org_id", json!(session.identity.org_id)),
            ("ip", json!(client.0)),
        ],
    );
    let session_id = state.dashboard.mint_session_for(
        OIDC_PROVIDER,
        session.identity.clone(),
        session.refresh_token.clone(),
        Some(session.expires_in),
    );
    let next = if safe_next_target(&payload.next) {
        payload.next.as_str()
    } else {
        "/"
    };
    let mut response = (StatusCode::FOUND, [(header::LOCATION, next.to_owned())]).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    attach_cookie(&mut response, &headers, &session_id);
    clear_pkce_cookie(&mut response);
    response
}

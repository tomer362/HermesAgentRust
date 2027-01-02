//! OAuth Client ID Metadata Document (CIMD): document model, validation, publication and a tiny
//! hosting handler.
//!
//! Under CIMD the OAuth `client_id` is the HTTPS URL of a static JSON document the authorization
//! server fetches. Upstream publishes `website/static/oauth/client-metadata.json` and keeps its
//! redirect URI list in sync with the pinned loopback ports Hermes can present. This module ports
//! that document as a typed, validated model plus an injectable publisher (file or memory) and a
//! pure request handler the gateway can mount for self-hosted deployments that point
//! `oauth.client_metadata_url` at their own origin.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::OAuthConfig;
use super::oauth::{CIMD_CLIENT_METADATA_URL, CIMD_PORTS, is_valid_cimd_url};

/// Loopback hosts declared in the published document (exact string match).
pub const CIMD_REDIRECT_HOSTS: [&str; 2] = ["127.0.0.1", "localhost"];
/// Path where the dashboard hosts the generated document for self-hosted CIMD URLs.
pub const CIMD_HOSTING_PATH: &str = "/oauth/client-metadata.json";
/// Profile subdirectory where the automatically published self-hosted document is saved.
pub const CIMD_PROFILE_DIR: &str = "oauth";
/// Path of the default document in a checkout tree (upstream `website/static/...`).
pub const CIMD_CHECKOUT_DOCUMENT_PATH: &str = "website/static/oauth/client-metadata.json";
pub const CIMD_CLIENT_NAME: &str = "Hermes Agent";
pub const CIMD_CLIENT_URI: &str = "https://hermes-agent.nousresearch.com";
pub const CIMD_LOGO_URI: &str = "https://nousresearch.github.io/hermes-agent/docs/img/logo.png";
const MAX_REDIRECT_URIS: usize = 64;
const MAX_CLIENT_NAME_CHARS: usize = 128;
const MAX_URL_CHARS: usize = 2048;
const MAX_DOCUMENT_BYTES: usize = 64 * 1024;

/// Published Client ID Metadata Document (`client_id_metadata_document` draft §4.1). Serialized
/// field order matches upstream's static document; no shared secret fields are permitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CimdDocument {
    pub client_id: String,
    pub client_name: String,
    pub client_uri: String,
    pub logo_uri: String,
    pub application_type: String,
    pub grant_types: Vec<String>,
    pub response_types: Vec<String>,
    pub token_endpoint_auth_method: String,
    pub redirect_uris: Vec<String>,
}

fn loopback_redirect_uri(host: &str, port: u16) -> String {
    format!("http://{host}:{port}/callback")
}

/// Build the exact loopback redirect URI list for every declared host × pinned port.
pub fn cimd_redirect_uris(hosts: &[&str], ports: &[u16]) -> Vec<String> {
    let mut uris = Vec::with_capacity(hosts.len() * ports.len());
    for host in hosts {
        for port in ports {
            uris.push(loopback_redirect_uri(host, *port));
        }
    }
    uris
}

fn valid_loopback_redirect_uri(uri: &str) -> bool {
    if uri.chars().count() > MAX_URL_CHARS || uri.chars().any(char::is_control) {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(uri) else {
        return false;
    };
    if parsed.scheme() != "http"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    let host = parsed.host_str().unwrap_or("");
    if !CIMD_REDIRECT_HOSTS.contains(&host) {
        return false;
    }
    parsed.port().is_some() && parsed.path() == "/callback"
}

impl CimdDocument {
    /// The document Hermes publishes for the default client metadata URL and pinned ports.
    pub fn hermes_default() -> Self {
        Self::for_client_id(CIMD_CLIENT_METADATA_URL, &CIMD_REDIRECT_HOSTS, &CIMD_PORTS)
            .unwrap_or_else(|_| Self {
                client_id: CIMD_CLIENT_METADATA_URL.to_owned(),
                client_name: CIMD_CLIENT_NAME.to_owned(),
                client_uri: CIMD_CLIENT_URI.to_owned(),
                logo_uri: CIMD_LOGO_URI.to_owned(),
                application_type: "native".to_owned(),
                grant_types: vec!["authorization_code".to_owned(), "refresh_token".to_owned()],
                response_types: vec!["code".to_owned()],
                token_endpoint_auth_method: "none".to_owned(),
                redirect_uris: cimd_redirect_uris(&CIMD_REDIRECT_HOSTS, &CIMD_PORTS),
            })
    }

    /// Build a public native-client document for `client_id` declaring every loopback redirect
    /// URI for `hosts` × `ports`.
    pub fn for_client_id(client_id: &str, hosts: &[&str], ports: &[u16]) -> Result<Self, String> {
        if hosts.is_empty() || ports.is_empty() {
            return Err("a CIMD document needs at least one loopback host and port".to_owned());
        }
        for host in hosts {
            if !CIMD_REDIRECT_HOSTS.contains(host) {
                return Err(format!("unsupported CIMD redirect host '{host}'"));
            }
        }
        for port in ports {
            if *port == 0 {
                return Err("CIMD redirect port must be non-zero".to_owned());
            }
        }
        let document = Self {
            client_id: client_id.trim().to_owned(),
            client_name: CIMD_CLIENT_NAME.to_owned(),
            client_uri: CIMD_CLIENT_URI.to_owned(),
            logo_uri: CIMD_LOGO_URI.to_owned(),
            application_type: "native".to_owned(),
            grant_types: vec!["authorization_code".to_owned(), "refresh_token".to_owned()],
            response_types: vec!["code".to_owned()],
            token_endpoint_auth_method: "none".to_owned(),
            redirect_uris: cimd_redirect_uris(hosts, ports),
        };
        document.validate()?;
        Ok(document)
    }

    /// Validate every invariant an authorization server relies on: client_id is its own valid
    /// CIMD URL, the client is public/native with auth-code + refresh grants, and every redirect
    /// URI is a bounded loopback `/callback` URL.
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_cimd_url(&self.client_id) {
            return Err("client_id must be a valid HTTPS CIMD URL".to_owned());
        }
        let name = self.client_name.trim();
        if name.is_empty()
            || name.chars().count() > MAX_CLIENT_NAME_CHARS
            || name.chars().any(char::is_control)
        {
            return Err("client_name is empty or invalid".to_owned());
        }
        for (label, url) in [
            ("client_uri", &self.client_uri),
            ("logo_uri", &self.logo_uri),
        ] {
            let ok = reqwest::Url::parse(url).is_ok_and(|parsed| {
                matches!(parsed.scheme(), "https") && parsed.host_str().is_some()
            });
            if !ok {
                return Err(format!("{label} must be an absolute https URL"));
            }
        }
        if self.application_type != "native" {
            return Err("application_type must be native for loopback clients".to_owned());
        }
        if self.token_endpoint_auth_method != "none" {
            return Err("token_endpoint_auth_method must be none (public client)".to_owned());
        }
        for grant in ["authorization_code", "refresh_token"] {
            if !self.grant_types.iter().any(|value| value == grant) {
                return Err(format!("grant_types must include {grant}"));
            }
        }
        if self.response_types != ["code"] {
            return Err("response_types must be [\"code\"]".to_owned());
        }
        if self.redirect_uris.is_empty() || self.redirect_uris.len() > MAX_REDIRECT_URIS {
            return Err("redirect_uris is empty or exceeds the bound".to_owned());
        }
        let mut seen = std::collections::BTreeSet::new();
        for uri in &self.redirect_uris {
            if !valid_loopback_redirect_uri(uri) {
                return Err(format!(
                    "redirect_uris contains an invalid loopback URI: {uri}"
                ));
            }
            if !seen.insert(uri.as_str()) {
                return Err(format!("redirect_uris contains a duplicate URI: {uri}"));
            }
        }
        Ok(())
    }

    /// Parse and validate a document; unknown fields (including forbidden secret fields) fail.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let document: Self =
            serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
        document.validate()?;
        Ok(document)
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub fn covers_redirect_uri(&self, uri: &str) -> bool {
        self.redirect_uris.iter().any(|candidate| candidate == uri)
    }

    /// Validate that `oauth` configuration would present this exact document and that any pinned
    /// redirect host/port is declared by it. Configured `client_metadata_url` must equal the
    /// document's own `client_id` (servers match the fetched document's URL to the client_id).
    pub fn validate_for_config(&self, oauth: &OAuthConfig) -> Result<(), String> {
        self.validate()?;
        if let Some(configured) = oauth.client_metadata_url.as_deref()
            && configured.trim() != self.client_id
        {
            return Err(format!(
                "oauth.client_metadata_url '{}' does not match document client_id '{}'",
                configured.trim(),
                self.client_id
            ));
        }
        let host = oauth
            .redirect_host
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("127.0.0.1");
        if let Some(port) = oauth.redirect_port {
            let uri = loopback_redirect_uri(host, port);
            if !self.covers_redirect_uri(&uri) {
                return Err(format!(
                    "pinned redirect URI {uri} is not declared by the client metadata document"
                ));
            }
        }
        Ok(())
    }

    /// Build the self-hosted document for `client_id` that declares every pinned loopback redirect
    /// URI, then verify it satisfies `oauth` (configured metadata URL and any pinned redirect).
    pub fn for_self_hosted(client_id: &str, oauth: &OAuthConfig) -> Result<Self, String> {
        let document = Self::for_client_id(client_id, &CIMD_REDIRECT_HOSTS, &CIMD_PORTS)?;
        document.validate_for_config(oauth)?;
        Ok(document)
    }
}

/// Read and validate the default document shipped in a checkout tree
/// (`website/static/oauth/client-metadata.json`). Missing, oversized, malformed or invalid
/// documents fail closed so callers can fall back to [`CimdDocument::hermes_default`].
pub fn load_checkout_default_document(checkout_root: &Path) -> Result<CimdDocument, String> {
    let path = checkout_root.join(CIMD_CHECKOUT_DOCUMENT_PATH);
    let metadata = fs::metadata(&path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if metadata.len() == 0 || metadata.len() > MAX_DOCUMENT_BYTES as u64 {
        return Err(format!(
            "{} is empty or exceeds {MAX_DOCUMENT_BYTES} bytes",
            path.display()
        ));
    }
    let bytes =
        fs::read(&path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid JSON in {}: {error}", path.display()))?;
    CimdDocument::from_json(&value)
}

/// Resolve the default published document: the checkout static document when a valid checkout
/// root is supplied, else the built-in [`CimdDocument::hermes_default`].
pub fn resolve_default_document(checkout_root: Option<&Path>) -> CimdDocument {
    checkout_root
        .and_then(|root| load_checkout_default_document(root).ok())
        .unwrap_or_else(CimdDocument::hermes_default)
}

/// Location of the profile's saved self-hosted CIMD document (`<profile>/oauth/client-metadata.json`).
pub fn profile_cimd_path(profile_root: &Path) -> PathBuf {
    profile_root
        .join(CIMD_PROFILE_DIR)
        .join("client-metadata.json")
}

fn read_document_file(path: &Path) -> Option<CimdDocument> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_DOCUMENT_BYTES as u64 {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    CimdDocument::from_json(&value).ok()
}

/// Load the profile's saved self-hosted document. Missing, corrupt or invalid files return
/// `None` so callers fall back to the default document.
pub fn load_profile_document(profile_root: &Path) -> Option<CimdDocument> {
    read_document_file(&profile_cimd_path(profile_root))
}

/// Publish `document` to the profile's saved location atomically; an identical existing file is
/// left untouched (same receipt, no rewrite).
pub fn publish_profile_document(
    profile_root: &Path,
    document: &CimdDocument,
) -> Result<CimdPublishReceipt, String> {
    let bytes = publish_bytes(document)?;
    let path = profile_cimd_path(profile_root);
    if fs::read(&path).ok().as_deref() == Some(bytes.as_slice()) {
        return Ok(CimdPublishReceipt {
            location: path.to_string_lossy().into_owned(),
            bytes: bytes.len(),
        });
    }
    FileCimdPublisher::new(&path).publish(document)
}

/// Build the self-hosted document matching `oauth` for `profile_root`, without writing it.
/// Returns `Ok(None)` when CIMD is disabled or the config pins a client identity/redirect that
/// CIMD cannot present.
pub fn profile_document_for_config(oauth: &OAuthConfig) -> Result<Option<CimdDocument>, String> {
    if oauth.cimd == Some(false) {
        return Ok(None);
    }
    let client_id = oauth
        .client_metadata_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(CIMD_CLIENT_METADATA_URL);
    if !is_valid_cimd_url(client_id) {
        return Ok(None);
    }
    if oauth.client_id.is_some()
        || oauth.client_secret.is_some()
        || oauth.client_name.is_some()
        || oauth.redirect_uri.is_some()
        || oauth.redirect_port.is_some()
    {
        return Ok(None);
    }
    let host = oauth
        .redirect_host
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("127.0.0.1");
    if !CIMD_REDIRECT_HOSTS.contains(&host) {
        return Ok(None);
    }
    let document = CimdDocument::for_self_hosted(client_id, oauth)?;
    Ok(Some(document))
}

/// Automatically publish the self-hosted document matching `oauth` into the profile's
/// `<profile>/oauth/client-metadata.json` when CIMD would be presented for a login. Returns
/// `Ok(None)` when CIMD is disabled or the config pins a client identity/redirect that CIMD
/// cannot present.
pub fn publish_profile_document_for_config(
    profile_root: &Path,
    oauth: &OAuthConfig,
) -> Result<Option<CimdPublishReceipt>, String> {
    match profile_document_for_config(oauth)? {
        Some(document) => publish_profile_document(profile_root, &document).map(Some),
        None => Ok(None),
    }
}

/// Result of publishing one document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CimdPublishReceipt {
    pub location: String,
    pub bytes: usize,
}

/// Injectable publication seam for the client metadata document.
pub trait CimdDocumentPublisher: Send + Sync {
    fn publish(&self, document: &CimdDocument) -> Result<CimdPublishReceipt, String>;
}

fn publish_bytes(document: &CimdDocument) -> Result<Vec<u8>, String> {
    document.validate()?;
    serde_json::to_vec(document).map_err(|error| error.to_string())
}

/// Publish the document as a static file at `path` via a same-directory atomic rename.
#[derive(Clone, Debug)]
pub struct FileCimdPublisher {
    path: PathBuf,
}

impl FileCimdPublisher {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn write_public_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("client-metadata.json"),
        std::process::id()
    ));
    {
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

impl CimdDocumentPublisher for FileCimdPublisher {
    fn publish(&self, document: &CimdDocument) -> Result<CimdPublishReceipt, String> {
        let bytes = publish_bytes(document)?;
        write_public_atomic(&self.path, &bytes).map_err(|error| error.to_string())?;
        Ok(CimdPublishReceipt {
            location: self.path.to_string_lossy().into_owned(),
            bytes: bytes.len(),
        })
    }
}

/// In-memory publisher for tests and embedders.
#[derive(Clone, Default)]
pub struct MemoryCimdPublisher {
    published: Arc<Mutex<Option<CimdDocument>>>,
}

impl MemoryCimdPublisher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn published(&self) -> Option<CimdDocument> {
        self.published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl CimdDocumentPublisher for MemoryCimdPublisher {
    fn publish(&self, document: &CimdDocument) -> Result<CimdPublishReceipt, String> {
        let bytes = publish_bytes(document)?;
        *self
            .published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(document.clone());
        Ok(CimdPublishReceipt {
            location: "memory://client-metadata.json".to_owned(),
            bytes: bytes.len(),
        })
    }
}

/// Pure hosting response for a GET of the client metadata document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CimdHostResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

/// Serve `document` for an exact GET path (query/fragment ignored); any other path is a 404.
pub fn serve_cimd_document(request_path: &str, document: &CimdDocument) -> CimdHostResponse {
    let path = request_path
        .split(['?', '#'])
        .next()
        .unwrap_or(request_path);
    if path != CIMD_HOSTING_PATH {
        return CimdHostResponse {
            status: 404,
            content_type: "application/json",
            body: json!({"error": "not_found"}).to_string(),
        };
    }
    match document.validate() {
        Ok(()) => CimdHostResponse {
            status: 200,
            content_type: "application/json",
            body: serde_json::to_string(document).unwrap_or_else(|_| "{}".to_owned()),
        },
        Err(error) => CimdHostResponse {
            status: 500,
            content_type: "application/json",
            body: json!({"error": "invalid_client_metadata_document", "detail": error}).to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_document_matches_published_invariants() {
        let document = CimdDocument::hermes_default();
        document.validate().unwrap();
        assert_eq!(document.client_id, CIMD_CLIENT_METADATA_URL);
        assert_eq!(document.application_type, "native");
        assert_eq!(document.token_endpoint_auth_method, "none");
        assert_eq!(document.response_types, vec!["code".to_owned()]);
        assert!(
            document
                .grant_types
                .contains(&"authorization_code".to_owned())
        );
        assert!(document.grant_types.contains(&"refresh_token".to_owned()));
        assert_eq!(document.redirect_uris.len(), 2 * CIMD_PORTS.len());
        for host in CIMD_REDIRECT_HOSTS {
            for port in CIMD_PORTS {
                assert!(
                    document.covers_redirect_uri(&format!("http://{host}:{port}/callback")),
                    "{host}:{port}"
                );
            }
        }
        let json = document.to_json();
        assert!(json.get("client_secret").is_none());
        assert_eq!(CimdDocument::from_json(&json).unwrap(), document);
        // Unknown/secret fields are rejected on parse.
        let mut with_secret = json.clone();
        with_secret["client_secret"] = json!("nope");
        assert!(CimdDocument::from_json(&with_secret).is_err());
    }

    #[test]
    fn validation_rejects_invalid_documents() {
        let base = CimdDocument::hermes_default();
        let mut http = base.clone();
        http.client_id = "http://example.test/cimd.json".to_owned();
        assert!(http.validate().is_err());

        let mut confidential = base.clone();
        confidential.token_endpoint_auth_method = "client_secret_basic".to_owned();
        assert!(confidential.validate().is_err());

        let mut wrong_redirect = base.clone();
        wrong_redirect.redirect_uris = vec!["https://example.test/callback".to_owned()];
        assert!(wrong_redirect.validate().is_err());

        let mut duplicate = base.clone();
        duplicate.redirect_uris = vec![
            "http://127.0.0.1:27890/callback".to_owned(),
            "http://127.0.0.1:27890/callback".to_owned(),
        ];
        assert!(duplicate.validate().is_err());

        let mut missing_grant = base.clone();
        missing_grant.grant_types = vec!["authorization_code".to_owned()];
        assert!(missing_grant.validate().is_err());

        let mut wrong_type = base.clone();
        wrong_type.application_type = "web".to_owned();
        assert!(wrong_type.validate().is_err());
    }

    #[test]
    fn config_validation_checks_client_url_and_pinned_redirect() {
        let document = CimdDocument::hermes_default();
        let mut oauth = OAuthConfig::default();
        document.validate_for_config(&oauth).unwrap();
        oauth.client_metadata_url = Some(CIMD_CLIENT_METADATA_URL.to_owned());
        document.validate_for_config(&oauth).unwrap();
        oauth.client_metadata_url = Some("https://example.test/other.json".to_owned());
        assert!(document.validate_for_config(&oauth).is_err());

        let mut pinned = OAuthConfig {
            redirect_port: Some(27890),
            redirect_host: Some("localhost".to_owned()),
            ..OAuthConfig::default()
        };
        document.validate_for_config(&pinned).unwrap();
        pinned.redirect_port = Some(45678);
        assert!(document.validate_for_config(&pinned).is_err());
    }

    #[test]
    fn publishers_write_document_atomically_and_hosting_handler_serves_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth/client-metadata.json");
        let document = CimdDocument::hermes_default();
        let publisher = FileCimdPublisher::new(&path);
        let receipt = publisher.publish(&document).unwrap();
        assert_eq!(receipt.location, path.to_string_lossy());
        let written = fs::read(&path).unwrap();
        assert_eq!(receipt.bytes, written.len());
        assert_eq!(
            CimdDocument::from_json(&serde_json::from_slice(&written).unwrap()).unwrap(),
            document
        );
        let invalid = CimdDocument {
            client_id: "http://bad".to_owned(),
            ..document.clone()
        };
        assert!(publisher.publish(&invalid).is_err());

        let memory = MemoryCimdPublisher::new();
        memory.publish(&document).unwrap();
        assert_eq!(memory.published(), Some(document.clone()));

        let ok = serve_cimd_document("/oauth/client-metadata.json?x=1", &document);
        assert_eq!(ok.status, 200);
        assert_eq!(ok.content_type, "application/json");
        let parsed = CimdDocument::from_json(&serde_json::from_str(&ok.body).unwrap()).unwrap();
        assert_eq!(parsed, document);
        let missing = serve_cimd_document("/other.json", &document);
        assert_eq!(missing.status, 404);
        let bad = serve_cimd_document(CIMD_HOSTING_PATH, &invalid);
        assert_eq!(bad.status, 500);
    }

    #[test]
    fn checkout_default_document_loads_and_falls_back_safely() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let default = CimdDocument::hermes_default();
        // Missing checkout file -> Err and resolver falls back to the built-in document.
        assert!(load_checkout_default_document(root).is_err());
        assert_eq!(resolve_default_document(Some(root)), default);
        assert_eq!(resolve_default_document(None), default);

        let path = root.join(CIMD_CHECKOUT_DOCUMENT_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&default.to_json()).unwrap(),
        )
        .unwrap();
        assert_eq!(load_checkout_default_document(root).unwrap(), default);
        assert_eq!(resolve_default_document(Some(root)), default);

        // Invalid JSON or invalid document invariants fail closed.
        std::fs::write(&path, b"{").unwrap();
        assert!(load_checkout_default_document(root).is_err());
        assert_eq!(resolve_default_document(Some(root)), default);
        let mut invalid = default.to_json();
        invalid["token_endpoint_auth_method"] = json!("client_secret_basic");
        std::fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
        assert!(load_checkout_default_document(root).is_err());
        // Oversized and non-file paths fail closed too.
        std::fs::write(&path, vec![b' '; MAX_DOCUMENT_BYTES + 1]).unwrap();
        assert!(load_checkout_default_document(root).is_err());
        let disguised = dir.path().join("checkout");
        std::fs::create_dir_all(disguised.join(CIMD_CHECKOUT_DOCUMENT_PATH)).unwrap();
        assert!(load_checkout_default_document(&disguised).is_err());
    }

    #[test]
    fn profile_publication_is_idempotent_and_tolerant_of_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        assert!(load_profile_document(profile).is_none());

        let default = CimdDocument::hermes_default();
        let first = publish_profile_document(profile, &default).unwrap();
        assert_eq!(first.location, profile_cimd_path(profile).to_string_lossy());
        let path = profile_cimd_path(profile);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            serde_json::to_vec(&default).unwrap()
        );
        assert_eq!(load_profile_document(profile).unwrap(), default);
        // Identical publication returns the same receipt without rewriting the file.
        let second = publish_profile_document(profile, &default).unwrap();
        assert_eq!(first, second);

        // Corrupt or invalid saved documents are ignored (caller falls back to default).
        std::fs::write(&path, b"not-json").unwrap();
        assert!(load_profile_document(profile).is_none());
        std::fs::write(&path, b"{}").unwrap();
        assert!(load_profile_document(profile).is_none());
        // Publishing rejects invalid documents without touching the saved file.
        let invalid = CimdDocument {
            client_id: "http://bad".to_owned(),
            ..default.clone()
        };
        assert!(publish_profile_document(profile, &invalid).is_err());
    }

    #[test]
    fn self_hosted_config_publication_matches_login_eligibility() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        let custom_url = "https://mcp.example.test/oauth/client-metadata.json";
        let oauth = OAuthConfig {
            client_metadata_url: Some(custom_url.to_owned()),
            ..OAuthConfig::default()
        };
        let receipt = publish_profile_document_for_config(profile, &oauth)
            .unwrap()
            .expect("self-hosted config should publish");
        assert!(receipt.bytes > 0);
        let saved = load_profile_document(profile).unwrap();
        assert_eq!(saved.client_id, custom_url);
        assert_eq!(saved.redirect_uris.len(), 10);
        saved.validate_for_config(&oauth).unwrap();

        // Disabled, pinned identity/secret/redirect, malformed URL or wrong host publish nothing.
        let disabled = OAuthConfig {
            cimd: Some(false),
            ..oauth.clone()
        };
        assert_eq!(
            publish_profile_document_for_config(profile, &disabled).unwrap(),
            None
        );
        for pinned in [
            OAuthConfig {
                client_id: Some("pinned".to_owned()),
                ..oauth.clone()
            },
            OAuthConfig {
                client_secret: Some("secret".to_owned()),
                ..oauth.clone()
            },
            OAuthConfig {
                client_name: Some("Custom".to_owned()),
                ..oauth.clone()
            },
            OAuthConfig {
                redirect_uri: Some("http://127.0.0.1:27890/callback".to_owned()),
                ..oauth.clone()
            },
            OAuthConfig {
                redirect_port: Some(27890),
                ..oauth.clone()
            },
            OAuthConfig {
                redirect_host: Some("example.test".to_owned()),
                ..oauth.clone()
            },
            OAuthConfig {
                client_metadata_url: Some("http://insecure.test/doc.json".to_owned()),
                ..oauth.clone()
            },
        ] {
            assert_eq!(
                publish_profile_document_for_config(profile, &pinned).unwrap(),
                None
            );
        }
        // Default config publishes the canonical Hermes document.
        let default = publish_profile_document_for_config(profile, &OAuthConfig::default())
            .unwrap()
            .unwrap();
        assert!(default.bytes > 0);
        assert_eq!(
            load_profile_document(profile).unwrap(),
            CimdDocument::hermes_default()
        );
        // `for_self_hosted` rejects a config whose metadata URL differs from the document.
        let conflicting = OAuthConfig {
            client_metadata_url: Some(
                "https://other.example.test/oauth/client-metadata.json".to_owned(),
            ),
            ..OAuthConfig::default()
        };
        assert!(CimdDocument::for_self_hosted(custom_url, &conflicting).is_err());
    }
}

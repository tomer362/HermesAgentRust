//! Signed R2 transport seam and AWS SigV4 primitives (`scripts/releases/r2.py` bounded).
//!
//! All signing, canonicalization, header construction and retry policy are pure/deterministic;
//! the actual HTTP exchange goes through an injectable [`HttpTransport`] seam so tests and hosts
//! never open sockets. The live client is not wired into `hermes release` uploads yet.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fmt;

use sha2::{Digest, Sha256};

pub const REGION: &str = "auto";
pub const SERVICE: &str = "s3";
pub const EMPTY_SHA: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
pub const RETRYABLE_STATUSES: [u16; 4] = [500, 502, 503, 504];

/// Upstream `scripts/release-content-types.json` table (ordered extension/name checks).
pub const CONTENT_TYPES: [(&str, &str); 11] = [
    (".appinstaller", "application/appinstaller"),
    (".html", "text/html; charset=utf-8"),
    (".msixbundle", "application/msixbundle"),
    (".msix", "application/msix"),
    (".deb", "application/vnd.debian.binary-package"),
    (".gz", "application/gzip"),
    (".asc", "text/plain"),
    ("release.gpg", "application/pgp-signature"),
    ("inrelease", "text/plain"),
    ("release", "text/plain"),
    ("packages", "text/plain"),
];

pub fn content_type_for(filename: &str) -> Option<&'static str> {
    let lower = filename.to_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    for (key, mime) in CONTENT_TYPES {
        if key.contains('.') {
            if lower.ends_with(key) {
                return Some(mime);
            }
        } else if base == key {
            return Some(mime);
        }
    }
    None
}

fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
}

/// RFC3986 encode: everything except unreserved `[A-Za-z0-9-_.~]` (UTF-8 bytes, uppercase hex).
pub fn rfc3986_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if is_unreserved(*byte) {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Canonical query string: params sorted by encoded key then encoded value.
pub fn canonical_query(params: &BTreeMap<String, String>) -> String {
    let mut pairs: Vec<(String, String)> = params
        .iter()
        .map(|(key, value)| (rfc3986_encode(key), rfc3986_encode(value)))
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn header_value<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Canonical request for one S3-style request. Header names are lowercased and sorted; values
/// are read case-insensitively and whitespace-collapsed.
pub fn canonical_request(
    method: &str,
    path: &str,
    query: &str,
    headers: &BTreeMap<String, String>,
    payload_hash: &str,
) -> String {
    let mut names: Vec<String> = headers.keys().map(|key| key.to_ascii_lowercase()).collect();
    names.sort();
    let canonical_headers = names
        .iter()
        .map(|name| {
            let value = header_value(headers, name)
                .map(|value| collapse_whitespace(value.trim()))
                .unwrap_or_default();
            format!("{name}:{value}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    [
        method.to_owned(),
        path.to_owned(),
        query.to_owned(),
        canonical_headers,
        String::new(),
        names.join(";"),
        payload_hash.to_owned(),
    ]
    .join("\n")
}

pub fn string_to_sign(canonical: &str, date: &str, scope: &str) -> String {
    let sts_hash = hex::encode(Sha256::digest(canonical.as_bytes()));
    ["AWS4-HMAC-SHA256", date, scope, &sts_hash].join("\n")
}

pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36u8; 64];
    let mut outer_pad = [0x5cu8; 64];
    for index in 0..64 {
        inner_pad[index] ^= block[index];
        outer_pad[index] ^= block[index];
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(message);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_hash);
    let digest = outer.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub fn signature(
    sts_text: &str,
    secret_key: &str,
    date: &str,
    region: &str,
    service: &str,
) -> String {
    let k_date = hmac_sha256(format!("AWS4{secret_key}").as_bytes(), date.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    hex::encode(hmac_sha256(&k_signing, sts_text.as_bytes()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct R2Credentials {
    pub access_key_id: String,
    pub secret_key: String,
}

/// Full AWS4-HMAC-SHA256 Authorization header value for one request.
#[allow(clippy::too_many_arguments)]
pub fn auth_header(
    method: &str,
    host: &str,
    path: &str,
    query: &str,
    headers: &BTreeMap<String, String>,
    payload_hash: &str,
    creds: &R2Credentials,
    now: &str,
    region: &str,
    service: &str,
) -> String {
    let date = &now[..now.len().min(8)];
    let canonical = canonical_request(method, path, query, headers, payload_hash);
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let sts = string_to_sign(&canonical, now, &scope);
    let sig = signature(&sts, &creds.secret_key, date, region, service);
    let mut names: Vec<String> = headers.keys().map(|key| key.to_ascii_lowercase()).collect();
    names.sort();
    let _ = host;
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={}, Signature={sig}",
        creds.access_key_id,
        names.join(";")
    )
}

pub fn s3_endpoint(account_id: &str) -> String {
    format!("https://{account_id}.r2.cloudflarestorage.com")
}

/// Encode an object key into the URI path, segment by segment.
pub fn encode_key_path(key: &str) -> String {
    key.split('/')
        .map(rfc3986_encode)
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct R2Response {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl R2Response {
    pub fn new(status: u16, headers: Vec<(String, String)>, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: headers
                .into_iter()
                .map(|(key, value)| (key.to_lowercase(), value))
                .collect(),
            body,
        }
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_lowercase()).map(String::as_str)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct R2RequestError {
    pub method: String,
    pub path: String,
    pub status: u16,
    pub body: String,
}

impl fmt::Display for R2RequestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "R2 {} {} -> {}",
            self.method, self.path, self.status
        )?;
        if !self.body.is_empty() {
            write!(
                formatter,
                ": {}",
                self.body.chars().take(300).collect::<String>()
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for R2RequestError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// Injectable HTTP transport seam (no sockets in tests).
pub trait HttpTransport: Send + Sync {
    fn send(&self, request: &HttpRequest) -> std::result::Result<R2Response, String>;
}

/// Injectable retry wait seam so tests never sleep.
pub trait R2Sleeper: Send + Sync {
    fn sleep(&self, seconds: f64);
}

#[derive(Clone, Debug, Default)]
pub struct NoopSleeper;

impl R2Sleeper for NoopSleeper {
    fn sleep(&self, _seconds: f64) {}
}

#[derive(Clone, Debug, Default)]
pub struct ThreadSleeper;

impl R2Sleeper for ThreadSleeper {
    fn sleep(&self, seconds: f64) {
        if seconds > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedUrl {
    netloc: String,
    path: String,
    query: String,
}

fn parse_url(url: &str) -> std::result::Result<ParsedUrl, String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("invalid URL: {url}"))?;
    if scheme != "https" && scheme != "http" {
        return Err(format!("invalid URL scheme: {scheme}"));
    }
    let (authority, path_query) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err("URL is missing a host".to_owned());
    }
    let (path, query) = match path_query.split_once('?') {
        Some((path, query)) => (path, query),
        None => (path_query, ""),
    };
    Ok(ParsedUrl {
        netloc: authority.to_owned(),
        path: if path.is_empty() { "/" } else { path }.to_owned(),
        query: query.to_owned(),
    })
}

/// Build signed headers for one R2/S3 request (`r2.r2_headers`).
#[allow(clippy::too_many_arguments)]
pub fn r2_headers(
    method: &str,
    host: &str,
    path: &str,
    query: &str,
    body_hash: &str,
    now: &str,
    creds: &R2Credentials,
    content_type: Option<&str>,
    content_length: Option<u64>,
    extra_headers: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("host".to_owned(), host.to_owned());
    headers.insert("x-amz-date".to_owned(), now.to_owned());
    headers.insert("x-amz-content-sha256".to_owned(), body_hash.to_owned());
    if let Some(content_type) = content_type {
        headers.insert("Content-Type".to_owned(), content_type.to_owned());
    }
    if let Some(length) = content_length {
        headers.insert("Content-Length".to_owned(), length.to_string());
    }
    if let Some(extra) = extra_headers {
        for (key, value) in extra {
            headers.insert(key.clone(), value.clone());
        }
    }
    let auth = auth_header(
        method, host, path, query, &headers, body_hash, creds, now, REGION, SERVICE,
    );
    headers.insert("authorization".to_owned(), auth);
    headers
}

#[derive(Clone, Debug)]
pub struct SignedRequestOptions<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub body: &'a [u8],
    pub body_hash: &'a str,
    pub content_length: Option<u64>,
    pub creds: &'a R2Credentials,
    pub now: &'a str,
    pub content_type: Option<&'a str>,
    pub extra_headers: Option<&'a BTreeMap<String, String>>,
    pub tries: usize,
}

/// Signed request with retries over an injectable transport (`r2.signed_request`).
pub fn signed_request(
    transport: &dyn HttpTransport,
    sleeper: &dyn R2Sleeper,
    options: &SignedRequestOptions<'_>,
) -> std::result::Result<R2Response, R2RequestError> {
    let parsed = parse_url(options.url).map_err(|message| R2RequestError {
        method: options.method.to_owned(),
        path: options.url.to_owned(),
        status: 0,
        body: message,
    })?;
    let tries = options.tries.max(1);
    let mut last: Option<R2Response> = None;
    for attempt in 1..=tries {
        let headers = r2_headers(
            options.method,
            &parsed.netloc,
            &parsed.path,
            &parsed.query,
            options.body_hash,
            options.now,
            options.creds,
            options.content_type,
            options.content_length,
            options.extra_headers,
        );
        let path_with_query = if parsed.query.is_empty() {
            parsed.path.clone()
        } else {
            format!("{}?{}", parsed.path, parsed.query)
        };
        let request = HttpRequest {
            method: options.method.to_owned(),
            url: format!(
                "{}://{}{}",
                options.url.split_once("://").map_or("https", |(s, _)| s),
                parsed.netloc,
                path_with_query
            ),
            headers,
            body: options.body.to_vec(),
        };
        match transport.send(&request) {
            Ok(response) if (200..300).contains(&response.status) => return Ok(response),
            Ok(response) => {
                if RETRYABLE_STATUSES.contains(&response.status) && attempt < tries {
                    sleeper.sleep(1.0 * attempt as f64);
                    last = Some(response);
                    continue;
                }
                return Err(R2RequestError {
                    method: options.method.to_owned(),
                    path: parsed.path,
                    status: response.status,
                    body: response.text(),
                });
            }
            Err(error) => {
                if attempt >= tries {
                    return Err(R2RequestError {
                        method: options.method.to_owned(),
                        path: parsed.path,
                        status: 0,
                        body: error,
                    });
                }
                sleeper.sleep(attempt as f64);
            }
        }
    }
    let response = last.expect("at least one response recorded on retryable failure");
    Err(R2RequestError {
        method: options.method.to_owned(),
        path: parsed.path,
        status: response.status,
        body: response.text(),
    })
}

/// Client wired to an injectable transport and sleeper for deterministic object requests.
pub struct R2Client {
    pub creds: R2Credentials,
    pub endpoint: String,
    pub bucket: String,
    pub transport: std::sync::Arc<dyn HttpTransport>,
    pub sleeper: std::sync::Arc<dyn R2Sleeper>,
}

impl R2Client {
    pub fn new(
        creds: R2Credentials,
        account_id: &str,
        bucket: &str,
        transport: std::sync::Arc<dyn HttpTransport>,
        sleeper: std::sync::Arc<dyn R2Sleeper>,
    ) -> Self {
        Self {
            creds,
            endpoint: s3_endpoint(account_id),
            bucket: bucket.to_owned(),
            transport,
            sleeper,
        }
    }

    pub fn object_url(&self, key: &str) -> String {
        format!(
            "{}/{}/{}",
            self.endpoint.trim_end_matches('/'),
            self.bucket,
            encode_key_path(key)
        )
    }

    /// Perform one signed object request with retries.
    #[allow(clippy::too_many_arguments)]
    pub fn object_request(
        &self,
        method: &str,
        key: &str,
        now: &str,
        body: &[u8],
        content_type: Option<&str>,
        extra_headers: Option<&BTreeMap<String, String>>,
        tries: usize,
    ) -> std::result::Result<R2Response, R2RequestError> {
        let body_hash = hex::encode(Sha256::digest(body));
        let url = self.object_url(key);
        let options = SignedRequestOptions {
            method,
            url: &url,
            body,
            body_hash: &body_hash,
            content_length: None,
            creds: &self.creds,
            now,
            content_type,
            extra_headers,
            tries,
        };
        signed_request(self.transport.as_ref(), self.sleeper.as_ref(), &options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct ScriptedTransport {
        responses: Mutex<Vec<std::result::Result<R2Response, String>>>,
        seen: Mutex<Vec<HttpRequest>>,
    }

    impl ScriptedTransport {
        fn new(responses: Vec<std::result::Result<R2Response, String>>) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().rev().collect()),
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl HttpTransport for ScriptedTransport {
        fn send(&self, request: &HttpRequest) -> std::result::Result<R2Response, String> {
            self.seen.lock().unwrap().push(request.clone());
            self.responses
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| Ok(R2Response::new(200, Vec::new(), Vec::new())))
        }
    }

    #[derive(Default)]
    struct SleepRecorder(Mutex<Vec<f64>>);

    impl R2Sleeper for SleepRecorder {
        fn sleep(&self, seconds: f64) {
            self.0.lock().unwrap().push(seconds);
        }
    }

    fn credentials() -> R2Credentials {
        R2Credentials {
            access_key_id: "AKIDEXAMPLE".to_owned(),
            secret_key: "secret-example".to_owned(),
        }
    }

    #[test]
    fn content_types_and_encoding_match_upstream_table() {
        assert_eq!(content_type_for("foo/release-candidates.json"), None);
        assert_eq!(content_type_for("x/Hermes.msix"), Some("application/msix"));
        assert_eq!(
            content_type_for("releases/x/latest.appinstaller"),
            Some("application/appinstaller")
        );
        assert_eq!(
            content_type_for("x/release.gpg"),
            Some("application/pgp-signature")
        );
        assert_eq!(content_type_for("x/INRELEASE"), Some("text/plain"));
        assert_eq!(rfc3986_encode("a b/é+z~"), "a%20b%2F%C3%A9%2Bz~");
        assert_eq!(encode_key_path("a b/c+d.json"), "a%20b/c%2Bd.json");
        let query = BTreeMap::from([
            ("prefix".to_owned(), "releases/channel-builds/".to_owned()),
            ("max-keys".to_owned(), "1000".to_owned()),
            ("list-type".to_owned(), "2".to_owned()),
        ]);
        assert_eq!(
            canonical_query(&query),
            "list-type=2&max-keys=1000&prefix=releases%2Fchannel-builds%2F"
        );
        assert_eq!(s3_endpoint("acct"), "https://acct.r2.cloudflarestorage.com");
    }

    #[test]
    fn sigv4_pins_upstream_vectors() {
        assert_eq!(EMPTY_SHA.len(), 64);
        let mut headers = BTreeMap::new();
        headers.insert(
            "host".to_owned(),
            "acct.r2.cloudflarestorage.com".to_owned(),
        );
        headers.insert("x-amz-date".to_owned(), "20260101T120000Z".to_owned());
        headers.insert("x-amz-content-sha256".to_owned(), EMPTY_SHA.to_owned());
        headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        assert_eq!(
            canonical_request(
                "GET",
                "/bucket/a/b.json",
                "list-type=2&prefix=x",
                &headers,
                EMPTY_SHA
            ),
            "GET\n/bucket/a/b.json\nlist-type=2&prefix=x\ncontent-type:application/json\nhost:acct.r2.cloudflarestorage.com\nx-amz-content-sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\nx-amz-date:20260101T120000Z\n\ncontent-type;host;x-amz-content-sha256;x-amz-date\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut auth_headers = BTreeMap::new();
        auth_headers.insert(
            "host".to_owned(),
            "acct.r2.cloudflarestorage.com".to_owned(),
        );
        auth_headers.insert("x-amz-date".to_owned(), "20260101T120000Z".to_owned());
        auth_headers.insert("x-amz-content-sha256".to_owned(), EMPTY_SHA.to_owned());
        assert_eq!(
            auth_header(
                "GET",
                "acct.r2.cloudflarestorage.com",
                "/bucket/a/b.json",
                "",
                &auth_headers,
                EMPTY_SHA,
                &credentials(),
                "20260101T120000Z",
                REGION,
                SERVICE
            ),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20260101/auto/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=a7626e59b8b4ac5b06bebe33924e54753841434ea3741036cbc30dfd766aee09"
        );
        let extra = BTreeMap::from([("If-None-Match".to_owned(), "*".to_owned())]);
        let headers = r2_headers(
            "PUT",
            "acct.r2.cloudflarestorage.com",
            "/bucket/key%20x.json",
            "",
            "abc123",
            "20260101T120000Z",
            &credentials(),
            Some("application/json"),
            Some(7),
            Some(&extra),
        );
        assert_eq!(headers["Content-Type"], "application/json");
        assert_eq!(headers["Content-Length"], "7");
        assert_eq!(headers["If-None-Match"], "*");
        assert!(headers["authorization"].ends_with(
            "SignedHeaders=content-length;content-type;host;if-none-match;x-amz-content-sha256;x-amz-date, Signature=b5a719e1b46e6ab2a7e1d820fc82680f385e1c34022df6822bb427e8e5c7b0c6"
        ));
    }

    #[test]
    fn signed_request_builds_request_retries_and_surfaces_errors() {
        let transport = ScriptedTransport::new(vec![
            Ok(R2Response::new(503, Vec::new(), b"busy".to_vec())),
            Err("connection reset".to_owned()),
            Ok(R2Response::new(
                200,
                vec![("ETag".to_owned(), "\"abc\"".to_owned())],
                b"hello".to_vec(),
            )),
        ]);
        let sleeper = SleepRecorder::default();
        let body = b"payload";
        let response = signed_request(
            &transport,
            &sleeper,
            &SignedRequestOptions {
                method: "PUT",
                url: "https://acct.r2.cloudflarestorage.com/bucket/a%20b.json?x=1",
                body,
                body_hash: "hash",
                content_length: Some(body.len() as u64),
                creds: &credentials(),
                now: "20260101T120000Z",
                content_type: Some("application/json"),
                extra_headers: None,
                tries: 3,
            },
        )
        .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.text(), "hello");
        assert_eq!(response.header("etag"), Some("\"abc\""));
        assert_eq!(sleeper.0.lock().unwrap().as_slice(), &[1.0, 2.0]);
        let seen = transport.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert_eq!(
            seen[0].url,
            "https://acct.r2.cloudflarestorage.com/bucket/a%20b.json?x=1"
        );
        assert_eq!(seen[0].method, "PUT");
        assert_eq!(seen[0].body, body);
        assert_eq!(seen[0].headers["Content-Length"], "7");
        assert!(
            seen[0].headers["authorization"].starts_with(
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20260101/auto/s3/aws4_request"
            )
        );
        drop(seen);

        // Non-retryable 403 returns immediately without sleeping.
        let denied = ScriptedTransport::new(vec![Ok(R2Response::new(
            403,
            Vec::new(),
            b"denied".to_vec(),
        ))]);
        let sleeper = SleepRecorder::default();
        let error = signed_request(
            &denied,
            &sleeper,
            &SignedRequestOptions {
                method: "GET",
                url: "https://acct.r2.cloudflarestorage.com/bucket/a.json",
                body: &[],
                body_hash: EMPTY_SHA,
                content_length: Some(0),
                creds: &credentials(),
                now: "20260101T120000Z",
                content_type: None,
                extra_headers: None,
                tries: 3,
            },
        )
        .unwrap_err();
        assert_eq!(error.status, 403);
        assert_eq!(error.path, "/bucket/a.json");
        assert_eq!(error.body, "denied");
        assert!(
            error
                .to_string()
                .contains("R2 GET /bucket/a.json -> 403: denied")
        );
        assert!(sleeper.0.lock().unwrap().is_empty());
        assert_eq!(denied.seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn r2_client_object_requests_use_encoded_keys_and_transport() {
        let transport = std::sync::Arc::new(ScriptedTransport::new(vec![Ok(R2Response::new(
            200,
            Vec::new(),
            b"{}".to_vec(),
        ))]));
        let sleeper = std::sync::Arc::new(NoopSleeper);
        let client = R2Client::new(credentials(), "acct", "bucket", transport.clone(), sleeper);
        assert_eq!(
            client.object_url("releases/channels/my channel.json"),
            "https://acct.r2.cloudflarestorage.com/bucket/releases/channels/my%20channel.json"
        );
        client
            .object_request(
                "GET",
                "releases/channels/stable.json",
                "20260101T120000Z",
                &[],
                None,
                None,
                1,
            )
            .unwrap();
        let seen = transport.seen.lock().unwrap();
        assert_eq!(
            seen[0].url,
            "https://acct.r2.cloudflarestorage.com/bucket/releases/channels/stable.json"
        );
        assert_eq!(seen[0].headers["x-amz-content-sha256"], EMPTY_SHA);
    }
}

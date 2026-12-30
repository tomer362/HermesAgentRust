//! Injectable, SSRF-guarded HTTP seam for the Skills Hub adapters.
//!
//! Adapters never call a network client directly: they go through [`HubClient`], which wraps a
//! pluggable [`HttpClient`] (tests inject a fake or a loopback fixture), re-checks every redirect
//! hop with the web URL safety policy, strips credential headers on cross-origin hops, and caps
//! redirect depth. The default [`ReqwestHttp`] is synchronous (spawned off any async runtime) so
//! the CLI can keep its hub calls synchronous.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use serde_json::Value;

pub const MAX_SKILL_FETCH_REDIRECTS: usize = 5;
pub const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 20;
const CREDENTIAL_HEADERS: [&str; 3] = ["authorization", "proxy-authorization", "cookie"];
const REDIRECT_STATUS_CODES: [u16; 5] = [301, 302, 303, 307, 308];

#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub url: String,
    pub headers: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .or_else(|| {
                self.headers
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value)
            })
            .map(String::as_str)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

/// One raw GET/JSON-POST/PUT request; implementors do not follow redirects or apply URL policy.
pub trait HttpClient: Send + Sync {
    fn get(&self, request: &HttpRequest) -> Result<HttpResponse, String>;

    /// Raw POST with an explicit body. Implementors that do not support POST keep the default
    /// `Err`; the default network client and fake test clients can override it.
    fn post(&self, request: &HttpRequest, body: &[u8]) -> Result<HttpResponse, String> {
        let _ = (request, body);
        Err("HTTP POST not supported by this client".to_owned())
    }

    /// Raw PUT with an explicit body (Skills Hub publish uploads). Default keeps unsupported
    /// clients explicit rather than silently turning a PUT into a POST.
    fn put(&self, request: &HttpRequest, body: &[u8]) -> Result<HttpResponse, String> {
        let _ = (request, body);
        Err("HTTP PUT not supported by this client".to_owned())
    }
}

/// Default real network client using blocking reqwest off a dedicated thread. Never used by
/// tests (fixtures inject a fake or loopback [`HttpClient`] and point adapters at their server).
pub struct ReqwestHttp {
    pub timeout: Duration,
}

impl Default for ReqwestHttp {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(DEFAULT_HTTP_TIMEOUT_SECS),
        }
    }
}

impl ReqwestHttp {
    fn send(
        &self,
        method: reqwest::Method,
        request: HttpRequest,
        body: Option<Vec<u8>>,
    ) -> Result<HttpResponse, String> {
        let timeout = self.timeout;
        std::thread::spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|error| error.to_string())?;
            let mut builder = match body {
                Some(body) => client.request(method, &request.url).body(body),
                None => client.request(method, &request.url),
            };
            for (name, value) in &request.headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            let response = builder.send().map_err(|error| error.to_string())?;
            let status = response.status().as_u16();
            let mut headers = BTreeMap::new();
            for (name, value) in response.headers() {
                if let Ok(text) = value.to_str() {
                    headers.insert(name.as_str().to_ascii_lowercase(), text.to_owned());
                }
            }
            let body = response
                .bytes()
                .map_err(|error| error.to_string())?
                .to_vec();
            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        })
        .join()
        .unwrap_or_else(|_| Err("HTTP worker panicked".to_owned()))
    }
}

impl HttpClient for ReqwestHttp {
    fn get(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        self.send(reqwest::Method::GET, request.clone(), None)
    }

    fn post(&self, request: &HttpRequest, body: &[u8]) -> Result<HttpResponse, String> {
        self.send(reqwest::Method::POST, request.clone(), Some(body.to_vec()))
    }

    fn put(&self, request: &HttpRequest, body: &[u8]) -> Result<HttpResponse, String> {
        self.send(reqwest::Method::PUT, request.clone(), Some(body.to_vec()))
    }
}

fn same_origin(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (Url::parse(a), Url::parse(b)) else {
        return false;
    };
    (a.scheme(), a.host_str(), a.port_or_known_default())
        == (b.scheme(), b.host_str(), b.port_or_known_default())
}

fn url_allowed(url: &str, allow_private: bool) -> bool {
    let url = url.to_owned();
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return false;
        };
        runtime.block_on(crate::web::safety::is_safe_url(&url, allow_private, &[]))
    })
    .join()
    .unwrap_or(false)
}

/// Guarded Skills Hub client used by every remote adapter.
#[derive(Clone)]
pub struct HubClient {
    inner: Arc<dyn HttpClient>,
    allow_private: bool,
    max_redirects: usize,
}

impl HubClient {
    pub fn new(inner: Arc<dyn HttpClient>) -> Self {
        Self {
            inner,
            allow_private: false,
            max_redirects: MAX_SKILL_FETCH_REDIRECTS,
        }
    }

    pub fn default_network() -> Self {
        Self::new(Arc::new(ReqwestHttp::default()))
    }

    #[must_use]
    pub fn with_allow_private(mut self, allow_private: bool) -> Self {
        self.allow_private = allow_private;
        self
    }

    #[must_use]
    pub fn with_max_redirects(mut self, max_redirects: usize) -> Self {
        self.max_redirects = max_redirects;
        self
    }

    /// GET with every redirect hop re-checked against URL safety and a bounded hop count.
    /// Credentials stay on the origin: a cross-origin redirect gets the plain headers only.
    pub fn get(&self, url: &str, headers: &BTreeMap<String, String>) -> Option<HttpResponse> {
        let origin_url = url.to_owned();
        let mut current_url = url.trim().to_owned();
        let mut current_headers = headers.clone();
        for hop in 0..=self.max_redirects {
            if !url_allowed(&current_url, self.allow_private) {
                return None;
            }
            let request = HttpRequest {
                url: current_url.clone(),
                headers: if hop == 0 {
                    current_headers.clone()
                } else {
                    let base = headers.clone();
                    if same_origin(&origin_url, &current_url) {
                        base
                    } else {
                        base.into_iter()
                            .filter(|(key, _)| {
                                !CREDENTIAL_HEADERS.contains(&key.to_ascii_lowercase().as_str())
                            })
                            .collect()
                    }
                },
            };
            let response = self.inner.get(&request).ok()?;
            if !REDIRECT_STATUS_CODES.contains(&response.status) {
                return Some(response);
            }
            let location = response.header("location")?;
            let base = Url::parse(&current_url).ok()?;
            let joined = base.join(location).ok()?;
            if !matches!(joined.scheme(), "http" | "https") {
                return None;
            }
            current_url = joined.to_string();
            current_headers.clear();
        }
        None
    }

    /// POST a bounded JSON/empty body with the same URL safety gate as GET. Redirects are not
    /// followed (GitHub App installation-token exchange answers directly with 201).
    pub fn post(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &[u8],
    ) -> Option<HttpResponse> {
        let url = url.trim().to_owned();
        if !url_allowed(&url, self.allow_private) {
            return None;
        }
        let request = HttpRequest {
            url,
            headers: headers.clone(),
        };
        self.inner.post(&request, body).ok()
    }

    /// PUT a bounded JSON body with the same URL safety gate as GET (publish contents uploads).
    pub fn put(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &[u8],
    ) -> Option<HttpResponse> {
        let url = url.trim().to_owned();
        if !url_allowed(&url, self.allow_private) {
            return None;
        }
        let request = HttpRequest {
            url,
            headers: headers.clone(),
        };
        self.inner.put(&request, body).ok()
    }

    pub fn get_text(&self, url: &str, headers: &BTreeMap<String, String>) -> Option<String> {
        let response = self.get(url, headers)?;
        (response.status == 200).then(|| response.text())
    }

    pub fn get_bytes(&self, url: &str, headers: &BTreeMap<String, String>) -> Option<Vec<u8>> {
        let response = self.get(url, headers)?;
        (response.status == 200).then_some(response.body)
    }

    pub fn get_json(&self, url: &str, headers: &BTreeMap<String, String>) -> Option<Value> {
        let response = self.get(url, headers)?;
        if response.status != 200 {
            return None;
        }
        response.json()
    }

    pub fn json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        query: &[(&str, &str)],
    ) -> Option<Value> {
        let url = with_query(url, query)?;
        self.get_json(&url, headers)
    }

    pub fn text(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        query: &[(&str, &str)],
    ) -> Option<String> {
        let url = with_query(url, query)?;
        self.get_text(&url, headers)
    }
}

pub fn with_query(url: &str, query: &[(&str, &str)]) -> Option<String> {
    let mut parsed = Url::parse(url).ok()?;
    if !query.is_empty() {
        let mut pairs = parsed.query_pairs_mut();
        for (key, value) in query {
            pairs.append_pair(key, value);
        }
    }
    Some(parsed.to_string())
}

/// Percent-encode a bundle-relative path for a URL, keeping `/` separators.
pub fn encode_path(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        let ch = byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '/' | '-' | '_' | '.' | '~') {
            out.push(ch);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

/// Default header map with an optional bearer/token authorization header.
pub fn auth_headers(token: Option<&str>, accept: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("Accept".to_owned(), accept.to_owned());
    if let Some(token) = token.filter(|token| !token.is_empty()) {
        headers.insert("Authorization".to_owned(), format!("token {token}"));
    }
    headers
}

/// Parse a `Retry-After` header (numeric seconds or HTTP-date, RFC 7231) into seconds clamped at
/// zero (`agent/retry_utils.py::parse_retry_after_seconds`). `None` when absent/unparseable.
pub fn parse_retry_after_seconds(headers: &BTreeMap<String, String>) -> Option<f64> {
    let raw = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .map(|(_, value)| value.trim())?;
    if raw.is_empty() {
        return None;
    }
    if let Ok(seconds) = raw.parse::<f64>() {
        return seconds.is_finite().then_some(seconds.max(0.0));
    }
    let when = chrono::DateTime::parse_from_rfc2822(raw)
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(raw, "%a, %d %b %Y %H:%M:%S GMT")
                .map(|naive| naive.and_utc().fixed_offset())
        })
        .ok()?;
    let delta = when.with_timezone(&chrono::Utc) - chrono::Utc::now();
    Some((delta.num_milliseconds() as f64 / 1000.0).max(0.0))
}

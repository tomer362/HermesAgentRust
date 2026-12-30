//! Bounded endpoint verification probes shared by the interactive model picker, the picker's
//! named-custom discovery and the CLI status report.
//!
//! Mirrors the reachable subset of upstream `hermes_cli/models.py::probe_api_models` (base URL
//! plus its `/v1` alternate, bearer or Anthropic `x-api-key` headers, `data[].id` parsing) and
//! `hermes_cli/models_local.py::probe_lmstudio_models` (`/api/v1/models`, embedding rows
//! filtered, 401/403 classified as auth rejection). Every network call goes through the
//! injectable [`EndpointProbeRunner`] seam with a bounded timeout and capped response body, so
//! tests drive both a scripted fake runner and loopback servers without sleeps.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::live_catalog::parse_models_payload;

pub const DEFAULT_PROBE_TIMEOUT_SECONDS: f64 = 5.0;
pub const DEFAULT_LMSTUDIO_TIMEOUT_SECONDS: f64 = 1.5;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// One bounded HTTP response returned by an [`EndpointProbeRunner`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EndpointHttpResponse {
    pub status: u16,
    pub body: String,
}

/// Injectable transport for endpoint verification. Production uses [`HttpEndpointProbeRunner`].
#[async_trait]
pub trait EndpointProbeRunner: Send + Sync {
    async fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout_seconds: f64,
    ) -> Result<EndpointHttpResponse, String>;
}

/// Production HTTP runner: one bounded `reqwest` GET without redirects (a credential header must
/// never follow a redirect to another host) and a capped body.
#[derive(Clone, Copy, Debug, Default)]
pub struct HttpEndpointProbeRunner;

#[async_trait]
impl EndpointProbeRunner for HttpEndpointProbeRunner {
    async fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout_seconds: f64,
    ) -> Result<EndpointHttpResponse, String> {
        let seconds = if timeout_seconds.is_finite() && timeout_seconds > 0.0 {
            timeout_seconds
        } else {
            DEFAULT_PROBE_TIMEOUT_SECONDS
        };
        let timeout = Duration::from_secs_f64(seconds);
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.to_string())?;
        let mut request = client.get(url);
        let mut has_accept = false;
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("accept") {
                has_accept = true;
            }
            request = request.header(name, value);
        }
        if !has_accept {
            request = request.header("Accept", "application/json");
        }
        let response = request.send().await.map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let mut response = response;
        let mut body = Vec::new();
        while body.len() < MAX_RESPONSE_BYTES {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let room = MAX_RESPONSE_BYTES - body.len();
                    body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                }
                Ok(None) => break,
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(EndpointHttpResponse {
            status,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }
}

/// Outcome of probing a custom endpoint's `/models` route (`probe_api_models` result shape).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeModelsResult {
    /// Chat model ids when some candidate answered, else `None`.
    pub models: Option<Vec<String>>,
    /// URL of the successful candidate, or the primary URL that was attempted.
    pub probed_url: Option<String>,
    /// Base URL that answered (or the normalized input when nothing answered).
    pub resolved_base_url: Option<String>,
    /// Alternate base spelling worth suggesting (`base±/v1`).
    pub suggested_base_url: Option<String>,
    /// Whether the answer came from the alternate base spelling rather than the input URL.
    pub used_fallback: bool,
}

impl ProbeModelsResult {
    fn unresolved(normalized: &str, alternate: Option<&str>, probed_url: Option<String>) -> Self {
        let suggested = alternate
            .filter(|alternate| *alternate != normalized)
            .unwrap_or(normalized);
        Self {
            models: None,
            probed_url,
            resolved_base_url: Some(normalized.to_owned()),
            suggested_base_url: (!suggested.is_empty()).then(|| suggested.to_owned()),
            used_fallback: false,
        }
    }
}

fn api_probe_headers(api_key: &str, api_mode: Option<&str>) -> Vec<(String, String)> {
    let mut headers = vec![(
        "User-Agent".to_owned(),
        format!("HermesAgent/{}", env!("CARGO_PKG_VERSION")),
    )];
    let key = api_key.trim();
    if !key.is_empty() {
        if api_mode.map(str::trim) == Some("anthropic_messages") {
            headers.push(("x-api-key".to_owned(), key.to_owned()));
            headers.push(("anthropic-version".to_owned(), "2023-06-01".to_owned()));
        } else {
            headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
        }
    }
    headers
}

/// Probe a custom/OpenAI-compatible endpoint for its `/models` listing.
///
/// The input base URL is tried first, then the alternate spelling (`/v1` stripped when present,
/// appended otherwise). A 2xx JSON answer whose `data`/`models` shape parses to model ids wins;
/// non-2xx statuses, malformed JSON and transport failures fall through to the alternate base.
pub async fn probe_api_models_with(
    runner: &dyn EndpointProbeRunner,
    api_key: &str,
    base_url: &str,
    timeout_seconds: f64,
    api_mode: Option<&str>,
) -> ProbeModelsResult {
    let normalized = base_url.trim().trim_end_matches('/').to_owned();
    if normalized.is_empty() {
        return ProbeModelsResult {
            models: None,
            probed_url: None,
            resolved_base_url: Some(String::new()),
            suggested_base_url: None,
            used_fallback: false,
        };
    }
    let alternate = if let Some(stripped) = normalized.strip_suffix("/v1") {
        stripped.trim_end_matches('/').to_owned()
    } else {
        format!("{normalized}/v1")
    };
    let alternate = (!alternate.is_empty() && alternate != normalized).then_some(alternate);
    let mut candidates = vec![(normalized.as_str(), false)];
    if let Some(alternate) = alternate.as_deref() {
        candidates.push((alternate, true));
    }
    let headers = api_probe_headers(api_key, api_mode);
    let mut first_url = None;
    for (candidate, used_fallback) in candidates {
        let url = format!("{}/models", candidate.trim_end_matches('/'));
        if first_url.is_none() {
            first_url = Some(url.clone());
        }
        let Ok(response) = runner.get(&url, &headers, timeout_seconds.max(0.1)).await else {
            continue;
        };
        if !(200..300).contains(&response.status) {
            continue;
        }
        let Ok(payload) = serde_json::from_str::<Value>(&response.body) else {
            continue;
        };
        let models = parse_models_payload(&payload);
        let suggested = alternate
            .as_deref()
            .filter(|value| *value != candidate)
            .unwrap_or(&normalized);
        return ProbeModelsResult {
            models: Some(models),
            probed_url: Some(url),
            resolved_base_url: Some(candidate.trim_end_matches('/').to_owned()),
            suggested_base_url: (!suggested.is_empty()).then(|| suggested.to_owned()),
            used_fallback,
        };
    }
    ProbeModelsResult::unresolved(&normalized, alternate.as_deref(), first_url)
}

/// Convenience production wrapper using [`HttpEndpointProbeRunner`].
pub async fn probe_api_models(
    api_key: &str,
    base_url: &str,
    timeout_seconds: f64,
    api_mode: Option<&str>,
) -> ProbeModelsResult {
    probe_api_models_with(
        &HttpEndpointProbeRunner,
        api_key,
        base_url,
        timeout_seconds,
        api_mode,
    )
    .await
}

/// Result of LM Studio's native `/api/v1/models` probe.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LmStudioProbe {
    /// Server answered with a valid payload; chat-capable model keys (may be empty).
    Reachable(Vec<String>),
    /// Network error, non-2xx (other than 401/403), or malformed payload.
    Unreachable,
    /// Server rejected the request with HTTP 401 or 403.
    AuthRejected,
}

/// Strip pasted OpenAI-compatible/native suffixes to reach the LM Studio server root.
pub fn lmstudio_server_root(base_url: &str) -> Option<String> {
    let mut root = base_url.trim().trim_end_matches('/');
    for suffix in ["/api/v1", "/api", "/v1"] {
        if let Some(stripped) = root.strip_suffix(suffix) {
            root = stripped.trim_end_matches('/');
            break;
        }
    }
    (!root.is_empty()).then(|| root.to_owned())
}

/// Parse an LM Studio `/api/v1/models` payload into deduplicated chat-capable model keys,
/// dropping embedding rows; `None` when the payload has no `models` list.
pub fn parse_lmstudio_models_payload(payload: &Value) -> Option<Vec<String>> {
    let raw_models = payload.get("models")?.as_array()?;
    let mut keys = Vec::new();
    for raw in raw_models {
        let Some(object) = raw.as_object() else {
            continue;
        };
        if object
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("embedding"))
        {
            continue;
        }
        let key = object
            .get("key")
            .or_else(|| object.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty());
        if let Some(key) = key
            && !keys.iter().any(|existing: &String| existing == key)
        {
            keys.push(key.to_owned());
        }
    }
    Some(keys)
}

/// Probe LM Studio's `/api/v1/models` endpoint (`probe_lmstudio_models` semantics).
pub async fn probe_lmstudio_models_with(
    runner: &dyn EndpointProbeRunner,
    api_key: &str,
    base_url: &str,
    timeout_seconds: f64,
) -> LmStudioProbe {
    let Some(root) = lmstudio_server_root(base_url) else {
        return LmStudioProbe::Unreachable;
    };
    let url = format!("{root}/api/v1/models");
    let mut headers = vec![(
        "User-Agent".to_owned(),
        format!("HermesAgent/{}", env!("CARGO_PKG_VERSION")),
    )];
    let key = api_key.trim();
    if !key.is_empty() {
        headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
    }
    let Ok(response) = runner.get(&url, &headers, timeout_seconds.max(0.1)).await else {
        return LmStudioProbe::Unreachable;
    };
    if matches!(response.status, 401 | 403) {
        return LmStudioProbe::AuthRejected;
    }
    if !(200..300).contains(&response.status) {
        return LmStudioProbe::Unreachable;
    }
    let Ok(payload) = serde_json::from_str::<Value>(&response.body) else {
        return LmStudioProbe::Unreachable;
    };
    match parse_lmstudio_models_payload(&payload) {
        Some(keys) => LmStudioProbe::Reachable(keys),
        None => LmStudioProbe::Unreachable,
    }
}

/// Convenience production wrapper using [`HttpEndpointProbeRunner`].
pub async fn probe_lmstudio_models(
    api_key: &str,
    base_url: &str,
    timeout_seconds: f64,
) -> LmStudioProbe {
    probe_lmstudio_models_with(&HttpEndpointProbeRunner, api_key, base_url, timeout_seconds).await
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    type RecordedRequest = (String, Vec<(String, String)>);

    #[derive(Default)]
    struct Scripted {
        responses: Vec<Result<EndpointHttpResponse, String>>,
        requests: Mutex<Vec<RecordedRequest>>,
    }

    impl Scripted {
        fn new(responses: Vec<Result<EndpointHttpResponse, String>>) -> Self {
            Self {
                responses,
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl EndpointProbeRunner for Scripted {
        async fn get(
            &self,
            url: &str,
            headers: &[(String, String)],
            _timeout_seconds: f64,
        ) -> Result<EndpointHttpResponse, String> {
            self.requests
                .lock()
                .unwrap()
                .push((url.to_owned(), headers.to_vec()));
            let index = self.requests.lock().unwrap().len() - 1;
            self.responses
                .get(index)
                .cloned()
                .unwrap_or_else(|| Err("no scripted reply".to_owned()))
        }
    }

    fn ok(body: Value) -> Result<EndpointHttpResponse, String> {
        Ok(EndpointHttpResponse {
            status: 200,
            body: body.to_string(),
        })
    }

    fn status(status: u16, body: &str) -> Result<EndpointHttpResponse, String> {
        Ok(EndpointHttpResponse {
            status,
            body: body.to_owned(),
        })
    }

    #[tokio::test]
    async fn probe_api_models_prefers_primary_base_and_sends_bearer_header() {
        let runner = Scripted::new(vec![ok(json!({
            "data": [
                {"id": "llama-3"},
                {"id": "flux-schnell"},
                {"id": "llama-3"}
            ]
        }))]);
        let result = probe_api_models_with(
            &runner,
            "sk-test-secret",
            "http://127.0.0.1:9999/v1/",
            DEFAULT_PROBE_TIMEOUT_SECONDS,
            None,
        )
        .await;
        assert_eq!(result.models, Some(vec!["llama-3".to_owned()]));
        assert!(!result.used_fallback);
        assert_eq!(
            result.probed_url.as_deref(),
            Some("http://127.0.0.1:9999/v1/models")
        );
        assert_eq!(
            result.resolved_base_url.as_deref(),
            Some("http://127.0.0.1:9999/v1")
        );
        assert_eq!(
            result.suggested_base_url.as_deref(),
            Some("http://127.0.0.1:9999")
        );
        let requests = runner.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "http://127.0.0.1:9999/v1/models");
        assert!(
            requests[0].1.iter().any(|(name, value)| {
                name == "Authorization" && value == "Bearer sk-test-secret"
            })
        );
    }

    #[tokio::test]
    async fn probe_api_models_falls_back_to_the_alternate_v1_base() {
        let runner = Scripted::new(vec![
            status(404, "not found"),
            ok(json!({"data": [{"id": "qwen3"}]})),
        ]);
        let result = probe_api_models_with(&runner, "", "http://localhost:11434", 5.0, None).await;
        assert_eq!(result.models, Some(vec!["qwen3".to_owned()]));
        assert!(result.used_fallback);
        assert_eq!(
            result.probed_url.as_deref(),
            Some("http://localhost:11434/v1/models")
        );
        assert_eq!(
            result.resolved_base_url.as_deref(),
            Some("http://localhost:11434/v1")
        );
        assert_eq!(
            result.suggested_base_url.as_deref(),
            Some("http://localhost:11434")
        );
        let requests = runner.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0, "http://localhost:11434/models");
        assert_eq!(requests[1].0, "http://localhost:11434/v1/models");
        assert!(
            !requests[0]
                .1
                .iter()
                .any(|(name, _)| name == "Authorization")
        );
    }

    #[tokio::test]
    async fn probe_api_models_accepts_anthropic_mode_and_reports_unverified_endpoints() {
        let runner = Scripted::new(vec![
            status(401, "{}"),
            Err("connection refused".to_owned()),
        ]);
        let result = probe_api_models_with(
            &runner,
            "sk-ant-key",
            "https://gateway.test/v1",
            5.0,
            Some("anthropic_messages"),
        )
        .await;
        assert_eq!(result.models, None);
        assert!(!result.used_fallback);
        assert_eq!(
            result.probed_url.as_deref(),
            Some("https://gateway.test/v1/models")
        );
        assert_eq!(
            result.resolved_base_url.as_deref(),
            Some("https://gateway.test/v1")
        );
        assert_eq!(
            result.suggested_base_url.as_deref(),
            Some("https://gateway.test")
        );
        let requests = runner.requests();
        assert_eq!(requests.len(), 2);
        for (_, headers) in &requests {
            assert!(
                headers
                    .iter()
                    .any(|(name, value)| { name == "x-api-key" && value == "sk-ant-key" })
            );
            assert!(
                headers
                    .iter()
                    .any(|(name, value)| { name == "anthropic-version" && value == "2023-06-01" })
            );
            assert!(!headers.iter().any(|(name, _)| name == "Authorization"));
        }
    }

    #[tokio::test]
    async fn probe_api_models_rejects_non_json_and_empty_base() {
        let runner = Scripted::new(vec![status(200, "<html>bad gateway</html>")]);
        let result = probe_api_models_with(&runner, "k", "http://example.test", 5.0, None).await;
        assert_eq!(result.models, None);
        assert_eq!(
            result.probed_url.as_deref(),
            Some("http://example.test/models")
        );
        assert_eq!(
            result.suggested_base_url.as_deref(),
            Some("http://example.test/v1")
        );

        let empty = Scripted::default();
        let result = probe_api_models_with(&empty, "k", "   ", 5.0, None).await;
        assert_eq!(result.models, None);
        assert_eq!(result.probed_url, None);
        assert!(empty.requests().is_empty());
    }

    #[tokio::test]
    async fn lmstudio_probe_normalizes_root_filters_embeddings_and_classifies_auth() {
        let runner = Scripted::new(vec![ok(json!({
            "models": [
                {"key": "qwen3-30b", "type": "llm"},
                {"key": "embed-small", "type": "embedding"},
                {"id": "qwen3-30b"},
                {"id": "coder-7b"}
            ]
        }))]);
        let result = probe_lmstudio_models_with(
            &runner,
            "lm-secret",
            "http://127.0.0.1:1234/api/v1",
            DEFAULT_LMSTUDIO_TIMEOUT_SECONDS,
        )
        .await;
        assert_eq!(
            result,
            LmStudioProbe::Reachable(vec!["qwen3-30b".to_owned(), "coder-7b".to_owned()])
        );
        let requests = runner.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "http://127.0.0.1:1234/api/v1/models");
        assert!(
            requests[0]
                .1
                .iter()
                .any(|(name, value)| { name == "Authorization" && value == "Bearer lm-secret" })
        );
    }

    #[tokio::test]
    async fn lmstudio_probe_distinguishes_empty_reachable_auth_rejected_and_unreachable() {
        let empty = Scripted::new(vec![ok(json!({"models": []}))]);
        assert_eq!(
            probe_lmstudio_models_with(
                &empty,
                "",
                "http://127.0.0.1:1234/v1",
                DEFAULT_LMSTUDIO_TIMEOUT_SECONDS
            )
            .await,
            LmStudioProbe::Reachable(Vec::new())
        );

        let denied = Scripted::new(vec![status(401, "{}")]);
        assert_eq!(
            probe_lmstudio_models_with(
                &denied,
                "bad",
                "http://127.0.0.1:1234",
                DEFAULT_LMSTUDIO_TIMEOUT_SECONDS
            )
            .await,
            LmStudioProbe::AuthRejected
        );

        let malformed = Scripted::new(vec![ok(json!({"data": []}))]);
        assert_eq!(
            probe_lmstudio_models_with(
                &malformed,
                "",
                "http://127.0.0.1:1234",
                DEFAULT_LMSTUDIO_TIMEOUT_SECONDS
            )
            .await,
            LmStudioProbe::Unreachable
        );

        let refused = Scripted::new(vec![Err("refused".to_owned())]);
        assert_eq!(
            probe_lmstudio_models_with(
                &refused,
                "",
                "http://127.0.0.1:1234",
                DEFAULT_LMSTUDIO_TIMEOUT_SECONDS
            )
            .await,
            LmStudioProbe::Unreachable
        );

        let empty_root = Scripted::default();
        assert_eq!(
            probe_lmstudio_models_with(&empty_root, "", "  ", DEFAULT_LMSTUDIO_TIMEOUT_SECONDS)
                .await,
            LmStudioProbe::Unreachable
        );
        assert!(empty_root.requests().is_empty());
        assert_eq!(
            lmstudio_server_root("http://127.0.0.1:1234/api/v1"),
            Some("http://127.0.0.1:1234".to_owned())
        );
    }
}

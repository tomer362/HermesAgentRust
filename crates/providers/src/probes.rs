//! Request-time capability probes and their caches.
//!
//! Mirrors `agent/reasoning_params.py::_cached_probe` for LM Studio's published reasoning
//! `allowed_options` and Ollama's `/api/show` `thinking` capability:
//!
//! * definitive values (a non-empty LM Studio option list / a `Some(bool)` Ollama answer) cache
//!   permanently for the client;
//! * unknown values (`[]` / `None`) cache for 60 seconds so a transient failure neither sticks
//!   for the session nor round-trips on every turn.
//!
//! Probes are trait objects so tests can inject deterministic answers without network I/O; the
//! default implementations issue the same HTTP probes as upstream.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::Url;
use serde_json::Value;

use crate::custom::affinity_key_from_session;

pub const PROBE_TTL: Duration = Duration::from_secs(60);

/// Cached probe answers keyed by `(model, base_url)`.
pub struct ProbeCache<V> {
    ttl: Duration,
    definitive: fn(&V) -> bool,
    entries: Mutex<HashMap<(String, String), (V, Instant)>>,
}

impl<V: Clone> ProbeCache<V> {
    pub fn new(ttl: Duration, definitive: fn(&V) -> bool) -> Self {
        Self {
            ttl,
            definitive,
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), (V, Instant)>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The cached value when still valid, else `None`.
    pub fn get(&self, model: &str, base_url: &str, now: Instant) -> Option<V> {
        let entries = self.lock();
        let (value, stored) = entries.get(&(model.to_owned(), base_url.to_owned()))?;
        let fresh = (self.definitive)(value)
            || now.saturating_duration_since(*stored) < self.ttl;
        fresh.then(|| value.clone())
    }

    pub fn store(&self, model: &str, base_url: &str, value: V, now: Instant) {
        self.lock().insert(
            (model.to_owned(), base_url.to_owned()),
            (value, now),
        );
    }

    /// Probe synchronously unless a valid cached answer exists.
    pub fn get_or_probe(
        &self,
        model: &str,
        base_url: &str,
        now: Instant,
        probe: impl FnOnce() -> V,
    ) -> V {
        if let Some(value) = self.get(model, base_url, now) {
            return value;
        }
        let value = probe();
        self.store(model, base_url, value.clone(), now);
        value
    }

    pub fn clear(&self) {
        self.lock().clear();
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// LM Studio `capabilities.reasoning.allowed_options` probe.
#[async_trait]
pub trait LmStudioReasoningProbe: Send + Sync {
    async fn reasoning_options(&self, model: &str, base_url: &str, api_key: &str) -> Vec<String>;
}

/// Default HTTP `GET {root}/api/v1/models` probe.
#[derive(Clone, Debug, Default)]
pub struct HttpLmStudioProbe {
    timeout: Option<Duration>,
}

impl HttpLmStudioProbe {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout: Some(timeout),
        }
    }
}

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

/// Parse one `/api/v1/models` payload's `capabilities.reasoning.allowed_options` for `model`.
pub fn parse_lmstudio_reasoning_options(payload: &Value, model: &str) -> Vec<String> {
    let Some(raw_models) = payload.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let entry = raw_models.iter().find(|entry| {
        entry.get("key").and_then(Value::as_str) == Some(model)
            || entry.get("id").and_then(Value::as_str) == Some(model)
    });
    let options = entry
        .and_then(|entry| entry.get("capabilities"))
        .and_then(|caps| caps.get("reasoning"))
        .and_then(|reasoning| reasoning.get("allowed_options"))
        .and_then(Value::as_array);
    let Some(options) = options else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for option in options {
        let Some(text) = option.as_str() else {
            continue;
        };
        let value = text.trim().to_ascii_lowercase();
        if !value.is_empty() && !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

#[async_trait]
impl LmStudioReasoningProbe for HttpLmStudioProbe {
    async fn reasoning_options(&self, model: &str, base_url: &str, api_key: &str) -> Vec<String> {
        let Some(root) = lmstudio_server_root(base_url) else {
            return Vec::new();
        };
        let Ok(url) = Url::parse(&format!("{root}/api/v1/models")) else {
            return Vec::new();
        };
        if url.scheme() != "https" && url.scheme() != "http" {
            return Vec::new();
        }
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.timeout.unwrap_or(Duration::from_secs(5)));
        if url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }) {
            builder = builder.no_proxy();
        }
        let Ok(client) = builder.build() else {
            return Vec::new();
        };
        let mut request = client.get(url).header(
            "User-Agent",
            format!("hermes-cli/{}", env!("CARGO_PKG_VERSION")),
        );
        if !api_key.trim().is_empty() {
            request = request.bearer_auth(api_key.trim());
        }
        let Ok(response) = request.send().await else {
            return Vec::new();
        };
        if !response.status().is_success() {
            return Vec::new();
        }
        let Ok(payload) = response.json::<Value>().await else {
            return Vec::new();
        };
        parse_lmstudio_reasoning_options(&payload, model)
    }
}

/// Ollama `/api/show` `capabilities` contains `thinking` probe (tri-state).
#[async_trait]
pub trait OllamaThinkingProbe: Send + Sync {
    async fn supports_thinking(
        &self,
        model: &str,
        base_url: &str,
        api_key: &str,
    ) -> Option<bool>;
}

#[derive(Clone, Debug, Default)]
pub struct HttpOllamaThinkingProbe {
    timeout: Option<Duration>,
}

impl HttpOllamaThinkingProbe {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout: Some(timeout),
        }
    }
}

pub fn ollama_server_root(base_url: &str) -> Option<String> {
    let root = base_url.trim().trim_end_matches('/');
    let root = root.strip_suffix("/v1").unwrap_or(root);
    (!root.is_empty()).then(|| root.to_owned())
}

pub fn parse_ollama_supports_thinking(payload: &Value) -> Option<bool> {
    let capabilities = payload.get("capabilities")?.as_array()?;
    Some(
        capabilities
            .iter()
            .any(|capability| capability.as_str() == Some("thinking")),
    )
}

#[async_trait]
impl OllamaThinkingProbe for HttpOllamaThinkingProbe {
    async fn supports_thinking(
        &self,
        model: &str,
        base_url: &str,
        api_key: &str,
    ) -> Option<bool> {
        let root = ollama_server_root(base_url)?;
        let Ok(url) = Url::parse(&format!("{root}/api/show")) else {
            return None;
        };
        if url.scheme() != "https" && url.scheme() != "http" {
            return None;
        }
        let bare = model.trim();
        let bare = bare
            .strip_suffix(":cloud")
            .or_else(|| bare.strip_suffix("-cloud"))
            .unwrap_or(bare);
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.timeout.unwrap_or(Duration::from_secs(5)))
            .build()
            .ok()?;
        let mut request = client.post(url).json(&serde_json::json!({"name": bare}));
        if !api_key.trim().is_empty() {
            request = request.bearer_auth(api_key.trim());
        }
        let response = request.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let payload = response.json::<Value>().await.ok()?;
        parse_ollama_supports_thinking(&payload)
    }
}

/// Shared probe state attached to chat-completions clients.
pub struct RequestProbes {
    pub lmstudio_probe: Arc<dyn LmStudioReasoningProbe>,
    pub lmstudio_cache: ProbeCache<Vec<String>>,
    pub ollama_probe: Arc<dyn OllamaThinkingProbe>,
    pub ollama_cache: ProbeCache<Option<bool>>,
}

impl Default for RequestProbes {
    fn default() -> Self {
        Self {
            lmstudio_probe: Arc::new(HttpLmStudioProbe::new()),
            lmstudio_cache: ProbeCache::new(PROBE_TTL, |options| !options.is_empty()),
            ollama_probe: Arc::new(HttpOllamaThinkingProbe::new()),
            ollama_cache: ProbeCache::new(PROBE_TTL, Option::is_some),
        }
    }
}

/// Canonical probe-cache key: cron per-fire timestamps collapse like upstream affinity keys.
pub fn probe_scope(session_id: &str) -> String {
    affinity_key_from_session(session_id)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;

    #[test]
    fn lmstudio_payload_parses_allowed_options_and_matches_key_or_id() {
        let payload = json!({"models": [
            {"key": "a", "capabilities": {"reasoning": {"allowed_options": ["off", " low ", "low"]}}},
            {"id": "b", "capabilities": {"reasoning": {"allowed_options": ["on", 4]}}},
            {"id": "c"}
        ]});
        assert_eq!(
            parse_lmstudio_reasoning_options(&payload, "a"),
            vec!["off".to_owned(), "low".to_owned()]
        );
        assert_eq!(
            parse_lmstudio_reasoning_options(&payload, "b"),
            vec!["on".to_owned()]
        );
        assert!(parse_lmstudio_reasoning_options(&payload, "c").is_empty());
        assert!(parse_lmstudio_reasoning_options(&json!({}), "a").is_empty());
    }

    #[test]
    fn probe_cache_definitive_values_stick_and_unknown_values_retry_after_ttl() {
        let calls = AtomicUsize::new(0);
        let cache = ProbeCache::new(PROBE_TTL, |options: &Vec<String>| !options.is_empty());
        let start = Instant::now();

        // Unknown (empty) answer caches for 60s.
        let first = cache.get_or_probe("m", "http://h/v1", start, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        });
        assert!(first.is_empty());
        let second = cache.get_or_probe("m", "http://h/v1", start + Duration::from_secs(59), || {
            calls.fetch_add(1, Ordering::SeqCst);
            vec!["low".into()]
        });
        assert!(second.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Expired unknown answer re-probes; a non-empty answer becomes definitive.
        let third = cache.get_or_probe("m", "http://h/v1", start + Duration::from_secs(61), || {
            calls.fetch_add(1, Ordering::SeqCst);
            vec!["low".into()]
        });
        assert_eq!(third, vec!["low".to_owned()]);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let later = start + Duration::from_secs(3600);
        assert_eq!(
            cache.get_or_probe("m", "http://h/v1", later, || {
                calls.fetch_add(1, Ordering::SeqCst);
                vec!["high".into()]
            }),
            vec!["low".to_owned()]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Cache key includes model and base_url independently.
        cache.get_or_probe("other", "http://h/v1", start, || {
            calls.fetch_add(1, Ordering::SeqCst);
            vec!["high".into()]
        });
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn ollama_tri_state_unknown_caches_but_none_definitive_false_does_not() {
        let calls = AtomicUsize::new(0);
        let cache = ProbeCache::new(PROBE_TTL, Option::is_some);
        let start = Instant::now();
        assert_eq!(
            cache.get_or_probe("m", "http://h", start, || {
                calls.fetch_add(1, Ordering::SeqCst);
                None
            }),
            None
        );
        assert_eq!(
            cache.get_or_probe("m", "http://h", start + Duration::from_secs(59), || {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(false)
            }),
            None
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Some(false) is definitive and sticks even after the TTL.
        assert_eq!(
            cache.get_or_probe("m", "http://h", start + Duration::from_secs(61), || {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(false)
            }),
            Some(false)
        );
        assert_eq!(
            cache.get_or_probe("m", "http://h", start + Duration::from_secs(3600), || {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(true)
            }),
            Some(false)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn server_roots_strip_openai_suffixes_and_parse_ollama_capabilities() {
        assert_eq!(
            lmstudio_server_root("http://127.0.0.1:1234/api/v1").as_deref(),
            Some("http://127.0.0.1:1234")
        );
        assert_eq!(
            lmstudio_server_root("http://127.0.0.1:1234/v1/").as_deref(),
            Some("http://127.0.0.1:1234")
        );
        assert_eq!(lmstudio_server_root("").as_deref(), None);
        assert_eq!(
            ollama_server_root("https://ollama.com/v1/").as_deref(),
            Some("https://ollama.com")
        );
        assert_eq!(
            parse_ollama_supports_thinking(&json!({"capabilities": ["vision", "thinking"]})),
            Some(true)
        );
        assert_eq!(
            parse_ollama_supports_thinking(&json!({"capabilities": ["vision"]})),
            Some(false)
        );
        assert_eq!(parse_ollama_supports_thinking(&json!({})), None);
        assert_eq!(probe_scope("cron_job_1_20260102_030405"), "cron_job_1");
    }
}

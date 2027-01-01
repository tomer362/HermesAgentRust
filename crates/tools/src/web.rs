//! The `web` toolset: `web_search` and `web_extract` over upstream's default Firecrawl
//! backend (`FIRECRAWL_API_KEY` for the cloud API, `FIRECRAWL_API_URL` for a self-hosted
//! instance). Mirrors `tools/web_tools.py`, `tools/web_tools_extract.py`,
//! `tools/web_tools_truncate.py`, `plugins/web/firecrawl/provider.py` and
//! `utils/url_safety.py` at the pinned upstream commit. Parity notes:
//! `docs/parity/WEB_TOOLS_DEPTH_PARITY.md`.

mod backends;
mod cache;
mod ddgs;
mod debug;
pub(crate) mod entitlement;
mod keyless;
pub(crate) mod managed;
pub mod policy;
pub mod safety;
mod text;
mod version;
mod xai;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_config::web::{PrivateUrlPolicy, WebConfig};
use tokio_util::sync::CancellationToken;

use serde_json::{Value, json};

use crate::redact;
use backends::Backend;

const CLOUD_API_URL: &str = "https://api.firecrawl.dev";
const SCRAPE_TIMEOUT: Duration = Duration::from_secs(60);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(60);
/// Upper bound on a vendor response body held in memory.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_URLS: usize = 5;
const MAX_ERROR_CHARS: usize = 2048;
const NOT_CONFIGURED: &str = concat!(
    "Web tools are not configured. Set FIRECRAWL_API_KEY for cloud Firecrawl or set ",
    "FIRECRAWL_API_URL for a self-hosted Firecrawl instance. managed Firecrawl web tools is ",
    "unavailable. Run `hermes model` to refresh your Nous Portal login and billing status."
);
const SCRAPE_TIMEOUT_MSG: &str =
    "Scrape timed out after 60s — page may be too large or unresponsive. Try browser_exec instead.";
const BLOCKED_PRIVATE: &str = "Blocked: URL targets a private or internal network address";
const SECRET_URL: &str = "Blocked: URL contains what appears to be an API key or token. Secrets must not be sent in URLs.";

pub const SEARCH_TOOL: &str = "web_search";
pub const EXTRACT_TOOL: &str = "web_extract";

pub fn search_definition() -> Value {
    json!({
        "name": SEARCH_TOOL,
        "description": "Search the web: returns titles, URLs and snippets. Read pages with web_extract. The query is passed through to the configured backend, so operators such as site:domain, filetype:pdf, intitle:word, -term, and \"exact phrase\" may work when the backend supports them.",
        "parameters": {
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "The search query to look up on the web. You may include backend-supported operators such as site:example.com, filetype:pdf, intitle:word, -term, or \"exact phrase\"."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of results to return.",
                    "minimum": 1,
                    "maximum": 100,
                    "default": 5
                }
            },
            "required": ["query"]
        }
    })
}

pub fn extract_definition() -> Value {
    json!({
        "name": EXTRACT_TOOL,
        "description": "Extract content from web page URLs. Returns clean page content in markdown/text (no LLM summarization — fast). Also works with PDF URLs (arxiv papers, documents) — pass the PDF link directly. Pages within the char budget (default 15000) return whole; larger pages return a head+tail window with a footer telling you the full text's saved file path and the read_file call to page through the omitted middle. Inline images appear as [IMAGE: alt] placeholders; real image URLs are kept as links. If a URL fails, times out, or needs JS, login or clicks, use a browser tool instead.",
        "parameters": {
            "type": "object",
            "properties": {
                "urls": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "List of URLs to extract content from",
                    "maxItems": 5
                },
                "char_limit": {
                    "type": "integer",
                    "description": "Optional per-page character budget sent back (default 15000). Pages larger than this are head+tail truncated with the full text stored to disk. Raise it when you need more of a long page inline.",
                    "minimum": 2000
                }
            },
            "required": ["urls"]
        }
    })
}

/// Backend selection and credentials for every web backend.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub api_key: Option<String>,
    pub api_url: Option<String>,
    /// The `web` section of the profile's config.yaml.
    pub config: WebConfig,
    pub tavily_key: Option<String>,
    pub tavily_url: Option<String>,
    pub perplexity_key: Option<String>,
    pub perplexity_url: Option<String>,
    pub exa_key: Option<String>,
    pub parallel_key: Option<String>,
    pub parallel_mode: Option<String>,
    pub keenable_key: Option<String>,
    pub searxng_url: Option<String>,
    pub brave_key: Option<String>,
    /// Endpoint overrides for backends whose hosts upstream hardcodes; set by tests only.
    pub exa_url: Option<String>,
    pub parallel_url: Option<String>,
    pub keenable_url: Option<String>,
    pub brave_url: Option<String>,
    pub exa_mcp_url: Option<String>,
    pub parallel_mcp_url: Option<String>,
    pub firecrawl_cloud_url: Option<String>,
    pub ddgs_url: Option<String>,
    /// DuckDuckGo is built in; tests disable it to exercise the keyless autodetect rung.
    pub ddgs_available: bool,
    /// xAI Web Search credentials (OAuth auth store or `XAI_API_KEY`).
    pub xai_api_key: Option<String>,
    pub xai_base_url: Option<String>,
    /// True when `xai_api_key` came from the OAuth store (401 can force-refresh once).
    pub xai_oauth: bool,
    /// The selected profile directory (auth/debug/log state); `None` in fixed test settings.
    pub profile: Option<PathBuf>,
    /// openai-codex OAuth tokens present in the profile auth store.
    pub codex_available: bool,
    /// Nous Tool Gateway credentials / origins (`TOOL_GATEWAY_*`, `web.backend: nous`).
    pub nous_token: Option<String>,
    pub firecrawl_gateway_url: Option<String>,
    pub perplexity_gateway_url: Option<String>,
    /// Billed managed-gateway entitlement resolved from the Nous Portal account snapshot.
    /// `None` lets `Web` resolve it from the profile (local JWT claims or `/api/oauth/account`);
    /// explicit `Some(false)` models an unentitled free/guest identity, which still keeps free
    /// Perplexity fast search but blocks billed managed Firecrawl routes/fallbacks.
    pub nous_entitlement: Option<bool>,
    /// Outbound Perplexity `User-Agent` base version override (install-stamp/git resolver seam).
    pub user_agent_version: Option<String>,
    /// Lazy-SDK import-failure detail seams for Exa / Parallel (`<vendor> SDK not installed: ...`).
    pub exa_sdk_missing: Option<String>,
    pub parallel_sdk_missing: Option<String>,
    /// Backoff between the bounded Exa/Parallel transient retries (default 250ms; tests use 0).
    pub sdk_retry_delay_ms: Option<u64>,
    /// `HERMES_ALLOW_PRIVATE_URLS` or `security.allow_private_urls`: lifts private-address
    /// blocking (never the metadata floor).
    pub allow_private: bool,
    /// `security.fake_ip_ranges`: a local proxy's DNS sentinel blocks, dialed instead of refused.
    pub fake_ip_ranges: Vec<hermes_config::web::Cidr>,
    /// The enabled `security.website_blocklist` policy; `None` when off or unreadable.
    pub policy: Option<policy::Policy>,
    /// The profile's `cache/web` directory; `None` disables the extract disk cache.
    pub cache_dir: Option<PathBuf>,
}

/// Upstream's `_resolve_allow_private_urls`: a truthy env value opts in, an explicit false one
/// opts out without consulting the config, anything else defers to the config keys.
fn resolve_allow_private(env: Option<&str>, configured: bool) -> bool {
    match env
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("true" | "1" | "yes") => true,
        Some("false" | "0" | "no") => false,
        _ => configured,
    }
}

impl Settings {
    pub fn from_env(profile: Option<&std::path::Path>) -> Self {
        let read = |name: &str| hermes_config::credentials::secret(name);
        let config = profile
            .and_then(|root| crate::profile_config::read_config(root).ok())
            .and_then(|source| WebConfig::parse(&source).ok())
            .unwrap_or_default();
        let url_policy = profile
            .and_then(|root| crate::profile_config::read_config(root).ok())
            .map(|source| PrivateUrlPolicy::parse(&source))
            .unwrap_or_default();
        let (xai_api_key, xai_base_url, xai_oauth) = managed::xai_credentials(profile);
        Self {
            api_key: read("FIRECRAWL_API_KEY"),
            api_url: read("FIRECRAWL_API_URL"),
            config,
            tavily_key: read("TAVILY_API_KEY"),
            tavily_url: read("TAVILY_BASE_URL"),
            perplexity_key: read("PERPLEXITY_API_KEY"),
            perplexity_url: read("PERPLEXITY_BASE_URL"),
            exa_key: read("EXA_API_KEY"),
            parallel_key: read("PARALLEL_API_KEY"),
            parallel_mode: read("PARALLEL_SEARCH_MODE"),
            keenable_key: read("KEENABLE_API_KEY"),
            searxng_url: read("SEARXNG_URL"),
            brave_key: read("BRAVE_SEARCH_API_KEY"),
            exa_url: None,
            parallel_url: None,
            keenable_url: None,
            brave_url: None,
            exa_mcp_url: None,
            parallel_mcp_url: None,
            firecrawl_cloud_url: None,
            ddgs_url: None,
            ddgs_available: true,
            xai_api_key,
            xai_base_url,
            xai_oauth,
            profile: profile.map(Path::to_path_buf),
            codex_available: managed::has_codex_credentials(profile),
            nous_token: managed::nous_token(profile),
            firecrawl_gateway_url: Some(managed::gateway_url("firecrawl")),
            perplexity_gateway_url: Some(managed::gateway_url("perplexity")),
            nous_entitlement: None,
            user_agent_version: None,
            exa_sdk_missing: None,
            parallel_sdk_missing: None,
            sdk_retry_delay_ms: None,
            policy: profile.and_then(policy::Policy::load_cached),
            cache_dir: profile.map(cache::cache_dir),
            allow_private: resolve_allow_private(
                read("HERMES_ALLOW_PRIVATE_URLS").as_deref(),
                url_policy.allow_private,
            ),
            fake_ip_ranges: url_policy.fake_ip_ranges,
        }
    }

    fn firecrawl_configured(&self) -> bool {
        self.api_key.is_some() || self.api_url.is_some()
    }

    #[allow(dead_code)]
    fn base(&self) -> Result<String, String> {
        if !self.firecrawl_configured() {
            return Err(NOT_CONFIGURED.to_owned());
        }
        Ok(self
            .api_url
            .as_deref()
            .unwrap_or(CLOUD_API_URL)
            .trim_end_matches('/')
            .to_owned())
    }
}

/// Whether the environment names any web backend (upstream's `check_fn` gate).
pub fn available() -> bool {
    let settings = Settings::from_env(None);
    backends::autodetect(&settings).is_some() || backends::keyless_backend(&settings).is_some()
}

/// The web tools. Settings come from the environment on every call unless fixed.
#[derive(Default)]
pub struct Web {
    fixed: Option<Settings>,
    profile: Option<PathBuf>,
    debug: std::sync::Mutex<Option<debug::DebugSession>>,
    debug_log_dir: Option<PathBuf>,
}

impl Web {
    pub fn new(profile: &std::path::Path) -> Self {
        Self {
            fixed: None,
            profile: Some(profile.to_path_buf()),
            debug: std::sync::Mutex::new(None),
            debug_log_dir: None,
        }
    }

    /// Record web-tool debug sessions under `dir` even without `WEB_TOOLS_DEBUG` (tests/embeds).
    pub fn with_debug_log_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.debug_log_dir = Some(dir.into());
        self
    }

    #[cfg(test)]
    fn with_settings(settings: Settings) -> Self {
        Self {
            fixed: Some(settings),
            profile: None,
            debug: std::sync::Mutex::new(None),
            debug_log_dir: None,
        }
    }

    fn debug_enabled(&self) -> bool {
        if self.debug_log_dir.is_some() {
            return true;
        }
        // Upstream snapshots WEB_TOOLS_DEBUG when the debug session is constructed at import.
        debug::env_debug_enabled()
    }

    fn debug_directory(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.debug_log_dir {
            return Some(dir.clone());
        }
        let profile = self.profile.as_ref().or_else(|| {
            self.fixed
                .as_ref()
                .and_then(|settings| settings.profile.as_ref())
        })?;
        Some(profile.join("logs"))
    }

    fn record_debug(&self, call_name: &str, data: Value) {
        if !self.debug_enabled() {
            return;
        }
        let Some(dir) = self.debug_directory() else {
            return;
        };
        let mut session = self
            .debug
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if session.is_none() {
            *session = Some(debug::DebugSession::new(
                debug::TOOL_NAME,
                dir,
                uuid::Uuid::new_v4().to_string(),
            ));
        }
        if let Some(session) = session.as_mut() {
            session.log_call(call_name, data);
            // Best effort, like upstream's DebugSession.save error handling.
            let _ = session.save();
        }
    }

    fn settings(&self) -> Settings {
        self.fixed
            .clone()
            .unwrap_or_else(|| Settings::from_env(self.profile.as_deref()))
    }

    /// Settings with the billed managed-gateway entitlement resolved (explicit override, local
    /// JWT claims, else one bounded portal probe).
    async fn resolved_settings(&self) -> Settings {
        let mut settings = self.settings();
        if settings.nous_entitlement.is_none() {
            settings.nous_entitlement = Some(
                entitlement::resolve_profile_entitlement(settings.profile.as_deref(), None).await,
            );
        }
        settings
    }

    pub async fn search(&self, arguments: &Value) -> String {
        self.search_cancelled(arguments, None).await
    }

    /// `web_search` with the live turn cancellation token (upstream `is_interrupted()` check +
    /// an in-flight HTTP request abort when the turn is interrupted).
    pub async fn search_cancelled(
        &self,
        arguments: &Value,
        cancel: Option<&CancellationToken>,
    ) -> String {
        let settings = self.resolved_settings().await;
        let query = arguments.get("query").and_then(Value::as_str);
        let limit = search_limit(arguments.get("limit"));
        let Some(query) = query.filter(|query| !query.trim().is_empty()) else {
            return json!({"error": "web_search needs a non-empty 'query' string.", "success": false})
                .to_string();
        };
        if cancelled(cancel) {
            return interrupted_error();
        }
        let parameters = json!({"query": query, "limit": limit});
        let name = backends::search_backend_name(&settings);
        let Some(backend) = Backend::from_name(&name) else {
            let message = backends::strict_selection_error("search", &name);
            let response = pretty(&backends::search_failure(&message));
            self.record_debug(
                "web_search_tool",
                json!({
                    "parameters": parameters,
                    "error": message,
                    "results_count": 0,
                    "original_response_size": 0,
                    "final_response_size": response.chars().count()
                }),
            );
            return response;
        };
        let future = cache::memoized_search(&settings.config, &name, query, limit, |fetch| {
            paid_search(&settings, &name, backend, query, fetch)
        });
        match wait_cancellable(future, cancel).await {
            Some(Ok(response)) => {
                let output = pretty(&response);
                let results_count = response
                    .pointer("/data/web")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                self.record_debug(
                    "web_search_tool",
                    json!({
                        "parameters": parameters,
                        "error": Value::Null,
                        "results_count": results_count,
                        "original_response_size": 0,
                        "final_response_size": output.chars().count()
                    }),
                );
                output
            }
            Some(Err(error)) => {
                let message = serde_json::from_str::<Value>(&error)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("error")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| error.clone());
                self.record_debug(
                    "web_search_tool",
                    json!({
                        "parameters": parameters,
                        "error": message,
                        "results_count": 0,
                        "original_response_size": 0,
                        "final_response_size": error.chars().count()
                    }),
                );
                error
            }
            None => interrupted_error(),
        }
    }

    pub async fn extract(&self, arguments: &Value) -> String {
        self.extract_cancelled(arguments, None).await
    }

    /// `web_extract` with the live turn cancellation token. Cache hits, pre-fetched policy and
    /// SSRF refusals keep their entries; cancelled/fetched URLs report `Interrupted` and no
    /// vendor result is cached after cancellation.
    pub async fn extract_cancelled(
        &self,
        arguments: &Value,
        cancel: Option<&CancellationToken>,
    ) -> String {
        let settings = self.resolved_settings().await;
        let items: Vec<Value> = arguments
            .get("urls")
            .and_then(Value::as_array)
            .map(|urls| urls.iter().take(MAX_URLS).cloned().collect())
            .unwrap_or_default();
        let raw_char_limit = arguments.get("char_limit").cloned().unwrap_or(Value::Null);
        let char_limit = text::effective_char_limit(
            arguments.get("char_limit"),
            settings.config.extract_char_limit,
        );

        let mut fixed: Vec<Option<Entry>> = items.iter().map(|_| None).collect();
        let mut fetch = Vec::new();
        let mut normalized_urls: Vec<String> = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let Some(raw) = extract_url(item) else {
                fixed[index] = Some(Entry::failure(
                    "",
                    format!(
                        "Invalid URL item at index {index}: expected a URL string or an object with a string 'url' or 'href' field"
                    ),
                ));
                continue;
            };
            let url = safety::normalize_url(&raw);
            if contains_secret(&raw) || contains_secret(&url) {
                return json!({"success": false, "error": SECRET_URL}).to_string();
            }
            normalized_urls.push(url.clone());
            if !safety::is_safe_url(&url, settings.allow_private, &settings.fake_ip_ranges).await {
                fixed[index] = Some(Entry::failure(&url, BLOCKED_PRIVATE.to_owned()));
                continue;
            }
            if let Some(block) = settings.policy.as_ref().and_then(|p| p.check(&url)) {
                fixed[index] = Some(Entry::policy_refusal(&url, "", &block));
                continue;
            }
            fetch.push((index, url));
        }
        if !fetch.is_empty() {
            let name = backends::extract_backend_name(&settings);
            let Some(backend) = Backend::from_name(&name) else {
                return json!({"success": false, "error": backends::strict_selection_error("extract", &name)})
                    .to_string();
            };
            if !backend.supports_extract() {
                return json!({"success": false, "error": format!(
                    "{} is a search-only backend and cannot extract URL content. Set web.extract_backend to {}",
                    backend.display(),
                    backends::EXTRACT_HINT
                )})
                .to_string();
            }
            let mut live = Vec::new();
            for (index, url) in fetch {
                match self.cached_entry(&settings, &name, &url).await {
                    Some(entry) => fixed[index] = Some(entry),
                    None => live.push((index, url)),
                }
            }
            if !live.is_empty() {
                let urls: Vec<String> = live.iter().map(|(_, url)| url.clone()).collect();
                let future = async {
                    let (mut entries, rescued) =
                        extract_with_rescue(&settings, backend, &name, &urls).await;
                    entries = backends::align(&urls, entries);
                    let mut gated = Vec::with_capacity(entries.len());
                    for entry in entries {
                        gated.push(gate_final_url(&settings, &urls, entry).await);
                    }
                    (gated, rescued)
                };
                match wait_cancellable(future, cancel).await {
                    None => {
                        for (index, url) in &live {
                            fixed[*index] = Some(Entry::failure(url, "Interrupted".to_owned()));
                        }
                    }
                    Some((entries, rescued)) => {
                        for ((index, _), entry) in live.iter().zip(entries) {
                            fixed[*index] = Some(entry);
                        }
                        if !rescued && let Some(dir) = &settings.cache_dir {
                            for (index, _) in &live {
                                let Some(entry) = fixed[*index].as_ref() else {
                                    continue;
                                };
                                if entry.error.is_some() {
                                    continue;
                                }
                                let content = if entry.raw.is_empty() {
                                    entry.content.as_str()
                                } else {
                                    entry.raw.as_str()
                                };
                                if content.is_empty() {
                                    continue;
                                }
                                // Cache under the requested URL the result reports as its own
                                // (`url` or `metadata.sourceURL`), never by list position.
                                let Some(cache_url) = std::iter::once(entry.url.as_str())
                                    .chain(entry.source_url.as_deref())
                                    .find(|candidate| {
                                        !candidate.is_empty()
                                            && urls.iter().any(|requested| requested == candidate)
                                    })
                                else {
                                    continue;
                                };
                                if cache::put(
                                    &settings.config,
                                    dir,
                                    cache_url,
                                    content,
                                    &entry.title,
                                    &name,
                                ) && !entry.url.is_empty()
                                    && entry.url != cache_url
                                {
                                    cache::record_final_url(
                                        dir, cache_url, &entry.url, content, &name,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        let mut entries: Vec<Entry> = fixed.into_iter().flatten().collect();
        let parameters = json!({
            "urls": normalized_urls,
            "format": "markdown",
            "char_limit": raw_char_limit
        });
        let pages_extracted = entries.len();
        let pre_results: Vec<Value> = entries.iter().map(Entry::json).collect();
        let original_response_size = json!({"results": pre_results}).to_string().chars().count();
        let mut pages_truncated = 0usize;
        let mut truncation_metrics = Vec::new();
        for entry in &mut entries {
            if let Some(metric) = entry.finish(char_limit, settings.cache_dir.as_deref()) {
                pages_truncated += 1;
                truncation_metrics.push(json!({
                    "url": entry.url,
                    "original_size": metric.original,
                    "sent_size": metric.sent
                }));
            }
        }
        if entries.is_empty() {
            let error = tool_error("Content was inaccessible or not found");
            self.record_debug(
                "web_extract_tool",
                json!({
                    "parameters": parameters,
                    "error": Value::Null,
                    "pages_extracted": pages_extracted,
                    "pages_truncated": pages_truncated,
                    "original_response_size": original_response_size,
                    "final_response_size": error.chars().count(),
                    "truncation_metrics": truncation_metrics,
                    "processing_applied": ["truncate_and_store", "base64_image_conversion"]
                }),
            );
            return error;
        }
        let trimmed: Vec<Value> = entries.iter().map(Entry::json).collect();
        let cleaned_result = text::strip_base64_images(&pretty(&json!({"results": trimmed})));
        self.record_debug(
            "web_extract_tool",
            json!({
                "parameters": parameters,
                "error": Value::Null,
                "pages_extracted": pages_extracted,
                "pages_truncated": pages_truncated,
                "original_response_size": original_response_size,
                "final_response_size": cleaned_result.chars().count(),
                "truncation_metrics": truncation_metrics,
                "processing_applied": ["truncate_and_store", "base64_image_conversion"]
            }),
        );
        cleaned_result
    }
}

fn cancelled(cancel: Option<&CancellationToken>) -> bool {
    cancel.is_some_and(CancellationToken::is_cancelled)
}

fn interrupted_error() -> String {
    json!({"error": "Interrupted", "success": false}).to_string()
}

async fn wait_cancellable<F: Future>(
    future: F,
    cancel: Option<&CancellationToken>,
) -> Option<F::Output> {
    match cancel {
        Some(token) => {
            if token.is_cancelled() {
                return None;
            }
            tokio::select! {
                biased;
                _ = token.cancelled() => None,
                output = future => Some(output),
            }
        }
        None => Some(future.await),
    }
}

fn timeout_entries(urls: &[String], timeout: f64, name: &str) -> Vec<Entry> {
    let message = format!("Extract timed out after {timeout:.0}s via {name}");
    urls.iter()
        .map(|url| Entry::failure(url, message.clone()))
        .collect()
}

fn whole_batch_failed(entries: &[Entry]) -> bool {
    !entries.is_empty()
        && entries.iter().all(|entry| entry.error.is_some())
        && entries.iter().all(|entry| {
            entry
                .error
                .as_deref()
                .is_none_or(|error| !backends::is_origin_http_error(error))
        })
}

async fn dispatch_extract(settings: &Settings, backend: Backend, urls: &[String]) -> Vec<Entry> {
    if backend == Backend::Firecrawl {
        match firecrawl_route(settings, "extract") {
            Ok(FirecrawlRoute::Ring) => {
                keyless::extract_with_failover(settings, "firecrawl", urls).await
            }
            Ok(route) => {
                let client = firecrawl_client(settings, route);
                let mut entries = Vec::new();
                for url in urls {
                    entries.push(scrape(settings, &client, url).await);
                }
                entries
            }
            Err(error) => urls
                .iter()
                .map(|url| Entry::failure(url, error.clone()))
                .collect(),
        }
    } else {
        backends::extract(settings, backend, urls).await
    }
}

async fn extract_with_rescue(
    settings: &Settings,
    backend: Backend,
    name: &str,
    urls: &[String],
) -> (Vec<Entry>, bool) {
    let timeout = settings.config.extract_timeout_secs;
    let dispatch = dispatch_extract(settings, backend, urls);
    let (mut entries, timed_out) = if timeout > 0.0 && timeout.is_finite() {
        match tokio::time::timeout(Duration::from_secs_f64(timeout), dispatch).await {
            Ok(entries) => (entries, false),
            Err(_) => (timeout_entries(urls, timeout, name), true),
        }
    } else {
        (dispatch.await, false)
    };
    entries = backends::align(urls, entries);
    if (timed_out || whole_batch_failed(&entries)) && keyless::rescue_eligible(settings, name) {
        let rescued = keyless::rescue_extract_entries(settings, name, urls, entries).await;
        return (backends::align(urls, rescued), true);
    }
    (entries, false)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FirecrawlRoute {
    Direct,
    Managed,
    KeylessDirect,
    Ring,
}

struct FirecrawlClient {
    base: String,
    key: Option<String>,
}

fn firecrawl_route(settings: &Settings, capability: &str) -> Result<FirecrawlRoute, String> {
    let selected = backends::capability_selection(settings, capability);
    if selected.as_deref() == Some("nous") {
        if keyless::firecrawl_gateway_ready(settings) {
            return Ok(FirecrawlRoute::Managed);
        }
        return Err("web is configured to use nous (set via hermes tools), but the Nous Tool Gateway is not available (not entitled or unreachable). Run 'hermes tools' to change it.".to_owned());
    }
    if settings.api_key.is_some() || settings.api_url.is_some() {
        return Ok(FirecrawlRoute::Direct);
    }
    if keyless::firecrawl_uses_keyless_ring(settings, Some(capability)) {
        return Ok(FirecrawlRoute::Ring);
    }
    let explicit_firecrawl = [
        &settings.config.backend,
        &settings.config.search_backend,
        &settings.config.extract_backend,
    ]
    .iter()
    .any(|value| value.as_str() == "firecrawl");
    if explicit_firecrawl {
        return Ok(FirecrawlRoute::KeylessDirect);
    }
    if keyless::firecrawl_gateway_ready(settings) {
        return Ok(FirecrawlRoute::Managed);
    }
    Err(NOT_CONFIGURED.to_owned())
}

fn firecrawl_client(settings: &Settings, route: FirecrawlRoute) -> FirecrawlClient {
    match route {
        FirecrawlRoute::Direct => FirecrawlClient {
            base: settings
                .api_url
                .as_deref()
                .unwrap_or(CLOUD_API_URL)
                .trim_end_matches('/')
                .to_owned(),
            key: settings.api_key.clone(),
        },
        FirecrawlRoute::Managed => FirecrawlClient {
            base: settings
                .firecrawl_gateway_url
                .as_deref()
                .unwrap_or_default()
                .trim_end_matches('/')
                .to_owned(),
            key: settings.nous_token.clone(),
        },
        FirecrawlRoute::KeylessDirect | FirecrawlRoute::Ring => FirecrawlClient {
            base: settings
                .firecrawl_cloud_url
                .as_deref()
                .unwrap_or(CLOUD_API_URL)
                .trim_end_matches('/')
                .to_owned(),
            key: None,
        },
    }
}

/// The vendor call behind `web_search`, asked for the bucketed `limit`. `Err` carries a
/// pre-formatted tool error; the bool marks a rescue/fallback result that must not be cached.
async fn paid_search(
    settings: &Settings,
    name: &str,
    backend: Backend,
    query: &str,
    limit: usize,
) -> Result<(Value, bool), String> {
    let mut response = if backend != Backend::Firecrawl {
        backends::search(settings, backend, query, limit).await
    } else {
        match firecrawl_route(settings, "search") {
            Err(error) => return Err(tool_error(&format!("Error searching web: {error}"))),
            Ok(FirecrawlRoute::Ring) => {
                keyless::search_with_failover(settings, "firecrawl", query, limit).await
            }
            Ok(route) => {
                let client = firecrawl_client(settings, route);
                match firecrawl_post(
                    &client,
                    "/v2/search",
                    &json!({"query": query, "limit": limit}),
                    SEARCH_TIMEOUT,
                )
                .await
                {
                    Ok(response) => json!({
                        "success": true,
                        "data": {"web": search_results(&response)},
                    }),
                    Err(error) => json!({
                        "success": false,
                        "error": bounded(&format!("Firecrawl search failed: {error}")),
                    }),
                }
            }
        }
    };
    if let Some(Value::Array(rows)) = response.pointer_mut("/data/web") {
        rows.truncate(limit);
    }
    if response.get("success").and_then(Value::as_bool) == Some(true) {
        return Ok((response, false));
    }
    let error = response
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    // Managed Perplexity failure may fall back to managed Firecrawl for THIS call only.
    if backend == Backend::Perplexity
        && settings.perplexity_key.is_none()
        && backends::managed_web_search(settings)
        && keyless::firecrawl_gateway_ready(settings)
    {
        let client = firecrawl_client(settings, FirecrawlRoute::Managed);
        if let Ok(fallback) = firecrawl_post(
            &client,
            "/v2/search",
            &json!({"query": query, "limit": limit}),
            SEARCH_TIMEOUT,
        )
        .await
        {
            let mut rows = search_results(&fallback);
            rows.truncate(limit);
            let detail: String = error.chars().take(300).collect();
            let mut response = json!({"success": true, "data": {"web": rows}});
            if let Some(data) = response.get_mut("data").and_then(Value::as_object_mut) {
                data.insert("fallback_from".to_owned(), json!("managed_primary"));
                data.insert(
                    "backend_error".to_owned(),
                    json!(format!(
                        "Primary managed search failed this call ({}); result served by the managed fallback. The next call will use the primary again.",
                        if detail.is_empty() { "unknown error" } else { &detail }
                    )),
                );
            }
            return Ok((response, true));
        }
    }
    if keyless::rescue_eligible(settings, name) {
        let rescued = keyless::rescue_search_response(settings, name, &error, query, limit).await;
        return Ok((rescued, true));
    }
    Ok((response, false))
}

impl Web {
    /// A fresh disk-cache hit whose recorded final URL still passes the website policy and
    /// the private-address gate; a failing hit is a miss and the live fetch re-checks.
    async fn cached_entry(&self, settings: &Settings, provider: &str, url: &str) -> Option<Entry> {
        let dir = settings.cache_dir.as_deref()?;
        let hit = cache::get(&settings.config, dir, url, provider)?;
        if hit.final_url != url {
            if settings
                .policy
                .as_ref()
                .and_then(|policy| policy.check(&hit.final_url))
                .is_some()
            {
                return None;
            }
            if !safety::is_safe_url(
                &hit.final_url,
                settings.allow_private,
                &settings.fake_ip_ranges,
            )
            .await
            {
                return None;
            }
        }
        Some(Entry {
            url: url.to_owned(),
            source_url: Some(url.to_owned()),
            title: hit.title,
            raw: hit.content.clone(),
            content: hit.content,
            error: None,
            blocked: None,
        })
    }
}

/// Truncation sizes reported in a debug session's `truncation_metrics`.
struct FinishMetric {
    original: usize,
    sent: usize,
}

/// One extract result before trimming to `url`, `title`, `content`, `error`.
struct Entry {
    url: String,
    /// Upstream `metadata.sourceURL`: the requested URL behind a redirect target.
    source_url: Option<String>,
    title: String,
    content: String,
    raw: String,
    error: Option<String>,
    /// `blocked_by_policy` metadata of a website-policy refusal.
    blocked: Option<Value>,
}

impl Entry {
    fn failure(url: &str, error: String) -> Self {
        Self {
            url: url.to_owned(),
            source_url: None,
            title: String::new(),
            content: String::new(),
            raw: String::new(),
            error: Some(redacted(&bounded(&error))),
            blocked: None,
        }
    }

    /// A website-policy refusal: no content, the rule's message and `blocked_by_policy`.
    fn policy_refusal(url: &str, title: &str, block: &policy::Block) -> Self {
        let mut entry = Self::failure(url, block.message.clone());
        entry.title = title.to_owned();
        entry.blocked = Some(block.json());
        entry
    }

    /// Apply the budget: binary payloads become errors, pages over `limit` are windowed and
    /// stored in full under `cache/web` when `cache_dir` is available. Returns the truncation
    /// metric for a successful page (upstream's debug `truncation_metrics` entry).
    fn finish(&mut self, limit: usize, cache_dir: Option<&Path>) -> Option<FinishMetric> {
        if self.error.is_some() {
            if !self.content.is_empty() {
                let body = redacted(&text::strip_base64_images(&self.content));
                let stored = if body.chars().count() > limit {
                    cache_dir.and_then(|dir| cache::store_full_text(dir, &self.url, &body))
                } else {
                    None
                };
                self.content = text::truncate_with_footer(&body, limit, stored.as_deref()).0;
            }
            return None;
        }
        if self.raw.is_empty() {
            return None;
        }
        if let Some(kind) = text::binary_kind(&self.raw) {
            self.content.clear();
            self.error = Some(format!(
                "URL returned binary content ({kind}), not a page. Download it with the terminal (curl -L -o) and use read_file (SQLite/Office/PDF auto-extract) or terminal utilities on the file."
            ));
            return None;
        }
        let clean = redacted(&text::strip_base64_images(&self.raw));
        let original = clean.chars().count();
        let stored = if original > limit {
            cache_dir.and_then(|dir| cache::store_full_text(dir, &self.url, &clean))
        } else {
            None
        };
        let (content, truncated) = text::truncate_with_footer(&clean, limit, stored.as_deref());
        let sent = content.chars().count();
        self.content = content;
        truncated.then_some(FinishMetric { original, sent })
    }

    fn json(&self) -> Value {
        let mut entry = json!({
            "url": self.url,
            "title": self.title,
            "content": self.content,
            "error": self.error,
        });
        if let (Some(blocked), Some(map)) = (&self.blocked, entry.as_object_mut()) {
            map.insert("blocked_by_policy".to_owned(), blocked.clone());
        }
        entry
    }
}

fn extract_url(item: &Value) -> Option<String> {
    let value = match item {
        Value::Object(map) => map
            .get("url")
            .filter(|value| value.as_str().is_some_and(|text| !text.is_empty()))
            .or_else(|| map.get("href")),
        other => Some(other),
    }?;
    let trimmed = value.as_str()?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// A provider token in the URL or its percent-decoded form.
fn contains_secret(url: &str) -> bool {
    let decoded = safety::percent_decode(url);
    [url, decoded.as_str()]
        .iter()
        .any(|candidate| matches!(redact::file_line(candidate), std::borrow::Cow::Owned(_)))
}

fn search_limit(value: Option<&Value>) -> usize {
    let parsed = match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float as i64)),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    parsed.map_or(5, |limit| limit.clamp(1, 100) as usize)
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_owned())
}

fn tool_error(message: &str) -> String {
    json!({"error": bounded(message)}).to_string()
}

/// Keep an error destined for model context short, as upstream's `tool_error` does.
fn bounded(message: &str) -> String {
    if message.chars().count() <= MAX_ERROR_CHARS {
        return message.to_owned();
    }
    let head: String = message.chars().take(MAX_ERROR_CHARS).collect();
    format!("{head}… [truncated]")
}

/// Mask provider tokens line by line, preserving line endings.
fn redacted(content: &str) -> String {
    content
        .split_inclusive('\n')
        .map(|line| redact::file_line(line).into_owned())
        .collect()
}

async fn firecrawl_post(
    client: &FirecrawlClient,
    path: &str,
    body: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|error| error.to_string())?;
    let mut request = http.post(format!("{}{path}", client.base)).json(body);
    if let Some(key) = &client.key {
        request = request.bearer_auth(key);
    }
    let mut response = request.send().await.map_err(request_error)?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(format!("response exceeded {MAX_RESPONSE_BYTES} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&bytes);
    if !status.is_success() {
        let detail: String = text.trim().chars().take(300).collect();
        return Err(format!("HTTP {}: {}", status.as_u16(), detail));
    }
    serde_json::from_str(&text).map_err(|_| "response was not valid JSON".to_owned())
}

fn request_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "request timed out".to_owned()
    } else {
        // Without the URL, which can carry a self-hosted instance's credentials.
        error.without_url().to_string()
    }
}

/// Search hits across the response shapes Firecrawl returns.
fn search_results(response: &Value) -> Vec<Value> {
    let objects = |value: Option<&Value>| -> Vec<Value> {
        value
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter(|item| item.is_object())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    let data = response.get("data");
    if let Some(Value::Array(_)) = data {
        return objects(data);
    }
    let candidates = [
        data.and_then(|data| data.get("web")),
        data.and_then(|data| data.get("results")),
        response.get("web"),
        response.get("results"),
    ];
    candidates
        .into_iter()
        .map(objects)
        .find(|list| !list.is_empty())
        .unwrap_or_default()
}

async fn scrape(settings: &Settings, client: &FirecrawlClient, requested: &str) -> Entry {
    let body = json!({"url": requested, "formats": ["markdown"], "timeout": 60_000});
    let response = match tokio::time::timeout(
        SCRAPE_TIMEOUT,
        firecrawl_post(client, "/v2/scrape", &body, SCRAPE_TIMEOUT),
    )
    .await
    {
        Err(_) => return raw_failure(requested, SCRAPE_TIMEOUT_MSG.to_owned()),
        Ok(Err(error)) if error == "request timed out" => {
            return raw_failure(requested, SCRAPE_TIMEOUT_MSG.to_owned());
        }
        Ok(Err(error)) => return raw_failure(requested, error),
        Ok(Ok(response)) => response,
    };
    let payload = match response.get("data") {
        Some(data) if data.is_object() => data,
        _ => &response,
    };
    if let Some(false) = response.get("success").and_then(Value::as_bool)
        && payload.get("markdown").is_none()
    {
        let error = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("scrape failed");
        return raw_failure(requested, error.to_owned());
    }
    let metadata = payload
        .get("metadata")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let title = metadata
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let final_url = metadata
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .unwrap_or(requested)
        .to_owned();
    if !safety::is_safe_url(&final_url, settings.allow_private, &settings.fake_ip_ranges).await {
        let mut entry = Entry::failure(&final_url, BLOCKED_PRIVATE.to_owned());
        entry.title = title;
        return entry;
    }
    if let Some(block) = settings.policy.as_ref().and_then(|p| p.check(&final_url)) {
        return Entry::policy_refusal(&final_url, &title, &block);
    }
    let content = payload
        .get("markdown")
        .and_then(Value::as_str)
        .or_else(|| payload.get("html").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned();
    let status = metadata
        .get("statusCode")
        .or_else(|| metadata.get("status_code"))
        .and_then(Value::as_i64);
    let error = status.filter(|code| *code >= 400).map(|code| {
        match metadata.get("error").and_then(Value::as_str).map(str::trim) {
            Some(reason) if !reason.is_empty() => format!("HTTP {code} from origin: {reason}"),
            _ => format!("HTTP {code} from origin"),
        }
    });
    let source_url = metadata
        .get("sourceURL")
        .or_else(|| metadata.get("source_url"))
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .unwrap_or(requested)
        .to_owned();
    Entry {
        url: final_url,
        source_url: Some(source_url),
        title,
        raw: content.clone(),
        content,
        error,
        blocked: None,
    }
}

/// Re-check a page a vendor reports under a URL other than the one requested (a redirect
/// target), which the pre-flight gate never saw.
async fn gate_final_url(settings: &Settings, requested: &[String], mut entry: Entry) -> Entry {
    if entry.error.is_some() || entry.url.is_empty() || requested.contains(&entry.url) {
        return entry;
    }
    if let Some(block) = settings.policy.as_ref().and_then(|p| p.check(&entry.url)) {
        return Entry::policy_refusal(&entry.url, &entry.title, &block);
    }
    if safety::is_safe_url(&entry.url, settings.allow_private, &settings.fake_ip_ranges).await {
        return entry;
    }
    entry.content.clear();
    entry.raw.clear();
    entry.error = Some(BLOCKED_PRIVATE.to_owned());
    entry
}

fn raw_failure(url: &str, error: String) -> Entry {
    Entry::failure(url, error)
}

#[cfg(test)]
mod backend_tests;
#[cfg(test)]
mod tests;

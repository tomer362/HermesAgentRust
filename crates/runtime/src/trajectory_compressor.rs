//! Post-process ShareGPT-style agent trajectories into a token budget.
//!
//! Bounded port of upstream `trajectory_compressor.py`: configuration defaults and section
//! mapping, protected head/tail selection, tool-pair boundary snapping, compressed-region
//! planning/assembly, summary request/response shaping and retry fallback, single-trajectory and
//! directory processing, and metrics aggregation. The HuggingFace tokenizer and live provider
//! clients are replaced by injectable [`Tokenizer`] and [`Summarizer`] seams; the default
//! tokenizer uses the upstream `len(text) // 4` fallback and there are no wall-clock sleeps in
//! tests (a [`Sleeper`] seam records retry delays).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::clock::{Clock, SystemClock};

pub const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const SUMMARY_FALLBACK: &str = "[CONTEXT SUMMARY]: [Summary generation failed - previous turns contained tool calls and responses that have been compressed to save context space.]";
pub const SUMMARY_PREFIX: &str = "[CONTEXT SUMMARY]:";
pub const SUMMARY_NOTICE_TEXT: &str =
    "\n\nSome of your previous tool responses may be summarized to preserve context.";

#[derive(Debug, thiserror::Error)]
pub enum TrajectoryError {
    #[error("{0}")]
    Message(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

type Result<T> = std::result::Result<T, TrajectoryError>;

fn err(message: impl Into<String>) -> TrajectoryError {
    TrajectoryError::Message(message.into())
}

/// Configuration for trajectory compression (mirrors upstream `CompressionConfig`).
#[derive(Clone, Debug, PartialEq)]
pub struct CompressionConfig {
    pub tokenizer_name: String,
    pub trust_remote_code: bool,
    pub target_max_tokens: usize,
    pub summary_target_tokens: usize,
    pub protect_first_system: bool,
    pub protect_first_human: bool,
    pub protect_first_gpt: bool,
    pub protect_first_tool: bool,
    pub protect_last_n_turns: usize,
    pub summarization_model: String,
    pub base_url: String,
    pub api_key_env: String,
    pub temperature: f64,
    pub max_retries: usize,
    pub retry_delay: u64,
    pub add_summary_notice: bool,
    pub summary_notice_text: String,
    pub output_suffix: String,
    pub num_workers: usize,
    pub max_concurrent_requests: usize,
    pub skip_under_target: bool,
    pub save_over_limit: bool,
    pub per_trajectory_timeout: u64,
    pub metrics_enabled: bool,
    pub metrics_per_trajectory: bool,
    pub metrics_output_file: String,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            tokenizer_name: "moonshotai/Kimi-K2-Thinking".to_owned(),
            trust_remote_code: true,
            target_max_tokens: 15250,
            summary_target_tokens: 750,
            protect_first_system: true,
            protect_first_human: true,
            protect_first_gpt: true,
            protect_first_tool: true,
            protect_last_n_turns: 4,
            summarization_model: "google/gemini-3-flash-preview".to_owned(),
            base_url: DEFAULT_OPENROUTER_BASE_URL.to_owned(),
            api_key_env: "OPENROUTER_API_KEY".to_owned(),
            temperature: 0.3,
            max_retries: 3,
            retry_delay: 2,
            add_summary_notice: true,
            summary_notice_text: SUMMARY_NOTICE_TEXT.to_owned(),
            output_suffix: "_compressed".to_owned(),
            num_workers: 4,
            max_concurrent_requests: 50,
            skip_under_target: true,
            save_over_limit: true,
            per_trajectory_timeout: 300,
            metrics_enabled: true,
            metrics_per_trajectory: true,
            metrics_output_file: "compression_metrics.json".to_owned(),
        }
    }
}

fn section<'a>(data: &'a Value, name: &str) -> Option<&'a Map<String, Value>> {
    data.get(name).and_then(Value::as_object)
}

fn assign_str(
    target: &mut String,
    data: &Value,
    section_name: &str,
    key: &str,
    keep_default_on_null: bool,
) -> Result<()> {
    let Some(values) = section(data, section_name) else {
        return Ok(());
    };
    let Some(value) = values.get(key) else {
        return Ok(());
    };
    if value.is_null() && keep_default_on_null {
        return Ok(());
    }
    match value.as_str() {
        Some(text) => {
            *target = text.to_owned();
            Ok(())
        }
        None => Err(err(format!(
            "{section_name}.{key} must be a string, got {value}"
        ))),
    }
}

fn assign_u64(target: &mut usize, data: &Value, section_name: &str, key: &str) -> Result<()> {
    let Some(values) = section(data, section_name) else {
        return Ok(());
    };
    let Some(value) = values.get(key) else {
        return Ok(());
    };
    let number = value.as_u64().ok_or_else(|| {
        err(format!(
            "{section_name}.{key} must be a non-negative integer"
        ))
    })?;
    *target = usize::try_from(number).map_err(|_| {
        err(format!(
            "{section_name}.{key} is too large for this platform"
        ))
    })?;
    Ok(())
}

fn assign_bool(target: &mut bool, data: &Value, section_name: &str, key: &str) -> Result<()> {
    let Some(values) = section(data, section_name) else {
        return Ok(());
    };
    let Some(value) = values.get(key) else {
        return Ok(());
    };
    *target = value
        .as_bool()
        .ok_or_else(|| err(format!("{section_name}.{key} must be a boolean")))?;
    Ok(())
}

impl CompressionConfig {
    /// Apply the upstream YAML section mapping to an already-parsed document.
    pub fn apply_sections(&mut self, data: &Value) -> Result<()> {
        if !data.is_object() && !data.is_null() {
            return Err(err("trajectory compression config must be a mapping"));
        }
        assign_str(&mut self.tokenizer_name, data, "tokenizer", "name", false)?;
        assign_bool(
            &mut self.trust_remote_code,
            data,
            "tokenizer",
            "trust_remote_code",
        )?;
        assign_u64(
            &mut self.target_max_tokens,
            data,
            "compression",
            "target_max_tokens",
        )?;
        assign_u64(
            &mut self.summary_target_tokens,
            data,
            "compression",
            "summary_target_tokens",
        )?;
        assign_bool(
            &mut self.protect_first_system,
            data,
            "protected_turns",
            "first_system",
        )?;
        assign_bool(
            &mut self.protect_first_human,
            data,
            "protected_turns",
            "first_human",
        )?;
        assign_bool(
            &mut self.protect_first_gpt,
            data,
            "protected_turns",
            "first_gpt",
        )?;
        assign_bool(
            &mut self.protect_first_tool,
            data,
            "protected_turns",
            "first_tool",
        )?;
        assign_u64(
            &mut self.protect_last_n_turns,
            data,
            "protected_turns",
            "last_n_turns",
        )?;
        assign_str(
            &mut self.summarization_model,
            data,
            "summarization",
            "model",
            false,
        )?;
        assign_str(&mut self.base_url, data, "summarization", "base_url", true)?;
        assign_str(
            &mut self.api_key_env,
            data,
            "summarization",
            "api_key_env",
            false,
        )?;
        if let Some(values) = section(data, "summarization")
            && let Some(value) = values.get("temperature")
        {
            self.temperature = value
                .as_f64()
                .ok_or_else(|| err("summarization.temperature must be a number"))?;
        }
        assign_u64(&mut self.max_retries, data, "summarization", "max_retries")?;
        if let Some(values) = section(data, "summarization")
            && let Some(value) = values.get("retry_delay")
        {
            self.retry_delay = value
                .as_u64()
                .ok_or_else(|| err("summarization.retry_delay must be a non-negative integer"))?;
        }
        assign_bool(
            &mut self.add_summary_notice,
            data,
            "output",
            "add_summary_notice",
        )?;
        assign_str(
            &mut self.summary_notice_text,
            data,
            "output",
            "summary_notice_text",
            false,
        )?;
        assign_str(
            &mut self.output_suffix,
            data,
            "output",
            "output_suffix",
            false,
        )?;
        assign_u64(&mut self.num_workers, data, "processing", "num_workers")?;
        assign_u64(
            &mut self.max_concurrent_requests,
            data,
            "processing",
            "max_concurrent_requests",
        )?;
        assign_bool(
            &mut self.skip_under_target,
            data,
            "processing",
            "skip_under_target",
        )?;
        assign_bool(
            &mut self.save_over_limit,
            data,
            "processing",
            "save_over_limit",
        )?;
        assign_bool(&mut self.metrics_enabled, data, "metrics", "enabled")?;
        assign_bool(
            &mut self.metrics_per_trajectory,
            data,
            "metrics",
            "per_trajectory",
        )?;
        assign_str(
            &mut self.metrics_output_file,
            data,
            "metrics",
            "output_file",
            false,
        )?;
        Ok(())
    }

    pub fn from_value(data: &Value) -> Result<Self> {
        let mut config = Self::default();
        config.apply_sections(data)?;
        Ok(config)
    }
}

/// Metrics for a single trajectory compression (mirrors `TrajectoryMetrics`).
#[derive(Clone, Debug, PartialEq)]
pub struct TrajectoryMetrics {
    pub original_tokens: usize,
    pub compressed_tokens: usize,
    pub tokens_saved: usize,
    pub compression_ratio: f64,
    pub original_turns: usize,
    pub compressed_turns: usize,
    pub turns_removed: usize,
    pub turns_compressed_start_idx: i64,
    pub turns_compressed_end_idx: i64,
    pub turns_in_compressed_region: usize,
    pub was_compressed: bool,
    pub still_over_limit: bool,
    pub skipped_under_target: bool,
    pub summarization_api_calls: usize,
    pub summarization_errors: usize,
}

impl Default for TrajectoryMetrics {
    fn default() -> Self {
        Self {
            original_tokens: 0,
            compressed_tokens: 0,
            tokens_saved: 0,
            compression_ratio: 1.0,
            original_turns: 0,
            compressed_turns: 0,
            turns_removed: 0,
            turns_compressed_start_idx: -1,
            turns_compressed_end_idx: -1,
            turns_in_compressed_region: 0,
            was_compressed: false,
            still_over_limit: false,
            skipped_under_target: false,
            summarization_api_calls: 0,
            summarization_errors: 0,
        }
    }
}

fn round_to(value: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    (value * factor).round() / factor
}

impl TrajectoryMetrics {
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("original_tokens".into(), json!(self.original_tokens));
        map.insert("compressed_tokens".into(), json!(self.compressed_tokens));
        map.insert("tokens_saved".into(), json!(self.tokens_saved));
        map.insert(
            "compression_ratio".into(),
            json!(round_to(self.compression_ratio, 4)),
        );
        map.insert("original_turns".into(), json!(self.original_turns));
        map.insert("compressed_turns".into(), json!(self.compressed_turns));
        map.insert("turns_removed".into(), json!(self.turns_removed));
        map.insert(
            "compression_region".into(),
            json!({
                "start_idx": self.turns_compressed_start_idx,
                "end_idx": self.turns_compressed_end_idx,
                "turns_count": self.turns_in_compressed_region,
            }),
        );
        map.insert("was_compressed".into(), json!(self.was_compressed));
        map.insert("still_over_limit".into(), json!(self.still_over_limit));
        map.insert(
            "skipped_under_target".into(),
            json!(self.skipped_under_target),
        );
        map.insert(
            "summarization_api_calls".into(),
            json!(self.summarization_api_calls),
        );
        map.insert(
            "summarization_errors".into(),
            json!(self.summarization_errors),
        );
        Value::Object(map)
    }
}

fn mean(values: &[f64], default: f64) -> f64 {
    if values.is_empty() {
        default
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

/// Aggregate metrics across all trajectories in a directory run.
#[derive(Clone, Debug, Default)]
pub struct AggregateMetrics {
    pub total_trajectories: usize,
    pub trajectories_compressed: usize,
    pub trajectories_skipped_under_target: usize,
    pub trajectories_still_over_limit: usize,
    pub trajectories_failed: usize,
    pub total_tokens_before: usize,
    pub total_tokens_after: usize,
    pub total_tokens_saved: usize,
    pub total_turns_before: usize,
    pub total_turns_after: usize,
    pub total_turns_removed: usize,
    pub total_summarization_calls: usize,
    pub total_summarization_errors: usize,
    /// Number of entries dropped by the per-trajectory timeout seam (also counted in
    /// `trajectories_failed`; not serialized to keep upstream metric shapes).
    pub timeouts: usize,
    pub compression_ratios: Vec<f64>,
    pub tokens_saved_list: Vec<usize>,
    pub turns_removed_list: Vec<usize>,
    pub processing_start_time: String,
    pub processing_end_time: String,
    pub processing_duration_seconds: f64,
}

impl AggregateMetrics {
    pub fn add_trajectory_metrics(&mut self, metrics: &TrajectoryMetrics) {
        self.total_trajectories += 1;
        self.total_tokens_before += metrics.original_tokens;
        self.total_tokens_after += metrics.compressed_tokens;
        self.total_tokens_saved += metrics.tokens_saved;
        self.total_turns_before += metrics.original_turns;
        self.total_turns_after += metrics.compressed_turns;
        self.total_turns_removed += metrics.turns_removed;
        self.total_summarization_calls += metrics.summarization_api_calls;
        self.total_summarization_errors += metrics.summarization_errors;
        if metrics.was_compressed {
            self.trajectories_compressed += 1;
            self.compression_ratios.push(metrics.compression_ratio);
            self.tokens_saved_list.push(metrics.tokens_saved);
            self.turns_removed_list.push(metrics.turns_removed);
        }
        if metrics.skipped_under_target {
            self.trajectories_skipped_under_target += 1;
        }
        if metrics.still_over_limit {
            self.trajectories_still_over_limit += 1;
        }
    }

    pub fn to_value(&self) -> Value {
        let ratios: Vec<f64> = self.compression_ratios.clone();
        let saved: Vec<f64> = self
            .tokens_saved_list
            .iter()
            .map(|value| *value as f64)
            .collect();
        let turns: Vec<f64> = self
            .turns_removed_list
            .iter()
            .map(|value| *value as f64)
            .collect();
        json!({
            "summary": {
                "total_trajectories": self.total_trajectories,
                "trajectories_compressed": self.trajectories_compressed,
                "trajectories_skipped_under_target": self.trajectories_skipped_under_target,
                "trajectories_still_over_limit": self.trajectories_still_over_limit,
                "trajectories_failed": self.trajectories_failed,
                "compression_rate": round_to(self.trajectories_compressed as f64 / self.total_trajectories.max(1) as f64, 4),
            },
            "tokens": {
                "total_before": self.total_tokens_before,
                "total_after": self.total_tokens_after,
                "total_saved": self.total_tokens_saved,
                "overall_compression_ratio": round_to(self.total_tokens_after as f64 / self.total_tokens_before.max(1) as f64, 4),
            },
            "turns": {
                "total_before": self.total_turns_before,
                "total_after": self.total_turns_after,
                "total_removed": self.total_turns_removed,
            },
            "averages": {
                "avg_compression_ratio": round_to(mean(&ratios, 1.0), 4),
                "avg_tokens_saved_per_compressed": round_to(mean(&saved, 0.0), 1),
                "avg_turns_removed_per_compressed": round_to(mean(&turns, 0.0), 2),
            },
            "summarization": {
                "total_api_calls": self.total_summarization_calls,
                "total_errors": self.total_summarization_errors,
                "success_rate": round_to(1.0 - (self.total_summarization_errors as f64 / self.total_summarization_calls.max(1) as f64), 4),
            },
            "processing": {
                "start_time": self.processing_start_time,
                "end_time": self.processing_end_time,
                "duration_seconds": round_to(self.processing_duration_seconds, 2),
            },
        })
    }
}

/// Token counting seam. Production hosts can bind a real tokenizer; the default mirrors the
/// upstream fallback (`len(text) // 4`, using Unicode scalar lengths like Python `len`).
pub trait Tokenizer: Send + Sync {
    fn count_tokens(&self, text: &str) -> usize;
}

#[derive(Clone, Debug, Default)]
pub struct ApproxTokenizer;

impl Tokenizer for ApproxTokenizer {
    fn count_tokens(&self, text: &str) -> usize {
        text.chars().count() / 4
    }
}

/// One summarization chat message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SummaryMessage {
    pub role: String,
    pub content: String,
}

/// The complete request handed to the summarization seam (mirrors `_summary_request` kwargs).
#[derive(Clone, Debug, PartialEq)]
pub struct SummaryRequest {
    pub model: String,
    pub messages: Vec<SummaryMessage>,
    pub max_tokens: usize,
    /// Effective temperature; `None` means the provider contract omits the key.
    pub temperature: Option<f64>,
    pub provider: String,
    pub use_call_llm: bool,
}

/// Summarization seam: return the raw assistant content and finish reason (`"length"` fails).
pub trait Summarizer: Send + Sync {
    fn summarize(&self, request: &SummaryRequest) -> Result<SummaryOutput>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SummaryOutput {
    pub content: String,
    pub finish_reason: Option<String>,
}

/// Injectable retry wait seam so tests never sleep.
pub trait Sleeper: Send + Sync {
    fn sleep(&self, seconds: f64);
}

#[derive(Clone, Debug, Default)]
pub struct NoopSleeper;

impl Sleeper for NoopSleeper {
    fn sleep(&self, _seconds: f64) {}
}

#[derive(Clone, Debug, Default)]
pub struct ThreadSleeper;

impl Sleeper for ThreadSleeper {
    fn sleep(&self, seconds: f64) {
        if seconds > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
        }
    }
}

/// Encoding/decoding tokenizer seam (HuggingFace `AutoTokenizer.encode/decode` stand-in).
pub trait EncodingTokenizer: Tokenizer {
    fn encode(&self, text: &str) -> Vec<u32>;
    fn decode(&self, tokens: &[u32]) -> String;
}

/// Named-tokenizer loading seam (`AutoTokenizer.from_pretrained` stand-in).
pub trait TokenizerLoader: Send + Sync {
    fn load(&self, name: &str, trust_remote_code: bool) -> Result<Arc<dyn Tokenizer>>;
}

/// Loads the deterministic `len(text) // 4` fallback tokenizer for any non-empty name.
#[derive(Clone, Debug, Default)]
pub struct ApproxTokenizerLoader;

impl TokenizerLoader for ApproxTokenizerLoader {
    fn load(&self, name: &str, _trust_remote_code: bool) -> Result<Arc<dyn Tokenizer>> {
        if name.trim().is_empty() {
            return Err(err("tokenizer name must not be empty"));
        }
        Ok(Arc::new(ApproxTokenizer))
    }
}

/// Summarization transport selected by provider routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SummaryRouteKind {
    /// Known provider routed through `call_llm` / provider client resolution.
    CallLlm,
    /// Custom OpenAI-compatible endpoint using `base_url` + `api_key_env`.
    OpenAiCompatible,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SummaryProviderRoute {
    pub provider: String,
    pub kind: SummaryRouteKind,
    pub use_call_llm: bool,
    pub base_url: String,
    pub chat_completions_url: String,
    pub api_key_env: String,
}

/// Normalize dual-surface Anthropic base URLs to their OpenAI-compatible sibling
/// (`agent/auxiliary_openai_url.py::_to_openai_base_url` bounded host set).
pub fn openai_compatible_base_url(base_url: &str) -> String {
    let url = base_url.trim().trim_end_matches('/').to_owned();
    if let Some(stripped) = url.strip_suffix("/anthropic") {
        if base_url_host_matches(&url, "open.bigmodel.cn")
            || base_url_host_matches(&url, "api.z.ai")
        {
            return format!("{stripped}/coding/paas/v4");
        }
        if base_url_host_matches(&url, "minimaxi.com")
            || base_url_host_matches(&url, "minimax.io")
            || base_url_host_matches(&url, "minimax.chat")
        {
            return format!("{stripped}/v1");
        }
        return url;
    }
    if base_url_host_matches(&url, "api.kimi.com") && url.ends_with("/coding") {
        return format!("{url}/v1");
    }
    url
}

/// Resolve the summarization route for a config (`_init_summarizer` / `_summary_request`).
pub fn resolve_summary_route(config: &CompressionConfig) -> SummaryProviderRoute {
    let provider = detect_provider(&config.base_url);
    let use_call_llm = !provider.is_empty();
    let (kind, base_url) = if use_call_llm {
        (
            SummaryRouteKind::CallLlm,
            config.base_url.trim().trim_end_matches('/').to_owned(),
        )
    } else {
        (
            SummaryRouteKind::OpenAiCompatible,
            openai_compatible_base_url(&config.base_url),
        )
    };
    let chat_completions_url = if kind == SummaryRouteKind::OpenAiCompatible {
        format!("{}/chat/completions", base_url.trim_end_matches('/'))
    } else {
        base_url.clone()
    };
    SummaryProviderRoute {
        provider: provider.to_owned(),
        kind,
        use_call_llm,
        base_url,
        chat_completions_url,
        api_key_env: config.api_key_env.clone(),
    }
}

/// Request handed to an injectable provider transport (`chat.completions.create` or call_llm).
#[derive(Clone, Debug, PartialEq)]
pub struct SummaryHttpRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

/// Build the provider request body/headers. CallLlm routes omit `temperature` from the create
/// kwargs like upstream (`_summary_request`); custom endpoints include the effective temperature.
pub fn summary_http_request(
    route: &SummaryProviderRoute,
    request: &SummaryRequest,
    api_key: Option<&str>,
) -> Result<SummaryHttpRequest> {
    let mut body = Map::new();
    body.insert("model".into(), Value::String(request.model.clone()));
    body.insert(
        "messages".into(),
        Value::Array(
            request
                .messages
                .iter()
                .map(|message| json!({"role": message.role, "content": message.content}))
                .collect(),
        ),
    );
    body.insert("max_tokens".into(), json!(request.max_tokens));
    if route.kind == SummaryRouteKind::OpenAiCompatible
        && let Some(temperature) = request.temperature
    {
        body.insert("temperature".into(), json!(temperature));
    }
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        headers.insert("authorization".to_owned(), format!("Bearer {key}"));
    }
    Ok(SummaryHttpRequest {
        method: "POST".to_owned(),
        url: route.chat_completions_url.clone(),
        headers,
        body: Value::Object(body),
    })
}

/// Injectable provider transport seam (no network in tests).
pub trait SummaryProviderTransport: Send + Sync {
    fn send(
        &self,
        route: &SummaryProviderRoute,
        request: &SummaryHttpRequest,
    ) -> Result<SummaryOutput>;
}

/// Credential/configuration lookup seam for provider routing.
pub trait ProviderCredentials: Send + Sync {
    fn is_configured(&self, provider: &str, model: &str) -> bool;
    fn env(&self, name: &str) -> Option<String>;
}

/// Readiness policy mirrored from `_init_summarizer`: known providers require a configured
/// client, custom endpoints require `api_key_env`.
pub fn resolve_provider_api_key(
    config: &CompressionConfig,
    route: &SummaryProviderRoute,
    credentials: &dyn ProviderCredentials,
) -> Result<Option<String>> {
    if route.use_call_llm {
        if !credentials.is_configured(&route.provider, &config.summarization_model) {
            return Err(err(format!(
                "Provider '{}' is not configured. Check your API key or run: hermes setup",
                route.provider
            )));
        }
        return Ok(None);
    }
    let value = credentials.env(&config.api_key_env).unwrap_or_default();
    if value.is_empty() {
        return Err(err(format!(
            "Missing API key. Set {} environment variable.",
            config.api_key_env
        )));
    }
    Ok(Some(value))
}

/// Summarizer backed by provider routing and an injectable transport.
pub struct ProviderRoutedSummarizer {
    pub route: SummaryProviderRoute,
    pub transport: Arc<dyn SummaryProviderTransport>,
    pub api_key: Option<String>,
}

impl ProviderRoutedSummarizer {
    pub fn new(
        config: &CompressionConfig,
        credentials: &dyn ProviderCredentials,
        transport: Arc<dyn SummaryProviderTransport>,
    ) -> Result<Self> {
        let route = resolve_summary_route(config);
        let api_key = resolve_provider_api_key(config, &route, credentials)?;
        Ok(Self {
            route,
            transport,
            api_key,
        })
    }
}

impl Summarizer for ProviderRoutedSummarizer {
    fn summarize(&self, request: &SummaryRequest) -> Result<SummaryOutput> {
        let http = summary_http_request(&self.route, request, self.api_key.as_deref())?;
        self.transport.send(&self.route, &http)
    }
}

fn base_url_parts(base_url: &str) -> Option<(String, String)> {
    let raw = base_url.trim();
    if raw.is_empty() {
        return None;
    }
    let normalized = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("//{raw}")
    };
    let after_scheme = normalized
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or_else(|| normalized.strip_prefix("//").unwrap_or(&normalized));
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, right)| right)
        .unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
            .split_once(']')
            .map(|(inside, _)| format!("{inside}]"))
            .unwrap_or_else(|| host_port.to_owned())
    } else {
        host_port.split(':').next().unwrap_or("").to_owned()
    };
    let host = host.to_lowercase();
    let host = host.trim_end_matches('.').to_owned();
    let path_start = after_scheme.find('/').map(|index| &after_scheme[index..]);
    let path = path_start
        .unwrap_or("")
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_lowercase();
    let path = path.trim_end_matches('/').to_owned();
    Some((host, path))
}

/// Upstream `utils.urls.base_url_hostname`.
pub fn base_url_hostname(base_url: &str) -> String {
    base_url_parts(base_url)
        .map(|(host, _)| host)
        .unwrap_or_default()
}

/// Upstream `utils.urls.base_url_path`.
pub fn base_url_path(base_url: &str) -> String {
    base_url_parts(base_url)
        .map(|(_, path)| path)
        .unwrap_or_default()
}

/// Upstream `utils.urls.base_url_host_matches`: exact host or a subdomain.
pub fn base_url_host_matches(base_url: &str, domain: &str) -> bool {
    let hostname = base_url_hostname(base_url);
    let domain = domain.trim().to_lowercase();
    let domain = domain.trim_end_matches('.');
    !hostname.is_empty()
        && !domain.is_empty()
        && (hostname == domain || hostname.ends_with(&format!(".{domain}")))
}

pub const PROVIDER_HOSTS: &[(&str, &str)] = &[
    ("openrouter.ai", "openrouter"),
    ("nousresearch.com", "nous"),
    ("z.ai", "zai"),
    ("moonshot.ai", "kimi-coding"),
    ("moonshot.cn", "kimi-coding"),
    ("api.kimi.com", "kimi-coding"),
    ("arcee.ai", "arcee"),
    ("minimaxi.com", "minimax-cn"),
    ("minimax.io", "minimax"),
];

/// Provider name for a configured `base_url`, or `""` when unknown (`_detect_provider`).
pub fn detect_provider(base_url: &str) -> &'static str {
    let url = base_url;
    if base_url_hostname(url) == "chatgpt.com" && base_url_path(url).contains("/backend-api/codex")
    {
        return "codex";
    }
    PROVIDER_HOSTS
        .iter()
        .find_map(|(host, provider)| base_url_host_matches(url, host).then_some(*provider))
        .unwrap_or("")
}

fn bare_model(model: &str) -> String {
    model
        .trim()
        .to_lowercase()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_owned()
}

fn is_kimi_model(model: &str) -> bool {
    let bare = bare_model(model);
    bare == "kimi" || bare.starts_with("kimi-")
}

fn is_openai_default_temperature_only(model: &str) -> bool {
    let bare = bare_model(model);
    (bare.starts_with("gpt-5") && !bare.starts_with("gpt-5-chat"))
        || bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
}

fn is_gemini_sampling_deprecated(model: &str) -> bool {
    let bare = bare_model(model);
    let Some(rest) = bare.strip_prefix("gemini-") else {
        return false;
    };
    let digits: String = rest
        .chars()
        .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
        .collect();
    let mut parts = digits.split('.').filter(|part| !part.is_empty());
    let major = parts.next().and_then(|part| part.parse::<u64>().ok());
    let minor = parts
        .next()
        .and_then(|part| part.parse::<u64>().ok())
        .unwrap_or(0);
    major.is_some_and(|major| major > 3 || (major == 3 && minor >= 6))
}

/// Effective temperature for a summarization call: `None` omits the key entirely.
pub fn effective_temperature_for_model(
    model: &str,
    requested_temperature: Option<f64>,
    _base_url: Option<&str>,
) -> Option<f64> {
    if is_kimi_model(model)
        || is_openai_default_temperature_only(model)
        || is_gemini_sampling_deprecated(model)
    {
        return None;
    }
    if bare_model(model) == "trinity-large-thinking" {
        return Some(0.5);
    }
    requested_temperature
}

/// Normalize a summary reply: fail on `finish_reason=length`, prefix `[CONTEXT SUMMARY]:` once.
pub fn finish_summary(finish_reason: Option<&str>, content: Option<&str>) -> Result<String> {
    if finish_reason
        .map(|reason| reason.trim().to_lowercase() == "length")
        .unwrap_or(false)
    {
        return Err(err(
            "trajectory summarization hit the output token cap (finish_reason=length); summary is incomplete",
        ));
    }
    let text = content.unwrap_or("").trim();
    if text.starts_with(SUMMARY_PREFIX) {
        return Ok(text.to_owned());
    }
    if text.is_empty() {
        return Ok(SUMMARY_PREFIX.to_owned());
    }
    Ok(format!("{SUMMARY_PREFIX} {text}"))
}

fn turn_from(turn: &Value) -> &str {
    turn.get("from").and_then(Value::as_str).unwrap_or("")
}

fn turn_value(turn: &Value) -> &str {
    turn.get("value").and_then(Value::as_str).unwrap_or("")
}

/// Deterministic backoff matching upstream `jittered_backoff`'s exponential schedule (without
/// random jitter, so tests and fixtures are reproducible).
pub fn backoff_delay(attempt: usize, base_delay: f64, max_delay: f64) -> f64 {
    if base_delay <= 0.0 {
        return max_delay;
    }
    let exponent = attempt.saturating_sub(1) as u32;
    let delay = if exponent >= 63 {
        max_delay
    } else {
        (base_delay * 2f64.powi(exponent as i32)).min(max_delay)
    };
    delay.max(0.0)
}

/// `_extract_turn_content_for_summary`: format turns for the summarization prompt.
pub fn extract_turn_content_for_summary(trajectory: &[Value], start: usize, end: usize) -> String {
    let mut parts = Vec::new();
    for (index, turn) in trajectory.iter().enumerate().take(end).skip(start) {
        let raw = turn_value(turn);
        let value = if raw.chars().count() > 3000 {
            crate::compaction::marker::elide_middle(raw, 1500, 500)
        } else {
            raw.to_owned()
        };
        let role = turn_from(turn);
        let role = if role.is_empty() {
            "unknown".to_owned()
        } else {
            role.to_uppercase()
        };
        parts.push(format!("[Turn {index} - {role}]:\n{value}"));
    }
    parts.join("\n\n")
}

/// Summary prompt template (exact upstream wording).
pub fn summary_prompt(content: &str, summary_target_tokens: usize) -> String {
    format!(
        "Summarize the following agent conversation turns concisely. This summary will replace these turns in the conversation history.\n\nWrite the summary from a neutral perspective describing what the assistant did and learned. Include:\n1. What actions the assistant took (tool calls, searches, file operations)\n2. Key information or results obtained\n3. Any important decisions or findings\n4. Relevant data, file names, values, or outputs\n\nKeep the summary factual and informative. Target approximately {summary_target_tokens} tokens.\n\n---\nTURNS TO SUMMARIZE:\n{content}\n---\n\nWrite only the summary, starting with \"[CONTEXT SUMMARY]:\" prefix."
    )
}

/// `_find_protected_indices`: first system/human/gpt/tool turns and the trailing N turns.
pub fn find_protected_indices(
    config: &CompressionConfig,
    trajectory: &[Value],
) -> (BTreeSet<usize>, usize, usize) {
    let n = trajectory.len();
    let mut first_seen: BTreeMap<String, usize> = BTreeMap::new();
    for (index, turn) in trajectory.iter().enumerate() {
        let role = turn_from(turn).to_owned();
        first_seen.entry(role).or_insert(index);
    }
    let mut protected = BTreeSet::new();
    for (role, enabled) in [
        ("system", config.protect_first_system),
        ("human", config.protect_first_human),
        ("gpt", config.protect_first_gpt),
        ("tool", config.protect_first_tool),
    ] {
        if enabled && let Some(index) = first_seen.get(role) {
            protected.insert(*index);
        }
    }
    let tail_start = n.saturating_sub(config.protect_last_n_turns);
    protected.extend(tail_start..n);
    let half = n / 2;
    let head_protected: Vec<usize> = protected
        .iter()
        .copied()
        .filter(|idx| *idx < half)
        .collect();
    let tail_protected: Vec<usize> = protected
        .iter()
        .copied()
        .filter(|idx| *idx >= half)
        .collect();
    let start = head_protected
        .iter()
        .copied()
        .max()
        .map_or(0, |index| index + 1);
    let end = tail_protected.iter().copied().min().unwrap_or(n);
    (protected, start, end)
}

/// `_snap_boundary`: move a boundary off an orphaned `tool` turn (prefer forward).
pub fn snap_boundary(
    trajectory: &[Value],
    index: usize,
    min_index: usize,
    max_index: usize,
) -> usize {
    let clean = |position: usize| -> bool {
        position >= trajectory.len() || turn_from(&trajectory[position]) != "tool"
    };
    let mut forward = index;
    while forward < max_index && !clean(forward) {
        forward += 1;
    }
    if clean(forward) {
        return forward;
    }
    let mut backward = index;
    while backward > min_index && !clean(backward) {
        backward -= 1;
    }
    backward
}

/// Format a JSON value like Python `json.dumps(value, ensure_ascii=False)` (default separators
/// `", "` / `": "`, raw non-ASCII text, Python control-character escapes). Object key order follows
/// the `serde_json` map ordering in this build.
pub fn python_json_dumps(value: &Value) -> String {
    fn write_string(out: &mut String, text: &str) {
        out.push('"');
        for ch in text.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{08}' => out.push_str("\\b"),
                '\u{09}' => out.push_str("\\t"),
                '\u{0a}' => out.push_str("\\n"),
                '\u{0c}' => out.push_str("\\f"),
                '\u{0d}' => out.push_str("\\r"),
                ch if (ch as u32) < 0x20 => {
                    out.push_str(&format!("\\u{:04x}", ch as u32));
                }
                ch => out.push(ch),
            }
        }
        out.push('"');
    }
    fn write(out: &mut String, value: &Value) {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(true) => out.push_str("true"),
            Value::Bool(false) => out.push_str("false"),
            Value::Number(number) => out.push_str(&number.to_string()),
            Value::String(text) => write_string(out, text),
            Value::Array(values) => {
                out.push('[');
                for (index, item) in values.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    write(out, item);
                }
                out.push(']');
            }
            Value::Object(map) => {
                out.push('{');
                for (index, (key, item)) in map.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    write_string(out, key);
                    out.push_str(": ");
                    write(out, item);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    write(&mut out, value);
    out
}

/// One entry to compress in a directory run.
#[derive(Clone, Debug)]
pub struct TrajectoryTask {
    pub file_path: PathBuf,
    pub entry_index: usize,
    pub entry: Value,
}

/// Deterministic per-trajectory result produced by a scheduler.
#[derive(Clone, Debug)]
pub enum TrajectoryOutcome {
    Processed {
        entry: Value,
        metrics: TrajectoryMetrics,
    },
    /// Processing raised an error; the original entry is kept and counted as failed.
    Failed { entry: Value, error: Option<String> },
    /// Per-trajectory timeout; the entry is dropped and counted as failed + timed out.
    TimedOut,
}

/// Injectable concurrent-directory processing seam.
///
/// Implementations may run tasks in parallel, but must return one outcome per input task in input
/// order; callers aggregate metrics and write outputs deterministically in that order.
pub trait TrajectoryScheduler: Send + Sync {
    fn run_tasks(
        &self,
        tasks: &[TrajectoryTask],
        timeout_seconds: u64,
        worker: &TrajectoryWorker,
    ) -> Vec<TrajectoryOutcome>;
}

pub type TrajectoryWorker =
    Arc<dyn Fn(&TrajectoryTask) -> Result<(Value, TrajectoryMetrics)> + Send + Sync>;

/// Sequential scheduler (no timeout enforcement; useful for deterministic hosts).
#[derive(Clone, Debug, Default)]
pub struct SequentialTrajectoryScheduler;

impl TrajectoryScheduler for SequentialTrajectoryScheduler {
    fn run_tasks(
        &self,
        tasks: &[TrajectoryTask],
        _timeout_seconds: u64,
        worker: &TrajectoryWorker,
    ) -> Vec<TrajectoryOutcome> {
        tasks
            .iter()
            .map(|task| match worker(task) {
                Ok((entry, metrics)) => TrajectoryOutcome::Processed { entry, metrics },
                Err(error) => TrajectoryOutcome::Failed {
                    entry: task.entry.clone(),
                    error: Some(error.to_string()),
                },
            })
            .collect()
    }
}

struct ConcurrencyGate {
    max: usize,
    active: Mutex<usize>,
    wake: Condvar,
}

impl ConcurrencyGate {
    fn new(max: usize) -> Self {
        Self {
            max: max.max(1),
            active: Mutex::new(0),
            wake: Condvar::new(),
        }
    }

    fn acquire(self: &Arc<Self>) -> ConcurrencyPermit {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *active >= self.max {
            active = self
                .wake
                .wait(active)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *active += 1;
        ConcurrencyPermit {
            gate: self.clone(),
            released: Arc::new(AtomicBool::new(false)),
        }
    }
}

struct ConcurrencyPermit {
    gate: Arc<ConcurrencyGate>,
    released: Arc<AtomicBool>,
}

impl ConcurrencyPermit {
    fn release(&self) {
        if self
            .released
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let mut active = self
                .gate
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *active = active.saturating_sub(1);
            self.gate.wake.notify_one();
        }
    }
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        self.release();
    }
}

enum SchedulerEvent {
    Started(usize),
    Finished(usize, TrajectoryOutcome),
}

/// Bounded concurrent scheduler using native threads and a concurrency gate.
///
/// `timeout_seconds > 0` enforces `per_trajectory_timeout`: a started task that does not finish in
/// time is marked [`TrajectoryOutcome::TimedOut`], its gate permit is released so queued tasks can
/// start, and its worker result is ignored. Completed workers are joined; a timed-out worker is
/// detached (cooperative timeout; the sync [`Summarizer`] seam cannot be forcibly killed).
#[derive(Clone, Debug)]
pub struct ThreadTrajectoryScheduler {
    pub max_workers: usize,
}

impl ThreadTrajectoryScheduler {
    pub fn new(max_workers: usize) -> Self {
        Self {
            max_workers: max_workers.max(1),
        }
    }
}

impl TrajectoryScheduler for ThreadTrajectoryScheduler {
    fn run_tasks(
        &self,
        tasks: &[TrajectoryTask],
        timeout_seconds: u64,
        worker: &TrajectoryWorker,
    ) -> Vec<TrajectoryOutcome> {
        if tasks.is_empty() {
            return Vec::new();
        }
        let gate = Arc::new(ConcurrencyGate::new(self.max_workers.min(tasks.len())));
        let (sender, receiver) = mpsc::channel::<SchedulerEvent>();
        let mut handles = Vec::with_capacity(tasks.len());
        for (index, task) in tasks.iter().cloned().enumerate() {
            let gate = gate.clone();
            let worker = worker.clone();
            let sender = sender.clone();
            handles.push(thread::spawn(move || {
                let permit = gate.acquire();
                if sender.send(SchedulerEvent::Started(index)).is_err() {
                    permit.release();
                    return;
                }
                let outcome = match worker(&task) {
                    Ok((entry, metrics)) => TrajectoryOutcome::Processed { entry, metrics },
                    Err(error) => TrajectoryOutcome::Failed {
                        entry: task.entry.clone(),
                        error: Some(error.to_string()),
                    },
                };
                let _ = sender.send(SchedulerEvent::Finished(index, outcome));
                permit.release();
            }));
        }
        drop(sender);
        let mut outcomes: Vec<Option<TrajectoryOutcome>> = (0..tasks.len()).map(|_| None).collect();
        let mut started_at: Vec<Option<Instant>> = vec![None; tasks.len()];
        let mut resolved = 0usize;
        let timeout = (timeout_seconds > 0).then(|| Duration::from_secs(timeout_seconds));
        while resolved < tasks.len() {
            let now = Instant::now();
            let next_deadline = timeout.and_then(|timeout| {
                started_at
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| outcomes[*index].is_none())
                    .filter_map(|(_, started)| started.map(|at| at + timeout))
                    .min()
            });
            let wait = next_deadline.map(|deadline| deadline.saturating_duration_since(now));
            let event = match wait {
                Some(wait) => receiver.recv_timeout(wait),
                None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match event {
                Ok(SchedulerEvent::Started(index)) => {
                    started_at[index] = Some(Instant::now());
                }
                Ok(SchedulerEvent::Finished(index, outcome)) => {
                    if outcomes[index].is_none() {
                        outcomes[index] = Some(outcome);
                        resolved += 1;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(timeout) = timeout {
                        let now = Instant::now();
                        for index in 0..tasks.len() {
                            if outcomes[index].is_none()
                                && let Some(started) = started_at[index]
                                && now.duration_since(started) >= timeout
                            {
                                outcomes[index] = Some(TrajectoryOutcome::TimedOut);
                                resolved += 1;
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    for (index, slot) in outcomes.iter_mut().enumerate() {
                        if slot.is_none() {
                            *slot = Some(TrajectoryOutcome::Failed {
                                entry: tasks[index].entry.clone(),
                                error: Some("trajectory worker channel closed".to_owned()),
                            });
                            resolved += 1;
                        }
                    }
                }
            }
        }
        for (index, handle) in handles.into_iter().enumerate() {
            if matches!(outcomes[index], Some(TrajectoryOutcome::TimedOut)) {
                // Cooperative cancellation: detach the stuck worker; its result is ignored.
                drop(handle);
            } else {
                let _ = handle.join();
            }
        }
        outcomes
            .into_iter()
            .map(|outcome| outcome.unwrap_or(TrajectoryOutcome::TimedOut))
            .collect()
    }
}

/// One compressor instance with injectable tokenizer/summarizer/sleeper/clock seams.
pub struct TrajectoryCompressor {
    pub config: CompressionConfig,
    pub tokenizer: Arc<dyn Tokenizer>,
    pub summarizer: Arc<dyn Summarizer>,
    pub sleeper: Arc<dyn Sleeper>,
    pub clock: Arc<dyn Clock>,
    pub encoder: Option<Arc<dyn EncodingTokenizer>>,
    pub scheduler: Arc<dyn TrajectoryScheduler>,
    pub aggregate_metrics: AggregateMetrics,
}

impl TrajectoryCompressor {
    pub fn new(
        config: CompressionConfig,
        tokenizer: Arc<dyn Tokenizer>,
        summarizer: Arc<dyn Summarizer>,
    ) -> Self {
        let scheduler: Arc<dyn TrajectoryScheduler> = Arc::new(ThreadTrajectoryScheduler::new(
            config.max_concurrent_requests.max(1),
        ));
        Self {
            config,
            tokenizer,
            summarizer,
            sleeper: Arc::new(NoopSleeper),
            clock: Arc::new(SystemClock),
            encoder: None,
            scheduler,
            aggregate_metrics: AggregateMetrics::default(),
        }
    }

    /// Load the configured tokenizer through an injectable loader before constructing.
    pub fn from_loader(
        config: CompressionConfig,
        loader: &dyn TokenizerLoader,
        summarizer: Arc<dyn Summarizer>,
    ) -> Result<Self> {
        let tokenizer = loader.load(&config.tokenizer_name, config.trust_remote_code)?;
        Ok(Self::new(config, tokenizer, summarizer))
    }

    pub fn with_sleeper(mut self, sleeper: Arc<dyn Sleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_encoder(mut self, encoder: Arc<dyn EncodingTokenizer>) -> Self {
        self.encoder = Some(encoder);
        self
    }

    pub fn with_scheduler(mut self, scheduler: Arc<dyn TrajectoryScheduler>) -> Self {
        self.scheduler = scheduler;
        self
    }

    pub fn encode_text(&self, text: &str) -> Result<Vec<u32>> {
        let encoder = self
            .encoder
            .as_ref()
            .ok_or_else(|| err("no encoding tokenizer configured"))?;
        Ok(encoder.encode(text))
    }

    pub fn decode_tokens(&self, tokens: &[u32]) -> Result<String> {
        let encoder = self
            .encoder
            .as_ref()
            .ok_or_else(|| err("no encoding tokenizer configured"))?;
        Ok(encoder.decode(tokens))
    }

    fn processing_clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            tokenizer: self.tokenizer.clone(),
            summarizer: self.summarizer.clone(),
            sleeper: self.sleeper.clone(),
            clock: self.clock.clone(),
            encoder: self.encoder.clone(),
            scheduler: self.scheduler.clone(),
            aggregate_metrics: AggregateMetrics::default(),
        }
    }

    pub fn count_tokens(&self, text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        if let Some(encoder) = &self.encoder {
            return encoder.encode(text).len();
        }
        self.tokenizer.count_tokens(text)
    }

    pub fn count_turn_tokens(&self, trajectory: &[Value]) -> Vec<usize> {
        trajectory
            .iter()
            .map(|turn| self.count_tokens(turn_value(turn)))
            .collect()
    }

    pub fn count_trajectory_tokens(&self, trajectory: &[Value]) -> usize {
        self.count_turn_tokens(trajectory).into_iter().sum()
    }

    pub fn find_protected_indices(&self, trajectory: &[Value]) -> (BTreeSet<usize>, usize, usize) {
        find_protected_indices(&self.config, trajectory)
    }

    pub fn snap_boundary(
        &self,
        trajectory: &[Value],
        index: usize,
        min_index: usize,
        max_index: usize,
    ) -> usize {
        snap_boundary(trajectory, index, min_index, max_index)
    }

    pub fn extract_turn_content_for_summary(
        &self,
        trajectory: &[Value],
        start: usize,
        end: usize,
    ) -> String {
        extract_turn_content_for_summary(trajectory, start, end)
    }

    pub fn summary_prompt(&self, content: &str) -> String {
        summary_prompt(content, self.config.summary_target_tokens)
    }

    pub fn summary_request(&self, prompt: &str) -> SummaryRequest {
        let provider = detect_provider(&self.config.base_url);
        let temperature = effective_temperature_for_model(
            &self.config.summarization_model,
            Some(self.config.temperature),
            Some(&self.config.base_url),
        );
        SummaryRequest {
            model: self.config.summarization_model.clone(),
            messages: vec![SummaryMessage {
                role: "user".to_owned(),
                content: prompt.to_owned(),
            }],
            max_tokens: self.config.summary_target_tokens * 2,
            temperature,
            provider: provider.to_owned(),
            use_call_llm: !provider.is_empty(),
        }
    }

    /// Choose the `[start, until)` region to summarize, or `None` if nothing should compress.
    pub fn plan_compression(
        &self,
        trajectory: &[Value],
        metrics: &mut TrajectoryMetrics,
    ) -> Option<(usize, usize)> {
        let cfg = &self.config;
        let turn_tokens = self.count_turn_tokens(trajectory);
        let total_tokens: usize = turn_tokens.iter().sum();
        metrics.original_turns = trajectory.len();
        metrics.compressed_turns = trajectory.len();
        metrics.original_tokens = total_tokens;
        metrics.compressed_tokens = total_tokens;
        if total_tokens <= cfg.target_max_tokens {
            metrics.skipped_under_target = true;
            return None;
        }
        metrics.still_over_limit = true;
        let (_, raw_start, end) = self.find_protected_indices(trajectory);
        let start = self.snap_boundary(trajectory, raw_start, raw_start, end);
        if start >= end {
            return None;
        }
        let target_tokens_to_compress =
            total_tokens - cfg.target_max_tokens + cfg.summary_target_tokens;
        let mut accumulated = 0usize;
        let mut until = start;
        for (index, tokens) in turn_tokens.iter().enumerate().take(end).skip(start) {
            accumulated += *tokens;
            until = index + 1;
            if accumulated >= target_tokens_to_compress {
                break;
            }
        }
        if accumulated < target_tokens_to_compress && until < end {
            until = end;
        }
        let until = self.snap_boundary(trajectory, until, start, end);
        if until <= start
            || turn_tokens
                .get(start..until)
                .map(|slice| slice.iter().sum::<usize>())
                .unwrap_or(0)
                <= cfg.summary_target_tokens
        {
            return None;
        }
        metrics.turns_compressed_start_idx = start as i64;
        metrics.turns_compressed_end_idx = until as i64;
        metrics.turns_in_compressed_region = until - start;
        Some((start, until))
    }

    pub fn assemble_compressed(
        &self,
        trajectory: &[Value],
        start: usize,
        until: usize,
        summary: &str,
        metrics: &mut TrajectoryMetrics,
    ) -> Vec<Value> {
        let mut compressed = Vec::new();
        for turn in trajectory.iter().take(start) {
            let mut copy = turn.clone();
            if turn_from(&copy) == "system"
                && self.config.add_summary_notice
                && let Some(object) = copy.as_object_mut()
            {
                let updated = format!(
                    "{}{}",
                    object.get("value").and_then(Value::as_str).unwrap_or(""),
                    self.config.summary_notice_text
                );
                object.insert("value".into(), Value::String(updated));
            }
            compressed.push(copy);
        }
        compressed.push(json!({"from": "human", "value": summary}));
        for turn in trajectory.iter().skip(until) {
            compressed.push(turn.clone());
        }
        metrics.compressed_turns = compressed.len();
        metrics.compressed_tokens = self.count_trajectory_tokens(&compressed);
        metrics.turns_removed = metrics
            .original_turns
            .saturating_sub(metrics.compressed_turns);
        metrics.tokens_saved = metrics
            .original_tokens
            .saturating_sub(metrics.compressed_tokens);
        metrics.compression_ratio =
            metrics.compressed_tokens as f64 / metrics.original_tokens.max(1) as f64;
        metrics.was_compressed = true;
        metrics.still_over_limit = metrics.compressed_tokens > self.config.target_max_tokens;
        compressed
    }

    fn generate_summary(&self, content: &str, metrics: &mut TrajectoryMetrics) -> String {
        let prompt = self.summary_prompt(content);
        let attempts = self.config.max_retries;
        if attempts == 0 {
            return SUMMARY_FALLBACK.to_owned();
        }
        for attempt in 0..attempts {
            metrics.summarization_api_calls += 1;
            let request = self.summary_request(&prompt);
            let outcome = self.summarizer.summarize(&request).and_then(|output| {
                finish_summary(output.finish_reason.as_deref(), Some(&output.content))
            });
            match outcome {
                Ok(summary) => return summary,
                Err(error) => {
                    metrics.summarization_errors += 1;
                    eprintln!("Summarization attempt {} failed: {}", attempt + 1, error);
                    if attempt + 1 < attempts {
                        let delay =
                            backoff_delay(attempt + 1, self.config.retry_delay as f64, 30.0);
                        self.sleeper.sleep(delay);
                    } else {
                        return SUMMARY_FALLBACK.to_owned();
                    }
                }
            }
        }
        SUMMARY_FALLBACK.to_owned()
    }

    /// Compress one trajectory into the target budget; returns `(trajectory, metrics)`.
    pub fn compress_trajectory(&self, trajectory: &[Value]) -> (Vec<Value>, TrajectoryMetrics) {
        let mut metrics = TrajectoryMetrics::default();
        let Some((start, until)) = self.plan_compression(trajectory, &mut metrics) else {
            return (trajectory.to_vec(), metrics);
        };
        let content = self.extract_turn_content_for_summary(trajectory, start, until);
        let summary = self.generate_summary(&content, &mut metrics);
        let compressed = self.assemble_compressed(trajectory, start, until, &summary, &mut metrics);
        (compressed, metrics)
    }

    /// Compress one JSONL entry's `conversations`; scalar/malformed entries pass through.
    pub fn process_entry(&self, entry: &Value) -> Result<(Value, TrajectoryMetrics)> {
        let Some(object) = entry.as_object() else {
            return Ok((entry.clone(), TrajectoryMetrics::default()));
        };
        let Some(conversations) = object.get("conversations") else {
            return Ok((entry.clone(), TrajectoryMetrics::default()));
        };
        let Some(turns) = conversations.as_array() else {
            return Err(err("entry conversations must be a list"));
        };
        let (compressed, metrics) = self.compress_trajectory(turns);
        let mut result = object.clone();
        result.insert("conversations".into(), Value::Array(compressed));
        if self.config.metrics_per_trajectory && metrics.was_compressed {
            result.insert("compression_metrics".into(), metrics.to_value());
        }
        Ok((Value::Object(result), metrics))
    }

    /// Compress every `*.jsonl` in `input_dir` into `output_dir` in sorted filename order.
    /// Per-entry exceptions are counted as failed and preserve the original entry.
    pub fn process_directory(
        &mut self,
        input_dir: &Path,
        output_dir: &Path,
    ) -> Result<AggregateMetrics> {
        let start_time = self.clock.now();
        self.aggregate_metrics.processing_start_time = iso_timestamp(start_time);
        let mut files: Vec<PathBuf> = fs::read_dir(input_dir)?
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
            })
            .collect();
        files.sort();
        if files.is_empty() {
            eprintln!("No JSONL files found in {}", input_dir.display());
            return Ok(self.aggregate_metrics.clone());
        }
        let mut tasks: Vec<TrajectoryTask> = Vec::new();
        for file_path in &files {
            let text = fs::read_to_string(file_path)?;
            let mut entry_index = 0usize;
            for (line_number, line) in text.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(line) {
                    Ok(entry) => {
                        tasks.push(TrajectoryTask {
                            file_path: file_path.clone(),
                            entry_index,
                            entry,
                        });
                        entry_index += 1;
                    }
                    Err(error) => eprintln!(
                        "Skipping invalid JSON at {}:{}: {error}",
                        file_path.display(),
                        line_number + 1
                    ),
                }
            }
        }
        let mut results: BTreeMap<PathBuf, Vec<Value>> = BTreeMap::new();
        for file_path in &files {
            results.entry(file_path.clone()).or_default();
        }
        let processor = Arc::new(self.processing_clone());
        let worker: TrajectoryWorker =
            Arc::new(move |task: &TrajectoryTask| processor.process_entry(&task.entry));
        let outcomes =
            self.scheduler
                .run_tasks(&tasks, self.config.per_trajectory_timeout, &worker);
        if outcomes.len() != tasks.len() {
            return Err(err(format!(
                "trajectory scheduler returned {} outcome(s) for {} task(s)",
                outcomes.len(),
                tasks.len()
            )));
        }
        for (task, outcome) in tasks.iter().zip(outcomes) {
            match outcome {
                TrajectoryOutcome::Processed { entry, metrics } => {
                    self.aggregate_metrics.add_trajectory_metrics(&metrics);
                    results
                        .entry(task.file_path.clone())
                        .or_default()
                        .push(entry);
                }
                TrajectoryOutcome::Failed { entry, error } => {
                    if let Some(error) = error {
                        eprintln!(
                            "Error processing entry from {}: {error}",
                            task.file_path.display()
                        );
                    }
                    self.aggregate_metrics.trajectories_failed += 1;
                    results
                        .entry(task.file_path.clone())
                        .or_default()
                        .push(entry);
                }
                TrajectoryOutcome::TimedOut => {
                    eprintln!(
                        "Timeout processing entry from {}:{} (>{}s)",
                        task.file_path.display(),
                        task.entry_index,
                        self.config.per_trajectory_timeout
                    );
                    self.aggregate_metrics.trajectories_failed += 1;
                    self.aggregate_metrics.timeouts += 1;
                }
            }
        }
        fs::create_dir_all(output_dir)?;
        for file_path in &files {
            let name = file_path
                .file_name()
                .ok_or_else(|| err("input file has no filename"))?;
            let target = output_dir.join(name);
            let mut text = String::new();
            for entry in results.get(file_path).into_iter().flatten() {
                text.push_str(&python_json_dumps(entry));
                text.push('\n');
            }
            fs::write(target, text)?;
        }
        let end_time = self.clock.now();
        self.aggregate_metrics.processing_end_time = iso_timestamp(end_time);
        self.aggregate_metrics.processing_duration_seconds = (end_time - start_time).max(0.0);
        if self.config.metrics_enabled {
            let metrics_path = output_dir.join(&self.config.metrics_output_file);
            fs::write(
                metrics_path,
                serde_json::to_string_pretty(&self.aggregate_metrics.to_value())?,
            )?;
        }
        Ok(self.aggregate_metrics.clone())
    }
}

fn iso_timestamp(epoch_seconds: f64) -> String {
    let seconds = epoch_seconds.trunc() as i64;
    let nanos = ((epoch_seconds.fract().abs()) * 1_000_000_000.0) as u32;
    chrono::DateTime::from_timestamp(seconds, nanos)
        .map(|instant| instant.to_rfc3339())
        .unwrap_or_default()
}

/// Deterministic sampling seam replacing Python's seeded `random.sample` (same count semantics
/// for a fixed seed, not Python's Mersenne Twister sequence).
pub fn sample_entries(entries: &[Value], sample_percent: f64, seed: u64) -> Result<Vec<Value>> {
    if !(sample_percent > 0.0 && sample_percent <= 100.0) {
        return Err(err(format!(
            "sample_percent must be between 1 and 100, got {sample_percent}"
        )));
    }
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let raw_count = ((entries.len() as f64) * sample_percent / 100.0).floor() as usize;
    let count = raw_count.max(1).min(entries.len());
    let mut indices: Vec<usize> = (0..entries.len()).collect();
    let mut state = seed ^ 0x9e37_79b9_7f4a_7c15;
    for index in (1..indices.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let swap_with = (state as usize) % (index + 1);
        indices.swap(index, swap_with);
    }
    indices.truncate(count);
    Ok(indices
        .into_iter()
        .map(|index| entries[index].clone())
        .collect())
}

/// Load non-blank JSONL entries, warning on invalid lines (upstream `_load_jsonl`).
pub fn load_jsonl(path: &Path) -> Result<Vec<Value>> {
    let text = fs::read_to_string(path)?;
    let mut entries = Vec::new();
    for (line_number, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(value) => entries.push(value),
            Err(error) => eprintln!(
                "Skipping invalid JSON at {}:{}: {error}",
                path.display(),
                line_number + 1
            ),
        }
    }
    Ok(entries)
}

/// Write JSONL entries one per line using Python-compatible `json.dumps` spacing.
pub fn write_jsonl(path: &Path, entries: &[Value]) -> Result<()> {
    let mut text = String::new();
    for entry in entries {
        text.push_str(&python_json_dumps(entry));
        text.push('\n');
    }
    fs::write(path, text)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::clock::FakeClock;

    type Calls = Arc<Mutex<Vec<Call>>>;
    type SeenRequests = Arc<Mutex<Vec<SummaryRequest>>>;

    #[derive(Clone, Debug, PartialEq)]
    enum Call {
        Summarize(String),
        Sleep(f64),
    }

    struct Recorder {
        calls: Arc<Mutex<Vec<Call>>>,
        outputs: Arc<Mutex<Vec<Result<SummaryOutput>>>>,
        seen_requests: Arc<Mutex<Vec<SummaryRequest>>>,
    }

    impl Recorder {
        fn new(outputs: Vec<Result<SummaryOutput>>) -> (Self, Calls, SeenRequests) {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    calls: calls.clone(),
                    outputs: Arc::new(Mutex::new(outputs.into_iter().rev().collect())),
                    seen_requests: seen.clone(),
                },
                calls,
                seen,
            )
        }
    }

    impl Summarizer for Recorder {
        fn summarize(&self, request: &SummaryRequest) -> Result<SummaryOutput> {
            self.calls
                .lock()
                .unwrap()
                .push(Call::Summarize(request.messages[0].content.clone()));
            self.seen_requests.lock().unwrap().push(request.clone());
            self.outputs
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| Err(err("no scripted summary")))
        }
    }

    struct SleepRecorder(Arc<Mutex<Vec<Call>>>);

    impl Sleeper for SleepRecorder {
        fn sleep(&self, seconds: f64) {
            self.0.lock().unwrap().push(Call::Sleep(seconds));
        }
    }

    fn compressor(
        config: CompressionConfig,
        outputs: Vec<Result<SummaryOutput>>,
    ) -> (TrajectoryCompressor, Arc<Mutex<Vec<SummaryRequest>>>) {
        let (recorder, calls, requests) = Recorder::new(outputs);
        let sleeper = Arc::new(SleepRecorder(calls));
        let compressor =
            TrajectoryCompressor::new(config, Arc::new(ApproxTokenizer), Arc::new(recorder))
                .with_sleeper(sleeper);
        (compressor, requests)
    }

    fn turn(from: &str, value: &str) -> Value {
        json!({"from": from, "value": value})
    }

    #[test]
    fn config_defaults_and_yaml_section_mapping() {
        let config = CompressionConfig::default();
        assert_eq!(config.tokenizer_name, "moonshotai/Kimi-K2-Thinking");
        assert_eq!(config.target_max_tokens, 15250);
        assert_eq!(config.summary_target_tokens, 750);
        assert_eq!(config.base_url, DEFAULT_OPENROUTER_BASE_URL);
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.output_suffix, "_compressed");
        let data = json!({
            "tokenizer": {"name": "custom-tokenizer", "trust_remote_code": false},
            "compression": {"target_max_tokens": 10000, "summary_target_tokens": 500},
            "protected_turns": {"first_system": true, "first_human": false, "last_n_turns": 6},
            "summarization": {"model": "gpt-4", "temperature": 0.5, "max_retries": 5},
            "output": {"add_summary_notice": false, "output_suffix": "_short"},
            "processing": {"num_workers": 8, "max_concurrent_requests": 100, "skip_under_target": false, "save_over_limit": false},
            "metrics": {"enabled": false, "per_trajectory": false, "output_file": "my_metrics.json"}
        });
        let parsed = CompressionConfig::from_value(&data).unwrap();
        assert_eq!(parsed.tokenizer_name, "custom-tokenizer");
        assert!(!parsed.trust_remote_code);
        assert_eq!(parsed.target_max_tokens, 10000);
        assert_eq!(parsed.summary_target_tokens, 500);
        assert!(!parsed.protect_first_human);
        assert_eq!(parsed.protect_last_n_turns, 6);
        assert_eq!(parsed.summarization_model, "gpt-4");
        assert_eq!(parsed.temperature, 0.5);
        assert_eq!(parsed.max_retries, 5);
        assert!(!parsed.add_summary_notice);
        assert_eq!(parsed.output_suffix, "_short");
        assert_eq!(parsed.num_workers, 8);
        assert_eq!(parsed.max_concurrent_requests, 100);
        assert!(!parsed.skip_under_target);
        assert!(!parsed.save_over_limit);
        assert!(!parsed.metrics_enabled);
        assert!(!parsed.metrics_per_trajectory);
        assert_eq!(parsed.metrics_output_file, "my_metrics.json");
        // base_url null keeps default
        let null_base =
            CompressionConfig::from_value(&json!({"summarization": {"base_url": null}})).unwrap();
        assert_eq!(null_base.base_url, DEFAULT_OPENROUTER_BASE_URL);
        assert!(
            CompressionConfig::from_value(&json!({"compression": {"target_max_tokens": "x"}}))
                .is_err()
        );
    }

    #[test]
    fn metrics_and_aggregate_shapes_match_upstream() {
        let empty = AggregateMetrics::default().to_value();
        assert_eq!(empty["summary"]["total_trajectories"], 0);
        assert_eq!(empty["averages"]["avg_compression_ratio"], 1.0);
        assert_eq!(empty["averages"]["avg_tokens_saved_per_compressed"], 0.0);
        let mut aggregate = AggregateMetrics::default();
        let mut metrics = TrajectoryMetrics::default();
        metrics.original_tokens = 20000;
        metrics.compressed_tokens = 10000;
        metrics.tokens_saved = 10000;
        metrics.compression_ratio = 0.5;
        metrics.original_turns = 30;
        metrics.compressed_turns = 15;
        metrics.turns_removed = 15;
        metrics.was_compressed = true;
        aggregate.add_trajectory_metrics(&metrics);
        assert_eq!(aggregate.total_trajectories, 1);
        assert_eq!(aggregate.trajectories_compressed, 1);
        assert_eq!(aggregate.total_tokens_saved, 10000);
        assert_eq!(aggregate.compression_ratios.len(), 1);
        let value = metrics.to_value();
        assert_eq!(value["compression_ratio"], 0.5);
        assert_eq!(value["compression_region"]["start_idx"], -1);
    }

    #[test]
    fn protected_indices_and_disable_system_protection() {
        let (tc, _) = compressor(CompressionConfig::default(), vec![]);
        let trajectory = vec![
            turn("system", "sys"),
            turn("human", "hi"),
            turn("gpt", "a"),
            turn("tool", "r"),
            turn("gpt", "b"),
            turn("tool", "r2"),
            turn("gpt", "c"),
            turn("tool", "r3"),
            turn("gpt", "done"),
            turn("human", "thanks"),
        ];
        let (protected, start, end) = tc.find_protected_indices(&trajectory);
        for index in [0, 1, 2, 3, 6, 7, 8, 9] {
            assert!(protected.contains(&index), "missing {index}");
        }
        assert!(start >= 4 && end <= 6, "start={start} end={end}");
        let mut config = CompressionConfig::default();
        config.protect_first_system = false;
        let (tc, _) = compressor(config, vec![]);
        let (protected, _, _) = tc.find_protected_indices(&trajectory);
        assert!(!protected.contains(&0));
    }

    #[test]
    fn extraction_truncates_long_values_with_marker() {
        let (tc, _) = compressor(CompressionConfig::default(), vec![]);
        let long = "x".repeat(4000);
        let trajectory = vec![
            turn("gpt", "I will search."),
            turn("tool", &long),
            turn("gpt", "Done."),
        ];
        let content = tc.extract_turn_content_for_summary(&trajectory, 0, 2);
        assert!(content.contains("[Turn 0 - GPT]"));
        assert!(content.contains("[Turn 1 - TOOL]"));
        assert!(content.contains("chars omitted"));
        assert!(!content.contains("[Turn 2"));
        assert!(content.len() < 4000);
    }

    #[test]
    fn boundary_snaps_off_tool_turns_preferring_forward() {
        let trajectory = vec![
            turn("human", "q"),
            turn("gpt", "call"),
            turn("tool", "result"),
            turn("gpt", "next"),
        ];
        assert_eq!(snap_boundary(&trajectory, 2, 0, 4), 3);
        assert_eq!(snap_boundary(&trajectory, 2, 0, 2), 1);
        assert_eq!(snap_boundary(&trajectory, 4, 0, 4), 4);
    }

    #[test]
    fn finish_summary_handles_length_prefix_and_empty() {
        assert!(finish_summary(Some("length"), Some("partial")).is_err());
        assert_eq!(
            finish_summary(Some("stop"), Some("hello")).unwrap(),
            "[CONTEXT SUMMARY]: hello"
        );
        assert_eq!(
            finish_summary(Some("stop"), Some("[CONTEXT SUMMARY]: already")).unwrap(),
            "[CONTEXT SUMMARY]: already"
        );
        assert_eq!(
            finish_summary(Some("stop"), Some("  ")).unwrap(),
            "[CONTEXT SUMMARY]:"
        );
        assert_eq!(
            finish_summary(Some("STOP"), None).unwrap(),
            "[CONTEXT SUMMARY]:"
        );
    }

    #[test]
    fn provider_detection_and_temperature_rules() {
        assert_eq!(
            detect_provider("https://openrouter.ai/api/v1"),
            "openrouter"
        );
        assert_eq!(detect_provider("https://api.nousresearch.com/v1"), "nous");
        assert_eq!(detect_provider("api.moonshot.ai/v1"), "kimi-coding");
        assert_eq!(
            detect_provider("https://chatgpt.com/backend-api/codex"),
            "codex"
        );
        assert_eq!(detect_provider("https://example.com/openrouter.ai"), "");
        assert_eq!(detect_provider("https://openrouter.ai.evil.example/v1"), "");
        assert_eq!(
            effective_temperature_for_model("kimi-for-coding", Some(0.3), None),
            None
        );
        assert_eq!(
            effective_temperature_for_model("gpt-4", Some(0.3), None),
            Some(0.3)
        );
        assert_eq!(
            effective_temperature_for_model("trinity-large-thinking", Some(0.3), None),
            Some(0.5)
        );
    }

    #[test]
    fn kimi_summary_request_omits_temperature() {
        let mut config = CompressionConfig::default();
        config.summarization_model = "kimi-for-coding".to_owned();
        config.max_retries = 1;
        let (tc, requests) = compressor(
            config,
            vec![Ok(SummaryOutput {
                content: "[CONTEXT SUMMARY]: summary".to_owned(),
                finish_reason: Some("stop".to_owned()),
            })],
        );
        let mut metrics = TrajectoryMetrics::default();
        let _ = tc.generate_summary("tool output", &mut metrics);
        let request = requests.lock().unwrap()[0].clone();
        assert_eq!(request.temperature, None);
        assert_eq!(request.max_tokens, 1500);
        assert_eq!(metrics.summarization_api_calls, 1);
    }

    #[test]
    fn plan_skips_under_target_and_plans_over_target_with_tool_pairs() {
        let mut config = CompressionConfig::default();
        config.target_max_tokens = 100;
        config.summary_target_tokens = 20;
        config.protect_last_n_turns = 2;
        let (tc, _) = compressor(config, vec![]);
        let small = vec![turn("human", "hi"), turn("gpt", "hello")];
        let mut metrics = TrajectoryMetrics::default();
        assert_eq!(tc.plan_compression(&small, &mut metrics), None);
        assert!(metrics.skipped_under_target);
        assert!(!metrics.still_over_limit);

        let big = vec![
            turn("system", &"s".repeat(40)),
            turn("human", &"h".repeat(40)),
            turn("gpt", &"g".repeat(120)),
            turn("tool", &"t".repeat(120)),
            turn("gpt", &"a".repeat(120)),
            turn("tool", &"b".repeat(120)),
            turn("gpt", &"c".repeat(120)),
            turn("tool", &"d".repeat(120)),
            turn("gpt", &"e".repeat(120)),
            turn("human", &"f".repeat(120)),
        ];
        let mut metrics = TrajectoryMetrics::default();
        let region = tc.plan_compression(&big, &mut metrics).unwrap();
        assert!(metrics.still_over_limit);
        assert_eq!(metrics.original_turns, big.len());
        assert!(region.0 < region.1);
        assert!(metrics.turns_in_compressed_region > 0);
        // Neither boundary splits a gpt/tool pair.
        assert_ne!(big.get(region.0).map(turn_from), Some("tool"));
        assert_ne!(big.get(region.1).map(turn_from), Some("tool"));
    }

    #[test]
    fn compress_trajectory_assembles_summary_and_notice() {
        let mut config = CompressionConfig::default();
        config.target_max_tokens = 60;
        config.summary_target_tokens = 10;
        config.protect_last_n_turns = 2;
        let (tc, requests) = compressor(
            config,
            vec![Ok(SummaryOutput {
                content: "summary text".to_owned(),
                finish_reason: Some("stop".to_owned()),
            })],
        );
        let trajectory = vec![
            turn("system", "sys"),
            turn("human", &"h".repeat(80)),
            turn("gpt", &"g".repeat(200)),
            turn("tool", &"t".repeat(200)),
            turn("gpt", &"a".repeat(200)),
            turn("tool", &"b".repeat(200)),
            turn("gpt", "tail"),
            turn("human", "bye"),
        ];
        let (compressed, metrics) = tc.compress_trajectory(&trajectory);
        assert!(metrics.was_compressed);
        assert!(metrics.compressed_turns < metrics.original_turns);
        assert!(metrics.compressed_tokens < metrics.original_tokens);
        assert_eq!(
            metrics.turns_removed,
            metrics.original_turns - metrics.compressed_turns
        );
        assert_eq!(compressed[0]["from"], "system");
        assert!(
            compressed[0]["value"]
                .as_str()
                .unwrap()
                .ends_with(SUMMARY_NOTICE_TEXT)
        );
        let summary_turn = compressed
            .iter()
            .find(|turn_value| {
                turn_value.get("value").and_then(Value::as_str)
                    == Some("[CONTEXT SUMMARY]: summary text")
            })
            .expect("summary turn inserted");
        assert_eq!(summary_turn["from"], "human");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model, "google/gemini-3-flash-preview");
        assert_eq!(requests[0].temperature, Some(0.3));
    }

    #[test]
    fn retries_failed_summaries_and_falls_back_without_sleeping() {
        let mut config = CompressionConfig::default();
        config.max_retries = 2;
        config.retry_delay = 2;
        let (tc, requests) = compressor(
            config,
            vec![
                Ok(SummaryOutput {
                    content: "truncated".to_owned(),
                    finish_reason: Some("length".to_owned()),
                }),
                Ok(SummaryOutput {
                    content: "ok".to_owned(),
                    finish_reason: Some("stop".to_owned()),
                }),
            ],
        );
        let mut metrics = TrajectoryMetrics::default();
        let summary = tc.generate_summary("content", &mut metrics);
        assert_eq!(summary, "[CONTEXT SUMMARY]: ok");
        assert_eq!(metrics.summarization_api_calls, 2);
        assert_eq!(metrics.summarization_errors, 1);
        assert_eq!(requests.lock().unwrap().len(), 2);

        let mut config = CompressionConfig::default();
        config.max_retries = 2;
        config.retry_delay = 2;
        let (tc, _) = compressor(config, vec![Err(err("boom")), Err(err("boom again"))]);
        let mut metrics = TrajectoryMetrics::default();
        let summary = tc.generate_summary("content", &mut metrics);
        assert_eq!(summary, SUMMARY_FALLBACK);
        assert_eq!(metrics.summarization_api_calls, 2);
        assert_eq!(metrics.summarization_errors, 2);
    }

    #[test]
    fn process_entry_passes_non_dict_and_without_conversations_through() {
        let (tc, _) = compressor(CompressionConfig::default(), vec![]);
        let scalar = json!(42);
        let (processed, metrics) = tc.process_entry(&scalar).unwrap();
        assert_eq!(processed, 42);
        assert!(!metrics.was_compressed);
        let entry = json!({"prompt": "hello"});
        let (processed, metrics) = tc.process_entry(&entry).unwrap();
        assert_eq!(processed, entry);
        assert!(!metrics.was_compressed);
        assert!(tc.process_entry(&json!({"conversations": "nope"})).is_err());
    }

    #[test]
    fn process_directory_writes_outputs_and_metrics_deterministically() {
        let temporary = tempfile::tempdir().unwrap();
        let input = temporary.path().join("in");
        let output = temporary.path().join("out");
        fs::create_dir_all(&input).unwrap();
        let small_entry = json!({"conversations": [
            turn("human", "short"),
            turn("gpt", "reply")
        ]});
        let big_entry = json!({"prompt_index": 1, "conversations": [
            turn("system", "sys"),
            turn("human", &"h".repeat(100)),
            turn("gpt", &"g".repeat(300)),
            turn("tool", &"t".repeat(300)),
            turn("gpt", &"a".repeat(300)),
            turn("tool", &"b".repeat(300)),
            turn("gpt", "tail"),
            turn("human", &"f".repeat(100))
        ]});
        fs::write(
            input.join("a.jsonl"),
            format!("{}\n\nnot json\n{}\n", small_entry, big_entry),
        )
        .unwrap();
        fs::write(input.join("b.jsonl"), "42\n").unwrap();
        let mut config = CompressionConfig::default();
        config.target_max_tokens = 100;
        config.summary_target_tokens = 10;
        config.protect_last_n_turns = 2;
        let (recorder, _, _) = Recorder::new(vec![Ok(SummaryOutput {
            content: "compressed".to_owned(),
            finish_reason: Some("stop".to_owned()),
        })]);
        let mut tc =
            TrajectoryCompressor::new(config, Arc::new(ApproxTokenizer), Arc::new(recorder))
                .with_clock(Arc::new(FakeClock::new(1_700_000_000.0)));
        let aggregate = tc.process_directory(&input, &output).unwrap();
        assert_eq!(aggregate.total_trajectories, 3);
        assert_eq!(aggregate.trajectories_compressed, 1);
        assert_eq!(aggregate.trajectories_skipped_under_target, 1);
        assert!(output.join("a.jsonl").is_file());
        assert!(output.join("b.jsonl").is_file());
        let metrics: Value = serde_json::from_str(
            &fs::read_to_string(output.join("compression_metrics.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(metrics["summary"]["trajectories_compressed"], 1);
        assert_eq!(
            metrics["processing"]["start_time"],
            "2023-11-14T22:13:20+00:00"
        );
        let lines: Vec<Value> = fs::read_to_string(output.join("a.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].get("compression_metrics").is_some());
        let b: Value =
            serde_json::from_str(fs::read_to_string(output.join("b.jsonl")).unwrap().trim())
                .unwrap();
        assert_eq!(b, 42);
    }

    #[test]
    fn sampling_is_bounded_and_reproducible() {
        let entries: Vec<Value> = (0..10).map(|index| json!({"prompt": index})).collect();
        let first = sample_entries(&entries, 50.0, 42).unwrap();
        let second = sample_entries(&entries, 50.0, 42).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 5);
        assert!(sample_entries(&entries, 0.0, 42).is_err());
        assert!(sample_entries(&entries, 101.0, 42).is_err());
        assert_eq!(sample_entries(&entries, 1.0, 42).unwrap().len(), 1);
        assert!(sample_entries(&[], 50.0, 42).unwrap().is_empty());
    }

    struct CharCodeTokenizer;

    impl Tokenizer for CharCodeTokenizer {
        fn count_tokens(&self, text: &str) -> usize {
            text.chars().count()
        }
    }

    impl EncodingTokenizer for CharCodeTokenizer {
        fn encode(&self, text: &str) -> Vec<u32> {
            text.chars().map(|ch| ch as u32).collect()
        }
        fn decode(&self, tokens: &[u32]) -> String {
            tokens
                .iter()
                .filter_map(|code| char::from_u32(*code))
                .collect()
        }
    }

    #[test]
    fn tokenizer_loader_encoding_seam_and_python_json_formatting() {
        let loader = ApproxTokenizerLoader;
        assert!(loader.load("", true).is_err());
        let loaded = loader.load("moonshotai/Kimi-K2-Thinking", true).unwrap();
        assert_eq!(loaded.count_tokens("abcd"), 1);
        let (recorder, _, _) = Recorder::new(vec![]);
        let mut config = CompressionConfig::default();
        config.tokenizer_name = "custom/tokenizer".to_owned();
        let compressor =
            TrajectoryCompressor::from_loader(config, &loader, Arc::new(recorder)).unwrap();
        assert_eq!(compressor.count_tokens("abcdefgh"), 2);
        assert!(compressor.encode_text("abc").is_err());
        let (recorder, _, _) = Recorder::new(vec![]);
        let compressor = TrajectoryCompressor::new(
            CompressionConfig::default(),
            Arc::new(ApproxTokenizer),
            Arc::new(recorder),
        )
        .with_encoder(Arc::new(CharCodeTokenizer));
        let tokens = compressor.encode_text("aé").unwrap();
        assert_eq!(tokens, vec![u32::from('a'), u32::from('é')]);
        assert_eq!(compressor.decode_tokens(&tokens).unwrap(), "aé");
        assert_eq!(compressor.count_tokens("abc"), 3);

        let value = json!({
            "a": 1,
            "b": "line\n\u{1}é",
            "c": [true, null, 2.5]
        });
        assert_eq!(
            python_json_dumps(&value),
            "{\"a\": 1, \"b\": \"line\\n\\u0001é\", \"c\": [true, null, 2.5]}"
        );
        assert_eq!(python_json_dumps(&json!("\\\"")), "\"\\\\\\\"\"");
    }

    struct FakeCredentials {
        configured: bool,
        env: std::collections::BTreeMap<String, String>,
    }

    impl ProviderCredentials for FakeCredentials {
        fn is_configured(&self, _provider: &str, _model: &str) -> bool {
            self.configured
        }
        fn env(&self, name: &str) -> Option<String> {
            self.env.get(name).cloned()
        }
    }

    struct RecordingTransport {
        seen: Arc<Mutex<Vec<(SummaryProviderRoute, SummaryHttpRequest)>>>,
    }

    impl SummaryProviderTransport for RecordingTransport {
        fn send(
            &self,
            route: &SummaryProviderRoute,
            request: &SummaryHttpRequest,
        ) -> Result<SummaryOutput> {
            self.seen
                .lock()
                .unwrap()
                .push((route.clone(), request.clone()));
            Ok(SummaryOutput {
                content: "[CONTEXT SUMMARY]: routed".to_owned(),
                finish_reason: Some("stop".to_owned()),
            })
        }
    }

    #[test]
    fn provider_routing_rewrites_request_shapes_and_credential_policy() {
        assert_eq!(
            openai_compatible_base_url("https://api.z.ai/anthropic"),
            "https://api.z.ai/coding/paas/v4"
        );
        assert_eq!(
            openai_compatible_base_url("https://api.minimaxi.com/anthropic/"),
            "https://api.minimaxi.com/v1"
        );
        assert_eq!(
            openai_compatible_base_url("https://api.kimi.com/coding"),
            "https://api.kimi.com/coding/v1"
        );
        assert_eq!(
            openai_compatible_base_url("https://anthropic.example/anthropic"),
            "https://anthropic.example/anthropic"
        );
        let mut config = CompressionConfig::default();
        let route = resolve_summary_route(&config);
        assert_eq!(route.provider, "openrouter");
        assert_eq!(route.kind, SummaryRouteKind::CallLlm);
        assert!(route.use_call_llm);
        assert_eq!(route.chat_completions_url, DEFAULT_OPENROUTER_BASE_URL);
        config.base_url = "https://gateway.example/api".to_owned();
        config.api_key_env = "CUSTOM_API_KEY".to_owned();
        let route = resolve_summary_route(&config);
        assert_eq!(route.provider, "");
        assert_eq!(route.kind, SummaryRouteKind::OpenAiCompatible);
        assert!(!route.use_call_llm);
        assert_eq!(
            route.chat_completions_url,
            "https://gateway.example/api/chat/completions"
        );

        let request = SummaryRequest {
            model: "m".to_owned(),
            messages: vec![SummaryMessage {
                role: "user".to_owned(),
                content: "prompt".to_owned(),
            }],
            max_tokens: 20,
            temperature: Some(0.7),
            provider: "openrouter".to_owned(),
            use_call_llm: true,
        };
        let call_llm_route = resolve_summary_route(&CompressionConfig::default());
        let http = summary_http_request(&call_llm_route, &request, None).unwrap();
        assert_eq!(http.method, "POST");
        assert_eq!(http.url, DEFAULT_OPENROUTER_BASE_URL);
        assert!(http.body.get("temperature").is_none());
        assert!(!http.headers.contains_key("authorization"));
        let custom_route = resolve_summary_route(&config);
        let http = summary_http_request(&custom_route, &request, Some("sk-custom")).unwrap();
        assert_eq!(http.url, "https://gateway.example/api/chat/completions");
        assert_eq!(http.body["temperature"], 0.7);
        assert_eq!(http.headers["authorization"], "Bearer sk-custom");

        // Known providers require a resolved client; custom endpoints require api_key_env.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let transport = Arc::new(RecordingTransport { seen: seen.clone() });
        let missing = FakeCredentials {
            configured: false,
            env: std::collections::BTreeMap::new(),
        };
        let err = ProviderRoutedSummarizer::new(
            &CompressionConfig::default(),
            &missing,
            transport.clone(),
        )
        .err()
        .unwrap();
        assert!(
            err.to_string()
                .contains("Provider 'openrouter' is not configured")
        );
        let err = ProviderRoutedSummarizer::new(&config, &missing, transport.clone())
            .err()
            .unwrap();
        assert!(
            err.to_string()
                .contains("Missing API key. Set CUSTOM_API_KEY")
        );
        let creds = FakeCredentials {
            configured: false,
            env: std::collections::BTreeMap::from([(
                "CUSTOM_API_KEY".to_owned(),
                "sk-resolved".to_owned(),
            )]),
        };
        let summarizer = ProviderRoutedSummarizer::new(&config, &creds, transport.clone()).unwrap();
        let output = summarizer.summarize(&request).unwrap();
        assert_eq!(output.content, "[CONTEXT SUMMARY]: routed");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0.kind, SummaryRouteKind::OpenAiCompatible);
        assert_eq!(seen[0].1.headers["authorization"], "Bearer sk-resolved");
        assert_eq!(seen[0].1.body["temperature"], 0.7);
        drop(seen);
        let configured_known = FakeCredentials {
            configured: true,
            env: std::collections::BTreeMap::new(),
        };
        let summarizer = ProviderRoutedSummarizer::new(
            &CompressionConfig::default(),
            &configured_known,
            transport,
        )
        .unwrap();
        assert_eq!(summarizer.route.kind, SummaryRouteKind::CallLlm);
        assert_eq!(summarizer.api_key, None);
    }

    struct ScriptedTrajectoryScheduler {
        seen_tasks: Mutex<Vec<(String, usize)>>,
        seen_timeout: Mutex<Option<u64>>,
    }

    impl TrajectoryScheduler for ScriptedTrajectoryScheduler {
        fn run_tasks(
            &self,
            tasks: &[TrajectoryTask],
            timeout_seconds: u64,
            worker: &TrajectoryWorker,
        ) -> Vec<TrajectoryOutcome> {
            *self.seen_timeout.lock().unwrap() = Some(timeout_seconds);
            for task in tasks {
                self.seen_tasks.lock().unwrap().push((
                    task.file_path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("")
                        .to_owned(),
                    task.entry_index,
                ));
            }
            // Simulate out-of-order completion while returning outcomes in input order.
            let mut outcomes: Vec<Option<TrajectoryOutcome>> = vec![None; tasks.len()];
            for (index, task) in tasks.iter().enumerate().rev() {
                let id = task.entry.get("id").and_then(Value::as_u64).unwrap_or(99);
                outcomes[index] = Some(match id {
                    0 => match worker(task) {
                        Ok((entry, metrics)) => TrajectoryOutcome::Processed { entry, metrics },
                        Err(error) => TrajectoryOutcome::Failed {
                            entry: task.entry.clone(),
                            error: Some(error.to_string()),
                        },
                    },
                    1 => TrajectoryOutcome::TimedOut,
                    2 => TrajectoryOutcome::Failed {
                        entry: task.entry.clone(),
                        error: Some("bad entry".to_owned()),
                    },
                    _ => match worker(task) {
                        Ok((entry, metrics)) => TrajectoryOutcome::Processed { entry, metrics },
                        Err(error) => TrajectoryOutcome::Failed {
                            entry: task.entry.clone(),
                            error: Some(error.to_string()),
                        },
                    },
                });
            }
            outcomes.into_iter().flatten().collect()
        }
    }

    #[test]
    fn concurrent_directory_scheduler_orders_drops_timeouts_and_preserves_errors() {
        let temporary = tempfile::tempdir().unwrap();
        let input = temporary.path().join("in");
        let output = temporary.path().join("out");
        fs::create_dir_all(&input).unwrap();
        let lines: Vec<String> = (0..4).map(|id| json!({"id": id}).to_string()).collect();
        fs::write(input.join("data.jsonl"), lines.join("\n") + "\n").unwrap();
        let (recorder, _, _) = Recorder::new(vec![]);
        let scheduler = Arc::new(ScriptedTrajectoryScheduler {
            seen_tasks: Mutex::new(Vec::new()),
            seen_timeout: Mutex::new(None),
        });
        let mut config = CompressionConfig::default();
        config.per_trajectory_timeout = 17;
        let mut compressor =
            TrajectoryCompressor::new(config, Arc::new(ApproxTokenizer), Arc::new(recorder))
                .with_scheduler(scheduler.clone())
                .with_clock(Arc::new(FakeClock::new(1_700_000_000.0)));
        let aggregate = compressor.process_directory(&input, &output).unwrap();
        assert_eq!(*scheduler.seen_timeout.lock().unwrap(), Some(17));
        assert_eq!(
            scheduler.seen_tasks.lock().unwrap().clone(),
            vec![
                ("data.jsonl".to_owned(), 0),
                ("data.jsonl".to_owned(), 1),
                ("data.jsonl".to_owned(), 2),
                ("data.jsonl".to_owned(), 3),
            ]
        );
        assert_eq!(aggregate.total_trajectories, 2);
        assert_eq!(aggregate.trajectories_failed, 2);
        assert_eq!(aggregate.timeouts, 1);
        let text = fs::read_to_string(output.join("data.jsonl")).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            lines
                .iter()
                .map(|row| row["id"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![0, 2, 3]
        );
        assert!(text.contains("{\"id\": 0}\n"), "{text}");
        let metrics: Value = serde_json::from_str(
            &fs::read_to_string(output.join("compression_metrics.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(metrics["summary"]["trajectories_failed"], 2);
        assert!(metrics["summary"].get("timeouts").is_none());
    }

    #[test]
    fn thread_trajectory_scheduler_orders_outcomes_and_preserves_failed_entries() {
        let tasks: Vec<TrajectoryTask> = (0..4)
            .map(|id| TrajectoryTask {
                file_path: PathBuf::from("a.jsonl"),
                entry_index: id,
                entry: json!({"id": id}),
            })
            .collect();
        let worker: TrajectoryWorker = Arc::new(|task: &TrajectoryTask| {
            if task.entry["id"] == 2 {
                return Err(err("cannot process"));
            }
            let mut metrics = TrajectoryMetrics::default();
            metrics.original_tokens = task.entry["id"].as_u64().unwrap_or(0) as usize;
            Ok((task.entry.clone(), metrics))
        });
        let scheduler = ThreadTrajectoryScheduler::new(2);
        let outcomes = scheduler.run_tasks(&tasks, 0, &worker);
        assert_eq!(outcomes.len(), 4);
        let ids: Vec<u64> = outcomes
            .iter()
            .map(|outcome| match outcome {
                TrajectoryOutcome::Processed { entry, .. } => entry["id"].as_u64().unwrap(),
                TrajectoryOutcome::Failed { entry, .. } => entry["id"].as_u64().unwrap(),
                TrajectoryOutcome::TimedOut => 999,
            })
            .collect();
        assert_eq!(ids, vec![0, 1, 2, 3]);
        assert!(matches!(
            &outcomes[2],
            TrajectoryOutcome::Failed { error: Some(error), .. } if error.contains("cannot process")
        ));
        assert!(matches!(outcomes[0], TrajectoryOutcome::Processed { .. }));
        assert!(
            ThreadTrajectoryScheduler::new(2)
                .run_tasks(&[], 0, &worker)
                .is_empty()
        );
    }
}

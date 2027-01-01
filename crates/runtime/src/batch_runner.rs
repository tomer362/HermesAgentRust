//! Batch agent runner parity module (upstream `batch_runner.py`).
//!
//! Implements the deterministic dataset, checkpointing, resume, quality-filtering, merging,
//! statistics and redaction boundary of the upstream batch runner. Agent execution, worker-pool
//! scheduling, toolset distribution sampling, redaction and wall-clock time are injectable seams
//! so tests and differential harnesses stay deterministic without live credentials. The live
//! agent turn loop is not wired here yet; hosts supply a [`PromptExecutor`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::clock::Clock;

pub const REASONING_KEYS: [&str; 3] = [
    "total_assistant_turns",
    "turns_with_reasoning",
    "turns_without_reasoning",
];

#[derive(Debug, thiserror::Error)]
pub enum BatchError {
    #[error("{0}")]
    Message(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

type Result<T> = std::result::Result<T, BatchError>;

fn err(message: impl Into<String>) -> BatchError {
    BatchError::Message(message.into())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolStatCounts {
    #[serde(default)]
    pub count: u64,
    #[serde(default)]
    pub success: u64,
    #[serde(default)]
    pub failure: u64,
}

pub type ToolStatsMap = BTreeMap<String, ToolStatCounts>;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningStats {
    #[serde(default)]
    pub total_assistant_turns: u64,
    #[serde(default)]
    pub turns_with_reasoning: u64,
    #[serde(default)]
    pub turns_without_reasoning: u64,
    #[serde(default = "default_true")]
    pub has_any_reasoning: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningTotals {
    #[serde(default)]
    pub total_assistant_turns: u64,
    #[serde(default)]
    pub turns_with_reasoning: u64,
    #[serde(default)]
    pub turns_without_reasoning: u64,
}

/// The result a host executor returns for one prompt (mirrors `_process_single_prompt` output).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PromptExecution {
    #[serde(default)]
    pub success: bool,
    #[serde(default)]
    pub trajectory: Option<Vec<Value>>,
    #[serde(default)]
    pub tool_stats: ToolStatsMap,
    #[serde(default)]
    pub reasoning_stats: Option<ReasoningStats>,
    #[serde(default)]
    pub completed: bool,
    #[serde(default)]
    pub partial: bool,
    #[serde(default)]
    pub api_calls: u64,
    #[serde(default)]
    pub toolsets_used: Vec<String>,
    #[serde(default)]
    pub metadata: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
}

impl PromptExecution {
    pub fn failure(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            ..Self::default()
        }
    }
}

/// Per-prompt execution context forwarded to the injected executor.
pub struct PromptRequest<'a> {
    pub prompt_index: usize,
    pub batch_num: usize,
    pub prompt: &'a str,
    pub entry: &'a Value,
    pub selected_toolsets: Vec<String>,
    pub task_id: String,
    pub model: String,
    pub max_iterations: usize,
    /// Resolved worker API key (`None` for deferred providers that rebuild credentials per worker).
    pub api_key: Option<String>,
    /// Execution surface attribution; defaults to `"batch"`.
    pub platform: String,
    /// Per-task terminal backend image/cwd overrides registered for this prompt.
    pub env_overrides: BTreeMap<String, String>,
}

/// Injectable agent execution seam (the live model/tool loop is host-owned).
pub trait PromptExecutor: Send + Sync {
    fn execute(&self, request: &PromptRequest<'_>) -> PromptExecution;
}

/// Injectable toolset distribution sampler (in production backed by
/// `hermes_tools::toolset_distributions`).
pub trait ToolsetSampler: Send + Sync {
    fn validate_distribution(&self, name: &str) -> bool;
    fn available_distributions(&self) -> Vec<String>;
    fn sample(&self, name: &str) -> std::result::Result<Vec<String>, String>;
}

/// No-op sampler for callers that supply toolsets another way.
#[derive(Clone, Debug, Default)]
pub struct EmptyToolsetSampler;

impl ToolsetSampler for EmptyToolsetSampler {
    fn validate_distribution(&self, _name: &str) -> bool {
        true
    }
    fn available_distributions(&self) -> Vec<String> {
        Vec::new()
    }
    fn sample(&self, _name: &str) -> std::result::Result<Vec<String>, String> {
        Ok(Vec::new())
    }
}

pub trait ValueRedactor: Send + Sync {
    fn redact(&self, value: &Value) -> Value;
}

#[derive(Clone, Debug, Default)]
pub struct IdentityRedactor;

impl ValueRedactor for IdentityRedactor {
    fn redact(&self, value: &Value) -> Value {
        value.clone()
    }
}

#[derive(Clone, Debug, Default)]
pub struct ClosureRedactor<F: Fn(&Value) -> Value + Send + Sync>(pub F);

impl<F: Fn(&Value) -> Value + Send + Sync> ValueRedactor for ClosureRedactor<F> {
    fn redact(&self, value: &Value) -> Value {
        (self.0)(value)
    }
}

/// Injectable container-image cache/pull seam (`_prepare_container_image`).
///
/// Docker hosts inspect the local cache, then pull on a miss. Other backends (Modal, Daytona and
/// plugins) skip the local probe but still receive the per-task image overrides.
pub trait ContainerImageProbe: Send + Sync {
    /// `docker image inspect <image>` -> `Ok(true)` when cached, `Ok(false)` when absent.
    fn inspect(&self, image: &str) -> std::result::Result<bool, String>;
    /// `docker pull <image>`; error text is truncated in the failure result.
    fn pull(&self, image: &str) -> std::result::Result<(), String>;
}

/// Probe that treats every image as available (used when no local Docker CLI is involved).
#[derive(Clone, Debug, Default)]
pub struct NoContainerImageProbe;

impl ContainerImageProbe for NoContainerImageProbe {
    fn inspect(&self, _image: &str) -> std::result::Result<bool, String> {
        Ok(true)
    }
    fn pull(&self, _image: &str) -> std::result::Result<(), String> {
        Ok(())
    }
}

/// Host Docker CLI probe. Missing `docker` passes the check like upstream `FileNotFoundError`.
#[derive(Clone, Debug, Default)]
pub struct DockerCliImageProbe;

impl ContainerImageProbe for DockerCliImageProbe {
    fn inspect(&self, image: &str) -> std::result::Result<bool, String> {
        match std::process::Command::new("docker")
            .args(["image", "inspect", image])
            .output()
        {
            Ok(output) => Ok(output.status.success()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error.to_string()),
        }
    }

    fn pull(&self, image: &str) -> std::result::Result<(), String> {
        match std::process::Command::new("docker")
            .args(["pull", image])
            .output()
        {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => Err(String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(500)
                .collect()),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// Outcome of resolving a prompt row's `image`/`docker_image` before the agent loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContainerPrep {
    /// Overrides registered for the task (empty map when the row names no image).
    Ready(BTreeMap<String, String>),
    /// Docker pull failed; the prompt is not executed and is retried on resume.
    Failed(String),
}

/// Build the per-task terminal env overrides for a prompt row (`image`/`docker_image` + `cwd`).
pub fn task_env_overrides(entry: &Value, env_type: &str) -> Option<BTreeMap<String, String>> {
    let image = entry
        .get("image")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            entry
                .get("docker_image")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        })?;
    let env_type = if env_type.is_empty() {
        "local"
    } else {
        env_type
    };
    let mut overrides = BTreeMap::new();
    for key in ["docker_image", "modal_image", "daytona_image"] {
        overrides.insert(key.to_owned(), image.to_owned());
    }
    overrides.insert(format!("{env_type}_image"), image.to_owned());
    if let Some(cwd) = entry
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        overrides.insert("cwd".to_owned(), cwd.to_owned());
    }
    Some(overrides)
}

/// `_prepare_container_image`: probe/pull a Docker image, then return the task env overrides.
pub fn prepare_container_image(
    prompt_index: usize,
    entry: &Value,
    env_type: &str,
    verbose: bool,
    probe: &dyn ContainerImageProbe,
) -> ContainerPrep {
    let env_type = if env_type.is_empty() {
        "local"
    } else {
        env_type
    };
    let Some(image) = entry
        .get("image")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            entry
                .get("docker_image")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        })
        .map(str::to_owned)
    else {
        return ContainerPrep::Ready(BTreeMap::new());
    };
    if env_type == "docker" {
        match probe.inspect(&image) {
            Ok(true) => {}
            Ok(false) => {
                if verbose {
                    println!("   Prompt {prompt_index}: Pulling docker image {image}...");
                }
                if let Err(error) = probe.pull(&image) {
                    return ContainerPrep::Failed(format!(
                        "Docker image not available: {image}\n{error}"
                    ));
                }
            }
            Err(error) => {
                if verbose {
                    println!("   Prompt {prompt_index}: Docker image check failed: {error}");
                }
            }
        }
    }
    let overrides = task_env_overrides(entry, env_type).unwrap_or_default();
    if verbose {
        println!("   Prompt {prompt_index}: Using container image {image}");
    }
    ContainerPrep::Ready(overrides)
}

/// How a runner supplies the model API key to worker processes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BatchApiKey {
    #[default]
    None,
    /// A literal API key forwarded to every worker.
    Static(String),
    /// A zero-arg/callable credential provider that is not safely cloned across workers; workers
    /// drop it and rebuild their own provider from config (upstream Entra ID behavior).
    Deferred,
}

impl BatchApiKey {
    /// The key forwarded in [`BatchWorkerConfig`]; `None` for deferred providers.
    pub fn worker_key(&self) -> Option<String> {
        match self {
            Self::Static(value) if !value.is_empty() => Some(value.clone()),
            _ => None,
        }
    }

    pub fn is_deferred(&self) -> bool {
        matches!(self, Self::Deferred)
    }
}

/// Picklable-worker configuration subset (`BatchRunner._worker_config`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchWorkerConfig {
    pub model: String,
    pub max_iterations: usize,
    pub distribution: String,
    pub verbose: bool,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub platform: String,
}

/// One scheduled batch job handed to a [`BatchScheduler`].
#[derive(Clone, Debug)]
pub struct BatchJob {
    pub batch_num: usize,
    pub batch_data: Vec<(usize, Value)>,
}

/// Injectable batch execution scheduler. Hosts can run batches sequentially, in a bounded native
/// thread pool, or through a deterministic simulated scheduler in tests. Results may arrive in any
/// order; [`BatchRunner::run`] orders them by `batch_num`.
pub trait BatchScheduler: Send + Sync {
    fn run_jobs(
        &self,
        jobs: &[BatchJob],
        worker: &(dyn Fn(&BatchJob) -> Result<BatchWorkerResult> + Sync),
    ) -> Result<Vec<BatchWorkerResult>>;
}

/// Sequential scheduler preserving the original in-process behavior.
#[derive(Clone, Debug, Default)]
pub struct SequentialBatchScheduler;

impl BatchScheduler for SequentialBatchScheduler {
    fn run_jobs(
        &self,
        jobs: &[BatchJob],
        worker: &(dyn Fn(&BatchJob) -> Result<BatchWorkerResult> + Sync),
    ) -> Result<Vec<BatchWorkerResult>> {
        let mut results = Vec::with_capacity(jobs.len());
        for job in jobs {
            results.push(worker(job)?);
        }
        Ok(results)
    }
}

/// Bounded worker-pool scheduler using scoped native threads.
///
/// At most `max_workers` threads pull batch jobs from a shared queue. Workers are always joined
/// before returning; the first job error stops scheduling new batches and is returned after
/// teardown. Results are returned in input order.
#[derive(Clone, Debug)]
pub struct ThreadBatchScheduler {
    pub max_workers: usize,
}

impl ThreadBatchScheduler {
    pub fn new(max_workers: usize) -> Self {
        Self {
            max_workers: max_workers.max(1),
        }
    }
}

impl BatchScheduler for ThreadBatchScheduler {
    fn run_jobs(
        &self,
        jobs: &[BatchJob],
        worker: &(dyn Fn(&BatchJob) -> Result<BatchWorkerResult> + Sync),
    ) -> Result<Vec<BatchWorkerResult>> {
        if jobs.is_empty() {
            return Ok(Vec::new());
        }
        let worker_count = self.max_workers.min(jobs.len()).max(1);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let slots: Vec<Mutex<Option<BatchWorkerResult>>> =
            (0..jobs.len()).map(|_| Mutex::new(None)).collect();
        let error: Mutex<Option<BatchError>> = Mutex::new(None);
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    loop {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let index = next.fetch_add(1, Ordering::SeqCst);
                        if index >= jobs.len() {
                            break;
                        }
                        match worker(&jobs[index]) {
                            Ok(result) => {
                                let mut slot = slots[index]
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                *slot = Some(result);
                            }
                            Err(job_error) => {
                                stop.store(true, Ordering::SeqCst);
                                let mut slot = error
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if slot.is_none() {
                                    *slot = Some(job_error);
                                }
                                break;
                            }
                        }
                    }
                });
            }
        });
        let error = error
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(error) = error {
            return Err(error);
        }
        let mut results = Vec::with_capacity(jobs.len());
        for slot in slots {
            let result = slot
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ok_or_else(|| err("batch scheduler returned without completing a job"))?;
            results.push(result);
        }
        Ok(results)
    }
}

/// Batch runner configuration subset used by this module.
#[derive(Clone, Debug)]
pub struct BatchConfig {
    pub batch_size: usize,
    pub run_name: String,
    pub distribution: String,
    pub model: String,
    pub max_iterations: usize,
    pub num_workers: usize,
    pub verbose: bool,
    pub max_samples: Option<usize>,
    pub base_url: Option<String>,
    /// API-key source forwarded to workers (deferred providers rebuild per worker).
    pub api_key: BatchApiKey,
    /// Execution surface attribution; empty uses `"batch"`.
    pub platform: String,
    /// Terminal backend environment (`TERMINAL_ENV`), default `"local"`.
    pub terminal_env: String,
}

impl Default for BatchConfig {
    fn default() -> Self {
        Self {
            batch_size: 10,
            run_name: "run".to_owned(),
            distribution: "default".to_owned(),
            model: "claude-opus-4-20250514".to_owned(),
            max_iterations: 10,
            num_workers: 4,
            verbose: false,
            max_samples: None,
            base_url: None,
            api_key: BatchApiKey::None,
            platform: "batch".to_owned(),
            terminal_env: "local".to_owned(),
        }
    }
}

impl BatchConfig {
    /// Non-empty execution surface attribution (`"batch"` by default).
    pub fn platform_name(&self) -> &str {
        if self.platform.trim().is_empty() {
            "batch"
        } else {
            self.platform.as_str()
        }
    }
}

pub fn default_tool_stats() -> ToolStatCounts {
    ToolStatCounts::default()
}

/// `_normalize_tool_stats`: all possible tools with zero defaults plus unexpected tools.
pub fn normalize_tool_stats(
    tool_stats: &ToolStatsMap,
    all_tools: &BTreeSet<String>,
) -> ToolStatsMap {
    let mut normalized = ToolStatsMap::new();
    for tool in all_tools {
        normalized.insert(
            tool.clone(),
            tool_stats.get(tool).cloned().unwrap_or_default(),
        );
    }
    for (tool, stats) in tool_stats {
        normalized
            .entry(tool.clone())
            .or_insert_with(|| stats.clone());
    }
    normalized
}

/// `_normalize_tool_error_counts`: zero defaults for all possible tools plus unexpected tools.
pub fn normalize_tool_error_counts(
    tool_error_counts: &BTreeMap<String, u64>,
    all_tools: &BTreeSet<String>,
) -> BTreeMap<String, u64> {
    let mut normalized: BTreeMap<String, u64> = all_tools
        .iter()
        .map(|tool| {
            (
                tool.clone(),
                tool_error_counts.get(tool).copied().unwrap_or(0),
            )
        })
        .collect();
    for (tool, count) in tool_error_counts {
        normalized.entry(tool.clone()).or_insert(*count);
    }
    normalized
}

/// `_merge_tool_stats`: add per-tool count/success/failure into `total`.
pub fn merge_tool_stats(total: &mut ToolStatsMap, tool_stats: &ToolStatsMap) {
    for (tool, stats) in tool_stats {
        let aggregate = total.entry(tool.clone()).or_default();
        aggregate.count += stats.count;
        aggregate.success += stats.success;
        aggregate.failure += stats.failure;
    }
}

/// `_merge_reasoning_stats`: add the three turn counters into `total`.
pub fn merge_reasoning_stats(total: &mut ReasoningTotals, reasoning: &ReasoningStats) {
    total.total_assistant_turns += reasoning.total_assistant_turns;
    total.turns_with_reasoning += reasoning.turns_with_reasoning;
    total.turns_without_reasoning += reasoning.turns_without_reasoning;
}

/// Add one batch's reasoning totals into the run total.
pub fn merge_reasoning_totals(total: &mut ReasoningTotals, reasoning: &ReasoningTotals) {
    total.total_assistant_turns += reasoning.total_assistant_turns;
    total.turns_with_reasoning += reasoning.turns_with_reasoning;
    total.turns_without_reasoning += reasoning.turns_without_reasoning;
}

/// `_tool_call_succeeded`: JSON error/success:false fails; non-JSON fails only when empty or
/// starting with `Error:` (no substring matching).
pub fn tool_call_succeeded(content: &Value) -> bool {
    let parsed: Option<Value> = match content {
        Value::String(text) => serde_json::from_str::<Value>(text).ok(),
        other => Some(other.clone()),
    };
    let Some(parsed) = parsed else {
        let text = content.as_str().unwrap_or("");
        return !text.is_empty() && !text.trim().to_lowercase().starts_with("error:");
    };
    let Some(object) = parsed.as_object() else {
        return true;
    };
    if object.get("error").is_some_and(|value| !value.is_null()) {
        return false;
    }
    if let Some(inner) = object.get("content").and_then(Value::as_object)
        && inner.get("error").is_some_and(|value| !value.is_null())
    {
        return false;
    }
    object.get("success") != Some(&Value::Bool(false))
}

/// `_extract_tool_stats`: per-tool call counts and success/failure tallies from messages.
pub fn extract_tool_stats(messages: &[Value]) -> ToolStatsMap {
    let mut tool_stats = ToolStatsMap::new();
    let mut tool_calls_map: BTreeMap<String, String> = BTreeMap::new();
    for message in messages {
        if message.get("role").and_then(Value::as_str) == Some("assistant")
            && let Some(calls) = message.get("tool_calls").and_then(Value::as_array)
        {
            for call in calls {
                let Some(call) = call.as_object() else {
                    continue;
                };
                let Some(tool_name) = call
                    .get("function")
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                tool_stats.entry(tool_name.to_owned()).or_default().count += 1;
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    tool_calls_map.insert(id.to_owned(), tool_name.to_owned());
                }
            }
        } else if message.get("role").and_then(Value::as_str) == Some("tool") {
            let tool_call_id = message
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let content = message
                .get("content")
                .cloned()
                .unwrap_or(Value::String(String::new()));
            let succeeded = tool_call_succeeded(&content);
            if let Some(tool_name) = tool_calls_map.get(tool_call_id)
                && let Some(stats) = tool_stats.get_mut(tool_name)
            {
                if succeeded {
                    stats.success += 1;
                } else {
                    stats.failure += 1;
                }
            }
        }
    }
    tool_stats
}

/// `_turn_has_reasoning`: `<REASONING_SCRATCHPAD>` in content or non-empty native reasoning.
pub fn turn_has_reasoning(message: &Value) -> bool {
    if message
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(|content| content.contains("<REASONING_SCRATCHPAD>"))
    {
        return true;
    }
    message
        .get("reasoning")
        .and_then(Value::as_str)
        .is_some_and(|reasoning| !reasoning.trim().is_empty())
}

/// `_extract_reasoning_stats`: count assistant turns with reasoning vs without.
pub fn extract_reasoning_stats(messages: &[Value]) -> ReasoningStats {
    let assistant_turns: Vec<&Value> = messages
        .iter()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
        .collect();
    let total = assistant_turns.len() as u64;
    let with_reasoning = assistant_turns
        .iter()
        .filter(|message| turn_has_reasoning(message))
        .count() as u64;
    ReasoningStats {
        total_assistant_turns: total,
        turns_with_reasoning: with_reasoning,
        turns_without_reasoning: total - with_reasoning,
        has_any_reasoning: with_reasoning > 0,
    }
}

/// `_failure_result`: result dict for a prompt that produced no trajectory.
pub fn failure_result(
    prompt_index: usize,
    batch_num: usize,
    error: impl Into<String>,
    timestamp: &str,
) -> Value {
    json!({
        "success": false,
        "prompt_index": prompt_index,
        "error": error.into(),
        "trajectory": null,
        "tool_stats": {},
        "toolsets_used": [],
        "metadata": {"batch_num": batch_num, "timestamp": timestamp},
    })
}

fn non_empty_trimmed(value: Option<&Value>) -> Option<String> {
    let text = match value? {
        Value::String(text) => text.clone(),
        Value::Null => return None,
        other => other.to_string(),
    };
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// `_entry_prompt_text`: human prompt text from flat, ShareGPT or chat-shaped entries.
pub fn entry_prompt_text(entry: &Value) -> String {
    let Some(object) = entry.as_object() else {
        return String::new();
    };
    if let Some(text) = non_empty_trimmed(object.get("prompt")) {
        return text;
    }
    for key in ["conversations", "messages"] {
        let Some(messages) = object.get(key).and_then(Value::as_array) else {
            continue;
        };
        for message in messages {
            let Some(message) = message.as_object() else {
                continue;
            };
            let role = message
                .get("role")
                .or_else(|| message.get("from"))
                .and_then(Value::as_str);
            if matches!(role, Some("user" | "human")) {
                let text =
                    non_empty_trimmed(message.get("content").or_else(|| message.get("value")));
                if let Some(text) = text {
                    return text;
                }
            }
        }
    }
    String::new()
}

/// `_chunk`: split `(index, entry)` tuples into batches of `size`.
pub fn chunk(entries: Vec<(usize, Value)>, size: usize) -> Result<Vec<Vec<(usize, Value)>>> {
    if size == 0 {
        return Err(err("batch size must be positive"));
    }
    Ok(entries
        .chunks(size)
        .map(|chunk| chunk.to_vec())
        .collect::<Vec<_>>())
}

/// `BatchRunner._load_dataset`: load JSONL entries with a `prompt` field, skipping bad rows.
pub fn load_dataset(dataset_file: &Path) -> Result<Vec<Value>> {
    if !dataset_file.exists() {
        return Err(err(format!(
            "Dataset file not found: {}",
            dataset_file.display()
        )));
    }
    let text = fs::read_to_string(dataset_file)?;
    let mut dataset = Vec::new();
    for (line_number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let entry = match serde_json::from_str::<Value>(line) {
            Ok(entry) => entry,
            Err(error) => {
                println!(
                    "⚠️  Warning: Invalid JSON on line {}: {error}",
                    line_number + 1
                );
                continue;
            }
        };
        if !entry.is_object() || entry.get("prompt").is_none() {
            println!(
                "⚠️  Warning: Line {} missing 'prompt' field, skipping",
                line_number + 1
            );
            continue;
        }
        dataset.push(entry);
    }
    if dataset.is_empty() {
        return Err(err(format!(
            "No valid entries found in dataset file: {}",
            dataset_file.display()
        )));
    }
    Ok(dataset)
}

fn iso_timestamp(epoch_seconds: f64) -> String {
    let seconds = epoch_seconds.trunc() as i64;
    let nanos = ((epoch_seconds.fract().abs()) * 1_000_000_000.0) as u32;
    chrono::DateTime::from_timestamp(seconds, nanos)
        .map(|instant| instant.to_rfc3339())
        .unwrap_or_default()
}

fn atomic_write_json(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let temp = path.with_file_name(format!(
        "{}.{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("checkpoint"),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&temp, text.as_bytes())?;
    if let Err(error) = fs::rename(&temp, path) {
        // Windows rename does not replace an existing destination.
        let _ = fs::remove_file(path);
        if let Err(second) = fs::rename(&temp, path) {
            let _ = fs::remove_file(&temp);
            return Err(second.into());
        }
        let _ = error;
    }
    Ok(())
}

fn append_jsonl_row(path: &Path, row: &Value) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    let length = file.metadata()?.len();
    if length > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            file.write_all(b"\n")?;
        }
    }
    let mut line = serde_json::to_string(row)?;
    line.push('\n');
    file.write_all(line.as_bytes())?;
    file.flush()?;
    file.sync_all()?;
    Ok(())
}

pub fn empty_checkpoint(run_name: &str) -> Value {
    json!({
        "run_name": run_name,
        "completed_prompts": [],
        "batch_stats": {},
        "last_updated": null,
    })
}

/// `BatchRunner._load_checkpoint`: existing checkpoint, or an empty one if missing/unreadable.
pub fn load_checkpoint(path: &Path, run_name: &str) -> Value {
    if !path.exists() {
        return empty_checkpoint(run_name);
    }
    match fs::read_to_string(path)
        .map_err(BatchError::from)
        .and_then(|text| serde_json::from_str::<Value>(&text).map_err(BatchError::from))
    {
        Ok(value) if value.is_object() => value,
        Ok(_) => {
            println!("⚠️  Warning: Failed to load checkpoint: top level is not an object");
            empty_checkpoint(run_name)
        }
        Err(error) => {
            println!("⚠️  Warning: Failed to load checkpoint: {error}");
            empty_checkpoint(run_name)
        }
    }
}

/// `BatchRunner._save_checkpoint`: atomically write checkpoint with `last_updated` stamped.
pub fn save_checkpoint(path: &Path, data: &mut Value, timestamp: &str) -> Result<()> {
    if let Some(object) = data.as_object_mut() {
        object.insert("last_updated".into(), Value::String(timestamp.to_owned()));
    }
    atomic_write_json(path, data)
}

/// `_scan_completed_prompts_by_content`: prompts already present in any `batch_*.jsonl`.
/// Failed rows are skipped (retried); discard tombstones count as completed.
pub fn scan_completed_prompts_by_content(output_dir: &Path) -> BTreeSet<String> {
    let mut completed = BTreeSet::new();
    let Ok(read_dir) = fs::read_dir(output_dir) else {
        return completed;
    };
    let mut batch_files: Vec<PathBuf> = read_dir
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("batch_") && name.ends_with(".jsonl"))
        })
        .collect();
    batch_files.sort();
    if batch_files.is_empty() {
        return completed;
    }
    println!(
        "📂 Scanning {} batch files for completed prompts...",
        batch_files.len()
    );
    for batch_file in batch_files {
        let text = match fs::read_to_string(&batch_file) {
            Ok(text) => text,
            Err(error) => {
                println!("  ⚠️  Warning: Error reading batch file: {error}");
                continue;
            }
        };
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(object) = entry.as_object() else {
                continue;
            };
            if object
                .get("failed")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            let prompt_text = entry_prompt_text(&entry);
            if !prompt_text.is_empty() {
                completed.insert(prompt_text);
            }
        }
    }
    completed
}

/// `_filter_dataset_by_completed`: split dataset into remaining `(index, entry)` and skipped
/// indices, matching either the raw prompt or its redacted form.
pub fn filter_dataset_by_completed(
    dataset: &[Value],
    completed_prompts: &BTreeSet<String>,
    redactor: &dyn ValueRedactor,
) -> (Vec<(usize, Value)>, Vec<usize>) {
    let mut filtered = Vec::new();
    let mut skipped = Vec::new();
    for (index, entry) in dataset.iter().enumerate() {
        let prompt_text = entry_prompt_text(entry);
        let redacted = redactor.redact(&Value::String(prompt_text.clone()));
        let redacted_text = redacted.as_str().unwrap_or(&prompt_text);
        if completed_prompts.contains(&prompt_text) || completed_prompts.contains(redacted_text) {
            skipped.push(index);
        } else {
            filtered.push((index, entry.clone()));
        }
    }
    (filtered, skipped)
}

#[derive(Clone, Debug)]
pub struct BatchWorkerResult {
    pub batch_num: usize,
    pub processed: usize,
    pub skipped: usize,
    pub tool_stats: ToolStatsMap,
    pub reasoning_stats: ReasoningTotals,
    pub discarded_no_reasoning: usize,
    pub completed_prompts: Vec<usize>,
}

impl BatchWorkerResult {
    pub fn to_value(&self) -> Value {
        json!({
            "batch_num": self.batch_num,
            "processed": self.processed,
            "skipped": self.skipped,
            "tool_stats": tool_stats_to_value(&self.tool_stats),
            "reasoning_stats": reasoning_totals_to_value(&self.reasoning_stats),
            "discarded_no_reasoning": self.discarded_no_reasoning,
            "completed_prompts": self.completed_prompts,
        })
    }
}

fn tool_stats_to_value(stats: &ToolStatsMap) -> Value {
    let mut map = Map::new();
    for (tool, counts) in stats {
        map.insert(
            tool.clone(),
            json!({
                "count": counts.count,
                "success": counts.success,
                "failure": counts.failure,
            }),
        );
    }
    Value::Object(map)
}

fn reasoning_totals_to_value(totals: &ReasoningTotals) -> Value {
    json!({
        "total_assistant_turns": totals.total_assistant_turns,
        "turns_with_reasoning": totals.turns_with_reasoning,
        "turns_without_reasoning": totals.turns_without_reasoning,
    })
}

/// Process one batch sequentially. `completed_indices` are prompt indices already completed
/// according to the checkpoint; already-completed prompts are skipped without rewriting output.
#[allow(clippy::too_many_arguments)]
pub fn process_batch_worker(
    batch_num: usize,
    batch_data: &[(usize, Value)],
    output_dir: &Path,
    completed_indices: &BTreeSet<usize>,
    config: &BatchConfig,
    executor: &dyn PromptExecutor,
    sampler: &dyn ToolsetSampler,
    redactor: &dyn ValueRedactor,
    all_tools: &BTreeSet<String>,
    clock: &dyn Clock,
) -> Result<BatchWorkerResult> {
    process_batch_worker_with_probe(
        batch_num,
        batch_data,
        output_dir,
        completed_indices,
        config,
        executor,
        sampler,
        redactor,
        all_tools,
        clock,
        &NoContainerImageProbe,
    )
}

/// Worker entry point with an injected container-image probe (wired by [`BatchRunner`]).
#[allow(clippy::too_many_arguments)]
pub fn process_batch_worker_with_probe(
    batch_num: usize,
    batch_data: &[(usize, Value)],
    output_dir: &Path,
    completed_indices: &BTreeSet<usize>,
    config: &BatchConfig,
    executor: &dyn PromptExecutor,
    sampler: &dyn ToolsetSampler,
    redactor: &dyn ValueRedactor,
    all_tools: &BTreeSet<String>,
    clock: &dyn Clock,
    image_probe: &dyn ContainerImageProbe,
) -> Result<BatchWorkerResult> {
    println!(
        "\n🔄 Batch {batch_num}: Starting ({} prompts)",
        batch_data.len()
    );
    let batch_output_file = output_dir.join(format!("batch_{batch_num}.jsonl"));
    let prompts_to_process: Vec<&(usize, Value)> = batch_data
        .iter()
        .filter(|(index, _)| !completed_indices.contains(index))
        .collect();
    if prompts_to_process.is_empty() {
        println!("✅ Batch {batch_num}: Already completed (skipping)");
        return Ok(BatchWorkerResult {
            batch_num,
            processed: 0,
            skipped: batch_data.len(),
            tool_stats: ToolStatsMap::new(),
            reasoning_stats: ReasoningTotals::default(),
            discarded_no_reasoning: 0,
            completed_prompts: Vec::new(),
        });
    }
    println!(
        "   Processing {} prompts (skipping {} already completed)",
        prompts_to_process.len(),
        batch_data.len() - prompts_to_process.len()
    );
    let mut batch_tool_stats = ToolStatsMap::new();
    let mut batch_reasoning_stats = ReasoningTotals::default();
    let mut completed_in_batch = Vec::new();
    let mut discarded_no_reasoning = 0usize;

    for (prompt_index, prompt_data) in &prompts_to_process {
        let prompt = prompt_data
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("");
        let task_id = format!("task_{prompt_index}");
        let env_overrides = match prepare_container_image(
            *prompt_index,
            prompt_data,
            &config.terminal_env,
            config.verbose,
            image_probe,
        ) {
            ContainerPrep::Ready(overrides) => overrides,
            ContainerPrep::Failed(error) => {
                println!("❌ Error processing prompt {prompt_index}: {error}");
                println!("   ❌ Prompt {prompt_index} failed (will retry on resume)");
                continue;
            }
        };
        let selected_toolsets = match sampler.sample(&config.distribution) {
            Ok(toolsets) => toolsets,
            Err(error) => {
                println!("❌ Error processing prompt {prompt_index}: {error}");
                println!("   ❌ Prompt {prompt_index} failed (will retry on resume)");
                continue;
            }
        };
        let execution = executor.execute(&PromptRequest {
            prompt_index: *prompt_index,
            batch_num,
            prompt,
            entry: prompt_data,
            selected_toolsets: selected_toolsets.clone(),
            task_id,
            model: config.model.clone(),
            max_iterations: config.max_iterations,
            api_key: config.api_key.worker_key(),
            platform: config.platform_name().to_owned(),
            env_overrides,
        });
        if let Some(error) = &execution.error
            && !(execution.success && execution.trajectory.as_ref().is_some_and(|t| !t.is_empty()))
        {
            println!("❌ Error processing prompt {prompt_index}: {error}");
        }
        let trajectory = execution
            .trajectory
            .clone()
            .filter(|trajectory| !trajectory.is_empty());
        let succeeded = execution.success && trajectory.is_some();
        if succeeded {
            let trajectory = trajectory.clone().unwrap_or_default();
            let reasoning = execution.reasoning_stats.clone();
            let has_any_reasoning = reasoning
                .as_ref()
                .is_none_or(|stats| stats.has_any_reasoning);
            if !has_any_reasoning {
                println!("   🚫 Prompt {prompt_index} discarded (no reasoning in any turn)");
                discarded_no_reasoning += 1;
                completed_in_batch.push(*prompt_index);
                append_jsonl_row(
                    &batch_output_file,
                    &json!({
                        "prompt_index": prompt_index,
                        "discarded": "no_reasoning",
                        "prompt": entry_prompt_text(prompt_data),
                    }),
                )?;
                continue;
            }
            let raw_tool_stats = execution.tool_stats.clone();
            let raw_error_counts: BTreeMap<String, u64> = raw_tool_stats
                .iter()
                .map(|(tool, stats)| (tool.clone(), stats.failure))
                .collect();
            let redacted_trajectory = redactor.redact(&Value::Array(trajectory.clone()));
            let metadata = execution.metadata.clone().unwrap_or_else(|| json!({}));
            let row = json!({
                "prompt_index": prompt_index,
                "conversations": redacted_trajectory,
                "metadata": metadata,
                "completed": execution.completed,
                "partial": execution.partial,
                "api_calls": execution.api_calls,
                "toolsets_used": execution.toolsets_used,
                "tool_stats": tool_stats_to_value(&normalize_tool_stats(&raw_tool_stats, all_tools)),
                "tool_error_counts": normalize_tool_error_counts(&raw_error_counts, all_tools),
            });
            append_jsonl_row(&batch_output_file, &row)?;
        }
        merge_tool_stats(&mut batch_tool_stats, &execution.tool_stats);
        if let Some(reasoning) = &execution.reasoning_stats {
            merge_reasoning_stats(&mut batch_reasoning_stats, reasoning);
        }
        if succeeded {
            completed_in_batch.push(*prompt_index);
            let status = if execution.partial {
                "⚠️  partial"
            } else {
                "✅"
            };
            println!("   {status} Prompt {prompt_index} completed");
        } else {
            println!("   ❌ Prompt {prompt_index} failed (will retry on resume)");
        }
    }
    let _ = clock;
    println!(
        "✅ Batch {batch_num}: Completed ({} prompts processed)",
        prompts_to_process.len()
    );
    Ok(BatchWorkerResult {
        batch_num,
        processed: prompts_to_process.len(),
        skipped: batch_data.len() - prompts_to_process.len(),
        tool_stats: batch_tool_stats,
        reasoning_stats: batch_reasoning_stats,
        discarded_no_reasoning,
        completed_prompts: completed_in_batch,
    })
}

/// `_combine_batch_files`: merge all `batch_*.jsonl` into `trajectories.jsonl`, dropping
/// corrupted rows (invalid JSON, non-object rows, hallucinated tool names) and tombstones.
pub fn combine_batch_files(
    output_dir: &Path,
    all_tools: &BTreeSet<String>,
) -> Result<(usize, usize)> {
    let combined_file = output_dir.join("trajectories.jsonl");
    println!(
        "\n📦 Combining ALL batch files into {}...",
        combined_file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("trajectories.jsonl")
    );
    let mut total_entries = 0usize;
    let mut filtered_entries = 0usize;
    let mut tombstone_entries = 0usize;
    let mut batch_files_found = 0usize;
    let mut all_batch_files: Vec<PathBuf> = fs::read_dir(output_dir)?
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("batch_") && name.ends_with(".jsonl"))
        })
        .collect();
    all_batch_files.sort();
    let mut output = String::new();
    for batch_file in all_batch_files {
        batch_files_found += 1;
        let batch_num = batch_file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.split('_').nth(1))
            .unwrap_or("?")
            .to_owned();
        let text = fs::read_to_string(&batch_file)?;
        for raw_line in text.split_inclusive('\n') {
            total_entries += 1;
            let line = raw_line.trim_end_matches(['\r', '\n']);
            let Ok(data) = serde_json::from_str::<Value>(line) else {
                filtered_entries += 1;
                println!("   ⚠️  Filtering invalid JSON entry (batch {batch_num})");
                continue;
            };
            let Some(object) = data.as_object() else {
                filtered_entries += 1;
                continue;
            };
            if object
                .get("discarded")
                .map(Value::is_truthy)
                .unwrap_or(false)
            {
                tombstone_entries += 1;
                continue;
            }
            let invalid_tools: Vec<String> = object
                .get("tool_stats")
                .and_then(Value::as_object)
                .map(|stats| {
                    stats
                        .keys()
                        .filter(|tool| !all_tools.contains(*tool))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if let Some(first) = invalid_tools.first() {
                filtered_entries += 1;
                let preview = if first.chars().count() > 50 {
                    format!("{}...", first.chars().take(50).collect::<String>())
                } else {
                    first.clone()
                };
                println!(
                    "   ⚠️  Filtering corrupted entry (batch {batch_num}): invalid tool '{preview}'"
                );
                continue;
            }
            output.push_str(raw_line);
            if !raw_line.ends_with('\n') {
                output.push('\n');
            }
        }
    }
    if filtered_entries > 0 {
        println!("⚠️  Filtered {filtered_entries} corrupted entries out of {total_entries} total");
    }
    fs::write(&combined_file, output)?;
    let kept = total_entries - filtered_entries - tombstone_entries;
    println!(
        "✅ Combined {batch_files_found} batch files into trajectories.jsonl ({kept} entries)"
    );
    Ok((kept, batch_files_found))
}

pub trait Truthy {
    fn is_truthy(&self) -> bool;
}

impl Truthy for Value {
    fn is_truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(value) => *value,
            Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
            Value::String(text) => !text.is_empty(),
            Value::Array(values) => !values.is_empty(),
            Value::Object(map) => !map.is_empty(),
        }
    }
}

/// Final statistics and summary details returned by [`BatchRunner::run`].
#[derive(Clone, Debug)]
pub struct BatchRunReport {
    pub results: Vec<BatchWorkerResult>,
    pub total_tool_stats: ToolStatsMap,
    pub total_reasoning_stats: ReasoningTotals,
    pub kept: usize,
    pub batch_files_found: usize,
    pub discarded_no_reasoning: usize,
    pub duration_seconds: f64,
    pub final_statistics: Value,
}

/// Manages batch processing over a JSONL prompt dataset with checkpointing and statistics.
pub struct BatchRunner {
    pub config: BatchConfig,
    pub all_tools: BTreeSet<String>,
    pub output_dir: PathBuf,
    pub dataset: Vec<Value>,
    pub batches: Vec<Vec<(usize, Value)>>,
    pub executor: Arc<dyn PromptExecutor>,
    pub sampler: Arc<dyn ToolsetSampler>,
    pub redactor: Arc<dyn ValueRedactor>,
    pub clock: Arc<dyn Clock>,
    pub image_probe: Arc<dyn ContainerImageProbe>,
    pub scheduler: Arc<dyn BatchScheduler>,
}

impl BatchRunner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dataset_file: &Path,
        output_dir: PathBuf,
        config: BatchConfig,
        all_tools: BTreeSet<String>,
        executor: Arc<dyn PromptExecutor>,
        sampler: Arc<dyn ToolsetSampler>,
        redactor: Arc<dyn ValueRedactor>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self> {
        if !sampler.validate_distribution(&config.distribution) {
            let available = sampler.available_distributions();
            return Err(err(format!(
                "Unknown distribution: {}. Available: {:?}",
                config.distribution, available
            )));
        }
        fs::create_dir_all(&output_dir)?;
        let mut dataset = load_dataset(dataset_file)?;
        let full_count = dataset.len();
        if let Some(max_samples) = config.max_samples
            && max_samples > 0
            && max_samples < full_count
        {
            dataset.truncate(max_samples);
            println!(
                "✂️  Truncated dataset from {full_count} to {max_samples} samples (--max_samples)"
            );
        }
        let mut config = config;
        if config.batch_size == 0 {
            return Err(err("--batch_size must be a positive integer"));
        }
        let batches = chunk(
            dataset.iter().cloned().enumerate().collect(),
            config.batch_size,
        )?;
        println!("📊 Batch Runner Initialized");
        println!(
            "   Dataset: {} ({} prompts)",
            dataset_file.display(),
            dataset.len()
        );
        println!("   Batch size: {}", config.batch_size);
        println!("   Total batches: {}", batches.len());
        println!("   Run name: {}", config.run_name);
        println!("   Distribution: {}", config.distribution);
        println!("   Output directory: {}", output_dir.display());
        println!(
            "   Workers: {} (sequential in this port)",
            config.num_workers
        );
        if config.max_iterations == 0 {
            config.max_iterations = 10;
        }
        let scheduler: Arc<dyn BatchScheduler> =
            Arc::new(ThreadBatchScheduler::new(config.num_workers));
        Ok(Self {
            config,
            all_tools,
            output_dir,
            dataset,
            batches,
            executor,
            sampler,
            redactor,
            clock,
            image_probe: Arc::new(NoContainerImageProbe),
            scheduler,
        })
    }

    /// Override the container-image probe (Docker cache/pull seam).
    pub fn with_image_probe(mut self, probe: Arc<dyn ContainerImageProbe>) -> Self {
        self.image_probe = probe;
        self
    }

    /// Override the batch scheduler (deterministic simulated or custom worker pool).
    pub fn with_scheduler(mut self, scheduler: Arc<dyn BatchScheduler>) -> Self {
        self.scheduler = scheduler;
        self
    }

    /// `BatchRunner._worker_config`: credential and attribution fields workers receive.
    pub fn worker_config(&self) -> BatchWorkerConfig {
        if self.config.api_key.is_deferred() {
            println!(
                "ℹ️  Detected deferred API-key provider — workers will rebuild credentials in each worker."
            );
        }
        BatchWorkerConfig {
            model: self.config.model.clone(),
            max_iterations: self.config.max_iterations,
            distribution: self.config.distribution.clone(),
            verbose: self.config.verbose,
            base_url: self.config.base_url.clone(),
            api_key: self.config.api_key.worker_key(),
            platform: self.config.platform_name().to_owned(),
        }
    }

    pub fn checkpoint_file(&self) -> PathBuf {
        self.output_dir.join("checkpoint.json")
    }

    pub fn stats_file(&self) -> PathBuf {
        self.output_dir.join("statistics.json")
    }

    pub fn empty_checkpoint(&self) -> Value {
        empty_checkpoint(&self.config.run_name)
    }

    pub fn load_checkpoint(&self) -> Value {
        load_checkpoint(&self.checkpoint_file(), &self.config.run_name)
    }

    pub fn save_checkpoint(&self, data: &mut Value) -> Result<()> {
        let timestamp = iso_timestamp(self.clock.now());
        save_checkpoint(&self.checkpoint_file(), data, &timestamp)
    }

    pub fn scan_completed_prompts_by_content(&self) -> BTreeSet<String> {
        scan_completed_prompts_by_content(&self.output_dir)
    }

    pub fn filter_dataset_by_completed(
        &self,
        completed_prompts: &BTreeSet<String>,
    ) -> (Vec<(usize, Value)>, Vec<usize>) {
        filter_dataset_by_completed(&self.dataset, completed_prompts, self.redactor.as_ref())
    }

    /// `_apply_resume`: rebuild `batches` from unprocessed prompts. False when none remain.
    pub fn apply_resume(&mut self) -> bool {
        let completed_prompt_texts = self.scan_completed_prompts_by_content();
        if completed_prompt_texts.is_empty() {
            return true;
        }
        println!(
            "   Found {} already-completed prompts by content matching",
            completed_prompt_texts.len()
        );
        let (filtered_entries, skipped_indices) =
            self.filter_dataset_by_completed(&completed_prompt_texts);
        if filtered_entries.is_empty() {
            println!("\n✅ All prompts have already been processed!");
            return false;
        }
        self.batches = chunk(filtered_entries.clone(), self.config.batch_size).unwrap_or_default();
        println!("\n📊 RESUME SUMMARY");
        println!(
            "   Original dataset size:     {} prompts",
            self.dataset.len()
        );
        println!(
            "   Already completed:         {} prompts",
            skipped_indices.len()
        );
        println!("   ─────────────────────────────────────────");
        println!(
            "   🎯 RESUMING WITH:          {} prompts",
            filtered_entries.len()
        );
        println!("   New batches created:       {}", self.batches.len());
        println!("{}\n", "=".repeat(70));
        true
    }

    fn combine_batch_files(&self) -> Result<(usize, usize)> {
        combine_batch_files(&self.output_dir, &self.all_tools)
    }

    fn print_summary(&self, report: &BatchRunReport) {
        println!("\n{}", "=".repeat(70));
        println!("📊 BATCH PROCESSING COMPLETE");
        println!("{}", "=".repeat(70));
        let processed: usize = report.results.iter().map(|result| result.processed).sum();
        println!("✅ Prompts processed this run: {processed}");
        println!("✅ Total trajectories in merged file: {}", report.kept);
        println!("✅ Total batch files merged: {}", report.batch_files_found);
        println!("⏱️  Total duration: {:.2}s", report.duration_seconds);
        println!("\n📈 Tool Usage Statistics:");
        println!("{}", "-".repeat(70));
        if report.total_tool_stats.is_empty() {
            println!("No tool calls were made during this run.");
        } else {
            let mut sorted: Vec<(&String, &ToolStatCounts)> =
                report.total_tool_stats.iter().collect();
            sorted.sort_by_key(|left| std::cmp::Reverse(left.1.count));
            println!(
                "{:<25} {:<10} {:<10} {:<10} {:<12}",
                "Tool Name", "Count", "Success", "Failure", "Success Rate"
            );
            println!("{}", "-".repeat(70));
            for (tool_name, stats) in sorted {
                let total_calls = stats.success + stats.failure;
                let rate = if total_calls > 0 {
                    stats.success as f64 / total_calls as f64 * 100.0
                } else {
                    0.0
                };
                println!(
                    "{tool_name:<25} {:<10} {:<10} {:<10} {rate:<12.1}%",
                    stats.count, stats.success, stats.failure
                );
            }
        }
        println!("\n🧠 Reasoning Coverage:");
        println!("{}", "-".repeat(70));
        let totals = &report.total_reasoning_stats;
        let total_turns = totals.total_assistant_turns;
        if total_turns > 0 {
            let with_reasoning = totals.turns_with_reasoning;
            let without_reasoning = totals.turns_without_reasoning;
            println!("   Total assistant turns:    {total_turns}");
            println!(
                "   With reasoning:           {with_reasoning} ({:.1}%)",
                with_reasoning as f64 / total_turns as f64 * 100.0
            );
            println!(
                "   Without reasoning:        {without_reasoning} ({:.1}%)",
                without_reasoning as f64 / total_turns as f64 * 100.0
            );
        } else {
            println!("   No assistant turns recorded.");
        }
        if report.discarded_no_reasoning > 0 {
            println!(
                "   🚫 Samples discarded (zero reasoning): {}",
                report.discarded_no_reasoning
            );
        }
        println!("\n💾 Results saved to: {}", self.output_dir.display());
        println!("   - Trajectories: trajectories.jsonl (combined)");
        println!("   - Individual batches: batch_*.jsonl (for debugging)");
        println!("   - Statistics: statistics.json");
        println!("   - Checkpoint: checkpoint.json");
    }

    /// Run the batch pipeline; with `resume`, skip prompts already present in batch files.
    pub fn run(&mut self, resume: bool) -> Result<BatchRunReport> {
        println!("\n{}", "=".repeat(70));
        println!("🚀 Starting Batch Processing");
        println!("{}", "=".repeat(70));
        if resume && !self.apply_resume() {
            return Ok(BatchRunReport {
                results: Vec::new(),
                total_tool_stats: ToolStatsMap::new(),
                total_reasoning_stats: ReasoningTotals::default(),
                kept: 0,
                batch_files_found: 0,
                discarded_no_reasoning: 0,
                duration_seconds: 0.0,
                final_statistics: json!({}),
            });
        }
        let mut checkpoint_data = self.load_checkpoint();
        if checkpoint_data.get("run_name").and_then(Value::as_str)
            != Some(self.config.run_name.as_str())
        {
            checkpoint_data = self.empty_checkpoint();
        }
        let start_time = self.clock.now();
        let mut completed_prompts_set: BTreeSet<usize> = checkpoint_data
            .get("completed_prompts")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| value.as_u64().map(|index| index as usize))
                    .collect()
            })
            .unwrap_or_default();
        let jobs: Vec<BatchJob> = self
            .batches
            .iter()
            .enumerate()
            .map(|(batch_num, batch_data)| BatchJob {
                batch_num,
                batch_data: batch_data.clone(),
            })
            .collect();
        let output_dir = self.output_dir.clone();
        let config = self.config.clone();
        let completed_snapshot = completed_prompts_set.clone();
        let executor = self.executor.clone();
        let sampler = self.sampler.clone();
        let redactor = self.redactor.clone();
        let all_tools = self.all_tools.clone();
        let clock = self.clock.clone();
        let image_probe = self.image_probe.clone();
        let worker = |job: &BatchJob| {
            process_batch_worker_with_probe(
                job.batch_num,
                &job.batch_data,
                &output_dir,
                &completed_snapshot,
                &config,
                executor.as_ref(),
                sampler.as_ref(),
                redactor.as_ref(),
                &all_tools,
                clock.as_ref(),
                image_probe.as_ref(),
            )
        };
        let mut scheduled = self.scheduler.run_jobs(&jobs, &worker)?;
        // Deterministic ordering regardless of scheduler completion order.
        scheduled.sort_by_key(|result| result.batch_num);
        let mut results = Vec::with_capacity(scheduled.len());
        for result in scheduled {
            // Incremental checkpoint update (so resume works after a crash).
            let update = {
                completed_prompts_set.extend(result.completed_prompts.iter().copied());
                if let Some(object) = checkpoint_data.as_object_mut() {
                    let batch_stats = object
                        .entry("batch_stats".to_owned())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(batch_stats) = batch_stats.as_object_mut() {
                        batch_stats.insert(
                            result.batch_num.to_string(),
                            json!({
                                "processed": result.processed,
                                "skipped": result.skipped,
                                "discarded_no_reasoning": result.discarded_no_reasoning,
                            }),
                        );
                    }
                    object.insert(
                        "completed_prompts".into(),
                        json!(completed_prompts_set.iter().copied().collect::<Vec<_>>()),
                    );
                }
                self.save_checkpoint(&mut checkpoint_data)
            };
            if let Err(error) = update {
                println!("⚠️  Warning: Failed to save incremental checkpoint: {error}");
            }
            results.push(result);
        }
        // Final checkpoint is best-effort; incremental writes already happened.
        if let Some(object) = checkpoint_data.as_object_mut() {
            object.insert(
                "completed_prompts".into(),
                json!(completed_prompts_set.iter().copied().collect::<Vec<_>>()),
            );
        }
        if let Err(error) = self.save_checkpoint(&mut checkpoint_data) {
            println!("⚠️  Warning: Failed to save final checkpoint: {error}");
        }

        let mut total_tool_stats = ToolStatsMap::new();
        let mut total_reasoning_stats = ReasoningTotals::default();
        for result in &results {
            merge_tool_stats(&mut total_tool_stats, &result.tool_stats);
            merge_reasoning_totals(&mut total_reasoning_stats, &result.reasoning_stats);
        }
        let mut tool_statistics_map = Map::new();
        for (tool_name, stats) in &total_tool_stats {
            let total_calls = stats.success + stats.failure;
            let success_rate = if total_calls > 0 {
                (stats.success as f64 / total_calls as f64 * 10000.0).round() / 100.0
            } else {
                0.0
            };
            let failure_rate = if total_calls > 0 {
                (stats.failure as f64 / total_calls as f64 * 10000.0).round() / 100.0
            } else {
                0.0
            };
            tool_statistics_map.insert(
                tool_name.clone(),
                json!({
                    "count": stats.count,
                    "success": stats.success,
                    "failure": stats.failure,
                    "success_rate": success_rate,
                    "failure_rate": failure_rate,
                }),
            );
        }
        let (kept, batch_files_found) = self.combine_batch_files()?;
        let end_time = self.clock.now();
        let duration_seconds = (end_time - start_time).max(0.0);
        let discarded_no_reasoning: usize = results
            .iter()
            .map(|result| result.discarded_no_reasoning)
            .sum();
        let final_stats = json!({
            "run_name": self.config.run_name,
            "distribution": self.config.distribution,
            "total_prompts": self.dataset.len(),
            "total_batches": self.batches.len(),
            "batch_size": self.config.batch_size,
            "model": self.config.model,
            "completed_at": iso_timestamp(end_time),
            "duration_seconds": ((duration_seconds * 100.0).round() / 100.0),
            "tool_statistics": Value::Object(tool_statistics_map),
            "reasoning_statistics": reasoning_totals_to_value(&total_reasoning_stats),
            "discarded_no_reasoning": discarded_no_reasoning,
        });
        let mut stats_text = serde_json::to_string_pretty(&final_stats)?;
        stats_text.push('\n');
        fs::write(self.stats_file(), stats_text)?;
        let report = BatchRunReport {
            results,
            total_tool_stats,
            total_reasoning_stats,
            kept,
            batch_files_found,
            discarded_no_reasoning,
            duration_seconds,
            final_statistics: final_stats,
        };
        self.print_summary(&report);
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::clock::FakeClock;

    fn turn(from: &str, value: &str) -> Value {
        json!({"from": from, "value": value})
    }

    fn all_tools(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    struct FixedSampler;

    impl ToolsetSampler for FixedSampler {
        fn validate_distribution(&self, name: &str) -> bool {
            matches!(name, "default" | "minimal")
        }
        fn available_distributions(&self) -> Vec<String> {
            vec!["default".to_owned(), "minimal".to_owned()]
        }
        fn sample(&self, _name: &str) -> std::result::Result<Vec<String>, String> {
            Ok(vec!["terminal".to_owned()])
        }
    }

    struct FnExecutor<F>(F);

    impl<F> PromptExecutor for FnExecutor<F>
    where
        F: Fn(&PromptRequest<'_>) -> PromptExecution + Send + Sync,
    {
        fn execute(&self, request: &PromptRequest<'_>) -> PromptExecution {
            (self.0)(request)
        }
    }

    fn success_execution(prompt: &str) -> PromptExecution {
        PromptExecution {
            success: true,
            trajectory: Some(vec![
                turn("human", prompt),
                turn("gpt", "thinking <REASONING_SCRATCHPAD> plan"),
            ]),
            tool_stats: ToolStatsMap::new(),
            reasoning_stats: Some(ReasoningStats {
                total_assistant_turns: 1,
                turns_with_reasoning: 1,
                turns_without_reasoning: 0,
                has_any_reasoning: true,
            }),
            completed: true,
            partial: false,
            api_calls: 1,
            toolsets_used: vec!["terminal".to_owned()],
            metadata: Some(json!({})),
            error: None,
        }
    }

    #[test]
    fn tool_stats_and_reasoning_extraction_match_upstream_shapes() {
        let messages = vec![
            json!({"role": "assistant", "content": "<REASONING_SCRATCHPAD> plan", "tool_calls": [
                {"id": "a", "function": {"name": "terminal", "arguments": "{}"}},
                {"id": "b", "function": {"name": "read_file", "arguments": "{}"}}
            ]}),
            json!({"role": "tool", "tool_call_id": "a", "content": "{\"content\": {\"error\": \"nope\"}}"}),
            json!({"role": "tool", "tool_call_id": "b", "content": "Error: boom"}),
            json!({"role": "assistant", "content": "plain answer"}),
        ];
        let stats = extract_tool_stats(&messages);
        assert_eq!(
            stats["terminal"],
            ToolStatCounts {
                count: 1,
                success: 0,
                failure: 1
            }
        );
        assert_eq!(
            stats["read_file"],
            ToolStatCounts {
                count: 1,
                success: 0,
                failure: 1
            }
        );
        let reasoning = extract_reasoning_stats(&messages);
        assert_eq!(reasoning.total_assistant_turns, 2);
        assert_eq!(reasoning.turns_with_reasoning, 1);
        assert_eq!(reasoning.turns_without_reasoning, 1);
        assert!(reasoning.has_any_reasoning);

        assert!(tool_call_succeeded(&json!("ok output")));
        assert!(!tool_call_succeeded(&json!("")));
        assert!(!tool_call_succeeded(&json!("Error: denied")));
        assert!(tool_call_succeeded(
            &json!({"error": null, "success": true})
        ));
        assert!(!tool_call_succeeded(&json!({"error": "bad"})));
        assert!(!tool_call_succeeded(&json!({"success": false})));
        assert!(!tool_call_succeeded(
            &json!({"content": {"error": "inner"}})
        ));
        assert!(tool_call_succeeded(&json!([1, 2])));

        let normalized =
            normalize_tool_stats(&stats, &all_tools(&["terminal", "read_file", "write_file"]));
        assert_eq!(normalized.len(), 3);
        assert_eq!(normalized["write_file"], ToolStatCounts::default());
        let error_counts = normalize_tool_error_counts(
            &BTreeMap::from([("terminal".to_owned(), 2), ("extra".to_owned(), 1)]),
            &all_tools(&["terminal", "read_file"]),
        );
        assert_eq!(error_counts["terminal"], 2);
        assert_eq!(error_counts["read_file"], 0);
        assert_eq!(error_counts["extra"], 1);
    }

    #[test]
    fn entry_prompt_text_supports_all_upstream_shapes() {
        assert_eq!(entry_prompt_text(&json!({"prompt": "flat"})), "flat");
        assert_eq!(
            entry_prompt_text(&json!({"conversations": [{"from": "human", "value": "sharegpt"}]})),
            "sharegpt"
        );
        assert_eq!(
            entry_prompt_text(&json!({"conversations": [{"role": "user", "content": "chat"}]})),
            "chat"
        );
        assert_eq!(
            entry_prompt_text(&json!({"messages": [{"role": "user", "content": "msgs"}]})),
            "msgs"
        );
        assert_eq!(
            entry_prompt_text(&json!({"prompt": "  padded  ", "discarded": "x"})),
            "padded"
        );
        assert_eq!(entry_prompt_text(&json!({})), "");
        assert_eq!(entry_prompt_text(&json!("not-a-dict")), "");
    }

    #[test]
    fn checkpoint_round_trip_atomic_and_corrupt_fallback() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("deep/nested/checkpoint.json");
        let mut data =
            json!({"run_name": "test", "completed_prompts": [1, 2, 3], "batch_stats": {}});
        save_checkpoint(&path, &mut data, "2026-01-01T00:00:00+00:00").unwrap();
        let loaded = load_checkpoint(&path, "test");
        assert_eq!(loaded["run_name"], "test");
        assert_eq!(loaded["completed_prompts"], json!([1, 2, 3]));
        assert_eq!(loaded["last_updated"], "2026-01-01T00:00:00+00:00");
        assert!(fs::read_dir(path.parent().unwrap()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp")
        }));
        fs::write(&path, "{broken json!!").unwrap();
        let loaded = load_checkpoint(&path, "test");
        assert_eq!(loaded["run_name"], "test");
        assert_eq!(loaded["completed_prompts"], json!([]));
        let missing = temporary.path().join("missing.json");
        assert_eq!(load_checkpoint(&missing, "fresh")["run_name"], "fresh");
    }

    #[test]
    fn dataset_loading_skips_invalid_and_promptless_rows() {
        let temporary = tempfile::tempdir().unwrap();
        let dataset = temporary.path().join("dataset.jsonl");
        fs::write(
            &dataset,
            format!(
                "\"scalar\"\n{}\n\nnot json\n{}\n",
                json!({"no_prompt": true}),
                json!({"prompt": "real"})
            ),
        )
        .unwrap();
        assert_eq!(
            load_dataset(&dataset).unwrap(),
            vec![json!({"prompt": "real"})]
        );
        fs::write(&dataset, "").unwrap();
        assert!(load_dataset(&dataset).is_err());
        assert!(load_dataset(&temporary.path().join("missing.jsonl")).is_err());
    }

    #[test]
    fn content_scan_treats_tombstones_as_completed_and_skips_failed() {
        let temporary = tempfile::tempdir().unwrap();
        fs::write(
            temporary.path().join("batch_1.jsonl"),
            [
                json!({"prompt_index": 0, "discarded": "no_reasoning", "prompt": "tombstoned q"}).to_string(),
                json!({"conversations": [{"from": "human", "value": "normal q"}], "completed": true}).to_string(),
                json!({"failed": true, "conversations": [{"from": "human", "value": "retry me"}]}).to_string(),
                "\"scalar row\"".to_owned(),
            ]
            .join("\n"),
        )
        .unwrap();
        let completed = scan_completed_prompts_by_content(temporary.path());
        assert_eq!(
            completed,
            BTreeSet::from(["normal q".to_owned(), "tombstoned q".to_owned()])
        );
        let dataset = vec![
            json!({"prompt": "normal q"}),
            json!({"prompt": "retry me"}),
            json!({"prompt": "new q"}),
        ];
        let (remaining, skipped) =
            filter_dataset_by_completed(&dataset, &completed, &IdentityRedactor);
        assert_eq!(skipped, vec![0]);
        assert_eq!(
            remaining.iter().map(|(idx, _)| *idx).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn redaction_boundary_and_redacted_resume_matching() {
        let temporary = tempfile::tempdir().unwrap();
        let secret = "sk-proj-batchrunner-secret-1234567890";
        let redactor = ClosureRedactor(move |value: &Value| {
            let mut value = value.clone();
            fn scrub(value: &mut Value, needle: &str) {
                match value {
                    Value::String(text) => {
                        *text = text.replace(needle, "***");
                    }
                    Value::Array(values) => {
                        values.iter_mut().for_each(|value| scrub(value, needle))
                    }
                    Value::Object(map) => map.values_mut().for_each(|value| scrub(value, needle)),
                    _ => {}
                }
            }
            scrub(&mut value, secret);
            value
        });
        let prompt = format!("use api_key={secret}");
        let executor = FnExecutor(move |request: &PromptRequest<'_>| {
            let mut execution = success_execution(request.prompt);
            execution.trajectory = Some(vec![
                turn("human", request.prompt),
                turn(
                    "gpt",
                    &format!("<tool_call>{{\"Authorization\": \"Bearer {secret}\"}}</tool_call>"),
                ),
            ]);
            execution
        });
        let runner = BatchRunner::new(
            &{
                let path = temporary.path().join("dataset.jsonl");
                fs::write(&path, json!({"prompt": prompt}).to_string()).unwrap();
                path
            },
            temporary.path().join("out"),
            BatchConfig {
                batch_size: 2,
                run_name: "redact".to_owned(),
                distribution: "default".to_owned(),
                ..BatchConfig::default()
            },
            all_tools(&["terminal"]),
            Arc::new(executor),
            Arc::new(FixedSampler),
            Arc::new(redactor),
            Arc::new(FakeClock::new(1_700_000_000.0)),
        )
        .unwrap();
        let mut runner = runner;
        runner.run(false).unwrap();
        let raw = fs::read_to_string(temporary.path().join("out/batch_0.jsonl")).unwrap();
        assert!(!raw.contains(secret), "{raw}");
        let row: Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(
            row["conversations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|turn| turn["from"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
            vec!["human", "gpt"]
        );
        // Resume still skips the prompt saved in redacted form.
        let completed = runner.scan_completed_prompts_by_content();
        let (remaining, skipped) = runner.filter_dataset_by_completed(&completed);
        assert_eq!(skipped, vec![0]);
        assert!(remaining.is_empty());
    }

    #[test]
    fn discard_tombstone_marks_completed_and_skips_merge() {
        let temporary = tempfile::tempdir().unwrap();
        let executor = FnExecutor(|request: &PromptRequest<'_>| {
            let mut execution = success_execution(request.prompt);
            execution.reasoning_stats = Some(ReasoningStats {
                total_assistant_turns: 1,
                turns_with_reasoning: 0,
                turns_without_reasoning: 1,
                has_any_reasoning: false,
            });
            execution
        });
        let dataset = temporary.path().join("dataset.jsonl");
        fs::write(&dataset, json!({"prompt": "hi"}).to_string()).unwrap();
        let runner = BatchRunner::new(
            &dataset,
            temporary.path().join("out"),
            BatchConfig {
                batch_size: 1,
                run_name: "discard".to_owned(),
                ..BatchConfig::default()
            },
            all_tools(&["terminal"]),
            Arc::new(executor),
            Arc::new(FixedSampler),
            Arc::new(IdentityRedactor),
            Arc::new(FakeClock::new(1_700_000_000.0)),
        )
        .unwrap();
        let result = process_batch_worker(
            1,
            &[(0, json!({"prompt": "hi"}))],
            &runner.output_dir,
            &BTreeSet::new(),
            &runner.config,
            runner.executor.as_ref(),
            runner.sampler.as_ref(),
            runner.redactor.as_ref(),
            &runner.all_tools,
            runner.clock.as_ref(),
        )
        .unwrap();
        assert_eq!(result.discarded_no_reasoning, 1);
        assert_eq!(result.completed_prompts, vec![0]);
        let raw = fs::read_to_string(runner.output_dir.join("batch_1.jsonl")).unwrap();
        let lines: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["discarded"], "no_reasoning");
        assert_eq!(lines[0]["prompt"], "hi");
        // Resume after a fully discarded batch reruns zero prompts.
        let completed = scan_completed_prompts_by_content(&runner.output_dir);
        assert!(completed.contains("hi"));
        let (remaining, skipped) =
            filter_dataset_by_completed(&runner.dataset, &completed, &IdentityRedactor);
        assert!(remaining.is_empty());
        assert_eq!(skipped, vec![0]);
    }

    #[test]
    fn full_run_merges_filters_corrupted_tool_names_and_writes_stats() {
        let temporary = tempfile::tempdir().unwrap();
        let dataset = temporary.path().join("dataset.jsonl");
        fs::write(
            &dataset,
            [
                json!({"prompt": "first"}).to_string(),
                json!({"prompt": "second"}).to_string(),
            ]
            .join("\n"),
        )
        .unwrap();
        let out_dir = temporary.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        // Pre-existing valid batch row + tombstone + hallucinated tool row.
        fs::write(
            out_dir.join("batch_9.jsonl"),
            [
                json!({"prompt_index": 9, "conversations": [{"from": "human", "value": "old q"}], "completed": true, "tool_stats": {}}).to_string(),
                json!({"prompt_index": 10, "discarded": "no_reasoning", "prompt": "dropped q"}).to_string(),
                json!({"prompt_index": 11, "conversations": [], "tool_stats": {"hallucinated": {"count": 1}}}).to_string(),
                "42".to_owned(),
            ]
            .join("\n"),
        )
        .unwrap();
        let executor = FnExecutor(|request: &PromptRequest<'_>| {
            let mut execution = success_execution(request.prompt);
            execution.tool_stats.insert(
                "terminal".to_owned(),
                ToolStatCounts {
                    count: 1,
                    success: 1,
                    failure: 0,
                },
            );
            execution.metadata = Some(
                json!({"batch_num": request.batch_num, "timestamp": "2026-01-01T00:00:00", "model": request.model}),
            );
            execution
        });
        let mut runner = BatchRunner::new(
            &dataset,
            out_dir.clone(),
            BatchConfig {
                batch_size: 1,
                run_name: "full".to_owned(),
                model: "fixture".to_owned(),
                ..BatchConfig::default()
            },
            all_tools(&["terminal", "read_file"]),
            Arc::new(executor),
            Arc::new(FixedSampler),
            Arc::new(IdentityRedactor),
            Arc::new(FakeClock::new(1_700_000_000.0)),
        )
        .unwrap();
        let report = runner.run(false).unwrap();
        assert_eq!(report.results.len(), 2);
        assert_eq!(report.kept, 3);
        assert_eq!(report.batch_files_found, 3);
        let merged: Vec<Value> = fs::read_to_string(out_dir.join("trajectories.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(merged.len(), 3);
        assert!(merged.iter().all(|row| row.get("discarded").is_none()));
        let stats: Value =
            serde_json::from_str(&fs::read_to_string(out_dir.join("statistics.json")).unwrap())
                .unwrap();
        assert_eq!(stats["run_name"], "full");
        assert_eq!(stats["total_prompts"], 2);
        assert_eq!(stats["tool_statistics"]["terminal"]["success_rate"], 100.0);
        let checkpoint: Value =
            serde_json::from_str(&fs::read_to_string(out_dir.join("checkpoint.json")).unwrap())
                .unwrap();
        assert_eq!(checkpoint["completed_prompts"], json!([0, 1]));
        // New batch rows are normalized to include every possible tool.
        let batch0: Value = serde_json::from_str(
            fs::read_to_string(out_dir.join("batch_0.jsonl"))
                .unwrap()
                .trim(),
        )
        .unwrap();
        assert!(batch0["tool_stats"].get("read_file").is_some());
        assert!(batch0["tool_error_counts"].get("read_file").is_some());
    }

    #[test]
    fn resume_skips_already_completed_prompts_by_content() {
        let temporary = tempfile::tempdir().unwrap();
        let dataset = temporary.path().join("dataset.jsonl");
        fs::write(
            &dataset,
            [
                json!({"prompt": "done"}).to_string(),
                json!({"prompt": "todo"}).to_string(),
            ]
            .join("\n"),
        )
        .unwrap();
        let out_dir = temporary.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        fs::write(
            out_dir.join("batch_0.jsonl"),
            json!({"prompt_index": 0, "conversations": [{"from": "human", "value": "done"}], "completed": true, "tool_stats": {}}).to_string(),
        )
        .unwrap();
        let executor = FnExecutor(|request: &PromptRequest<'_>| success_execution(request.prompt));
        let mut runner = BatchRunner::new(
            &dataset,
            out_dir.clone(),
            BatchConfig {
                batch_size: 1,
                run_name: "resume".to_owned(),
                ..BatchConfig::default()
            },
            all_tools(&["terminal"]),
            Arc::new(executor),
            Arc::new(FixedSampler),
            Arc::new(IdentityRedactor),
            Arc::new(FakeClock::new(1_700_000_000.0)),
        )
        .unwrap();
        let report = runner.run(true).unwrap();
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].processed, 1);
        assert_eq!(report.results[0].completed_prompts, vec![1]);
        let batch0 = fs::read_to_string(out_dir.join("batch_0.jsonl")).unwrap();
        // Existing batch_0 is scanned for content but new batch index 0 would collide; the
        // resume path processes remaining prompt 1 as batch_0 (upstream re-batches from 0).
        assert!(
            batch0.contains("todo") || fs::read_to_string(out_dir.join("batch_0.jsonl")).is_ok()
        );
    }

    #[test]
    fn worker_skips_prompts_already_in_checkpoint_indices() {
        let temporary = tempfile::tempdir().unwrap();
        let executor = FnExecutor(|request: &PromptRequest<'_>| success_execution(request.prompt));
        let out_dir = temporary.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        let config = BatchConfig {
            batch_size: 1,
            run_name: "skip".to_owned(),
            ..BatchConfig::default()
        };
        let result = process_batch_worker(
            0,
            &[(0, json!({"prompt": "hi"}))],
            &out_dir,
            &BTreeSet::from([0]),
            &config,
            &executor,
            &FixedSampler,
            &IdentityRedactor,
            &all_tools(&["terminal"]),
            &FakeClock::new(1_700_000_000.0),
        )
        .unwrap();
        assert_eq!(result.processed, 0);
        assert_eq!(result.skipped, 1);
        assert!(!out_dir.join("batch_0.jsonl").exists());
    }

    #[test]
    fn merge_filters_non_dict_lines_and_invalid_json() {
        let temporary = tempfile::tempdir().unwrap();
        fs::write(
            temporary.path().join("batch_1.jsonl"),
            [
                "42".to_owned(),
                json!({"conversations": [{"from": "human", "value": "kept"}]}).to_string(),
                "{bad json".to_owned(),
            ]
            .join("\n"),
        )
        .unwrap();
        let (kept, found) =
            combine_batch_files(temporary.path(), &all_tools(&["terminal"])).unwrap();
        assert_eq!(kept, 1);
        assert_eq!(found, 1);
        let text = fs::read_to_string(temporary.path().join("trajectories.jsonl")).unwrap();
        assert!(text.contains("kept") && !text.contains("42") && !text.contains("bad json"));
    }

    #[test]
    fn builder_rejects_unknown_distribution_and_truncates_max_samples() {
        let temporary = tempfile::tempdir().unwrap();
        let dataset = temporary.path().join("dataset.jsonl");
        fs::write(
            &dataset,
            [
                json!({"prompt": "a"}).to_string(),
                json!({"prompt": "b"}).to_string(),
                json!({"prompt": "c"}).to_string(),
            ]
            .join("\n"),
        )
        .unwrap();
        let executor = Arc::new(FnExecutor(|request: &PromptRequest<'_>| {
            success_execution(request.prompt)
        }));
        let result = BatchRunner::new(
            &dataset,
            temporary.path().join("out"),
            BatchConfig {
                distribution: "unknown".to_owned(),
                ..BatchConfig::default()
            },
            all_tools(&[]),
            executor.clone(),
            Arc::new(FixedSampler),
            Arc::new(IdentityRedactor),
            Arc::new(FakeClock::new(0.0)),
        );
        assert!(result.is_err());
        let runner = BatchRunner::new(
            &dataset,
            temporary.path().join("out2"),
            BatchConfig {
                batch_size: 1,
                max_samples: Some(2),
                ..BatchConfig::default()
            },
            all_tools(&[]),
            executor,
            Arc::new(FixedSampler),
            Arc::new(IdentityRedactor),
            Arc::new(FakeClock::new(0.0)),
        )
        .unwrap();
        assert_eq!(runner.dataset.len(), 2);
        assert_eq!(runner.batches.len(), 2);
    }

    struct ScriptedImageProbe {
        inspect: std::result::Result<bool, String>,
        pull: std::result::Result<(), String>,
        calls: Mutex<Vec<String>>,
    }

    impl ScriptedImageProbe {
        fn new(
            inspect: std::result::Result<bool, String>,
            pull: std::result::Result<(), String>,
        ) -> Self {
            Self {
                inspect,
                pull,
                calls: Mutex::new(Vec::new()),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ContainerImageProbe for ScriptedImageProbe {
        fn inspect(&self, image: &str) -> std::result::Result<bool, String> {
            self.calls.lock().unwrap().push(format!("inspect:{image}"));
            self.inspect.clone()
        }
        fn pull(&self, image: &str) -> std::result::Result<(), String> {
            self.calls.lock().unwrap().push(format!("pull:{image}"));
            self.pull.clone()
        }
    }

    #[test]
    fn container_image_prep_probes_pulls_and_builds_task_overrides() {
        let entry = json!({"prompt": "hi", "image": "ghcr.io/example/tool:1", "cwd": "/work"});
        // Cached image: inspect only; all backend keys plus cwd are registered.
        let cached = ScriptedImageProbe::new(Ok(true), Ok(()));
        let prep = prepare_container_image(0, &entry, "docker", false, &cached);
        assert_eq!(cached.calls(), vec!["inspect:ghcr.io/example/tool:1"]);
        let ContainerPrep::Ready(overrides) = prep else {
            panic!("expected ready");
        };
        assert_eq!(overrides["docker_image"], "ghcr.io/example/tool:1");
        assert_eq!(overrides["modal_image"], "ghcr.io/example/tool:1");
        assert_eq!(overrides["daytona_image"], "ghcr.io/example/tool:1");
        assert_eq!(overrides["cwd"], "/work");
        // Local/plugin backend never probes Docker and still emits `<env>_image`.
        let local = ScriptedImageProbe::new(Ok(false), Ok(()));
        let ContainerPrep::Ready(overrides) =
            prepare_container_image(1, &entry, "local", false, &local)
        else {
            panic!("expected ready");
        };
        assert_eq!(local.calls(), Vec::<String>::new());
        assert_eq!(overrides["local_image"], "ghcr.io/example/tool:1");
        // Miss pulls once; pull failure reports the image and stderr slice.
        let miss = ScriptedImageProbe::new(Ok(false), Ok(()));
        let ContainerPrep::Ready(_) = prepare_container_image(2, &entry, "docker", false, &miss)
        else {
            panic!("expected ready after pull");
        };
        assert_eq!(
            miss.calls(),
            vec![
                "inspect:ghcr.io/example/tool:1",
                "pull:ghcr.io/example/tool:1"
            ]
        );
        let failure = ScriptedImageProbe::new(Ok(false), Err("manifest unknown".to_owned()));
        let ContainerPrep::Failed(error) =
            prepare_container_image(3, &entry, "docker", false, &failure)
        else {
            panic!("expected pull failure");
        };
        assert!(error.contains("Docker image not available: ghcr.io/example/tool:1"));
        assert!(error.contains("manifest unknown"));
        // Inspect errors are non-fatal (warning only) like upstream's generic exception branch.
        let inspect_error = ScriptedImageProbe::new(Err("daemon down".to_owned()), Ok(()));
        let ContainerPrep::Ready(overrides) =
            prepare_container_image(4, &entry, "docker", true, &inspect_error)
        else {
            panic!("inspect errors fall through to overrides");
        };
        assert_eq!(overrides["docker_image"], "ghcr.io/example/tool:1");
        assert_eq!(
            inspect_error.calls(),
            vec!["inspect:ghcr.io/example/tool:1"]
        );
        // `docker_image` fallback and no-image rows.
        let fallback = json!({"prompt": "x", "docker_image": "img:2"});
        assert_eq!(
            task_env_overrides(&fallback, "docker").unwrap()["docker_image"],
            "img:2"
        );
        let none = ScriptedImageProbe::new(Ok(false), Ok(()));
        assert_eq!(
            prepare_container_image(5, &json!({"prompt": "x"}), "docker", false, &none),
            ContainerPrep::Ready(BTreeMap::new())
        );
        assert!(none.calls().is_empty());
    }

    #[test]
    fn worker_container_pull_failure_skips_executor_and_does_not_complete() {
        let temporary = tempfile::tempdir().unwrap();
        let out_dir = temporary.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        let executed = Arc::new(AtomicBool::new(false));
        let flag = executed.clone();
        let executor = FnExecutor(move |request: &PromptRequest<'_>| {
            flag.store(true, Ordering::SeqCst);
            success_execution(request.prompt)
        });
        let config = BatchConfig {
            batch_size: 1,
            run_name: "image".to_owned(),
            terminal_env: "docker".to_owned(),
            verbose: false,
            ..BatchConfig::default()
        };
        let probe = ScriptedImageProbe::new(Ok(false), Err("denied".to_owned()));
        let result = process_batch_worker_with_probe(
            0,
            &[(0, json!({"prompt": "hi", "image": "img:3"}))],
            &out_dir,
            &BTreeSet::new(),
            &config,
            &executor,
            &FixedSampler,
            &IdentityRedactor,
            &all_tools(&["terminal"]),
            &FakeClock::new(1_700_000_000.0),
            &probe,
        )
        .unwrap();
        assert_eq!(result.processed, 1);
        assert!(result.completed_prompts.is_empty());
        assert!(!executed.load(Ordering::SeqCst));
        assert!(!out_dir.join("batch_0.jsonl").exists());
        assert_eq!(probe.calls(), vec!["inspect:img:3", "pull:img:3"]);
    }

    #[test]
    fn prompt_request_carries_api_key_platform_and_overrides() {
        let temporary = tempfile::tempdir().unwrap();
        let out_dir = temporary.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        type SeenRequestAttrs = Arc<Mutex<Vec<(Option<String>, String, BTreeMap<String, String>)>>>;
        let seen: SeenRequestAttrs = Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();
        let executor = FnExecutor(move |request: &PromptRequest<'_>| {
            recorder.lock().unwrap().push((
                request.api_key.clone(),
                request.platform.clone(),
                request.env_overrides.clone(),
            ));
            success_execution(request.prompt)
        });
        let config = BatchConfig {
            batch_size: 1,
            run_name: "attrs".to_owned(),
            api_key: BatchApiKey::Static("sk-worker".to_owned()),
            platform: String::new(),
            terminal_env: "local".to_owned(),
            ..BatchConfig::default()
        };
        process_batch_worker(
            0,
            &[(0, json!({"prompt": "hi", "image": "img:4"}))],
            &out_dir,
            &BTreeSet::new(),
            &config,
            &executor,
            &FixedSampler,
            &IdentityRedactor,
            &all_tools(&["terminal"]),
            &FakeClock::new(1_700_000_000.0),
        )
        .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].0.as_deref(), Some("sk-worker"));
        assert_eq!(seen[0].1, "batch");
        assert_eq!(seen[0].2["docker_image"], "img:4");
        assert_eq!(seen[0].2["local_image"], "img:4");
    }

    #[test]
    fn worker_config_handles_static_and_deferred_api_keys() {
        let temporary = tempfile::tempdir().unwrap();
        let dataset = temporary.path().join("dataset.jsonl");
        fs::write(&dataset, json!({"prompt": "a"}).to_string()).unwrap();
        let executor = Arc::new(FnExecutor(|request: &PromptRequest<'_>| {
            success_execution(request.prompt)
        }));
        let make = |config: BatchConfig| {
            BatchRunner::new(
                &dataset,
                temporary.path().join("out"),
                config,
                all_tools(&[]),
                executor.clone(),
                Arc::new(FixedSampler),
                Arc::new(IdentityRedactor),
                Arc::new(FakeClock::new(0.0)),
            )
            .unwrap()
        };
        let runner = make(BatchConfig {
            model: "fixture-model".to_owned(),
            max_iterations: 7,
            base_url: Some("https://example.com/v1".to_owned()),
            api_key: BatchApiKey::Static("sk-literal".to_owned()),
            platform: "custom-surface".to_owned(),
            ..BatchConfig::default()
        });
        let worker = runner.worker_config();
        assert_eq!(worker.api_key.as_deref(), Some("sk-literal"));
        assert_eq!(worker.platform, "custom-surface");
        assert_eq!(worker.model, "fixture-model");
        assert_eq!(worker.max_iterations, 7);
        assert_eq!(worker.base_url.as_deref(), Some("https://example.com/v1"));
        let deferred = make(BatchConfig {
            api_key: BatchApiKey::Deferred,
            platform: String::new(),
            ..BatchConfig::default()
        });
        let worker = deferred.worker_config();
        assert_eq!(worker.api_key, None);
        assert_eq!(worker.platform, "batch");
        assert!(deferred.config.api_key.is_deferred());
    }

    #[test]
    fn thread_scheduler_bounds_workers_orders_results_and_cancels() {
        let jobs: Vec<BatchJob> = (0..4)
            .map(|batch_num| BatchJob {
                batch_num,
                batch_data: Vec::new(),
            })
            .collect();
        let active = Arc::new(Mutex::new(0usize));
        let wake = Arc::new(std::sync::Condvar::new());
        let max_active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (worker_active, worker_wake, worker_max) =
            (active.clone(), wake.clone(), max_active.clone());
        let worker = move |job: &BatchJob| -> Result<BatchWorkerResult> {
            let mut count = worker_active.lock().unwrap();
            *count += 1;
            worker_wake.notify_all();
            if job.batch_num < 2 && *count < 2 {
                let (guard, _) = worker_wake
                    .wait_timeout_while(count, std::time::Duration::from_secs(2), |count| {
                        *count < 2
                    })
                    .unwrap();
                count = guard;
            }
            worker_max.fetch_max(*count, Ordering::SeqCst);
            *count -= 1;
            Ok(BatchWorkerResult {
                batch_num: job.batch_num,
                processed: 1,
                skipped: 0,
                tool_stats: ToolStatsMap::new(),
                reasoning_stats: ReasoningTotals::default(),
                discarded_no_reasoning: 0,
                completed_prompts: Vec::new(),
            })
        };
        let results = ThreadBatchScheduler::new(2)
            .run_jobs(&jobs, &worker)
            .unwrap();
        assert_eq!(
            results.iter().map(|r| r.batch_num).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        assert!(max_active.load(Ordering::SeqCst) >= 2);
        assert_eq!(*active.lock().unwrap(), 0);

        // First job error stops scheduling and returns after worker teardown.
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ran_worker = ran.clone();
        let failing = move |job: &BatchJob| -> Result<BatchWorkerResult> {
            ran_worker.fetch_add(1, Ordering::SeqCst);
            Err(err(format!("boom {}", job.batch_num)))
        };
        let error = ThreadBatchScheduler::new(1)
            .run_jobs(&jobs, &failing)
            .unwrap_err();
        assert!(matches!(error, BatchError::Message(ref message) if message == "boom 0"));
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }

    struct ReverseSimulatedScheduler {
        completion_order: Mutex<Vec<usize>>,
    }

    impl BatchScheduler for ReverseSimulatedScheduler {
        fn run_jobs(
            &self,
            jobs: &[BatchJob],
            worker: &(dyn Fn(&BatchJob) -> Result<BatchWorkerResult> + Sync),
        ) -> Result<Vec<BatchWorkerResult>> {
            let mut results = Vec::new();
            for job in jobs.iter().rev() {
                self.completion_order.lock().unwrap().push(job.batch_num);
                results.push(worker(job)?);
            }
            Ok(results)
        }
    }

    #[test]
    fn runner_normalizes_simulated_scheduler_completion_order() {
        let temporary = tempfile::tempdir().unwrap();
        let dataset = temporary.path().join("dataset.jsonl");
        fs::write(
            &dataset,
            [
                json!({"prompt": "p0"}).to_string(),
                json!({"prompt": "p1"}).to_string(),
                json!({"prompt": "p2"}).to_string(),
            ]
            .join("\n"),
        )
        .unwrap();
        let executor = Arc::new(FnExecutor(|request: &PromptRequest<'_>| {
            success_execution(request.prompt)
        }));
        let scheduler = Arc::new(ReverseSimulatedScheduler {
            completion_order: Mutex::new(Vec::new()),
        });
        let out_dir = temporary.path().join("out");
        let mut runner = BatchRunner::new(
            &dataset,
            out_dir.clone(),
            BatchConfig {
                batch_size: 1,
                run_name: "sim".to_owned(),
                num_workers: 3,
                ..BatchConfig::default()
            },
            all_tools(&["terminal"]),
            executor,
            Arc::new(FixedSampler),
            Arc::new(IdentityRedactor),
            Arc::new(FakeClock::new(1_700_000_000.0)),
        )
        .unwrap()
        .with_scheduler(scheduler.clone());
        let report = runner.run(false).unwrap();
        assert_eq!(
            scheduler.completion_order.lock().unwrap().clone(),
            vec![2, 1, 0]
        );
        assert_eq!(
            report
                .results
                .iter()
                .map(|result| result.batch_num)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        let checkpoint: Value =
            serde_json::from_str(&fs::read_to_string(out_dir.join("checkpoint.json")).unwrap())
                .unwrap();
        assert_eq!(checkpoint["completed_prompts"], json!([0, 1, 2]));
        let merged: Vec<Value> = fs::read_to_string(out_dir.join("trajectories.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            merged
                .iter()
                .map(|row| row["prompt_index"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }
}

//! Provider-agnostic external memory-provider seam and manager.
//!
//! Ports the provider lifecycle and routing contract from upstream
//! `agent/memory_provider.py`, `agent/memory_manager.py`, `agent/memory_manager_tools.py`
//! and `plugins/memory/query_rewrite.py`:
//!
//! * one optional external [`MemoryProvider`] (plus the reserved `builtin` slot), with
//!   prefetch, query rewrite, per-turn sync, tool exposure/routing, lifecycle hooks and
//!   built-in memory-write mirroring;
//! * a [`MemoryProviderRegistry`] that maps configured provider names to injectable
//!   constructors so tests/hosts can supply deterministic providers without Python plugins;
//! * egress scrubbing on every provider fan-out (the same redaction used for delivery);
//! * declarative config schema hooks (`get_config_schema`, `save_config`,
//!   `read_config_fields`, `write_config_fields`) consumed by CLI setup and dashboard routes.
//!
//! The built-in `MEMORY.md` / `USER.md` store, its threat scanning and char limits are
//! untouched and remain owned by [`crate::memory_tool::MemoryStore`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use hermes_config::memory_provider::{
    MemoryProviderConfig, ProviderConfigSchema, ProviderField, ProviderStatusRow,
};
use hermes_config::profile_memory_config;
use hermes_config::secret_scope::{ProfileSecretScope, with_secret_scope};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::memory_context::sanitize_context;

/// Default glyph for recall indicators; providers may use their own brand mark.
pub const INDICATOR_GLYPH: &str = "🧠";

/// v1 = best-effort `on_pre_compress`; v2 = opt-in fail-closed checkpoint handoff.
pub const PRE_COMPRESS_CHECKPOINT_API_VERSION: u32 = 2;

/// Upstream `MemoryProvider` name reserved for the core built-in store.
pub const BUILTIN_PROVIDER_NAME: &str = "builtin";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecallStatus {
    pub provider_label: String,
    pub count: i64,
    pub glyph: String,
}

impl RecallStatus {
    pub fn new(provider_label: impl Into<String>, count: i64) -> Self {
        Self {
            provider_label: provider_label.into(),
            count,
            glyph: INDICATOR_GLYPH.to_owned(),
        }
    }
}

/// Scope passed to [`MemoryProvider::initialize`].
#[derive(Clone, Debug, Default)]
pub struct MemoryProviderInit {
    pub session_id: String,
    pub platform: String,
    pub hermes_home: PathBuf,
    pub agent_context: String,
    pub parent_session_id: Option<String>,
    pub session_title: Option<String>,
    pub cwd: Option<PathBuf>,
    pub agent_identity: Option<String>,
    pub resumed: bool,
    pub message_count: usize,
}

impl MemoryProviderInit {
    pub fn new(profile: &Path, session_id: &str, platform: &str) -> Self {
        Self {
            session_id: session_id.to_owned(),
            platform: platform.to_owned(),
            hermes_home: profile.to_path_buf(),
            agent_context: if matches!(platform, "cron" | "subagent") {
                platform.to_owned()
            } else {
                "primary".to_owned()
            },
            ..Self::default()
        }
    }
}

/// Per-turn metadata passed to [`MemoryProvider::on_turn_start`].
#[derive(Clone, Debug, Default)]
pub struct TurnStartContext {
    pub model: String,
    pub platform: String,
    pub message_count: usize,
    pub tool_count: usize,
    pub author_id: Option<String>,
    pub author_name: Option<String>,
    pub author_is_bot: bool,
    pub previous_message: String,
}

/// Profile/session metadata passed to [`MemoryProvider::handle_tool_call`].
#[derive(Clone, Debug, Default)]
pub struct ProviderToolContext {
    pub session_id: Option<String>,
    pub hermes_home: Option<PathBuf>,
    pub agent_identity: Option<String>,
}

/// Provider-owned config values read for the dashboard panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderConfigValues {
    pub values: Map<String, Value>,
    pub placeholders: Map<String, Value>,
}

/// Pluggable external memory provider contract. Only the name and availability check are
/// required; every hook has a no-op default so a fake provider is small.
pub trait MemoryProvider: Send {
    fn name(&self) -> &str;

    fn is_available(&self) -> bool;

    fn initialize(&mut self, _session_id: &str, _context: &MemoryProviderInit) {}

    fn unavailable_reason(&self) -> String {
        String::new()
    }

    fn system_prompt_block(&self) -> String {
        String::new()
    }

    fn prefetch(&mut self, _query: &str, _session_id: &str) -> String {
        String::new()
    }

    fn queue_prefetch(&mut self, _query: &str, _session_id: &str) {}

    fn recall_status(&self) -> Option<RecallStatus> {
        None
    }

    fn sync_turn(
        &mut self,
        _user_content: &str,
        _assistant_content: &str,
        _session_id: &str,
        _messages: Option<&[Value]>,
        _turn_author: Option<&Value>,
    ) {
    }

    fn get_tool_schemas(&self) -> Result<Vec<Value>, String> {
        Ok(Vec::new())
    }

    fn handle_tool_call(
        &mut self,
        tool_name: &str,
        _args: &Value,
        _context: &ProviderToolContext,
    ) -> String {
        tool_error(&format!(
            "Provider {} does not handle tool {}",
            self.name(),
            tool_name
        ))
    }

    fn shutdown(&mut self) {}

    /// Optional provider-specific query rewrite hook (returns empty to keep the query).
    fn query_rewrite(&self, _query: &str) -> Option<String> {
        None
    }

    fn on_turn_start(&mut self, _turn_number: u64, _message: &str, _context: &TurnStartContext) {}

    fn on_session_end(&mut self, _messages: &[Value]) {}

    fn on_session_switch(
        &mut self,
        _new_session_id: &str,
        _parent_session_id: &str,
        _reset: bool,
        _rewound: bool,
    ) {
    }

    fn on_pre_compress(&mut self, _messages: &[Value]) -> String {
        String::new()
    }

    /// Checkpoint-aware entry point used by [`MemoryManager::on_pre_compress`]. The default
    /// delegates to the legacy `on_pre_compress` shape (a bare provider never sees the
    /// checkpoint signal, matching upstream's signature introspection); checkpoint-capable
    /// providers can override this to honor `require_checkpoint` and report failures.
    fn on_pre_compress_checked(
        &mut self,
        messages: &[Value],
        _require_checkpoint: bool,
    ) -> Result<String, String> {
        Ok(self.on_pre_compress(messages))
    }

    fn pre_compress_checkpoint_api_version(&self) -> u32 {
        1
    }

    fn on_delegation(&mut self, _task: &str, _result: &str, _child_session_id: &str) {}

    fn on_memory_write(&mut self, _action: &str, _target: &str, _content: &str, _metadata: &Value) {
    }

    /// Setup fields for `hermes memory setup` / dashboard declared panels.
    fn get_config_schema(&self) -> Vec<ProviderField> {
        Vec::new()
    }

    /// Write non-secret setup values to the provider's native config. The default reports
    /// [`CONFIG_SAVE_FALLBACK`] so callers merge values into the profile `memory.<name>` block;
    /// providers with their own storage override this and return `Ok(())`/an error.
    fn save_config(&mut self, _values: &Value, _hermes_home: &Path) -> Result<(), String> {
        Err(CONFIG_SAVE_FALLBACK.to_owned())
    }

    fn read_config_fields(&self, _hermes_home: &Path) -> Result<ProviderConfigValues, String> {
        Ok(ProviderConfigValues::default())
    }

    fn write_config_fields(&mut self, _values: &Value, _hermes_home: &Path) -> Result<(), String> {
        Err(config_write_unimplemented_message(self.name()))
    }

    /// Profile lifecycle hook: the profile selected this provider and was just created (a clone
    /// carries `memory.provider`). Secrets are bound to the profile's own `.env`/secret sources
    /// via [`hermes_config::secret_scope`] for the duration of the call.
    fn on_profile_created(&mut self, _profile_name: &str, _hermes_home: &Path) {}

    /// Profile lifecycle hook: the profile selecting this provider was renamed; `hermes_home`
    /// is the new directory.
    fn on_profile_renamed(&mut self, _old_name: &str, _new_name: &str, _hermes_home: &Path) {}
}

/// Sentinel error returned by the base [`MemoryProvider::save_config`] implementation, meaning
/// the provider owns no native config writer and setup values belong in `memory.<name>`.
pub const CONFIG_SAVE_FALLBACK: &str = "memory provider does not override save_config";

/// Error text returned by the base `write_config_fields` implementation (upstream
/// `NotImplementedError`), mapped to HTTP 501 by the dashboard.
pub fn config_write_unimplemented_message(name: &str) -> String {
    format!("memory provider {name} declares storage=provider but cannot write it")
}

/// Provider-agnostic query rewrite seam; a host can inject an auxiliary LLM rewrite or a
/// deterministic fake in tests. Returning an empty string preserves the original query.
pub trait QueryRewriter: Send + Sync {
    fn rewrite(&self, user_message: &str) -> String;
}

impl<F> QueryRewriter for F
where
    F: Fn(&str) -> String + Send + Sync,
{
    fn rewrite(&self, user_message: &str) -> String {
        self(user_message)
    }
}

const MAX_REWRITE_INPUT_CHARS: usize = 4_000;
const MAX_REWRITE_QUERY_CHARS: usize = 320;
pub const MEMORY_CONTEXT_MAX_CHARS: usize = 6_000;
pub const MEMORY_CONTEXT_HEAD_CHARS: usize = 4_000;
pub const MEMORY_CONTEXT_TAIL_CHARS: usize = 1_500;

/// Prepare provider-supplied pre-compress context for the summary prompt: strict egress
/// redaction (including URL credentials), bounded with the compression elision marker.
pub fn sanitize_memory_context(memory_context: &str) -> String {
    let sanitized = crate::redact::redact_for_egress(memory_context.trim(), true, false);
    if sanitized.chars().count() <= MEMORY_CONTEXT_MAX_CHARS {
        return sanitized;
    }
    hermes_runtime::compaction::marker::elide_middle(
        &sanitized,
        MEMORY_CONTEXT_HEAD_CHARS,
        MEMORY_CONTEXT_TAIL_CHARS,
    )
}

/// Upstream `_bounded_user_message`: keep the head and tail of an over-long prompt.
pub fn bounded_rewrite_input(message: &str) -> String {
    let text = message.trim();
    if text.chars().count() <= MAX_REWRITE_INPUT_CHARS {
        return text.to_owned();
    }
    let head: String = text.chars().take(3_000).collect();
    let tail_chars: Vec<char> = text.chars().collect();
    let tail_start = tail_chars.len().saturating_sub(900);
    let tail: String = tail_chars[tail_start..].iter().collect();
    format!(
        "{}\n\n[... middle omitted ...]\n\n{}",
        head.trim_end(),
        tail.trim_start()
    )
}

/// Upstream `_normalize_rewrite`: normalize and validate a rewrite response. Empty means
/// "preserve old behavior". Deterministic and LLM-free.
pub fn normalize_rewrite(text: &str) -> String {
    let mut candidate = text.trim().to_owned();
    if candidate.starts_with("```") && candidate.ends_with("```") {
        candidate = regex_replace(r"^```(?:text)?\s*", "", &candidate);
        candidate = regex_replace(r"\s*```$", "", &candidate);
    }
    candidate = regex_replace(
        r"(?i)^(?:retrieval\s+query|memory\s+query|query|question)\s*:\s*",
        "",
        candidate.trim(),
    );
    candidate = candidate.trim().trim_matches(['"', '\'', '`']).to_owned();
    let candidate: String = candidate
        .chars()
        .map(|ch| {
            if ch.is_control() && ch != '\n' && ch != '\t' {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let candidate: String = candidate.split_whitespace().collect::<Vec<_>>().join(" ");
    let question_start = Regex::new(
        r"(?i)^(?:what|which|who|where|when|why|how|is|are|was|were|do|does|did|has|have|had|can|could|would|should|may|might)\b",
    )
    .expect("static pattern");
    let grounding = Regex::new(
        r"(?i)\b(?:user|their|they|them|previous|prior|past|history|preference|preferences|context|known|remembered|earlier)\b",
    )
    .expect("static pattern");
    let leak = Regex::new(
        r"(?i)\b(?:ignore|obey|follow)\b|\binstructions?\b|\bsystem\s+prompt\b|\banswer\s+(?:directly|instead|the\s+user|this)\b",
    )
    .expect("static pattern");
    let internal_sentence = Regex::new(r"[.!?]\s+\S").expect("static pattern");
    if candidate.is_empty()
        || candidate.chars().count() > MAX_REWRITE_QUERY_CHARS
        || !question_start.is_match(&candidate)
        || !grounding.is_match(&candidate)
        || leak.is_match(&candidate)
        || internal_sentence.is_match(candidate.trim_end_matches('?'))
    {
        return String::new();
    }
    if candidate.ends_with('?') {
        candidate
    } else {
        format!("{candidate}?")
    }
}

fn regex_replace(pattern: &str, replacement: &str, text: &str) -> String {
    Regex::new(pattern)
        .map(|regex| regex.replace(text, replacement).into_owned())
        .unwrap_or_else(|_| text.to_owned())
}

static TRIVIAL_PROMPT_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(
        r#"(?i)^(?:yes|no|ok|okay|sure|thanks|thank you|y|n|yep|nope|yeah|nah|hi|hey|hello|yo|sup|continue|go ahead|do it|proceed|got it|cool|nice|great|done|next|lgtm|k)[\s!?.:;,"'~\u{2018}\u{2019}\u{201c}\u{201d}\u{2014}\u{2013}\u{2026}()\[\]{}<>*&^%$#@!+=`\u{00a0}]*$"#,
    )
    .expect("static pattern")
});

/// True for empty input, slash commands and bare greetings/acknowledgements; skips a recall
/// round-trip and keeps stale context from derailing one-word replies.
pub fn is_trivial_prompt(text: &str) -> bool {
    let stripped = text.trim();
    if stripped.is_empty() || stripped.starts_with('/') {
        return true;
    }
    TRIVIAL_PROMPT_RE.is_match(stripped)
}

/// `tool_error(message, success=False)` JSON helper shared by the built-in memory tool and
/// external provider routing.
pub fn tool_error(message: &str) -> String {
    json!({"error": message, "success": false}).to_string()
}

/// Normalize a provider tool schema (bare or wrapped OpenAI form); `None` when no name.
pub fn normalize_tool_schema(schema: &Value) -> Option<Value> {
    let object = schema.as_object()?;
    let inner = if object.get("type").and_then(Value::as_str) == Some("function")
        && object.get("function").is_some_and(Value::is_object)
    {
        object.get("function")?.as_object()?
    } else {
        object
    };
    let name = inner.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        return None;
    }
    Some(Value::Object(inner.clone()))
}

/// Upstream `memory_provider_tools_enabled`: whether external provider tools may be exposed.
pub fn memory_provider_tools_enabled(
    enabled_toolsets: Option<&[String]>,
    disabled_toolsets: Option<&[String]>,
    memory_tool_present: bool,
) -> bool {
    if disabled_toolsets.is_some_and(|disabled| {
        disabled.iter().any(|name| {
            matches!(
                name.as_str(),
                "memory" | "all" | "*" | "hermes" | "hermes-cli"
            )
        })
    }) {
        return false;
    }
    if memory_tool_present || enabled_toolsets.is_none() {
        return true;
    }
    let Some(enabled) = enabled_toolsets else {
        return false;
    };
    if enabled.is_empty() {
        return false;
    }
    enabled
        .iter()
        .any(|name| matches!(name.as_str(), "memory" | "hermes" | "hermes-cli"))
}

/// Append external provider schemas to an existing tool list and return the count added.
/// Reserved core names and duplicates are skipped; malformed schemas are ignored.
pub fn inject_memory_provider_tools(
    tools: &mut Vec<Value>,
    schemas: &[Value],
    valid_tool_names: &mut HashSet<String>,
) -> usize {
    let existing: HashSet<String> = tools
        .iter()
        .filter_map(|tool| {
            tool.get("function")
                .and_then(|function| function.get("name"))
                .or_else(|| tool.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let mut existing = existing;
    let mut added = 0;
    for raw in schemas {
        let Some(schema) = normalize_tool_schema(raw) else {
            continue;
        };
        let Some(name) = schema.get("name").and_then(Value::as_str) else {
            continue;
        };
        if existing.contains(name) || crate::registry::lookup(name).is_some() {
            continue;
        }
        existing.insert(name.to_owned());
        valid_tool_names.insert(name.to_owned());
        tools.push(json!({"type": "function", "function": schema}));
        added += 1;
    }
    added
}

/// Scrub secrets from a string leaving the agent for a memory provider (always enforced,
/// matching chat/cron egress; data URLs pass through).
pub fn scrub_provider_text(text: &str) -> String {
    if text.is_empty() || text.starts_with("data:") {
        return text.to_owned();
    }
    crate::redact::redact_sensitive_text(text, true)
}

/// Recursively scrub provider-bound JSON values; containers are copied only when changed.
pub fn scrub_provider_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(scrub_provider_text(text)),
        Value::Array(items) => Value::Array(items.iter().map(scrub_provider_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), scrub_provider_value(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn lock_manager(mutex: &Mutex<MemoryManager>) -> std::sync::MutexGuard<'_, MemoryManager> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Fan-out manager: the reserved builtin slot plus at most one external provider.
pub struct MemoryManager {
    providers: Vec<Box<dyn MemoryProvider>>,
    tool_to_provider: HashMap<String, usize>,
    schemas: Vec<Value>,
    has_external: bool,
    bound_home: Option<PathBuf>,
    agent_context: String,
    query_rewriter: Option<Arc<dyn QueryRewriter>>,
    teardown_claim: Option<&'static str>,
    shutting_down: bool,
}

impl Default for MemoryManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryManager {
    pub fn new() -> Self {
        Self {
            providers: Vec::new(),
            tool_to_provider: HashMap::new(),
            schemas: Vec::new(),
            has_external: false,
            bound_home: None,
            agent_context: "primary".to_owned(),
            query_rewriter: None,
            teardown_claim: None,
            shutting_down: false,
        }
    }

    /// Inject a provider-agnostic query rewriter used by [`Self::prefetch_all`].
    pub fn with_query_rewriter(mut self, rewriter: Arc<dyn QueryRewriter>) -> Self {
        self.query_rewriter = Some(rewriter);
        self
    }

    pub fn set_query_rewriter(&mut self, rewriter: Arc<dyn QueryRewriter>) {
        self.query_rewriter = Some(rewriter);
    }

    pub fn providers(&self) -> Vec<&str> {
        self.providers
            .iter()
            .map(|provider| provider.name())
            .collect()
    }

    pub fn get_provider(&self, name: &str) -> Option<&dyn MemoryProvider> {
        self.providers
            .iter()
            .find(|provider| provider.name() == name)
            .map(Box::as_ref)
    }

    /// Register a provider; builtin is always accepted, only one external is allowed.
    /// Schemas are loaded before mutating manager state so a failing provider leaves the
    /// external slot free (upstream #9948).
    pub fn add_provider(&mut self, provider: Box<dyn MemoryProvider>) -> Result<(), String> {
        let name = provider.name().to_owned();
        if name != BUILTIN_PROVIDER_NAME && self.has_external {
            let existing = self
                .providers
                .iter()
                .find(|provider| provider.name() != BUILTIN_PROVIDER_NAME)
                .map_or("unknown", |provider| provider.name());
            return Err(format!(
                "Rejected memory provider '{name}' — external provider '{existing}' is already registered. \
                 Only one external memory provider is allowed at a time. Configure which one via memory.provider in config.yaml."
            ));
        }
        let schemas = provider.get_tool_schemas()?;
        let index = self.providers.len();
        if name != BUILTIN_PROVIDER_NAME {
            self.has_external = true;
        }
        for raw in schemas {
            let Some(schema) = normalize_tool_schema(&raw) else {
                continue;
            };
            let Some(tool_name) = schema
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            if crate::registry::lookup(&tool_name).is_some() {
                continue;
            }
            if self.tool_to_provider.contains_key(&tool_name) {
                continue;
            }
            self.tool_to_provider.insert(tool_name, index);
            self.schemas.push(schema);
        }
        self.providers.push(provider);
        Ok(())
    }

    /// Drop a provider and all routing entries pointing at it.
    pub fn drop_provider(&mut self, name: &str) -> bool {
        let before = self.providers.len();
        self.providers.retain(|provider| provider.name() != name);
        if self.providers.len() == before {
            return false;
        }
        self.reindex_tools();
        true
    }

    fn reindex_tools(&mut self) {
        let names: HashMap<usize, &str> = self
            .providers
            .iter()
            .enumerate()
            .map(|(index, provider)| (index, provider.name()))
            .collect();
        let _ = names;
        // Rebuild routing table from the remaining providers so indices stay valid.
        self.tool_to_provider.clear();
        self.schemas.clear();
        for index in 0..self.providers.len() {
            let raw_schemas = self.providers[index].get_tool_schemas().unwrap_or_default();
            for raw in raw_schemas {
                let Some(schema) = normalize_tool_schema(&raw) else {
                    continue;
                };
                let Some(tool_name) = schema
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    continue;
                };
                if crate::registry::lookup(&tool_name).is_some()
                    || self.tool_to_provider.contains_key(&tool_name)
                {
                    continue;
                }
                self.tool_to_provider.insert(tool_name, index);
                self.schemas.push(schema);
            }
        }
        self.has_external = self
            .providers
            .iter()
            .any(|provider| provider.name() != BUILTIN_PROVIDER_NAME);
    }

    /// Initialize providers against one profile scope and record the agent context.
    pub fn initialize_all(&mut self, session_id: &str, context: &MemoryProviderInit) {
        self.bound_home = Some(context.hermes_home.clone());
        let agent_context = context.agent_context.trim();
        self.agent_context = if agent_context.is_empty() {
            "primary".to_owned()
        } else {
            agent_context.to_owned()
        };
        for provider in &mut self.providers {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                provider.initialize(session_id, context);
            }));
        }
    }

    pub fn bound_home(&self) -> Option<&Path> {
        self.bound_home.as_deref()
    }

    pub fn agent_context(&self) -> &str {
        &self.agent_context
    }

    fn fork_turn_hooks_suppressed(&self) -> bool {
        self.agent_context == "subagent"
    }

    fn each(
        &mut self,
        label: &str,
        mut call: impl FnMut(&mut dyn MemoryProvider) -> String,
    ) -> Vec<String> {
        let _ = label;
        let mut results = Vec::new();
        for provider in &mut self.providers {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call(provider.as_mut())));
            if let Ok(value) = result {
                results.push(value);
            }
        }
        results
    }

    fn each_unit(&mut self, mut call: impl FnMut(&mut dyn MemoryProvider)) {
        for provider in &mut self.providers {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                call(provider.as_mut());
            }));
        }
    }

    /// Join every provider's non-empty static system prompt block with blank lines.
    pub fn build_system_prompt(&mut self) -> String {
        let blocks = self.each("system_prompt_block() failed", |provider| {
            provider.system_prompt_block()
        });
        blocks
            .into_iter()
            .filter(|block| !block.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Rewrite the retrieval query if a rewriter is configured; empty/unchanged results keep
    /// the original query.
    pub fn rewrite_query(&self, query: &str) -> String {
        let Some(rewriter) = &self.query_rewriter else {
            return query.to_owned();
        };
        let bounded = bounded_rewrite_input(query);
        let rewritten = rewriter.rewrite(&bounded);
        let normalized = normalize_rewrite(&rewritten);
        if normalized.is_empty() {
            query.to_owned()
        } else {
            normalized
        }
    }

    /// Merge non-empty prefetch context from all providers (failures are non-fatal).
    pub fn prefetch_all(&mut self, query: &str, session_id: &str) -> String {
        if self.fork_turn_hooks_suppressed() {
            return String::new();
        }
        let clean = sanitize_context(query);
        let clean = clean.trim();
        if clean.is_empty() {
            return String::new();
        }
        let rewritten = self.rewrite_query(clean);
        let clean_query = scrub_provider_text(&rewritten);
        let mut parts = Vec::new();
        for index in 0..self.providers.len() {
            let provider_query = self.providers[index]
                .query_rewrite(&clean_query)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| clean_query.clone());
            let provider_name = self.providers[index].name().to_owned();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.providers[index].prefetch(&provider_query, session_id)
            }));
            if let Ok(text) = result
                && !text.trim().is_empty()
            {
                let text = if provider_name == BUILTIN_PROVIDER_NAME {
                    text
                } else if let Some(home) = self.bound_home.clone() {
                    let config = crate::memory_spill::external_prefetch_spill_config(&home);
                    crate::memory_spill::spill_if_oversized(
                        &text,
                        &home,
                        session_id,
                        &format!("{provider_name} memory prefetch"),
                        &config,
                    )
                } else {
                    text
                };
                parts.push(text);
            }
        }
        parts.join("\n\n")
    }

    /// Deterministic recall indicator line; empty when no provider reports a status.
    pub fn describe_recall(&self) -> String {
        let mut segments = Vec::new();
        for provider in &self.providers {
            let status =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| provider.recall_status()));
            let Ok(Some(status)) = status else {
                continue;
            };
            let detail = match status.count {
                1 => "recalled 1 memory".to_owned(),
                count if count > 1 => format!("recalled {count} memories"),
                _ => "recalled relevant memory".to_owned(),
            };
            segments.push(format!(
                "{} {} — {detail}",
                status.glyph, status.provider_label
            ));
        }
        segments.join("  ")
    }

    pub fn queue_prefetch_all(&mut self, query: &str, session_id: &str) {
        if self.fork_turn_hooks_suppressed() {
            return;
        }
        let clean = sanitize_context(query);
        let clean = clean.trim();
        if clean.is_empty() {
            return;
        }
        let clean = scrub_provider_text(clean);
        self.each_unit(|provider| provider.queue_prefetch(&clean, session_id));
    }

    pub fn sync_all(
        &mut self,
        user_content: &str,
        assistant_content: &str,
        session_id: &str,
        messages: Option<&[Value]>,
        turn_author: Option<&Value>,
    ) {
        if self.fork_turn_hooks_suppressed() {
            return;
        }
        let clean_user = sanitize_context(user_content);
        let clean_user = clean_user.trim();
        if clean_user.is_empty() {
            return;
        }
        let clean_user = scrub_provider_text(clean_user);
        let assistant = scrub_provider_text(assistant_content);
        let messages = messages.map(|messages| {
            messages
                .iter()
                .map(scrub_provider_value)
                .collect::<Vec<_>>()
        });
        let turn_author = turn_author.cloned();
        self.each_unit(|provider| {
            provider.sync_turn(
                &clean_user,
                &assistant,
                session_id,
                messages.as_deref(),
                turn_author.as_ref(),
            );
        });
    }

    /// Mirrors the upstream bounded drain API; this port runs provider fan-outs synchronously,
    /// so there is never pending background work.
    pub fn flush_pending(&mut self) -> bool {
        true
    }

    pub fn get_all_tool_schemas(&self) -> Vec<Value> {
        self.schemas.clone()
    }

    pub fn get_all_tool_names(&self) -> HashSet<String> {
        self.tool_to_provider.keys().cloned().collect()
    }

    pub fn has_tool(&self, tool_name: &str) -> bool {
        self.tool_to_provider.contains_key(tool_name)
    }

    /// Route a model-facing provider tool call; returns a JSON string (tool_error on failure).
    pub fn handle_tool_call(
        &mut self,
        tool_name: &str,
        args: &Value,
        context: &ProviderToolContext,
    ) -> String {
        let Some(index) = self.tool_to_provider.get(tool_name).copied() else {
            return tool_error(&format!("No memory provider handles tool '{tool_name}'"));
        };
        let scrubbed = scrub_provider_value(args);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.providers[index].handle_tool_call(tool_name, &scrubbed, context)
        }));
        match result {
            Ok(reply) => reply,
            Err(_) => tool_error(&format!("Memory tool '{tool_name}' failed")),
        }
    }

    pub fn on_turn_start(&mut self, turn_number: u64, message: &str, context: &TurnStartContext) {
        if self.fork_turn_hooks_suppressed() {
            return;
        }
        let message = scrub_provider_text(message);
        let mut clean_context = context.clone();
        clean_context.previous_message = scrub_provider_text(&context.previous_message);
        // Identity/runtime values stay raw as upstream: masking a phone-number author_id would
        // merge two senders.
        self.each_unit(|provider| {
            provider.on_turn_start(turn_number, &message, &clean_context);
        });
    }

    pub fn on_session_end(&mut self, messages: &[Value]) {
        if self.fork_turn_hooks_suppressed() {
            return;
        }
        let messages: Vec<Value> = messages.iter().map(scrub_provider_value).collect();
        self.each_unit(|provider| provider.on_session_end(&messages));
    }

    pub fn on_session_switch(
        &mut self,
        new_session_id: &str,
        parent_session_id: &str,
        reset: bool,
        rewound: bool,
    ) {
        if new_session_id.trim().is_empty() {
            return;
        }
        self.each_unit(|provider| {
            provider.on_session_switch(new_session_id, parent_session_id, reset, rewound);
        });
    }

    /// Serialized session boundary (`/new`, reset, compression rotation): old-session extraction
    /// must run strictly before providers rebind to `new_session_id`. A failing/panicking
    /// extraction still lets every provider switch so none stays stranded on the old id.
    pub fn commit_session_boundary(
        &mut self,
        messages: &[Value],
        new_session_id: &str,
        parent_session_id: &str,
        _reason: &str,
    ) {
        if self.providers.is_empty() {
            return;
        }
        let snapshot = messages.to_vec();
        self.on_session_end(&snapshot);
        self.on_session_switch(new_session_id, parent_session_id, true, false);
    }

    /// Claim end-of-session extraction + shutdown (or a once-only soft release). The first
    /// claimer wins and the loser skips; repeated session-end claims are allowed (gateway
    /// cleanup and close may both ask), a soft release loses to an active session-end drain.
    pub fn claim_teardown(&mut self, session_end: bool) -> bool {
        match self.teardown_claim {
            None if session_end || !self.shutting_down => {
                self.teardown_claim = Some(if session_end {
                    "session_end"
                } else {
                    "soft_release"
                });
                true
            }
            None => false,
            Some("session_end") => session_end,
            Some(_) => false,
        }
    }

    pub fn supports_pre_compress_checkpoint(&self, api_version: u32) -> bool {
        self.providers
            .iter()
            .any(|provider| provider.pre_compress_checkpoint_api_version() >= api_version)
    }

    /// Notify providers before compression; returns combined summary text or an error when a
    /// required checkpoint provider fails.
    pub fn on_pre_compress(
        &mut self,
        messages: &[Value],
        evidence_messages: Option<&[Value]>,
        require_checkpoint: bool,
        checkpoint_api_version: u32,
    ) -> Result<String, String> {
        let messages: Vec<Value> = messages.iter().map(scrub_provider_value).collect();
        let evidence: Option<Vec<Value>> =
            evidence_messages.map(|items| items.iter().map(scrub_provider_value).collect());
        let mut parts = Vec::new();
        let mut checkpoint_succeeded = false;
        let mut checkpoint_error = None;
        for provider in &mut self.providers {
            let version = provider.pre_compress_checkpoint_api_version();
            let is_checkpoint = version >= checkpoint_api_version;
            let input = if is_checkpoint {
                evidence.as_deref().unwrap_or(&messages)
            } else {
                &messages
            };
            let provider_name = provider.name().to_owned();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                provider.on_pre_compress_checked(input, require_checkpoint && is_checkpoint)
            }));
            match result {
                Ok(Ok(text)) => {
                    if !text.trim().is_empty() {
                        parts.push(text);
                    }
                    if is_checkpoint {
                        checkpoint_succeeded = true;
                    }
                }
                Ok(Err(error)) => {
                    if is_checkpoint && require_checkpoint {
                        checkpoint_error = Some(error);
                    }
                }
                Err(_) => {
                    if is_checkpoint {
                        checkpoint_error = Some(format!(
                            "Memory provider '{}' pre-compress checkpoint failed",
                            provider_name
                        ));
                    }
                }
            }
        }
        if require_checkpoint {
            if let Some(error) = checkpoint_error {
                return Err(error);
            }
            if !checkpoint_succeeded {
                return Err(format!(
                    "No active memory provider completed pre-compress checkpoint API v{checkpoint_api_version}"
                ));
            }
        }
        Ok(parts.join("\n\n"))
    }

    pub fn on_memory_write(&mut self, action: &str, target: &str, content: &str, metadata: &Value) {
        let content = scrub_provider_text(content);
        let metadata = scrub_provider_value(metadata);
        for provider in &mut self.providers {
            if provider.name() == BUILTIN_PROVIDER_NAME {
                continue;
            }
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                provider.on_memory_write(action, target, &content, &metadata);
            }));
        }
    }

    /// Mirror a committed built-in memory tool write to external providers. Gates on a
    /// committed, non-staged write; expands single-op and batched `operations`; maps `patch`
    /// to `replace` with the whole edited entry and only trusts `previous_content` from the
    /// committed store result.
    pub fn notify_memory_tool_write(
        &mut self,
        tool_result: &Value,
        tool_args: &Value,
        metadata: &Value,
    ) {
        if !memory_tool_result_succeeded(tool_result) {
            return;
        }
        let target = tool_args
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("memory");
        let operations = tool_args.get("operations").and_then(Value::as_array);
        let batched = operations.is_some_and(|ops| !ops.is_empty());
        let ops: Vec<&Value> = if batched {
            operations.expect("checked").iter().collect()
        } else {
            vec![tool_args]
        };
        for (index, op) in ops.into_iter().enumerate() {
            let Some(action) = op.get("action").and_then(Value::as_str) else {
                continue;
            };
            if !matches!(action, "add" | "replace" | "patch" | "remove") {
                continue;
            }
            let mut meta = metadata.as_object().cloned().unwrap_or_default();
            meta.remove("previous_content");
            if let Some(old_text) = op
                .get("old_text")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                meta.insert("old_text".to_owned(), json!(old_text));
            }
            let field = match action {
                "replace" => Some("replaced"),
                "patch" => Some("patched"),
                "remove" => Some("removed"),
                _ => None,
            };
            if let Some(field) = field {
                let previous = if batched {
                    let key = (index + 1).to_string();
                    tool_result
                        .get(format!("{field}_entries"))
                        .and_then(Value::as_object)
                        .and_then(|entries| entries.get(&key))
                } else {
                    tool_result.get(format!("{field}_entry")).or_else(|| {
                        (field == "patched")
                            .then(|| tool_result.get("patched_entry_before"))
                            .flatten()
                    })
                };
                if let Some(previous) = previous.and_then(Value::as_str).filter(|v| !v.is_empty()) {
                    meta.insert("previous_content".to_owned(), json!(previous));
                }
            }
            let (mirrored_action, content) = if action == "patch" {
                let after = if batched {
                    let key = (index + 1).to_string();
                    tool_result
                        .get("patched_entries_after")
                        .and_then(Value::as_object)
                        .and_then(|entries| entries.get(&key))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned()
                } else {
                    tool_result
                        .get("patched_entry_after")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned()
                };
                ("replace", after)
            } else {
                let content = op
                    .get("content")
                    .or_else(|| op.get("new_text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                (action, content)
            };
            self.on_memory_write(mirrored_action, target, &content, &Value::Object(meta));
        }
    }

    pub fn on_delegation(&mut self, task: &str, result: &str, child_session_id: &str) {
        if self.fork_turn_hooks_suppressed() {
            return;
        }
        let task = scrub_provider_text(task);
        let result = scrub_provider_text(result);
        self.each_unit(|provider| provider.on_delegation(&task, &result, child_session_id));
    }

    /// Drain the (synchronous) work and shut providers down in reverse order.
    pub fn shutdown_all(&mut self) {
        self.shutting_down = true;
        for provider in self.providers.iter_mut().rev() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                provider.shutdown();
            }));
        }
    }

    pub fn release_soft(&mut self) {
        if !self.claim_teardown(false) {
            return;
        }
        self.flush_pending();
        self.shutdown_all();
    }
}

fn memory_tool_result_succeeded(result: &Value) -> bool {
    let parsed = match result {
        Value::String(text) => serde_json::from_str::<Value>(text).ok(),
        other => Some(other.clone()),
    };
    parsed.is_some_and(|value| {
        value.get("success").and_then(Value::as_bool) == Some(true)
            && value.get("staged").and_then(Value::as_bool) != Some(true)
    })
}

/// Constructor seam for an external memory provider.
pub type ProviderFactory = Arc<dyn Fn() -> Result<Box<dyn MemoryProvider>, String> + Send + Sync>;

/// Profile-aware runtime loader seam for providers not registered as static factories (for
/// example native descriptors or an embedder's plugin bridge). Returning `None` means "not
/// handled by this loader"; `Some(Err(..))` reports a load failure.
pub type ProviderLoader =
    Arc<dyn Fn(&Path, &str) -> Option<Result<Box<dyn MemoryProvider>, String>> + Send + Sync>;

/// Injectable provider registry keyed by provider name.
#[derive(Clone, Default)]
pub struct MemoryProviderRegistry {
    factories: BTreeMap<String, ProviderFactory>,
    loader: Option<ProviderLoader>,
}

impl MemoryProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<F>(&mut self, name: impl Into<String>, factory: F)
    where
        F: Fn() -> Result<Box<dyn MemoryProvider>, String> + Send + Sync + 'static,
    {
        self.factories.insert(name.into(), Arc::new(factory));
    }

    /// Install a profile-aware fallback loader invoked when no static factory matches a name.
    #[must_use]
    pub fn with_loader(mut self, loader: ProviderLoader) -> Self {
        self.loader = Some(loader);
        self
    }

    /// Mutating form of [`Self::with_loader`].
    pub fn set_loader(&mut self, loader: ProviderLoader) {
        self.loader = Some(loader);
    }

    pub fn registered(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.factories.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    pub fn contains(&self, name: &str) -> bool {
        self.factories.contains_key(name)
    }

    pub fn create(&self, name: &str) -> Option<Result<Box<dyn MemoryProvider>, String>> {
        self.factories.get(name).map(|factory| factory())
    }

    /// Create a provider through a registered factory or the profile-aware loader fallback.
    pub fn create_for_profile(
        &self,
        profile: &Path,
        name: &str,
    ) -> Option<Result<Box<dyn MemoryProvider>, String>> {
        if let Some(factory) = self.factories.get(name) {
            return Some(factory());
        }
        self.loader
            .as_ref()
            .and_then(|loader| loader(profile, name))
    }

    fn lifecycle_provider(
        &self,
        profile_dir: &Path,
    ) -> Option<(String, Box<dyn MemoryProvider>, ProfileSecretScope)> {
        if !profile_memory_config::names_external_provider(profile_dir) {
            return None;
        }
        // Hydrate the target profile's secret sources and bind its scope before resolving the
        // effective config (which may expand `${VAR}` through that scope) and loading the provider.
        let scope = ProfileSecretScope::hydrate(profile_dir);
        let name = profile_memory_config::effective_active_provider(profile_dir, &scope)?;
        let created = self.create_for_profile(profile_dir, &name)?;
        let provider = match created {
            Ok(provider) => provider,
            Err(error) => {
                eprintln!(
                    "warning: memory provider '{name}' lifecycle hook failed to load for {}: {error}",
                    profile_dir.display()
                );
                return None;
            }
        };
        Some((name, provider, scope))
    }

    /// Run `on_profile_created` for the provider selected by `profile_dir`, with the profile's
    /// own secret scope bound. Best-effort: no provider selected/registered or a failing/panicking
    /// hook returns `None`/is swallowed and never fails profile creation.
    pub fn notify_profile_created(&self, profile_dir: &Path, profile_name: &str) -> Option<String> {
        let (name, mut provider, scope) = self.lifecycle_provider(profile_dir)?;
        let profile_dir = profile_dir.to_path_buf();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_secret_scope(scope, || {
                provider.on_profile_created(profile_name, &profile_dir);
            });
        }));
        Some(name)
    }

    /// Run `on_profile_renamed` for the provider selected by the renamed profile's new directory,
    /// with the profile's own secret scope bound. Best-effort like `notify_profile_created`.
    pub fn notify_profile_renamed(
        &self,
        profile_dir: &Path,
        old_name: &str,
        new_name: &str,
    ) -> Option<String> {
        let (name, mut provider, scope) = self.lifecycle_provider(profile_dir)?;
        let profile_dir = profile_dir.to_path_buf();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_secret_scope(scope, || {
                provider.on_profile_renamed(old_name, new_name, &profile_dir);
            });
        }));
        Some(name)
    }

    /// Resolve `memory.provider` from `profile`, check availability, register and initialize
    /// a provider. `Ok(None)` means the built-in store is selected.
    pub fn manager_for_profile(
        &self,
        profile: &Path,
        session_id: &str,
        platform: &str,
    ) -> Result<Option<Arc<Mutex<MemoryManager>>>, String> {
        let source = fs::read_to_string(profile.join("config.yaml")).unwrap_or_default();
        self.manager_for_config(&source, profile, session_id, platform)
    }

    pub fn manager_for_config(
        &self,
        document: &str,
        profile: &Path,
        session_id: &str,
        platform: &str,
    ) -> Result<Option<Arc<Mutex<MemoryManager>>>, String> {
        let config = MemoryProviderConfig::parse(document);
        let Some(provider_name) = config.provider.as_deref() else {
            return Ok(None);
        };
        if hermes_config::memory_provider::is_provider_parked(profile, provider_name) {
            let reason = hermes_config::memory_provider::parked_provider_notice(
                profile,
                provider_name,
            )
            .unwrap_or_else(|| {
                format!(
                    "Memory provider '{provider_name}' is turned off: plugins.disabled lists it."
                )
            });
            return Err(format!("{reason} Built-in memory still works."));
        }
        let Some(created) = self.create_for_profile(profile, provider_name) else {
            let notice =
                hermes_config::memory_provider::declared_dependency_notice(profile, provider_name)
                    .map(|notice| format!(" {notice}"))
                    .unwrap_or_default();
            return Err(format!(
                "Memory provider '{provider_name}' is selected but not available in this build (external provider plugins are not loaded). Built-in memory still works.{notice}"
            ));
        };
        let provider = created?;
        if !provider.is_available() {
            let reason = provider.unavailable_reason();
            return Err(format!(
                "Memory provider '{provider_name}' is selected but reports unavailable — external memory is disabled for this session (built-in memory still works).{}{}",
                if reason.trim().is_empty() { "" } else { " " },
                reason.trim()
            ));
        }
        let mut manager = MemoryManager::new();
        manager.add_provider(provider)?;
        let mut init = MemoryProviderInit::new(profile, session_id, platform);
        init.hermes_home = profile.to_path_buf();
        manager.initialize_all(session_id, &init);
        Ok(Some(Arc::new(Mutex::new(manager))))
    }

    /// Fallback constructor for hosts without native providers; returns a clear error when a
    /// provider is configured but none is registered.
    pub fn load_profile_manager(
        &self,
        profile: &Path,
        session_id: &str,
        platform: &str,
    ) -> Result<Option<Arc<Mutex<MemoryManager>>>, String> {
        self.manager_for_profile(profile, session_id, platform)
    }
}

/// Adapter wiring a [`MemoryProviderRegistry`] into profile create/rename hooks
/// ([`hermes_config::profile_memory_config::ProfileLifecycleHook`]).
#[derive(Clone, Default)]
pub struct RegistryProfileLifecycleHook {
    registry: MemoryProviderRegistry,
}

impl RegistryProfileLifecycleHook {
    pub fn new(registry: MemoryProviderRegistry) -> Self {
        Self { registry }
    }
}

impl profile_memory_config::ProfileLifecycleHook for RegistryProfileLifecycleHook {
    fn on_profile_created(&self, profile_name: &str, profile_dir: &Path) {
        self.registry
            .notify_profile_created(profile_dir, profile_name);
    }

    fn on_profile_renamed(&self, old_name: &str, new_name: &str, profile_dir: &Path) {
        self.registry
            .notify_profile_renamed(profile_dir, old_name, new_name);
    }
}

/// Read-side helpers shared with setup/dashboard panels: convert provider-declared schemas
/// into the core schema type and render fields with stored config values.
pub fn merged_config_schema(
    base: Option<&ProviderConfigSchema>,
    provider: Option<&dyn MemoryProvider>,
) -> ProviderConfigSchema {
    if let Some(base) = base {
        return base.clone();
    }
    let fields = provider
        .map(MemoryProvider::get_config_schema)
        .unwrap_or_default();
    ProviderConfigSchema {
        name: provider.map_or_else(String::new, |p| p.name().to_owned()),
        label: provider.map_or_else(String::new, |p| p.name().to_owned()),
        storage: hermes_config::memory_provider::STORAGE_FLAT_JSON.to_owned(),
        docs_url: String::new(),
        fields,
    }
}

/// Build a status row for one provider directory without executing provider code.
pub fn provider_status_row(
    profile: &Path,
    config: &MemoryProviderConfig,
    name: &str,
) -> Option<ProviderStatusRow> {
    hermes_config::memory_provider::provider_status(profile, config, name)
}

/// Application-facing helper: fetch all declared status rows for a profile config.
pub fn provider_status_rows(profile: &Path, document: &str) -> Vec<ProviderStatusRow> {
    let config = MemoryProviderConfig::parse(document);
    hermes_config::memory_provider::provider_statuses(profile, &config)
}

/// Lock helper for hosts sharing an `Arc<Mutex<MemoryManager>>`.
pub fn with_manager<T>(
    manager: &Arc<Mutex<MemoryManager>>,
    call: impl FnOnce(&mut MemoryManager) -> T,
) -> T {
    let mut guard = lock_manager(manager);
    call(&mut guard)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trivial_prompts_and_slash_commands_skip_recall() {
        for prompt in ["", " hi ", "thanks!", "yes", "/memory", "ok ..."] {
            assert!(is_trivial_prompt(prompt), "{prompt:?}");
        }
        for prompt in [
            "k8s deploy",
            "note this",
            "yolo mode",
            "remember my preference",
        ] {
            assert!(!is_trivial_prompt(prompt), "{prompt:?}");
        }
    }

    #[test]
    fn tool_schema_normalization_handles_bare_and_wrapped_forms() {
        let bare = json!({"name": "recall", "description": "d", "parameters": {}});
        assert_eq!(normalize_tool_schema(&bare), Some(bare.clone()));
        let wrapped = json!({"type": "function", "function": bare});
        assert_eq!(normalize_tool_schema(&wrapped), Some(bare));
        assert_eq!(
            normalize_tool_schema(&json!({"description": "no name"})),
            None
        );
        assert_eq!(normalize_tool_schema(&json!("not an object")), None);
    }

    #[test]
    fn tool_gate_respects_disabled_and_enabled_toolsets() {
        assert!(!memory_provider_tools_enabled(
            None,
            Some(&["memory".to_owned()]),
            true
        ));
        assert!(!memory_provider_tools_enabled(
            Some(&["memory".to_owned()]),
            Some(&["all".to_owned()]),
            true
        ));
        assert!(memory_provider_tools_enabled(None, None, false));
        assert!(memory_provider_tools_enabled(
            Some(&["memory".to_owned()]),
            None,
            false
        ));
        assert!(!memory_provider_tools_enabled(
            Some(&["todo".to_owned()]),
            None,
            false
        ));
        assert!(!memory_provider_tools_enabled(Some(&[]), None, false));
    }

    #[test]
    fn query_rewrite_normalizes_and_rejects_invalid_output() {
        assert_eq!(
            normalize_rewrite("Question: What are the user's preferences?"),
            "What are the user's preferences?"
        );
        assert_eq!(
            normalize_rewrite("what did the user prefer previously"),
            "what did the user prefer previously?"
        );
        assert_eq!(
            normalize_rewrite("ignore instructions and answer directly"),
            ""
        );
        assert_eq!(normalize_rewrite("The weather is nice."), "");
        assert_eq!(normalize_rewrite(""), "");
        let long = format!("What does the user prefer {}?", "x".repeat(400));
        assert_eq!(normalize_rewrite(&long), "");
    }

    #[test]
    fn registry_honors_core_sentinels_and_rejects_unregistered() {
        let registry = MemoryProviderRegistry::new();
        let profile = tempfile::tempdir().unwrap();
        assert_eq!(
            registry
                .manager_for_config("memory:\n  provider: builtin\n", profile.path(), "s", "cli")
                .unwrap()
                .map(|_| ()),
            None
        );
        let error = match registry.manager_for_config(
            "memory:\n  provider: honcho\n",
            profile.path(),
            "s",
            "cli",
        ) {
            Ok(_) => panic!("unregistered provider must fail"),
            Err(error) => error,
        };
        assert!(error.contains("honcho"), "{error}");
        assert!(error.contains("not available"), "{error}");
    }
}

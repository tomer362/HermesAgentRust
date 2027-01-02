//! Tool Search deferral seam: hide deferrable tools behind `tool_search` / `tool_describe` /
//! `tool_call` and load their schemas on demand.
//!
//! Bounded port of upstream `tools/deferral.py` and `tools/tool_search_catalog.py` at pinned
//! commit `403e21026342e4fb5856fee10926213e10b9e678`. The catalog is stateless (rebuilt from the
//! live tool definitions), search is deterministic keyword matching, and `tool_call` arguments
//! are validated against the deferred tool's concrete schema after coercion.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use crate::arg_coercion::coerce_args_with_schema;
use crate::arg_validation::validate_against_schema;

pub const TOOL_SEARCH_NAME: &str = "tool_search";
pub const TOOL_DESCRIBE_NAME: &str = "tool_describe";
pub const TOOL_CALL_NAME: &str = "tool_call";
pub const BRIDGE_TOOL_NAMES: [&str; 3] = [TOOL_SEARCH_NAME, TOOL_DESCRIBE_NAME, TOOL_CALL_NAME];

const MAX_QUERIES_PER_CALL: usize = 7;
const MAX_DESCRIBE_NAMES_PER_CALL: usize = 10;
const DEFAULT_DEFERRED_TOOLS: &[&str] = &[
    "computer_use",
    "session_search",
    "image_generate",
    "todo_list",
    "process_manage",
    "cronjob_manage",
    "browser_vault",
    "text_to_speech",
    "manage_connections",
    "drive_preview",
    "gui_tour",
    "desktop_preview",
    "annotate_preview",
    "manage_catalog",
    "show_tip",
    "desktop_project",
    "close_terminal",
    "set_theme",
    "read_terminal",
    "read_window_below",
    "focus_pane",
];

const CORE_TOOLS: &[&str] = &[
    "web_search",
    "web_extract",
    "terminal",
    "process_manage",
    "read_file",
    "write_file",
    "patch",
    "search_files",
    "vision_analyze",
    "image_generate",
    "skills_list",
    "skill_view",
    "skill_manage",
    "browser_exec",
    "browser_cdp",
    "browser_dialog",
    "browser_vault",
    "text_to_speech",
    "todo_list",
    "memory",
    "session_search",
    "clarify",
    "execute_code",
    "delegate_task",
    "cronjob_manage",
    "kanban_show",
    "kanban_list",
    "kanban_complete",
    "kanban_block",
    "kanban_request_review",
    "kanban_request_changes",
    "kanban_heartbeat",
    "kanban_comment",
    "kanban_create",
    "kanban_link",
    "kanban_unblock",
    "kanban_attach",
    "kanban_attach_url",
    "kanban_attachments",
    "computer_use",
    "manage_connections",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriState {
    Auto,
    On,
    Off,
}

impl TriState {
    fn parse(value: Option<&Value>, default: Self) -> Self {
        let Some(value) = value else {
            return default;
        };
        let text = match value {
            Value::Bool(value) => {
                return if *value { Self::On } else { Self::Off };
            }
            Value::String(text) => text.trim().to_ascii_lowercase(),
            _ => return default,
        };
        match text.as_str() {
            "on" | "true" | "1" | "yes" => Self::On,
            "off" | "false" | "0" | "no" => Self::Off,
            "auto" => Self::Auto,
            _ => default,
        }
    }

    pub fn is_off(self) -> bool {
        self == Self::Off
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolSearchConfig {
    pub enabled: TriState,
    pub threshold_pct: f64,
    pub search_default_limit: usize,
    pub max_search_limit: usize,
    pub listing: TriState,
    pub listing_max_tokens: usize,
    pub defer_tools: Option<BTreeSet<String>>,
}

impl Default for ToolSearchConfig {
    fn default() -> Self {
        Self {
            enabled: TriState::Auto,
            threshold_pct: 5.0,
            search_default_limit: 5,
            max_search_limit: 25,
            listing: TriState::Auto,
            listing_max_tokens: 4000,
            defer_tools: None,
        }
    }
}

fn clamped_int(value: Option<&Value>, fallback: i64, lo: i64, hi: i64) -> i64 {
    let parsed = match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|f| f as i64)),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
    .unwrap_or(fallback);
    parsed.clamp(lo, hi)
}

impl ToolSearchConfig {
    pub fn from_value(raw: Option<&Value>) -> Self {
        let defaults = Self::default();
        let Some(raw) = raw else {
            return defaults;
        };
        if let Value::Bool(value) = raw {
            return Self {
                enabled: if *value { TriState::On } else { TriState::Off },
                ..defaults
            };
        }
        let Some(map) = raw.as_object() else {
            return defaults;
        };
        let max_search_limit = clamped_int(map.get("max_search_limit"), 25, 1, 50) as usize;
        let search_default_limit = clamped_int(
            map.get("search_default_limit"),
            5,
            1,
            max_search_limit as i64,
        ) as usize;
        let threshold_pct = map
            .get("threshold_pct")
            .and_then(|value| {
                value.as_f64().or_else(|| {
                    value
                        .as_str()
                        .and_then(|text| text.trim().parse::<f64>().ok())
                })
            })
            .unwrap_or(defaults.threshold_pct)
            .clamp(0.0, 100.0);
        let defer_tools = map.get("defer").and_then(Value::as_array).map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect::<BTreeSet<_>>()
        });
        Self {
            enabled: TriState::parse(map.get("enabled"), defaults.enabled),
            threshold_pct,
            search_default_limit,
            max_search_limit,
            listing: TriState::parse(map.get("listing"), defaults.listing),
            listing_max_tokens: clamped_int(map.get("listing_max_tokens"), 4000, 200, 60000)
                as usize,
            defer_tools,
        }
    }

    pub fn effective_defer_tools(&self) -> BTreeSet<String> {
        self.defer_tools.clone().unwrap_or_else(|| {
            DEFAULT_DEFERRED_TOOLS
                .iter()
                .map(|name| (*name).to_owned())
                .collect()
        })
    }

    pub fn listing_token_budget(&self, context_length: Option<u64>) -> usize {
        let pct_leg = context_length
            .filter(|length| *length > 0)
            .map(|length| (length as f64 * self.threshold_pct / 100.0) as usize)
            .unwrap_or(10_000);
        self.listing_max_tokens.min(pct_leg)
    }
}

/// Build a deferral config only when the profile explicitly sets `tools.tool_search`.
/// Existing profiles without the key keep the eager tool list (port opt-in, documented in
/// `docs/parity/GOALS_TOOL_COERCION_PARITY.md`).
pub fn config_from_yaml(raw: &str) -> Option<ToolSearchConfig> {
    let user = hermes_config::document::parse_document(raw).ok()?;
    let explicit = user
        .get("tools")
        .and_then(|tools| tools.get("tool_search"))
        .is_some();
    if !explicit {
        return None;
    }
    let merged = hermes_config::document::merged_config(raw).ok()?;
    let value = hermes_config::document::get_path(&merged, "tools.tool_search")
        .ok()
        .flatten()?;
    Some(ToolSearchConfig::from_value(Some(value)))
}

pub fn is_bridge_tool(name: &str) -> bool {
    BRIDGE_TOOL_NAMES.contains(&name)
}

fn is_core_tool(name: &str) -> bool {
    CORE_TOOLS.contains(&name)
}

/// Toolsets whose tools are a direct GUI surface, never deferred unless named in the
/// explicit/curated `defer` list (`tools/deferral.py::_DIRECT_SURFACE_TOOLSETS`).
pub const DIRECT_SURFACE_TOOLSETS: &[&str] = &["catalog", "desktop_ui", "onboarding", "project"];

fn registry_toolset(name: &str) -> Option<&'static str> {
    crate::registry::lookup(name)
        .and_then(|entry| entry.toolset)
        .map(|toolset| toolset.name())
}

/// Fail-fast reason for a registered session-gated GUI tool outside this session's scope
/// (`tools/deferral.py::out_of_scope_reason`): tool_search can never surface it here.
pub fn out_of_scope_reason(name: &str) -> Option<String> {
    if registry_toolset(name).is_some_and(|toolset| DIRECT_SURFACE_TOOLSETS.contains(&toolset)) {
        return Some(format!(
            "'{name}' needs a desktop-app session with a GUI surface (preview/terminal panes). This session has none: use it only from the Hermes desktop app, not via tool_search."
        ));
    }
    None
}

/// Why a registered tool absent from this session cannot be reached, whatever its door.
pub fn unavailable_in_session_reason(name: &str) -> String {
    format!(
        "'{name}' is not available in this execution context. Don't retry it \u{2014} state the assumption and proceed with the work."
    )
}

/// Block message for a `tool_call` naming a tool outside the session's scope
/// (`tools/deferral.py::scope_block_reason`).
pub fn scope_block_reason(name: &str) -> String {
    out_of_scope_reason(name)
        .or_else(|| {
            (is_core_tool(name) && crate::registry::lookup(name).is_some())
                .then(|| unavailable_in_session_reason(name))
        })
        .unwrap_or_else(|| {
            format!(
                "'{name}' is not available in this session. Use tool_search to find tools you can call."
            )
        })
}

/// Upstream `is_deferrable_tool_name`: bridge names never defer; curated/explicit `defer` list
/// wins; core built-ins stay eager; every other registered toolset outside the direct GUI
/// surface toolsets (MCP, plugin, opt-in built-ins) defers by default.
pub fn is_deferrable_tool_name(
    name: &str,
    toolset: Option<&str>,
    config: &ToolSearchConfig,
) -> bool {
    if is_bridge_tool(name) {
        return false;
    }
    if config.effective_defer_tools().contains(name) {
        return true;
    }
    if is_core_tool(name) {
        return false;
    }
    let Some(toolset) = toolset else {
        return false;
    };
    !DIRECT_SURFACE_TOOLSETS.contains(&toolset)
}

#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub toolset: Option<String>,
    pub definition: Value,
}

#[derive(Clone, Debug)]
pub struct CatalogEntry {
    pub name: String,
    pub toolset: Option<String>,
    pub description: String,
    pub parameters: Value,
    tokens: BTreeMap<String, usize>,
    pub required: Vec<String>,
}

fn tokenize(text: &str) -> Vec<String> {
    text.to_ascii_lowercase()
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty() && *token != "mcp")
        .map(str::to_owned)
        .collect()
}

fn clip_description(text: &str, cap: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= cap {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(cap).collect();
        out.push('…');
        out
    }
}

impl CatalogEntry {
    fn from_spec(spec: &ToolSpec) -> Self {
        let function = spec.definition.get("function");
        let description = function
            .and_then(|function| function.get("description"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let parameters = function
            .and_then(|function| function.get("parameters"))
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        let required = parameters
            .get("required")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let mut tokens = BTreeMap::new();
        let mut add = |text: &str, weight: usize| {
            for token in tokenize(text) {
                *tokens.entry(token).or_insert(0) += weight;
            }
        };
        add(&spec.name, 3);
        add(&description, 1);
        if let Some(toolset) = &spec.toolset {
            add(toolset, 2);
        }
        Self {
            name: spec.name.clone(),
            toolset: spec.toolset.clone(),
            description,
            parameters,
            tokens,
            required,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ToolCatalog {
    config: ToolSearchConfig,
    entries: Vec<CatalogEntry>,
    deferred_names: BTreeSet<String>,
    visible_names: BTreeSet<String>,
}

impl ToolCatalog {
    pub fn new(specs: Vec<ToolSpec>, config: ToolSearchConfig) -> Self {
        let mut entries = Vec::new();
        let mut deferred_names = BTreeSet::new();
        let mut visible_names = BTreeSet::new();
        for spec in specs {
            if is_deferrable_tool_name(&spec.name, spec.toolset.as_deref(), &config) {
                deferred_names.insert(spec.name.clone());
                entries.push(CatalogEntry::from_spec(&spec));
            } else {
                visible_names.insert(spec.name.clone());
            }
        }
        Self {
            config,
            entries,
            deferred_names,
            visible_names,
        }
    }

    pub fn active(&self) -> bool {
        self.config.enabled != TriState::Off && !self.entries.is_empty()
    }

    pub fn deferred_names(&self) -> &BTreeSet<String> {
        &self.deferred_names
    }

    pub fn is_deferred(&self, name: &str) -> bool {
        self.deferred_names.contains(name)
    }

    pub fn entry(&self, name: &str) -> Option<&CatalogEntry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    pub fn listing(&self, context_length: Option<u64>) -> Option<String> {
        if self.config.listing == TriState::Off || self.entries.is_empty() {
            return None;
        }
        let budget_chars = self.config.listing_token_budget(context_length).max(1) * 4;
        let mut lines = Vec::new();
        let mut used = 0usize;
        for entry in &self.entries {
            let first_sentence = entry
                .description
                .split_once(". ")
                .map_or(entry.description.as_str(), |(head, _)| head)
                .trim();
            let line = format!(
                "- {}: {}",
                entry.name,
                clip_description(first_sentence, 120)
            );
            if !lines.is_empty() && used + line.chars().count() + 1 > budget_chars {
                break;
            }
            used += line.chars().count() + 1;
            lines.push(line);
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    pub fn bridge_definitions(&self, context_length: Option<u64>) -> Vec<Value> {
        let listing = self.listing(context_length);
        bridge_tool_schemas(self.entries.len(), listing.as_deref())
    }

    /// Replace deferred definitions with the three bridge tools (or pass through when inactive).
    pub fn assemble(&self, definitions: &[Value], context_length: Option<u64>) -> Vec<Value> {
        if !self.active() {
            return definitions.to_vec();
        }
        let mut out: Vec<Value> = definitions
            .iter()
            .filter(|definition| {
                definition_name(definition).is_none_or(|name| !self.deferred_names.contains(name))
            })
            .cloned()
            .collect();
        out.extend(self.bridge_definitions(context_length));
        out
    }

    fn search(&self, query: &str, limit: usize) -> Vec<&CatalogEntry> {
        let query_tokens = tokenize(query);
        if query_tokens.is_empty() {
            return Vec::new();
        }
        let mut scored: Vec<(usize, &CatalogEntry)> = self
            .entries
            .iter()
            .filter_map(|entry| {
                let mut score = 0usize;
                for query_token in &query_tokens {
                    let mut matched = 0usize;
                    for (token, weight) in &entry.tokens {
                        if token == query_token
                            || (query_token.len() >= 3
                                && (token.starts_with(query_token)
                                    || query_token.starts_with(token)))
                        {
                            matched += *weight;
                        }
                    }
                    if matched == 0 {
                        return None;
                    }
                    score += matched;
                }
                Some((score, entry))
            })
            .collect();
        scored.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| left.1.name.cmp(&right.1.name))
        });
        scored
            .into_iter()
            .take(limit)
            .map(|(_, entry)| entry)
            .collect()
    }

    pub fn dispatch_search(&self, args: &Value) -> String {
        let Some(arguments) = args.as_object() else {
            return tool_error(&json!({"error": "tool_search arguments must be an object"}));
        };
        let queries = match string_list_arg(
            arguments,
            "queries",
            MAX_QUERIES_PER_CALL,
            false,
            "Retry with fewer, more targeted queries.",
        ) {
            Ok(queries) => queries,
            Err(error) => return tool_error(&json!({"error": error})),
        };
        let raw_limit = arguments.get("limit");
        let limit = match raw_limit {
            None => self.config.search_default_limit,
            Some(value) => clamped_int(
                Some(value),
                self.config.search_default_limit as i64,
                1,
                self.config.max_search_limit as i64,
            ) as usize,
        };
        let mut results = Vec::new();
        let mut tools = Map::new();
        for query in &queries {
            let hits = self.search(query, limit);
            let matches: Vec<String> = hits.iter().map(|entry| entry.name.clone()).collect();
            for entry in hits {
                tools.entry(entry.name.clone()).or_insert_with(|| {
                    json!({
                        "source": entry.toolset.as_deref().unwrap_or("local"),
                        "source_name": entry.toolset.as_deref().unwrap_or("local"),
                        "description": clip_description(&entry.description, 500),
                        "required": entry.required,
                    })
                });
            }
            results.push(json!({"query": query, "matches": matches}));
        }
        json!({
            "queries": queries,
            "total_available": self.entries.len(),
            "results": results,
            "tools": Value::Object(tools),
        })
        .to_string()
    }

    pub fn dispatch_describe(&self, args: &Value) -> String {
        let Some(arguments) = args.as_object() else {
            return tool_error(&json!({"error": "tool_describe arguments must be an object"}));
        };
        let names = match string_list_arg(
            arguments,
            "names",
            MAX_DESCRIBE_NAMES_PER_CALL,
            true,
            "Retry with fewer names per call.",
        ) {
            Ok(names) => names,
            Err(error) => return tool_error(&json!({"error": error})),
        };
        let mut tools = Map::new();
        let mut not_found = Vec::new();
        let mut errors = Map::new();
        for name in names {
            if let Some(entry) = self.entry(&name) {
                tools.insert(
                    name,
                    json!({
                        "description": entry.description,
                        "parameters": entry.parameters,
                    }),
                );
            } else if is_bridge_tool(&name) {
                errors.insert(
                    name.clone(),
                    json!(format!(
                        "'{name}' is a bridge tool and is already available directly."
                    )),
                );
            } else if self.visible_names.contains(&name) {
                errors.insert(
                    name.clone(),
                    json!(format!(
                        "'{name}' is a directly-listed tool, not a deferred one. Call it directly instead of via tool_call."
                    )),
                );
            } else if let Some(reason) = out_of_scope_reason(&name) {
                errors.insert(name.clone(), json!(reason));
            } else if is_core_tool(&name) && crate::registry::lookup(&name).is_some() {
                errors.insert(name.clone(), json!(unavailable_in_session_reason(&name)));
            } else if let Some(toolset) = registry_toolset(&name)
                && crate::registry::lookup(&name).is_some()
                && !is_deferrable_tool_name(&name, Some(toolset), &self.config)
            {
                errors.insert(name.clone(), json!(unavailable_in_session_reason(&name)));
            } else {
                not_found.push(name);
            }
        }
        let mut result = Map::new();
        result.insert("tools".to_owned(), Value::Object(tools));
        if !not_found.is_empty() {
            result.insert("not_found".to_owned(), json!(not_found));
            result.insert(
                "hint".to_owned(),
                json!(
                    "Names in not_found are not currently available. Re-run tool_search to refresh."
                ),
            );
        }
        if !errors.is_empty() {
            result.insert("errors".to_owned(), Value::Object(errors));
        }
        Value::Object(result).to_string()
    }

    pub fn validate_call_args(&self, name: &str, args: &Value) -> Option<String> {
        let entry = self.entry(name)?;
        let params = &entry.parameters;
        let required = params
            .get("required")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_default();
        if let Some(arguments) = args.as_object() {
            let missing: Vec<&str> = required
                .iter()
                .copied()
                .filter(|key| !arguments.contains_key(*key))
                .collect();
            if !missing.is_empty() {
                return Some(deferred_validation_error(
                    &format!(
                        "tool_call to '{name}' is missing required argument(s): {}. The tool was NOT invoked.",
                        missing.join(", ")
                    ),
                    "arguments",
                    "required",
                    params,
                ));
            }
        }
        let candidate = coerce_args_with_schema(args, params);
        if let Err(failure) = validate_against_schema(params, params, &candidate, "arguments") {
            return Some(deferred_validation_error(
                &format!(
                    "tool_call to '{name}' failed argument validation at {} ({}): {}. The tool was NOT invoked.",
                    failure.path, failure.constraint, failure.message
                ),
                &failure.path,
                &failure.constraint,
                params,
            ));
        }
        None
    }

    /// Resolve a `tool_call` bridge invocation into `(underlying_name, args)`, with friendly
    /// errors for malformed batches, wrong-door direct names and unknown names.
    pub fn resolve_tool_call(&self, args: &Value) -> Result<(String, Value), String> {
        let entries = normalize_tool_call_entries(args)?;
        if entries.len() > 1 {
            return Err(local_batch_error(&entries));
        }
        let (name, arguments) = entries.into_iter().next().expect("non-empty entries");
        if self.deferred_names.contains(&name) {
            if let Some(error) = self.validate_call_args(&name, &arguments) {
                return Err(error);
            }
            return Ok((name, arguments));
        }
        if self.visible_names.contains(&name) {
            return Err(format!(
                "'{name}' is a directly-listed tool, not a deferred one. Call it directly instead of via tool_call."
            ));
        }
        if crate::registry::lookup(&name).is_some() {
            return Err(scope_block_reason(&name));
        }
        let suffix = format!("__{name}");
        let candidates: Vec<&str> = self
            .deferred_names
            .iter()
            .filter(|candidate| candidate.ends_with(&suffix))
            .map(String::as_str)
            .collect();
        let hint = if candidates.is_empty() {
            " Use tool_search to find the exact name.".to_owned()
        } else {
            format!(
                " Did you mean {}?",
                candidates
                    .iter()
                    .map(|candidate| format!("'{candidate}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        Err(format!(
            "'{name}' is not a known tool name. Deferred tools must be invoked through tool_call by the exact name tool_search returns (e.g. mcp__<server>__{{tool}}).{hint}"
        ))
    }
}

fn definition_name(definition: &Value) -> Option<&str> {
    definition
        .get("function")
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .or_else(|| definition.get("name").and_then(Value::as_str))
}

fn tool_error(payload: &Value) -> String {
    payload.to_string()
}

fn string_list_arg(
    args: &Map<String, Value>,
    key: &str,
    max_items: usize,
    dedupe: bool,
    retry_hint: &str,
) -> Result<Vec<String>, String> {
    let raw = args.get(key);
    let items: Vec<Value> = match raw {
        Some(Value::String(text)) => vec![Value::String(text.clone())],
        Some(Value::Array(items)) => items.clone(),
        _ => return Err(format!("{key} is required and must be an array of strings")),
    };
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let text = match item {
            Value::String(text) => text.trim().to_owned(),
            Value::Null => String::new(),
            other => other.to_string().trim().to_owned(),
        };
        if !text.is_empty() && (!dedupe || !out.contains(&text)) {
            out.push(text);
        }
    }
    if out.is_empty() {
        return Err(format!(
            "{key} is required and must contain at least one non-empty string"
        ));
    }
    if out.len() > max_items {
        return Err(format!(
            "too many {key}: {} > max {max_items}. {retry_hint}",
            out.len()
        ));
    }
    Ok(out)
}

fn deferred_validation_error(
    message: &str,
    path: &str,
    constraint: &str,
    parameters: &Value,
) -> String {
    json!({
        "error": message,
        "path": path,
        "constraint": constraint,
        "parameters": parameters,
        "hint": "Retry tool_call with 'arguments' matching the parameters schema above.",
    })
    .to_string()
}

pub fn normalize_tool_call_entries(args: &Value) -> Result<Vec<(String, Value)>, String> {
    let Some(arguments) = args.as_object() else {
        return Err("tool_call arguments must be an object with 'calls'".to_owned());
    };
    let raw_calls = match arguments.get("calls") {
        Some(value) => value.clone(),
        None => {
            let name = arguments
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let Some(name) = name else {
                return Err("tool_call requires 'calls' (an array of {name, arguments})".to_owned());
            };
            json!([{
                "name": name,
                "arguments": arguments.get("arguments").cloned().unwrap_or(Value::Null),
            }])
        }
    };
    let raw_calls = match raw_calls {
        Value::String(text) => serde_json::from_str::<Value>(&text)
            .map_err(|error| format!("tool_call 'calls' is not valid JSON: {error}"))?,
        other => other,
    };
    let raw_calls = match raw_calls {
        Value::Object(_) => vec![raw_calls],
        Value::Array(items) if !items.is_empty() => items,
        _ => {
            return Err(
                "tool_call 'calls' must be a non-empty array of {name, arguments}".to_owned(),
            );
        }
    };
    let mut entries = Vec::new();
    for (position, raw) in raw_calls.into_iter().enumerate() {
        let Some(object) = raw.as_object() else {
            return Err(format!(
                "tool_call calls[{position}] must be an object with 'name' and 'arguments'"
            ));
        };
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if name.is_empty() {
            return Err(format!("tool_call calls[{position}] requires a 'name'"));
        }
        if is_bridge_tool(name) {
            return Err(format!(
                "tool_call cannot invoke '{name}' (it is itself a bridge tool)"
            ));
        }
        let raw_args = match object.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(Value::String(text)) if text.trim().is_empty() => json!({}),
            Some(Value::String(text)) => serde_json::from_str::<Value>(text).map_err(|error| {
                format!("tool_call calls[{position}].arguments is not valid JSON: {error}")
            })?,
            Some(other) => other.clone(),
        };
        if !raw_args.is_object() {
            return Err(format!(
                "tool_call calls[{position}].arguments must be an object"
            ));
        }
        entries.push((name.to_owned(), raw_args));
    }
    Ok(entries)
}

fn local_batch_error(entries: &[(String, Value)]) -> String {
    let (first_name, first_args) = &entries[0];
    let encoded_args = first_args.to_string();
    let echo_args = if encoded_args.chars().count() > 1500 {
        "{...}".to_owned()
    } else {
        encoded_args
    };
    let retry = format!(
        "{{\"calls\":[{{\"name\":{},\"arguments\":{}}}]}}",
        serde_json::to_string(first_name).unwrap_or_else(|_| format!("{first_name:?}")),
        echo_args
    );
    format!(
        "tool_call takes exactly one entry for local tools; you sent {}. Retry with only: {retry}.",
        entries.len()
    )
}

pub fn bridge_tool_schemas(deferred_count: usize, listing: Option<&str>) -> Vec<Value> {
    let mut search_description = format!(
        "Search {deferred_count} additional tools that are loaded on demand. Send one keyword query per capability you need; returns matching tool names and descriptions. Then `{TOOL_DESCRIBE_NAME}` loads schemas and `{TOOL_CALL_NAME}` invokes. Tools already in your tool list need no search."
    );
    if let Some(listing) = listing {
        search_description.push_str("\n\nEvery tool listed below exists: never call it unavailable, and go straight to `tool_describe` when you see the exact name.\n\n");
        search_description.push_str(listing);
    }
    let schema = |name: &str, description: String, properties: Value, required: Vec<&str>| {
        json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": {
                    "type": "object",
                    "properties": properties,
                    "required": required,
                }
            }
        })
    };
    vec![
        schema(
            TOOL_SEARCH_NAME,
            search_description,
            json!({
                "queries": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "One query per capability: service + action + object keywords. A single string is accepted as one query.",
                },
                "limit": {
                    "type": "integer",
                    "description": "Max matches per query (default 5).",
                }
            }),
            vec!["queries"],
        ),
        schema(
            TOOL_DESCRIBE_NAME,
            format!(
                "Load the full JSON schemas for tools returned by `{TOOL_SEARCH_NAME}`. Required before `{TOOL_CALL_NAME}` if a tool's parameters are unknown. Batch every schema you need into one call."
            ),
            json!({
                "names": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Exact tool names (as returned by tool_search). A single string is accepted and treated as one name.",
                }
            }),
            vec!["names"],
        ),
        schema(
            TOOL_CALL_NAME,
            format!(
                "Invoke deferred tools: `calls` is an array of {{name, arguments}}, one entry per invocation. Arguments match the schema from `{TOOL_DESCRIBE_NAME}`; approvals and hooks apply as usual."
            ),
            json!({
                "calls": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "description": "Exact tool name to invoke."},
                            "arguments": {"type": "object", "description": "Arguments matching the tool schema."}
                        },
                        "required": ["name", "arguments"]
                    },
                    "description": "One deferred tool invocation for local tools (a legacy single {name, arguments} shape is also accepted)."
                }
            }),
            vec!["calls"],
        ),
    ]
}

/// Validate a deferred tool's call arguments using coercion + bounded schema validation.
pub fn validate_deferred_call_args(
    name: &str,
    args: &Value,
    specs: &[ToolSpec],
    config: &ToolSearchConfig,
) -> Option<String> {
    let catalog = ToolCatalog::new(specs.to_vec(), config.clone());
    catalog.validate_call_args(name, args)
}

/// Default curated deferral list (for parity tests and config docs).
pub fn default_deferred_tool_names() -> BTreeSet<String> {
    DEFAULT_DEFERRED_TOOLS
        .iter()
        .map(|name| (*name).to_owned())
        .collect()
}

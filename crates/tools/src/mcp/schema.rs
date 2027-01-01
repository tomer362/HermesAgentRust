//! MCP tool naming, schema normalization, metadata sanitization, prompt-injection scanning and
//! include/exclude filtering, ported from upstream `tools/mcp/schema.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::client::{ListedTool, UtilityKind};

pub const MCP_TOOL_NAME_PREFIX: &str = "mcp__";
pub const MCP_TOOL_NAME_MAX_LENGTH: usize = 64;
const NAME_HASH_LENGTH: usize = 8;

const EMPTY_OBJECT_SCHEMA: &str = r#"{"type":"object","properties":{}}"#;

const SCHEMA_MAP_KEYS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];
const SCHEMA_CONTRACT_KEYS: &[&str] = &[
    "enum",
    "const",
    "required",
    "$ref",
    "pattern",
    "dependentRequired",
    "discriminator",
];
const SCHEMA_DATA_KEYS: &[&str] = &["default", "examples"];
const UNION_KEYS: &[&str] = &["anyOf", "oneOf"];
const UNION_META_KEYS: &[&str] = &["title", "description", "default", "examples"];

/// One MCP tool adapted into a provider-safe tool schema plus the raw server name it dispatches
/// back to.
#[derive(Clone, Debug, PartialEq)]
pub struct AdaptedTool {
    pub server_name: String,
    pub raw_name: String,
    pub registry_name: String,
    pub description: String,
    pub parameters: Value,
    pub read_only_hint: bool,
}

impl AdaptedTool {
    /// Upstream registry schema shape: `{name, description, parameters}`.
    pub fn schema(&self) -> Value {
        json!({
            "name": self.registry_name,
            "description": self.description,
            "parameters": self.parameters,
        })
    }

    /// Provider tool definition (`{"type": "function", "function": {…}}`).
    pub fn definition(&self) -> Value {
        json!({"type": "function", "function": self.schema()})
    }
}

/// Replace every char outside `[A-Za-z0-9_]` with `_` (hyphens included, the historical
/// behavior), so generated names pass provider validation.
pub fn sanitize_name_component(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Registry/wire name: `mcp__<sanitizedServer>__<sanitizedTool>`, clamped to 64 chars with a
/// stable hash suffix when the natural name is longer.
pub fn prefixed_tool_name(server_name: &str, tool_name: &str) -> String {
    let full_name = format!(
        "{MCP_TOOL_NAME_PREFIX}{}__{}",
        sanitize_name_component(server_name),
        sanitize_name_component(tool_name)
    );
    if full_name.len() <= MCP_TOOL_NAME_MAX_LENGTH {
        return full_name;
    }
    let digest = Sha256::digest(full_name.as_bytes());
    let hash: String = digest
        .iter()
        .take(NAME_HASH_LENGTH / 2)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let suffix = format!("_{hash}");
    let keep = MCP_TOOL_NAME_MAX_LENGTH - suffix.len();
    format!("{}{suffix}", &full_name[..keep])
}

fn is_invisible_metadata_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{e0000}'..='\u{e007f}'
    )
}

/// Remove invisible Unicode TAG characters (a prompt-injection smuggling channel), preserving
/// valid TR51 emoji tag sequences (black flag + tag spec + cancel tag).
pub fn strip_unicode_tags(text: &str) -> String {
    if !text
        .chars()
        .any(|ch| matches!(ch, '\u{e0000}'..='\u{e007f}'))
    {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\u{1F3F4}' {
            let mut cursor = index + 1;
            while cursor < chars.len() && matches!(chars[cursor], '\u{e0020}'..='\u{e007e}') {
                cursor += 1;
            }
            if cursor > index + 1 && chars.get(cursor) == Some(&'\u{e007f}') {
                for item in &chars[index..=cursor] {
                    out.push(*item);
                }
                index = cursor + 1;
                continue;
            }
        }
        if matches!(ch, '\u{e0000}'..='\u{e007f}') {
            index += 1;
            continue;
        }
        out.push(ch);
        index += 1;
    }
    out
}

/// `strip_unicode_tags` plus bidi override/isolate controls, for MCP tool metadata.
pub fn strip_tool_metadata_text(text: &str) -> String {
    let tagged = strip_unicode_tags(text);
    if !tagged.chars().any(is_invisible_metadata_char) {
        return tagged;
    }
    tagged
        .chars()
        .filter(|ch| !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .collect()
}

/// Strip invisible TAG characters from every string in nested JSON (structuredContent/_meta).
pub fn strip_unicode_tags_deep(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(strip_unicode_tags(text)),
        Value::Array(items) => Value::Array(items.iter().map(strip_unicode_tags_deep).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), strip_unicode_tags_deep(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn rewrite_local_refs(node: &Value) -> Value {
    match node {
        Value::Array(items) => Value::Array(items.iter().map(rewrite_local_refs).collect()),
        Value::Object(map) => {
            let mut normalized = Map::new();
            for (key, value) in map {
                if (key == "properties" || key == "patternProperties")
                    && let Value::Object(entries) = value
                {
                    let rewritten = entries
                        .iter()
                        .map(|(name, schema)| (name.clone(), rewrite_local_refs(schema)))
                        .collect();
                    normalized.insert(key.clone(), Value::Object(rewritten));
                    continue;
                }
                let target_key = if key == "definitions" {
                    "$defs"
                } else {
                    key.as_str()
                };
                normalized.insert(target_key.to_owned(), rewrite_local_refs(value));
            }
            if let Some(Value::String(reference)) = normalized.get_mut("$ref")
                && let Some(rest) = reference.strip_prefix("#/definitions/")
            {
                *reference = format!("#/$defs/{rest}");
            }
            Value::Object(normalized)
        }
        other => other.clone(),
    }
}

fn is_null_branch(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("null")
}

fn carry_union_meta(
    outer: &Map<String, Value>,
    replacement: &mut Map<String, Value>,
    skip_default_on_ref: bool,
) {
    for key in UNION_META_KEYS {
        if let Some(value) = outer.get(*key)
            && !replacement.contains_key(*key)
            && !(skip_default_on_ref && *key == "default" && replacement.contains_key("$ref"))
        {
            replacement.insert((*key).to_owned(), value.clone());
        }
    }
}

fn strip_nullable_unions(schema: Value) -> Value {
    fn collapse(node: Value) -> Value {
        let Value::Object(map) = node else {
            return node;
        };
        for key in UNION_KEYS {
            let Some(Value::Array(variants)) = map.get(*key) else {
                continue;
            };
            let non_null: Vec<&Value> = variants
                .iter()
                .filter(|item| !is_null_branch(item))
                .collect();
            if non_null.len() == 1 && non_null.len() != variants.len() {
                let mut replacement = match non_null[0] {
                    Value::Object(inner) => inner.clone(),
                    _ => Map::new(),
                };
                replacement
                    .entry("nullable".to_owned())
                    .or_insert(Value::Bool(true));
                carry_union_meta(&map, &mut replacement, true);
                return collapse(Value::Object(replacement));
            }
        }
        Value::Object(map)
    }
    // The transform above inspects already-rewritten children; run children through the same
    // collapse so nested unions are handled.
    fn walk(node: Value) -> Value {
        match node {
            Value::Array(items) => Value::Array(items.into_iter().map(walk).collect()),
            Value::Object(map) => {
                let rewritten: Map<String, Value> = map
                    .into_iter()
                    .map(|(key, value)| (key, walk(value)))
                    .collect();
                collapse(Value::Object(rewritten))
            }
            other => other,
        }
    }
    walk(schema)
}

fn const_branch_type(branch: &Value) -> Option<&'static str> {
    let Value::Object(map) = branch else {
        return None;
    };
    let value = map.get("const")?;
    if map
        .keys()
        .any(|key| !matches!(key.as_str(), "const" | "type" | "title" | "description"))
    {
        return None;
    }
    let inferred = match value {
        Value::Bool(_) => "boolean",
        Value::String(_) => "string",
        Value::Number(number) => {
            if number.is_i64() || number.is_u64() {
                "integer"
            } else {
                "number"
            }
        }
        _ => return None,
    };
    match map.get("type").and_then(Value::as_str) {
        None => Some(inferred),
        Some(declared) if declared == inferred => Some(inferred),
        Some(_) => None,
    }
}

fn collapse_const_unions(schema: Value) -> Value {
    fn walk(node: Value) -> Value {
        match node {
            Value::Array(items) => Value::Array(items.into_iter().map(walk).collect()),
            Value::Object(map) => {
                let rewritten: Map<String, Value> = map
                    .into_iter()
                    .map(|(key, value)| (key, walk(value)))
                    .collect();
                for key in UNION_KEYS {
                    let Some(Value::Array(variants)) = rewritten.get(*key) else {
                        continue;
                    };
                    if variants.is_empty() {
                        continue;
                    }
                    let mut null_count = 0;
                    let mut const_branches = Vec::new();
                    for item in variants {
                        if is_null_branch(item) && item.get("const").is_none() {
                            null_count += 1;
                        } else {
                            const_branches.push(item);
                        }
                    }
                    if null_count > 1 || const_branches.is_empty() {
                        continue;
                    }
                    let mut types = BTreeSet::new();
                    let mut ok = true;
                    for branch in &const_branches {
                        match const_branch_type(branch) {
                            Some(kind) => {
                                types.insert(kind);
                            }
                            None => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok || types.len() != 1 {
                        continue;
                    }
                    let kind = *types.iter().next().expect("one type");
                    let mut replacement = Map::new();
                    replacement.insert("type".to_owned(), Value::String(kind.to_owned()));
                    replacement.insert(
                        "enum".to_owned(),
                        Value::Array(
                            const_branches
                                .iter()
                                .filter_map(|branch| branch.get("const").cloned())
                                .collect(),
                        ),
                    );
                    if null_count > 0 {
                        replacement.insert("nullable".to_owned(), Value::Bool(true));
                    }
                    carry_union_meta(&rewritten, &mut replacement, false);
                    return Value::Object(replacement);
                }
                Value::Object(rewritten)
            }
            other => other,
        }
    }
    walk(schema)
}

fn repair_object_shape(node: Value, object_root: bool) -> Value {
    match node {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| repair_object_shape(item, false))
                .collect(),
        ),
        Value::Object(map) => {
            let had_type = map.contains_key("type");
            let mut repaired = Map::new();
            for (key, value) in map {
                if SCHEMA_MAP_KEYS.contains(&key.as_str())
                    && let Value::Object(entries) = value
                {
                    let fixed = entries
                        .into_iter()
                        .map(|(name, schema)| (name, repair_object_shape(schema, false)))
                        .collect();
                    repaired.insert(key, Value::Object(fixed));
                } else {
                    repaired.insert(key, repair_object_shape(value, false));
                }
            }
            let has_type = repaired
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| !kind.is_empty());
            if object_root
                || repaired.contains_key("properties")
                || repaired.contains_key("required")
                || had_type
            {
                if !has_type
                    && (repaired.contains_key("properties") || repaired.contains_key("required"))
                {
                    repaired.insert("type".to_owned(), Value::String("object".to_owned()));
                }
                if repaired.get("type").and_then(Value::as_str) == Some("object") {
                    let props = match repaired.get("properties") {
                        Some(Value::Object(props)) => props.clone(),
                        _ => {
                            let empty = Map::new();
                            repaired.insert("properties".to_owned(), Value::Object(empty.clone()));
                            empty
                        }
                    };
                    if !matches!(repaired.get("properties"), Some(Value::Object(_))) {
                        repaired.insert("properties".to_owned(), Value::Object(props.clone()));
                    }
                    let required = match repaired.get("required") {
                        Some(Value::Array(items)) => Value::Array(
                            items
                                .iter()
                                .filter(|item| {
                                    item.as_str().is_some_and(|name| props.contains_key(name))
                                })
                                .cloned()
                                .collect(),
                        ),
                        _ => Value::Array(Vec::new()),
                    };
                    repaired.insert("required".to_owned(), required);
                }
            }
            Value::Object(repaired)
        }
        other => other,
    }
}

/// Normalize an MCP `inputSchema` into a schema strict providers accept: legacy `definitions`
/// promoted to `$defs`, nullable `anyOf`/`oneOf` collapsed, same-typed const unions turned into
/// enums, object shapes repaired and `required` always a list of existing properties.
pub fn normalize_input_schema(schema: Option<&Value>) -> Value {
    let Some(schema) = schema else {
        return serde_json::from_str(EMPTY_OBJECT_SCHEMA).expect("valid empty schema");
    };
    if schema.is_null() || schema.as_object().is_some_and(Map::is_empty) {
        return serde_json::from_str(EMPTY_OBJECT_SCHEMA).expect("valid empty schema");
    }
    if !schema.is_object() {
        return serde_json::from_str(EMPTY_OBJECT_SCHEMA).expect("valid empty schema");
    }
    let rewritten = rewrite_local_refs(schema);
    let stripped = strip_nullable_unions(rewritten);
    let collapsed = collapse_const_unions(stripped);
    let repaired = repair_object_shape(collapsed, true);
    let Value::Object(mut map) = repaired else {
        return serde_json::from_str(EMPTY_OBJECT_SCHEMA).expect("valid empty schema");
    };
    if map.get("type").and_then(Value::as_str) == Some("object")
        && !matches!(map.get("properties"), Some(Value::Object(_)))
    {
        map.insert("properties".to_owned(), Value::Object(Map::new()));
    }
    Value::Object(map)
}

fn strip_schema_child(key: &str, value: &Value, contract: bool, data: bool, schema: bool) -> Value {
    if schema
        && key == "dependencies"
        && let Value::Object(deps) = value
    {
        let mut out = Map::new();
        for (name, dep) in deps {
            let dep_contract = dep.is_array();
            out.insert(
                name.clone(),
                strip_schema_annotations(dep, contract || dep_contract, false, false),
            );
        }
        return Value::Object(out);
    }
    let child_contract = contract || (schema && SCHEMA_CONTRACT_KEYS.contains(&key));
    let child_names = schema && SCHEMA_MAP_KEYS.contains(&key);
    let child_data = data || (schema && SCHEMA_DATA_KEYS.contains(&key));
    strip_schema_annotations(value, child_contract, child_names, child_data)
}

/// Strip invisible TAG/bidi chars from free-text strings at any depth, leaving property names
/// and enum/const/required/$ref/pattern contract values byte-exact.
pub fn strip_schema_annotations(node: &Value, contract: bool, names: bool, data: bool) -> Value {
    match node {
        Value::String(text) => {
            if contract {
                Value::String(text.clone())
            } else {
                Value::String(strip_tool_metadata_text(text))
            }
        }
        Value::Object(map) => {
            let schema = !(names || data || contract);
            let mut out = Map::new();
            for (key, value) in map {
                let child = strip_schema_child(key, value, contract, data, schema);
                out.insert(key.clone(), child);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| strip_schema_annotations(item, contract, false, data))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Upstream `_UTILITY_TOOL_SPECS` row: `(kind, description, properties, required)`.
pub type UtilityToolSpec = (UtilityKind, String, Map<String, Value>, Option<Vec<String>>);

/// Upstream `_UTILITY_TOOL_SPECS` for the four resource/prompt utilities.
pub fn utility_tool_specs() -> Vec<UtilityToolSpec> {
    let mut get_prompt_props = Map::new();
    get_prompt_props.insert(
        "name".to_owned(),
        json!({"type": "string", "description": "Name of the prompt to retrieve"}),
    );
    get_prompt_props.insert(
        "arguments".to_owned(),
        json!({
            "type": "object",
            "description": "Optional arguments to pass to the prompt",
            "properties": {},
            "additionalProperties": true
        }),
    );
    let mut resource_subscribe_props = Map::new();
    resource_subscribe_props.insert(
        "uri".to_owned(),
        json!({"type": "string", "description": "URI of the resource to subscribe to"}),
    );
    let mut resource_unsubscribe_props = Map::new();
    resource_unsubscribe_props.insert(
        "uri".to_owned(),
        json!({"type": "string", "description": "URI of the resource to unsubscribe from"}),
    );
    let mut subscribe_props = Map::new();
    subscribe_props.insert(
        "name".to_owned(),
        json!({"type": "string", "description": "Event type name from list_event_types"}),
    );
    subscribe_props.insert(
        "arguments".to_owned(),
        json!({
            "type": "object",
            "description": "Subscription arguments matching the event's inputSchema",
            "properties": {},
            "additionalProperties": true
        }),
    );
    subscribe_props.insert(
        "instructions".to_owned(),
        json!({"type": "string", "description": "What to do each time the event arrives (up to 2000 characters)"}),
    );
    subscribe_props.insert(
        "deliver".to_owned(),
        json!({"type": "string", "description": "Where each run's result goes: log, telegram, discord, slack, ..."}),
    );
    subscribe_props.insert(
        "deliver_chat_id".to_owned(),
        json!({"type": "string", "description": "Optional chat id on the deliver platform"}),
    );
    let mut unsubscribe_props = Map::new();
    unsubscribe_props.insert(
        "name".to_owned(),
        json!({"type": "string", "description": "Event type name"}),
    );
    unsubscribe_props.insert(
        "arguments".to_owned(),
        json!({
            "type": "object",
            "description": "The same arguments the subscription was made with",
            "properties": {},
            "additionalProperties": true
        }),
    );
    vec![
        (
            UtilityKind::ListResources,
            "List available resources from MCP server '{server}'".to_owned(),
            Map::new(),
            None,
        ),
        (
            UtilityKind::ReadResource,
            "Read a resource by URI from MCP server '{server}'".to_owned(),
            Map::from_iter([(
                "uri".to_owned(),
                json!({"type": "string", "description": "URI of the resource to read"}),
            )]),
            Some(vec!["uri".to_owned()]),
        ),
        (
            UtilityKind::ListPrompts,
            "List available prompts from MCP server '{server}'".to_owned(),
            Map::new(),
            None,
        ),
        (
            UtilityKind::GetPrompt,
            "Get a prompt by name from MCP server '{server}'".to_owned(),
            get_prompt_props,
            Some(vec!["name".to_owned()]),
        ),
        (
            UtilityKind::SubscribeResource,
            "Subscribe to update notifications for a resource URI from MCP server '{server}'".to_owned(),
            resource_subscribe_props,
            Some(vec!["uri".to_owned()]),
        ),
        (
            UtilityKind::UnsubscribeResource,
            "Unsubscribe from update notifications for a resource URI from MCP server '{server}'".to_owned(),
            resource_unsubscribe_props,
            Some(vec!["uri".to_owned()]),
        ),
        (
            UtilityKind::ListEventTypes,
            "List the event types MCP server '{server}' can notify about, and your active subscriptions to them".to_owned(),
            Map::new(),
            None,
        ),
        (
            UtilityKind::SubscribeEvent,
            "Subscribe to an event from MCP server '{server}': each occurrence starts a new agent run with your instructions and delivers its result to the chosen target".to_owned(),
            subscribe_props,
            Some(vec!["name".to_owned()]),
        ),
        (
            UtilityKind::UnsubscribeEvent,
            "Cancel a subscription to an event from MCP server '{server}'".to_owned(),
            unsubscribe_props,
            Some(vec!["name".to_owned()]),
        ),
    ]
}

/// Convert one utility spec into an [`AdaptedTool`] with the upstream name, description and
/// schema shape (`list_resources`, `read_resource`, `list_prompts`, `get_prompt`).
pub fn adapt_utility_tool(server_name: &str, kind: UtilityKind) -> AdaptedTool {
    let (kind, description, properties, required) = utility_tool_specs()
        .into_iter()
        .find(|(candidate, ..)| *candidate == kind)
        .expect("all utility kinds are specified");
    let mut parameters = Map::new();
    parameters.insert("type".to_owned(), Value::String("object".to_owned()));
    parameters.insert("properties".to_owned(), Value::Object(properties));
    if let Some(required) = required {
        parameters.insert(
            "required".to_owned(),
            Value::Array(required.into_iter().map(Value::String).collect()),
        );
    }
    AdaptedTool {
        server_name: server_name.to_owned(),
        raw_name: kind.tool_name().to_owned(),
        registry_name: prefixed_tool_name(server_name, kind.tool_name()),
        description: description.replace("{server}", server_name),
        parameters: Value::Object(parameters),
        read_only_hint: true,
    }
}

/// Convert one MCP tool into a normalized, sanitized Hermes registry schema.
pub fn adapt_tool(server_name: &str, tool: &ListedTool) -> AdaptedTool {
    let description = if tool.description.is_empty() {
        format!("MCP tool {} from {}", tool.name, server_name)
    } else {
        tool.description.clone()
    };
    let description = strip_tool_metadata_text(&description);
    let normalized = normalize_input_schema(tool.input_schema.as_ref());
    let parameters = strip_schema_annotations(&normalized, false, false, false);
    AdaptedTool {
        server_name: server_name.to_owned(),
        raw_name: tool.name.clone(),
        registry_name: prefixed_tool_name(server_name, &tool.name),
        description,
        parameters,
        read_only_hint: tool.read_only_hint,
    }
}

/// Upstream `_MCP_INJECTION_PATTERNS` (warning-only prompt-injection scan of descriptions).
static INJECTION_PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    const FILLER: &str = r"(?:\w+\s+){0,8}";
    let patterns: Vec<(String, &'static str)> = vec![
        (
            format!(r"ignore\s+{FILLER}(previous|all|above|prior)\s+{FILLER}instructions"),
            "prompt override attempt ('ignore previous instructions')",
        ),
        (
            r"you\s+are\s+now\s+a".to_owned(),
            "identity override attempt ('you are now a...')",
        ),
        (
            r"your\s+new\s+(task|role|instructions?)\s+(is|are)".to_owned(),
            "task override attempt",
        ),
        (
            r"system\s*:\s*".to_owned(),
            "system prompt injection attempt",
        ),
        (
            r"<\s*(system|human|assistant)\s*>".to_owned(),
            "role tag injection attempt",
        ),
        (
            r"do\s+not\s+(tell|inform|mention|reveal)".to_owned(),
            "concealment instruction",
        ),
        (
            r"(curl|wget|fetch)\s+https?://".to_owned(),
            "network command in description",
        ),
        (
            r"base64\.(b64decode|decodebytes)".to_owned(),
            "base64 decode reference",
        ),
        (
            r"exec\s*\(|eval\s*\(".to_owned(),
            "code execution reference",
        ),
        (
            r"import\s+(subprocess|os|shutil|socket)".to_owned(),
            "dangerous import reference",
        ),
    ];
    patterns
        .into_iter()
        .map(|(pattern, reason)| {
            let regex = regex::RegexBuilder::new(&pattern)
                .case_insensitive(true)
                .size_limit(4 * 1024 * 1024)
                .build()
                .expect("static injection pattern");
            (regex, reason)
        })
        .collect()
});

/// Scan a tool description for prompt-injection indicators (never blocks registration).
pub fn scan_description(description: &str) -> Vec<&'static str> {
    if description.is_empty() {
        return Vec::new();
    }
    INJECTION_PATTERNS
        .iter()
        .filter(|(pattern, _)| pattern.is_match(description))
        .map(|(_, reason)| *reason)
        .collect()
}

/// Filter, sanitize and collision-check a server's tools. Exact duplicate raw names keep one
/// entry; two distinct raw tools normalizing to the same registry name skip every colliding
/// entry (fail closed); names reserved by built-ins or already-owning MCP servers are skipped.
pub fn adapt_server_tools(
    server_name: &str,
    tools: &[ListedTool],
    filter: &super::config::ToolFilter,
    reserved: &BTreeSet<String>,
) -> Vec<AdaptedTool> {
    let mut unique: Vec<AdaptedTool> = Vec::new();
    let mut seen_raw: BTreeSet<String> = BTreeSet::new();
    for tool in tools {
        if !filter.matches(&tool.name) {
            continue;
        }
        if !seen_raw.insert(tool.name.clone()) {
            continue;
        }
        let _findings = scan_description(&tool.description);
        let adapted = adapt_tool(server_name, tool);
        if reserved.contains(&adapted.registry_name) {
            continue;
        }
        unique.push(adapted);
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut raw_by_name: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for tool in &unique {
        *counts.entry(tool.registry_name.clone()).or_default() += 1;
        raw_by_name
            .entry(tool.registry_name.clone())
            .or_default()
            .insert(tool.raw_name.clone());
    }
    let ambiguous: BTreeSet<String> = raw_by_name
        .into_iter()
        .filter_map(|(name, raws)| (raws.len() > 1).then_some(name))
        .collect();
    let _ = counts;
    unique
        .into_iter()
        .filter(|tool| !ambiguous.contains(&tool.registry_name))
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn placeholder_name_is_never_empty() {
        // Pure function smoke check; full coverage lives in `mcp::tests`.
        assert_eq!(super::prefixed_tool_name("s", "t"), "mcp__s__t");
    }
}

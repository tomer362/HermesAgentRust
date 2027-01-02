//! The model-facing `delegate_task` tool: schema, input normalization/validation and
//! dispatch into `hermes_runtime::subagent`.
//!
//! Ports the joined synchronous slice of upstream `tools/delegate_task_tool.py`,
//! `tools/delegate_tool_tasks.py`, `agent/subagents/spawn.py` and `agent/subagents/output_schema.py`
//! at `403e21026342e4fb5856fee10926213e10b9e678`.

use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use hermes_runtime::subagent::{
    BackgroundDispatchOptions, BackgroundSubagentRegistry, MAX_TASK_IMAGES, SubagentHost,
    SubagentTask, run_delegation,
};

pub const TOOL: &str = "delegate_task";
const MIN_BATCH_GOAL_LEN: usize = 10;

static PLACEHOLDER_GOAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(todo|task\s*\d+)$").expect("placeholder goal regex"));
static TEMPLATE_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<[A-Za-z][A-Za-z0-9]*(?:[ _-][A-Za-z0-9]+)+>|\{[A-Za-z][A-Za-z0-9]*(?:[ _-][A-Za-z0-9]+)+\}")
        .expect("template marker regex")
});

const DESCRIPTION_HEAD: &str = "Spawn isolated subagents. Each gets its own conversation, terminal session, and toolset, and only its final summary returns to you.\n\nParallel children are joined and their results return in this tool call by default. Pass background=true to dispatch live background children; action list/steer/stop/continue control them (list/steer/stop) and resume finished children (continue).\n\nUSE FOR: reasoning-heavy subtasks, work that would flood your context, or independent parallel workstreams.\nDO NOT USE FOR (use these instead):\n- Mechanical multi-step work with no reasoning needed -> execute_code\n- A single tool call -> call the tool directly\n- Tasks needing user interaction -> subagents cannot ask questions\n\nRULES:\n- Children know nothing of this conversation: pass everything needed via 'context', including any required output language, tone, or style (e.g. \"respond in Chinese\").\n- Child summaries are SELF-REPORTS, not verified facts: a child claiming \"uploaded successfully\" or \"file written\" may be wrong. For external side effects (uploads, remote writes, publishing), require a verifiable handle (URL, ID, absolute path) and verify it yourself before telling the user the operation succeeded.\n- Children cannot close tracked work: a child asked to close it returns findings instead; the parent applies the transition.";
const DESCRIPTION_TAIL: &str = "- Children inherit the parent model unless pinned via delegation.provider / delegation.model in config.yaml.";

fn text_property(description: &str) -> Value {
    json!({"type": "string", "description": description})
}

/// The model-facing `delegate_task` tool. Its schema reflects the current host limits
/// (max concurrent children, spawn depth and independent-completion grouping).
pub struct DelegateTask {
    host: Arc<Mutex<Option<Arc<dyn SubagentHost>>>>,
    registry: Arc<Mutex<Option<Arc<BackgroundSubagentRegistry>>>>,
}

impl Default for DelegateTask {
    fn default() -> Self {
        Self::new()
    }
}

impl DelegateTask {
    pub fn new() -> Self {
        Self {
            host: Arc::new(Mutex::new(None)),
            registry: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_host(&self, host: Arc<dyn SubagentHost>) {
        *self
            .host
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(host);
    }

    pub fn set_registry(&self, registry: Arc<BackgroundSubagentRegistry>) {
        *self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
    }

    fn host(&self) -> Option<Arc<dyn SubagentHost>> {
        self.host
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn registry(&self) -> Option<Arc<BackgroundSubagentRegistry>> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Inner OpenAI function definition (the dispatcher wraps it in `{"type":"function",...}`).
    pub fn definition(&self) -> Value {
        let limits = self.host().map(|host| host.limits()).unwrap_or_default();
        let orchestration_available = limits.max_spawn_depth >= 2 && limits.orchestrator_enabled;
        let restrictions = if orchestration_available {
            format!(
                "- Children cannot call clarify, memory, or cronjob.\n- Children can themselves delegate while depth remains (max_spawn_depth={}); the runtime derives this from depth automatically.\n",
                limits.max_spawn_depth
            )
        } else {
            "- Children cannot call delegate_task, clarify, memory, or cronjob.\n".to_owned()
        };
        let description = format!("{DESCRIPTION_HEAD}\n{restrictions}{DESCRIPTION_TAIL}");
        let mut task_properties = Map::new();
        task_properties.insert(
            "goal".to_owned(),
            text_property("What this subagent should accomplish. Be specific and self-contained."),
        );
        task_properties.insert(
            "context".to_owned(),
            text_property("Background THIS child needs: file paths, error messages, constraints. Each child sees only its own context — repeat shared background in every task that needs it."),
        );
        task_properties.insert(
            "output_schema".to_owned(),
            json!({"type": "object", "description": "JSON Schema this child's final answer must validate against (told to the child up front; parent validates with one bounded correction retry; result gains schema_valid, plus schema_errors on failure — the child's raw text is still returned as summary, never discarded). Keep it forgiving — require only fields you will read."}),
        );
        task_properties.insert(
            "images".to_owned(),
            json!({
                "type": "array",
                "items": {"type": "string"},
                "maxItems": MAX_TASK_IMAGES,
                "description": "Images this child must SEE: local file paths or http(s) URLs — e.g. a screenshot the user sent, a design mock, a chart. Text files do NOT belong here — put paths in 'context' instead."
            }),
        );
        if limits.independent_completions {
            task_properties.insert(
                "group".to_owned(),
                text_property("Result-delivery bucket. Tasks sharing a group return together in ONE message once all of them finish; a task with its own group returns alone when it finishes. Does not order execution; if B needs A's output, dispatch B after A returns."),
            );
        }
        let task_required = if limits.independent_completions {
            json!(["goal", "group"])
        } else {
            json!(["goal"])
        };
        let properties = json!({
            "tasks": {
                "type": "array",
                "minItems": 1,
                "maxItems": limits.max_concurrent_children,
                "items": {
                    "type": "object",
                    "properties": Value::Object(task_properties),
                    "required": task_required,
                },
                "description": "One entry per subagent; several run in parallel. The user sets the entry limit with delegation.max_concurrent_children. Required when spawning.",
            },
            "action": {
                "type": "string",
                "description": "Live control of background children: 'list' = ids/goals/status/transcripts; 'steer' = queue course-correction text into one child without stopping it; 'stop' = end one child early (partial result still returns); 'continue' = give a FINISHED child a follow-up, resuming its own conversation and returning like a spawn. Control actions return immediately; tasks are ignored unless spawning.",
                "enum": ["spawn", "list", "steer", "stop", "continue"],
                "default": "spawn",
            },
            "background": {
                "type": "boolean",
                "description": "Opt in to background dispatch when the session supports it (default false joins parallel children and returns their results in this tool call, preserving synchronous batch behavior).",
                "default": false,
            },
            "subagent_id": text_property("Required for action='steer'/'stop'/'continue' (ids from the spawn response or action='list')."),
            "message": text_property("Required for action='steer' or 'continue'."),
        });
        json!({
            "name": TOOL,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": properties,
                "required": [],
            }
        })
    }

    /// Execute one model call. Returned text is JSON: either the joined results object or
    /// `{"error": "..."}` for validation/preflight refusals (upstream `tool_error`).
    pub async fn invoke(&self, arguments: &Value, cancel: CancellationToken) -> String {
        match self.run(arguments, cancel).await {
            Ok(mut value) => {
                crate::redact::redact_sensitive_value(&mut value);
                value.to_string()
            }
            Err(message) => json!({"error": message}).to_string(),
        }
    }

    async fn run(&self, arguments: &Value, cancel: CancellationToken) -> Result<Value, String> {
        let Some(host) = self.host() else {
            return Err("delegate_task requires a parent agent context.".to_owned());
        };
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        match action.as_str() {
            "" | "spawn" => {}
            "list" | "steer" | "stop" | "continue" => {
                let registry = self.registry().ok_or_else(|| {
                    format!(
                        "delegate_task action '{action}' is not available in this session: background delegation is not enabled (one-shot sessions join children synchronously in the calling tool round)."
                    )
                })?;
                let parent = host
                    .parent_session_id()
                    .ok_or_else(|| "delegate_task requires a parent agent context.".to_owned())?;
                return match action.as_str() {
                    "list" => Ok(registry.list(Some(&parent))),
                    "steer" => {
                        let subagent_id = arguments
                            .get("subagent_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let message = arguments
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        registry.steer(Some(&parent), subagent_id, message)
                    }
                    "stop" => {
                        let subagent_id = arguments
                            .get("subagent_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        registry.stop(Some(&parent), subagent_id)
                    }
                    "continue" => {
                        let subagent_id = arguments
                            .get("subagent_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let message = arguments
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        registry.continue_subagent(
                            Some(&parent),
                            subagent_id,
                            message,
                            BackgroundDispatchOptions {
                                session_key: host.background_session_key(),
                                ..BackgroundDispatchOptions::default()
                            },
                        )
                    }
                    _ => unreachable!("matched control action"),
                };
            }
            other => {
                return Err(format!(
                    "Unknown action '{other}'. Use spawn (default), list, steer, stop, or continue."
                ));
            }
        }
        if self
            .registry()
            .is_some_and(|registry| registry.is_spawn_paused())
        {
            return Err(hermes_runtime::subagent::SPAWN_PAUSED_ERROR.to_owned());
        }
        let limits = host.limits();
        let depth = host.depth();
        if depth >= limits.max_spawn_depth {
            return Err(format!(
                "Delegation depth limit reached (depth={depth}, max_spawn_depth={}). Raise delegation.max_spawn_depth in config.yaml if deeper nesting is required (no hard ceiling, but each level multiplies API cost).",
                limits.max_spawn_depth
            ));
        }
        let tasks = normalize_tasks(arguments, limits.max_concurrent_children)?;
        let background = arguments
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if background && let Some(registry) = self.registry() {
            let options = BackgroundDispatchOptions {
                session_key: host.background_session_key(),
                ..BackgroundDispatchOptions::default()
            };
            return registry.dispatch(host.parent_session_id(), tasks, options);
        }
        run_delegation(host, tasks, cancel).await
    }
}

/// A built `delegate_task` function definition minus live control and `group`, for a one-shot
/// session (`agent/oneshot_footprint.py::oneshot_tool_schemas` /
/// `tools/delegate_task_tool.py::oneshot_delegate_function`). The handler still accepts those
/// arguments; the schema simply stops advertising controls nobody can reach.
pub fn oneshot_function(function: &Value) -> Value {
    let mut out = function.clone();
    let description = function
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .replace(
            "Parallel children are joined and their results return in this tool call by default. Pass background=true to dispatch live background children; action list/steer/stop/continue control them (list/steer/stop) and resume finished children (continue).",
            "Parallel children are joined and their results return in this tool call.",
        );
    if let Some(object) = out.as_object_mut() {
        object.insert("description".to_owned(), json!(description));
        if let Some(parameters) = object.get_mut("parameters").and_then(Value::as_object_mut)
            && let Some(properties) = parameters
                .get_mut("properties")
                .and_then(Value::as_object_mut)
        {
            for key in ["action", "subagent_id", "message", "background"] {
                properties.remove(key);
            }
            if let Some(tasks) = properties.get_mut("tasks").and_then(Value::as_object_mut)
                && let Some(items) = tasks.get_mut("items").and_then(Value::as_object_mut)
            {
                if let Some(item_properties) =
                    items.get_mut("properties").and_then(Value::as_object_mut)
                {
                    item_properties.remove("group");
                }
                if let Some(required) = items.get_mut("required").and_then(Value::as_array_mut) {
                    required.retain(|value| value.as_str() != Some("group"));
                }
            }
        }
    }
    out
}

/// Swap `delegate_task` for its one-shot schema variant (`oneshot_tool_schemas`).
pub fn oneshot_tool_schemas(tools: Vec<Value>) -> Vec<Value> {
    tools
        .into_iter()
        .map(|tool| {
            let is_delegate = tool
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                == Some(TOOL);
            if !is_delegate {
                return tool;
            }
            let mut tool = tool;
            if let Some(function) = tool.get("function").cloned()
                && let Some(object) = tool.as_object_mut()
            {
                object.insert("function".to_owned(), oneshot_function(&function));
            }
            tool
        })
        .collect()
}

/// Validate the tool call shape (legacy single `goal` or `tasks[]`) and coerce per-task
/// output schemas and images exactly like upstream `delegate_tool_tasks.py`.
pub fn normalize_tasks(
    arguments: &Value,
    max_children: usize,
) -> Result<Vec<SubagentTask>, String> {
    let mut tasks_value = arguments.get("tasks").cloned();
    if let Some(Value::String(raw)) = &tasks_value {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("Provide either 'goal' (single task) or 'tasks' (batch).".to_owned());
        }
        let parsed: Value = serde_json::from_str(raw).map_err(|error| {
            format!(
                "tasks must be a JSON array of task objects; received a string that could not be parsed as JSON ({}).",
                error
            )
        })?;
        if !parsed.is_array() {
            return Err(format!(
                "tasks must be a JSON array of task objects; parsed {} instead.",
                json_type(&parsed)
            ));
        }
        tasks_value = Some(parsed);
    }
    let used_batch = tasks_value.as_ref().is_some_and(Value::is_array)
        && tasks_value
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|tasks| !tasks.is_empty());
    if tasks_value
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|tasks| tasks.is_empty())
    {
        tasks_value = None;
    }
    let goal = arguments
        .get("goal")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|goal| !goal.is_empty());
    let legacy_context = arguments.get("context").and_then(Value::as_str);
    let legacy_schema = arguments.get("output_schema");
    let legacy_images = arguments.get("images");

    let task_values: Vec<Value> = if let Some(Value::Array(tasks)) = tasks_value {
        if tasks.len() > max_children {
            return Err(format!(
                "Too many tasks: {} provided, but max_concurrent_children is {}. Either reduce the task count, split into multiple delegate_task calls, or increase delegation.max_concurrent_children in config.yaml.",
                tasks.len(),
                max_children
            ));
        }
        tasks
    } else if let Some(goal) = goal {
        let mut task = Map::new();
        task.insert("goal".to_owned(), json!(goal));
        if let Some(context) = legacy_context {
            task.insert("context".to_owned(), json!(context));
        }
        if let Some(schema) = legacy_schema.filter(|schema| !schema.is_null()) {
            task.insert("output_schema".to_owned(), schema.clone());
        }
        if let Some(images) = legacy_images.filter(|images| !images.is_null()) {
            task.insert("images".to_owned(), images.clone());
        }
        vec![Value::Object(task)]
    } else {
        return Err(
            "No tasks provided. Pass tasks=[{goal: '...', context: '...'}, ...] — one entry per subagent (a single task is a one-entry array)."
                .to_owned(),
        );
    };

    if used_batch {
        validate_batch_tasks(&task_values)?;
    }
    let mut normalized = Vec::with_capacity(task_values.len());
    for (index, task) in task_values.iter().enumerate() {
        let Some(object) = task.as_object() else {
            return Err(format!(
                "Task {index} must be an object, got {}.",
                json_type(task)
            ));
        };
        let goal = object
            .get("goal")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if goal.is_empty() {
            return Err(format!("Task {index} is missing a 'goal'."));
        }
        let context = object
            .get("context")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let raw_schema = object.get("output_schema").cloned().or_else(|| {
            (task_values.len() == 1)
                .then(|| legacy_schema.cloned())
                .flatten()
                .filter(|schema| !schema.is_null())
        });
        let output_schema = coerce_output_schema(raw_schema)
            .map_err(|error| format!("Task {index} output_schema invalid: {error}"))?;
        let raw_images = object
            .get("images")
            .cloned()
            .filter(|images| !images.is_null())
            .or_else(|| {
                (task_values.len() == 1)
                    .then(|| legacy_images.cloned())
                    .flatten()
                    .filter(|images| !images.is_null())
            });
        let images = normalize_images(index, raw_images)?;
        let group = object
            .get("group")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|group| !group.is_empty())
            .map(str::to_owned);
        normalized.push(SubagentTask {
            goal: goal.to_owned(),
            context,
            output_schema,
            images,
            group,
        });
    }
    Ok(normalized)
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn validate_batch_tasks(tasks: &[Value]) -> Result<(), String> {
    for (index, task) in tasks.iter().enumerate() {
        let goal = task
            .get("goal")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if PLACEHOLDER_GOAL.is_match(
            &goal
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase(),
        ) {
            return Err(format!(
                "Task {index} has a placeholder goal ({goal:?}). Replace it with a specific, self-contained description of what the subagent should accomplish."
            ));
        }
        if let Some(found) = TEMPLATE_MARKER.find(goal) {
            return Err(format!(
                "Task {index} goal contains an unexpanded template marker ({:?}). Substitute the real value before calling delegate_task — subagents cannot resolve placeholders.",
                found.as_str()
            ));
        }
        if goal.chars().count() < MIN_BATCH_GOAL_LEN && tasks.len() >= 2 {
            return Err(format!(
                "Task {index} goal is too short ({goal:?}). Write a specific, self-contained goal of at least {MIN_BATCH_GOAL_LEN} characters so the subagent knows exactly what to do."
            ));
        }
    }
    Ok(())
}

fn coerce_output_schema(raw: Option<Value>) -> Result<Option<Value>, String> {
    let Some(raw) = raw else { return Ok(None) };
    let schema = match raw {
        Value::String(text) => serde_json::from_str(&text).map_err(|_| {
            "output_schema must be a JSON Schema object, got a non-JSON string.".to_owned()
        })?,
        other => other,
    };
    if !schema.is_object() {
        return Err(format!(
            "output_schema must be a JSON Schema object, got {}.",
            json_type(&schema)
        ));
    }
    if let Some(kind) = schema.get("type") {
        let valid = kind.is_string()
            || kind
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string));
        if !valid {
            return Err(
                "output_schema is not a valid JSON Schema: 'type' must be a string or array of strings"
                    .to_owned(),
            );
        }
    }
    if let Some(required) = schema.get("required")
        && !required
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    {
        return Err(
            "output_schema is not a valid JSON Schema: 'required' must be an array of strings"
                .to_owned(),
        );
    }
    Ok(Some(schema))
}

fn normalize_images(index: usize, raw: Option<Value>) -> Result<Vec<String>, String> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let list = match raw {
        Value::String(text) => vec![Value::String(text)],
        Value::Array(items) => items,
        _ => {
            return Err(format!(
                "Task {index} 'images' must be an array of local file paths or http(s) URLs."
            ));
        }
    };
    let mut cleaned = Vec::new();
    for item in list {
        let Some(text) = item.as_str().map(str::trim).filter(|text| !text.is_empty()) else {
            return Err(format!(
                "Task {index} 'images' entries must be non-empty strings (local file paths or http(s) URLs)."
            ));
        };
        cleaned.push(text.to_owned());
    }
    if cleaned.len() > MAX_TASK_IMAGES {
        return Err(format!(
            "Task {index} has {} images; the per-task limit is {MAX_TASK_IMAGES}. Trim to the images the child actually needs to see.",
            cleaned.len()
        ));
    }
    Ok(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_goal_and_batch_validation_match_upstream_messages() {
        let single = normalize_tasks(&json!({"goal": "Fix the tests"}), 10).unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].goal, "Fix the tests");
        let legacy_short = normalize_tasks(
            &json!({"tasks": [{"goal": "Inspect fixture"}, {"goal": "short"}], "max": 9}),
            10,
        );
        assert!(legacy_short.unwrap_err().contains("too short"));
        let too_many = normalize_tasks(
            &json!({"tasks": [{"goal": "Inspect fixture one"}, {"goal": "Inspect fixture two"}]}),
            1,
        )
        .unwrap_err();
        assert!(too_many.contains("max_concurrent_children is 1"));
        let placeholder = normalize_tasks(&json!({"tasks": [{"goal": "TODO"}]}), 10).unwrap_err();
        assert!(placeholder.contains("placeholder goal"));
        let marker = normalize_tasks(
            &json!({"tasks": [{"goal": "Implement <feature_name> for this repo"}]}),
            10,
        )
        .unwrap_err();
        assert!(marker.contains("unexpanded template marker"));
        let schema_from_string = normalize_tasks(
            &json!({"goal": "Return a city", "output_schema": "{\"type\":\"object\",\"required\":[\"city\"]}"}),
            10,
        )
        .unwrap();
        assert_eq!(
            schema_from_string[0].output_schema.as_ref().unwrap()["required"],
            json!(["city"])
        );
        let images = normalize_tasks(
            &json!({"tasks": [{"goal": "Inspect screenshot carefully", "images": "shot.png"}]}),
            10,
        )
        .unwrap();
        assert_eq!(images[0].images, vec!["shot.png"]);
        assert!(
            normalize_tasks(&json!({}), 10)
                .unwrap_err()
                .contains("No tasks provided")
        );
    }

    #[test]
    fn schema_tracks_limits_and_group_delivery() {
        let tool = DelegateTask::new();
        let definition = tool.definition();
        let params = &definition["parameters"]["properties"];
        assert!(params["tasks"]["properties"]["goal"].is_null());
        assert_eq!(params["tasks"]["maxItems"], json!(10));
        assert!(
            params["tasks"]["items"]["properties"]
                .get("group")
                .is_none()
        );
        assert_eq!(
            params["action"]["enum"],
            json!(["spawn", "list", "steer", "stop", "continue"])
        );
        assert!(
            definition["description"]
                .as_str()
                .unwrap()
                .contains("Spawn isolated subagents")
        );
        assert!(
            definition["description"]
                .as_str()
                .unwrap()
                .contains("Children cannot call delegate_task")
        );
    }
}

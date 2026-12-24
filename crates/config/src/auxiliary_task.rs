//! Plugin-registered auxiliary tasks and read-time `inherit_from` resolution.
//!
//! Mirrors upstream `hermes_cli/plugins_aux_tasks.py` (`build_auxiliary_task_entry`) and
//! `agent/auxiliary_task_config.py` (`_get_auxiliary_task_config`): a plugin task's declared
//! defaults layer under the user's `auxiliary.<task>` block, and a task with `inherit_from`
//! follows its base task's effective route until the operator pins a route on the task itself.
//! Inheriting a core block (`background_review`, `curator`) carries the route only when the
//! plugin owner is granted `plugins.entries.<owner>.llm.allow_task_override`.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

/// Built-in picker tasks (`hermes_cli.main_provider_setup._AUX_TASKS`), in order.
pub const BUILTIN_AUX_TASK_KEYS: [&str; 14] = [
    "vision",
    "compression",
    "approval",
    "mcp",
    "title_generation",
    "review",
    "memory_query_rewrite",
    "tts_audio_tags",
    "voice_chat",
    "triage_specifier",
    "kanban_decomposer",
    "profile_describer",
    "curator",
    "group_router",
];

/// Canonical auxiliary slots the dashboard model assignment surface exposes
/// (`hermes_cli/web_server_config.py::_AUX_TASK_SLOTS`), in UI order.
pub const DASHBOARD_AUX_TASK_SLOTS: [&str; 11] = [
    "vision",
    "compression",
    "approval",
    "mcp",
    "title_generation",
    "review",
    "voice_chat",
    "triage_specifier",
    "kanban_decomposer",
    "profile_describer",
    "curator",
];

/// Whether `task` is one of the dashboard-assignable auxiliary slots.
pub fn is_dashboard_aux_task(task: &str) -> bool {
    DASHBOARD_AUX_TASK_SLOTS.contains(&task.trim().to_ascii_lowercase().as_str())
}

/// Core `auxiliary.<block>` slots a plugin task may inherit beyond the picker's tasks.
pub const INHERITABLE_CORE_BLOCKS: [&str; 2] = ["background_review", "curator"];

const AUX_ROUTE_KEYS: [&str; 21] = [
    "provider",
    "model",
    "base_url",
    "api_key",
    "api_mode",
    "key_env",
    "api_key_env",
    "reasoning_effort",
    "region",
    "deployment",
    "deployment_name",
    "api_version",
    "azure_api_version",
    "auth_mode",
    "credentials",
    "credentials_path",
    "credentials_file",
    "profile",
    "aws_profile",
    "project_id",
    "entra_scope",
];
const INHERITED_ROUTE_KEYS: [&str; 23] = [
    "provider",
    "model",
    "base_url",
    "api_key",
    "api_mode",
    "key_env",
    "api_key_env",
    "reasoning_effort",
    "extra_body",
    "fallback_chain",
    "region",
    "deployment",
    "deployment_name",
    "api_version",
    "azure_api_version",
    "auth_mode",
    "credentials",
    "credentials_path",
    "credentials_file",
    "profile",
    "aws_profile",
    "project_id",
    "entra_scope",
];

/// One registered plugin auxiliary task (`PluginContext.register_auxiliary_task`).
#[derive(Clone, Debug, PartialEq)]
pub struct PluginAuxiliaryTask {
    pub key: String,
    pub display_name: String,
    pub description: String,
    pub defaults: Map<String, Value>,
    pub inherit_from: Option<String>,
    pub plugin: String,
    pub plugin_key: String,
}

/// `build_auxiliary_task_entry`: validate a plugin task registration, or return its error text.
///
/// A bad `inherit_from` degrades to no inheritance (with a warning), never fails the plugin load.
#[allow(clippy::too_many_arguments)]
pub fn build_plugin_auxiliary_task(
    me: &str,
    owner_id: &str,
    key: &str,
    display_name: &str,
    description: &str,
    defaults: Option<Map<String, Value>>,
    inherit_from: Option<&str>,
    registered: &BTreeMap<String, PluginAuxiliaryTask>,
) -> Result<PluginAuxiliaryTask, String> {
    if key.is_empty() || !key.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Err(format!(
            "Plugin '{me}' auxiliary task key {key:?} must contain only alphanumeric characters and underscores"
        ));
    }
    if BUILTIN_AUX_TASK_KEYS.contains(&key) {
        return Err(format!(
            "Plugin '{me}' cannot register auxiliary task {key:?} — that key is reserved for a built-in task. Pick a plugin-namespaced key (e.g. '{me}_{key}')."
        ));
    }
    if let Some(existing) = registered.get(key)
        && existing.plugin != owner_id
    {
        return Err(format!(
            "Plugin '{me}' cannot register auxiliary task {key:?} — already registered by plugin '{}'",
            existing.plugin
        ));
    }
    let mut inherit = inherit_from
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if let Some(base) = &inherit {
        let allowed = base != key
            && (BUILTIN_AUX_TASK_KEYS.contains(&base.as_str())
                || INHERITABLE_CORE_BLOCKS.contains(&base.as_str())
                || registered.contains_key(base));
        if !allowed {
            eprintln!(
                "Warning: Plugin '{me}' auxiliary task {key:?}: ignoring inherit_from={base:?} — not an inheritable built-in auxiliary task or one already registered by a plugin"
            );
            inherit = None;
        }
    }
    let defaults = match (&inherit, defaults) {
        (Some(_), Some(defaults)) => defaults,
        (Some(_), None) => Map::new(),
        (None, defaults) => {
            let mut base = Map::new();
            for (key, value) in [
                ("provider", Value::String("auto".to_owned())),
                ("model", Value::String(String::new())),
                ("base_url", Value::String(String::new())),
                ("api_key", Value::String(String::new())),
                ("timeout", Value::from(60)),
                ("extra_body", Value::Object(Map::new())),
            ] {
                base.insert(key.to_owned(), value);
            }
            for (key, value) in defaults.unwrap_or_default() {
                base.insert(key, value);
            }
            base
        }
    };
    Ok(PluginAuxiliaryTask {
        key: key.to_owned(),
        display_name: display_name.to_owned(),
        description: description.to_owned(),
        defaults,
        inherit_from: inherit,
        plugin: owner_id.to_owned(),
        plugin_key: owner_id.to_owned(),
    })
}

/// `plugins.entries.<owner>.llm.allow_task_override` from a parsed config document.
pub fn allow_task_override(config: &Value, owner: &str) -> bool {
    config
        .get("plugins")
        .and_then(|plugins| plugins.get("entries"))
        .and_then(|entries| entries.get(owner))
        .and_then(|entry| entry.get("llm"))
        .and_then(|llm| llm.get("allow_task_override"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// `_get_auxiliary_task_config`: the effective `auxiliary.<task>` block with plugin defaults
/// layered under the user's config and `inherit_from` resolved at read time.
pub fn auxiliary_task_config(
    task: &str,
    config: &Value,
    registered: &BTreeMap<String, PluginAuxiliaryTask>,
) -> Map<String, Value> {
    auxiliary_task_config_with(task, config, registered, &mut Vec::new())
}

/// [`auxiliary_task_config`] for a route-authoritative task name (a one-shot fallback route):
/// its non-route policy is kept, route fields are stripped.
pub fn authoritative_auxiliary_task_config(
    task: &str,
    config: &Value,
    registered: &BTreeMap<String, PluginAuxiliaryTask>,
) -> Map<String, Value> {
    let mut resolved = auxiliary_task_config(task, config, registered);
    for key in AUX_ROUTE_KEYS {
        resolved.remove(key);
    }
    resolved
}

fn task_config(
    task: &str,
    config: &Value,
    registered: &BTreeMap<String, PluginAuxiliaryTask>,
    seen: &mut Vec<String>,
) -> Map<String, Value> {
    if task.is_empty() {
        return Map::new();
    }
    let user = config
        .get("auxiliary")
        .and_then(|aux| aux.get(task))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(entry) = registered.get(task) else {
        return user;
    };
    let inherit = entry
        .inherit_from
        .as_deref()
        .filter(|base| !base.is_empty());
    if inherit.is_some() && seen.contains(&task.to_owned()) {
        eprintln!(
            "Warning: Auxiliary task {task:?} has a circular inherit_from chain — ignoring inheritance"
        );
        return merge(&entry.defaults, &user);
    }
    let Some(base_name) = inherit else {
        return merge(&entry.defaults, &user);
    };
    seen.push(task.to_owned());
    let mut base = auxiliary_task_config_with(base_name, config, registered, seen);
    seen.pop();
    if core_rooted(base_name, registered) && !allow_task_override(config, &entry.plugin) {
        for key in INHERITED_ROUTE_KEYS {
            base.remove(key);
        }
    }
    let inherited = merge(&base, &entry.defaults);
    layer_over_inherited(&inherited, &user)
}

fn auxiliary_task_config_with(
    task: &str,
    config: &Value,
    registered: &BTreeMap<String, PluginAuxiliaryTask>,
    seen: &mut Vec<String>,
) -> Map<String, Value> {
    task_config(task, config, registered, seen)
}

fn merge(base: &Map<String, Value>, overrides: &Map<String, Value>) -> Map<String, Value> {
    let mut merged = base.clone();
    for (key, value) in overrides {
        merged.insert(key.clone(), value.clone());
    }
    merged
}

fn core_rooted(base: &str, registered: &BTreeMap<String, PluginAuxiliaryTask>) -> bool {
    let mut seen = Vec::new();
    let mut current = base.to_owned();
    while let Some(entry) = registered.get(&current) {
        if seen.contains(&current) {
            return false;
        }
        seen.push(current);
        match entry
            .inherit_from
            .as_deref()
            .filter(|next| !next.is_empty())
        {
            Some(next) => current = next.to_owned(),
            None => return false,
        }
    }
    !seen.contains(&current)
}

fn layer_over_inherited(
    inherited: &Map<String, Value>,
    user: &Map<String, Value>,
) -> Map<String, Value> {
    let provider = user
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let pinned = (!provider.is_empty() && provider != "auto")
        || user
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
        || user
            .get("base_url")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
    let mut merged = inherited.clone();
    if pinned {
        for key in AUX_ROUTE_KEYS {
            merged.remove(key);
        }
    }
    for (key, value) in user {
        if value.as_str() == Some("") && !(pinned && AUX_ROUTE_KEYS.contains(&key.as_str())) {
            continue;
        }
        if key == "provider" && !pinned {
            continue;
        }
        merged.insert(key.clone(), value.clone());
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn register(
        registered: &mut BTreeMap<String, PluginAuxiliaryTask>,
        plugin: &str,
        key: &str,
        defaults: Option<Value>,
        inherit: Option<&str>,
    ) {
        let entry = build_plugin_auxiliary_task(
            plugin,
            plugin,
            key,
            "Plug Aux",
            "d",
            defaults.and_then(|value| value.as_object().cloned()),
            inherit,
            registered,
        )
        .unwrap();
        registered.insert(key.to_owned(), entry);
    }

    fn config(blocks: Value) -> Value {
        json!({"auxiliary": blocks})
    }

    #[test]
    fn validation_rejects_bad_and_reserved_keys_and_bad_bases() {
        let mut registered = BTreeMap::new();
        assert!(
            build_plugin_auxiliary_task("p", "p", "bad-key", "n", "d", None, None, &registered)
                .is_err()
        );
        assert!(
            build_plugin_auxiliary_task("p", "p", "compression", "n", "d", None, None, &registered)
                .is_err()
        );
        for bad in [
            "goal_judge",
            "moa_aggregator",
            "no_such_task",
            "plug_aux",
            "",
        ] {
            let entry = build_plugin_auxiliary_task(
                "p",
                "p",
                "plug_aux",
                "n",
                "d",
                None,
                Some(bad),
                &registered,
            )
            .unwrap();
            assert_eq!(entry.inherit_from, None, "{bad}");
            assert_eq!(entry.defaults["timeout"], 60);
            registered.insert("plug_aux".to_owned(), entry);
        }
        register(&mut registered, "other", "existing", None, None);
        let duplicate =
            build_plugin_auxiliary_task("q", "q", "existing", "n", "d", None, None, &registered);
        assert!(duplicate.is_err());
    }

    #[test]
    fn inheriting_task_follows_base_until_pinned() {
        let mut registered = BTreeMap::new();
        register(
            &mut registered,
            "plug",
            "plug_aux",
            Some(json!({"timeout": 90})),
            Some("compression"),
        );
        let mut cfg = json!({
            "plugins": {"entries": {"plug": {"llm": {"allow_task_override": true}}}},
            "auxiliary": {"compression": {
                "provider": "openrouter", "model": "vendor/a",
                "base_url": "https://base.example", "api_key": "base-key"
            }}
        });
        let got = auxiliary_task_config("plug_aux", &cfg, &registered);
        assert_eq!(got["provider"], "openrouter");
        assert_eq!(got["model"], "vendor/a");
        assert_eq!(got["base_url"], "https://base.example");
        assert_eq!(got["timeout"], 90);

        cfg["auxiliary"]["compression"]["model"] = json!("vendor/b");
        assert_eq!(
            auxiliary_task_config("plug_aux", &cfg, &registered)["model"],
            "vendor/b"
        );

        cfg["auxiliary"]["plug_aux"] = json!({
            "provider": "auto", "model": "", "base_url": "", "api_key": "",
            "reasoning_effort": "", "timeout": 5
        });
        let got = auxiliary_task_config("plug_aux", &cfg, &registered);
        assert_eq!(got["provider"], "openrouter");
        assert_eq!(got["model"], "vendor/b");
        assert_eq!(got["timeout"], 5);

        cfg["auxiliary"]["compression"] = json!({
            "provider": "custom", "model": "vendor/b",
            "base_url": "https://base.example", "api_key": "base-key"
        });
        cfg["auxiliary"]["plug_aux"] = json!({
            "provider": "anthropic", "model": "claude-x", "base_url": "", "api_key": ""
        });
        let got = auxiliary_task_config("plug_aux", &cfg, &registered);
        assert_eq!(got["provider"], "anthropic");
        assert_eq!(got["model"], "claude-x");
        assert_eq!(got.get("base_url").and_then(Value::as_str), Some(""));
        assert_eq!(got.get("api_key").and_then(Value::as_str), Some(""));
    }

    #[test]
    fn core_inheritance_needs_the_grant_and_chains_need_it_at_every_link() {
        let mut registered = BTreeMap::new();
        register(
            &mut registered,
            "plug",
            "plug_aux",
            None,
            Some("background_review"),
        );
        let mut cfg = json!({"auxiliary": {"background_review": {
            "provider": "openrouter", "model": "vendor/review",
            "base_url": "https://r.example", "api_key": "review-key",
            "extra_body": {"provider": {"order": ["x"]}}, "timeout": 120
        }}});
        let got = auxiliary_task_config("plug_aux", &cfg, &registered);
        for key in ["provider", "model", "base_url", "api_key", "extra_body"] {
            assert!(!got.contains_key(key), "{key}");
        }
        assert_eq!(got["timeout"], 120);

        cfg["plugins"] = json!({"entries": {"plug": {"llm": {"allow_task_override": true}}}});
        let got = auxiliary_task_config("plug_aux", &cfg, &registered);
        assert_eq!(got["provider"], "openrouter");
        assert_eq!(got["model"], "vendor/review");
        assert_eq!(got["timeout"], 120);

        let mut chained = BTreeMap::new();
        register(&mut chained, "granted", "base_aux", None, Some("curator"));
        register(&mut chained, "other", "chained_aux", None, Some("base_aux"));
        register(
            &mut chained,
            "owner",
            "own_aux",
            Some(json!({"provider": "openrouter", "model": "vendor/own"})),
            None,
        );
        register(&mut chained, "other", "follows_own", None, Some("own_aux"));
        let cfg = json!({
            "plugins": {"entries": {"granted": {"llm": {"allow_task_override": true}}}},
            "auxiliary": {"curator": {"provider": "openrouter", "model": "vendor/curator"}}
        });
        assert_eq!(
            auxiliary_task_config("base_aux", &cfg, &chained)["model"],
            "vendor/curator"
        );
        assert!(!auxiliary_task_config("chained_aux", &cfg, &chained).contains_key("model"));
        assert_eq!(
            auxiliary_task_config("follows_own", &cfg, &chained)["model"],
            "vendor/own"
        );
    }

    #[test]
    fn a_cycle_is_cut_without_recursing() {
        let mut registered = BTreeMap::new();
        register(
            &mut registered,
            "p",
            "plug_a",
            Some(json!({"timeout": 90})),
            Some("mcp"),
        );
        register(&mut registered, "p", "plug_b", None, Some("plug_a"));
        register(
            &mut registered,
            "p",
            "plug_a",
            Some(json!({"timeout": 90})),
            Some("plug_b"),
        );
        let cfg = config(json!({}));
        assert_eq!(
            auxiliary_task_config("plug_a", &cfg, &registered)["timeout"],
            90
        );
    }
}

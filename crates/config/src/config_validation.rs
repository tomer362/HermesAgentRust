//! Structural `config.yaml` validation (upstream `hermes_cli.config.validate_config_structure`
//! and `hermes_cli.config_value_checks`).
//!
//! Catches malformed shapes that would otherwise fail late at runtime: `custom_providers` as a
//! dict instead of a list, an invalid `fallback_model`, an unloadable `timezone`, bad voice
//! modes, provider-like root keys and container slots holding a quoted string.

use serde_json::Value;

use crate::document;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigIssue {
    pub severity: Severity,
    pub message: String,
    pub hint: String,
}

fn issue(
    issues: &mut Vec<ConfigIssue>,
    severity: Severity,
    message: impl Into<String>,
    hint: impl Into<String>,
) {
    issues.push(ConfigIssue {
        severity,
        message: message.into(),
        hint: hint.into(),
    });
}

fn python_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_i64() || number.is_u64() => "int",
        Value::Number(_) => "float",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn python_repr(value: &Value) -> String {
    match value {
        Value::String(text) => format!("'{text}'"),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        other => other.to_string(),
    }
}

fn require_fields(
    issues: &mut Vec<ConfigIssue>,
    entry: &serde_json::Map<String, Value>,
    label: &str,
    fields: &[(&str, &str)],
    suffix: &str,
) {
    for (field, hint) in fields {
        if !entry
            .get(*field)
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
        {
            issue(
                issues,
                Severity::Error,
                format!("{label} is missing '{field}'{suffix}"),
                *hint,
            );
        }
    }
}

fn validate_entry_list(
    issues: &mut Vec<ConfigIssue>,
    entries: &[Value],
    label: &str,
    fields: &[(&str, &str)],
    non_dict: (Severity, &str, &str),
) {
    let (severity, message, hint) = non_dict;
    for (index, entry) in entries.iter().enumerate() {
        match entry.as_object() {
            Some(object) => {
                require_fields(issues, object, &format!("{label}[{index}]"), fields, "")
            }
            None => issue(
                issues,
                severity,
                message
                    .replace("{i}", &index.to_string())
                    .replace("{type}", python_type(entry)),
                hint,
            ),
        }
    }
}

const CUSTOM_PROVIDER_FIELDS: [(&str, &str); 2] = [
    ("name", "Add: name: my-provider"),
    ("base_url", "Add: base_url: https://..."),
];
const FALLBACK_FIELDS: [(&str, &str); 2] = [
    (
        "provider",
        "Add: provider: openrouter (or another provider)",
    ),
    ("model", "Add: model: <model-name>"),
];
const FALLBACK_SINGLE_FIELDS: [(&str, &str); 2] = [
    (
        "provider",
        "Add: provider: openrouter (or another provider)",
    ),
    (
        "model",
        "Add: model: anthropic/claude-sonnet-4 (or another model)",
    ),
];
const CUSTOM_PROVIDER_LIKE_FIELDS: [&str; 4] =
    ["base_url", "api_key", "rate_limit_delay", "api_mode"];

fn validate_custom_providers(issues: &mut Vec<ConfigIssue>, value: &Value) {
    const HINT: &str = "Change to:\n  custom_providers:\n    - name: my-provider\n      base_url: https://...\n      api_key: ...";
    match value {
        Value::Object(map) => {
            issue(
                issues,
                Severity::Error,
                "custom_providers is a dict — it must be a YAML list (items prefixed with '-')",
                HINT,
            );
            let mut suspicious: Vec<&str> = map
                .keys()
                .map(String::as_str)
                .filter(|key| CUSTOM_PROVIDER_LIKE_FIELDS.contains(key))
                .collect();
            suspicious.sort_unstable();
            if !suspicious.is_empty() {
                issue(
                    issues,
                    Severity::Warning,
                    format!(
                        "Root-level keys {suspicious:?} look like custom_providers entry fields"
                    ),
                    "These should be indented under a '- name: ...' list entry, not at root level",
                );
            }
        }
        Value::Array(entries) => validate_entry_list(
            issues,
            entries,
            "custom_providers",
            &CUSTOM_PROVIDER_FIELDS,
            (
                Severity::Warning,
                "custom_providers[{i}] is not a dict (got {type})",
                "Each entry should have at minimum: name, base_url",
            ),
        ),
        other => issue(
            issues,
            Severity::Error,
            format!(
                "custom_providers is a {} — it must be a YAML list (items prefixed with '-'); legacy custom_providers entries are ignored until it is",
                python_type(other)
            ),
            HINT,
        ),
    }
}

fn validate_fallback_model(issues: &mut Vec<ConfigIssue>, value: &Value) {
    match value {
        Value::Array(entries) => validate_entry_list(
            issues,
            entries,
            "fallback_model",
            &FALLBACK_FIELDS,
            (
                Severity::Error,
                "fallback_model[{i}] should be a dict, got {type}",
                "Each entry needs provider + model",
            ),
        ),
        Value::Object(object) if !object.is_empty() => require_fields(
            issues,
            object,
            "fallback_model",
            &FALLBACK_SINGLE_FIELDS,
            " — fallback will be disabled",
        ),
        Value::Object(_) => {}
        other => issue(
            issues,
            Severity::Error,
            format!(
                "fallback_model should be a dict with 'provider' and 'model', got {}",
                python_type(other)
            ),
            "Change to:\n  fallback_model:\n    provider: openrouter\n    model: anthropic/claude-sonnet-4",
        ),
    }
}

fn validate_voice(config: &Value, issues: &mut Vec<ConfigIssue>) {
    let Some(voice) = config.get("voice").and_then(Value::as_object) else {
        return;
    };
    if let Some(mode) = voice.get("auto_tts_mode") {
        let normalized = mode.as_str().map(|text| text.trim().to_lowercase());
        if !matches!(normalized.as_deref(), Some("all" | "voice_only")) {
            issue(
                issues,
                Severity::Error,
                format!(
                    "voice.auto_tts_mode must be 'all' or 'voice_only', got {}",
                    python_repr(mode)
                ),
                "Set voice.auto_tts_mode to all (audio with every reply) or voice_only (audio only after voice input)",
            );
        }
    }
    if let Some(mode) = voice.get("submit_mode") {
        let normalized = mode.as_str().map(|text| text.trim().to_lowercase());
        if !matches!(normalized.as_deref(), Some("direct" | "draft")) {
            issue(
                issues,
                Severity::Error,
                format!(
                    "voice.submit_mode must be 'direct' or 'draft', got {}",
                    python_repr(mode)
                ),
                "Set voice.submit_mode to direct (submit immediately) or draft (edit before sending)",
            );
        }
    }
}

fn validate_timezone(config: &Value, issues: &mut Vec<ConfigIssue>) {
    let Some(timezone) = config.get("timezone") else {
        return;
    };
    let hint = "Use an IANA zone name such as America/New_York or Asia/Tokyo (see `timedatectl list-timezones`). With an invalid value the agent clock and cron schedules silently fall back to server-local time. HERMES_TIMEZONE overrides this key when set.";
    if timezone.is_null() {
        return;
    }
    let Some(text) = timezone.as_str() else {
        issue(
            issues,
            Severity::Error,
            format!(
                "timezone must be an IANA zone name string, got {}",
                python_repr(timezone)
            ),
            hint,
        );
        return;
    };
    let name = text.trim();
    if name.is_empty() {
        return;
    }
    if name.parse::<chrono_tz::Tz>().is_err() {
        issue(
            issues,
            Severity::Error,
            format!("timezone '{name}' is not a valid IANA zone name"),
            hint,
        );
    }
}

fn container_slots() -> std::collections::BTreeMap<String, &'static str> {
    let mut slots = std::collections::BTreeMap::new();
    fn walk(
        node: &Value,
        prefix: &str,
        slots: &mut std::collections::BTreeMap<String, &'static str>,
    ) {
        let Some(map) = node.as_object() else {
            return;
        };
        for (key, value) in map {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            match value {
                Value::Object(_) => {
                    slots.insert(path.clone(), "mapping");
                    walk(value, &path, slots);
                }
                Value::Array(_) => {
                    slots.insert(path, "list");
                }
                _ => {}
            }
        }
    }
    walk(document::defaults(), "", &mut slots);
    for (key, kind) in [
        ("custom_providers", "list"),
        ("model_aliases", "mapping"),
        ("agent.disabled_toolsets", "list"),
        ("skills.disabled", "list"),
        ("plugins.enabled", "list"),
        ("plugins.disabled", "list"),
        ("model_catalog.excluded_providers", "list"),
    ] {
        slots.insert(key.to_owned(), kind);
    }
    slots
}

fn looks_structured(text: &str) -> bool {
    let trimmed = text.trim();
    (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('{') && trimmed.ends_with('}'))
}

fn validate_quoted_containers(config: &Value, issues: &mut Vec<ConfigIssue>) {
    for (key, kind) in container_slots() {
        if matches!(key.as_str(), "agent.disabled_toolsets" | "skills.disabled") {
            continue;
        }
        let Ok(Some(value)) = document::get_path(config, &key) else {
            continue;
        };
        let Some(text) = value.as_str() else {
            continue;
        };
        if !looks_structured(text) {
            continue;
        }
        let quoted = shlex_quote(text);
        issue(
            issues,
            Severity::Warning,
            format!(
                "{key} is the quoted string {text:?} — Hermes expects a YAML {kind} here and every reader ignores the string"
            ),
            format!(
                "Run: hermes config set {key} {quoted}  (stores a real {kind}), or remove the quotes in config.yaml"
            ),
        );
    }
}

fn shlex_quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&b))
    {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\"'\"'"))
    }
}

/// Validate a loaded raw config document (or merged effective dict) for structural mistakes.
pub fn validate_config_structure(config: &Value) -> Vec<ConfigIssue> {
    let mut issues = Vec::new();
    validate_voice(config, &mut issues);
    validate_timezone(config, &mut issues);
    if let Some(custom_providers) = config.get("custom_providers")
        && !custom_providers.is_null()
    {
        validate_custom_providers(&mut issues, custom_providers);
        if custom_providers.is_object()
            && config.get("fallback_model").is_none()
            && custom_providers.get("fallback_model").is_some()
        {
            issue(
                &mut issues,
                Severity::Error,
                "fallback_model appears inside custom_providers instead of at root level",
                "Move fallback_model to the top level of config.yaml (no indentation)",
            );
        }
        let has_model = config.get("model").is_some_and(|model| match model {
            Value::Null => false,
            Value::String(text) => !text.trim().is_empty(),
            Value::Object(map) => !map.is_empty(),
            _ => true,
        });
        let non_empty = match custom_providers {
            Value::Array(list) => !list.is_empty(),
            Value::Object(map) => !map.is_empty(),
            Value::String(text) => !text.trim().is_empty(),
            _ => false,
        };
        if non_empty && !has_model {
            issue(
                &mut issues,
                Severity::Warning,
                "custom_providers defined but no 'model' section — Hermes won't know which provider to use",
                "Add a model section:\n  model:\n    provider: custom\n    default: your-model-name\n    base_url: https://...",
            );
        }
    }
    if let Some(fallback) = config.get("fallback_model")
        && !fallback.is_null()
    {
        validate_fallback_model(&mut issues, fallback);
    }
    let known_roots: std::collections::BTreeSet<&str> = document::defaults()
        .as_object()
        .map(|map| map.keys().map(String::as_str).collect())
        .unwrap_or_default();
    if let Some(map) = config.as_object() {
        for key in map.keys() {
            if !key.starts_with('_')
                && !known_roots.contains(key.as_str())
                && CUSTOM_PROVIDER_LIKE_FIELDS.contains(&key.as_str())
            {
                issue(
                    &mut issues,
                    Severity::Warning,
                    format!(
                        "Root-level key '{key}' looks misplaced — should it be under 'model:' or inside a 'custom_providers' entry?"
                    ),
                    format!("Move '{key}' under the appropriate section"),
                );
            }
        }
    }
    validate_quoted_containers(config, &mut issues);
    issues
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reports_malformed_providers_fallback_voice_and_timezone() {
        let issues = validate_config_structure(&json!({
            "custom_providers": {"name": "x", "base_url": "https://example.invalid/v1", "api_key": "k"},
            "fallback_model": "nope",
            "voice": {"submit_mode": "refine"},
            "timezone": "Asia/Tokio",
        }));
        let messages: Vec<_> = issues.iter().map(|item| item.message.as_str()).collect();
        assert!(
            messages
                .iter()
                .any(|message| message.contains("custom_providers is a dict")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("fallback_model should be a dict")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("voice.submit_mode")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("not a valid IANA zone")),
            "{messages:?}"
        );
        assert!(issues.iter().any(|item| item.severity == Severity::Error));
    }

    #[test]
    fn clean_and_shorthand_configs_have_no_issues() {
        assert!(
            validate_config_structure(&json!({
                "model": "gpt-4o",
                "timezone": "Asia/Tokyo",
                "approvals": {"mode": "[off]"},
                "agent": {"disabled_toolsets": "[\"web\"]"},
                "plugins": {"enabled": ["a"]},
            }))
            .is_empty()
        );
        assert!(validate_config_structure(&json!({"timezone": ""})).is_empty());
    }

    #[test]
    fn flags_quoted_container_slots_with_a_remedy() {
        let issues = validate_config_structure(&json!({
            "plugins": {"enabled": "[\"a\",\"b\"]"},
            "model_catalog": {"excluded_providers": "[\"openai-api\"]"},
        }));
        let flagged: Vec<_> = issues
            .iter()
            .filter(|item| item.message.contains("quoted string"))
            .collect();
        assert!(
            flagged
                .iter()
                .any(|item| item.message.starts_with("plugins.enabled"))
                && flagged
                    .iter()
                    .any(|item| item.message.starts_with("model_catalog.excluded_providers")),
            "{flagged:?}"
        );
        assert!(
            flagged
                .iter()
                .any(|item| item.hint.contains("hermes config set plugins.enabled"))
        );
    }
}

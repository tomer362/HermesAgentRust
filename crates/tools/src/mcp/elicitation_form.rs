//! MCP form elicitation: ask a user for the fields a server's `requestedSchema` names and return
//! schema-valid typed content through the session's clarify surface.
//!
//! Ports upstream `tools/mcp/elicitation_form.py` (`parse_form`, `coerce_answer`, `ask_form`,
//! `ask_consent`) on top of [`ClarifyPrompt`]. Fields are asked in batches of at most five
//! questions (`MAX_QUESTIONS`), wrong answers are re-asked at most twice (`MAX_REASKS`), and a
//! form with every field skipped declines instead of accepting empty content.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::content::sanitize_error;
use super::interactive::ElicitationAction;
use super::schema::strip_unicode_tags;
use crate::clarify::{ClarifyPrompt, ClarifyQuestion, ClarifyReply};

/// Mirrors `tools.clarify_tool.MAX_QUESTIONS`.
pub const MAX_QUESTIONS: usize = 5;
/// Mirrors `tools.clarify_tool.MAX_CHOICES` (inline choices; more options use free text).
pub const MAX_CHOICES: usize = 4;
/// Wrong answers are re-asked this many times before the form is declined.
pub const MAX_REASKS: usize = 2;

const MAX_QUESTION_CHARS: usize = 4_000;
const MAX_FIELD_CHARS: usize = 2_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElicitationConfig {
    pub enabled: bool,
    /// Per-request user deadline (`mcp_servers.<name>.elicitation.timeout`, default 300s).
    pub timeout: Duration,
}

impl Default for ElicitationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            timeout: Duration::from_secs(300),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    String,
    Number,
    Integer,
    Boolean,
    Enum,
    Multi,
}

#[derive(Clone, Debug)]
pub struct FormField {
    pub name: String,
    pub kind: FieldKind,
    pub label: String,
    pub description: String,
    pub required: bool,
    pub default: Option<Value>,
    /// `(value, display label)` pairs in schema order.
    pub options: Vec<(Value, String)>,
    pub spec: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FormOutcome {
    pub action: ElicitationAction,
    pub content: Option<Map<String, Value>>,
}

impl FormOutcome {
    fn accept(content: Map<String, Value>) -> Self {
        Self {
            action: ElicitationAction::Accept,
            content: Some(content),
        }
    }

    fn simple(action: ElicitationAction) -> Self {
        Self {
            action,
            content: None,
        }
    }
}

fn bounded_clean(text: &str, max_chars: usize) -> String {
    let clean = sanitize_error(text);
    if clean.chars().count() > max_chars {
        clean.chars().take(max_chars).collect()
    } else {
        clean
    }
}

fn value_label(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn options(spec: &Map<String, Value>) -> Vec<(Value, String)> {
    if let Some(values) = spec.get("enum").and_then(Value::as_array) {
        let names = spec.get("enumNames").and_then(Value::as_array);
        return values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let label = names
                    .and_then(|names| names.get(index))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| value_label(value));
                (value.clone(), bounded_clean(&label, 200))
            })
            .collect();
    }
    let titled = spec
        .get("oneOf")
        .and_then(Value::as_array)
        .or_else(|| spec.get("anyOf").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();
    titled
        .iter()
        .filter_map(|entry| {
            let object = entry.as_object()?;
            let value = object.get("const")?;
            let label = object
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| value_label(value));
            Some((value.clone(), bounded_clean(&label, 200)))
        })
        .collect()
}

fn field_kind(spec: &Map<String, Value>) -> (FieldKind, Vec<(Value, String)>) {
    if spec.get("type").and_then(Value::as_str) == Some("array") {
        let items = spec
            .get("items")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        return (FieldKind::Multi, options(&items));
    }
    let options = options(spec);
    if !options.is_empty() {
        return (FieldKind::Enum, options);
    }
    let kind = match spec.get("type").and_then(Value::as_str) {
        Some("number") => FieldKind::Number,
        Some("integer") => FieldKind::Integer,
        Some("boolean") => FieldKind::Boolean,
        _ => FieldKind::String,
    };
    (kind, Vec::new())
}

/// The flat object schema MCP elicitation allows -> fields in schema iteration order.
pub fn parse_form(schema: &Value) -> Vec<FormField> {
    let Some(schema) = schema.as_object() else {
        return Vec::new();
    };
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut fields = Vec::with_capacity(props.len());
    for (name, raw) in props {
        let spec = raw.as_object().cloned().unwrap_or_default();
        let (kind, options) = field_kind(&spec);
        let title = spec.get("title").and_then(Value::as_str).unwrap_or(name);
        let description = spec
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        fields.push(FormField {
            name: name.clone(),
            kind,
            label: bounded_clean(&strip_unicode_tags(title), 200),
            description: bounded_clean(description, MAX_FIELD_CHARS),
            required: required.iter().any(|required| *required == name),
            default: spec.get("default").cloned(),
            options,
            spec,
        });
    }
    fields
}

fn display_number(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn hint(field: &FormField) -> String {
    let spec = &field.spec;
    let mut parts = Vec::new();
    if matches!(field.kind, FieldKind::Enum | FieldKind::Multi) && field.options.len() > MAX_CHOICES
    {
        let prefix = if field.kind == FieldKind::Multi {
            "one or more of: "
        } else {
            "one of: "
        };
        let labels: Vec<&str> = field
            .options
            .iter()
            .map(|(_, label)| label.as_str())
            .collect();
        parts.push(format!("{prefix}{}", labels.join(", ")));
    } else if field.kind == FieldKind::Multi {
        parts.push("pick one or more".to_owned());
    }
    if matches!(field.kind, FieldKind::Number | FieldKind::Integer) {
        parts.push(if field.kind == FieldKind::Integer {
            "a whole number".to_owned()
        } else {
            "a number".to_owned()
        });
        if let Some(minimum) = spec.get("minimum") {
            parts.push(format!("min {}", display_number(minimum)));
        }
        if let Some(maximum) = spec.get("maximum") {
            parts.push(format!("max {}", display_number(maximum)));
        }
    }
    if let Some(format) = spec.get("format").and_then(Value::as_str)
        && !format.trim().is_empty()
    {
        parts.push(bounded_clean(format, 80));
    }
    if let Some(default) = &field.default {
        parts.push(format!("default: {}", display_number(default)));
    }
    parts.push(if field.required {
        "required".to_owned()
    } else {
        "optional, skip to leave blank".to_owned()
    });
    parts.join("; ")
}

fn choices_for(field: &FormField) -> Option<Vec<String>> {
    match field.kind {
        FieldKind::Boolean => Some(vec!["Yes".to_owned(), "No".to_owned()]),
        FieldKind::Enum | FieldKind::Multi if field.options.len() <= MAX_CHOICES => Some(
            field
                .options
                .iter()
                .map(|(_, label)| label.clone())
                .collect(),
        ),
        _ => None,
    }
}

fn question_for(field: &FormField, qid: String, header: &str, error: &str) -> ClarifyQuestion {
    let mut text = field.label.clone();
    if !field.description.is_empty() {
        text.push_str(": ");
        text.push_str(&field.description);
    }
    text.push_str(&format!(" ({})", hint(field)));
    if !error.is_empty() {
        text.push_str(&format!("\n⚠ {}", bounded_clean(error, 300)));
    }
    if !header.is_empty() {
        text = format!("{}\n\n{}", bounded_clean(header, MAX_QUESTION_CHARS), text);
    }
    if text.chars().count() > MAX_QUESTION_CHARS {
        text = text.chars().take(MAX_QUESTION_CHARS).collect();
    }
    let choices = choices_for(field);
    let choices_offered = choices.clone();
    let multi_select = field.kind == FieldKind::Multi && choices.is_some();
    ClarifyQuestion {
        qid,
        question: text,
        choices,
        choices_offered,
        multi_select,
    }
}

fn match_option(field: &FormField, text: &str) -> (bool, Option<Value>) {
    let wanted = text.trim();
    for (value, label) in &field.options {
        if wanted == label || wanted == value_label(value) {
            return (true, Some(value.clone()));
        }
    }
    let folded = wanted.to_lowercase();
    let hits: Vec<&Value> = field
        .options
        .iter()
        .filter(|(value, label)| {
            folded == label.to_lowercase() || folded == value_label(value).to_lowercase()
        })
        .map(|(value, _)| value)
        .collect();
    if hits.len() == 1 {
        (true, Some(hits[0].clone()))
    } else {
        (false, None)
    }
}

fn options_error(field: &FormField) -> String {
    let labels: Vec<&str> = field
        .options
        .iter()
        .map(|(_, label)| label.as_str())
        .collect();
    labels.join(", ")
}

fn coerce_multi(field: &FormField, raw: &str) -> (Option<Value>, String) {
    let items: Vec<Value> = if let Ok(Value::Array(values)) = serde_json::from_str::<Value>(raw) {
        values
    } else {
        raw.split(',')
            .map(|part| part.trim())
            .filter(|part| !part.is_empty())
            .map(|part| Value::String(part.to_owned()))
            .collect()
    };
    let mut values = Vec::with_capacity(items.len());
    for item in items {
        let text = match &item {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let (ok, value) = match_option(field, &text);
        if !ok {
            return (
                None,
                format!("'{}' is not one of: {}", text, options_error(field)),
            );
        }
        values.push(value.unwrap_or(Value::Null));
    }
    let min_items = field
        .spec
        .get("minItems")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if (values.len() as u64) < min_items {
        return (None, format!("pick at least {min_items}"));
    }
    if let Some(max_items) = field.spec.get("maxItems").and_then(Value::as_u64)
        && (values.len() as u64) > max_items
    {
        return (None, format!("pick at most {max_items}"));
    }
    (Some(Value::Array(values)), String::new())
}

fn coerce_number(field: &FormField, text: &str) -> (Option<Value>, String) {
    let trimmed = text.trim();
    if field.kind == FieldKind::Integer {
        if let Ok(value) = trimmed.parse::<i64>() {
            let number = Value::from(value);
            return check_bounds(field, number);
        }
        if let Ok(value) = trimmed.parse::<u64>() {
            let number = Value::from(value);
            return check_bounds(field, number);
        }
        let parsed = trimmed.parse::<f64>();
        let Ok(number) = parsed else {
            return (None, format!("'{trimmed}' is not a number"));
        };
        if !number.is_finite() {
            return (None, format!("'{trimmed}' is not a number"));
        }
        if number.fract() != 0.0 {
            return (None, format!("'{trimmed}' is not a whole number"));
        }
        if number < i64::MIN as f64 || number > u64::MAX as f64 {
            return (None, format!("'{trimmed}' is out of range"));
        }
        let value = if number >= 0.0 {
            Value::from(number as u64)
        } else {
            Value::from(number as i64)
        };
        return check_bounds(field, value);
    }
    let Ok(number) = trimmed.parse::<f64>() else {
        return (None, format!("'{trimmed}' is not a number"));
    };
    if !number.is_finite() {
        if trimmed.eq_ignore_ascii_case("inf")
            || trimmed.eq_ignore_ascii_case("nan")
            || trimmed.eq_ignore_ascii_case("infinity")
        {
            return (None, format!("'{trimmed}' is not a number"));
        }
        return (None, format!("'{trimmed}' is out of range"));
    }
    check_bounds(field, Value::from(number))
}

fn check_bounds(field: &FormField, value: Value) -> (Option<Value>, String) {
    let number = value.as_f64().unwrap_or(0.0);
    if let Some(minimum) = field.spec.get("minimum").and_then(Value::as_f64)
        && number < minimum
    {
        return (
            None,
            format!("must be at least {}", display_number(&json!(minimum))),
        );
    }
    if let Some(maximum) = field.spec.get("maximum").and_then(Value::as_f64)
        && number > maximum
    {
        return (
            None,
            format!("must be at most {}", display_number(&json!(maximum))),
        );
    }
    (Some(value), String::new())
}

fn email_regex() -> &'static regex::Regex {
    static EMAIL: OnceLock<regex::Regex> = OnceLock::new();
    EMAIL.get_or_init(|| regex::Regex::new(r"^[^@\s]+@[^@\s]+\.[^@\s]+$").expect("email regex"))
}

fn uri_regex() -> &'static regex::Regex {
    static URI: OnceLock<regex::Regex> = OnceLock::new();
    URI.get_or_init(|| regex::Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*:\S+$").expect("uri regex"))
}

fn date_regex() -> &'static regex::Regex {
    static DATE: OnceLock<regex::Regex> = OnceLock::new();
    DATE.get_or_init(|| regex::Regex::new(r"^\d{4}-\d{2}-\d{2}$").expect("date regex"))
}

fn date_time_regex() -> &'static regex::Regex {
    static DATE_TIME: OnceLock<regex::Regex> = OnceLock::new();
    DATE_TIME.get_or_init(|| {
        regex::Regex::new(
            r"^\d{4}-\d{2}-\d{2}[Tt ]\d{2}:\d{2}:\d{2}(\.\d+)?([Zz]|[+-]\d{2}:\d{2})$",
        )
        .expect("date-time regex")
    })
}

fn valid_format(format: &str, text: &str) -> bool {
    match format {
        "email" => email_regex().is_match(text),
        "uri" => uri_regex().is_match(text),
        "date" => {
            date_regex().is_match(text)
                && chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").is_ok()
        }
        "date-time" => {
            if !date_time_regex().is_match(text) {
                return false;
            }
            let mut normalized: Vec<char> = text.chars().collect();
            if normalized.get(10) == Some(&' ') {
                normalized[10] = 'T';
            }
            if let Some(last) = normalized.last_mut()
                && *last == 'z'
            {
                *last = 'Z';
            }
            let normalized: String = normalized.into_iter().collect();
            chrono::DateTime::parse_from_rfc3339(&normalized).is_ok()
        }
        _ => true,
    }
}

fn coerce_string(field: &FormField, text: &str) -> (Option<Value>, String) {
    let length = text.chars().count() as u64;
    if let Some(minimum) = field.spec.get("minLength").and_then(Value::as_u64)
        && length < minimum
    {
        return (None, format!("must be at least {minimum} characters"));
    }
    if let Some(maximum) = field.spec.get("maxLength").and_then(Value::as_u64)
        && length > maximum
    {
        return (None, format!("must be at most {maximum} characters"));
    }
    if let Some(format) = field.spec.get("format").and_then(Value::as_str)
        && !format.trim().is_empty()
        && !valid_format(format, text)
    {
        return (None, format!("'{text}' is not a valid {format}"));
    }
    (Some(Value::String(text.to_owned())), String::new())
}

fn coerce_boolean(_field: &FormField, text: &str) -> (Option<Value>, String) {
    match text.trim().to_lowercase().as_str() {
        "yes" | "y" | "true" | "t" | "1" | "on" => (Some(Value::Bool(true)), String::new()),
        "no" | "n" | "false" | "f" | "0" | "off" => (Some(Value::Bool(false)), String::new()),
        _ => (None, format!("'{text}' is not yes or no")),
    }
}

fn coerce_enum(field: &FormField, text: &str) -> (Option<Value>, String) {
    let (ok, value) = match_option(field, text);
    if ok {
        (value, String::new())
    } else {
        (
            None,
            format!("'{text}' is not one of: {}", options_error(field)),
        )
    }
}

/// One raw surface answer -> `(present, value, error)`; a blank answer takes the default.
pub fn coerce_answer(field: &FormField, raw: Option<&str>) -> (bool, Option<Value>, String) {
    let blank = raw.is_none_or(|text| text.trim().is_empty());
    if blank {
        if let Some(default) = &field.default {
            return (true, Some(default.clone()), String::new());
        }
        return (
            false,
            None,
            if field.required {
                "this field is required".to_owned()
            } else {
                String::new()
            },
        );
    }
    let text = raw.unwrap_or_default().trim();
    let (value, error) = match field.kind {
        FieldKind::Multi => coerce_multi(field, raw.unwrap_or_default()),
        FieldKind::String => coerce_string(field, text),
        FieldKind::Number | FieldKind::Integer => coerce_number(field, text),
        FieldKind::Boolean => coerce_boolean(field, text),
        FieldKind::Enum => coerce_enum(field, text),
    };
    if error.is_empty() {
        (true, value, error)
    } else {
        (false, None, error)
    }
}

fn unsubmitted_action(outcome: &str) -> ElicitationAction {
    match outcome {
        "timed_out" | "cancelled" => ElicitationAction::Cancel,
        "undelivered" => ElicitationAction::Decline,
        _ => ElicitationAction::Cancel,
    }
}

async fn ask_consent_async(header: &str, prompt: &dyn ClarifyPrompt) -> FormOutcome {
    let question = ClarifyQuestion {
        qid: "q0".to_owned(),
        question: bounded_clean(header, MAX_QUESTION_CHARS),
        choices: Some(vec!["Yes".to_owned(), "No".to_owned()]),
        choices_offered: Some(vec!["Yes".to_owned(), "No".to_owned()]),
        multi_select: false,
    };
    let reply = prompt.ask(&[question]).await;
    let outcome = if reply.outcome.trim().is_empty() {
        "submitted"
    } else {
        reply.outcome.trim()
    };
    if outcome != "submitted" {
        return FormOutcome::simple(unsubmitted_action(outcome));
    }
    let answer = reply
        .answers
        .get("q0")
        .and_then(|value| value.as_deref())
        .unwrap_or("");
    let yes = matches!(
        answer.trim().to_lowercase().as_str(),
        "yes" | "y" | "true" | "t" | "1" | "on"
    );
    if yes {
        FormOutcome::accept(Map::new())
    } else {
        FormOutcome::simple(ElicitationAction::Decline)
    }
}

async fn ask_batch(
    prompt: &dyn ClarifyPrompt,
    batch: &[FormField],
    header: &str,
    errors: &HashMap<String, String>,
) -> (Option<ElicitationAction>, HashMap<String, Option<String>>) {
    let questions: Vec<ClarifyQuestion> = batch
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let field_header = if index == 0 { header } else { "" };
            question_for(
                field,
                format!("q{index}"),
                field_header,
                errors.get(&field.name).map(String::as_str).unwrap_or(""),
            )
        })
        .collect();
    let reply: ClarifyReply = prompt.ask(&questions).await;
    let outcome = if reply.outcome.trim().is_empty() {
        "submitted"
    } else {
        reply.outcome.trim()
    };
    if outcome != "submitted" {
        return (Some(unsubmitted_action(outcome)), HashMap::new());
    }
    let answers = batch
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let raw = reply.answers.get(&format!("q{index}")).cloned().flatten();
            (field.name.clone(), raw)
        })
        .collect();
    (None, answers)
}

async fn collect_fields(
    prompt: &dyn ClarifyPrompt,
    fields: &[FormField],
    header: &str,
) -> FormOutcome {
    let mut content = Map::new();
    let mut answered_any = false;
    for chunk in fields.chunks(MAX_QUESTIONS) {
        let mut pending: Vec<FormField> = chunk.to_vec();
        let mut errors: HashMap<String, String> = HashMap::new();
        for attempt in 0..=MAX_REASKS {
            if pending.is_empty() {
                break;
            }
            let batch_header = if errors.is_empty() { header } else { "" };
            let (stop, raw) = ask_batch(prompt, &pending, batch_header, &errors).await;
            if let Some(action) = stop {
                return FormOutcome::simple(action);
            }
            errors.clear();
            for field in &pending {
                let value = raw.get(&field.name).cloned().flatten();
                if value.as_deref().is_some_and(|text| !text.trim().is_empty()) {
                    answered_any = true;
                }
                let (present, coerced, error) = coerce_answer(field, value.as_deref());
                if !error.is_empty() {
                    errors.insert(field.name.clone(), error);
                } else if present && let Some(coerced) = coerced {
                    content.insert(field.name.clone(), coerced);
                }
            }
            pending.retain(|field| errors.contains_key(&field.name));
            if pending.is_empty() {
                break;
            }
            if attempt == MAX_REASKS {
                return FormOutcome::simple(ElicitationAction::Decline);
            }
        }
        if !pending.is_empty() {
            return FormOutcome::simple(ElicitationAction::Decline);
        }
    }
    if !answered_any && content.is_empty() {
        FormOutcome::simple(ElicitationAction::Decline)
    } else {
        FormOutcome::accept(content)
    }
}

/// Ask the user for `schema`'s fields through `prompt`; returns accept + validated content,
/// decline, or cancel. A schema without fields is a yes/no consent question.
pub async fn ask_form(
    prompt: &dyn ClarifyPrompt,
    server_name: &str,
    message: &str,
    schema: &Value,
) -> FormOutcome {
    let fields = parse_form(schema);
    let header = format!(
        "{} asks: {}",
        bounded_clean(server_name, 80),
        bounded_clean(message, MAX_FIELD_CHARS)
    );
    if fields.is_empty() {
        return ask_consent_async(&header, prompt).await;
    }
    collect_fields(prompt, &fields, &header).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clarify::ClarifyReply;
    use async_trait::async_trait;
    use std::sync::Mutex;

    struct ScriptedPrompt {
        replies: Mutex<std::collections::VecDeque<ClarifyReply>>,
        asked: Mutex<Vec<Vec<ClarifyQuestion>>>,
    }

    impl ScriptedPrompt {
        fn new(replies: Vec<ClarifyReply>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                asked: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ClarifyPrompt for ScriptedPrompt {
        async fn ask(&self, questions: &[ClarifyQuestion]) -> ClarifyReply {
            self.asked.lock().unwrap().push(questions.to_vec());
            self.replies.lock().unwrap().pop_front().unwrap_or_default()
        }
    }

    fn submitted(answers: &[(&str, Option<&str>)]) -> ClarifyReply {
        ClarifyReply {
            answers: answers
                .iter()
                .map(|(qid, answer)| ((*qid).to_owned(), answer.map(str::to_owned)))
                .collect(),
            outcome: "submitted".to_owned(),
            notice: None,
        }
    }

    #[test]
    fn form_answers_are_coerced_to_schema_types_and_reasked() {
        let schema = json!({
            "type": "object",
            "properties": {
                "language": {"type": "string", "enum": ["python", "rust", "go"]},
                "private": {"type": "boolean"},
                "project_name": {"type": "string", "title": "Project name", "minLength": 2},
                "seats": {"type": "integer", "minimum": 1}
            },
            "required": ["language", "project_name"]
        });
        let prompt = ScriptedPrompt::new(vec![
            submitted(&[
                ("q0", Some("A")),
                ("q1", Some("many")),
                ("q2", Some("hermes-demo")),
                ("q3", Some("Yes")),
            ]),
            submitted(&[("q0", Some("rust")), ("q1", Some("Yes")), ("q2", Some("3"))]),
        ]);
        let outcome = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(ask_form(
                &prompt,
                "formprobe",
                "Set up the new project",
                &schema,
            ));
        assert_eq!(outcome.action, ElicitationAction::Accept);
        let content = outcome.content.unwrap();
        assert_eq!(content["project_name"], json!("hermes-demo"));
        assert_eq!(content["language"], json!("rust"));
        assert_eq!(content["private"], json!(true));
        assert_eq!(content["seats"], json!(3));
        let asked = prompt.asked.lock().unwrap();
        assert_eq!(
            asked[0][0].choices,
            Some(vec![
                "python".to_owned(),
                "rust".to_owned(),
                "go".to_owned()
            ])
        );
        assert!(asked[0][0].question.contains("Set up the new project"));
        assert!(asked[1].len() == 3);
        assert!(asked[1][0].question.contains("not one of"));
        assert!(asked[1][1].question.contains("not yes or no"));
        assert!(asked[1][2].question.contains("not a number"));
    }

    #[test]
    fn invalid_and_blank_answers_decline() {
        let schema = json!({
            "type": "object",
            "properties": {"x": {"type": "number"}},
            "required": ["x"]
        });
        let field = parse_form(&schema).remove(0);
        for bad in ["inf", "NaN", "1e999"] {
            let (present, _, error) = coerce_answer(&field, Some(bad));
            assert!(!present && !error.is_empty(), "{bad}");
        }
        let enum_field = parse_form(&json!({
            "properties": {"region": {"type": "string", "enum": ["US", "us"]}}
        }))
        .remove(0);
        assert_eq!(
            coerce_answer(&enum_field, Some("us")),
            (true, Some(json!("us")), String::new())
        );
        let (present, _, error) = coerce_answer(&enum_field, Some("Us"));
        assert!(!present && error.contains("US, us"));
        let integer = parse_form(&json!({"properties": {"n": {"type": "integer"}}})).remove(0);
        assert_eq!(
            coerce_answer(&integer, Some("9007199254740993")),
            (true, Some(json!(9007199254740993_i64)), String::new())
        );
        assert_eq!(
            coerce_answer(&integer, Some("1e3")),
            (true, Some(json!(1000)), String::new())
        );
        let uri = parse_form(&json!({
            "properties": {"u": {"type": "string", "format": "uri"}}
        }))
        .remove(0);
        assert!(coerce_answer(&uri, Some("mailto:user@example.com")).0);
        assert!(!coerce_answer(&uri, Some("not a uri")).0);
        let date_time = parse_form(&json!({
            "properties": {"d": {"type": "string", "format": "date-time"}}
        }))
        .remove(0);
        assert!(coerce_answer(&date_time, Some("2026-10-25T09:30:00Z")).0);
        assert!(!coerce_answer(&date_time, Some("2026-10-25T09:30:00")).0);
    }

    #[test]
    fn skipping_every_field_or_cancelling_never_accepts() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let schema = json!({
            "type": "object",
            "properties": {"note": {"type": "string"}}
        });
        let prompt = ScriptedPrompt::new(vec![submitted(&[("q0", None)])]);
        let outcome = runtime.block_on(ask_form(&prompt, "srv", "note?", &schema));
        assert_eq!(outcome.action, ElicitationAction::Decline);
        let cancel = ClarifyReply {
            outcome: "cancelled".to_owned(),
            ..Default::default()
        };
        let prompt = ScriptedPrompt::new(vec![cancel]);
        let outcome = runtime.block_on(ask_form(&prompt, "srv", "note?", &schema));
        assert_eq!(outcome.action, ElicitationAction::Cancel);
    }
}

//! Built-in cron automation blueprint catalog (bounded port of `cron/blueprint_catalog.py`).
//!
//! The dashboard cron UI renders a form schema per automation and instantiates it as an ordinary
//! cron job. This port carries the curated built-in catalog (plugin-contributed blueprints remain
//! a gap), slot validation/defaults, schedule/prompt interpolation and the `prefill` spec.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

#[derive(Clone, Debug)]
pub(super) struct BlueprintSlot {
    pub name: &'static str,
    pub kind: &'static str,
    pub label: &'static str,
    pub default: Option<&'static str>,
    pub options: &'static [&'static str],
    pub optional: bool,
    pub strict: bool,
    pub help: &'static str,
}

#[derive(Clone, Debug)]
pub(super) struct Blueprint {
    pub key: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub category: &'static str,
    pub schedule_template: &'static str,
    pub prompt_template: &'static str,
    pub slots: Vec<BlueprintSlot>,
    pub skills: &'static [&'static str],
    pub tags: &'static [&'static str],
    pub deliver_default: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum BlueprintError {
    Unknown(String),
    Fill(String),
}

const WEEKDAY_PRESETS: [(&str, &str); 3] =
    [("everyday", "*"), ("weekdays", "1-5"), ("weekends", "0,6")];

const DAY_TO_DOW: [(&str, &str); 7] = [
    ("sunday", "0"),
    ("monday", "1"),
    ("tuesday", "2"),
    ("wednesday", "3"),
    ("thursday", "4"),
    ("friday", "5"),
    ("saturday", "6"),
];

fn time_slot(default: &'static str) -> BlueprintSlot {
    BlueprintSlot {
        name: "time",
        kind: "time",
        label: "What time?",
        default: Some(default),
        options: &[],
        optional: false,
        strict: true,
        help: "24h local time, e.g. 08:00",
    }
}

fn deliver_slot() -> BlueprintSlot {
    BlueprintSlot {
        name: "deliver",
        kind: "enum",
        label: "Where to deliver?",
        default: Some("origin"),
        options: &["origin", "local", "telegram", "discord", "email"],
        optional: false,
        strict: false,
        help: "origin = the chat you set this up from (or your configured home channel when created from the dashboard); local = save only, no message; or any connected platform name",
    }
}

fn recurrence_slot(default: &'static str) -> BlueprintSlot {
    BlueprintSlot {
        name: "recurrence",
        kind: "weekdays",
        label: "Repeat on",
        default: Some(default),
        options: &["everyday", "weekdays", "weekends"],
        optional: false,
        strict: true,
        help: "",
    }
}

fn slot(
    name: &'static str,
    kind: &'static str,
    label: &'static str,
    default: &'static str,
    options: &'static [&'static str],
    help: &'static str,
) -> BlueprintSlot {
    BlueprintSlot {
        name,
        kind,
        label,
        default: Some(default),
        options,
        optional: false,
        strict: true,
        help,
    }
}

/// The curated in-repo catalog (upstream `cron.blueprint_catalog.CATALOG`, built-ins only).
pub(super) fn catalog() -> Vec<Blueprint> {
    vec![
        Blueprint {
            key: "morning-brief",
            title: "Morning briefing",
            description: "A short daily briefing: today's calendar, weather, and anything urgent waiting on you.",
            category: "daily",
            schedule_template: "{minute} {hour} * * *",
            prompt_template: "Produce a concise morning briefing for the user: today's calendar events, the local weather, and any urgent items. Read calendar and mail from whatever the user has connected (connected apps such as Gmail, Google Calendar or Outlook, or a set-up mail/calendar skill). Use today's exact local day window; flag overlapping or back-to-back meetings; note prep for meetings that a recent email relates to; list mail that needs a reply or has a deadline today. Suggest actions in the brief, but do not send mail, edit events, or create tasks. Keep it short and scannable. If no calendar or mail source is connected, give a brief good-morning with the date and weather and offer to connect calendar/email.",
            slots: vec![time_slot("08:00"), deliver_slot()],
            skills: &[],
            tags: &["daily", "briefing"],
            deliver_default: "origin",
        },
        Blueprint {
            key: "important-mail",
            title: "Important-mail monitor",
            description: "Check your inbox periodically and ping you ONLY about mail that actually needs attention.",
            category: "email",
            schedule_template: "*/{interval_min} * * * *",
            prompt_template: "Check the user's inbox for new messages since the last run. Surface ONLY mail matching: {criteria}. Score candidates with the urgency classifier and deliver only what clears the bar; if nothing does, respond with [SILENT]. Requires a connected mail source; if none is configured, explain how to connect one and stop.",
            slots: vec![
                slot(
                    "interval_min",
                    "enum",
                    "How often?",
                    "30",
                    &["15", "30", "60"],
                    "minutes between checks",
                ),
                slot(
                    "criteria",
                    "text",
                    "Only notify me if the mail…",
                    "needs a reply today, is from my manager or family, or mentions a deadline",
                    &[],
                    "",
                ),
                deliver_slot(),
            ],
            skills: &["email-inbox-triage"],
            tags: &["email", "monitor"],
            deliver_default: "origin",
        },
        Blueprint {
            key: "weekly-review",
            title: "Weekly review",
            description: "A weekly recap: what got done, what's still open, and what's coming up.",
            category: "weekly",
            schedule_template: "{minute} {hour} * * {dow}",
            prompt_template: "Run the weekly-review-planning skill's procedure for the user: review the completed week and coming 1-2 weeks across connected calendar, tasks, notes, and email; surface commitments, stalled projects, and waiting items; build a capacity-aware plan for next week. Recommendations and drafts only — no mutations without approval. Keep the output in the skill's seven-section shape.",
            slots: vec![
                time_slot("18:00"),
                slot(
                    "day",
                    "enum",
                    "Which day?",
                    "sunday",
                    &["sunday", "monday", "friday", "saturday"],
                    "",
                ),
                deliver_slot(),
            ],
            skills: &["weekly-review-planning"],
            tags: &["weekly", "review"],
            deliver_default: "origin",
        },
        Blueprint {
            key: "workday-start",
            title: "Workday start reminder",
            description: "A weekday nudge with your agenda and top priorities.",
            category: "daily",
            schedule_template: "{minute} {hour} * * 1-5",
            prompt_template: "Give the user a brief weekday start-of-day nudge: today's calendar and the 1-3 highest-priority things to focus on, inferred from recent context and any task tools. Encouraging, short, one message.",
            slots: vec![time_slot("09:00"), deliver_slot()],
            skills: &[],
            tags: &["daily", "focus"],
            deliver_default: "origin",
        },
        Blueprint {
            key: "custom-reminder",
            title: "Custom reminder",
            description: "A recurring reminder in your own words, on your schedule.",
            category: "general",
            schedule_template: "{minute} {hour} * * {dow}",
            prompt_template: "Remind the user: {what}",
            slots: vec![
                slot(
                    "what",
                    "text",
                    "Remind me to…",
                    "take a break and stretch",
                    &[],
                    "",
                ),
                time_slot("14:00"),
                recurrence_slot("everyday"),
                deliver_slot(),
            ],
            skills: &[],
            tags: &["reminder"],
            deliver_default: "origin",
        },
        Blueprint {
            key: "evening-winddown",
            title: "Evening wind-down",
            description: "An end-of-day check-in: tomorrow's calendar at a glance and anything you should prep tonight.",
            category: "daily",
            schedule_template: "{minute} {hour} * * *",
            prompt_template: "Give the user a short evening wind-down: tomorrow's calendar, any early commitments to prep for, and one gentle nudge to wrap up loose ends from today. Keep it calm and brief — one message. If no calendar is connected, just offer a friendly sign-off and the weather for tomorrow.",
            slots: vec![time_slot("21:00"), deliver_slot()],
            skills: &[],
            tags: &["daily", "evening"],
            deliver_default: "origin",
        },
        Blueprint {
            key: "news-digest",
            title: "Topic news digest",
            description: "A recurring digest on a topic you care about — deduped against what was already sent, so only genuinely new items land.",
            category: "general",
            schedule_template: "{minute} {hour} * * {dow}",
            prompt_template: "Search the web for new and noteworthy items about: {topic}. Dedupe against what you sent in previous runs — only include genuinely new developments. Deliver a tight digest of at most {count} bullets, each one line with a link. If nothing new since last run, respond with [SILENT].",
            slots: vec![
                slot("topic", "text", "What topic?", "AI agent tooling", &[], ""),
                slot(
                    "count",
                    "enum",
                    "How many items?",
                    "5",
                    &["3", "5", "8"],
                    "",
                ),
                time_slot("08:00"),
                recurrence_slot("everyday"),
                deliver_slot(),
            ],
            skills: &[],
            tags: &["news", "digest"],
            deliver_default: "origin",
        },
        Blueprint {
            key: "habit-checkin",
            title: "Habit check-in",
            description: "A recurring nudge to keep a habit on track and reflect on whether you did it.",
            category: "general",
            schedule_template: "{minute} {hour} * * {dow}",
            prompt_template: "Nudge the user about their habit: {habit}. Ask whether they did it today, keep it warm and non-judgmental, and offer a one-line word of encouragement. One short message.",
            slots: vec![
                slot(
                    "habit",
                    "text",
                    "Which habit?",
                    "20 minutes of reading",
                    &[],
                    "",
                ),
                time_slot("20:00"),
                recurrence_slot("everyday"),
                deliver_slot(),
            ],
            skills: &[],
            tags: &["habit", "wellbeing"],
            deliver_default: "origin",
        },
    ]
}

fn get_blueprint(key: &str) -> Option<Blueprint> {
    catalog().into_iter().find(|blueprint| blueprint.key == key)
}

fn slot_field(slot: &BlueprintSlot) -> Value {
    json!({
        "name": slot.name,
        "type": slot.kind,
        "label": slot.label,
        "default": slot.default,
        "options": slot.options,
        "optional": slot.optional,
        "strict": slot.strict,
        "help": slot.help,
    })
}

fn escape_command_value(slot: &BlueprintSlot, value: &str) -> String {
    if slot.kind == "text" || value.contains(' ') {
        format!("\"{}\"", value.replace('"', "\\\""))
    } else {
        value.to_owned()
    }
}

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn command_for(blueprint: &Blueprint) -> String {
    let mut parts = vec![format!("/blueprint {}", blueprint.key)];
    for slot in &blueprint.slots {
        let Some(value) = slot.default else {
            continue;
        };
        parts.push(format!(
            "{}={}",
            slot.name,
            escape_command_value(slot, value)
        ));
    }
    parts.join(" ")
}

fn app_url(blueprint: &Blueprint) -> String {
    let mut pairs = Vec::new();
    for slot in &blueprint.slots {
        if let Some(value) = slot.default {
            pairs.push(format!(
                "{}={}",
                percent_encode(slot.name),
                percent_encode(value)
            ));
        }
    }
    let query = if pairs.is_empty() {
        String::new()
    } else {
        format!("?{}", pairs.join("&"))
    };
    format!(
        "hermes://blueprint/{}{}",
        percent_encode(blueprint.key),
        query
    )
}

fn humanize_schedule(blueprint: &Blueprint) -> String {
    let schedule = blueprint.schedule_template;
    if let Some(rest) = schedule.strip_prefix("*/") {
        let every = blueprint
            .slots
            .iter()
            .find(|slot| slot.name == "interval_min")
            .and_then(|slot| slot.default)
            .map(str::to_owned)
            .unwrap_or_else(|| rest.split_whitespace().next().unwrap_or("1").to_owned());
        return format!("every {every} minutes");
    }
    let when = blueprint
        .slots
        .iter()
        .find(|slot| slot.kind == "time")
        .and_then(|slot| slot.default);
    if schedule.contains("* * 1-5") {
        return when
            .map(|time| format!("weekdays at {time}"))
            .unwrap_or_else(|| "every weekday".to_owned());
    }
    if schedule.contains("{dow}") {
        let scope = blueprint
            .slots
            .iter()
            .find(|slot| slot.name == "day" || slot.name == "recurrence")
            .and_then(|slot| slot.default);
        if let (Some(scope), Some(when)) = (scope, when) {
            return format!("{scope} at {when}");
        }
        return when
            .map(|when| format!("at {when}"))
            .unwrap_or_else(|| "on a schedule".to_owned());
    }
    when.map(|when| format!("daily at {when}"))
        .unwrap_or_else(|| "on a schedule".to_owned())
}

fn time_parts(value: &str) -> Result<(String, String), String> {
    let text = value.trim();
    let Some((hour_text, minute_text)) = text.split_once(':') else {
        return Err(format!("invalid time {value:?} — use HH:MM (24h)"));
    };
    let hour: u32 = hour_text
        .parse()
        .map_err(|_| format!("invalid time {value:?} — use HH:MM (24h)"))?;
    let minute: u32 = minute_text
        .parse()
        .map_err(|_| format!("invalid time {value:?} — use HH:MM (24h)"))?;
    if hour > 23 || minute > 59 || minute_text.len() != 2 {
        return Err(format!("invalid time {value:?} — use HH:MM (24h)"));
    }
    Ok((hour.to_string(), minute.to_string()))
}

fn resolve_schedule(
    blueprint: &Blueprint,
    values: &HashMap<String, String>,
) -> Result<String, String> {
    if let Some(schedule) = values.get("schedule").filter(|value| !value.is_empty()) {
        return Ok(schedule.clone());
    }
    let template = blueprint.schedule_template;
    let mut schedule = template.to_owned();
    if template.contains("{minute}") || template.contains("{hour}") {
        let time = values
            .get("time")
            .ok_or_else(|| "a time is required".to_owned())?;
        let (hour, minute) = time_parts(time)?;
        schedule = schedule
            .replace("{hour}", &hour)
            .replace("{minute}", &minute);
    }
    if template.contains("{dow}") {
        let dow = if let Some(recurrence) = values.get("recurrence") {
            WEEKDAY_PRESETS
                .iter()
                .find(|(preset, _)| *preset == recurrence.to_ascii_lowercase())
                .map(|(_, dow)| (*dow).to_owned())
                .ok_or_else(|| {
                    format!(
                        "unknown recurrence {recurrence:?} — one of everyday, weekdays, weekends"
                    )
                })?
        } else if let Some(day) = values.get("day") {
            DAY_TO_DOW
                .iter()
                .find(|(name, _)| *name == day.to_ascii_lowercase())
                .map(|(_, dow)| (*dow).to_owned())
                .ok_or_else(|| format!("unknown day {day:?}"))?
        } else {
            "*".to_owned()
        };
        schedule = schedule.replace("{dow}", &dow);
    }
    if template.contains("{interval_min}") {
        let interval = values
            .get("interval_min")
            .map(|value| value.trim())
            .unwrap_or("");
        if interval.is_empty() || !interval.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(format!(
                "invalid interval {interval:?} — minutes as a positive integer"
            ));
        }
        let parsed: i64 = interval
            .parse()
            .map_err(|_| format!("invalid interval {interval:?}"))?;
        if parsed <= 0 {
            return Err(format!(
                "invalid interval {interval:?} — minutes as a positive integer"
            ));
        }
        schedule = schedule.replace("{interval_min}", interval);
    }
    replace_placeholders(&schedule, values)
        .map_err(|name| format!("schedule template missing value for {{{name}}}"))
}

fn replace_placeholders(
    template: &str,
    values: &HashMap<String, String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            out.push('{');
            rest = after;
            continue;
        };
        let name = &after[..end];
        let Some(value) = values.get(name) else {
            return Err(name.to_owned());
        };
        out.push_str(value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn fill_blueprint(blueprint: &Blueprint, raw_values: &Map<String, Value>) -> Result<Value, String> {
    let known: Vec<&str> = blueprint.slots.iter().map(|slot| slot.name).collect();
    let mut unknown: Vec<&str> = raw_values
        .keys()
        .map(String::as_str)
        .filter(|name| !known.contains(name))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(format!(
            "unknown slot{}: {} — valid: {}",
            if unknown.len() > 1 { "s" } else { "" },
            unknown.join(", "),
            known.join(", ")
        ));
    }
    let mut resolved: HashMap<String, String> = HashMap::new();
    for slot in &blueprint.slots {
        let raw = raw_values.get(slot.name);
        let text = match raw {
            None | Some(Value::Null) => slot.default.map(str::to_owned),
            Some(Value::String(text)) => Some(text.clone()),
            Some(Value::Bool(flag)) => Some(flag.to_string()),
            Some(Value::Number(number)) => Some(number.to_string()),
            Some(other) => Some(other.to_string()),
        };
        let text = text.filter(|text| !text.is_empty());
        let Some(text) = text else {
            if slot.optional {
                continue;
            }
            return Err(format!(
                "missing required value: {} ({})",
                slot.name, slot.label
            ));
        };
        if slot.kind == "enum"
            && slot.strict
            && !slot.options.is_empty()
            && !slot.options.contains(&text.as_str())
        {
            return Err(format!(
                "{}={text:?} not allowed — one of {}",
                slot.name,
                slot.options.join(", ")
            ));
        }
        resolved.insert(slot.name.to_owned(), text);
    }
    let schedule = resolve_schedule(blueprint, &resolved)?;
    let prompt = replace_placeholders(blueprint.prompt_template, &resolved)
        .map_err(|name| format!("blueprint prompt missing value for {{{name}}}"))?;
    let deliver = resolved
        .get("deliver")
        .cloned()
        .unwrap_or_else(|| blueprint.deliver_default.to_owned());
    let mut spec = Map::new();
    spec.insert("prompt".to_owned(), Value::String(prompt));
    spec.insert("schedule".to_owned(), Value::String(schedule));
    spec.insert("name".to_owned(), Value::String(blueprint.title.to_owned()));
    spec.insert("deliver".to_owned(), Value::String(deliver));
    if !blueprint.skills.is_empty() {
        spec.insert(
            "skills".to_owned(),
            Value::Array(
                blueprint
                    .skills
                    .iter()
                    .map(|skill| Value::String((*skill).to_owned()))
                    .collect(),
            ),
        );
    }
    Ok(Value::Object(spec))
}

fn prefill(blueprint: &Blueprint) -> Value {
    fill_blueprint(blueprint, &Map::new()).unwrap_or(Value::Null)
}

/// `GET /api/cron/blueprints` catalog entries (form schema + prefill + command/deeplink).
pub(super) fn catalog_json(deliver_options: Option<&[String]>) -> Vec<Value> {
    catalog()
        .into_iter()
        .map(|blueprint| {
            let fields: Vec<Value> = blueprint
                .slots
                .iter()
                .map(|slot| {
                    let mut field = slot_field(slot);
                    if slot.name == "deliver"
                        && let Some(options) = deliver_options
                        && !options.is_empty()
                    {
                        field["options"] = json!(options);
                    }
                    field
                })
                .collect();
            json!({
                "key": blueprint.key,
                "title": blueprint.title,
                "description": blueprint.description,
                "category": blueprint.category,
                "tags": blueprint.tags,
                "fields": fields,
                "source": "builtin",
                "plugin": null,
                "schedule": blueprint.schedule_template,
                "scheduleHuman": humanize_schedule(&blueprint),
                "command": command_for(&blueprint),
                "appUrl": app_url(&blueprint),
                "prefill": prefill(&blueprint),
            })
        })
        .collect()
}

/// Validate dashboard form values and return the `api_cron_create` argument object.
pub(super) fn instantiate_spec(
    key: &str,
    values: &Map<String, Value>,
) -> Result<Value, BlueprintError> {
    let blueprint = get_blueprint(key).ok_or_else(|| BlueprintError::Unknown(key.to_owned()))?;
    fill_blueprint(&blueprint, values).map_err(BlueprintError::Fill)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_prefill_and_fill_validate_slots() {
        let entries = catalog_json(None);
        assert!(entries.iter().any(|entry| entry["key"] == "morning-brief"));
        let morning = get_blueprint("morning-brief").unwrap();
        let spec = fill_blueprint(&morning, &Map::new()).unwrap();
        assert_eq!(spec["name"], json!("Morning briefing"));
        assert_eq!(spec["schedule"], json!("0 8 * * *"));
        assert_eq!(spec["deliver"], json!("origin"));
        assert!(!spec["prompt"].as_str().unwrap().contains("{"));

        let mut values = Map::new();
        values.insert("time".to_owned(), json!("07:05"));
        let spec = fill_blueprint(&morning, &values).unwrap();
        assert_eq!(spec["schedule"], json!("5 7 * * *"));

        let mut bad = Map::new();
        bad.insert("time".to_owned(), json!("25:00"));
        assert!(fill_blueprint(&morning, &bad).is_err());

        let mut unknown = Map::new();
        unknown.insert("tiem".to_owned(), json!("07:00"));
        assert!(fill_blueprint(&morning, &unknown).is_err());

        let reminder = get_blueprint("custom-reminder").unwrap();
        let spec = fill_blueprint(&reminder, &Map::new()).unwrap();
        assert_eq!(spec["schedule"], json!("0 14 * * *"));
        assert_eq!(
            spec["prompt"],
            json!("Remind the user: take a break and stretch")
        );
    }
}

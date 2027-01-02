//! Model-facing `setup_beat` tool: first-run onboarding cards.
//!
//! Mirrors upstream `tools/setup_beat_tool.py`, `session_rules/onboarding_flow.py`,
//! `session_rules/onboarding_first_tasks.py` and the bounded reminder copy in
//! `agent/onboarding_text.py` at the pinned commit: beats in order
//! (`name`, `theme`, `layout`, `connectors`, `plugins`, `tour`, `build`), the run record and
//! transitions (shown/answered/wrote/timed-out/recorded/skipped/end/done), build-card option
//! validation, unlisted-connector suggestion refusal, card payload shaping and the
//! desktop-only fail-closed gate.
//!
//! The run record is stored as `session_metadata.model_config.onboarding_run` through the
//! tool-facing session metadata writer when the session exists in the profile's SQLite store; a
//! legacy per-session JSON file under `<profile>/onboarding/` remains the fallback for standalone
//! sessions without a DB row. `set_theme`/`manage_connections`/`gui_tour` results auto-advance
//! beats through [`observe_tool_result`] (wired by the dispatcher for onboarding-chat sessions);
//! the name card question is localized from the run's locale and the first-task guidance body
//! lives in `onboarding_guidance`, resolving installed profile/plugin skills and dropping missing
//! ones (falling back to identity when the profile exposes no skills at all). End-of-run
//! install-flag writes (`onboarding.run: false`, `onboarding.seen.profile_build_offered: true`)
//! and sessionless retirement are implemented.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_config::document as doc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::connections::HostedConnectors;
use crate::desktop_ui::{DesktopBackend, NoDesktop};
use crate::onboarding_guidance;
use crate::profile_store;
use crate::skills_tool::PluginSkill;

pub const TOOL: &str = "setup_beat";
pub const BEAT_IDS: [&str; 7] = [
    "name",
    "theme",
    "layout",
    "connectors",
    "plugins",
    "tour",
    "build",
];
pub const BEATS: [&str; 9] = [
    "next",
    "name",
    "theme",
    "layout",
    "connectors",
    "plugins",
    "tour",
    "build",
    "done",
];
pub const PENDING: &str = "pending";
pub const SHOWN: &str = "shown";
pub const DONE: &str = "done";
pub const SKIPPED: &str = "skipped";
pub const PHASE_ONBOARDING: &str = "onboarding";
pub const PHASE_COMPLETE: &str = "complete";
pub const PHASE_SKIPPED: &str = "skipped";
pub const MAX_PLUGINS: usize = 5;
pub const MAX_PICKS: usize = 4;
pub const MAX_LABEL: usize = 32;
pub const FIXED_ID: &str = "hermes";
pub const OWN_ID: &str = "own";
const LAYOUT_OPTIONS: [(&str, &str); 2] = [("sidebar-left", "Basic"), ("terminal-deck", "Elite")];
const TOUR_OPTIONS: [(&str, &str); 3] = [
    ("quick", "Quick tour"),
    ("full", "Show me everything"),
    ("skip", "Skip, let's build something"),
];
const OFFER_FIRST_REMINDER: &str = "Before the card, offer once to look around this computer and suggest what to connect. Only on yes, and only installed apps, developer tools, the OS and the hardware; never personal files, documents, browser data or messages without a specific ask. Then show the card with what you suggest: setup_beat(beat=\"connectors\", suggest=[<connector slugs>]). If they say no, show it with setup_beat(beat=\"connectors\").";

pub fn definition() -> Value {
    json!({
        "name": TOOL,
        "description": "Run the first-run onboarding in this chat. Shows the card for a beat and waits for the user, then returns their answer and what to do next. beat=next shows the next beat. Pass value to record an answer they gave in words, skip to record that they skipped a beat. The build card needs options: your picks from the list its reminder gives. beat=done ends onboarding after the first build is shown and its close card is answered. Nothing here ends it early: a user who wants to stop presses Skip setup.",
        "parameters": {
            "type": "object",
            "required": ["beat"],
            "properties": {
                "beat": {"type": "string", "enum": BEATS},
                "question": {"type": "string", "description": "Your line above the card."},
                "value": {"type": "string", "description": "Record an answer given in words (a name, or an option id). No card."},
                "skip": {"type": "boolean", "description": "They skipped this beat in words. No card."},
                "suggest": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "connectors only: slugs pinned as Suggested."
                },
                "options": {
                    "type": "array",
                    "maxItems": 4,
                    "description": "build only: up to four picks, ids from the list.",
                    "items": {
                        "type": "object",
                        "required": ["id", "label"],
                        "properties": {
                            "id": {"type": "string"},
                            "label": {"type": "string", "maxLength": 32}
                        }
                    }
                }
            }
        }
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Facts {
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default = "default_machine_kind")]
    pub machine_kind: String,
    #[serde(default)]
    pub nvidia_platform: Option<String>,
    #[serde(default = "default_facts_source")]
    pub facts_source: String,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub plugins: Vec<String>,
    #[serde(default = "default_true")]
    pub tours: bool,
}

fn default_machine_kind() -> String {
    "computer".to_owned()
}

fn default_facts_source() -> String {
    "local".to_owned()
}

fn default_true() -> bool {
    true
}

impl Default for Facts {
    fn default() -> Self {
        Self {
            os: "linux".to_owned(),
            arch: String::new(),
            machine_kind: default_machine_kind(),
            nvidia_platform: None,
            facts_source: default_facts_source(),
            locale: None,
            plugins: Vec::new(),
            tours: true,
        }
    }
}

impl Facts {
    pub fn for_this_machine() -> Self {
        let os = if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "windows") {
            "windows"
        } else {
            "linux"
        };
        Self {
            os: os.to_owned(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildOption {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Picks {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub accent: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub layout: Option<String>,
    #[serde(default)]
    pub connected: Vec<String>,
    #[serde(default)]
    pub newly_connected: Vec<String>,
    #[serde(default)]
    pub installed: Vec<String>,
    #[serde(default)]
    pub tour: Option<String>,
    #[serde(default)]
    pub build: Option<String>,
    #[serde(default)]
    pub build_options: Vec<BuildOption>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Waiting {
    pub beat: String,
    #[serde(default)]
    pub tool_call_id: String,
    #[serde(default)]
    pub since: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OnboardingRecord {
    #[serde(default)]
    pub run_id: String,
    pub phase: String,
    pub beats: BTreeMap<String, String>,
    pub waiting: Option<Waiting>,
    pub picks: Picks,
    pub look_around: String,
    pub facts: Facts,
    pub ended_by: Option<String>,
    #[serde(default)]
    pub started_at: f64,
    #[serde(default)]
    pub updated_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessionless: Option<bool>,
}

impl OnboardingRecord {
    pub fn new(facts: Facts, now: f64, run_id: String) -> Self {
        let mut beats = BTreeMap::new();
        for beat in BEAT_IDS {
            beats.insert(beat.to_owned(), PENDING.to_owned());
        }
        let mut record = Self {
            run_id,
            phase: PHASE_ONBOARDING.to_owned(),
            beats,
            waiting: None,
            picks: Picks::default(),
            look_around: "not_offered".to_owned(),
            facts,
            ended_by: None,
            started_at: now,
            updated_at: now,
            sessionless: None,
        };
        record.settle_unfit();
        record
    }

    fn settle_unfit(&mut self) {
        for beat in BEAT_IDS {
            if self.beats.get(beat).map(String::as_str) == Some(PENDING)
                && !beat_when(beat, &self.facts, &self.picks)
            {
                self.beats.insert(beat.to_owned(), SKIPPED.to_owned());
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.phase == PHASE_ONBOARDING
    }

    pub fn next_beat(&self) -> Option<&'static str> {
        BEAT_IDS.iter().copied().find(|beat| {
            matches!(
                self.beats.get(*beat).map(String::as_str),
                Some(PENDING | SHOWN)
            )
        })
    }
}

#[derive(Clone, Debug)]
enum Event {
    Shown {
        beat: String,
        tool_call_id: String,
        options: Option<Value>,
        suggest: Option<Value>,
    },
    Answered {
        beat: String,
        answer: serde_json::Map<String, Value>,
        said: Option<String>,
    },
    Wrote {
        beat: String,
        present: Option<Value>,
    },
    TimedOut {
        beat: String,
        present: Option<Value>,
    },
    Recorded {
        beat: String,
        value: String,
        present: Option<Value>,
    },
    Skipped {
        beat: String,
        present: Option<Value>,
    },
    End {
        outcome: String,
        sessionless: bool,
    },
    Done,
    Applied {
        tool: String,
        args: Value,
        result: Value,
    },
}

struct Step {
    result: Value,
    reminder: String,
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn beat_picks(beat: &str) -> &'static [&'static str] {
    match beat {
        "name" => &["name"],
        "theme" => &["accent", "mode"],
        "layout" => &["layout"],
        "connectors" => &["connected", "newly_connected"],
        "plugins" => &["installed"],
        "tour" => &["tour"],
        "build" => &["build"],
        _ => &[],
    }
}

fn beat_when(beat: &str, facts: &Facts, _picks: &Picks) -> bool {
    match beat {
        "plugins" => !facts.plugins.is_empty(),
        "tour" => facts.tours,
        _ => true,
    }
}

fn beat_value_key(beat: &str) -> Option<&'static str> {
    match beat {
        "name" => Some("name"),
        "theme" => Some("accent"),
        "layout" => Some("layout"),
        "tour" => Some("tour"),
        "build" => Some("build"),
        _ => None,
    }
}

fn beat_after(beat: &str, picks: &Picks) -> String {
    if beat == "tour"
        && let Some(value) = picks.tour.as_deref()
    {
        return format!("tour_{value}");
    }
    if beat == "build"
        && let Some(value) = picks.build.as_deref()
    {
        return format!("build_{value}");
    }
    format!("after_{beat}")
}

fn task_catalog() -> Vec<(&'static str, &'static str)> {
    onboarding_guidance::FIRST_TASKS
        .iter()
        .map(|task| (task.id, task.label))
        .collect()
}

fn eligible_tasks(facts: &Facts, picks: &Picks) -> Vec<(&'static str, &'static str)> {
    onboarding_guidance::eligible_tasks(facts, picks)
        .into_iter()
        .map(|task| (task.id, task.label))
        .collect()
}

fn build_values(facts: &Facts, picks: &Picks) -> Vec<String> {
    let mut values: Vec<String> = picks
        .build_options
        .iter()
        .map(|option| option.id.clone())
        .collect();
    values.push(FIXED_ID.to_owned());
    values.push(OWN_ID.to_owned());
    let _ = facts;
    values
}

fn option_error(
    option: &Value,
    eligible: &HashSet<String>,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let Some(object) = option.as_object() else {
        return Some("each option is {\"id\": ..., \"label\": ...}".to_owned());
    };
    let Some(id) = object.get("id").and_then(Value::as_str) else {
        return Some("each option is {\"id\": ..., \"label\": ...}".to_owned());
    };
    if id == FIXED_ID {
        return Some(format!(
            "{FIXED_ID} is added last by itself; do not pick it"
        ));
    }
    if !eligible.contains(id) {
        return Some(format!("'{id}' is not an eligible id"));
    }
    if !seen.insert(id.to_owned()) {
        return Some(format!("'{id}' is picked twice"));
    }
    let label = object.get("label").and_then(Value::as_str);
    let Some(label) = label else {
        return Some(format!("the label for {id} is empty"));
    };
    if label.trim().is_empty() {
        return Some(format!("the label for {id} is empty"));
    }
    if label.chars().count() > MAX_LABEL {
        return Some(format!(
            "\"{label}\" is {} characters; the limit is {MAX_LABEL}. Shorten it",
            label.chars().count()
        ));
    }
    None
}

fn pick_error(options: Option<&Value>, facts: &Facts, picks: &Picks) -> Option<String> {
    let eligible_rows = eligible_tasks(facts, picks);
    let eligible: Vec<&str> = eligible_rows.iter().map(|(id, _)| *id).collect();
    let eligible_set: HashSet<String> = eligible.iter().map(|id| (*id).to_owned()).collect();
    let mut problems = Vec::new();
    match options {
        Some(Value::Array(items)) if !items.is_empty() => {
            if items.len() > MAX_PICKS {
                problems.push(format!("pick at most {MAX_PICKS}"));
            } else {
                let mut seen = HashSet::new();
                for option in items {
                    if let Some(problem) = option_error(option, &eligible_set, &mut seen) {
                        problems.push(problem);
                    }
                }
            }
        }
        _ => problems.push("options is required".to_owned()),
    }
    if problems.is_empty() {
        return None;
    }
    Some(format!(
        "{}. Call setup_beat(beat=\"build\", options=[{{\"id\": ..., \"label\": ...}}]) with up to {MAX_PICKS} of these ids: {}.",
        problems.join("; "),
        eligible.join(", ")
    ))
}

fn valid_answer(
    beat: &str,
    answer: &serde_json::Map<String, Value>,
    facts: &Facts,
    picks: &Picks,
) -> bool {
    if let Some(label) = answer.get("label")
        && !label.is_string()
    {
        return false;
    }
    let filtered: serde_json::Map<String, Value> = answer
        .iter()
        .filter(|(key, _)| key.as_str() != "label")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if filtered.is_empty() {
        return false;
    }
    let allowed: HashSet<&str> = beat_picks(beat).iter().copied().collect();
    if !filtered.keys().all(|key| allowed.contains(key.as_str())) {
        return false;
    }
    match beat {
        "name" => filtered
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| !name.trim().is_empty()),
        "theme" => filtered
            .values()
            .all(|value| value.is_null() || value.is_string()),
        "layout" => filtered
            .get("layout")
            .and_then(Value::as_str)
            .is_some_and(|value| LAYOUT_OPTIONS.iter().any(|(id, _)| *id == value)),
        "tour" => filtered
            .get("tour")
            .and_then(Value::as_str)
            .is_some_and(|value| TOUR_OPTIONS.iter().any(|(id, _)| *id == value)),
        "build" => filtered
            .get("build")
            .and_then(Value::as_str)
            .is_some_and(|value| {
                build_values(facts, picks)
                    .iter()
                    .any(|candidate| candidate == value)
            }),
        "plugins" => filtered
            .get("installed")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().all(Value::is_string)
                    && items
                        .iter()
                        .filter_map(Value::as_str)
                        .all(|name| facts.plugins.iter().any(|plugin| plugin == name))
            }),
        "connectors" => {
            filtered.contains_key("connected")
                && filtered.values().all(|value| {
                    value
                        .as_array()
                        .is_some_and(|items| items.iter().all(Value::is_string))
                })
        }
        _ => false,
    }
}

fn settle(record: &mut OnboardingRecord, beat: &str, patch: &serde_json::Map<String, Value>) {
    record.beats.insert(beat.to_owned(), DONE.to_owned());
    let allowed = beat_picks(beat);
    match beat {
        "name" => {
            if let Some(name) = patch.get("name") {
                record.picks.name = name.as_str().map(str::to_owned);
            }
        }
        "theme" => {
            if let Some(accent) = patch.get("accent") {
                record.picks.accent = accent.as_str().map(str::to_owned);
            }
            if let Some(mode) = patch.get("mode") {
                record.picks.mode = mode.as_str().map(str::to_owned);
            }
        }
        "layout" => {
            record.picks.layout = patch
                .get("layout")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        "tour" => {
            record.picks.tour = patch.get("tour").and_then(Value::as_str).map(str::to_owned);
        }
        "build" => {
            record.picks.build = patch
                .get("build")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        "connectors" => {
            if let Some(Value::Array(items)) = patch.get("connected") {
                record.picks.connected = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
            }
            if let Some(Value::Array(items)) = patch.get("newly_connected") {
                record.picks.newly_connected = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
            }
        }
        "plugins" => {
            if let Some(Value::Array(items)) = patch.get("installed") {
                record.picks.installed = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
            }
        }
        _ => {}
    }
    let _ = allowed;
}

fn present_values(beat: &str, present: Option<Value>) -> serde_json::Map<String, Value> {
    let allowed = beat_picks(beat);
    let mut out = serde_json::Map::new();
    let Some(Value::Object(map)) = present else {
        return out;
    };
    for (key, value) in map {
        if allowed.contains(&key.as_str()) {
            out.insert(key, value);
        }
    }
    out
}

fn note_present(
    record: &mut OnboardingRecord,
    beat: &str,
    present: Option<Value>,
) -> serde_json::Map<String, Value> {
    let values = present_values(beat, present);
    match beat {
        "connectors" => {
            if let Some(Value::Array(items)) = values.get("connected") {
                record.picks.connected = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
            }
            if let Some(Value::Array(items)) = values.get("newly_connected") {
                record.picks.newly_connected = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
            }
        }
        "plugins" => {
            if let Some(Value::Array(items)) = values.get("installed") {
                record.picks.installed = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
            }
        }
        _ => {}
    }
    values
}

fn next_field(record: &OnboardingRecord) -> &'static str {
    record.next_beat().unwrap_or("done")
}

fn applied_beats(tool: &str, args: &Value, result: &Value) -> Vec<(&'static str, Value)> {
    let mut out = Vec::new();
    if tool == "set_theme" {
        let values = result
            .get("applied")
            .or_else(|| result.get("picked"))
            .and_then(Value::as_object);
        let Some(values) = values else {
            return out;
        };
        let mut theme = serde_json::Map::new();
        for key in ["accent", "mode"] {
            if let Some(value) = values.get(key) {
                theme.insert(key.to_owned(), value.clone());
            }
        }
        if !theme.is_empty() {
            out.push(("theme", Value::Object(theme)));
        }
        if let Some(layout) = values.get("layout") {
            out.push(("layout", json!({"layout": layout})));
        }
        return out;
    }
    if tool == "manage_connections"
        && args.get("action").and_then(Value::as_str) == Some("display")
        && result.get("connected").is_some()
    {
        let connected = result
            .get("connected")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let newly = result
            .get("newly_connected")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        out.push((
            "connectors",
            json!({"connected": connected, "newly_connected": newly}),
        ));
        return out;
    }
    if tool == "gui_tour"
        && args.get("action").and_then(Value::as_str) == Some("start")
        && result.get("error").is_none()
    {
        let preset = args.get("preset").and_then(Value::as_str).unwrap_or("full");
        out.push(("tour", json!({"tour": preset})));
    }
    out
}

/// Whether a general tool's result can settle an onboarding beat
/// (`session_rules/onboarding_flow.py::applies_to`).
pub fn applies_to(tool: &str) -> bool {
    matches!(tool, "set_theme" | "manage_connections" | "gui_tour")
}

/// Settle a beat from a general tool's result (`agent/onboarding_record.py::observe_tool_result`).
/// Returns the result JSON with the next-step reminder appended when a beat settled.
pub fn observe_tool_result(
    profile: &Path,
    session_id: &str,
    tool: &str,
    args: &Value,
    result: &str,
) -> String {
    if !applies_to(tool) || session_id.trim().is_empty() {
        return result.to_owned();
    }
    let Some(mut record) = load_record(profile, session_id) else {
        return result.to_owned();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(result) else {
        return result.to_owned();
    };
    if !parsed.is_object() {
        return result.to_owned();
    }
    let before = serde_json::to_value(&record).unwrap_or(Value::Null);
    let step = apply(
        &mut record,
        Event::Applied {
            tool: tool.to_owned(),
            args: args.clone(),
            result: parsed.clone(),
        },
        now_secs(),
    );
    let after = serde_json::to_value(&record).unwrap_or(Value::Null);
    if after != before {
        let _ = save_record(profile, session_id, &record);
    }
    if step.reminder.is_empty() {
        return result.to_owned();
    }
    let mut output = parsed;
    if let Some(object) = output.as_object_mut() {
        object.insert("reminder".to_owned(), json!(step.reminder));
        output.to_string()
    } else {
        result.to_owned()
    }
}

fn apply(record: &mut OnboardingRecord, event: Event, now: f64) -> Step {
    apply_with(record, event, now, &|name| Some(name.to_owned()))
}

fn apply_with(
    record: &mut OnboardingRecord,
    event: Event,
    now: f64,
    resolve_skill: &dyn Fn(&str) -> Option<String>,
) -> Step {
    let original = serde_json::to_value(&*record).unwrap_or(Value::Null);
    if !record.is_active() {
        let result = match event {
            Event::Done if record.phase == PHASE_COMPLETE => {
                return Step {
                    result: json!({"completed": true}),
                    reminder: reminder_with("complete", record, resolve_skill),
                };
            }
            Event::End { sessionless, .. } => {
                if sessionless {
                    record.sessionless = Some(true);
                }
                json!({"skipped_all": true})
            }
            Event::Applied { .. } => json!({}),
            _ => json!({"error": "Onboarding is over in this chat; it is a normal chat now."}),
        };
        return Step {
            result,
            reminder: String::new(),
        };
    }
    let facts = record.facts.clone();
    let (result, reminder_text) = match event {
        Event::Shown {
            beat,
            tool_call_id,
            options,
            suggest,
        } => {
            if !beat_when(&beat, &facts, &record.picks) {
                record.beats.insert(beat.clone(), SKIPPED.to_owned());
                let next = next_field(record);
                (
                    json!({"beat": beat, "skipped": true, "next": next}),
                    reminder_with("moved_on", record, resolve_skill),
                )
            } else if beat == "build" {
                let reuse = options
                    .as_ref()
                    .is_none_or(|value| value.as_array().is_none_or(Vec::is_empty))
                    && !record.picks.build_options.is_empty();
                if !reuse {
                    if let Some(error) = pick_error(options.as_ref(), &facts, &record.picks) {
                        return Step {
                            result: json!({"error": error}),
                            reminder: String::new(),
                        };
                    }
                    if let Some(Value::Array(items)) = options.as_ref() {
                        record.picks.build_options = items
                            .iter()
                            .filter_map(|item| {
                                let id = item.get("id")?.as_str()?.to_owned();
                                let label = item.get("label")?.as_str()?.trim().to_owned();
                                Some(BuildOption { id, label })
                            })
                            .collect();
                    }
                }
                shown_mark(record, &beat, &tool_call_id, now);
                (json!({}), String::new())
            } else if beat == "connectors" && record.look_around == "not_offered" {
                record.look_around = "offered".to_owned();
                let has_suggestions =
                    suggest
                        .as_ref()
                        .and_then(Value::as_array)
                        .is_some_and(|items| {
                            items.iter().any(|item| {
                                item.as_str().is_some_and(|text| !text.trim().is_empty())
                            })
                        });
                if !has_suggestions {
                    (
                        json!({"error": "offer first"}),
                        reminder_with("offer_first", record, resolve_skill),
                    )
                } else {
                    shown_mark(record, &beat, &tool_call_id, now);
                    (json!({}), String::new())
                }
            } else {
                shown_mark(record, &beat, &tool_call_id, now);
                (json!({}), String::new())
            }
        }
        Event::Answered { beat, answer, said } => {
            record.waiting = None;
            if !valid_answer(&beat, &answer, &facts, &record.picks) {
                (
                    json!({
                        "beat": beat,
                        "error": format!("The card sent an answer this beat does not accept. Bring it back with setup_beat(beat=\"{beat}\")."),
                    }),
                    String::new(),
                )
            } else {
                let filtered: serde_json::Map<String, Value> = answer
                    .iter()
                    .filter(|(key, _)| key.as_str() != "label")
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                settle(record, &beat, &filtered);
                let next = next_field(record);
                let mut result = serde_json::Map::new();
                result.insert("beat".to_owned(), json!(beat));
                result.insert("answer".to_owned(), Value::Object(filtered));
                if let Some(said) = said
                    && !said.is_empty()
                {
                    result.insert("said".to_owned(), json!(said));
                }
                result.insert("next".to_owned(), json!(next));
                (
                    Value::Object(result),
                    reminder_with(&beat_after(&beat, &record.picks), record, resolve_skill),
                )
            }
        }
        Event::Wrote { beat, present } => {
            record.waiting = None;
            let values = note_present(record, &beat, present);
            let mut result = serde_json::Map::new();
            result.insert("beat".to_owned(), json!(beat));
            result.insert("wrote_instead".to_owned(), json!(true));
            for (key, value) in values {
                result.insert(key, value);
            }
            (
                Value::Object(result),
                reminder_with("wrote", record, resolve_skill),
            )
        }
        Event::TimedOut { beat, present } => {
            record.waiting = None;
            let values = note_present(record, &beat, present);
            let mut result = serde_json::Map::new();
            result.insert("beat".to_owned(), json!(beat));
            result.insert("timed_out".to_owned(), json!(true));
            for (key, value) in values {
                result.insert(key, value);
            }
            (
                Value::Object(result),
                reminder_with("timed_out", record, resolve_skill),
            )
        }
        Event::Recorded {
            beat,
            value,
            present,
        } => {
            if matches!(beat.as_str(), "theme" | "layout") {
                (
                    json!({
                        "error": format!("Apply the {beat} with set_theme; its result settles this beat."),
                        "next": next_field(record),
                    }),
                    String::new(),
                )
            } else {
                let accepted = match beat.as_str() {
                    "layout" => Some(
                        LAYOUT_OPTIONS
                            .iter()
                            .map(|(id, _)| (*id).to_owned())
                            .collect::<Vec<_>>(),
                    ),
                    "tour" => Some(
                        TOUR_OPTIONS
                            .iter()
                            .map(|(id, _)| (*id).to_owned())
                            .collect::<Vec<_>>(),
                    ),
                    "build" => Some(build_values(&facts, &record.picks)),
                    _ => None,
                };
                if let Some(accepted) = accepted
                    && !accepted.iter().any(|candidate| candidate == &value)
                {
                    return Step {
                        result: json!({
                            "error": format!("value for {beat} must be one of: {}.", accepted.join(", ")),
                            "next": next_field(record),
                        }),
                        reminder: String::new(),
                    };
                }
                record.beats.insert(beat.clone(), DONE.to_owned());
                if let Some(key) = beat_value_key(&beat) {
                    match key {
                        "name" => record.picks.name = Some(value.clone()),
                        "accent" => record.picks.accent = Some(value.clone()),
                        "layout" => record.picks.layout = Some(value.clone()),
                        "tour" => record.picks.tour = Some(value.clone()),
                        "build" => record.picks.build = Some(value.clone()),
                        _ => {}
                    }
                }
                let present = note_present(record, &beat, present);
                let mut result = serde_json::Map::new();
                result.insert("recorded".to_owned(), json!(beat));
                for (key, value) in present {
                    result.insert(key, value);
                }
                result.insert("next".to_owned(), json!(next_field(record)));
                (
                    Value::Object(result),
                    reminder_with(&beat_after(&beat, &record.picks), record, resolve_skill),
                )
            }
        }
        Event::Skipped { beat, present } => {
            record.beats.insert(beat.clone(), SKIPPED.to_owned());
            let present = note_present(record, &beat, present);
            let mut result = serde_json::Map::new();
            result.insert("recorded".to_owned(), json!(beat));
            result.insert("skipped".to_owned(), json!(true));
            for (key, value) in present {
                result.insert(key, value);
            }
            result.insert("next".to_owned(), json!(next_field(record)));
            (
                Value::Object(result),
                reminder_with("moved_on", record, resolve_skill),
            )
        }
        Event::End {
            outcome,
            sessionless,
        } => {
            record.phase = PHASE_SKIPPED.to_owned();
            record.ended_by = Some(outcome);
            record.waiting = None;
            if sessionless {
                record.sessionless = Some(true);
            }
            for beat in BEAT_IDS {
                if record.beats.get(beat).map(String::as_str) != Some(DONE) {
                    record.beats.insert(beat.to_owned(), SKIPPED.to_owned());
                }
            }
            (
                json!({"skipped_all": true}),
                reminder_with("skip_all", record, resolve_skill),
            )
        }
        Event::Applied { tool, args, result } => {
            let mut settled = String::new();
            let mut repeated = String::new();
            for (beat, patch) in applied_beats(&tool, &args, &result) {
                let state = record.beats.get(beat).map(String::as_str);
                if state != Some(DONE) {
                    settled = beat.to_owned();
                } else if matches!(beat, "theme" | "layout") {
                    repeated = beat.to_owned();
                }
                if let Some(object) = patch.as_object() {
                    settle(record, beat, object);
                }
                if record
                    .waiting
                    .as_ref()
                    .is_some_and(|waiting| waiting.beat == beat)
                {
                    record.waiting = None;
                }
            }
            let key = if !settled.is_empty() {
                format!("after_{settled}")
            } else if !repeated.is_empty() {
                format!("already_{repeated}")
            } else {
                String::new()
            };
            (json!({}), reminder_with(&key, record, resolve_skill))
        }
        Event::Done => {
            if record.beats.get("build").map(String::as_str) == Some(PENDING) {
                (
                    json!({
                        "error": "Onboarding ends after the first build is shown and its close card is answered. If they want to stop, tell them about the Skip setup button.",
                        "next": next_field(record),
                    }),
                    String::new(),
                )
            } else {
                record.beats.insert("build".to_owned(), DONE.to_owned());
                (json!({}), reminder_with("complete", record, resolve_skill))
            }
        }
    };
    let mut result = result;
    let mut reminder_text = reminder_text;
    if record.is_active() && record.beats.get("build").map(String::as_str) == Some(DONE) {
        record.phase = PHASE_COMPLETE.to_owned();
        record.ended_by = Some("done".to_owned());
        record.waiting = None;
        if let Some(object) = result.as_object_mut() {
            object.insert("completed".to_owned(), json!(true));
        } else {
            result = json!({"completed": true});
        }
        if reminder_text.is_empty() {
            reminder_text = reminder_with("complete", record, resolve_skill);
        }
    }
    let updated = serde_json::to_value(&*record).unwrap_or(Value::Null);
    if updated != original {
        record.updated_at = now;
    }
    Step {
        result,
        reminder: reminder_text,
    }
}

fn shown_mark(record: &mut OnboardingRecord, beat: &str, tool_call_id: &str, now: f64) {
    if let Some(position) = BEAT_IDS.iter().position(|candidate| *candidate == beat) {
        for earlier in &BEAT_IDS[..position] {
            if record.beats.get(*earlier).map(String::as_str) == Some(SHOWN) {
                record.beats.insert((*earlier).to_owned(), DONE.to_owned());
            }
        }
    }
    if record.beats.get(beat).map(String::as_str) != Some(DONE) {
        record.beats.insert(beat.to_owned(), SHOWN.to_owned());
    }
    record.waiting = Some(Waiting {
        beat: beat.to_owned(),
        tool_call_id: tool_call_id.to_owned(),
        since: now,
    });
}

fn names(values: &[String]) -> String {
    if values.is_empty() {
        "none".to_owned()
    } else {
        values.join(", ")
    }
}

fn build_menu(record: &OnboardingRecord) -> String {
    let rows = eligible_tasks(&record.facts, &record.picks);
    let listed: Vec<String> = rows
        .iter()
        .map(|(id, label)| format!("- {id} ({label})"))
        .collect();
    format!(
        "For the build card, pick up to {MAX_PICKS} of these that fit what you learned about them and call setup_beat(beat=\"build\", options=[{{\"id\": ..., \"label\": ...}}]). Ids only from this list. \"Explain how Hermes works\" is added last by itself.\n{}",
        listed.join("\n")
    )
}

fn next_reminder(record: &OnboardingRecord) -> String {
    match record.next_beat() {
        None => "Every beat is settled; after the build is shown and its close card answered, call setup_beat(beat=\"done\").".to_owned(),
        Some("build") => format!(
            "Next: setup_beat(beat=\"next\") shows the build card. {}",
            build_menu(record)
        ),
        Some(beat) => format!("Next: setup_beat(beat=\"next\") shows the {beat} card."),
    }
}

fn reminder_with(
    key: &str,
    record: &OnboardingRecord,
    resolve_skill: &dyn Fn(&str) -> Option<String>,
) -> String {
    if key.is_empty() {
        return String::new();
    }
    let next = next_reminder(record);
    match key {
        "wrote" => {
            let beat = record
                .waiting
                .as_ref()
                .map(|waiting| waiting.beat.as_str())
                .or_else(|| record.next_beat())
                .unwrap_or("build");
            let mut text = format!("The {beat} card closed unanswered: they wrote a message instead. It comes next as their own turn; write nothing until it does.");
            if matches!(beat, "theme" | "layout")
                && let Some(typed) = onboarding_guidance::typed_answer(beat)
            {
                text.push_str(&format!(
                    " If it asks what you think or which one fits, pick the {beat} yourself: look around first if they asked, then say your pick and why in one line and apply it ({typed})."
                ));
            }
            text
        }
        "timed_out" => {
            let beat = record
                .waiting
                .as_ref()
                .map(|waiting| waiting.beat.as_str())
                .or_else(|| record.next_beat())
                .unwrap_or("build");
            format!("The {beat} card closed without an answer. If a message from them comes next, answer it first. Otherwise say one short line that they can pick up whenever they are back, then stop. When they return, bring it back with setup_beat(beat=\"{beat}\").")
        }
        "after_name" => format!(
            "They go by {}. Greet them by name in a few words. {next}",
            record.picks.name.as_deref().unwrap_or("them")
        ),
        "after_theme" => format!(
            "Accent {} is on, already applied. Do not call set_theme for it again. React in three words or fewer. {next}",
            record.picks.accent.as_deref().unwrap_or("Nous blue")
        ),
        "after_layout" => {
            let label = match record.picks.layout.as_deref() {
                Some("sidebar-left") => "Basic",
                Some("terminal-deck") => "Elite",
                other => other.unwrap_or(""),
            };
            format!("Layout {label} is on, already applied. Do not call set_theme for it again. {next}")
        }
        "offer_first" => format!("The connectors card is not shown yet. {OFFER_FIRST_REMINDER}"),
        "after_connectors" => {
            let again = if record.picks.connected.is_empty() {
                ""
            } else {
                " These are already connected; do not connect them again."
            };
            format!(
                "Connected: {}; newly connected: {}.{again} {next}",
                names(&record.picks.connected),
                names(&record.picks.newly_connected)
            )
        }
        "after_plugins" => {
            let again = if record.picks.installed.is_empty() {
                ""
            } else {
                " They are already installed; do not install them again."
            };
            format!("Installed plugins: {}.{again} {next}", names(&record.picks.installed))
        }
        "after_tour" => format!("The tour is already running; do not start it again. {next}"),
        "after_build" => next,
        "tour_quick" => format!(
            "Say \"Here's where things live.\" Then, in this same turn, call tool_call {{\"calls\":[{{\"name\":\"gui_tour\",\"arguments\":{{\"action\":\"start\",\"preset\":\"quick\"}}}}]}} and then show the build card: it waits under the tour. Never bring the tour up again. {}",
            build_menu(record)
        ),
        "tour_full" => format!(
            "Say \"Here's where things live.\" Then, in this same turn, call tool_call {{\"calls\":[{{\"name\":\"gui_tour\",\"arguments\":{{\"action\":\"start\",\"preset\":\"full\"}}}}]}} and then show the build card: it waits under the tour. Never bring the tour up again. {}",
            build_menu(record)
        ),
        "tour_skip" => format!(
            "No tour. In this same turn, show the build card. {}",
            build_menu(record)
        ),
        "moved_on" => format!(
            "That beat is skipped; take its default and do not ask it again. {next}"
        ),
        "skip_all" => "They ended setup. In one line, say they can ask you anything any time, then stop guiding. The onboarding rules no longer apply; this is a normal chat.".to_owned(),
        "complete" => "Onboarding is complete. Its rules no longer apply; this is a normal chat. Close in one short line: whenever they are stuck, they can just ask.".to_owned(),
        other if other.starts_with("build_") => {
            let option = other.trim_start_matches("build_");
            let label = record
                .picks
                .build_options
                .iter()
                .find(|option_row| option_row.id == option)
                .map(|option_row| option_row.label.clone())
                .unwrap_or_default();
            onboarding_guidance::build_guidance(
                option,
                &record.facts,
                resolve_skill,
                &label,
            )
        }
        other if other.starts_with("already_") => {
            let beat = other.trim_start_matches("already_");
            format!("The {beat} was already set by the card or an earlier call. Do not apply it again unless they ask for a change. {next}")
        }
        _ => next,
    }
}

fn default_question(beat: &str) -> &'static str {
    match beat {
        "name" => "What should I call you?",
        "theme" => "Pick a colour.",
        "layout" => "Which layout?",
        "connectors" => "Which apps should I work with?",
        "plugins" => "Want any of these?",
        "tour" => "Want a look around first?",
        "build" => "Know what you'd like me to make?",
        _ => "",
    }
}

/// A locale (`zh-hant`, `de-DE`, `zh_TW`) as the desktop language it reads in; English when none
/// fits (`agent/onboarding_text.py::ui_language`).
pub fn ui_language(locale: Option<&str>) -> &'static str {
    let locale = locale
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .replace('_', "-");
    let mut tags = locale.split('-');
    let first = tags.next().unwrap_or("");
    if first == "zh" {
        let traditional = tags.any(|tag| matches!(tag, "hant" | "tw" | "hk" | "mo"));
        return if traditional { "zh-hant" } else { "zh" };
    }
    match first {
        "ar" => "ar",
        "de" => "de",
        "es" => "es",
        "fr" => "fr",
        "ja" => "ja",
        "ru" => "ru",
        "en" => "en",
        _ => "en",
    }
}

/// The card's own question; the name card asks in the user's language
/// (`agent/onboarding_text.py::question`).
pub fn question(beat: &str, locale: Option<&str>) -> &'static str {
    if beat == "name" {
        return match ui_language(locale) {
            "ar" => "بماذا أناديك؟",
            "de" => "Wie darf ich Sie nennen?",
            "es" => "¿Cómo quieres que te llame?",
            "fr" => "Comment dois-je vous appeler ?",
            "ja" => "なんとお呼びすればいいですか？",
            "ru" => "Как к вам обращаться?",
            "zh" => "我该怎么称呼你？",
            "zh-hant" => "我該怎麼稱呼你？",
            _ => default_question("name"),
        };
    }
    default_question(beat)
}

fn card_for(record: &OnboardingRecord, beat: &str, args: &Value) -> Value {
    match beat {
        "theme" => json!({"picker": "accent"}),
        "layout" => {
            json!({"options": LAYOUT_OPTIONS.iter().map(|(id, label)| json!({"id": id, "label": label})).collect::<Vec<_>>()})
        }
        "connectors" => {
            let suggested: Vec<String> = args
                .get("suggest")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|slug| !slug.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            json!({"suggested": suggested})
        }
        "plugins" => json!({
            "plugins": record
                .facts
                .plugins
                .iter()
                .take(MAX_PLUGINS)
                .cloned()
                .collect::<Vec<_>>(),
        }),
        "tour" => {
            json!({"options": TOUR_OPTIONS.iter().map(|(id, label)| json!({"id": id, "label": label})).collect::<Vec<_>>()})
        }
        "build" => {
            let mut options: Vec<Value> = record
                .picks
                .build_options
                .iter()
                .map(|option| json!({"id": option.id, "label": option.label}))
                .collect();
            let fixed_label = task_catalog()
                .iter()
                .find(|(id, _)| *id == FIXED_ID)
                .map(|(_, label)| *label)
                .unwrap_or("Explain how Hermes works");
            options.push(json!({"id": FIXED_ID, "label": fixed_label}));
            json!({"options": options})
        }
        _ => json!({}),
    }
}

fn safe_session(session: &str) -> String {
    let trimmed = session.trim();
    if trimmed.is_empty() {
        return "default".to_owned();
    }
    let mapped: String = trimmed
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    mapped.chars().take(128).collect()
}

fn record_path(profile: &Path, session: &str) -> PathBuf {
    profile
        .join("onboarding")
        .join(format!("session-{}.json", safe_session(session)))
}

/// Create (or replace) a session's onboarding run record, as the gateway does before the
/// onboarding chat starts.
pub fn start_onboarding(
    profile: &Path,
    session_id: &str,
    facts: Facts,
) -> Result<OnboardingRecord, String> {
    let record =
        OnboardingRecord::new(facts, now_secs(), uuid::Uuid::new_v4().simple().to_string());
    save_record(profile, session_id, &record)?;
    let _ = mark_install_running(profile);
    Ok(record)
}

/// The `session_metadata.model_config` key holding the run record.
const MODEL_CONFIG_KEY: &str = "onboarding_run";

fn load_record_exact(profile: &Path, session_id: &str) -> Option<OnboardingRecord> {
    if profile_store::session_metadata_exists(profile, session_id)
        && let Some(value) =
            profile_store::read_session_model_config_value(profile, session_id, MODEL_CONFIG_KEY)
    {
        return serde_json::from_value(value).ok();
    }
    let text = fs::read_to_string(record_path(profile, session_id)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Load a session's onboarding record, reading at the live compression tip when the
/// conversation has rotated (`agent/onboarding_record.py::load` callers resolve the tip).
pub fn load_record(profile: &Path, session_id: &str) -> Option<OnboardingRecord> {
    let tip = profile_store::resolve_session_tip(profile, session_id);
    if tip != session_id
        && let Some(record) = load_record_exact(profile, &tip)
    {
        return Some(record);
    }
    load_record_exact(profile, session_id)
}

/// End a session's onboarding run outside the model (the desktop Skip setup button).
pub fn end_onboarding(profile: &Path, session_id: &str) -> Result<OnboardingRecord, String> {
    let Some(mut record) = load_record(profile, session_id) else {
        return Err("Onboarding is not running in this chat.".to_owned());
    };
    let _ = apply(
        &mut record,
        Event::End {
            outcome: "skipped".to_owned(),
            sessionless: false,
        },
        now_secs(),
    );
    save_record(profile, session_id, &record)?;
    Ok(record)
}

fn save_record(profile: &Path, session_id: &str, record: &OnboardingRecord) -> Result<(), String> {
    let value = serde_json::to_value(record).map_err(|error| error.to_string())?;
    // Writes land at the compression tip so a transition never writes an older copy the
    // conversation no longer reads (`advance_onboarding_run`).
    let target = profile_store::resolve_session_tip(profile, session_id);
    let written =
        profile_store::write_session_model_config_value(profile, &target, MODEL_CONFIG_KEY, &value)
            .map_err(|error| error.to_string())?;
    if !written {
        profile_store::write_private_json(&record_path(profile, session_id), &value)
            .map_err(|error| error.to_string())?;
    }
    if !record.is_active()
        && record.sessionless != Some(true)
        && !has_active_record(profile, Some(session_id))
    {
        let _ = close_install_flag(profile);
    }
    Ok(())
}

fn legacy_record_ids(profile: &Path) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(profile.join("onboarding")) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if let Some(stem) = name
                .strip_prefix("session-")
                .and_then(|rest| rest.strip_suffix(".json"))
            {
                ids.push(stem.to_owned());
            }
        }
    }
    ids
}

/// Session ids carrying an onboarding record, each resolved to its compression tip and
/// deduplicated (upstream `run_tips`); sorted for deterministic checks.
pub fn run_tips(profile: &Path) -> Vec<String> {
    let mut ids = legacy_record_ids(profile);
    ids.extend(profile_store::session_ids_with_model_config_key(
        profile,
        MODEL_CONFIG_KEY,
    ));
    let mut tips: Vec<String> = Vec::new();
    for id in ids {
        let tip = profile_store::resolve_session_tip(profile, &id);
        if !tips.contains(&tip) {
            tips.push(tip);
        }
    }
    tips.sort();
    tips
}

/// Every stored onboarding record (SQLite `session_metadata.model_config` rows and legacy
/// `<profile>/onboarding/session-*.json` files) read at its compression tip, ordered by
/// session id.
pub fn records(profile: &Path) -> Vec<(String, OnboardingRecord)> {
    let mut ids = legacy_record_ids(profile);
    ids.extend(profile_store::session_ids_with_model_config_key(
        profile,
        MODEL_CONFIG_KEY,
    ));
    ids.sort();
    ids.dedup();
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for session_id in ids {
        let tip = profile_store::resolve_session_tip(profile, &session_id);
        if seen.contains(&tip) {
            continue;
        }
        if let Some(record) =
            load_record_exact(profile, &tip).or_else(|| load_record_exact(profile, &session_id))
        {
            seen.push(tip.clone());
            out.push((tip, record));
        }
    }
    out
}

/// The chats whose onboarding run is still in progress (`open_session_ids`).
pub fn open_session_ids(profile: &Path) -> Vec<String> {
    records(profile)
        .into_iter()
        .filter(|(_, record)| record.is_active())
        .map(|(session_id, _)| session_id)
        .collect()
}

fn end_deleted(record: &mut OnboardingRecord, now: f64) {
    let _ = apply(
        record,
        Event::End {
            outcome: "deleted".to_owned(),
            sessionless: false,
        },
        now,
    );
}

fn end_run_copies_deleted(profile: &Path, session_id: &str, source: &OnboardingRecord) {
    let now = now_secs();
    // Each older compression copy is patched on its own row: a tip-routed write would
    // land every copy on the newest one left.
    for sid in profile_store::session_ids_with_model_config_key(profile, MODEL_CONFIG_KEY) {
        if sid == session_id {
            continue;
        }
        let Some(mut record) = load_record_exact(profile, &sid) else {
            continue;
        };
        if record.run_id != source.run_id || !record.is_active() {
            continue;
        }
        end_deleted(&mut record, now);
        if let Ok(value) = serde_json::to_value(&record) {
            let _ = profile_store::write_session_model_config_value(
                profile,
                &sid,
                MODEL_CONFIG_KEY,
                &value,
            );
        }
    }
    let current_file = safe_session(session_id);
    for sid in legacy_record_ids(profile) {
        let path = record_path(profile, &sid);
        if sid == current_file {
            let _ = fs::remove_file(&path);
            continue;
        }
        let Some(mut record) = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<OnboardingRecord>(&text).ok())
        else {
            continue;
        };
        if record.run_id != source.run_id || !record.is_active() {
            continue;
        }
        end_deleted(&mut record, now);
        if let Ok(value) = serde_json::to_value(&record) {
            let _ = profile_store::write_private_json(&path, &value);
        }
    }
}

/// Run a chat deletion and end the onboarding run it held, mirroring
/// `agent/onboarding_record.py::delete_chat`: only deleting the compression tip that
/// holds an active run ends it (`ended_by: "deleted"`) on every older copy; the install
/// flag closes before the delete when this is the last open run and is restored when the
/// delete is refused or fails.
pub fn delete_chat(
    profile: &Path,
    session_id: &str,
    delete: impl FnOnce() -> Result<bool, String>,
) -> Result<bool, String> {
    let ids = [session_id.to_owned()];
    delete_chats_guarded(profile, &ids, delete, |deleted| {
        if *deleted {
            vec![session_id.to_owned()]
        } else {
            Vec::new()
        }
    })
}

/// Typed batch form of [`delete_chat`] for dashboard/bulk routes that keep their own error type.
///
/// `session_ids` are the chats the caller selected; `delete` performs the actual store deletion
/// and `deleted_ids` reports the ids it really removed (a guarded/active chat may be skipped).
/// Only selected chats that are the live compression tip of an active run end `deleted` on every
/// older copy; the install flag closes first when every open run is being deleted and is restored
/// when the delete fails or leaves an open run behind.
pub fn delete_chats_guarded<T, E>(
    profile: &Path,
    session_ids: &[String],
    delete: impl FnOnce() -> Result<T, E>,
    deleted_ids: impl FnOnce(&T) -> Vec<String>,
) -> Result<T, E> {
    let mut unique: Vec<String> = Vec::new();
    for id in session_ids {
        if !unique.iter().any(|existing| existing == id) {
            unique.push(id.clone());
        }
    }
    let mut live_records: Vec<(String, OnboardingRecord)> = Vec::new();
    for id in &unique {
        let record = load_record_exact(profile, id);
        let tip = profile_store::resolve_session_tip(profile, id);
        if let Some(record) = record
            && record.is_active()
            && tip == *id
        {
            live_records.push((id.clone(), record));
        }
    }
    let live_ids: Vec<&str> = live_records.iter().map(|(id, _)| id.as_str()).collect();
    let last = !live_records.is_empty()
        && open_session_ids(profile)
            .iter()
            .all(|open| live_ids.iter().any(|id| id == open));
    if last {
        let _ = close_install_flag(profile);
    }
    match delete() {
        Ok(value) => {
            let deleted = deleted_ids(&value);
            let all_live_deleted = live_records
                .iter()
                .all(|(id, _)| deleted.iter().any(|removed| removed == id));
            if last && !all_live_deleted {
                let _ = mark_install_running(profile);
            }
            for (id, record) in &live_records {
                if deleted.iter().any(|removed| removed == id) {
                    end_run_copies_deleted(profile, id, record);
                }
            }
            Ok(value)
        }
        Err(error) => {
            if last {
                let _ = mark_install_running(profile);
            }
            Err(error)
        }
    }
}

/// End still-present onboarding run records for sessions a sweep deleted (empty-session delete,
/// prune, import replacement). Rows deleted from SQLite carry their record with them; this
/// catches legacy sidecar records and older compression copies that survived.
pub fn end_deleted_sessions(profile: &Path, deleted_ids: &[String]) {
    for id in deleted_ids {
        let Some(record) = load_record_exact(profile, id) else {
            continue;
        };
        if !record.is_active() {
            continue;
        }
        let tip = profile_store::resolve_session_tip(profile, id);
        if tip == *id {
            end_run_copies_deleted(profile, id, &record);
        }
    }
}

/// The newest active onboarding run, if any.
pub fn active_record(profile: &Path) -> Option<(String, OnboardingRecord)> {
    records(profile)
        .into_iter()
        .filter(|(_, record)| record.is_active())
        .max_by(|(left_id, left), (right_id, right)| {
            left.updated_at
                .total_cmp(&right.updated_at)
                .then(left.started_at.total_cmp(&right.started_at))
                .then(left_id.cmp(right_id))
        })
}

fn has_active_record(profile: &Path, except_session: Option<&str>) -> bool {
    records(profile).into_iter().any(|(session_id, record)| {
        record.is_active()
            && !except_session.is_some_and(|except| safe_session(except) == session_id)
    })
}

/// Mark the install mid-onboarding (`onboarding.run: true`) when a conversational run starts.
pub fn mark_install_running(profile: &Path) -> Result<(), String> {
    let source = crate::profile_config::read_config(profile).map_err(|error| error.to_string())?;
    let config = doc::parse_document(&source).unwrap_or_else(|_| json!({}));
    if doc::get_path(&config, "onboarding.run").ok().flatten() == Some(&json!(true)) {
        return Ok(());
    }
    profile_store::edit_config(profile, |source| {
        doc::set_text(source, "onboarding.run", &json!(true), false)
    })
    .map(|_| ())
    .map_err(|error| error.to_string())
}

fn close_install_flag(profile: &Path) -> Result<(), String> {
    let source = crate::profile_config::read_config(profile).map_err(|error| error.to_string())?;
    let config = doc::parse_document(&source).unwrap_or_else(|_| json!({}));
    let run = doc::get_path(&config, "onboarding.run")
        .ok()
        .flatten()
        .cloned();
    let seen = doc::get_path(&config, "onboarding.seen.profile_build_offered")
        .ok()
        .flatten()
        .cloned();
    if run == Some(json!(false)) && seen == Some(json!(true)) {
        return Ok(());
    }
    profile_store::edit_config(profile, |source| {
        let mut text = doc::set_text(source, "onboarding.run", &json!(false), false)?;
        text = doc::set_text(
            &text,
            "onboarding.seen.profile_build_offered",
            &json!(true),
            false,
        )?;
        Ok(text)
    })
    .map(|_| ())
    .map_err(|error| error.to_string())
}

/// Retire every conversational run record as sessionless (`onboarding_run.py::
/// retire_conversational_runs`): active runs end with `ended_by: "replaced"` and `sessionless`
/// is stamped on the record, leaving the install flag to sessionless setup. Returns the ids of
/// the runs that were active.
pub fn retire_conversational_runs(profile: &Path) -> Vec<String> {
    let now = now_secs();
    let mut retired = Vec::new();
    for (session_id, mut record) in records(profile) {
        if record.sessionless == Some(true) {
            continue;
        }
        let was_active = record.is_active();
        if was_active {
            let _ = apply(
                &mut record,
                Event::End {
                    outcome: "replaced".to_owned(),
                    sessionless: true,
                },
                now,
            );
            retired.push(session_id.clone());
        } else {
            record.sessionless = Some(true);
        }
        let _ = save_record(profile, &session_id, &record);
    }
    retired
}

fn default_session_id() -> String {
    std::env::var("HERMES_SESSION_ID")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("HERMES_UI_SESSION_ID")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| "default".to_owned())
}

#[derive(Clone)]
pub struct SetupBeatTool {
    pub profile: PathBuf,
    pub backend: Arc<dyn DesktopBackend>,
    pub hosted: Arc<dyn HostedConnectors>,
    pub session_id: String,
    pub plugin_skills: Vec<PluginSkill>,
}

impl SetupBeatTool {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            backend: Arc::new(NoDesktop),
            hosted: Arc::new(crate::connections::NoHostedConnectors),
            session_id: default_session_id(),
            plugin_skills: Vec::new(),
        }
    }

    /// Attach read-only plugin skills registered by the plugin host for skill resolution.
    pub fn with_plugin_skills(&self, skills: Vec<PluginSkill>) -> Self {
        let mut next = self.clone();
        for skill in skills {
            if !next
                .plugin_skills
                .iter()
                .any(|existing| existing.qualified_name == skill.qualified_name)
            {
                next.plugin_skills.push(skill);
            }
        }
        next
    }

    fn skill_index(&self) -> onboarding_guidance::SkillIndex {
        onboarding_guidance::SkillIndex::for_profile(&self.profile, &self.plugin_skills)
    }

    pub fn with_backend(&self, backend: Arc<dyn DesktopBackend>) -> Self {
        Self {
            profile: self.profile.clone(),
            backend,
            hosted: Arc::clone(&self.hosted),
            session_id: self.session_id.clone(),
            plugin_skills: self.plugin_skills.clone(),
        }
    }

    pub fn with_hosted(&self, hosted: Arc<dyn HostedConnectors>) -> Self {
        Self {
            profile: self.profile.clone(),
            backend: Arc::clone(&self.backend),
            hosted,
            session_id: self.session_id.clone(),
            plugin_skills: self.plugin_skills.clone(),
        }
    }

    pub fn with_session_id(&self, session_id: Option<String>) -> Self {
        Self {
            profile: self.profile.clone(),
            backend: Arc::clone(&self.backend),
            hosted: Arc::clone(&self.hosted),
            session_id: session_id
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(default_session_id),
            plugin_skills: self.plugin_skills.clone(),
        }
    }

    pub fn definition(&self) -> Value {
        definition()
    }

    fn present(&self, beat: &str) -> Option<Value> {
        match beat {
            "connectors" => {
                if !self.hosted.available() {
                    return None;
                }
                let slugs = self.hosted.list_connectors().ok()?;
                let mut connected: Vec<String> = slugs
                    .into_iter()
                    .filter(|item| item.get("connected").and_then(Value::as_bool) == Some(true))
                    .filter_map(|item| {
                        item.get("connector")
                            .and_then(Value::as_str)
                            .map(|name| name.to_lowercase())
                    })
                    .collect();
                connected.sort();
                connected.dedup();
                Some(json!({"connected": connected, "newly_connected": []}))
            }
            "plugins" => {
                let (manifests, _) = crate::plugins::discover_plugins(&self.profile);
                let mut installed: Vec<String> = manifests
                    .into_iter()
                    .map(|manifest| manifest.name)
                    .collect();
                installed.sort();
                installed.dedup();
                Some(json!({"installed": installed}))
            }
            _ => None,
        }
    }

    fn suggest_from(&self) -> String {
        if !self.hosted.available() {
            return String::new();
        }
        let Ok(items) = self.hosted.list_connectors() else {
            return String::new();
        };
        let mut slugs: Vec<String> = items
            .iter()
            .filter_map(|item| item.get("connector").and_then(Value::as_str))
            .map(|name| name.to_lowercase())
            .collect();
        slugs.sort();
        slugs.dedup();
        if slugs.is_empty() {
            String::new()
        } else {
            format!(
                " Suggest only connectors from this list, by these slugs: {}.",
                slugs.join(", ")
            )
        }
    }

    fn unlisted_suggestions(&self, args: &Value) -> Option<String> {
        let wanted: Vec<String> = args
            .get("suggest")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|slug| slug.trim().to_lowercase())
                    .filter(|slug| !slug.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if wanted.is_empty() || !self.hosted.available() {
            return None;
        }
        let Ok(items) = self.hosted.list_connectors() else {
            return None;
        };
        let known: HashSet<String> = items
            .iter()
            .filter_map(|item| item.get("connector").and_then(Value::as_str))
            .map(|name| name.to_lowercase())
            .collect();
        let unlisted: Vec<String> = wanted
            .into_iter()
            .filter(|slug| !known.contains(slug))
            .collect();
        if unlisted.is_empty() {
            return None;
        }
        Some(
            json!({
                "error": "not connectors here",
                "reminder": format!(
                    "No card shown: {} cannot be connected here. Do not mention them as connections.{}{} Then call setup_beat(beat=\"connectors\", suggest=[...]) again, or without suggest when none fits.",
                    unlisted.join(", "),
                    if known.is_empty() {
                        String::new()
                    } else {
                        format!(" Suggest only connectors from this list, by these slugs: {}.", {
                            let mut slugs: Vec<String> = known.into_iter().collect();
                            slugs.sort();
                            slugs.join(", ")
                        })
                    },
                    ""
                ),
            })
            .to_string(),
        )
    }

    pub fn invoke(&self, arguments: &Value) -> String {
        let skill_index = self.skill_index();
        let resolve_skill = |name: &str| skill_index.resolve(name);
        let beat = arguments.get("beat").and_then(Value::as_str).unwrap_or("");
        if !BEATS.contains(&beat) {
            return tool_error(format!("beat must be one of: {}.", BEATS.join(", ")));
        }
        let Some(mut record) = load_record(&self.profile, &self.session_id) else {
            return tool_error("Onboarding is not running in this chat.");
        };
        if record.sessionless == Some(true) {
            return tool_error(
                "Setup now runs outside conversations. This conversation and its history are unchanged.",
            );
        }
        let now = now_secs();
        if beat != "next" {
            let direct = if beat == "done" {
                Some(Event::Done)
            } else if truthy(arguments.get("skip")) {
                Some(Event::Skipped {
                    beat: beat.to_owned(),
                    present: self.present(beat),
                })
            } else {
                arguments
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(|value| Event::Recorded {
                        beat: beat.to_owned(),
                        value: value.to_owned(),
                        present: self.present(beat),
                    })
            };
            if let Some(event) = direct {
                let step = apply_with(&mut record, event, now, &resolve_skill);
                let _ = save_record(&self.profile, &self.session_id, &record);
                return finish_result(step);
            }
        }
        let beat_owned: String;
        let effective_beat = if beat == "next" {
            if !record.is_active() {
                return json!({"error": "Onboarding is over in this chat; it is a normal chat now."})
                    .to_string();
            }
            match record.next_beat() {
                Some(next) => {
                    beat_owned = next.to_owned();
                    beat_owned.as_str()
                }
                None => {
                    return json!({
                        "next": "done",
                        "reminder": "Every beat is settled; after the build is shown and its close card answered, call setup_beat(beat=\"done\").",
                    })
                    .to_string();
                }
            }
        } else {
            beat
        };
        if !self.backend.available() {
            return tool_error("setup_beat cards show only in the Hermes desktop app.");
        }
        if effective_beat == "connectors"
            && let Some(refused) = self.unlisted_suggestions(arguments)
        {
            return refused;
        }
        let options = arguments
            .get("options")
            .filter(|value| !value.is_null())
            .cloned();
        let suggest = arguments
            .get("suggest")
            .filter(|value| !value.is_null())
            .cloned();
        let shown = apply_with(
            &mut record,
            Event::Shown {
                beat: effective_beat.to_owned(),
                tool_call_id: String::new(),
                options,
                suggest,
            },
            now,
            &resolve_skill,
        );
        let refused = shown.result.get("error").is_some()
            || shown.result.get("skipped").and_then(Value::as_bool) == Some(true);
        if refused {
            let _ = save_record(&self.profile, &self.session_id, &record);
            let mut result = shown.result;
            let mut reminder = shown.reminder;
            if !reminder.is_empty() {
                result["reminder"] = json!(reminder);
            }
            if result.get("error").and_then(Value::as_str) == Some("offer first") {
                let extra = self.suggest_from();
                if !extra.is_empty()
                    && let Some(text) = result.get("reminder").and_then(Value::as_str)
                {
                    reminder = format!("{text}{extra}");
                    result["reminder"] = json!(reminder);
                }
            }
            return result.to_string();
        }
        let question = arguments
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|question| !question.is_empty())
            .unwrap_or_else(|| question(effective_beat, record.facts.locale.as_deref()))
            .to_owned();
        let payload = json!({
            "beat": effective_beat,
            "question": question,
            "card": card_for(&record, effective_beat, arguments),
            "tool_call_id": Value::Null,
        });
        let reply = match self.backend.connection_card(payload) {
            Ok(reply) => reply,
            Err(error) => return tool_error(format!("Failed to show the setup card: {error}")),
        };
        let event = match reply {
            Some(Value::Object(reply)) => {
                let said = reply
                    .get("said")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|said| !said.is_empty());
                if effective_beat == "name"
                    && let Some(said) = said
                {
                    let mut answer = serde_json::Map::new();
                    answer.insert("name".to_owned(), json!(said));
                    Event::Answered {
                        beat: effective_beat.to_owned(),
                        answer,
                        said: Some(said.to_owned()),
                    }
                } else if truthy(reply.get("wrote_instead")) {
                    Event::Wrote {
                        beat: effective_beat.to_owned(),
                        present: self.present(effective_beat),
                    }
                } else if let Some(answer) = reply
                    .get("answer")
                    .and_then(Value::as_object)
                    .filter(|answer| !answer.is_empty())
                {
                    Event::Answered {
                        beat: effective_beat.to_owned(),
                        answer: answer.clone(),
                        said: None,
                    }
                } else {
                    Event::TimedOut {
                        beat: effective_beat.to_owned(),
                        present: self.present(effective_beat),
                    }
                }
            }
            _ => Event::TimedOut {
                beat: effective_beat.to_owned(),
                present: self.present(effective_beat),
            },
        };
        let step = apply_with(&mut record, event, now, &resolve_skill);
        let _ = save_record(&self.profile, &self.session_id, &record);
        finish_result(step)
    }
}

fn finish_result(step: Step) -> String {
    let mut result = step.result;
    if !step.reminder.is_empty()
        && let Some(object) = result.as_object_mut()
    {
        object.insert("reminder".to_owned(), json!(step.reminder));
    }
    result.to_string()
}

fn tool_error(message: impl AsRef<str>) -> String {
    json!({"error": message.as_ref()}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts {
            os: "macos".to_owned(),
            arch: "arm64".to_owned(),
            machine_kind: "Mac".to_owned(),
            plugins: vec!["blender".to_owned()],
            ..Facts::default()
        }
    }

    #[test]
    fn new_record_settles_unfit_beats_and_orders_beats() {
        let record = OnboardingRecord::new(facts(), 1.0, "r".to_owned());
        assert_eq!(record.next_beat(), Some("name"));
        assert_eq!(
            record.beats.get("plugins").map(String::as_str),
            Some(PENDING)
        );
        let no_plugins = OnboardingRecord::new(
            Facts {
                plugins: Vec::new(),
                tours: false,
                ..facts()
            },
            1.0,
            "r".to_owned(),
        );
        assert_eq!(
            no_plugins.beats.get("plugins").map(String::as_str),
            Some(SKIPPED)
        );
        assert_eq!(
            no_plugins.beats.get("tour").map(String::as_str),
            Some(SKIPPED)
        );
    }

    #[test]
    fn build_picks_validate_eligible_ids_labels_and_limits() {
        let facts = facts();
        let picks = Picks::default();
        let error = pick_error(None, &facts, &picks).unwrap();
        assert!(
            error.contains("options is required") && error.contains("notes"),
            "{error}"
        );
        let error = pick_error(
            Some(&json!([{"id": "notes", "label": "Notes to wiki"}])),
            &facts,
            &picks,
        );
        assert!(error.is_none());
        let error = pick_error(
            Some(&json!([{"id": "hermes", "label": "x"}])),
            &facts,
            &picks,
        )
        .unwrap();
        assert!(error.contains("added last by itself"), "{error}");
        let long_label = "x".repeat(40);
        let error = pick_error(
            Some(&json!([{"id": "notes", "label": long_label}])),
            &facts,
            &picks,
        )
        .unwrap();
        assert!(error.contains("the limit is 32"), "{error}");
        let error = pick_error(
            Some(&json!([
                {"id": "notes", "label": "A"},
                {"id": "notes", "label": "B"}
            ])),
            &facts,
            &picks,
        )
        .unwrap();
        assert!(error.contains("picked twice"), "{error}");
    }

    #[test]
    fn answer_validation_and_flow_transitions() {
        let mut record = OnboardingRecord::new(facts(), 1.0, "r".to_owned());
        let shown = apply(
            &mut record,
            Event::Shown {
                beat: "name".to_owned(),
                tool_call_id: "c".to_owned(),
                options: None,
                suggest: None,
            },
            2.0,
        );
        assert!(shown.result.get("error").is_none());
        assert_eq!(
            record.waiting.as_ref().map(|waiting| waiting.beat.as_str()),
            Some("name")
        );
        let mut answer = serde_json::Map::new();
        answer.insert("name".to_owned(), json!("Ada"));
        let step = apply(
            &mut record,
            Event::Answered {
                beat: "name".to_owned(),
                answer,
                said: Some("Ada".to_owned()),
            },
            3.0,
        );
        assert_eq!(step.result["answer"]["name"], "Ada");
        assert_eq!(step.result["said"], "Ada");
        assert_eq!(step.result["next"], "theme");
        assert!(
            step.reminder.contains("They go by Ada"),
            "{}",
            step.reminder
        );
    }

    #[test]
    fn done_waits_for_build_and_connectors_offer_comes_once() {
        let mut record = OnboardingRecord::new(facts(), 1.0, "r".to_owned());
        let refused = apply(&mut record, Event::Done, 2.0);
        assert!(
            refused.result["error"]
                .as_str()
                .unwrap()
                .contains("Skip setup")
        );
        for beat in ["name", "theme", "layout"] {
            let _ = apply(
                &mut record,
                Event::Skipped {
                    beat: beat.to_owned(),
                    present: None,
                },
                3.0,
            );
        }
        let offer = apply(
            &mut record,
            Event::Shown {
                beat: "connectors".to_owned(),
                tool_call_id: String::new(),
                options: None,
                suggest: None,
            },
            4.0,
        );
        assert_eq!(offer.result["error"], "offer first");
        assert!(offer.reminder.contains("offer once"), "{}", offer.reminder);
    }
}

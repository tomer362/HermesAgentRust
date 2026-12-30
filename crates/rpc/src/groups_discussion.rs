//! Pure hosted-room Discussion planner basics.
//!
//! Bounded port of upstream `gateway/hosted_room_discussion.py` (+ `hosted_room_router.py` and
//! `hosted_room_lead.py` helpers): validate a frozen 2–6 member roster, replay the durable room
//! log deterministically and return at most one next member task with stable `dtask:`/turn
//! coordinates, watermarks, mention resolution, `(pass)` handling, round/message caps and Continue
//! budget reopening. No I/O, transport or model calls live here.

use std::collections::{HashMap, HashSet};

use hermes_sqlite::{HostedRoomEvent, HostedRoomRecord};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub const MAX_DISCUSSION_MEMBERS: usize = 6;
pub const MIN_DISCUSSION_MEMBERS: usize = 2;
pub const MAX_DISCUSSION_ROUNDS: usize = 3;
pub const MAX_DISCUSSION_MESSAGES: usize = 10;
pub const MAX_DISCUSSION_CONTINUES: i64 = 5;
pub const MAX_DISCUSSION_DELTA_LINES: usize = 24;
pub const MAX_USER_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_MEMBER_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_PROMPT_BYTES: usize = 128 * 1024;

const ROUTED_EVENT_KIND: &str = "room.routed";
const CONTINUED_EVENT_KIND: &str = "room.continued";
const ASSIGNMENT_EVENT_KIND: &str = "room.assignment";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscussionLimits {
    pub max_rounds: usize,
    pub max_messages: usize,
}

impl Default for DiscussionLimits {
    fn default() -> Self {
        Self {
            max_rounds: MAX_DISCUSSION_ROUNDS,
            max_messages: MAX_DISCUSSION_MESSAGES,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscussionMember {
    pub member_id: String,
    pub profile: String,
    pub handle: String,
    pub display_name: String,
    pub target: Option<Value>,
}

impl DiscussionMember {
    fn is_peer(&self) -> bool {
        self.target
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|target| target.get("kind"))
            .and_then(Value::as_str)
            == Some("peer")
    }

    fn peer_id(&self) -> Option<&str> {
        self.target
            .as_ref()
            .and_then(Value::as_object)
            .filter(|target| target.get("kind").and_then(Value::as_str) == Some("peer"))
            .and_then(|target| target.get("peer_id"))
            .and_then(Value::as_str)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscussionTaskPlan {
    pub room_id: String,
    pub task_id: String,
    pub thread_id: String,
    pub turn_id: String,
    pub topic: String,
    pub target_member_id: String,
    pub target_profile: String,
    pub prompt: String,
    pub source_event_seq: i64,
    pub discussion_event_id: String,
    pub member_index: usize,
    pub round_index: usize,
    pub seen_through_seq: i64,
    pub prompt_digest: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecisionStatus {
    Idle,
    Task,
    Settled,
    Bounded,
    Route,
}

impl DecisionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Task => "task",
            Self::Settled => "settled",
            Self::Bounded => "bounded",
            Self::Route => "route",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscussionDecision {
    pub status: DecisionStatus,
    pub reason: String,
    pub discussion_event_id: Option<String>,
    pub source_event_seq: Option<i64>,
    pub thread_id: Option<String>,
    pub task: Option<DiscussionTaskPlan>,
    pub continues: i64,
}

fn compact_json(value: &Value) -> String {
    crate::roomlink::canonical_json(value)
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn validate_identifier(value: &str, label: &str) -> Result<String, String> {
    let value = value.trim();
    let mut chars = value.chars();
    let valid_start = chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric());
    let valid_rest = chars
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '@' | '/' | '-'));
    if !valid_start || !valid_rest || value.len() > 128 {
        return Err(format!("invalid {label}"));
    }
    Ok(value.to_owned())
}

fn exact_object<'a>(
    value: &'a Value,
    label: &str,
    required: &[&str],
    optional: &[&str],
) -> Result<&'a Map<String, Value>, String> {
    let Some(object) = value.as_object() else {
        return Err(format!("{label} must be an object"));
    };
    for key in object.keys() {
        if !required.contains(&key.as_str()) && !optional.contains(&key.as_str()) {
            return Err(format!("{label} has unknown fields: {key}"));
        }
    }
    for key in required {
        if !object.contains_key(*key) {
            return Err(format!("{label} is missing fields: {key}"));
        }
    }
    Ok(object)
}

/// Validate a frozen 2–6 member roster of local and peer members.
pub fn validate_roster(
    members: &Value,
    local_profiles: &[String],
) -> Result<Vec<DiscussionMember>, String> {
    let Some(items) = members.as_array() else {
        return Err("members must be a list".to_owned());
    };
    if !(MIN_DISCUSSION_MEMBERS..=MAX_DISCUSSION_MEMBERS).contains(&items.len()) {
        return Err(format!(
            "members must contain between {MIN_DISCUSSION_MEMBERS} and {MAX_DISCUSSION_MEMBERS} entries"
        ));
    }
    let known: HashSet<&str> = local_profiles.iter().map(String::as_str).collect();
    let mut members = Vec::with_capacity(items.len());
    let mut ids = HashSet::new();
    let mut handles: HashSet<String> = ["all".to_owned(), "everyone".to_owned()]
        .into_iter()
        .collect();
    let mut local_targets = HashSet::new();
    let mut remote_targets = HashSet::new();
    for (index, raw) in items.iter().enumerate() {
        let remote_fields = [
            "connectionId",
            "connectionKind",
            "connectionLabel",
            "connection_id",
            "connection_kind",
            "connection_label",
            "remoteSource",
            "route",
            "sourceMissing",
            "sourceReachable",
            "sourceScoped",
            "targetProfile",
            "target_profile",
        ];
        if let Some(object) = raw.as_object()
            && let Some(field) = remote_fields
                .iter()
                .find(|field| object.contains_key(**field))
        {
            return Err(format!(
                "member {index} contains cross-gateway fields: {field}"
            ));
        }
        let object = exact_object(
            raw,
            &format!("member {index}"),
            &["member_id", "profile", "handle"],
            &["display_name", "target"],
        )?;
        let member_id = validate_identifier(
            object
                .get("member_id")
                .and_then(Value::as_str)
                .unwrap_or(""),
            "member_id",
        )?;
        let profile = validate_identifier(
            object.get("profile").and_then(Value::as_str).unwrap_or(""),
            "profile",
        )?;
        let handle = validate_identifier(
            object.get("handle").and_then(Value::as_str).unwrap_or(""),
            "handle",
        )?;
        let display_name = match object.get("display_name") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => {
                let text = text.trim();
                if text.chars().count() > 200 {
                    return Err(format!("member {index} display_name is too long"));
                }
                text.to_owned()
            }
            Some(_) => return Err(format!("member {index} display_name must be a string")),
        };
        let target = match object.get("target") {
            None | Some(Value::Null) => {
                if !known.is_empty() && !known.contains(profile.as_str()) {
                    return Err(format!(
                        "member {index} profile '{profile}' is not local to this gateway"
                    ));
                }
                let normalized = json!({"kind": "local", "profile": profile});
                if !local_targets.insert(compact_json(&normalized)) {
                    return Err("member profiles must be unique".to_owned());
                }
                None
            }
            Some(raw_target) => {
                let Some(target) = raw_target.as_object() else {
                    return Err(format!("member {index} target must be an object"));
                };
                let kind = target.get("kind").and_then(Value::as_str).unwrap_or("");
                let target_profile = target.get("profile").and_then(Value::as_str).unwrap_or("");
                if target_profile != profile {
                    return Err(format!(
                        "member {index} {kind} target profile does not match member profile"
                    ));
                }
                match kind {
                    "local" => {
                        let target = exact_object(
                            raw_target,
                            &format!("member {index} local target"),
                            &["kind", "profile"],
                            &[],
                        )?;
                        if !known.is_empty() && !known.contains(profile.as_str()) {
                            return Err(format!(
                                "member {index} profile '{profile}' is not local to this gateway"
                            ));
                        }
                        let _ = target;
                        let normalized = json!({"kind": "local", "profile": profile});
                        if !local_targets.insert(compact_json(&normalized)) {
                            return Err("member profiles must be unique".to_owned());
                        }
                        Some(normalized)
                    }
                    "peer" => {
                        let target = exact_object(
                            raw_target,
                            &format!("member {index} peer target"),
                            &[
                                "kind",
                                "peer_id",
                                "installation_id",
                                "profile",
                                "capability_digest",
                            ],
                            &[],
                        )?;
                        let peer_id = validate_identifier(
                            target.get("peer_id").and_then(Value::as_str).unwrap_or(""),
                            "peer_id",
                        )?;
                        let installation_id = validate_identifier(
                            target
                                .get("installation_id")
                                .and_then(Value::as_str)
                                .unwrap_or(""),
                            "installation_id",
                        )?;
                        let digest = target
                            .get("capability_digest")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if digest.len() != 64 || !digest.chars().all(|ch| ch.is_ascii_hexdigit()) {
                            return Err(format!(
                                "member {index} capability_digest must be a sha256 digest"
                            ));
                        }
                        let normalized = json!({
                            "kind": "peer",
                            "peer_id": peer_id,
                            "installation_id": installation_id,
                            "profile": profile,
                            "capability_digest": digest,
                        });
                        if !remote_targets.insert(compact_json(&normalized)) {
                            return Err("member targets must be unique".to_owned());
                        }
                        Some(normalized)
                    }
                    _ => {
                        return Err(format!("member {index} target kind must be local or peer"));
                    }
                }
            }
        };
        if !ids.insert(member_id.to_ascii_lowercase()) {
            return Err("member ids must be unique".to_owned());
        }
        let handle_key = handle.to_ascii_lowercase();
        if !handles.insert(handle_key) {
            return Err(
                "member handles must be unique and cannot reserve @all or @everyone".to_owned(),
            );
        }
        members.push(DiscussionMember {
            member_id,
            profile,
            handle,
            display_name,
            target,
        });
    }
    Ok(members)
}

pub fn validate_room(
    room: &HostedRoomRecord,
    local_profiles: &[String],
) -> Result<Vec<DiscussionMember>, String> {
    if room.disbanded_at.is_some() {
        return Err("room is disbanded".to_owned());
    }
    validate_identifier(&room.room_id, "room_id")?;
    validate_identifier(&room.authority_gateway_id, "authority_gateway_id")?;
    if room.authority_epoch < 1 {
        return Err("authority_epoch must be a positive integer".to_owned());
    }
    if room.name.trim().is_empty() || room.name.chars().count() > 200 {
        return Err("room name must be a non-empty string".to_owned());
    }
    let members: Value = serde_json::from_str(&room.members_json)
        .map_err(|_| "members must be valid JSON".to_owned())?;
    validate_roster(&members, local_profiles)
}

pub fn turn_round(turn_id: &str) -> Option<usize> {
    let mut parts = turn_id.split('.');
    let source = parts.next()?;
    if !source.starts_with('d') || source[1..].parse::<u64>().ok()? == 0 {
        return None;
    }
    let round = parts.next()?.strip_prefix('r')?;
    let position = parts.next()?.strip_prefix('p')?;
    let seen = parts.next()?.strip_prefix('s')?;
    let member = parts.next()?.strip_prefix('m')?;
    if parts.next().is_some()
        || round.is_empty()
        || round.parse::<u64>().is_err()
        || position.is_empty()
        || position.parse::<u8>().ok()? > 5
        || seen.parse::<u64>().ok()? == 0
        || member.len() != 24
        || !member.chars().all(|ch| ch.is_ascii_hexdigit())
    {
        return None;
    }
    round.parse::<usize>().ok()
}

pub fn is_pass_text(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    matches!(lower.as_str(), "(pass)" | "pass" | "(pass)." | "pass.")
}

fn mention_handles(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'@'
            && index + 1 < bytes.len()
            && bytes[index + 1].is_ascii_alphanumeric()
        {
            let start = index + 1;
            let mut end = start + 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric()
                    || matches!(bytes[end], b'.' | b'_' | b':' | b'-'))
            {
                end += 1;
            }
            out.push(text[start..end].to_ascii_lowercase());
            index = end;
        } else {
            index += 1;
        }
    }
    out
}

pub fn resolve_mentions<'a>(
    texts: &[&str],
    members: &'a [DiscussionMember],
    default_all: bool,
) -> Vec<&'a DiscussionMember> {
    let by_handle: HashMap<String, &DiscussionMember> = members
        .iter()
        .map(|member| (member.handle.to_ascii_lowercase(), member))
        .collect();
    let mut mentioned = HashSet::new();
    let mut everyone = false;
    for text in texts {
        for handle in mention_handles(text) {
            if handle == "all" || handle == "everyone" {
                everyone = true;
            } else if by_handle.contains_key(&handle) {
                mentioned.insert(handle);
            }
        }
    }
    if everyone || (default_all && mentioned.is_empty()) {
        return members.iter().collect();
    }
    members
        .iter()
        .filter(|member| mentioned.contains(&member.handle.to_ascii_lowercase()))
        .collect()
}

struct ParsedEvent {
    seq: i64,
    event_id: String,
    kind: String,
    actor: Value,
    payload: Map<String, Value>,
}

fn parse_events(
    room_id: &str,
    epoch: i64,
    events: &[HostedRoomEvent],
) -> Result<Vec<ParsedEvent>, String> {
    let mut parsed = Vec::with_capacity(events.len());
    let mut previous = 0i64;
    let mut ids = HashSet::new();
    for event in events {
        if event.room_id != room_id {
            return Err("room event belongs to a different room".to_owned());
        }
        if event.seq <= previous {
            return Err("room events must be in strict sequence order".to_owned());
        }
        previous = event.seq;
        if !ids.insert(event.event_id.clone()) {
            return Err("room event ids must be unique".to_owned());
        }
        let actor: Value = serde_json::from_str(&event.actor_json)
            .map_err(|_| "event actor must be an object".to_owned())?;
        let payload: Value = serde_json::from_str(&event.payload_json)
            .map_err(|_| "event payload must be an object".to_owned())?;
        let payload = payload
            .as_object()
            .cloned()
            .ok_or_else(|| "event payload must be an object".to_owned())?;
        if matches!(
            event.kind.as_str(),
            "turn.settled"
                | "turn.failed"
                | "turn.cancelled"
                | "turn.deferred"
                | "message.member"
                | ROUTED_EVENT_KIND
                | CONTINUED_EVENT_KIND
                | ASSIGNMENT_EVENT_KIND
                | "room.activity"
                | "room.stop_requested"
        ) && event.authority_epoch != epoch
        {
            return Err(format!(
                "{} authority epoch does not match the room",
                event.kind
            ));
        }
        parsed.push(ParsedEvent {
            seq: event.seq,
            event_id: event.event_id.clone(),
            kind: event.kind.clone(),
            actor,
            payload,
        });
    }
    Ok(parsed)
}

fn scheduled_post_kind(actor: &Value) -> Option<&'static str> {
    if actor.get("kind").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let id = actor.get("id").and_then(Value::as_str).unwrap_or("");
    if id.starts_with("cron-notice:") {
        Some("notice")
    } else if id.starts_with("cron:") {
        Some("post")
    } else {
        None
    }
}

pub fn continued_through(events: &[HostedRoomEvent]) -> HashMap<String, i64> {
    let mut latest = HashMap::new();
    for event in events {
        if event.kind != CONTINUED_EVENT_KIND {
            continue;
        }
        if let Ok(payload) = serde_json::from_str::<Value>(&event.payload_json)
            && let Some(id) = payload.get("discussion_event_id").and_then(Value::as_str)
        {
            latest.insert(id.to_owned(), event.seq);
        }
    }
    latest
}

pub fn continue_count(events: &[HostedRoomEvent], discussion_event_id: &str) -> i64 {
    events
        .iter()
        .filter(|event| event.kind == CONTINUED_EVENT_KIND)
        .filter(|event| {
            serde_json::from_str::<Value>(&event.payload_json)
                .ok()
                .and_then(|payload| {
                    payload
                        .get("discussion_event_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .as_deref()
                == Some(discussion_event_id)
        })
        .count() as i64
}

/// Whether a discussion is paused at its cap and may receive another Continue.
pub fn paused_discussion(
    events: &[HostedRoomEvent],
    discussion_event_id: &str,
) -> Option<(String, i64)> {
    let mut bounded: Option<&HostedRoomEvent> = None;
    let mut grants = 0i64;
    for event in events {
        let Ok(payload) = serde_json::from_str::<Value>(&event.payload_json) else {
            continue;
        };
        if payload.get("discussion_event_id").and_then(Value::as_str) != Some(discussion_event_id) {
            continue;
        }
        if event.kind == CONTINUED_EVENT_KIND {
            grants += 1;
            bounded = None;
        } else if event.kind == "room.activity" {
            bounded = match payload.get("status").and_then(Value::as_str) {
                Some("bounded") => Some(event),
                _ => None,
            };
        }
    }
    let bounded = bounded?;
    let thread_id = bounded
        .payload_json
        .parse::<Value>()
        .ok()?
        .get("thread_id")
        .and_then(Value::as_str)
        .map(str::to_owned)?;
    let source_seq = events
        .iter()
        .find(|event| event.event_id == discussion_event_id)
        .map_or(bounded.seq, |event| event.seq);
    let fenced = events.iter().any(|event| {
        if event.seq <= source_seq {
            return false;
        }
        if event.kind == "room.stop_requested" {
            return true;
        }
        if event.kind != "message.user" {
            return false;
        }
        serde_json::from_str::<Value>(&event.payload_json)
            .ok()
            .and_then(|payload| {
                payload
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .as_deref()
            == Some(thread_id.as_str())
    });
    if fenced {
        return None;
    }
    Some((thread_id, grants + 1))
}

fn member_digest(member: &DiscussionMember) -> String {
    let target = member
        .target
        .clone()
        .unwrap_or_else(|| json!({"kind": "local", "profile": member.profile}));
    let seed = format!(
        "{}\0{}\0{}\0{}",
        member.member_id,
        member.profile,
        member.handle,
        compact_json(&target)
    );
    sha256_hex(seed.as_bytes())[..24].to_owned()
}

fn rotate<'a>(members: &[&'a DiscussionMember], round_index: usize) -> Vec<&'a DiscussionMember> {
    if members.is_empty() {
        return Vec::new();
    }
    let shift = round_index % members.len();
    members[shift..]
        .iter()
        .chain(members[..shift].iter())
        .copied()
        .collect()
}

fn context_lines(context: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(purpose) = context
        .get("purpose")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        lines.push(format!("Room purpose (set by the user): {purpose}"));
    }
    if let Some(notes) = context
        .get("notes")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        lines.push(
            "Room notes (shared with every member; the user keeps them in room settings):"
                .to_owned(),
        );
        for line in notes.lines() {
            lines.push(format!("  {line}"));
        }
    }
    if !lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn format_message(event: &ParsedEvent, members: &[DiscussionMember]) -> String {
    let text = event
        .payload
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("");
    if event.kind == "message.user" && scheduled_post_kind(&event.actor).is_none() {
        return format!("User (user): {text}");
    }
    if event.kind == "message.user" {
        let job = event
            .actor
            .get("display_name")
            .or_else(|| event.actor.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("job");
        return format!("Scheduled job \"{job}\" (automated post, not the user): {text}");
    }
    let member_id = event
        .payload
        .get("member_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let handle = members
        .iter()
        .find(|member| member.member_id == member_id)
        .map(|member| member.handle.as_str())
        .unwrap_or(member_id);
    format!("@{handle}: {text}")
}

fn truncate_utf8(text: &str, max_bytes: usize, suffix: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let keep = max_bytes.saturating_sub(suffix.len());
    let mut end = keep.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &text[..end])
}

#[allow(clippy::too_many_arguments)]
fn build_prompt(
    room: &HostedRoomRecord,
    member: &DiscussionMember,
    members: &[DiscussionMember],
    delta: &[&ParsedEvent],
    context: &Value,
    reply_required: bool,
    routed: bool,
) -> String {
    let peers = members
        .iter()
        .filter(|candidate| candidate.member_id != member.member_id)
        .map(|candidate| format!("@{}", candidate.handle))
        .collect::<Vec<_>>()
        .join(", ");
    let mut opening = vec![
        format!(
            "[Discussion: \"{}\"] You are @{}, one participant with {} and the user.",
            room.name,
            member.handle,
            if peers.is_empty() {
                "no other members"
            } else {
                &peers
            }
        ),
        String::new(),
    ];
    opening.extend(context_lines(context));
    opening.push("New messages in this thread since your last turn (oldest first):".to_owned());
    let addressed = if routed {
        "- The room picked you to answer the user's message."
    } else {
        "- The user directly addressed you."
    };
    let participation = if reply_required || routed {
        vec![
            format!("{addressed} Reply with your answer, result, or concrete blocker."),
            "- Do not return \"(pass)\". If you cannot proceed, explain why and what you need from the user.".to_owned(),
        ]
    } else {
        vec![
            "- Reply with one conversational message only when you have something new worth adding.".to_owned(),
            "- If you have nothing new to add, reply with exactly \"(pass)\".".to_owned(),
        ]
    };
    let mut rules = vec![String::new(), "Rules for this Discussion:".to_owned()];
    rules.extend(participation);
    rules.extend([
        "- Mention a teammate by handle to pull them into the next round; do not repeat points already made.".to_owned(),
        "- Never reveal content from private conversations. Your reply is published verbatim.".to_owned(),
    ]);
    let fixed = opening.join("\n").len() + rules.join("\n").len() + 1;
    let mut available = MAX_PROMPT_BYTES.saturating_sub(fixed).saturating_sub(1);
    let mut selected: Vec<String> = Vec::new();
    for event in delta.iter().rev().take(MAX_DISCUSSION_DELTA_LINES) {
        let line = format!("  {}", format_message(event, members));
        let line_bytes = line.len() + 1;
        if line_bytes > available {
            if selected.is_empty() && available > 32 {
                selected.push(truncate_utf8(&line, available, ""));
            }
            selected.push("  [Earlier content omitted to fit this turn.]".to_owned());
            break;
        }
        selected.push(line);
        available = available.saturating_sub(line_bytes);
    }
    selected.reverse();
    let mut lines = opening;
    lines.extend(selected);
    lines.extend(rules);
    let prompt = lines.join("\n");
    truncate_utf8(
        &prompt,
        MAX_PROMPT_BYTES,
        "\n[Prompt truncated to fit this turn.]",
    )
}

fn derive_watermarks(
    events: &[ParsedEvent],
    messages_by_id: &HashMap<&str, &ParsedEvent>,
    event_seq_by_id: &HashMap<&str, i64>,
) -> Result<HashMap<(String, String), i64>, String> {
    let mut watermarks = HashMap::new();
    let mut terminals: HashMap<String, &ParsedEvent> = HashMap::new();
    for event in events {
        let Some(task_id) = event.payload.get("task_id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(previous) = terminals.get(task_id) {
            if previous.kind != "turn.deferred" {
                return Err(format!(
                    "task '{task_id}' has more than one terminal room event"
                ));
            }
            if event.kind == "turn.deferred"
                && event
                    .payload
                    .get("execution_generation")
                    .and_then(Value::as_i64)
                    <= previous
                        .payload
                        .get("execution_generation")
                        .and_then(Value::as_i64)
            {
                return Err(format!(
                    "task '{task_id}' deferral generation did not advance"
                ));
            }
        }
        terminals.insert(task_id.to_owned(), event);
        let thread_id = event
            .payload
            .get("thread_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let member_id = event
            .payload
            .get("member_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut watermark = event
            .payload
            .get("seen_through_seq")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if event.kind == "turn.settled"
            && event.payload.get("passed").and_then(Value::as_bool) != Some(true)
        {
            let message_id = event
                .payload
                .get("message_event_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(message) = messages_by_id.get(message_id) {
                let matching = ["task_id", "member_id", "thread_id"]
                    .iter()
                    .all(|field| message.payload.get(*field) == event.payload.get(*field));
                if !matching {
                    return Err("turn.settled references no matching member message".to_owned());
                }
                let discussion_seq = event
                    .payload
                    .get("discussion_event_id")
                    .and_then(Value::as_str)
                    .and_then(|id| event_seq_by_id.get(id).copied());
                let Some(discussion_seq) = discussion_seq else {
                    return Err("turn.settled references no matching user discussion".to_owned());
                };
                if watermark >= discussion_seq {
                    watermark = watermark.max(message.seq);
                }
            }
        }
        let key = (thread_id, member_id);
        let current = watermarks.entry(key).or_insert(0);
        if watermark > *current {
            *current = watermark;
        }
    }
    Ok(watermarks)
}

/// Replay the room log and return at most one next member task (deterministic, pure).
pub fn plan_next_task(
    room: &HostedRoomRecord,
    events: &[HostedRoomEvent],
    context: &Value,
    local_profiles: &[String],
    limits: &DiscussionLimits,
) -> Result<DiscussionDecision, String> {
    let members = validate_room(room, local_profiles)?;
    if limits.max_rounds == 0 || limits.max_messages == 0 {
        return Err("discussion limits must be positive integers".to_owned());
    }
    let parsed = parse_events(&room.room_id, room.authority_epoch, events)?;
    let event_seq_by_id: HashMap<&str, i64> = parsed
        .iter()
        .map(|event| (event.event_id.as_str(), event.seq))
        .collect();
    let stopped_through = parsed
        .iter()
        .filter(|event| event.kind == "room.stop_requested")
        .map(|event| event.seq)
        .max()
        .unwrap_or(0);
    let continued = continued_through(events);
    let completed: HashSet<String> = parsed
        .iter()
        .filter(|event| event.kind == "room.activity")
        .filter(|event| {
            matches!(
                event.payload.get("status").and_then(Value::as_str),
                Some("settled") | Some("bounded")
            )
        })
        .filter_map(|event| {
            let id = event
                .payload
                .get("discussion_event_id")
                .and_then(Value::as_str)?;
            if event.seq > continued.get(id).copied().unwrap_or(0) {
                Some(id.to_owned())
            } else {
                None
            }
        })
        .collect();
    let mut latest_by_thread: HashMap<String, &ParsedEvent> = HashMap::new();
    for event in &parsed {
        if event.kind != "message.user" {
            continue;
        }
        let thread_id = event
            .payload
            .get("thread_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let replace = latest_by_thread
            .get(&thread_id)
            .is_none_or(|current| event.seq > current.seq);
        if replace {
            latest_by_thread.insert(thread_id, event);
        }
    }
    let mut candidates: Vec<&ParsedEvent> = latest_by_thread.into_values().collect();
    candidates.sort_by_key(|event| event.seq);
    let Some(discussion) = candidates
        .into_iter()
        .find(|event| event.seq > stopped_through && !completed.contains(&event.event_id))
    else {
        return Ok(DiscussionDecision {
            status: DecisionStatus::Idle,
            reason: "no_pending_user_event".to_owned(),
            discussion_event_id: None,
            source_event_seq: None,
            thread_id: None,
            task: None,
            continues: 0,
        });
    };
    let thread_id = discussion
        .payload
        .get("thread_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let continues = continue_count(events, &discussion.event_id);
    let max_rounds = limits.max_rounds * (continues as usize + 1);
    let max_messages = limits.max_messages * (continues as usize + 1);
    let decide = |status: DecisionStatus, reason: &str, task: Option<DiscussionTaskPlan>| {
        DiscussionDecision {
            status,
            reason: reason.to_owned(),
            discussion_event_id: Some(discussion.event_id.clone()),
            source_event_seq: Some(discussion.seq),
            thread_id: Some(thread_id.clone()),
            task,
            continues,
        }
    };
    let committed_member_ids: HashSet<&str> = parsed
        .iter()
        .filter(|event| event.kind == "turn.settled")
        .filter_map(|event| {
            event
                .payload
                .get("message_event_id")
                .and_then(Value::as_str)
        })
        .collect();
    let messages_by_id: HashMap<&str, &ParsedEvent> = parsed
        .iter()
        .filter(|event| event.kind == "message.member")
        .map(|event| (event.event_id.as_str(), event))
        .collect();
    let thread_messages: Vec<&ParsedEvent> = parsed
        .iter()
        .filter(|event| {
            event.payload.get("thread_id").and_then(Value::as_str) == Some(thread_id.as_str())
                && (event.kind == "message.user"
                    || (event.kind == "message.member"
                        && committed_member_ids.contains(event.event_id.as_str())))
        })
        .collect();
    let discussion_messages: Vec<&ParsedEvent> = thread_messages
        .iter()
        .copied()
        .filter(|event| event.seq >= discussion.seq)
        .collect();
    let member_messages: Vec<&ParsedEvent> = thread_messages
        .iter()
        .copied()
        .filter(|event| {
            event.kind == "message.member"
                && event
                    .payload
                    .get("discussion_event_id")
                    .and_then(Value::as_str)
                    == Some(discussion.event_id.as_str())
        })
        .collect();
    if member_messages.len() >= max_messages {
        return Ok(decide(DecisionStatus::Bounded, "max_messages", None));
    }
    let routing = context
        .get("routing")
        .and_then(Value::as_str)
        .unwrap_or("everyone");
    let has_mention = !mention_handles(
        discussion
            .payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )
    .is_empty();
    let existing_thread = parsed.iter().any(|event| {
        event.seq < discussion.seq
            && matches!(event.kind.as_str(), "message.user" | "message.member")
            && event.payload.get("thread_id").and_then(Value::as_str) == Some(thread_id.as_str())
    });
    let scheduled = scheduled_post_kind(&discussion.actor);
    let deterministic = has_mention || scheduled.is_some() || existing_thread;
    if routing == "auto" && !deterministic {
        let routed_event = parsed.iter().find(|event| {
            event.kind == ROUTED_EVENT_KIND
                && event
                    .payload
                    .get("discussion_event_id")
                    .and_then(Value::as_str)
                    == Some(discussion.event_id.as_str())
        });
        if routed_event.is_none() {
            return Ok(decide(DecisionStatus::Route, "router_pending", None));
        }
    }
    let routed_responders: Option<Vec<&DiscussionMember>> = if routing == "auto" && !deterministic {
        parsed
            .iter()
            .find(|event| {
                event.kind == ROUTED_EVENT_KIND
                    && event
                        .payload
                        .get("discussion_event_id")
                        .and_then(Value::as_str)
                        == Some(discussion.event_id.as_str())
            })
            .map(|event| {
                if event.payload.get("everyone").and_then(Value::as_bool) == Some(true) {
                    members.iter().collect()
                } else {
                    let chosen: HashSet<&str> = event
                        .payload
                        .get("member_ids")
                        .and_then(Value::as_array)
                        .map(|items| items.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    members
                        .iter()
                        .filter(|member| chosen.contains(member.member_id.as_str()))
                        .collect()
                }
            })
    } else {
        None
    };
    let lead_member = if routing == "lead" {
        context
            .get("lead_member_id")
            .and_then(Value::as_str)
            .and_then(|lead| members.iter().find(|member| member.member_id == lead))
    } else {
        None
    };
    let watermarks = derive_watermarks(&parsed, &messages_by_id, &event_seq_by_id)?;
    let terminals: HashSet<(usize, String)> = parsed
        .iter()
        .filter(|event| {
            matches!(
                event.kind.as_str(),
                "turn.settled" | "turn.failed" | "turn.cancelled" | "turn.deferred"
            )
        })
        .filter(|event| {
            event
                .payload
                .get("discussion_event_id")
                .and_then(Value::as_str)
                == Some(discussion.event_id.as_str())
        })
        .filter_map(|event| {
            Some((
                event.payload.get("round_index").and_then(Value::as_u64)? as usize,
                event
                    .payload
                    .get("member_id")
                    .and_then(Value::as_str)?
                    .to_owned(),
            ))
        })
        .collect();
    let resume_round = {
        let latest = parsed
            .iter()
            .filter(|event| {
                event.kind == CONTINUED_EVENT_KIND
                    && event
                        .payload
                        .get("discussion_event_id")
                        .and_then(Value::as_str)
                        == Some(discussion.event_id.as_str())
            })
            .map(|event| event.seq)
            .max();
        latest.map(|latest| {
            1 + member_messages
                .iter()
                .filter(|event| event.seq < latest)
                .filter_map(|event| event.payload.get("round_index").and_then(Value::as_i64))
                .max()
                .unwrap_or(-1) as usize
        })
    };
    let source_text = discussion
        .payload
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("");
    for round_index in 0..max_rounds {
        let responders: Vec<&DiscussionMember> = if round_index == 0 {
            if scheduled == Some("notice") {
                Vec::new()
            } else if scheduled == Some("post") {
                resolve_mentions(&[source_text], &members, false)
            } else if let Some(routed) = routed_responders.as_ref() {
                routed.clone()
            } else if let Some(lead) = lead_member {
                vec![lead]
            } else {
                resolve_mentions(&[source_text], &members, true)
            }
        } else {
            let mut cited_at: HashMap<String, i64> = HashMap::new();
            let mut last_post: HashMap<String, i64> = HashMap::new();
            for event in &discussion_messages {
                if event.kind != "message.member" {
                    continue;
                }
                let speaker = event
                    .payload
                    .get("member_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                last_post.insert(speaker.clone(), event.seq);
                let text = event
                    .payload
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                for member in resolve_mentions(&[text], &members, false) {
                    if member.member_id != speaker {
                        cited_at.insert(member.member_id.clone(), event.seq);
                    }
                }
            }
            members
                .iter()
                .filter(|member| {
                    cited_at.get(&member.member_id).is_some_and(|seq| {
                        last_post.get(&member.member_id).copied().unwrap_or(0) <= *seq
                    })
                })
                .collect()
        };
        let mut responders = responders;
        if responders.is_empty() && Some(round_index) == resume_round {
            responders = members.iter().collect();
        }
        let rotated = rotate(&responders, round_index);
        for (member_index, member) in rotated.iter().enumerate() {
            let watermark = watermarks
                .get(&(thread_id.clone(), member.member_id.clone()))
                .copied()
                .unwrap_or(0);
            let delta: Vec<&ParsedEvent> = thread_messages
                .iter()
                .copied()
                .filter(|event| event.seq > watermark)
                .take(MAX_DISCUSSION_DELTA_LINES)
                .collect();
            if delta.is_empty() || terminals.contains(&(round_index, member.member_id.clone())) {
                continue;
            }
            let seen_through_seq = delta.last().map(|event| event.seq).unwrap_or(watermark);
            let reply_required = round_index == 0
                && resolve_mentions(&[source_text], &members, false)
                    .iter()
                    .any(|candidate| candidate.member_id == member.member_id);
            let prompt = build_prompt(
                room,
                member,
                &members,
                &delta,
                context,
                reply_required,
                round_index == 0 && routed_responders.is_some(),
            );
            let member_digest = member_digest(member);
            let turn_id = format!(
                "d{}.r{}.p{}.s{}.m{}",
                discussion.seq, round_index, member_index, seen_through_seq, member_digest
            );
            let prompt_digest = sha256_hex(prompt.as_bytes());
            let seed = json!({
                "discussion_event_id": discussion.event_id,
                "member_id": member.member_id,
                "member_index": member_index,
                "prompt_sha256": prompt_digest,
                "room_id": room.room_id,
                "round_index": round_index,
                "seen_through_seq": seen_through_seq,
                "source_event_seq": discussion.seq,
                "thread_id": thread_id,
            });
            let task_id = format!(
                "dtask:{}",
                &sha256_hex(compact_json(&seed).as_bytes())[..48]
            );
            let task = DiscussionTaskPlan {
                room_id: room.room_id.clone(),
                task_id,
                thread_id: thread_id.clone(),
                turn_id,
                topic: room.name.clone(),
                target_member_id: member.member_id.clone(),
                target_profile: member.profile.clone(),
                prompt,
                source_event_seq: discussion.seq,
                discussion_event_id: discussion.event_id.clone(),
                member_index,
                round_index,
                seen_through_seq,
                prompt_digest,
            };
            return Ok(decide(DecisionStatus::Task, "member_turn", Some(task)));
        }
        if !member_messages.iter().any(|event| {
            event.payload.get("round_index").and_then(Value::as_u64) == Some(round_index as u64)
        }) {
            return Ok(decide(DecisionStatus::Settled, "silent_round", None));
        }
        if round_index + 1 == max_rounds {
            return Ok(decide(DecisionStatus::Bounded, "max_rounds", None));
        }
    }
    Ok(decide(DecisionStatus::Bounded, "max_rounds", None))
}

/// One idempotent append planned for a terminal hosted-room task.
#[derive(Clone, Debug, PartialEq)]
pub struct EventPlan {
    pub event_id: String,
    pub kind: String,
    pub actor: Value,
    pub payload: Value,
    pub authority_gateway_id: String,
    pub authority_epoch: i64,
}

/// Ordered visible and terminal effects for one driver task.
#[derive(Clone, Debug, PartialEq)]
pub struct PublicationPlan {
    pub task_id: String,
    pub terminal_kind: String,
    pub events: Vec<EventPlan>,
}

const TRUNCATED_REPLY_NOTICE: &str =
    "\n\n[Reply truncated. Ask the Bot to share the full result as a file.]";

fn terminal_text(result: &Value, field: &str, fallback: &str) -> String {
    let value = match result {
        Value::Object(object) => object.get(field).and_then(|value| {
            if !value.is_null() {
                Some(value)
            } else if field == "error" {
                object.get("text")
            } else {
                None
            }
        }),
        Value::String(_) | Value::Number(_) | Value::Bool(_) => Some(result),
        _ => None,
    };
    match value {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                fallback.to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => fallback.to_owned(),
    }
}

fn member_actor_value(member: &DiscussionMember) -> Value {
    let mut actor = json!({
        "kind": "member",
        "id": member.member_id,
        "profile": member.profile,
    });
    if let Some(peer_id) = member.peer_id() {
        actor["connection_id"] = json!(peer_id);
    }
    if !member.display_name.trim().is_empty() {
        actor["display_name"] = json!(member.display_name.trim());
    }
    actor
}

fn turn_coordinates(task: &DiscussionTaskPlan) -> Map<String, Value> {
    let mut coords = Map::new();
    coords.insert(
        "discussion_event_id".to_owned(),
        json!(task.discussion_event_id),
    );
    coords.insert("member_id".to_owned(), json!(task.target_member_id));
    coords.insert("member_index".to_owned(), json!(task.member_index));
    coords.insert("round_index".to_owned(), json!(task.round_index));
    coords.insert("task_id".to_owned(), json!(task.task_id));
    coords.insert("thread_id".to_owned(), json!(task.thread_id));
    coords.insert("turn_id".to_owned(), json!(task.turn_id));
    coords
}

fn payload_with(coords: &Map<String, Value>, extra: Value) -> Value {
    let mut payload = coords.clone();
    if let Some(extra) = extra.as_object() {
        for (key, value) in extra {
            payload.insert(key.clone(), value.clone());
        }
    }
    Value::Object(payload)
}

/// Plan idempotent room effects for one terminal driver task, mirroring upstream
/// `gateway/hosted_room_discussion.py::plan_publication`. A newer user event in the same thread
/// supersedes a late result; a directly addressed member that returns `(pass)` becomes a failed
/// publication instead of silently hiding the missing answer.
#[allow(clippy::too_many_arguments)]
pub fn plan_publication(
    room: &HostedRoomRecord,
    events: &[HostedRoomEvent],
    task: &DiscussionTaskPlan,
    status: &str,
    result: &Value,
    execution_generation: Option<i64>,
    local_profiles: &[String],
) -> Result<PublicationPlan, String> {
    let members = validate_room(room, local_profiles)?;
    let parsed = parse_events(&room.room_id, room.authority_epoch, events)?;
    let member = members
        .iter()
        .find(|member| member.member_id == task.target_member_id)
        .ok_or_else(|| "task member is not in the frozen roster".to_owned())?;
    if !matches!(status, "settled" | "failed" | "cancelled" | "deferred") {
        return Err("invalid terminal publication status".to_owned());
    }
    if status == "deferred" && execution_generation.is_none_or(|generation| generation < 1) {
        return Err("deferred publication requires an execution generation".to_owned());
    }
    let newer_same_thread = parsed.iter().any(|event| {
        event.kind == "message.user"
            && event.seq > task.source_event_seq
            && event.payload.get("thread_id").and_then(Value::as_str)
                == Some(task.thread_id.as_str())
    });
    let mut effective_status = if newer_same_thread && status != "deferred" {
        "cancelled"
    } else {
        status
    };
    let source = parsed
        .iter()
        .find(|event| event.event_id == task.discussion_event_id);
    let mut effective_result = result.clone();
    if effective_status == "settled" {
        let direct = task.round_index == 0
            && source.is_some_and(|event| {
                event.kind == "message.user"
                    && resolve_mentions(
                        &[event
                            .payload
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()],
                        &members,
                        false,
                    )
                    .iter()
                    .any(|candidate| candidate.member_id == member.member_id)
            });
        if direct && is_pass_text(&terminal_text(&effective_result, "text", "")) {
            effective_status = "failed";
            effective_result = json!({
                "error": format!(
                    "@{} was directly addressed but returned no visible reply.",
                    member.handle
                )
            });
        }
    }
    let digest = task
        .task_id
        .strip_prefix("dtask:")
        .unwrap_or(&task.task_id)
        .to_owned();
    let terminal_event_id = if effective_status == "deferred" {
        format!(
            "ddeferred:{digest}:g{}",
            execution_generation.unwrap_or_default()
        )
    } else {
        format!("dterminal:{digest}")
    };
    let coords = turn_coordinates(task);
    let mut events_plan = Vec::new();
    let extra = match effective_status {
        "settled" => {
            let text = truncate_utf8(
                &terminal_text(&effective_result, "text", ""),
                MAX_MEMBER_TEXT_BYTES,
                TRUNCATED_REPLY_NOTICE,
            );
            if is_pass_text(&text) {
                json!({"message_event_id": null, "passed": true})
            } else {
                let message_event_id = format!("dmessage:{digest}");
                events_plan.push(EventPlan {
                    event_id: message_event_id.clone(),
                    kind: "message.member".to_owned(),
                    actor: member_actor_value(member),
                    payload: payload_with(&coords, json!({"text": text})),
                    authority_gateway_id: room.authority_gateway_id.clone(),
                    authority_epoch: room.authority_epoch,
                });
                json!({"message_event_id": message_event_id, "passed": false})
            }
        }
        "failed" => {
            let error = terminal_text(&effective_result, "error", "member turn failed");
            let supplied = match &effective_result {
                Value::Object(object) => object
                    .get("reason_code")
                    .or_else(|| object.get("reason"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty() && value.len() <= 64)
                    .map(str::to_owned),
                _ => None,
            };
            let reason_code = supplied.unwrap_or_else(|| "member_error".to_owned());
            json!({"error": error, "reason_code": reason_code})
        }
        "cancelled" => {
            let reason = if newer_same_thread {
                "superseded_by_newer_user_event".to_owned()
            } else {
                terminal_text(&effective_result, "reason", "member turn cancelled")
            };
            json!({"reason": reason})
        }
        "deferred" => json!({
            "execution_generation": execution_generation.unwrap_or_default(),
            "reason": terminal_text(&effective_result, "reason", "member_unavailable"),
        }),
        _ => unreachable!("status validated above"),
    };
    let terminal_kind = format!("turn.{effective_status}");
    events_plan.push(EventPlan {
        event_id: terminal_event_id,
        kind: terminal_kind.clone(),
        actor: json!({"kind": "gateway", "id": room.authority_gateway_id}),
        payload: {
            let mut merged = coords.clone();
            merged.insert("seen_through_seq".to_owned(), json!(task.seen_through_seq));
            if let Some(extra) = extra.as_object() {
                for (key, value) in extra {
                    merged.insert(key.clone(), value.clone());
                }
            }
            Value::Object(merged)
        },
        authority_gateway_id: room.authority_gateway_id.clone(),
        authority_epoch: room.authority_epoch,
    });
    Ok(PublicationPlan {
        task_id: task.task_id.clone(),
        terminal_kind,
        events: events_plan,
    })
}

/// Conversation delta / turn coordinates helper for room status rows.
pub fn member_is_peer(member: &DiscussionMember) -> bool {
    member.is_peer() || member.peer_id().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_sqlite::{append_hosted_room_event, create_hosted_room};

    fn setup_room(root: &std::path::Path) -> HostedRoomRecord {
        std::fs::create_dir_all(root).unwrap();
        create_hosted_room(
            root,
            "room",
            "Release room",
            r#"[{"member_id":"ada","profile":"research","handle":"ada"},{"member_id":"linus","profile":"build","handle":"linus"}]"#,
            "install:gw",
            10.0,
        )
        .unwrap()
    }

    fn append(
        root: &std::path::Path,
        event_id: &str,
        kind: &str,
        actor: Value,
        payload: Value,
        now: f64,
    ) -> HostedRoomEvent {
        append_hosted_room_event(
            root,
            "room",
            event_id,
            kind,
            &actor.to_string(),
            &payload.to_string(),
            "install:gw",
            1,
            None,
            now,
        )
        .unwrap()
    }

    #[test]
    fn roster_validation_and_mentions_are_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("p");
        let record = setup_room(&root);
        let members = validate_room(&record, &["research".into(), "build".into()]).unwrap();
        assert_eq!(members.len(), 2);
        let picked = resolve_mentions(&["@linus please check"], &members, true);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].member_id, "linus");
        assert_eq!(resolve_mentions(&["hello"], &members, true).len(), 2);
        assert!(resolve_mentions(&["@all hello"], &members, false).len() == 2);
        assert_eq!(resolve_mentions(&["@all hello"], &members, false).len(), 2);
        let duplicate = json!([
            {"member_id":"a","profile":"a","handle":"x"},
            {"member_id":"a","profile":"b","handle":"y"}
        ]);
        assert!(validate_roster(&duplicate, &["a".into(), "b".into()]).is_err());
        let reserved = json!([
            {"member_id":"a","profile":"a","handle":"all"},
            {"member_id":"b","profile":"b","handle":"y"}
        ]);
        assert!(validate_roster(&reserved, &["a".into(), "b".into()]).is_err());
    }

    #[test]
    fn planner_mentions_pass_rounds_caps_and_continue_budget() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("p");
        let record = setup_room(&root);
        let profiles = vec!["research".to_owned(), "build".to_owned()];
        let context = json!({"purpose":"Ship", "notes":"Be brief", "routing":"everyone", "lead_member_id":""});
        let user = append(
            &root,
            "user:1",
            "message.user",
            json!({"kind":"user","id":"desktop"}),
            json!({"text":"@linus check CI", "thread_id":"t1"}),
            11.0,
        );
        let decision = plan_next_task(
            &record,
            std::slice::from_ref(&user),
            &context,
            &profiles,
            &DiscussionLimits::default(),
        )
        .unwrap();
        assert_eq!(decision.status, DecisionStatus::Task);
        let task = decision.task.unwrap();
        assert_eq!(task.target_member_id, "linus");
        assert_eq!(task.round_index, 0);
        assert!(task.prompt.contains("Ship"));
        assert!(task.turn_id.starts_with("d1.r0.p0.s1.m"));
        assert!(task.task_id.starts_with("dtask:"));
        // Same log produces the identical plan.
        let replay = plan_next_task(
            &record,
            std::slice::from_ref(&user),
            &context,
            &profiles,
            &DiscussionLimits::default(),
        )
        .unwrap();
        assert_eq!(replay.task.unwrap().task_id, task.task_id);

        // A settled pass does not publish a reply and advances the watermark; no peers cited => settled.
        append_events(&root, &user, &task);
        let events = hermes_sqlite::read_hosted_room_events(&root, "room", 0, 100).unwrap();
        let settled = plan_next_task(
            &record,
            &events,
            &context,
            &profiles,
            &DiscussionLimits::default(),
        )
        .unwrap();
        assert_eq!(settled.status, DecisionStatus::Settled);
        assert_eq!(settled.reason, "silent_round");

        // A bounded activity pauses the discussion; Continue reopens it once.
        append(
            &root,
            "activity-1",
            "room.activity",
            json!({"kind":"gateway","id":"install:gw"}),
            json!({"status":"bounded","reason_code":"max_rounds","discussion_event_id":user.event_id,"thread_id":"t1"}),
            50.0,
        );
        let events = hermes_sqlite::read_hosted_room_events(&root, "room", 0, 100).unwrap();
        assert_eq!(
            paused_discussion(&events, &user.event_id),
            Some(("t1".to_owned(), 1))
        );
        append(
            &root,
            "continue-1",
            "room.continued",
            json!({"kind":"gateway","id":"install:gw"}),
            json!({"discussion_event_id":user.event_id,"thread_id":"t1","grant":1}),
            60.0,
        );
        let events = hermes_sqlite::read_hosted_room_events(&root, "room", 0, 100).unwrap();
        assert_eq!(paused_discussion(&events, &user.event_id), None);
        // A stop after the discussion fences Continue permanently.
        append(
            &root,
            "stop-1",
            "room.stop_requested",
            json!({"kind":"gateway","id":"install:gw"}),
            json!({"cancel_id":"stop-1"}),
            70.0,
        );
        let events = hermes_sqlite::read_hosted_room_events(&root, "room", 0, 100).unwrap();
        let after_stop = plan_next_task(
            &record,
            &events,
            &context,
            &profiles,
            &DiscussionLimits::default(),
        )
        .unwrap();
        assert_eq!(after_stop.status, DecisionStatus::Idle);
        assert_eq!(turn_round("d1.r2.p1.s4.m0123456789abcdef01234567"), Some(2));
        assert_eq!(turn_round("not-a-turn"), None);
    }

    fn append_events(root: &std::path::Path, user: &HostedRoomEvent, task: &DiscussionTaskPlan) {
        append(
            root,
            &format!("terminal-{}", task.task_id),
            "turn.settled",
            json!({"kind":"gateway","id":"install:gw"}),
            json!({
                "discussion_event_id": task.discussion_event_id,
                "member_id": task.target_member_id,
                "member_index": task.member_index,
                "round_index": task.round_index,
                "task_id": task.task_id,
                "thread_id": task.thread_id,
                "turn_id": task.turn_id,
                "seen_through_seq": task.seen_through_seq,
                "message_event_id": null,
                "passed": true,
            }),
            12.0,
        );
        let _ = user;
    }

    fn publication_task() -> DiscussionTaskPlan {
        DiscussionTaskPlan {
            room_id: "room".to_owned(),
            task_id: "dtask:abc123".to_owned(),
            thread_id: "t1".to_owned(),
            turn_id: "d1.r0.p0.s1.m0123456789abcdef01234567".to_owned(),
            topic: "Release room".to_owned(),
            target_member_id: "ada".to_owned(),
            target_profile: "research".to_owned(),
            prompt: "prompt".to_owned(),
            source_event_seq: 1,
            discussion_event_id: "user-1".to_owned(),
            member_index: 0,
            round_index: 0,
            seen_through_seq: 1,
            prompt_digest: "d".repeat(64),
        }
    }

    #[test]
    fn publication_plan_settles_passes_direct_pass_and_superseded_results() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("p");
        setup_room(&root);
        append(
            &root,
            "user-1",
            "message.user",
            json!({"kind":"user","id":"desktop"}),
            json!({"thread_id":"t1","text":"@ada please ship"}),
            11.0,
        );
        let profiles = vec!["research".to_owned(), "build".to_owned()];
        let room = hermes_sqlite::hosted_room_record(&root, "room")
            .unwrap()
            .unwrap();
        let events = hermes_sqlite::read_hosted_room_events(&root, "room", 0, 100).unwrap();
        let task = publication_task();
        let plan = plan_publication(
            &room,
            &events,
            &task,
            "settled",
            &json!({"text": "hello"}),
            Some(1),
            &profiles,
        )
        .unwrap();
        assert_eq!(plan.terminal_kind, "turn.settled");
        assert_eq!(plan.events.len(), 2);
        assert_eq!(plan.events[0].event_id, "dmessage:abc123");
        assert_eq!(plan.events[0].kind, "message.member");
        assert_eq!(plan.events[0].payload["text"], "hello");
        assert_eq!(plan.events[1].event_id, "dterminal:abc123");
        assert_eq!(plan.events[1].payload["passed"], false);
        assert_eq!(plan.events[1].payload["seen_through_seq"], 1);
        assert_eq!(plan.events[1].actor["kind"], "gateway");

        // Ordinary pass publishes only the terminal event.
        let mut unaddressed = task.clone();
        unaddressed.target_member_id = "linus".to_owned();
        unaddressed.target_profile = "build".to_owned();
        unaddressed.member_index = 1;
        unaddressed.task_id = "dtask:def456".to_owned();
        let passed = plan_publication(
            &room,
            &events,
            &unaddressed,
            "settled",
            &json!({"text": "(pass)"}),
            Some(1),
            &profiles,
        )
        .unwrap();
        assert_eq!(passed.events.len(), 1);
        assert_eq!(passed.events[0].payload["passed"], true);
        assert!(passed.events[0].payload["message_event_id"].is_null());

        // A directly addressed member returning pass becomes a failed publication.
        let direct_pass = plan_publication(
            &room,
            &events,
            &task,
            "settled",
            &json!({"text": "(pass)"}),
            Some(1),
            &profiles,
        );
        let direct_pass = direct_pass.unwrap();
        assert_eq!(direct_pass.terminal_kind, "turn.failed");
        assert!(
            direct_pass.events[0].payload["error"]
                .as_str()
                .unwrap()
                .contains("directly addressed")
        );

        // Deferral requires an execution generation and uses the generation-scoped event id.
        assert!(
            plan_publication(
                &room,
                &events,
                &task,
                "deferred",
                &json!({"reason": "member_unavailable"}),
                None,
                &profiles,
            )
            .is_err()
        );
        let deferred = plan_publication(
            &room,
            &events,
            &task,
            "deferred",
            &json!({"reason": "member_unavailable"}),
            Some(2),
            &profiles,
        )
        .unwrap();
        assert_eq!(deferred.events[0].event_id, "ddeferred:abc123:g2");
        assert_eq!(deferred.events[0].payload["execution_generation"], 2);

        // A newer user event in the same thread supersedes a late result with cancellation.
        append(
            &root,
            "user-2",
            "message.user",
            json!({"kind":"user","id":"desktop"}),
            json!({"thread_id":"t1","text":"never mind"}),
            12.0,
        );
        let events = hermes_sqlite::read_hosted_room_events(&root, "room", 0, 100).unwrap();
        let superseded = plan_publication(
            &room,
            &events,
            &task,
            "settled",
            &json!({"text": "late"}),
            Some(1),
            &profiles,
        )
        .unwrap();
        assert_eq!(superseded.terminal_kind, "turn.cancelled");
        assert_eq!(superseded.events.len(), 1);
        assert_eq!(
            superseded.events[0].payload["reason"],
            "superseded_by_newer_user_event"
        );
    }
}

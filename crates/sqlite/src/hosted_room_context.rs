//! Hosted-room purpose, shared notes and routing settings (`room.context_set`).
//!
//! Mirrors the bounded room-settings half of upstream `gateway/hosted_room_context.py` and
//! `session_rules/hosted_rooms.py`: settings live in one replayable room event, omitted routing
//! fields keep their current values, and read-back returns the four-field context record.

use std::path::Path;

use rusqlite::OptionalExtension;
use serde_json::{Value, json};

use crate::hosted_room_log::{
    HostedRoomEvent, HostedRoomRecord, append_hosted_room_event, hosted_room_record, open_room_db,
};

pub const CONTEXT_EVENT_KIND: &str = "room.context_set";
pub const _CONTEXT_ACTOR_ID: &str = "room-control";
pub const MAX_PURPOSE_CHARS: usize = 500;
pub const MAX_NOTES_BYTES: usize = 4 * 1024;
pub const ROUTING_MODES: [&str; 3] = ["everyone", "lead", "auto"];

const EMPTY_CONTEXT: [(&str, &str); 4] = [
    ("purpose", ""),
    ("notes", ""),
    ("routing", "everyone"),
    ("lead_member_id", ""),
];

/// Normalize one room settings record; purpose and notes may be empty (clears them).
pub fn validate_context(
    purpose: &str,
    notes: &str,
    routing: &str,
    lead_member_id: &str,
) -> Result<Value, String> {
    let purpose = purpose.split_whitespace().collect::<Vec<_>>().join(" ");
    let notes = notes.trim();
    if purpose.chars().count() > MAX_PURPOSE_CHARS {
        return Err(format!(
            "purpose must be at most {MAX_PURPOSE_CHARS} characters"
        ));
    }
    if notes.len() > MAX_NOTES_BYTES {
        return Err(format!("notes must be at most {MAX_NOTES_BYTES} bytes"));
    }
    if !ROUTING_MODES.contains(&routing) {
        return Err("routing must be 'everyone', 'lead' or 'auto'".to_owned());
    }
    if routing == "lead" && lead_member_id.trim().is_empty() {
        return Err("lead routing needs a lead_member_id".to_owned());
    }
    let lead = if routing == "lead" {
        lead_member_id.trim()
    } else {
        ""
    };
    Ok(json!({
        "purpose": purpose,
        "notes": notes,
        "routing": routing,
        "lead_member_id": lead,
    }))
}

/// Normalize a stored context payload; missing fields take the empty defaults.
pub fn context_from_payload(payload: Option<&Value>) -> Value {
    let mut context = serde_json::Map::new();
    for (key, default) in EMPTY_CONTEXT {
        let value = payload
            .and_then(|payload| payload.get(key))
            .and_then(Value::as_str)
            .unwrap_or(default);
        context.insert(key.to_owned(), json!(value));
    }
    Value::Object(context)
}

pub fn room_context(
    profile_root: &Path,
    room_id: &str,
    before_seq: Option<i64>,
) -> Result<Value, String> {
    let connection = open_room_db(profile_root)?;
    let payload: Option<String> = match before_seq {
        Some(seq) => connection
            .query_row(
                "SELECT payload_json FROM hosted_room_events WHERE room_id = ?1 \
                 AND kind = ?2 AND seq < ?3 ORDER BY seq DESC LIMIT 1",
                rusqlite::params![room_id, CONTEXT_EVENT_KIND, seq],
                |row| row.get(0),
            )
            .optional(),
        None => connection
            .query_row(
                "SELECT payload_json FROM hosted_room_events WHERE room_id = ?1 \
                 AND kind = ?2 ORDER BY seq DESC LIMIT 1",
                rusqlite::params![room_id, CONTEXT_EVENT_KIND],
                |row| row.get(0),
            )
            .optional(),
    }
    .map_err(|error| error.to_string())?;
    let payload = payload
        .map(|text| serde_json::from_str::<Value>(&text))
        .transpose()
        .map_err(|_| "room context payload is invalid".to_owned())?;
    Ok(context_from_payload(payload.as_ref()))
}

fn seated_members(room: &HostedRoomRecord) -> Vec<String> {
    serde_json::from_str::<Value>(&room.members_json)
        .ok()
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|member| {
            member
                .get("member_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub fn set_hosted_room_context(
    profile_root: &Path,
    room_id: &str,
    event_id: &str,
    purpose: &str,
    notes: &str,
    routing: Option<&str>,
    lead_member_id: Option<&str>,
    expected_gateway_id: &str,
    expected_epoch: i64,
    now: f64,
) -> Result<(HostedRoomRecord, HostedRoomEvent, Value), String> {
    let actor_json = json!({"kind": "system", "id": "room-control"}).to_string();
    for _attempt in 0..3 {
        let room = hosted_room_record(profile_root, room_id)?
            .ok_or_else(|| "hosted room not found".to_owned())?;
        if room.disbanded_at.is_some() {
            return Err("hosted room was disbanded".to_owned());
        }
        if room.authority_gateway_id != expected_gateway_id
            || room.authority_epoch != expected_epoch
        {
            return Err("hosted room authority changed".to_owned());
        }
        let current = room_context(profile_root, room_id, None)?;
        let current_routing = current
            .get("routing")
            .and_then(Value::as_str)
            .unwrap_or("everyone");
        let current_lead = current
            .get("lead_member_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let routing = routing.unwrap_or(current_routing);
        let lead_member_id = lead_member_id.unwrap_or(current_lead);
        let context = validate_context(purpose, notes, routing, lead_member_id)?;
        if routing == "lead" {
            let lead = context["lead_member_id"].as_str().unwrap_or("");
            if !seated_members(&room).iter().any(|member| member == lead) {
                return Err("lead_member_id must be a seated member".to_owned());
            }
        }
        let payload_json = context.to_string();
        match append_hosted_room_event(
            profile_root,
            room_id,
            event_id,
            CONTEXT_EVENT_KIND,
            &actor_json,
            &payload_json,
            expected_gateway_id,
            expected_epoch,
            Some(room.next_seq - 1),
            now,
        ) {
            Ok(event) => {
                let room = hosted_room_record(profile_root, room_id)?
                    .ok_or_else(|| "hosted room not found".to_owned())?;
                return Ok((room, event, context));
            }
            Err(error) if error == "room log cursor mismatch" => continue,
            Err(error) => return Err(error),
        }
    }
    Err("The room kept changing; try setting context again.".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosted_room_log::create_hosted_room;

    #[test]
    fn context_validation_routing_and_replay() {
        assert_eq!(
            validate_context("  Ship   releases ", " notes ", "everyone", "m1").unwrap(),
            json!({"purpose": "Ship releases", "notes": "notes", "routing": "everyone", "lead_member_id": ""})
        );
        assert!(validate_context("x", "", "lead", "").is_err());
        assert!(validate_context("x", "", "bogus", "").is_err());
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("p");
        std::fs::create_dir_all(&root).unwrap();
        create_hosted_room(
            &root,
            "room",
            "Room",
            r#"[{"member_id":"m1","profile":"p","handle":"p"}]"#,
            "gw",
            10.0,
        )
        .unwrap();
        let (_, event, context) = set_hosted_room_context(
            &root,
            "room",
            "ctx-1",
            "Ship",
            "notes",
            Some("lead"),
            Some("m1"),
            "gw",
            1,
            11.0,
        )
        .unwrap();
        assert_eq!(event.kind, CONTEXT_EVENT_KIND);
        assert_eq!(context["routing"], "lead");
        assert_eq!(event.payload_json, context.to_string());
        // Omitted routing keeps the lead; a retried save returns the stored event.
        let (_, retried, context) = set_hosted_room_context(
            &root, "room", "ctx-1", "Ship", "notes", None, None, "gw", 1, 12.0,
        )
        .unwrap();
        assert_eq!(retried.seq, event.seq);
        assert_eq!(context["lead_member_id"], "m1");
        let (_, _, updated) = set_hosted_room_context(
            &root,
            "room",
            "ctx-2",
            "Ship",
            "notes",
            Some("everyone"),
            None,
            "gw",
            1,
            13.0,
        )
        .unwrap();
        assert_eq!(updated["lead_member_id"], "");
        assert_eq!(
            room_context(&root, "room", None).unwrap()["routing"],
            "everyone"
        );
        assert_eq!(
            room_context(&root, "room", Some(2)).unwrap()["routing"],
            "lead"
        );
    }
}

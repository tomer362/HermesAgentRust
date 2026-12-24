//! Discord global slash-command registry sync, ported from upstream
//! `plugins/platforms/discord/adapter_command_sync.py`.
//!
//! Canonical command payloads are compared against Discord's stored registry and only changed
//! commands are mutated: obsolete commands are deleted first (an upsert over the 100-command cap
//! fails the whole sync), unchanged commands are left alone, patchable changes use PATCH and
//! install/permission/context changes use the full upsert (which overwrites same-name commands).

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

use super::DiscordPlatform;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct CommandSyncSummary {
    pub total: usize,
    pub unchanged: usize,
    pub updated: usize,
    pub recreated: usize,
    pub created: usize,
    pub deleted: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CommandMutation {
    Delete { id: String, name: String },
    Create { payload: Value },
    Edit { id: String, payload: Value },
    Recreate { payload: Value },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommandSyncPlan {
    pub mutations: Vec<CommandMutation>,
    pub summary: CommandSyncSummary,
}

fn int_value(value: Option<&Value>, default: i64) -> i64 {
    value.and_then(Value::as_i64).unwrap_or(default)
}

fn normalized_permissions(value: Option<&Value>) -> Value {
    match value {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(text)) => Value::String(text.clone()),
        Some(Value::Number(number)) => Value::String(number.to_string()),
        Some(other) => Value::String(other.to_string()),
    }
}

fn sorted_ints(value: Option<&Value>) -> Value {
    let Some(items) = value.and_then(Value::as_array) else {
        return Value::Null;
    };
    let mut numbers: Vec<i64> = items.iter().filter_map(Value::as_i64).collect();
    if numbers.is_empty() {
        return Value::Null;
    }
    numbers.sort_unstable();
    Value::Array(numbers.into_iter().map(|number| json!(number)).collect())
}

fn canonical_option(payload: &Value) -> Value {
    let choices = payload
        .get("choices")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.is_object())
                .map(|choice| {
                    json!({
                        "name": choice.get("name").and_then(Value::as_str).unwrap_or(""),
                        "value": choice.get("value").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let options = payload
        .get("options")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.is_object())
                .map(canonical_option)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let channel_types = payload
        .get("channel_types")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({
        "type": int_value(payload.get("type"), 0),
        "name": payload.get("name").and_then(Value::as_str).unwrap_or(""),
        "description": payload.get("description").and_then(Value::as_str).unwrap_or(""),
        "required": payload.get("required").and_then(Value::as_bool).unwrap_or(false),
        "autocomplete": payload.get("autocomplete").and_then(Value::as_bool).unwrap_or(false),
        "choices": choices,
        "channel_types": channel_types,
        "min_value": payload.get("min_value").cloned().unwrap_or(Value::Null),
        "max_value": payload.get("max_value").cloned().unwrap_or(Value::Null),
        "min_length": payload.get("min_length").cloned().unwrap_or(Value::Null),
        "max_length": payload.get("max_length").cloned().unwrap_or(Value::Null),
        "options": options,
    })
}

/// Reduce a command payload to the semantic fields this gateway manages.
pub fn canonical_command_payload(payload: &Value) -> Value {
    let options = payload
        .get("options")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.is_object())
                .map(canonical_option)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({
        "type": int_value(payload.get("type"), 1).max(1),
        "name": payload.get("name").and_then(Value::as_str).unwrap_or(""),
        "description": payload.get("description").and_then(Value::as_str).unwrap_or(""),
        "default_member_permissions": normalized_permissions(payload.get("default_member_permissions")),
        "dm_permission": payload.get("dm_permission").and_then(Value::as_bool).unwrap_or(true),
        "nsfw": payload.get("nsfw").and_then(Value::as_bool).unwrap_or(false),
        "contexts": sorted_ints(payload.get("contexts")),
        "integration_types": sorted_ints(payload.get("integration_types")),
        "options": options,
    })
}

fn command_key(payload: &Value) -> (i64, String) {
    (
        int_value(payload.get("type"), 1).max(1),
        payload
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase(),
    )
}

/// The fields Discord's PATCH global-command route supports.
pub fn patchable_command_payload(payload: &Value) -> Value {
    let canonical = canonical_command_payload(payload);
    json!({
        "name": canonical.get("name").cloned().unwrap_or(json!("")),
        "description": canonical.get("description").cloned().unwrap_or(json!("")),
        "options": canonical.get("options").cloned().unwrap_or(json!([])),
    })
}

fn without_unmanaged_install_fields(mut current: Value, desired: &Value) -> Value {
    if let Some(object) = current.as_object_mut() {
        for field in ["contexts", "integration_types"] {
            if desired.get(field).is_none_or(Value::is_null) {
                object.insert(field.to_owned(), Value::Null);
            }
        }
    }
    current
}

fn merge_patch(current: &Value, patch: &Value) -> Value {
    let mut merged = current.as_object().cloned().unwrap_or_default();
    if let Some(patch) = patch.as_object() {
        for (key, value) in patch {
            merged.insert(key.clone(), value.clone());
        }
    }
    Value::Object(merged)
}

/// Diff desired global commands against Discord's stored registry.
pub fn plan_command_sync(desired: &[Value], existing: &[Value]) -> CommandSyncPlan {
    let mut existing_by_key: BTreeMap<(i64, String), (String, Value)> = BTreeMap::new();
    for command in existing {
        let Some(id) = command.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        existing_by_key.insert(command_key(command), (id, command.clone()));
    }
    let mut desired_by_key: BTreeMap<(i64, String), Value> = BTreeMap::new();
    for payload in desired {
        desired_by_key.insert(command_key(payload), payload.clone());
    }
    let mut mutations = Vec::new();
    let mut summary = CommandSyncSummary {
        total: desired.len(),
        ..CommandSyncSummary::default()
    };
    // Delete obsolete commands first so an upsert cannot push the live total over Discord's cap.
    let obsolete: Vec<(i64, String)> = existing_by_key
        .keys()
        .filter(|key| !desired_by_key.contains_key(*key))
        .cloned()
        .collect();
    for key in obsolete {
        if let Some((id, command)) = existing_by_key.remove(&key) {
            mutations.push(CommandMutation::Delete {
                id,
                name: command
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            });
            summary.deleted += 1;
        }
    }
    for (key, desired_payload) in desired_by_key {
        let desired_canonical = canonical_command_payload(&desired_payload);
        let Some((id, current)) = existing_by_key.remove(&key) else {
            mutations.push(CommandMutation::Create {
                payload: desired_canonical,
            });
            summary.created += 1;
            continue;
        };
        let current_canonical = without_unmanaged_install_fields(
            canonical_command_payload(&current),
            &desired_canonical,
        );
        if current_canonical == desired_canonical {
            summary.unchanged += 1;
            continue;
        }
        let patchable = patchable_command_payload(&desired_payload);
        if merge_patch(&current_canonical, &patchable) == desired_canonical {
            mutations.push(CommandMutation::Edit {
                id,
                payload: patchable,
            });
            summary.updated += 1;
        } else {
            mutations.push(CommandMutation::Recreate {
                payload: desired_canonical,
            });
            summary.recreated += 1;
        }
    }
    CommandSyncPlan { mutations, summary }
}

/// Execute a safe global slash-command sync against Discord's REST API.
pub async fn sync_global_commands(
    platform: &DiscordPlatform,
    desired: &[Value],
) -> Result<CommandSyncSummary, String> {
    let bot_id = platform
        .bot()
        .map(|bot| bot.id)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "Discord application ID is unavailable for slash command sync".to_owned())?;
    let path = format!("applications/{bot_id}/commands");
    let existing = platform
        .request(reqwest::Method::GET, &path, None, Duration::from_secs(30))
        .await
        .map_err(|error| error.to_string())?;
    let existing = existing.as_array().cloned().unwrap_or_default();
    let plan = plan_command_sync(desired, &existing);
    for mutation in plan.mutations {
        match mutation {
            CommandMutation::Delete { id, .. } => {
                platform
                    .request(
                        reqwest::Method::DELETE,
                        &format!("{path}/{id}"),
                        None,
                        Duration::from_secs(30),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
            }
            CommandMutation::Create { payload } | CommandMutation::Recreate { payload } => {
                platform
                    .request(
                        reqwest::Method::POST,
                        &path,
                        Some(&payload),
                        Duration::from_secs(30),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
            }
            CommandMutation::Edit { id, payload } => {
                platform
                    .request(
                        reqwest::Method::PATCH,
                        &format!("{path}/{id}"),
                        Some(&payload),
                        Duration::from_secs(30),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
    }
    Ok(plan.summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(name: &str, description: &str) -> Value {
        json!({"type": 1, "name": name, "description": description})
    }

    #[test]
    fn canonicalization_normalizes_permissions_contexts_and_options() {
        let payload = json!({
            "id": "1",
            "name": "Ping",
            "description": "Pong",
            "type": 1,
            "default_member_permissions": 8,
            "contexts": [2, 1],
            "integration_types": [1, 0],
            "options": [{
                "type": 3,
                "name": "target",
                "description": "who",
                "required": true,
                "choices": [{"name": "a", "value": "a"}]
            }],
            "extra_ignored": true,
        });
        let canonical = canonical_command_payload(&payload);
        assert_eq!(canonical["default_member_permissions"], json!("8"));
        assert_eq!(canonical["contexts"], json!([1, 2]));
        assert_eq!(canonical["integration_types"], json!([0, 1]));
        assert_eq!(canonical["dm_permission"], json!(true));
        assert_eq!(canonical["nsfw"], json!(false));
        assert_eq!(canonical["options"][0]["required"], json!(true));
        assert!(canonical.get("id").is_none());
        assert!(canonical.get("extra_ignored").is_none());
    }

    #[test]
    fn plan_deletes_first_creates_edits_recreates_and_skips_unchanged() {
        let desired = vec![
            command("new", "fresh"),
            command("same", "unchanged"),
            command("edit", "new description"),
            json!({"type": 1, "name": "perm", "description": "x", "default_member_permissions": "8"}),
        ];
        let existing = vec![
            json!({"id": "1", "name": "obsolete", "description": "old"}),
            json!({"id": "2", "name": "same", "description": "unchanged"}),
            json!({"id": "3", "name": "edit", "description": "old description"}),
            json!({"id": "4", "name": "perm", "description": "x"}),
        ];
        let plan = plan_command_sync(&desired, &existing);
        assert_eq!(plan.summary.deleted, 1);
        assert_eq!(plan.summary.created, 1);
        assert_eq!(plan.summary.unchanged, 1);
        assert_eq!(plan.summary.updated, 1);
        assert_eq!(plan.summary.recreated, 1);
        assert_eq!(plan.summary.total, 4);
        // Delete must run before any upsert.
        assert!(
            matches!(&plan.mutations[0], CommandMutation::Delete { id, name } if id == "1" && name == "obsolete")
        );
        assert!(
            plan.mutations
                .iter()
                .any(|m| matches!(m, CommandMutation::Edit { id, .. } if id == "3"))
        );
        assert!(
            plan.mutations.iter().any(
                |m| matches!(m, CommandMutation::Create { payload } if payload["name"] == "new")
            )
        );
        assert!(plan.mutations.iter().any(
            |m| matches!(m, CommandMutation::Recreate { payload } if payload["name"] == "perm")
        ));
    }

    #[test]
    fn patchable_edits_do_not_trigger_recreate_for_unmanaged_install_fields() {
        let desired = vec![command("ping", "pong")];
        let existing = vec![json!({
            "id": "7", "name": "ping", "description": "pong",
            "contexts": [0, 1], "integration_types": [0]
        })];
        let plan = plan_command_sync(&desired, &existing);
        assert_eq!(plan.summary.unchanged, 1);
        assert!(plan.mutations.is_empty());
    }
}

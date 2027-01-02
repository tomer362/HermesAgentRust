//! Hosted connector tool-name codec and search/describe/execute merge helpers.
//!
//! Mirrors upstream `tools/connectors/gateway/names.py`, `tools/connectors/search.py`,
//! `tools/connectors/gateway/merge.py` and the model-parameter half of
//! `tools/connectors/gateway/files.py` at the pinned commit.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

pub const CONNECTOR_NAME_PREFIX: &str = "connectors__";
/// Planner sentinel, not a callable connector name (`tools/connectors/gateway/names.py`).
pub const CONNECTOR_BATCH_SENTINEL: &str = "connectors__execute";
pub const FILE_INPUT_NOTE: &str = "Pass a local file path.";
pub const NOT_SET_UP: &str = "not_set_up";
pub const SIGN_IN_EXPIRED: &str = "sign_in_expired";
pub const UNREACHABLE: &str = "unreachable";
const NOT_SET_UP_MESSAGE: &str = "Hosted connectors are not set up for this user yet. Call manage_connections to connect the app first; that sets them up.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectorName {
    pub raw: String,
    pub connector: String,
    pub tool: String,
}

pub fn is_connector_name(name: &str) -> bool {
    name.starts_with(CONNECTOR_NAME_PREFIX)
}

pub fn parse_connector_name(name: &str) -> Option<ConnectorName> {
    let mut parts = name.splitn(3, "__");
    let prefix = parts.next()?;
    let connector = parts.next()?;
    let tool = parts.next()?;
    if prefix != "connectors" || connector.is_empty() || tool.is_empty() {
        return None;
    }
    Some(ConnectorName {
        raw: name.to_owned(),
        connector: connector.to_owned(),
        tool: tool.to_owned(),
    })
}

pub fn format_connector_name(connector: &str, tool: &str) -> String {
    let prefix = format!("{}_", connector.to_ascii_uppercase());
    let tool = tool.strip_prefix(&prefix).unwrap_or(tool);
    format!("{CONNECTOR_NAME_PREFIX}{connector}__{tool}")
}

/// Conventional prefixed vendor slug first, then the literal tool slug.
pub fn vendor_slug_candidates(connector: &str, tool: &str) -> [String; 2] {
    [
        format!("{}_{}", connector.to_ascii_uppercase(), tool),
        tool.to_owned(),
    ]
}

/// A connector tool discovered through `tool_search`: composed model name, connector slug,
/// vendor tool slug, description and model-facing parameter schema.
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectorCatalogEntry {
    pub name: String,
    pub connector: String,
    pub slug: String,
    pub description: String,
    pub parameters: Value,
}

/// Convert a gateway `v1/connectors/search` response into per-query entry groups, mirroring
/// `connector_entries_by_group`: schemas must be an object and results a list, result groups
/// correlate by position (an echoed useCase mismatch skips that group), and composed-name
/// collisions keep the first slug unless only the later slug reaches the composed name.
pub fn connector_entries_by_group(
    queries: &[String],
    payload: &Value,
) -> Option<Vec<Vec<ConnectorCatalogEntry>>> {
    let mut per_query: Vec<Vec<ConnectorCatalogEntry>> = vec![Vec::new(); queries.len()];
    if payload.is_null() || payload.as_object().is_some_and(|object| object.is_empty()) {
        return Some(per_query);
    }
    let object = payload.as_object()?;
    let schemas = object.get("schemas").and_then(Value::as_object)?;
    let groups = object.get("results").and_then(Value::as_array)?;
    for (position, group) in groups.iter().take(queries.len()).enumerate() {
        let Some(group) = group.as_object() else {
            continue;
        };
        let echoed = group
            .get("useCase")
            .or_else(|| group.get("use_case"))
            .and_then(Value::as_str);
        if echoed.is_some_and(|echoed| !echoed.is_empty() && echoed != queries[position]) {
            continue;
        }
        let slugs: Vec<&str> = group
            .get("tools")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut picked: Vec<ConnectorCatalogEntry> = Vec::new();
        let mut positions: HashMap<String, usize> = HashMap::new();
        for slug in slugs {
            let Some(schema) = schemas.get(slug).and_then(Value::as_object) else {
                continue;
            };
            let Some(raw_connector) = schema.get("connector").and_then(Value::as_str) else {
                continue;
            };
            let connector = raw_connector.to_ascii_lowercase();
            let name = format_connector_name(&connector, slug);
            if let Some(&prior) = positions.get(&name) {
                let prior_slug = picked[prior].slug.as_str();
                if prior_slug == slug {
                    continue;
                }
                let bare = name.splitn(3, "__").nth(2).unwrap_or(slug);
                let reaches = vendor_slug_candidates(&connector, bare);
                if slug != reaches[0].as_str() {
                    continue;
                }
                let description = schema
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let parameters = model_parameters(
                    schema
                        .get("inputSchema")
                        .or_else(|| schema.get("input_schema"))
                        .unwrap_or(&Value::Null),
                );
                picked[prior] = ConnectorCatalogEntry {
                    name: name.clone(),
                    connector: raw_connector.to_owned(),
                    slug: slug.to_owned(),
                    description,
                    parameters,
                };
                continue;
            }
            let description = schema
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let parameters = model_parameters(
                schema
                    .get("inputSchema")
                    .or_else(|| schema.get("input_schema"))
                    .unwrap_or(&Value::Null),
            );
            positions.insert(name.clone(), picked.len());
            picked.push(ConnectorCatalogEntry {
                name,
                connector: raw_connector.to_owned(),
                slug: slug.to_owned(),
                description,
                parameters,
            });
        }
        per_query[position] = picked;
    }
    Some(per_query)
}

/// The model-facing parameters for one connector tool schema: `file_uploadable` nodes become
/// plain path strings with the upstream note.
pub fn model_parameters(input_schema: &Value) -> Value {
    if !input_schema.is_object() {
        return json!({});
    }
    as_model_schema(input_schema)
}

fn as_model_schema(node: &Value) -> Value {
    match node {
        Value::Array(items) => Value::Array(items.iter().map(as_model_schema).collect()),
        Value::Object(map) => {
            if map.get("file_uploadable") == Some(&Value::Bool(true)) {
                let desc = map
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                let description = if desc.is_empty() {
                    FILE_INPUT_NOTE.to_owned()
                } else {
                    format!("{desc} {FILE_INPUT_NOTE}")
                };
                return json!({"type": "string", "description": description});
            }
            Value::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), as_model_schema(value)))
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

/// Build the `tools` map returned by `tool_describe` for composed connector names from a
/// gateway `v1/connectors/schemas` response (`{schemas: {slug: {connector, tool, description,
/// inputSchema}}}`).
pub fn describe_tools_from_schemas(names: &[String], payload: &Value) -> Map<String, Value> {
    let schemas = payload
        .get("schemas")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut tools = Map::new();
    for name in names {
        let Some(parsed) = parse_connector_name(name) else {
            continue;
        };
        let candidates = vendor_slug_candidates(&parsed.connector, &parsed.tool);
        let Some(schema) = candidates
            .iter()
            .find_map(|slug| schemas.get(slug).and_then(Value::as_object))
        else {
            continue;
        };
        let description = schema
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let parameters = model_parameters(
            schema
                .get("inputSchema")
                .or_else(|| schema.get("input_schema"))
                .unwrap_or(&Value::Null),
        );
        tools.insert(
            name.clone(),
            json!({"description": description, "parameters": parameters}),
        );
    }
    tools
}

/// The `connectors` field tool_search/tool_describe attach when the hosted leg fails.
pub fn connectors_unavailable(failure: &str, verb: &str, names: Option<&[String]>) -> Value {
    if failure == NOT_SET_UP {
        let hint = format!(
            "{NOT_SET_UP_MESSAGE} Hosted apps (Gmail, Calendar, Notion and more) are then searchable. If the request is better served by the tools above, use those instead."
        );
        let mut field = json!({"status": NOT_SET_UP, "hint": hint});
        if let Some(names) = names.filter(|names| !names.is_empty()) {
            field["names"] = json!(names);
        }
        return field;
    }
    let mut hint = format!(
        "Hosted connector tools could not be {verb} right now. Do not conclude the app is missing."
    );
    if failure == SIGN_IN_EXPIRED {
        hint.push_str(" The user must sign in to Nous again.");
    }
    let mut field = json!({"status": "unavailable", "reason": failure, "hint": hint});
    if let Some(names) = names.filter(|names| !names.is_empty()) {
        field["names"] = json!(names);
    }
    field
}

pub fn error_entry(index: usize, name: &str, code: &str, message: &str) -> Value {
    json!({
        "index": index,
        "name": name,
        "error": {"code": code, "message": message},
    })
}

/// Preserve original call positions, fill unclaimed slots, and report counts
/// (`tools/connectors/gateway/merge.py::assemble_results`).
pub fn assemble_results(total: usize, entries: Vec<Value>) -> Value {
    let mut slots: Vec<Option<Value>> = vec![None; total];
    for entry in entries {
        let Some(index) = entry
            .get("index")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
        else {
            continue;
        };
        if index < slots.len() && slots[index].is_none() {
            slots[index] = Some(entry);
        }
    }
    let results: Vec<Value> = slots
        .into_iter()
        .enumerate()
        .map(|(position, slot)| {
            slot.unwrap_or_else(|| {
                error_entry(
                    position,
                    "",
                    "PROVIDER_ERROR",
                    "No result was produced for this call.",
                )
            })
        })
        .collect();
    let error_count = results
        .iter()
        .filter(|entry| entry.get("error").is_some())
        .count();
    json!({
        "results": results,
        "success_count": results.len() - error_count,
        "error_count": error_count,
        "total_count": results.len(),
    })
}

/// Map an execute failure code to its product/backend family
/// (`tools/connectors/gateway/wire.py::EXECUTE_ERROR_CODES`).
pub fn execute_error_family(code: &str) -> Option<&'static str> {
    match code {
        "TOOL_NOT_ALLOWED"
        | "CONNECTION_REQUIRED"
        | "CONNECTION_EXPIRED"
        | "ALIAS_REQUIRED"
        | "ALIAS_UNKNOWN"
        | "INVALID_ARGUMENTS"
        | "TOOL_NOT_FOUND" => Some("product"),
        "PROVIDER_ERROR"
        | "PROVIDER_RATE_LIMITED"
        | "PROVIDER_TIMEOUT"
        | "POLICY_UNAVAILABLE"
        | "GATEWAY_ERROR" => Some("backend"),
        _ => None,
    }
}

/// Whether a 400 execute response says the gateway predates the single-call body and wants the
/// legacy `tools` array form.
pub fn rejects_single_call_form(body: &Value) -> bool {
    let Some(object) = body.as_object() else {
        return false;
    };
    if let Some(issues) = object.get("issues").and_then(Value::as_array) {
        for issue in issues {
            if issue
                .get("path")
                .and_then(Value::as_array)
                .and_then(|path| path.first())
                .and_then(Value::as_str)
                == Some("tools")
            {
                return true;
            }
        }
    }
    let envelope = object.get("error").and_then(Value::as_object);
    let code = envelope
        .and_then(|envelope| envelope.get("code"))
        .or_else(|| object.get("code"))
        .and_then(Value::as_str);
    if code != Some("VALIDATION_ERROR") {
        return false;
    }
    let text = envelope.unwrap_or(object);
    let combined = format!(
        "{} {}",
        text.get("message")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        text.get("details")
            .and_then(Value::as_str)
            .unwrap_or_default()
    );
    combined.contains("tools")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connector_names_round_trip_and_reject_malformed() {
        assert!(is_connector_name("connectors__gmail__SEND"));
        assert!(is_connector_name("connectors__execute"));
        assert!(parse_connector_name("connectors__execute").is_none());
        let parsed = parse_connector_name("connectors__gmail__SEND").unwrap();
        assert_eq!(parsed.connector, "gmail");
        assert_eq!(parsed.tool, "SEND");
        assert_eq!(
            format_connector_name("gmail", "GMAIL_SEND"),
            "connectors__gmail__SEND"
        );
        assert_eq!(
            vendor_slug_candidates("gmail", "SEND"),
            ["GMAIL_SEND".to_owned(), "SEND".to_owned()]
        );
        assert!(parse_connector_name("connectors__execute").is_none());
        assert!(parse_connector_name("connectors__gmail__").is_none());
        assert!(parse_connector_name("other__gmail__SEND").is_none());
    }

    #[test]
    fn search_merge_correlates_groups_and_resolves_collisions() {
        let payload = json!({
            "results": [
                {"useCase": "mail", "tools": ["SEND", "GMAIL_SEND", "GMAIL_READ"]},
                {"useCase": "other", "tools": ["IGNORED"]},
                {"useCase": "calendar", "tools": ["EVENT"]},
            ],
            "schemas": {
                "SEND": {"connector": "Gmail", "description": "send mail", "inputSchema": {}},
                "GMAIL_SEND": {"connector": "Gmail", "description": "prefixed send", "inputSchema": {"type": "object", "properties": {"file": {"file_uploadable": true, "description": "Attach"}}}},
                "GMAIL_READ": {"connector": "gmail", "description": "read mail", "inputSchema": {}},
                "EVENT": {"connector": "calendar", "description": "create event"},
            },
        });
        let groups = connector_entries_by_group(
            &[
                "mail".to_owned(),
                "ignored".to_owned(),
                "calendar".to_owned(),
            ],
            &payload,
        )
        .unwrap();
        assert_eq!(groups[0].len(), 2);
        assert_eq!(groups[0][0].name, "connectors__gmail__SEND");
        assert_eq!(groups[0][0].connector, "Gmail");
        assert_eq!(groups[0][0].description, "prefixed send");
        assert_eq!(
            groups[0][0].parameters["properties"]["file"],
            json!({"type": "string", "description": "Attach Pass a local file path."})
        );
        assert_eq!(groups[0][1].name, "connectors__gmail__READ");
        assert!(groups[1].is_empty());
        assert_eq!(groups[2][0].name, "connectors__calendar__EVENT");
        assert!(
            connector_entries_by_group(&["x".to_owned()], &json!({}))
                .unwrap()
                .iter()
                .all(Vec::is_empty)
        );
        assert!(connector_entries_by_group(&["x".to_owned()], &json!({"results": []})).is_none());

        let described = describe_tools_from_schemas(
            &[
                "connectors__gmail__SEND".to_owned(),
                "connectors__missing__X".to_owned(),
            ],
            &json!({"schemas": {"GMAIL_SEND": {"description": "send mail", "inputSchema": {"type": "object", "properties": {"to": {"type": "string"}}}}}}),
        );
        assert_eq!(described.len(), 1);
        assert_eq!(
            described["connectors__gmail__SEND"]["description"],
            "send mail"
        );
        assert_eq!(
            described["connectors__gmail__SEND"]["parameters"]["properties"]["to"]["type"],
            "string"
        );
    }

    #[test]
    fn assemble_results_preserves_positions_and_fills_missing_slots() {
        let value = assemble_results(
            3,
            vec![
                json!({"index": 2, "name": "c", "response": 3}),
                json!({"index": 0, "name": "a", "error": {"code": "X", "message": "bad"}}),
            ],
        );
        assert_eq!(value["total_count"], 3);
        assert_eq!(value["success_count"], 1);
        assert_eq!(value["error_count"], 2);
        assert_eq!(value["results"][0]["name"], "a");
        assert_eq!(value["results"][1]["error"]["code"], "PROVIDER_ERROR");
        assert_eq!(value["results"][2]["response"], 3);
    }
}

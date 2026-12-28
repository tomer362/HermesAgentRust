//! Direct host-registry polling for `mcp.interactive.pending` cards.
//!
//! The TUI normally receives MCP form/consent prompts as server requests (`clarify`/`approval`),
//! but host-registry fallback requests (`sampling/createMessage`, `elicitation/create`) are also
//! exposed through `mcp.interactive.pending/respond/cancel`. This module keeps the parsing,
//! bounded text summary and safe consent rules pure so the state machine and renderer stay
//! deterministic and unit-testable.

use serde_json::{Map, Value, json};

const MAX_TEXT_CHARS: usize = 500;

fn bounded(text: &str, max_chars: usize) -> String {
    let single_line: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = single_line.trim();
    if trimmed.chars().count() > max_chars {
        trimmed.chars().take(max_chars).collect()
    } else {
        trimmed.to_owned()
    }
}

fn schema_fields(schema: &Value) -> Vec<String> {
    let Some(object) = schema.as_object() else {
        return Vec::new();
    };
    let required: Vec<&str> = object
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let Some(properties) = object.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    properties
        .iter()
        .map(|(name, spec)| {
            let kind = spec.get("type").and_then(Value::as_str).unwrap_or("value");
            let is_required = required.iter().any(|required| *required == name);
            format!(
                "{name}: {kind}{}",
                if is_required { " (required)" } else { "" }
            )
        })
        .collect()
}

/// Mirror of the tools crate's conservative safe-consent rule: no required fields -> `{}`,
/// one required boolean -> `true`, one required enum/oneOf containing `allow_once` -> that value.
/// Anything else returns `None` (the card only offers decline/cancel rather than fabricating input).
pub fn safe_consent_content(schema: &Value) -> Option<Value> {
    let schema = schema.as_object()?;
    let props = schema.get("properties").and_then(Value::as_object);
    let required = schema.get("required").and_then(Value::as_array);
    let required = match required {
        None => return Some(json!({})),
        Some(items) if items.is_empty() => return Some(json!({})),
        Some(items) if items.len() != 1 => return None,
        Some(items) => items,
    };
    let field = required.first()?.as_str()?;
    let spec = props?.get(field)?.as_object()?;
    if spec.get("type").and_then(Value::as_str) == Some("boolean") {
        return Some(json!({ field: true }));
    }
    let choices: Vec<&str> = spec
        .get("enum")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .or_else(|| {
            spec.get("oneOf").and_then(Value::as_array).map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("const")?.as_str())
                    .collect()
            })
        })
        .unwrap_or_default();
    if choices.contains(&"allow_once") {
        Some(json!({ field: "allow_once" }))
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpInteractiveRequest {
    pub id: String,
    pub server: String,
    pub method: String,
    pub params: Value,
}

/// Parse `mcp.interactive.pending` response rows, ignoring malformed entries fail-closed.
pub fn parse_pending_requests(value: &Value) -> Vec<McpInteractiveRequest> {
    value
        .get("requests")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let object = item.as_object()?;
                    let id = object.get("id")?.as_str()?.trim().to_owned();
                    let server = object
                        .get("server")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .trim()
                        .to_owned();
                    let method = object.get("method")?.as_str()?.trim().to_owned();
                    if id.is_empty() || method.is_empty() {
                        return None;
                    }
                    Some(McpInteractiveRequest {
                        id,
                        server,
                        method,
                        params: object
                            .get("params")
                            .cloned()
                            .unwrap_or_else(|| Value::Object(Map::new())),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpInteractiveUi {
    pub request: McpInteractiveRequest,
}

impl McpInteractiveUi {
    pub fn new(request: McpInteractiveRequest) -> Self {
        Self { request }
    }

    pub fn is_elicitation(&self) -> bool {
        self.request.method == "elicitation/create"
    }

    pub fn is_sampling(&self) -> bool {
        self.request.method == "sampling/createMessage"
    }

    pub fn title(&self) -> String {
        if self.is_elicitation() {
            "MCP elicitation".to_owned()
        } else if self.is_sampling() {
            "MCP sampling".to_owned()
        } else {
            "MCP request".to_owned()
        }
    }

    pub fn message(&self) -> Option<String> {
        self.request
            .params
            .get("message")
            .and_then(Value::as_str)
            .map(|text| bounded(text, MAX_TEXT_CHARS))
            .filter(|text| !text.is_empty())
    }

    /// Semantic lines for the prompt card; the UI wraps them to the available width.
    pub fn body_lines(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "server: {} · method: {}",
            bounded(&self.request.server, 80),
            bounded(&self.request.method, 80)
        )];
        if let Some(message) = self.message() {
            lines.push(message);
        }
        if self.is_elicitation() {
            let params = &self.request.params;
            let mode = params.get("mode").and_then(Value::as_str).unwrap_or("form");
            if mode == "url" {
                if let Some(url) = params.get("url").and_then(Value::as_str) {
                    lines.push(format!("URL: {}", bounded(url, MAX_TEXT_CHARS)));
                }
                lines.push(
                    "URL-mode consent must be completed on a host surface; decline or cancel here."
                        .to_owned(),
                );
            } else {
                let schema = params.get("requestedSchema").cloned().unwrap_or(json!({}));
                let fields = schema_fields(&schema);
                if fields.is_empty() {
                    lines.push("form fields: none".to_owned());
                } else {
                    lines.push(format!("fields: {}", fields.join(", ")));
                }
                if self.accept_result().is_none() {
                    lines.push(
                        "This form needs typed input; decline or cancel here and answer on the full surface."
                            .to_owned(),
                    );
                }
            }
        } else if self.is_sampling() {
            if let Some(messages) = self
                .request
                .params
                .get("messages")
                .and_then(Value::as_array)
            {
                lines.push(format!("messages: {}", messages.len()));
                if let Some(text) = messages.iter().find_map(|message| {
                    let content = message.get("content")?;
                    content
                        .get("text")
                        .and_then(Value::as_str)
                        .or_else(|| content.as_str())
                }) {
                    lines.push(format!("prompt: {}", bounded(text, 200)));
                }
            }
            if let Some(max_tokens) = self
                .request
                .params
                .get("maxTokens")
                .or_else(|| self.request.params.get("max_tokens"))
                .and_then(Value::as_u64)
            {
                lines.push(format!("maxTokens: {max_tokens}"));
            }
            lines.push(
                "This host card cannot compose a sampling reply; press c to cancel.".to_owned(),
            );
        }
        lines
    }

    /// Safe accept payload for form elicitation when the schema allows a boolean/allow_once
    /// consent; URL mode and sampling never accept from this TUI card.
    pub fn accept_result(&self) -> Option<Value> {
        if !self.is_elicitation() {
            return None;
        }
        if self
            .request
            .params
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("form")
            == "url"
        {
            return None;
        }
        let schema = self
            .request
            .params
            .get("requestedSchema")
            .cloned()
            .unwrap_or(json!({}));
        safe_consent_content(&schema).map(|content| json!({"action": "accept", "content": content}))
    }

    pub fn decline_result(&self) -> Option<Value> {
        self.is_elicitation().then(|| json!({"action": "decline"}))
    }

    pub fn cancel_result(&self) -> Option<Value> {
        self.is_elicitation().then(|| json!({"action": "cancel"}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_parsing_and_safe_consent_are_bounded() {
        let rows = parse_pending_requests(&json!({
            "requests": [
                {"id": "mcp-host-1", "server": "srv", "method": "sampling/createMessage",
                 "params": {"messages": [{"role": "user", "content": {"type": "text", "text": "hi"}}], "maxTokens": 5}},
                {"id": "mcp-host-2", "server": "srv", "method": "elicitation/create",
                 "params": {"mode": "form", "message": "Approve?", "requestedSchema": {
                     "type": "object", "properties": {"approved": {"type": "boolean"}}, "required": ["approved"]}}},
                {"id": "", "server": "bad", "method": "x", "params": {}},
                {"server": "missing-id"}
            ]
        }));
        assert_eq!(rows.len(), 2);
        let sampling = McpInteractiveUi::new(rows[0].clone());
        assert!(sampling.is_sampling());
        assert!(sampling.accept_result().is_none());
        assert!(sampling.decline_result().is_none());
        assert!(
            sampling
                .body_lines()
                .iter()
                .any(|line| line.contains("maxTokens: 5"))
        );
        let elicitation = McpInteractiveUi::new(rows[1].clone());
        assert_eq!(
            elicitation.accept_result(),
            Some(json!({"action": "accept", "content": {"approved": true}}))
        );
        assert_eq!(
            elicitation.decline_result(),
            Some(json!({"action": "decline"}))
        );

        let free_form = McpInteractiveUi::new(McpInteractiveRequest {
            id: "3".to_owned(),
            server: "srv".to_owned(),
            method: "elicitation/create".to_owned(),
            params: json!({"mode": "form", "requestedSchema": {
                "type": "object", "properties": {"card": {"type": "string"}}, "required": ["card"]
            }}),
        });
        assert!(free_form.accept_result().is_none());
        let url = McpInteractiveUi::new(McpInteractiveRequest {
            id: "4".to_owned(),
            server: "srv".to_owned(),
            method: "elicitation/create".to_owned(),
            params: json!({"mode": "url", "url": "https://example.test/auth"}),
        });
        assert!(url.accept_result().is_none());
        assert!(
            url.body_lines()
                .iter()
                .any(|line| line.contains("https://example.test/auth"))
        );
    }
}

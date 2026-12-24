//! Editor MCP selection validation and credential-free fingerprinting.
//!
//! Mirrors the bounded policy half of upstream `gateway/session_local_mcp.py`: an editor supplies
//! `mcpServers` on `session/new`, `session/load`, `session/resume` or `session/fork`, and the
//! gateway validates the selection, stores only a canonical fingerprint plus server names, and
//! refuses an implicit credential swap on attach. Transport argv/headers never appear in responses,
//! logs or replay state.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::protocol::{RpcError, acp_invalid_params};

pub const MAX_EDITOR_MCP_SERVERS: usize = 16;
pub const MAX_EDITOR_MCP_BYTES: usize = 65_536;
const MAX_SERVER_NAME_CHARS: usize = 128;

/// Validated editor MCP selection. Only names and the canonical fingerprint are retained.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorMcpSelection {
    pub names: Vec<String>,
    pub fingerprint: String,
}

impl EditorMcpSelection {
    pub fn meta(&self) -> Value {
        json!({
            "servers": self.names,
            "fingerprint": self.fingerprint,
        })
    }
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let fields = entries
                .into_iter()
                .map(|(key, value)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canonical_json(value)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{fields}}}")
        }
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn invalid(detail: &str) -> RpcError {
    acp_invalid_params(format!("invalid params: mcpServers {detail}"))
}

fn validate_name(raw: &Value, field: &str) -> Result<String, RpcError> {
    let Some(text) = raw.as_str() else {
        return Err(invalid(&format!("{field} must be a string")));
    };
    let text = text.trim();
    if text.is_empty() || text.chars().count() > MAX_SERVER_NAME_CHARS || text.contains('\0') {
        return Err(invalid(&format!("{field} is invalid")));
    }
    Ok(text.to_owned())
}

fn validate_key_values(value: Option<&Value>, field: &str) -> Result<(), RpcError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(());
    };
    let Some(items) = value.as_array() else {
        return Err(invalid(&format!("{field} must be a list")));
    };
    for item in items {
        let Some(object) = item.as_object() else {
            return Err(invalid(&format!("{field} entries must be objects")));
        };
        validate_name(
            object.get("name").unwrap_or(&Value::Null),
            &format!("{field}.name"),
        )?;
        if !object.get("value").is_some_and(Value::is_string) {
            return Err(invalid(&format!("{field}.value must be a string")));
        }
    }
    Ok(())
}

fn validate_server(spec: &Value) -> Result<String, RpcError> {
    let Some(object) = spec.as_object() else {
        return Err(invalid("entries must be objects"));
    };
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("stdio");
    let name = validate_name(object.get("name").unwrap_or(&Value::Null), "server.name")?;
    match kind {
        "stdio" => {
            let command = object
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|command| !command.is_empty())
                .ok_or_else(|| invalid("stdio server requires a command"))?;
            if command.contains('\0') {
                return Err(invalid("stdio command is invalid"));
            }
            if let Some(args) = object.get("args").filter(|value| !value.is_null()) {
                let Some(args) = args.as_array() else {
                    return Err(invalid("stdio args must be a list"));
                };
                if args.iter().any(|arg| !arg.is_string()) {
                    return Err(invalid("stdio args must be strings"));
                }
            }
            validate_key_values(object.get("env"), "env")?;
        }
        "http" | "sse" => {
            let url = object
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .ok_or_else(|| invalid("remote server requires a url"))?;
            let lowered = url.to_ascii_lowercase();
            if !(lowered.starts_with("http://") || lowered.starts_with("https://")) {
                return Err(invalid("remote server url must use http or https"));
            }
            validate_key_values(object.get("headers"), "headers")?;
        }
        _ => return Err(invalid("server type must be stdio, http or sse")),
    }
    Ok(name)
}

/// Validate an ACP `mcpServers` array and compute its canonical fingerprint.
///
/// Empty (or null/absent handled by the caller) yields an empty selection. Malformed specs fail
/// closed with `-32602`; error messages never echo transport argv, env values or headers.
pub fn validate_editor_mcp(value: &Value) -> Result<EditorMcpSelection, RpcError> {
    let Some(items) = value.as_array() else {
        return Err(invalid("must be a list"));
    };
    if items.len() > MAX_EDITOR_MCP_SERVERS {
        return Err(invalid(&format!(
            "may name at most {MAX_EDITOR_MCP_SERVERS} servers"
        )));
    }
    if items.is_empty() {
        return Ok(EditorMcpSelection {
            names: Vec::new(),
            fingerprint: empty_fingerprint(),
        });
    }
    let canonical = canonical_json(value);
    if canonical.len() > MAX_EDITOR_MCP_BYTES {
        return Err(invalid(&format!(
            "serialized list exceeds {MAX_EDITOR_MCP_BYTES} bytes"
        )));
    }
    let mut names = Vec::with_capacity(items.len());
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let name = validate_server(item)?;
        if !seen.insert(name.clone()) {
            return Err(invalid("names must be unique"));
        }
        names.push(name);
    }
    let digest = Sha256::digest(canonical.as_bytes());
    let fingerprint = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(EditorMcpSelection { names, fingerprint })
}

pub fn empty_fingerprint() -> String {
    let digest = Sha256::digest(b"[]");
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Validate only the shape of an incoming `editor` object (`{mcp_servers: [...]}`) used by
/// gateway resume/attach seams. Extra keys are ignored, matching upstream's `validate_editor`.
pub fn validate_editor_mcp_object(editor: &Value) -> Result<Option<EditorMcpSelection>, RpcError> {
    let Some(object) = editor.as_object() else {
        return Err(acp_invalid_params(
            "invalid params: editor must be an object",
        ));
    };
    let Some(servers) = object.get("mcp_servers") else {
        return Ok(None);
    };
    if servers.is_null() {
        return Ok(None);
    }
    if !servers.is_array() {
        return Err(acp_invalid_params(
            "invalid params: editor.mcp_servers must be a list",
        ));
    }
    Ok(Some(validate_editor_mcp(servers)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_stdio_and_remote_servers_and_hashes_canonically() {
        let first = json!([
            {"name": "fs", "command": "npx", "args": ["-y", "server"]},
            {"type": "http", "name": "docs", "url": "https://example.test/mcp", "headers": [{"name": "X-Key", "value": "secret"}]}
        ]);
        let second = json!([
            {"args": ["-y", "server"], "command": "npx", "name": "fs"},
            {"headers": [{"value": "secret", "name": "X-Key"}], "url": "https://example.test/mcp", "name": "docs", "type": "http"}
        ]);
        let a = validate_editor_mcp(&first).unwrap();
        let b = validate_editor_mcp(&second).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.names, vec!["fs", "docs"]);
        assert!(!format!("{a:?}").contains("secret"));
        assert!(!a.meta().to_string().contains("secret"));
    }

    #[test]
    fn rejects_duplicates_oversize_bad_transport_and_secret_echo() {
        let duplicate = json!([
            {"name": "a", "command": "one"},
            {"name": "a", "command": "two"}
        ]);
        assert!(validate_editor_mcp(&duplicate).is_err());
        let many: Vec<Value> = (0..17)
            .map(|index| json!({"name": format!("s{index}"), "command": "x"}))
            .collect();
        assert!(validate_editor_mcp(&Value::Array(many)).is_err());
        let bad = validate_editor_mcp(&json!([
            {"name": "web", "type": "http", "url": "file:///etc/passwd"}
        ]))
        .unwrap_err();
        assert!(!bad.message.contains("passwd"));
        let big = json!([
            {"name": "big", "command": "x", "args": ["a".repeat(MAX_EDITOR_MCP_BYTES)]}
        ]);
        assert!(validate_editor_mcp(&big).is_err());
        assert_eq!(
            validate_editor_mcp(&json!([])).unwrap().fingerprint,
            empty_fingerprint()
        );
    }

    #[test]
    fn editor_object_rejects_non_list_without_leaking_values() {
        let error =
            validate_editor_mcp_object(&json!({"mcp_servers": {"command": "secret"}})).unwrap_err();
        assert_eq!(error.code, -32602);
        assert!(!error.message.contains("secret"));
        assert!(
            validate_editor_mcp_object(&json!({"mcp_servers": null}))
                .unwrap()
                .is_none()
        );
    }
}

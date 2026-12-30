//! Editor MCP selection validation and credential-free fingerprinting.
//!
//! Mirrors the bounded policy half of upstream `gateway/session_local_mcp.py`: an editor supplies
//! `mcpServers` on `session/new`, `session/load`, `session/resume` or `session/fork`, and the
//! gateway validates the selection, stores a canonical fingerprint plus server names for the
//! public snapshot, and refuses an implicit credential swap on attach. Transport argv/headers/env
//! values never appear in responses, logs or replay state, but validated server specs are passed
//! through the runner seam so native turns can attach the selected editor servers.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::protocol::{RpcError, acp_invalid_params};

pub const MAX_EDITOR_MCP_SERVERS: usize = 16;
pub const MAX_EDITOR_MCP_BYTES: usize = 65_536;
const MAX_SERVER_NAME_CHARS: usize = 128;

/// Validated editor MCP selection exposed in responses/snapshots. Only names and the canonical
/// fingerprint are retained here.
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

/// One validated editor MCP server spec passed to the runner. `Debug` intentionally omits argv,
/// env values and header values so logs/errors cannot leak credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct EditorMcpServer {
    pub name: String,
    /// `stdio`, `http` or `sse`.
    pub transport: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub url: Option<String>,
    pub env: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
}

impl std::fmt::Debug for EditorMcpServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EditorMcpServer")
            .field("name", &self.name)
            .field("transport", &self.transport)
            .finish()
    }
}

impl EditorMcpServer {
    /// Convert to the profile `mcp_servers.<name>` config entry shape understood by
    /// `hermes_tools::mcp::manage::parse_entry_config`.
    pub fn to_config_entry(&self) -> Value {
        let mut map = Map::new();
        match self.transport.as_str() {
            "stdio" => {
                if let Some(command) = &self.command {
                    map.insert("command".to_owned(), json!(command));
                }
                if !self.args.is_empty() {
                    map.insert("args".to_owned(), json!(self.args));
                }
                if !self.env.is_empty() {
                    let env: Map<String, Value> = self
                        .env
                        .iter()
                        .map(|(name, value)| (name.clone(), json!(value)))
                        .collect();
                    map.insert("env".to_owned(), Value::Object(env));
                }
            }
            "http" | "sse" => {
                if let Some(url) = &self.url {
                    map.insert("url".to_owned(), json!(url));
                }
                if self.transport == "sse" {
                    map.insert("transport".to_owned(), json!("sse"));
                }
                if !self.headers.is_empty() {
                    let headers: Map<String, Value> = self
                        .headers
                        .iter()
                        .map(|(name, value)| (name.clone(), json!(value)))
                        .collect();
                    map.insert("headers".to_owned(), Value::Object(headers));
                }
            }
            _ => {}
        }
        Value::Object(map)
    }

    /// Credential-free display row for diagnostics/tests.
    pub fn meta(&self) -> Value {
        json!({ "name": self.name, "transport": self.transport })
    }
}

/// A validated editor MCP request: the public selection metadata plus parsed server specs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedEditorMcp {
    pub selection: EditorMcpSelection,
    pub servers: Vec<EditorMcpServer>,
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

fn parse_key_values(value: Option<&Value>, field: &str) -> Result<Vec<(String, String)>, RpcError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(invalid(&format!("{field} must be a list")));
    };
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let Some(object) = item.as_object() else {
            return Err(invalid(&format!("{field} entries must be objects")));
        };
        let name = validate_name(
            object.get("name").unwrap_or(&Value::Null),
            &format!("{field}.name"),
        )?;
        let Some(raw_value) = object.get("value").filter(|value| value.is_string()) else {
            return Err(invalid(&format!("{field}.value must be a string")));
        };
        let value = raw_value
            .as_str()
            .expect("value checked as string")
            .to_owned();
        if value.contains('\0') || name.contains('=') {
            return Err(invalid(&format!("{field} entry is invalid")));
        }
        parsed.push((name, value));
    }
    Ok(parsed)
}

fn parse_server_spec(spec: &Value) -> Result<EditorMcpServer, RpcError> {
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
            let mut args = Vec::new();
            if let Some(raw_args) = object.get("args").filter(|value| !value.is_null()) {
                let Some(items) = raw_args.as_array() else {
                    return Err(invalid("stdio args must be a list"));
                };
                for arg in items {
                    let Some(arg) = arg.as_str() else {
                        return Err(invalid("stdio args must be strings"));
                    };
                    if arg.contains('\0') {
                        return Err(invalid("stdio args must not contain NUL bytes"));
                    }
                    args.push(arg.to_owned());
                }
            }
            let env = parse_key_values(object.get("env"), "env")?;
            Ok(EditorMcpServer {
                name,
                transport: "stdio".to_owned(),
                command: Some(command.to_owned()),
                args,
                url: None,
                env,
                headers: Vec::new(),
            })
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
            if url.contains('\0') || url.contains(char::is_whitespace) {
                return Err(invalid("remote server url is invalid"));
            }
            let headers = parse_key_values(object.get("headers"), "headers")?;
            Ok(EditorMcpServer {
                name,
                transport: kind.to_owned(),
                command: None,
                args: Vec::new(),
                url: Some(url.to_owned()),
                env: Vec::new(),
                headers,
            })
        }
        _ => Err(invalid("server type must be stdio, http or sse")),
    }
}

/// Validate an ACP `mcpServers` array and return both public metadata and parsed server specs.
///
/// Empty (or null/absent handled by the caller) yields empty lists. Malformed specs fail closed
/// with `-32602`; error messages never echo transport argv, env values or headers.
pub fn validate_editor_mcp_config(value: &Value) -> Result<ValidatedEditorMcp, RpcError> {
    let Some(items) = value.as_array() else {
        return Err(invalid("must be a list"));
    };
    if items.len() > MAX_EDITOR_MCP_SERVERS {
        return Err(invalid(&format!(
            "may name at most {MAX_EDITOR_MCP_SERVERS} servers"
        )));
    }
    if items.is_empty() {
        return Ok(ValidatedEditorMcp {
            selection: EditorMcpSelection {
                names: Vec::new(),
                fingerprint: empty_fingerprint(),
            },
            servers: Vec::new(),
        });
    }
    let canonical = canonical_json(value);
    if canonical.len() > MAX_EDITOR_MCP_BYTES {
        return Err(invalid(&format!(
            "serialized list exceeds {MAX_EDITOR_MCP_BYTES} bytes"
        )));
    }
    let mut names = Vec::with_capacity(items.len());
    let mut servers = Vec::with_capacity(items.len());
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let server = parse_server_spec(item)?;
        if !seen.insert(server.name.clone()) {
            return Err(invalid("names must be unique"));
        }
        names.push(server.name.clone());
        servers.push(server);
    }
    let digest = Sha256::digest(canonical.as_bytes());
    let fingerprint = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(ValidatedEditorMcp {
        selection: EditorMcpSelection { names, fingerprint },
        servers,
    })
}

/// Validate an ACP `mcpServers` array and compute its canonical fingerprint.
pub fn validate_editor_mcp(value: &Value) -> Result<EditorMcpSelection, RpcError> {
    Ok(validate_editor_mcp_config(value)?.selection)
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
        let parsed = validate_editor_mcp_config(&first).unwrap();
        assert_eq!(parsed.servers[0].name, "fs");
        assert_eq!(parsed.servers[0].args, vec!["-y", "server"]);
        assert!(!format!("{:?}", parsed.servers).contains("secret"));
        assert!(!parsed.servers[1].to_config_entry().to_string().is_empty());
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

    #[test]
    fn parsed_editor_servers_convert_to_profile_mcp_config_entries() {
        let profile = tempfile::tempdir().unwrap();
        let parsed = validate_editor_mcp_config(&json!([
            {
                "type": "stdio",
                "name": "fs",
                "command": "npx",
                "args": ["-y", "server"],
                "env": [{"name": "TOKEN", "value": "secret-value"}]
            },
            {
                "type": "sse",
                "name": "docs",
                "url": "https://example.test/sse",
                "headers": [{"name": "Authorization", "value": "Bearer hidden"}]
            }
        ]))
        .unwrap();
        let stdio = hermes_tools::mcp::parse_entry_config(
            profile.path(),
            &parsed.servers[0].name,
            &parsed.servers[0].to_config_entry(),
            None,
        )
        .unwrap();
        assert_eq!(stdio.command.as_deref(), Some("npx"));
        assert_eq!(stdio.args, vec!["-y", "server"]);
        assert_eq!(
            stdio.env.get("TOKEN").map(String::as_str),
            Some("secret-value")
        );
        let remote = hermes_tools::mcp::parse_entry_config(
            profile.path(),
            &parsed.servers[1].name,
            &parsed.servers[1].to_config_entry(),
            None,
        )
        .unwrap();
        assert_eq!(remote.url.as_deref(), Some("https://example.test/sse"));
        assert_eq!(remote.transport.as_deref(), Some("sse"));
        assert_eq!(
            remote.headers.get("Authorization").map(String::as_str),
            Some("Bearer hidden")
        );
        assert_eq!(
            parsed.servers[0].meta(),
            json!({"name": "fs", "transport": "stdio"})
        );
    }
}

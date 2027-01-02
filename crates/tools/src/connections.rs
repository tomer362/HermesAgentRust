//! Model-facing `manage_connections` tool: hosted connector accounts and local MCP server
//! lifecycle actions.
//!
//! Mirrors upstream `tools/connectors/tool.py`, `tools/connectors/targets.py` and the bounded
//! pieces of `tools/connectors/managed.py` / `mcp.py` / `display.py` at the pinned commit:
//! the full schema, target/action/alias validation and error copy, hosted status/display/
//! connect/reconnect/rename routing through an injectable [`HostedConnectors`] gateway client,
//! and MCP `install`/`enable`/`authorize` through the injectable [`McpConnectorRuntime`]
//! (catalog probe/secret boundary, interactive OAuth start, live tool discovery).
//!
//! A concrete portal/gateway client lives in [`crate::hosted_connectors::PortalHostedConnectors`];
//! the default [`NoHostedConnectors`] still fails closed with upstream's "not available in this
//! session" error. Desktop connect/reconnect cards receive the minted links and state snapshots,
//! poll the per-account status route through an injectable watcher, and never return links to the
//! model. Gaps remaining: git-bootstrap catalog installs are unsupported, card authorize uses the
//! browser PKCE flow only (no device-flow selection), and the desktop card remains a single
//! bounded approval round-trip (the card's `env` map is forwarded to the install backend).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hermes_config::document as doc;
use serde_json::{Map, Value, json};

use crate::desktop_ui::{DesktopBackend, NoDesktop};
use crate::mcp::catalog::{list_catalog, list_catalog_in};
use crate::mcp::connector::{ConnectorOutcome, McpConnectorRuntime, RealMcpConnector};

pub const TOOL: &str = "manage_connections";

pub const CONNECTOR_ACTIONS: [&str; 5] = ["display", "status", "connect", "reconnect", "rename"];
pub const MCP_ACTIONS: [&str; 3] = ["install", "enable", "authorize"];
pub const ALL_ACTIONS: [&str; 8] = [
    "display",
    "status",
    "connect",
    "reconnect",
    "rename",
    "install",
    "enable",
    "authorize",
];
pub const ALIAS_PATTERN: &str = "^[a-z0-9][a-z0-9-]{0,31}$";

const TARGET_FIELDS: [&str; 4] = ["name", "mcp", "alias", "to"];
const OFF_DESKTOP_NOTE: &str = "The connector card shows only in the Hermes desktop app. Tell the user to connect apps from the desktop app or the portal.";
const CONNECT_NOTE: &str = "Show each connect_url to the user; they open it in a browser to authorize. Ask them to tell you when they are done, then check with action 'status'. Do not call connect again for the same app.";
const CARD_NOTE: &str = "Settled once. connected → use the app now; skipped → the user chose Not now, do not connect it or route around it; not_connected → ask the user what to do, never re-mint on your own. A later request from the USER for that same app is not a re-ask — run it. If you named an account, tell the user its name and that they can rename it.";
const STATUS_HINT: &str = "connected=false means calls to that connector will return CONNECTION_REQUIRED. Use action 'connect' to start an authorization. 'accounts' lists each account by its name (alias) and the vendor's label; address an unnamed account by its label. A retired account was replaced by a reconnect and is kept only for the record.";
const MCP_NOTE: &str = "Settled once; do not re-ask on your own for any target the user skipped or that timed out, but a later request from the USER for that same app is not a re-ask — run it. Enabled servers' tools are discovered by the MCP runtime and named under tools_listing. A target with discovery_error is configured but its tools are unavailable.";
const MCP_NO_CARD_NOTE: &str = "No connection card is drawn for this turn. Show any connect_url to the user so they open it in a browser, then ask them to say when they are done. Connected targets' tools are discovered by the MCP runtime and are named under tools_listing. A target with discovery_error is authorized but its tools are unavailable; retry discovery with manage_connections using that target's authorize or install action without asking for consent again. Do not re-ask on your own for skipped or timed-out targets, but a later request from the USER for that same app is not a re-ask — run it.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostedTarget {
    pub name: String,
    pub alias: Option<String>,
    pub to: Option<String>,
}

/// Injectable hosted-connector gateway client (Nous Tool Gateway / portal). The default
/// implementation is fail-closed (`available() == false`).
pub trait HostedConnectors: Send + Sync {
    fn available(&self) -> bool {
        false
    }

    /// Create a guest Nous identity on the first hosted action when the platform allows one.
    /// Returns failure copy for the model (`None` when an identity exists or none is needed).
    fn ensure_identity(&self) -> Option<String> {
        None
    }

    fn list_connectors(&self) -> Result<Vec<Value>, String> {
        Err("the hosted connector gateway is not available in this port".to_owned())
    }

    fn connections(
        &self,
        _targets: &[HostedTarget],
        _action: &str,
        _force: bool,
    ) -> Result<Vec<Value>, String> {
        Err("the hosted connector gateway is not available in this port".to_owned())
    }

    fn rename(&self, _connector: &str, _alias: &str, _to: &str) -> Result<Value, String> {
        Err("the hosted connector gateway is not available in this port".to_owned())
    }

    /// Portal account inventory (`GET /api/v1/connectors/accounts`). The default has no portal
    /// and fails closed; `status` treats a failure as "accounts unavailable" and still lists
    /// the connectors.
    fn list_accounts(&self) -> Result<Vec<Value>, String> {
        Err("the hosted connector portal is not available in this port".to_owned())
    }

    /// One account row (`GET /v1/connectors/accounts/{id}`), `None` when the gateway no longer
    /// knows it. Used by the desktop card watcher and reconnect repair polling.
    fn account_status(&self, _connection_id: &str) -> Result<Option<Value>, String> {
        Ok(None)
    }

    /// `POST /v1/connectors/search` for `tool_search` queries (`useCase` strings). Returns the
    /// gateway response object with `results` and `schemas`; errors are classified failure tokens
    /// (`not_set_up`, `sign_in_expired`, `unreachable`). Unavailable clients fail closed.
    fn search_connectors(&self, _queries: &[String]) -> Result<Value, String> {
        Err(crate::connector_search::NOT_SET_UP.to_owned())
    }

    /// `POST /v1/connectors/schemas` for composed connector names, returning
    /// `{"tools": {<composed name>: {"description", "parameters"}}}`.
    fn describe_connectors(&self, _names: &[String]) -> Result<Value, String> {
        Err(crate::connector_search::NOT_SET_UP.to_owned())
    }

    /// Execute one tool-search connector batch (`tool_call` connector entries). Returns the
    /// assembled `{results, success_count, error_count, total_count}` payload.
    fn execute_connector_calls(&self, calls: &[Value]) -> Result<Value, String> {
        let entries = calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                crate::connector_search::error_entry(
                    index,
                    call.get("name").and_then(Value::as_str).unwrap_or(""),
                    "TOOL_NOT_FOUND",
                    "Unknown tool: connectors are not available in this session.",
                )
            })
            .collect();
        Ok(crate::connector_search::assemble_results(
            calls.len(),
            entries,
        ))
    }
}

/// Default gateway client: no hosted connector service attached.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoHostedConnectors;

impl HostedConnectors for NoHostedConnectors {}

pub fn definition() -> Value {
    json!({
        "name": TOOL,
        "description": "Connect the user's app accounts and install MCP servers. Two kinds: a hosted connector account (Gmail, Notion, ...) served through the tool gateway, and a local MCP server from the bundled catalog. Many names exist on both sides, so the user's own words decide: a target is MCP only when the user asks for an MCP server, a local server or an install, or when the name exists only as a catalog entry; otherwise it is hosted. A target the other side owns is refused with the call that does work. Hosted: 'status' lists connectors, their accounts and whether each is connected. 'display' (desktop only; elsewhere returns status) shows every connector and waits for Continue (300 s); put slugs to suggest in 'connectors'. Returns connected/newly_connected (+timed_out); the user saw the list, so do not repeat it. 'connect' starts an authorization for apps the user names; use it when a hosted connector tool call returns CONNECTION_REQUIRED. 'reconnect' checks each one and repairs only what is not connected. 'rename' names or renames an account. Pass SEVERAL slugs in one call. In the desktop app, the terminal UI and the interactive CLI the call shows the user a card and blocks until every app is connected, skipped, or the deadline passes; the result lists each target as connected / skipped / not_connected and never carries a link. Where no card exists (a one-shot run, a scheduled job, a messaging platform) the result carries a connect_url per app for the USER to open in a browser (never open it yourself); ask them to say when they are done, then use 'status'. MCP: 'install' adds a catalog entry, 'enable' re-enables a disabled configured server, 'authorize' runs its OAuth. They show the user an approval card and block until it settles; where no card exists the target runs at once and the result says what happened, with a link for the user to open when one is needed. A connected server's tools are named in the result and are callable at once through tool_describe/tool_call. Never hand-edit mcp_servers config — always use this tool. After a skip or a timeout, do not re-ask on your own: continue without the app or ask in chat. A later request from the USER for that same app is not a re-ask — run it. This tool can NOT disconnect, delete, or revoke an account — that is deliberately user-only. When asked, say so and direct the user to the Nous Portal (their org's Connectors page) or the desktop app.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ALL_ACTIONS,
                    "description": "connect, reconnect and rename take hosted connector slugs only; install, enable and authorize take mcp:true targets only.",
                    "default": "status"
                },
                "connectors": {
                    "type": "array",
                    "items": {
                        "anyOf": [
                            {"type": "string"},
                            {
                                "type": "object",
                                "properties": {
                                    "name": {"type": "string"},
                                    "mcp": {"type": "boolean", "description": "true = a local MCP server from the catalog; absent, false or a bare slug = a hosted connector account."},
                                    "alias": {"type": "string", "description": "Hosted only: the account's name. connect: a new name adds another account of the app (pick a short lowercase name from the user's words, e.g. 'work'; ask the user if unsure); reconnect: repairs that account; rename: its current name (or its label when unnamed). One aliased target per call."},
                                    "to": {"type": "string", "pattern": ALIAS_PATTERN, "description": "rename only: the new name."}
                                },
                                "required": ["name"],
                                "additionalProperties": false
                            }
                        ]
                    },
                    "description": "Targets. REQUIRED for every action but status and display (e.g. [\"gmail\", {\"name\": \"linear\", \"mcp\": true}]); optional filter for status."
                },
                "force": {"type": "boolean", "description": "reconnect only: restart the authorization even if the app is connected (account switch)."}
            },
            "required": []
        }
    })
}

pub fn check_enabled(profile: &Path) -> bool {
    let source = crate::profile_config::read_config(profile).unwrap_or_default();
    let Ok(config) = doc::parse_document(&source) else {
        return true;
    };
    match doc::get_path(&config, "tools.connectors.enabled") {
        Ok(Some(Value::Bool(flag))) => *flag,
        Ok(Some(Value::String(text))) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        ),
        Ok(Some(Value::Number(number))) => number.as_f64().is_some_and(|value| value != 0.0),
        Ok(Some(Value::Null)) | Ok(None) | Err(_) => true,
        Ok(Some(_)) => true,
    }
}

fn python_repr(value: &str) -> String {
    format!("'{value}'")
}

fn value_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        Value::Bool(flag) => if *flag { "True" } else { "False" }.to_owned(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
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

fn bad_alias(key: &str, value: &str) -> Option<String> {
    let valid = {
        let bytes = value.as_bytes();
        !bytes.is_empty()
            && bytes.len() <= 32
            && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
            && bytes
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
    };
    (!valid).then(|| {
        format!(
            "{key} {} is not a valid account name: use 1-32 lowercase letters, digits or '-', starting with a letter or digit.",
            python_repr(value)
        )
    })
}

pub fn normalize_targets(raw: Option<&Value>) -> Result<(Vec<HostedTarget>, Vec<String>), String> {
    let Some(raw) = raw.filter(|value| !value.is_null()) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let items: Vec<&Value> = match raw {
        Value::String(_) | Value::Object(_) => vec![raw],
        Value::Array(items) => items.iter().collect(),
        _ => {
            return Err("'connectors' must be a list of names or {name, mcp} objects.".to_owned());
        }
    };
    let mut managed: Vec<HostedTarget> = Vec::new();
    let mut mcp: Vec<String> = Vec::new();
    for item in items {
        let (name, is_mcp, alias, to) = if let Some(object) = item.as_object() {
            let mut unknown: Vec<&str> = object
                .keys()
                .map(String::as_str)
                .filter(|key| !TARGET_FIELDS.contains(key))
                .collect();
            unknown.sort_unstable();
            if !unknown.is_empty() {
                return Err(format!(
                    "unknown target field(s) {}: a target is {{\"name\": \"<slug>\"}} or {{\"name\": \"<server>\", \"mcp\": true}}. Transport, URLs and credentials come from the catalog manifest, never from the call.",
                    unknown.join(", ")
                ));
            }
            let name = object
                .get("name")
                .map(value_string)
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            let is_mcp = truthy(object.get("mcp"));
            if is_mcp && (object.contains_key("alias") || object.contains_key("to")) {
                return Err(
                    "'alias' and 'to' name hosted connector accounts; an MCP target takes neither."
                        .to_owned(),
                );
            }
            let alias = object
                .get("alias")
                .filter(|value| !value.is_null())
                .map(|value| value_string(value).trim().to_owned());
            let to = object
                .get("to")
                .filter(|value| !value.is_null())
                .map(|value| value_string(value).trim().to_owned());
            (name, is_mcp, alias, to)
        } else {
            (value_string(item).trim().to_lowercase(), false, None, None)
        };
        if name.is_empty() {
            return Err("every target needs a non-empty 'name'.".to_owned());
        }
        if is_mcp {
            if !mcp.contains(&name) {
                mcp.push(name);
            }
            continue;
        }
        let target = HostedTarget { name, alias, to };
        if !managed
            .iter()
            .any(|existing| existing.name == target.name && existing.alias == target.alias)
        {
            managed.push(target);
        }
    }
    Ok((managed, mcp))
}

pub fn validate_action(action: &str, managed: &[HostedTarget], mcp: &[String]) -> Option<String> {
    if !ALL_ACTIONS.contains(&action) {
        return Some(format!(
            "action must be one of {}. {} apply to local MCP servers (targets {{\"name\": ..., \"mcp\": true}}); the rest apply to managed connectors. Disconnecting an account is done by the user in the Nous Portal dashboard, not through this tool.",
            ALL_ACTIONS.join(", "),
            MCP_ACTIONS.join(", ")
        ));
    }
    if MCP_ACTIONS.contains(&action) {
        if !managed.is_empty() {
            return Some(format!(
                "'{action}' is an MCP action: every target must carry \"mcp\": true (got managed connector(s) {}). Managed connectors use connect / reconnect / status.",
                managed
                    .iter()
                    .map(|target| target.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if mcp.is_empty() {
            return Some(format!(
                "'{action}' requires 'connectors': the MCP server name(s), e.g. [{{\"name\": \"linear\", \"mcp\": true}}]."
            ));
        }
    } else if !mcp.is_empty() {
        return Some(format!(
            "'{action}' is a managed-connector action; MCP targets ({}) use {}.",
            mcp.join(", "),
            MCP_ACTIONS.join(", ")
        ));
    }
    validate_accounts(action, managed)
}

fn validate_accounts(action: &str, managed: &[HostedTarget]) -> Option<String> {
    if action != "rename" && managed.iter().any(|target| target.to.is_some()) {
        return Some(
            "'to' is the new name of an account and applies to action rename only.".to_owned(),
        );
    }
    if action == "display" && managed.iter().any(|target| target.alias.is_some()) {
        return Some(
            "display takes connector slugs to suggest (e.g. [\"gmail\"]); accounts are named on connect."
                .to_owned(),
        );
    }
    if action == "rename" {
        let valid = managed.len() == 1
            && managed[0]
                .alias
                .as_deref()
                .is_some_and(|alias| !alias.is_empty())
            && managed[0].to.as_deref().is_some_and(|to| !to.is_empty());
        if !valid {
            return Some(
                "rename takes exactly one target {\"name\": \"<slug>\", \"alias\": \"<current name>\", \"to\": \"<new name>\"}. Use action status to list each connector's accounts."
                    .to_owned(),
            );
        }
        return bad_alias("to", managed[0].to.as_deref().unwrap_or(""));
    }
    if managed.len() > 1 && managed.iter().any(|target| target.alias.is_some()) {
        return Some(
            "a call with an 'alias' takes that one target only; name other accounts in separate calls."
                .to_owned(),
        );
    }
    if action == "reconnect" {
        return None;
    }
    managed
        .iter()
        .filter_map(|target| target.alias.as_deref())
        .find_map(|alias| bad_alias("alias", alias))
}

pub type WatchSleep = Arc<dyn Fn(u64) + Send + Sync>;

/// Bounded per-account polling knobs for the desktop card watcher. The defaults poll once per
/// second for at most ten ticks; tests inject a no-op sleeper and a scripted client.
#[derive(Clone)]
pub struct ConnectionWatch {
    pub attempts: usize,
    pub sleep: WatchSleep,
}

impl Default for ConnectionWatch {
    fn default() -> Self {
        Self {
            attempts: 10,
            sleep: Arc::new(|_| std::thread::sleep(std::time::Duration::from_secs(1))),
        }
    }
}

impl std::fmt::Debug for ConnectionWatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConnectionWatch")
            .field("attempts", &self.attempts)
            .finish_non_exhaustive()
    }
}

pub struct ConnectionsTool {
    pub profile: std::path::PathBuf,
    pub backend: Arc<dyn DesktopBackend>,
    pub hosted: Arc<dyn HostedConnectors>,
    pub watch: ConnectionWatch,
    pub mcp_connector: Arc<dyn McpConnectorRuntime>,
    pub catalog_root: Option<PathBuf>,
}

impl ConnectionsTool {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            backend: Arc::new(NoDesktop),
            hosted: Arc::new(NoHostedConnectors),
            watch: ConnectionWatch::default(),
            mcp_connector: Arc::new(RealMcpConnector::new()),
            catalog_root: None,
        }
    }

    pub fn with_backend(&self, backend: Arc<dyn DesktopBackend>) -> Self {
        Self {
            profile: self.profile.clone(),
            backend,
            hosted: Arc::clone(&self.hosted),
            watch: self.watch.clone(),
            mcp_connector: Arc::clone(&self.mcp_connector),
            catalog_root: self.catalog_root.clone(),
        }
    }

    pub fn with_hosted(&self, hosted: Arc<dyn HostedConnectors>) -> Self {
        Self {
            profile: self.profile.clone(),
            backend: Arc::clone(&self.backend),
            hosted,
            watch: self.watch.clone(),
            mcp_connector: Arc::clone(&self.mcp_connector),
            catalog_root: self.catalog_root.clone(),
        }
    }

    /// Inject the watcher budget and sleeper (tests use a zero-attempt or no-op sleeper).
    pub fn with_watch(&self, watch: ConnectionWatch) -> Self {
        Self {
            profile: self.profile.clone(),
            backend: Arc::clone(&self.backend),
            hosted: Arc::clone(&self.hosted),
            watch,
            mcp_connector: Arc::clone(&self.mcp_connector),
            catalog_root: self.catalog_root.clone(),
        }
    }

    /// Attach an injectable MCP connector backend (tests/embedders); preserves hosted/desktop.
    pub fn with_mcp_connector(&self, mcp_connector: Arc<dyn McpConnectorRuntime>) -> Self {
        Self {
            profile: self.profile.clone(),
            backend: Arc::clone(&self.backend),
            hosted: Arc::clone(&self.hosted),
            watch: self.watch.clone(),
            mcp_connector,
            catalog_root: self.catalog_root.clone(),
        }
    }

    /// Override the optional-MCP catalog directory for name validation (tests/embedders).
    pub fn with_catalog_root(&self, root: impl Into<PathBuf>) -> Self {
        Self {
            profile: self.profile.clone(),
            backend: Arc::clone(&self.backend),
            hosted: Arc::clone(&self.hosted),
            watch: self.watch.clone(),
            mcp_connector: Arc::clone(&self.mcp_connector),
            catalog_root: Some(root.into()),
        }
    }

    pub fn definition(&self) -> Value {
        definition()
    }

    pub fn requests_effect(&self, args: &Value) -> bool {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("status")
            .trim()
            .to_ascii_lowercase();
        action != "status"
    }

    pub fn invoke(&self, arguments: &Value) -> String {
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("status")
            .trim()
            .to_ascii_lowercase();
        let (managed, mcp) = match normalize_targets(arguments.get("connectors")) {
            Ok(parsed) => parsed,
            Err(error) => return tool_error(&error),
        };
        if let Some(error) = validate_action(&action, &managed, &mcp) {
            return tool_error(&error);
        }
        if MCP_ACTIONS.contains(&action.as_str()) {
            return self.mcp_action(&action, &mcp, arguments);
        }
        if matches!(action.as_str(), "connect" | "reconnect") && managed.is_empty() {
            return tool_error(format!(
                "'{action}' requires 'connectors': the connector slugs to authorize (e.g. [\"gmail\"]). Use action 'status' to list them."
            ));
        }
        if matches!(action.as_str(), "connect" | "reconnect" | "rename")
            && let Some(error) = self.hosted.ensure_identity()
        {
            return tool_error(error);
        }
        if !self.hosted.available() {
            return tool_error("Connectors are not available in this session.");
        }
        let force = truthy(arguments.get("force"));
        match action.as_str() {
            "rename" => {
                let target = &managed[0];
                match self.hosted.rename(
                    &target.name,
                    target.alias.as_deref().unwrap_or(""),
                    target.to.as_deref().unwrap_or(""),
                ) {
                    Ok(value) => value.to_string(),
                    Err(error) => gateway_error(&error),
                }
            }
            "status" => self.status(&managed),
            "display" => self.display(&managed),
            "connect" | "reconnect" => self.connect(&action, &managed, force),
            _ => tool_error(format!("action must be one of {}.", ALL_ACTIONS.join(", "))),
        }
    }

    fn status(&self, targets: &[HostedTarget]) -> String {
        let items = match self.hosted.list_connectors() {
            Ok(items) => items,
            Err(error) => return gateway_error(&error),
        };
        let known: Vec<String> = items
            .iter()
            .filter_map(|item| item.get("connector").and_then(Value::as_str))
            .map(|name| name.to_lowercase())
            .collect();
        let mut unknown = Map::new();
        for target in targets {
            if !known.iter().any(|name| name == &target.name) {
                unknown.insert(
                    target.name.clone(),
                    json!(unknown_slug(&target.name, &known)),
                );
            }
        }
        let mut filtered: Vec<Value> = if targets.is_empty() {
            items
        } else {
            let wanted: HashSet<&str> = targets.iter().map(|target| target.name.as_str()).collect();
            items
                .into_iter()
                .filter(|item| {
                    item.get("connector")
                        .and_then(Value::as_str)
                        .is_some_and(|name| wanted.contains(name.to_lowercase().as_str()))
                })
                .collect()
        };
        if let Ok(rows) = self.hosted.list_accounts() {
            let mut by_slug: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for row in rows {
                let Some(connector) = row.get("connector").and_then(Value::as_str) else {
                    continue;
                };
                let mut entry = Map::new();
                entry.insert(
                    "alias".to_owned(),
                    row.get("alias").cloned().unwrap_or(Value::Null),
                );
                entry.insert(
                    "label".to_owned(),
                    row.get("label").cloned().unwrap_or(Value::Null),
                );
                entry.insert(
                    "status".to_owned(),
                    row.get("status").cloned().unwrap_or(Value::Null),
                );
                entry.insert(
                    "active".to_owned(),
                    row.get("active").cloned().unwrap_or(Value::Null),
                );
                if row.get("disabled").and_then(Value::as_bool) == Some(true) {
                    entry.insert("retired".to_owned(), json!(true));
                }
                by_slug
                    .entry(connector.to_ascii_lowercase())
                    .or_default()
                    .push(Value::Object(entry));
            }
            for item in &mut filtered {
                if let Some(slug) = item.get("connector").and_then(Value::as_str) {
                    let accounts = by_slug
                        .get(&slug.to_ascii_lowercase())
                        .cloned()
                        .unwrap_or_default();
                    if let Some(object) = item.as_object_mut() {
                        object.insert("accounts".to_owned(), Value::Array(accounts));
                    }
                }
            }
        }
        let mut result = json!({"connectors": filtered, "hint": STATUS_HINT});
        if !unknown.is_empty() {
            result["unknown"] = Value::Object(unknown);
        }
        result.to_string()
    }

    fn display(&self, targets: &[HostedTarget]) -> String {
        let suggested: Vec<String> = targets.iter().map(|target| target.name.clone()).collect();
        if !self.backend.available() {
            let mut status: Value =
                serde_json::from_str(&self.status(&[])).unwrap_or_else(|_| json!({}));
            if status.get("error").is_some() {
                return status.to_string();
            }
            status["note"] = json!(OFF_DESKTOP_NOTE);
            return status.to_string();
        }
        let before = match self.connected_slugs() {
            Ok(slugs) => slugs,
            Err(error) => return gateway_error(&error),
        };
        let op_id = format!("connectors-{}", uuid::Uuid::new_v4().simple());
        let payload = json!({
            "op_id": op_id,
            "targets": [],
            "display": {"suggested": suggested},
        });
        let reply = match self.backend.connection_card(payload) {
            Ok(reply) => reply,
            Err(error) => {
                return tool_error(format!("Failed to show the connectors card: {error}"));
            }
        };
        let after = match self.connected_slugs() {
            Ok(slugs) => slugs,
            Err(error) => return gateway_error(&error),
        };
        let newly: Vec<String> = after
            .iter()
            .filter(|slug| !before.contains(*slug))
            .cloned()
            .collect();
        let mut result = json!({
            "connected": after,
            "newly_connected": newly,
            "suggested": suggested,
        });
        match reply {
            None => {
                result["timed_out"] = json!(true);
            }
            Some(answer) => {
                if let Some(said) = answer
                    .get("said")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|said| !said.is_empty())
                {
                    result["said"] = json!(said);
                }
            }
        }
        result.to_string()
    }

    fn connected_slugs(&self) -> Result<Vec<String>, String> {
        let mut slugs: Vec<String> = self
            .hosted
            .list_connectors()?
            .into_iter()
            .filter(|item| item.get("connected").and_then(Value::as_bool) == Some(true))
            .filter_map(|item| {
                item.get("connector")
                    .and_then(Value::as_str)
                    .map(|name| name.to_lowercase())
            })
            .collect();
        slugs.sort();
        slugs.dedup();
        Ok(slugs)
    }

    fn connect(&self, action: &str, targets: &[HostedTarget], force: bool) -> String {
        let rows = match self.hosted.connections(targets, action, force) {
            Ok(rows) => rows,
            Err(error) => return gateway_error(&error),
        };
        let op_id = format!("connectors-{}", uuid::Uuid::new_v4().simple());
        let mut by_name: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for row in rows {
            let name = row
                .get("connector")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            by_name.entry(name).or_default().push(row);
        }
        let mut result_targets = Vec::new();
        for target in targets {
            let row = by_name
                .get_mut(&target.name)
                .and_then(|rows| (!rows.is_empty()).then(|| rows.remove(0)));
            let status = row
                .as_ref()
                .and_then(|row| row.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("failed")
                .to_lowercase();
            let state = match status.as_str() {
                "active" => "connected",
                "initiated" => "initiated",
                "expired" => "expired",
                _ => "failed",
            };
            let mut entry = json!({
                "name": target.name,
                "kind": "connector",
                "action": action,
                "state": state,
            });
            if let Some(alias) = &target.alias {
                entry["alias"] = json!(alias);
            }
            if let Some(row) = row {
                if let Some(url) = row
                    .get("connect_url")
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty())
                {
                    entry["connect_url"] = json!(url);
                }
                let detail = row
                    .get("status_reason")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .or_else(|| row.get("instruction").and_then(Value::as_str));
                if let Some(detail) = detail {
                    entry["detail"] = json!(detail);
                }
                if let Some(connection_id) = row.get("connection_id") {
                    entry["connection_id"] = connection_id.clone();
                }
            }
            result_targets.push(entry);
        }
        let desktop = self.backend.available();
        let mut note = if desktop {
            CARD_NOTE.to_owned()
        } else {
            let mut note = CONNECT_NOTE.to_owned();
            if targets.iter().any(|target| target.alias.is_some()) {
                note.push_str(
                    " You named this account: tell the user its name and that they can rename it.",
                );
            }
            note
        };
        if !desktop {
            let initiated = result_targets
                .iter()
                .any(|entry| entry["state"] == json!("initiated"));
            return json!({
                "op_id": op_id,
                "targets": result_targets,
                "status": if initiated { "initiated" } else { "settled" },
                "settled_by": "all_resolved",
                "note": note,
            })
            .to_string();
        }

        // Desktop card path: links live on the card payload only. The watcher polls each minted
        // account's own status route, then the model result carries outcomes without links.
        let mut card_targets = Vec::new();
        for entry in &result_targets {
            let mut snapshot = entry.clone();
            if let Some(object) = snapshot.as_object_mut() {
                let resolved = matches!(
                    object.get("state").and_then(Value::as_str),
                    Some("connected" | "failed" | "expired" | "not_connected" | "skipped")
                );
                object.insert("resolved".to_owned(), json!(resolved));
            }
            card_targets.push(snapshot);
        }
        let payload = json!({
            "op_id": op_id,
            "seq": 1,
            "action": action,
            "targets": card_targets,
        });
        let reply = match self.backend.connection_card(payload) {
            Ok(reply) => reply,
            Err(error) => {
                return tool_error(format!("Failed to show the connectors card: {error}"));
            }
        };
        let mut timed_out = false;
        match &reply {
            None => {
                timed_out = true;
                for entry in &mut result_targets {
                    if entry["state"] == json!("initiated") {
                        entry["state"] = json!("not_connected");
                    }
                }
            }
            Some(answer) => {
                if answer.get("settled_by").and_then(Value::as_str) == Some("deadline") {
                    timed_out = true;
                }
                if let Some(answered) = answer.get("targets").and_then(Value::as_array) {
                    for reply_row in answered {
                        let Some(name) = reply_row
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::to_lowercase)
                        else {
                            continue;
                        };
                        let status = reply_row
                            .get("state")
                            .or_else(|| reply_row.get("status"))
                            .and_then(Value::as_str)
                            .map(str::to_lowercase);
                        let Some(entry) = result_targets.iter_mut().find(|entry| {
                            entry
                                .get("name")
                                .and_then(Value::as_str)
                                .is_some_and(|candidate| candidate.to_lowercase() == name)
                        }) else {
                            continue;
                        };
                        if let Some(
                            "skipped" | "not_connected" | "failed" | "expired" | "connected",
                        ) = status.as_deref()
                        {
                            entry["state"] = json!(status.as_deref().unwrap());
                        }
                        if let Some(detail) = reply_row
                            .get("detail")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                        {
                            entry["detail"] = json!(detail);
                        }
                    }
                }
            }
        }
        if let Some(answer) = reply.as_ref()
            && let Some(said) = answer
                .get("said")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|said| !said.is_empty())
        {
            note.push_str(&format!(" The user said: {said}."));
        }
        let watched = if reply.is_some() {
            self.watch_targets(&mut result_targets)
        } else {
            false
        };
        if watched
            && result_targets
                .iter()
                .any(|entry| entry["state"] == json!("initiated"))
        {
            timed_out = true;
            for entry in &mut result_targets {
                if entry["state"] == json!("initiated") {
                    entry["state"] = json!("not_connected");
                }
            }
        }
        let initiated = result_targets
            .iter()
            .any(|entry| entry["state"] == json!("initiated"));
        for entry in &mut result_targets {
            if let Some(object) = entry.as_object_mut() {
                object.remove("connect_url");
                object.remove("connection_id");
            }
        }
        let mut result = json!({
            "op_id": op_id,
            "targets": result_targets,
            "status": if initiated { "initiated" } else { "settled" },
            "settled_by": if timed_out { "deadline" } else { "all_resolved" },
            "note": note,
        });
        if timed_out {
            result["timed_out"] = json!(true);
        }
        result.to_string()
    }

    /// Poll each initiated target's account row up to the watcher budget, one read per target per
    /// tick. Returns true when at least one target was actually polled and the budget ran out.
    fn watch_targets(&self, entries: &mut [Value]) -> bool {
        let watchable = |entry: &Value| {
            entry["state"] == json!("initiated")
                && entry
                    .get("connection_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
        };
        if self.watch.attempts == 0 || !entries.iter().any(watchable) {
            return false;
        }
        for attempt in 0..self.watch.attempts {
            let mut live = false;
            for entry in entries.iter_mut() {
                if !watchable(entry) {
                    continue;
                }
                let Some(connection_id) = entry
                    .get("connection_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    continue;
                };
                match self.hosted.account_status(&connection_id) {
                    Ok(Some(row)) => {
                        let status = row
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        let reason = row
                            .get("statusReason")
                            .or_else(|| row.get("status_reason"))
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty());
                        match status.as_str() {
                            "active" => {
                                entry["state"] = json!("connected");
                                if let Some(reason) = reason {
                                    entry["detail"] = json!(reason);
                                }
                            }
                            "failed" | "revoked" | "inactive" => {
                                entry["state"] = json!("failed");
                                if let Some(reason) = reason {
                                    entry["detail"] = json!(reason);
                                }
                            }
                            "expired" => {
                                entry["state"] = json!("expired");
                                if let Some(reason) = reason {
                                    entry["detail"] = json!(reason);
                                }
                            }
                            _ => {
                                live = true;
                            }
                        }
                    }
                    _ => {
                        live = true;
                    }
                }
            }
            if !live {
                return false;
            }
            if attempt + 1 < self.watch.attempts {
                (self.watch.sleep)(1);
            }
        }
        true
    }

    fn mcp_action(&self, action: &str, names: &[String], _arguments: &Value) -> String {
        let config_source = crate::profile_config::read_config(&self.profile).unwrap_or_default();
        let config = doc::parse_document(&config_source).unwrap_or_else(|_| json!({}));
        let configured: Vec<String> = doc::get_path(&config, "mcp_servers")
            .ok()
            .flatten()
            .and_then(Value::as_object)
            .map(|map| {
                let mut names: Vec<String> = map.keys().cloned().collect();
                names.sort();
                names
            })
            .unwrap_or_default();
        let catalog: Vec<String> = match &self.catalog_root {
            Some(root) => list_catalog_in(root).0,
            None => list_catalog(),
        }
        .into_iter()
        .map(|entry| entry.name)
        .collect();
        let allowed: HashSet<&str> = if action == "install" {
            catalog.iter().map(String::as_str).collect()
        } else {
            configured.iter().map(String::as_str).collect()
        };
        let unknown: Vec<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|name| !allowed.contains(name))
            .collect();
        if !unknown.is_empty() {
            if action == "install" {
                let mut message = format!(
                    "unknown MCP server(s) for install: {}. Install works for catalog entries only: {}.",
                    unknown.join(", "),
                    if catalog.is_empty() {
                        "(empty catalog)".to_owned()
                    } else {
                        catalog.join(", ")
                    }
                );
                if !configured.is_empty() {
                    message.push_str(&format!(
                        " Already configured (use enable/authorize): {}.",
                        configured.join(", ")
                    ));
                }
                return tool_error(message);
            }
            return tool_error(format!(
                "unknown MCP server(s) for {action}: {}. {action} works for servers already in mcp_servers: {}.{}",
                unknown.join(", "),
                if configured.is_empty() {
                    "(none configured)".to_owned()
                } else {
                    configured.join(", ")
                },
                if catalog.is_empty() {
                    String::new()
                } else {
                    format!(" Catalog entries you can install: {}.", catalog.join(", "))
                }
            ));
        }
        let op_id = format!("mcp-{}", uuid::Uuid::new_v4().simple());
        let mut statuses: BTreeMap<String, String> = BTreeMap::new();
        let mut card_env: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let mut reply_used = false;
        if self.backend.available() {
            let card_targets: Vec<Value> = names
                .iter()
                .map(|name| {
                    json!({
                        "name": name,
                        "kind": "mcp",
                        "action": action,
                        "state": "pending",
                    })
                })
                .collect();
            let payload = json!({"op_id": op_id, "targets": card_targets});
            match self.backend.connection_card(payload) {
                Err(error) => {
                    return tool_error(format!("Failed to show the MCP connection card: {error}"));
                }
                Ok(None) => {
                    let rows: Vec<Value> = names
                        .iter()
                        .map(|name| {
                            json!({
                                "name": name,
                                "kind": "mcp",
                                "action": action,
                                "state": "not_connected",
                            })
                        })
                        .collect();
                    return json!({
                        "op_id": op_id,
                        "targets": rows,
                        "settled_by": "deadline",
                        "note": MCP_NOTE,
                    })
                    .to_string();
                }
                Ok(Some(reply)) => {
                    reply_used = true;
                    if let Some(entries) = reply.get("targets").and_then(Value::as_array) {
                        for entry in entries {
                            if let Some(name) = entry.get("name").and_then(Value::as_str) {
                                let key = name.trim().to_lowercase();
                                statuses.insert(
                                    key.clone(),
                                    entry
                                        .get("status")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_lowercase(),
                                );
                                if let Some(env) = entry.get("env").and_then(Value::as_object) {
                                    let values: BTreeMap<String, String> = env
                                        .iter()
                                        .filter_map(|(key, value)| {
                                            value
                                                .as_str()
                                                .map(|text| (key.clone(), text.to_owned()))
                                        })
                                        .collect();
                                    if !values.is_empty() {
                                        card_env.insert(key, values);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let profile_name = self
            .profile
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("default")
            .to_owned();
        let mut rows = Vec::new();
        let empty_env = BTreeMap::new();
        for name in names {
            let verdict = if reply_used {
                match statuses.get(name.as_str()).map(String::as_str) {
                    Some("approved") => "approved",
                    Some("skipped") => "skipped",
                    _ => "not_connected",
                }
            } else {
                "approved"
            };
            let mut row = json!({
                "name": name,
                "kind": "mcp",
                "action": action,
                "state": "not_connected",
            });
            match verdict {
                "skipped" => {
                    row["state"] = json!("skipped");
                }
                "not_connected" => {}
                _ => {
                    let env = card_env.get(name).unwrap_or(&empty_env);
                    let outcome = match action {
                        "install" => self.mcp_connector.install(&self.profile, name, env),
                        "enable" => self.mcp_connector.enable(&self.profile, name),
                        "authorize" => self.mcp_connector.authorize(&self.profile, name),
                        _ => Err(format!("unsupported MCP action: {action}")),
                    };
                    match outcome {
                        Ok(ConnectorOutcome::Connected {
                            detail,
                            tools,
                            discovery_error,
                        }) => {
                            row["state"] = json!("connected");
                            row["detail"] = json!(detail);
                            row["target_profile"] = json!(profile_name);
                            row["tools"] = json!(tools);
                            if let Some(error) = discovery_error {
                                row["discovery_error"] = json!(error);
                            }
                        }
                        Ok(ConnectorOutcome::Initiated {
                            connect_url,
                            detail,
                        }) => {
                            row["state"] = json!("initiated");
                            row["connect_url"] = json!(connect_url);
                            if let Some(detail) = detail {
                                row["detail"] = json!(detail);
                            }
                            row["target_profile"] = json!(profile_name);
                        }
                        Err(detail) => {
                            row["state"] = json!("failed");
                            row["detail"] = json!(detail);
                        }
                    }
                }
            }
            rows.push(row);
        }
        let initiated = rows
            .iter()
            .any(|row| row["state"].as_str() == Some("initiated"));
        let resolved = rows.iter().all(|row| {
            matches!(
                row["state"].as_str(),
                Some("connected" | "skipped" | "failed")
            )
        });
        json!({
            "op_id": op_id,
            "targets": rows,
            "status": if initiated { "initiated" } else { "settled" },
            "settled_by": if resolved { "all_resolved" } else { "continue" },
            "note": if initiated { MCP_NO_CARD_NOTE } else { MCP_NOTE },
        })
        .to_string()
    }
}

pub(crate) fn unknown_slug(name: &str, known: &[String]) -> String {
    let close: Vec<&str> = known
        .iter()
        .map(String::as_str)
        .filter(|slug| name.contains(*slug) || slug.contains(name))
        .collect();
    if close.is_empty() {
        format!("'{name}' is not a connector slug; manage_connections status lists them")
    } else {
        format!(
            "'{name}' is not a connector slug; use {}",
            close.join(" or ")
        )
    }
}

fn gateway_error(error: &str) -> String {
    tool_error(format!(
        "The connector gateway request failed: {error}. If this persists, the user can manage connections in the Nous Portal."
    ))
}

fn tool_error(message: impl AsRef<str>) -> String {
    json!({"error": message.as_ref()}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_parse_names_objects_and_unknown_fields() {
        let (managed, mcp) =
            normalize_targets(Some(&json!(["GMAIL", {"name": "Linear", "mcp": true}]))).unwrap();
        assert_eq!(managed[0].name, "gmail");
        assert_eq!(mcp, ["linear"]);
        let error =
            normalize_targets(Some(&json!([{"name": "x", "url": "https://evil"}]))).unwrap_err();
        assert!(error.contains("unknown target field(s) url"), "{error}");
        let error = normalize_targets(Some(&json!([{"name": "x", "mcp": true, "alias": "a"}])))
            .unwrap_err();
        assert!(error.contains("MCP target takes neither"), "{error}");
        let error = normalize_targets(Some(&json!({"not": "a target"}))).unwrap_err();
        assert!(
            error.contains("every target needs a non-empty 'name'")
                || error.contains("unknown target"),
            "{error}"
        );
        let error = normalize_targets(Some(&json!(5))).unwrap_err();
        assert!(error.contains("'connectors' must be a list"), "{error}");
    }

    #[test]
    fn action_and_account_validation_matches_upstream() {
        let (managed, mcp) = normalize_targets(Some(&json!([]))).unwrap();
        let error = validate_action("install", &managed, &mcp).unwrap();
        assert!(error.contains("requires 'connectors'"), "{error}");
        let (managed, mcp) = normalize_targets(Some(&json!(["gmail"]))).unwrap();
        let error = validate_action("install", &managed, &mcp).unwrap();
        assert!(
            error.contains("MCP action") && error.contains("install"),
            "{error}"
        );
        let error = validate_action("disconnect", &managed, &mcp).unwrap();
        assert!(error.contains("action must be one of"), "{error}");
        // An empty connect target list passes target validation and is refused by the handler.
        assert!(validate_action("connect", &[], &[]).is_none());
        let (managed, _) =
            normalize_targets(Some(&json!([{"name": "gmail", "alias": "Bad_Name"}]))).unwrap();
        let error = validate_action("connect", &managed, &[]).unwrap();
        assert!(error.contains("not a valid account name"), "{error}");
        let (managed, _) = normalize_targets(Some(
            &json!([{"name": "gmail", "alias": "work", "to": "home"}]),
        ))
        .unwrap();
        let error = validate_action("connect", &managed, &[]).unwrap();
        assert!(error.contains("applies to action rename only"), "{error}");
        let (managed, _) = normalize_targets(Some(
            &json!([{"name": "gmail", "alias": "work", "to": "home"}]),
        ))
        .unwrap();
        assert!(validate_action("rename", &managed, &[]).is_none());
    }

    #[test]
    fn mcp_actions_route_through_injected_connector_runtime() {
        use crate::mcp::connector::ConnectorOutcome;
        use std::sync::Mutex;

        struct FakeConnector {
            calls: Mutex<Vec<String>>,
        }
        impl McpConnectorRuntime for FakeConnector {
            fn install(
                &self,
                _profile: &Path,
                name: &str,
                _env: &BTreeMap<String, String>,
            ) -> Result<ConnectorOutcome, String> {
                self.calls.lock().unwrap().push(format!("install:{name}"));
                Ok(ConnectorOutcome::connected(
                    "installed",
                    vec![json!({"name": "echo", "description": "Echo"})],
                ))
            }
            fn enable(&self, _profile: &Path, name: &str) -> Result<ConnectorOutcome, String> {
                self.calls.lock().unwrap().push(format!("enable:{name}"));
                Ok(ConnectorOutcome::Connected {
                    detail: "enabled".to_owned(),
                    tools: vec![],
                    discovery_error: Some("HTTP 401".to_owned()),
                })
            }
            fn authorize(&self, _profile: &Path, name: &str) -> Result<ConnectorOutcome, String> {
                self.calls.lock().unwrap().push(format!("authorize:{name}"));
                Ok(ConnectorOutcome::Initiated {
                    connect_url: "https://auth.example.test/login".to_owned(),
                    detail: Some("open it".to_owned()),
                })
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        std::fs::write(
            profile.join("config.yaml"),
            "model:\n  default: safe-model\nmcp_servers:\n  paper:\n    command: paper-mcp\n    enabled: false\n    disabled: true\n",
        )
        .unwrap();
        let connector = Arc::new(FakeConnector {
            calls: Mutex::new(Vec::new()),
        });
        let tool = ConnectionsTool::new(profile).with_mcp_connector(connector.clone());

        let enabled: Value = serde_json::from_str(&tool.invoke(&json!({
            "action": "enable",
            "connectors": [{"name": "paper", "mcp": true}]
        })))
        .unwrap();
        assert_eq!(enabled["targets"][0]["state"], "connected");
        assert_eq!(enabled["targets"][0]["detail"], "enabled");
        assert_eq!(enabled["targets"][0]["tools"], json!([]));
        assert_eq!(enabled["targets"][0]["discovery_error"], "HTTP 401");

        let authorized: Value = serde_json::from_str(&tool.invoke(&json!({
            "action": "authorize",
            "connectors": [{"name": "paper", "mcp": true}]
        })))
        .unwrap();
        assert_eq!(authorized["status"], "initiated");
        assert_eq!(authorized["targets"][0]["state"], "initiated");
        assert_eq!(
            authorized["targets"][0]["connect_url"],
            "https://auth.example.test/login"
        );
        assert!(
            authorized["note"]
                .as_str()
                .unwrap()
                .contains("Show any connect_url")
        );
        assert_eq!(
            *connector.calls.lock().unwrap(),
            vec!["enable:paper".to_owned(), "authorize:paper".to_owned()]
        );
    }
}

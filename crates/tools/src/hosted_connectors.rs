//! Concrete hosted-connector client over the managed connector gateway and Nous Portal.
//!
//! Mirrors the bounded non-streaming half of upstream `tools/connectors/gateway/client.py`,
//! `tools/connectors/portal/client.py` and `tools/connectors/managed.py`:
//!
//! * paginated `GET <connector-gateway>/v1/connectors` listing;
//! * connection mints (`POST /v1/connectors/connections`, never retried) with `alias`,
//!   `connectionId`, `reinitiate` and `initiator=agent_tool` bodies;
//! * reconnect repair: a connected target is answered without a mint, `force` re-mints with the
//!   named account id, a disconnected target re-mints with `connectionId`;
//! * per-account status reads (`GET /v1/connectors/accounts/{id}`) used by the bounded watcher;
//! * portal account inventory (`GET <portal>/api/v1/connectors/accounts`) with alias-or-label
//!   resolution and `PATCH /api/v1/connectors/accounts/{id}` renames;
//! * failed-mint detail enrichment: local MCP catalog names are marked misrouted and unknown slugs
//!   name the closest listed connector.
//!
//! Everything runs over an injectable [`PortalTransport`], with injectable origins and token
//! provider so tests exercise the full wire contract without network I/O.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::connections::{HostedConnectors, HostedTarget, unknown_slug};
use crate::media;

pub const AGENT_TOOL_INITIATOR: &str = "agent_tool";
const DEFAULT_TIMEOUT_SECONDS: u64 = 30;
const MAX_LIST_PAGES: usize = 20;

/// One HTTP request to the connector gateway or portal.
#[derive(Clone, Debug)]
pub struct PortalHttpRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Value>,
    pub timeout_seconds: u64,
}

/// One HTTP response from the connector gateway or portal. The body is JSON when parseable,
/// otherwise the raw text as a JSON string.
#[derive(Clone, Debug)]
pub struct PortalHttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

impl PortalHttpResponse {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(key, _)| key.to_ascii_lowercase() == lower)
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Injectable HTTP transport for [`PortalHostedConnectors`].
pub trait PortalTransport: Send + Sync {
    fn send(&self, request: &PortalHttpRequest) -> Result<PortalHttpResponse, String>;
}

/// Bounded blocking reqwest transport with a per-request timeout.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReqwestPortalTransport;

impl PortalTransport for ReqwestPortalTransport {
    fn send(&self, request: &PortalHttpRequest) -> Result<PortalHttpResponse, String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(request.timeout_seconds.max(1)))
            .build()
            .map_err(|error| format!("transport setup failed: {error}"))?;
        let method = reqwest::Method::from_bytes(request.method.as_bytes())
            .map_err(|error| format!("invalid HTTP method: {error}"))?;
        let mut builder = client.request(method, &request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        if let Some(body) = &request.body {
            builder = builder.json(body);
        }
        let response = builder
            .send()
            .map_err(|error| format!("transport failure: {error}"))?;
        let status = response.status().as_u16();
        let mut headers = BTreeMap::new();
        for (name, value) in response.headers() {
            if let Ok(text) = value.to_str() {
                headers.insert(name.as_str().to_ascii_lowercase(), text.to_owned());
            }
        }
        let text = response
            .text()
            .map_err(|error| format!("transport read failed: {error}"))?;
        let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        Ok(PortalHttpResponse {
            status,
            headers,
            body,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PortalError {
    pub(crate) message: String,
    pub(crate) code: String,
    pub(crate) status: Option<u16>,
}

pub(crate) fn parse_error(
    status: u16,
    body: &Value,
    headers: &BTreeMap<String, String>,
) -> PortalError {
    let mut code = format!("HTTP_{status}");
    let mut message = String::new();
    if let Some(object) = body.as_object() {
        match object.get("error") {
            Some(Value::Object(envelope)) => {
                if let Some(value) = envelope.get("code").and_then(Value::as_str) {
                    code = value.to_owned();
                }
                if let Some(value) = envelope.get("message").and_then(Value::as_str) {
                    message = value.to_owned();
                }
            }
            Some(Value::String(envelope)) if !envelope.is_empty() => {
                code.clone_from(envelope);
            }
            _ => {
                if let Some(value) = object.get("code").and_then(Value::as_str) {
                    code = value.to_owned();
                }
                if let Some(value) = object.get("message").and_then(Value::as_str) {
                    message = value.to_owned();
                }
            }
        }
    } else if let Some(text) = body.as_str()
        && !text.is_empty()
    {
        message = text.chars().take(500).collect();
    }
    let _ = headers;
    if message.is_empty() {
        message = format!("tool gateway request failed with status {status}");
    }
    PortalError {
        message,
        code,
        status: Some(status),
    }
}

pub(crate) fn response_error(response: &PortalHttpResponse) -> PortalError {
    parse_error(response.status, &response.body, &response.headers)
}

pub(crate) fn response_request_id(response: &PortalHttpResponse) -> Option<String> {
    response
        .header("x-request-id")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(crate) fn nonempty(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

pub(crate) fn read_auth_store(profile: &Path) -> Option<Value> {
    let path = profile.join("auth.json");
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).ok()
}

/// The launch profile root when `profile` is a named profile (`<root>/profiles/<name>`).
pub(crate) fn launch_root(profile: &Path) -> Option<&Path> {
    let parent = profile.parent()?;
    (parent.file_name()? == "profiles")
        .then(|| parent.parent())
        .flatten()
}

pub(crate) fn profile_for_auth(profile: &Path) -> &Path {
    if profile.join("auth.json").is_file() {
        profile
    } else if let Some(root) = launch_root(profile)
        && root.join("auth.json").is_file()
    {
        root
    } else {
        profile
    }
}

/// The profile's Nous gateway bearer: `TOOL_GATEWAY_USER_TOKEN`, else the stored
/// `providers.nous` access token (or anonymous guest connectors token with `nous.guest` on).
/// Mirrors upstream `tools/managed_tool_gateway.py::peek_nous_access_token`.
pub fn nous_token(profile: &Path) -> Option<String> {
    if let Some(explicit) = media::profile_env(profile, "TOOL_GATEWAY_USER_TOKEN") {
        return Some(explicit);
    }
    let auth_profile = profile_for_auth(profile);
    crate::web::managed::nous_state(Some(auth_profile)).token
}

/// `connectors_available`: connectors enabled in config and a usable Nous identity:
/// `TOOL_GATEWAY_USER_TOKEN`, a stored guest identity, an explicit `nous.guest: true` profile
/// awaiting its first guest mint, or a logged-in account whose JWT `managed_tools` claim (or
/// portal account response) enables managed tools. A bare unconfigured profile still fails closed.
pub fn connections_available(profile: &Path) -> bool {
    connections_available_with(
        profile,
        &ReqwestPortalTransport,
        crate::guest_identity::now_epoch(),
    )
}

/// Injectable form of [`connections_available`] for tests and embedders.
pub fn connections_available_with(
    profile: &Path,
    transport: &dyn PortalTransport,
    now: f64,
) -> bool {
    if !crate::connections::check_enabled(profile) {
        return false;
    }
    if media::profile_env(profile, "TOOL_GATEWAY_USER_TOKEN").is_some() {
        return true;
    }
    if let Some(state) = crate::guest_identity::raw_nous_state(profile) {
        if crate::guest_identity::is_guest_state(&state) {
            return true;
        }
    } else if guest_pending_opt_in(profile)
        && crate::guest_identity::guest_identity_pending_with(profile, now)
    {
        return true;
    }
    let state = crate::web::managed::nous_state(Some(profile_for_auth(profile)));
    if state.token.is_none() {
        return false;
    }
    crate::guest_identity::managed_tools_rolled_out_with(profile, transport, now)
}

/// An explicit `nous.guest: true` opts an identity-less profile into guest-pending availability.
/// A bare unconfigured profile (no `config.yaml`) keeps the port's fail-closed default so default
/// toolset resolution stays unchanged until a profile is configured.
fn guest_pending_opt_in(profile: &Path) -> bool {
    if !crate::guest_identity::guest_allowed(profile) {
        return false;
    }
    let Ok(source) = crate::profile_config::read_config(profile) else {
        return false;
    };
    let Ok(config) = hermes_config::document::parse_document(&source) else {
        return false;
    };
    hermes_config::document::get_path(&config, "nous.guest")
        .ok()
        .flatten()
        .is_some_and(|value| match value {
            Value::Bool(flag) => *flag,
            Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
            Value::String(text) => !matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "" | "false" | "0" | "no" | "off"
            ),
            Value::Null => false,
            _ => true,
        })
}

pub(crate) fn portal_state(profile: &Path) -> Option<Value> {
    read_auth_store(profile_for_auth(profile)).and_then(|store| {
        store
            .get("providers")
            .and_then(|providers| providers.get("nous"))
            .cloned()
    })
}

pub(crate) fn resolve_gateway_origin(profile: &Path) -> String {
    // Per-profile override via the profile environment, else the process override.
    if let Some(explicit) = media::profile_env(profile, "CONNECTOR_GATEWAY_URL") {
        return explicit.trim_end_matches('/').to_owned();
    }
    crate::web::managed::gateway_url("connector")
}

pub(crate) fn resolve_portal_origin(profile: &Path) -> String {
    let env = |name: &str| media::profile_env(profile, name);
    let state = portal_state(profile);
    crate::web::entitlement::portal_base_url(&env, state.as_ref())
}

/// Parse `GET /v1/connectors` items, tolerating both camelCase and snake_case gateway fields
/// while keeping the objects as returned.
fn list_items(body: &Value) -> Result<(Vec<Value>, Option<String>), String> {
    let Some(object) = body.as_object() else {
        return Err("invalid connector list page".to_owned());
    };
    let Some(items) = object.get("items").and_then(Value::as_array) else {
        return Err("invalid connector list page".to_owned());
    };
    let cursor = object
        .get("nextCursor")
        .or_else(|| object.get("next_cursor"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_owned);
    Ok((items.clone(), cursor))
}

/// Normalize a gateway `ConnectorConnectionResult` object to the snake_case row shape the
/// model-facing tool consumes (`ConnectorClient.connections().model_dump()`).
pub(crate) fn normalize_connection_result(row: &Value) -> Option<Value> {
    let object = row.as_object()?;
    let pick = |names: &[&str]| -> Option<Value> {
        names
            .iter()
            .find_map(|name| object.get(*name).filter(|value| !value.is_null()).cloned())
    };
    let mut out = Map::new();
    out.insert(
        "connector".to_owned(),
        pick(&["connector"]).unwrap_or_else(|| json!("")),
    );
    out.insert(
        "status".to_owned(),
        pick(&["status"]).unwrap_or_else(|| json!("failed")),
    );
    for (key, sources) in [
        ("connect_url", &["connect_url", "connectUrl"][..]),
        ("connection_id", &["connection_id", "connectionId"][..]),
        ("alias", &["alias"][..]),
        ("instruction", &["instruction"][..]),
        ("status_reason", &["status_reason", "statusReason"][..]),
        ("reinitiated", &["reinitiated"][..]),
    ] {
        if let Some(value) = pick(sources) {
            out.insert(key.to_owned(), value);
        }
    }
    Some(Value::Object(out))
}

/// Normalize a gateway account row to camelCase portal wire fields used by callers.
pub(crate) fn normalize_account_row(row: &Value) -> Option<Value> {
    let object = row.as_object()?;
    let pick = |names: &[&str]| -> Option<Value> {
        names
            .iter()
            .find_map(|name| object.get(*name).filter(|value| !value.is_null()).cloned())
    };
    let mut out = object.clone();
    for (target, sources) in [
        ("connectionId", &["connectionId", "connection_id"][..]),
        ("statusReason", &["statusReason", "status_reason"][..]),
        ("createdAt", &["createdAt", "created_at"][..]),
        ("updatedAt", &["updatedAt", "updated_at"][..]),
    ] {
        if let Some(value) = pick(sources) {
            out.insert(target.to_owned(), value);
        }
    }
    Some(Value::Object(out))
}

fn normalize_account_list(body: &Value) -> Result<Vec<Value>, String> {
    let Some(object) = body.as_object() else {
        return Err("invalid connector accounts response".to_owned());
    };
    let Some(accounts) = object.get("accounts").and_then(Value::as_array) else {
        return Err("invalid connector accounts response".to_owned());
    };
    Ok(accounts.iter().filter_map(normalize_account_row).collect())
}

/// Find the one active account of `connector` addressed by an alias, or (when unnamed) by its
/// vendor label. Mirrors `managed._alias_status` / `_rename_result` matching.
pub fn match_account<'a>(
    accounts: &'a [Value],
    connector: &str,
    alias_or_label: &str,
) -> Option<&'a Value> {
    let connector = connector.to_ascii_lowercase();
    let mine: Vec<&Value> = accounts
        .iter()
        .filter(|row| {
            row.get("connector")
                .and_then(Value::as_str)
                .is_some_and(|name| name.to_ascii_lowercase() == connector)
                && row.get("disabled").and_then(Value::as_bool) != Some(true)
        })
        .collect();
    mine.iter()
        .find(|row| row.get("alias").and_then(Value::as_str) == Some(alias_or_label))
        .or_else(|| {
            mine.iter().find(|row| {
                nonempty(row.get("alias")).is_none()
                    && row.get("label").and_then(Value::as_str) == Some(alias_or_label)
            })
        })
        .copied()
}

fn misrouted_to_hosted_error(name: &str) -> String {
    format!(
        "{name} is a local MCP server, not a hosted connector account. Call manage_connections with action install and connectors [{{\"name\": \"{name}\", \"mcp\": true}}]."
    )
}

/// Concrete hosted connector client over the managed connector gateway and portal.
#[derive(Clone)]
pub struct PortalHostedConnectors {
    gateway_origin: String,
    portal_origin: String,
    token_provider: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    transport: Arc<dyn PortalTransport>,
    profile: Option<PathBuf>,
}

impl std::fmt::Debug for PortalHostedConnectors {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PortalHostedConnectors")
            .field("gateway_origin", &self.gateway_origin)
            .field("portal_origin", &self.portal_origin)
            .finish_non_exhaustive()
    }
}

impl PortalHostedConnectors {
    /// The production client for `profile`: origins resolved from the profile environment and
    /// auth store, the bearer read fresh per request, reqwest transport.
    pub fn from_profile(profile: &Path) -> Self {
        let owned = profile.to_path_buf();
        Self {
            gateway_origin: resolve_gateway_origin(profile),
            portal_origin: resolve_portal_origin(profile),
            token_provider: Arc::new(move || nous_token(&owned)),
            transport: Arc::new(ReqwestPortalTransport),
            profile: Some(profile.to_path_buf()),
        }
    }

    /// Injectable form for tests and embedders.
    pub fn with_seams(
        gateway_origin: impl Into<String>,
        portal_origin: impl Into<String>,
        token_provider: impl Fn() -> Option<String> + Send + Sync + 'static,
        transport: Arc<dyn PortalTransport>,
    ) -> Self {
        Self {
            gateway_origin: gateway_origin.into().trim_end_matches('/').to_owned(),
            portal_origin: portal_origin.into().trim_end_matches('/').to_owned(),
            token_provider: Arc::new(token_provider),
            transport,
            profile: None,
        }
    }

    pub fn with_transport(&self, transport: Arc<dyn PortalTransport>) -> Self {
        Self {
            gateway_origin: self.gateway_origin.clone(),
            portal_origin: self.portal_origin.clone(),
            token_provider: Arc::clone(&self.token_provider),
            transport,
            profile: self.profile.clone(),
        }
    }

    pub fn with_token(&self, token: Option<String>) -> Self {
        Self {
            gateway_origin: self.gateway_origin.clone(),
            portal_origin: self.portal_origin.clone(),
            token_provider: Arc::new(move || token.clone()),
            transport: Arc::clone(&self.transport),
            profile: self.profile.clone(),
        }
    }

    fn token(&self) -> Option<String> {
        (self.token_provider)().filter(|token| !token.trim().is_empty())
    }

    fn headers(&self, extra: Option<(&str, &str)>) -> Option<BTreeMap<String, String>> {
        let token = self.token()?;
        let mut headers = BTreeMap::new();
        headers.insert("Accept".to_owned(), "application/json".to_owned());
        headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        headers.insert(
            "User-Agent".to_owned(),
            format!("hermes-agent/{}", env!("CARGO_PKG_VERSION")),
        );
        headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
        if let Some((name, value)) = extra {
            headers.insert(name.to_owned(), value.to_owned());
        }
        Some(headers)
    }

    fn send(
        &self,
        method: &str,
        url: &str,
        body: Option<Value>,
        extra_header: Option<(&str, &str)>,
    ) -> Result<PortalHttpResponse, String> {
        let Some(headers) = self.headers(extra_header) else {
            return Err("no portal access token available".to_owned());
        };
        self.transport.send(&PortalHttpRequest {
            method: method.to_owned(),
            url: url.to_owned(),
            headers,
            body,
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
        })
    }

    fn gateway_request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<PortalHttpResponse, String> {
        if self.gateway_origin.is_empty() {
            return Err("no tool gateway origin resolves".to_owned());
        }
        let response = self.send(
            method,
            &format!("{}/{}", self.gateway_origin, path.trim_start_matches('/')),
            body,
            None,
        )?;
        if response.success() {
            return Ok(response);
        }
        let mut error = response_error(&response);
        if let Some(request_id) = response_request_id(&response) {
            error.message = format!("{} (request_id={request_id})", error.message);
        }
        Err(error.message)
    }

    fn portal_request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<PortalHttpResponse, String> {
        let response = self.send(
            method,
            &format!("{}{}", self.portal_origin, path),
            body,
            None,
        )?;
        if response.success() {
            return Ok(response);
        }
        Err(response_error(&response).message)
    }

    fn gateway_connections(
        &self,
        connectors: &[String],
        reinitiate: bool,
        alias: Option<&str>,
        connection_id: Option<&str>,
        initiator: &str,
    ) -> Result<Vec<Value>, String> {
        let mut body = Map::new();
        body.insert(
            "connectors".to_owned(),
            Value::Array(connectors.iter().cloned().map(Value::String).collect()),
        );
        body.insert("reinitiate".to_owned(), json!(reinitiate));
        if let Some(alias) = alias.filter(|value| !value.is_empty()) {
            body.insert("alias".to_owned(), json!(alias));
        }
        if let Some(connection_id) = connection_id.filter(|value| !value.is_empty()) {
            body.insert("connectionId".to_owned(), json!(connection_id));
        }
        if !initiator.is_empty() {
            body.insert("initiator".to_owned(), json!(initiator));
        }
        let response = self.gateway_request(
            "POST",
            "v1/connectors/connections",
            Some(Value::Object(body)),
        )?;
        let results = response
            .body
            .get("results")
            .and_then(Value::as_array)
            .ok_or_else(|| "invalid connector connections response".to_owned())?;
        Ok(results
            .iter()
            .filter_map(normalize_connection_result)
            .collect())
    }

    fn fetch_accounts(&self) -> Result<Vec<Value>, String> {
        let response = self.portal_request("GET", "/api/v1/connectors/accounts", None)?;
        normalize_account_list(&response.body)
    }

    fn status_by_slug(&self) -> Result<Vec<Value>, String> {
        self.list_connectors()
    }

    fn enrich_failed_rows(&self, rows: &mut [Value]) {
        let unminted: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                row.get("status").and_then(Value::as_str) == Some("failed")
                    && row.get("connection_id").is_none()
            })
            .map(|(index, _)| index)
            .collect();
        if unminted.is_empty() {
            return;
        }
        let catalog_names: Vec<String> = crate::mcp::catalog::list_catalog()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        let mut listed: Option<Vec<String>> = None;
        for index in unminted {
            let Some(name) = rows[index]
                .get("connector")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase)
            else {
                continue;
            };
            // A local MCP catalog name is misrouted; only fall back to the connector list when the
            // name is not a catalog entry or the listed connectors still exclude it.
            if catalog_names.iter().any(|candidate| candidate == &name) {
                let hosted = self.list_connectors().ok();
                let is_hosted = hosted.as_ref().is_some_and(|items| {
                    items.iter().any(|item| {
                        item.get("connector")
                            .and_then(Value::as_str)
                            .is_some_and(|slug| slug.eq_ignore_ascii_case(&name))
                    })
                });
                if !is_hosted {
                    rows[index]["status_reason"] = json!(misrouted_to_hosted_error(&name));
                    continue;
                }
            }
            if listed.is_none() {
                listed = self.list_connectors().ok().map(|items| {
                    let mut slugs: Vec<String> = items
                        .iter()
                        .filter_map(|item| item.get("connector").and_then(Value::as_str))
                        .map(|slug| slug.to_ascii_lowercase())
                        .collect();
                    slugs.sort();
                    slugs.dedup();
                    slugs
                });
            }
            let Some(known) = listed.as_ref() else {
                continue;
            };
            if !known.iter().any(|slug| slug == &name) {
                let detail = unknown_slug(&name, known);
                // Keep the gateway's reason when it sent one; the guessed slug's detail otherwise.
                if rows[index]
                    .get("status_reason")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    rows[index]["status_reason"] = json!(detail);
                }
            }
        }
    }

    fn prepare_reconnect(
        &self,
        targets: &[HostedTarget],
        force: bool,
    ) -> Result<Vec<Value>, String> {
        let named = if targets.iter().any(|target| target.alias.is_some()) {
            let accounts = self.fetch_accounts()?;
            let mut status: BTreeMap<String, (bool, Option<String>)> = BTreeMap::new();
            for target in targets {
                let Some(alias) = target.alias.as_deref() else {
                    continue;
                };
                let row = match_account(&accounts, &target.name, alias);
                let connected = row
                    .and_then(|row| row.get("status").and_then(Value::as_str))
                    .is_some_and(|status| status == "active");
                let connection_id = row
                    .and_then(|row| row.get("connectionId").or_else(|| row.get("connection_id")))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                status.insert(target.name.clone(), (connected, connection_id));
            }
            Some(status)
        } else {
            None
        };

        if force {
            let account = named.as_ref().and_then(|status| {
                status
                    .values()
                    .find_map(|(_, connection_id)| connection_id.clone())
            });
            let names: Vec<String> = targets.iter().map(|target| target.name.clone()).collect();
            let alias = if account.is_some() {
                None
            } else {
                targets
                    .iter()
                    .find(|target| target.alias.is_some())
                    .and_then(|target| target.alias.as_deref())
            };
            let mut rows = self.gateway_connections(
                &names,
                true,
                alias,
                account.as_deref(),
                AGENT_TOOL_INITIATOR,
            )?;
            self.enrich_failed_rows(&mut rows);
            return Ok(rows);
        }

        let status_by_slug: BTreeMap<String, bool> = if named.is_some() {
            BTreeMap::new()
        } else {
            self.status_by_slug()?
                .into_iter()
                .filter_map(|item| {
                    let name = item
                        .get("connector")
                        .and_then(Value::as_str)?
                        .to_ascii_lowercase();
                    Some((
                        name,
                        item.get("connected").and_then(Value::as_bool) == Some(true),
                    ))
                })
                .collect()
        };

        let mut rows_by_name: BTreeMap<String, Value> = BTreeMap::new();
        let mut repair: Vec<String> = Vec::new();
        for target in targets {
            let connected = match &named {
                Some(status) => status
                    .get(&target.name)
                    .is_some_and(|(connected, _)| *connected),
                None => status_by_slug.get(&target.name).copied().unwrap_or(false),
            };
            if connected {
                rows_by_name.insert(
                    target.name.clone(),
                    json!({
                        "connector": target.name,
                        "status": "active",
                        "reinitiated": true,
                    }),
                );
            } else {
                repair.push(target.name.clone());
            }
        }
        if !repair.is_empty() {
            let account = named.as_ref().and_then(|status| {
                repair
                    .iter()
                    .find_map(|name| status.get(name).and_then(|(_, id)| id.clone()))
            });
            let alias = if account.is_some() {
                None
            } else if repair.len() == 1 {
                targets
                    .iter()
                    .find(|target| target.name == repair[0])
                    .and_then(|target| target.alias.as_deref())
            } else {
                None
            };
            let mut minted = self.gateway_connections(
                &repair,
                true,
                alias,
                account.as_deref(),
                AGENT_TOOL_INITIATOR,
            )?;
            self.enrich_failed_rows(&mut minted);
            for row in minted {
                if let Some(name) = row.get("connector").and_then(Value::as_str) {
                    rows_by_name.insert(name.to_ascii_lowercase(), row);
                }
            }
        }
        Ok(targets
            .iter()
            .filter_map(|target| rows_by_name.get(&target.name).cloned())
            .collect())
    }

    fn gateway_send(
        &self,
        path: &str,
        body: Value,
        timeout_seconds: u64,
        extra_header: Option<(&str, &str)>,
    ) -> Result<PortalHttpResponse, String> {
        if self.gateway_origin.is_empty() {
            return Err("no tool gateway origin resolves".to_owned());
        }
        let Some(headers) = self.headers(extra_header) else {
            return Err(crate::connector_search::NOT_SET_UP.to_owned());
        };
        self.transport.send(&PortalHttpRequest {
            method: "POST".to_owned(),
            url: format!("{}/{}", self.gateway_origin, path.trim_start_matches('/')),
            headers,
            body: Some(body),
            timeout_seconds,
        })
    }

    fn leg_failure_token(&self, response: &PortalHttpResponse) -> String {
        let error = response_error(response);
        if matches!(error.status, Some(401 | 403))
            || matches!(
                error.code.as_str(),
                "UNAUTHORIZED" | "INVALID_TOKEN" | "TOKEN_EXPIRED" | "NO_TOKEN"
            )
        {
            return crate::connector_search::SIGN_IN_EXPIRED.to_owned();
        }
        if matches!(
            error.code.as_str(),
            "not_set_up" | "NOT_SET_UP" | "NO_TOKEN"
        ) {
            return crate::connector_search::NOT_SET_UP.to_owned();
        }
        crate::connector_search::UNREACHABLE.to_owned()
    }

    fn execute_one_call(
        &self,
        index: usize,
        name: &str,
        connector: &str,
        tool: &str,
        arguments: &Value,
    ) -> Result<Value, String> {
        let body = json!({
            "call": {
                "connector": connector,
                "tool": tool,
                "arguments": arguments,
            }
        });
        let idempotency_key = uuid::Uuid::new_v4().simple().to_string();
        let mut transport_failed = false;
        for attempt in 0..2 {
            let response = match self.gateway_send(
                "v1/connectors/execute",
                body.clone(),
                60,
                Some(("Idempotency-Key", idempotency_key.as_str())),
            ) {
                Ok(response) => response,
                Err(_) => {
                    transport_failed = true;
                    break;
                }
            };
            if response.success() {
                let Some(result) = response.body.get("result").and_then(Value::as_object) else {
                    return Ok(json!({
                        "index": index,
                        "name": name,
                        "error": {
                            "code": "INVALID_RESPONSE",
                            "message": "The connector gateway returned an invalid execution result.",
                        },
                    }));
                };
                let mut entry = Map::new();
                entry.insert("index".to_owned(), json!(index));
                entry.insert("name".to_owned(), json!(name));
                entry.insert(
                    "response".to_owned(),
                    result.get("data").cloned().unwrap_or(Value::Null),
                );
                if let Some(account) = result
                    .get("account")
                    .and_then(Value::as_str)
                    .filter(|account| !account.is_empty())
                {
                    entry.insert("account".to_owned(), json!(account));
                }
                let data_use = result
                    .get("dataUse")
                    .or_else(|| result.get("data_use"))
                    .and_then(|value| {
                        value
                            .get("requires")
                            .and_then(Value::as_array)
                            .or_else(|| value.as_array())
                    })
                    .filter(|items| !items.is_empty())
                    .cloned();
                if let Some(data_use) = data_use {
                    entry.insert("data_use".to_owned(), Value::Array(data_use));
                }
                return Ok(Value::Object(entry));
            }
            if matches!(response.status, 502..=504) && attempt == 0 {
                continue;
            }
            let parsed = response_error(&response);
            let source = response
                .body
                .get("error")
                .and_then(Value::as_object)
                .or_else(|| response.body.as_object());
            let pick = |key: &str| source.and_then(|object| object.get(key)).cloned();
            let code = pick("code")
                .and_then(|value| value.as_str().map(str::to_owned))
                .filter(|code| !code.is_empty())
                .unwrap_or_else(|| parsed.code.clone());
            let message = pick("message")
                .and_then(|value| value.as_str().map(str::to_owned))
                .filter(|message| !message.is_empty())
                .unwrap_or(parsed.message.clone());
            let mut error = Map::new();
            error.insert("code".to_owned(), json!(code));
            error.insert("message".to_owned(), json!(message));
            let family = pick("family")
                .and_then(|value| value.as_str().map(str::to_owned))
                .or_else(|| {
                    crate::connector_search::execute_error_family(&code).map(str::to_owned)
                });
            if let Some(family) = family {
                error.insert("family".to_owned(), json!(family));
            }
            for (target, keys) in [
                ("connector", &["connector"][..]),
                ("connect_url", &["connectUrl", "connect_url"][..]),
                ("connection_id", &["connectionId", "connection_id"][..]),
                ("hint", &["hint"][..]),
            ] {
                if let Some(value) = keys
                    .iter()
                    .find_map(|key| pick(key).filter(|value| !value.is_null()))
                {
                    error.insert(target.to_owned(), value);
                }
            }
            if let Some(details) = pick("details").filter(|value| value.is_object()) {
                error.insert("details".to_owned(), details);
            }
            return Ok(json!({
                "index": index,
                "name": name,
                "error": Value::Object(error),
            }));
        }
        if transport_failed {
            return Ok(json!({
                "index": index,
                "name": name,
                "error": {
                    "code": "PROVIDER_ERROR",
                    "message": "The connector gateway request failed unexpectedly.",
                },
            }));
        }
        Err("connector execute retries exhausted".to_owned())
    }
}

impl HostedConnectors for PortalHostedConnectors {
    fn available(&self) -> bool {
        self.token().is_some() && !self.gateway_origin.is_empty() && !self.portal_origin.is_empty()
    }

    fn ensure_identity(&self) -> Option<String> {
        if self.token().is_some() {
            return None;
        }
        let profile = self.profile.as_ref()?;
        let now = crate::guest_identity::now_epoch();
        if !crate::guest_identity::guest_identity_pending_with(profile, now)
            && crate::guest_identity::raw_nous_state(profile).is_none()
        {
            return None;
        }
        match crate::guest_identity::ensure_guest_identity_with(
            profile,
            self.transport.as_ref(),
            now,
        ) {
            Ok(()) => None,
            Err(error) => Some(crate::guest_identity::setup_failure_copy(&error)),
        }
    }

    fn list_connectors(&self) -> Result<Vec<Value>, String> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let mut path = "v1/connectors?limit=50".to_owned();
            if let Some(cursor) = &cursor {
                path.push_str("&cursor=");
                path.push_str(cursor);
            }
            let response = self.gateway_request("GET", &path, None)?;
            let (page, next) = list_items(&response.body)?;
            items.extend(page);
            if next.is_none() {
                return Ok(items);
            }
            cursor = next;
        }
        Err("connector list pagination incomplete".to_owned())
    }

    fn connections(
        &self,
        targets: &[HostedTarget],
        action: &str,
        force: bool,
    ) -> Result<Vec<Value>, String> {
        if action == "reconnect" {
            return self.prepare_reconnect(targets, force);
        }
        let names: Vec<String> = targets.iter().map(|target| target.name.clone()).collect();
        let alias = if targets.len() == 1 {
            targets[0].alias.as_deref()
        } else {
            None
        };
        let mut rows =
            self.gateway_connections(&names, false, alias, None, AGENT_TOOL_INITIATOR)?;
        self.enrich_failed_rows(&mut rows);
        Ok(rows)
    }

    fn rename(&self, connector: &str, alias: &str, to: &str) -> Result<Value, String> {
        let accounts = self.fetch_accounts()?;
        let rows: Vec<Value> = accounts
            .iter()
            .filter(|row| {
                row.get("connector")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case(connector))
            })
            .cloned()
            .collect();
        let matches: Vec<&Value> = rows
            .iter()
            .filter(|row| row.get("alias").and_then(Value::as_str) == Some(alias))
            .collect();
        let matches = if matches.len() == 1 {
            matches
        } else if matches.is_empty() {
            rows.iter()
                .filter(|row| {
                    nonempty(row.get("alias")).is_none()
                        && row.get("label").and_then(Value::as_str) == Some(alias)
                })
                .collect()
        } else {
            matches
        };
        if matches.len() != 1 {
            let mut names: Vec<String> = rows
                .iter()
                .filter_map(|row| nonempty(row.get("alias")).or_else(|| nonempty(row.get("label"))))
                .collect();
            names.sort();
            names.dedup();
            let found = if names.is_empty() {
                format!("The user has no {connector} account.")
            } else {
                format!("Its accounts are: {}.", names.join(", "))
            };
            let what = if matches.is_empty() {
                "No"
            } else {
                "More than one"
            };
            return Ok(json!({
                "error": format!("{what} {connector} account is called '{alias}'. {found}"),
            }));
        }
        let connection_id = matches[0]
            .get("connectionId")
            .or_else(|| matches[0].get("connection_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if connection_id.is_empty() {
            return Ok(json!({
                "error": format!("That {connector} account no longer exists. Use action status to list accounts."),
            }));
        }
        let path = format!(
            "/api/v1/connectors/accounts/{}",
            url_encode_segment(connection_id)
        );
        let response = match self.portal_request("PATCH", &path, Some(json!({"alias": to}))) {
            Ok(response) => response,
            Err(error) => {
                if error.contains("already used") || error.contains("409") {
                    return Ok(json!({
                        "error": format!("The name '{to}' is already used by another {connector} account. Pick another name."),
                    }));
                }
                if error.contains("no longer exists") || error.contains("connection_not_found") {
                    return Ok(json!({
                        "error": format!("That {connector} account no longer exists. Use action status to list accounts."),
                    }));
                }
                if error.contains("405") || error.contains("cannot rename") {
                    return Ok(json!({
                        "error": "This Nous Portal cannot rename connector accounts yet.",
                    }));
                }
                return Err(error);
            }
        };
        let account = normalize_account_row(&response.body)
            .ok_or_else(|| "invalid connector account response".to_owned())?;
        Ok(json!({
            "renamed": {
                "connector": account.get("connector").cloned().unwrap_or_else(|| json!(connector)),
                "alias": account.get("alias").cloned().unwrap_or_else(|| json!(to)),
                "label": account.get("label").cloned().unwrap_or(Value::Null),
            },
            "notice": format!("Tell the user their {connector} account '{alias}' is now called '{to}'."),
        }))
    }

    fn list_accounts(&self) -> Result<Vec<Value>, String> {
        self.fetch_accounts()
    }

    fn account_status(&self, connection_id: &str) -> Result<Option<Value>, String> {
        if self.gateway_origin.is_empty() {
            return Err("no tool gateway origin resolves".to_owned());
        }
        let url = format!(
            "{}/v1/connectors/accounts/{}",
            self.gateway_origin,
            url_encode_segment(connection_id)
        );
        let Some(headers) = self.headers(None) else {
            return Err("no portal access token available".to_owned());
        };
        let response = self.transport.send(&PortalHttpRequest {
            method: "GET".to_owned(),
            url,
            headers,
            body: None,
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
        })?;
        if response.success() {
            return normalize_account_row(&response.body)
                .map(Some)
                .ok_or_else(|| "invalid connector account".to_owned());
        }
        let error = response_error(&response);
        if error.code == "connection_not_found"
            || (error.status == Some(404)
                && response.body.get("error").and_then(Value::as_str)
                    == Some("connection_not_found"))
        {
            return Ok(None);
        }
        Err(error.message)
    }

    fn search_connectors(&self, queries: &[String]) -> Result<Value, String> {
        if queries.is_empty() {
            return Ok(json!({"results": [], "schemas": {}}));
        }
        let body = json!({
            "queries": queries
                .iter()
                .map(|query| json!({"useCase": query}))
                .collect::<Vec<_>>(),
        });
        let response = self
            .gateway_send("v1/connectors/search", body, 30, None)
            .map_err(|error| {
                if error == crate::connector_search::NOT_SET_UP {
                    error
                } else {
                    crate::connector_search::UNREACHABLE.to_owned()
                }
            })?;
        if response.success() {
            return Ok(response.body);
        }
        Err(self.leg_failure_token(&response))
    }

    fn describe_connectors(&self, names: &[String]) -> Result<Value, String> {
        let mut wanted: Vec<(String, [String; 2])> = Vec::new();
        let mut request_slugs: Vec<String> = Vec::new();
        for name in names {
            let Some(parsed) = crate::connector_search::parse_connector_name(name) else {
                continue;
            };
            if wanted.iter().any(|(composed, _)| composed == name) {
                continue;
            }
            let candidates =
                crate::connector_search::vendor_slug_candidates(&parsed.connector, &parsed.tool);
            for slug in &candidates {
                if !request_slugs.contains(slug) {
                    request_slugs.push(slug.clone());
                }
            }
            wanted.push((name.clone(), candidates));
        }
        if wanted.is_empty() {
            return Ok(json!({"tools": {}}));
        }
        let response = self
            .gateway_send(
                "v1/connectors/schemas",
                json!({"tools": request_slugs}),
                10,
                None,
            )
            .map_err(|error| {
                if error == crate::connector_search::NOT_SET_UP {
                    error
                } else {
                    crate::connector_search::UNREACHABLE.to_owned()
                }
            })?;
        if !response.success() {
            return Err(self.leg_failure_token(&response));
        }
        let schemas = response
            .body
            .get("schemas")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut tools = Map::new();
        for (composed, candidates) in wanted {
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
            let parameters = crate::connector_search::model_parameters(
                schema
                    .get("inputSchema")
                    .or_else(|| schema.get("input_schema"))
                    .unwrap_or(&Value::Null),
            );
            tools.insert(
                composed,
                json!({"description": description, "parameters": parameters}),
            );
        }
        Ok(json!({"tools": tools}))
    }

    fn execute_connector_calls(&self, calls: &[Value]) -> Result<Value, String> {
        let mut entries = Vec::new();
        for (index, call) in calls.iter().enumerate() {
            let name = call.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = call
                .get("arguments")
                .filter(|value| value.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            let Some(parsed) = crate::connector_search::parse_connector_name(name) else {
                let message = if crate::connector_search::is_connector_name(name) {
                    "Malformed connector tool name; expected connectors__<connector>__{tool}."
                } else {
                    "Unknown tool: connectors are not available in this session."
                };
                entries.push(crate::connector_search::error_entry(
                    index,
                    name,
                    "TOOL_NOT_FOUND",
                    message,
                ));
                continue;
            };
            let candidates =
                crate::connector_search::vendor_slug_candidates(&parsed.connector, &parsed.tool);
            let primary = candidates[0].as_str();
            let literal = candidates[1].as_str();
            let mut entry =
                self.execute_one_call(index, name, &parsed.connector, primary, &arguments)?;
            let missing = entry
                .get("error")
                .and_then(|error| error.get("code"))
                .and_then(Value::as_str)
                == Some("TOOL_NOT_FOUND");
            if missing && primary != literal {
                let fallback =
                    self.execute_one_call(index, name, &parsed.connector, literal, &arguments)?;
                let fallback_missing = fallback
                    .get("error")
                    .and_then(|error| error.get("code"))
                    .and_then(Value::as_str)
                    == Some("TOOL_NOT_FOUND");
                if !fallback_missing {
                    entry = fallback;
                }
            }
            entries.push(entry);
        }
        Ok(crate::connector_search::assemble_results(
            calls.len(),
            entries,
        ))
    }
}

fn url_encode_segment(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// Convenience constructor for tests: a profile-backed portal client with a fake transport.
pub fn portal_for_profile(
    profile: &Path,
    transport: Arc<dyn PortalTransport>,
) -> PortalHostedConnectors {
    PortalHostedConnectors::from_profile(profile).with_transport(transport)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_account_prefers_alias_then_unnamed_label() {
        let accounts = vec![
            json!({"connector": "gmail", "alias": "work", "label": "Work", "status": "active"}),
            json!({"connector": "gmail", "label": "Personal", "status": "active"}),
            json!({"connector": "gmail", "alias": "old", "label": "Old", "status": "inactive", "disabled": true}),
        ];
        assert_eq!(
            match_account(&accounts, "GMAIL", "work").unwrap()["alias"],
            "work"
        );
        assert_eq!(
            match_account(&accounts, "gmail", "Personal").unwrap()["label"],
            "Personal"
        );
        assert!(match_account(&accounts, "gmail", "old").is_none());
        assert!(match_account(&accounts, "gmail", "missing").is_none());
    }

    #[test]
    fn normalize_connection_result_accepts_camel_and_snake_fields() {
        let row = normalize_connection_result(&json!({
            "connector": "gmail",
            "status": "initiated",
            "connectUrl": "https://connect.example/gmail",
            "connectionId": "ca_1",
            "statusReason": "finish in browser",
            "reinitiated": true,
        }))
        .unwrap();
        assert_eq!(row["connect_url"], "https://connect.example/gmail");
        assert_eq!(row["connection_id"], "ca_1");
        assert_eq!(row["status_reason"], "finish in browser");
        assert_eq!(row["reinitiated"], true);
    }

    #[test]
    fn parse_error_reads_envelopes() {
        let headers = BTreeMap::new();
        let error = parse_error(
            403,
            &json!({"error": {"code": "POLICY_BLOCKED", "message": "not allowed"}}),
            &headers,
        );
        assert_eq!(error.code, "POLICY_BLOCKED");
        assert_eq!(error.message, "not allowed");
        let error = parse_error(401, &json!({"error": "NO_TOKEN"}), &headers);
        assert_eq!(error.code, "NO_TOKEN");
        assert_eq!(error.message, "tool gateway request failed with status 401");
    }
}

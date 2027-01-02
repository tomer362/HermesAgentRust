//! Concrete hosted-connector RPC registry backed by the Nous Tool Gateway and portal.
//!
//! Wires `connectors.*` / `connection.respond` to:
//! * [`PortalHostedConnectors`] for the gateway connector list and connection mints;
//! * [`PortalConnectorClient`] for the portal catalog, accounts, tools (cached ETag revalidation)
//!   and policy layers/writes;
//! * a bounded in-memory operation store for the connect card (`operation.status` / `.wake` /
//!   `connection.respond`) with injectable transport and clock seams for deterministic tests.
//!
//! The background watch thread, streaming `connection.update` frames and MCP/catalog operation
//! kinds remain out of scope; hosted connector targets are refreshed on `operation.wake` and the
//! operation deadline.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hermes_tools::connections::{HostedConnectors, HostedTarget};
use hermes_tools::guest_identity;
use hermes_tools::hosted_connectors::{
    PortalHostedConnectors, PortalTransport, ReqwestPortalTransport, connections_available_with,
};
use hermes_tools::portal_connectors::{
    self, PortalClientError, PortalClientErrorKind, PortalConnectorClient,
};
use serde_json::{Map, Value, json};

use crate::connectors::ConnectorRegistry;
use crate::protocol::RpcError;

const OPERATION_DEADLINE_SECONDS: f64 = 600.0;

fn refusal(code: i32, reason: &str, message: &str) -> RpcError {
    RpcError::new(code, message).with_data(json!({"reason": reason}))
}

fn invalid_params(message: &str) -> RpcError {
    refusal(4000, "INVALID_PARAMS", message)
}

fn invalid_answer() -> RpcError {
    refusal(4002, "INVALID_ANSWER", "Connection answer is invalid.")
}

fn unknown_operation() -> RpcError {
    refusal(
        4004,
        "UNKNOWN_OPERATION",
        "No open operation with that op_id.",
    )
}

fn request_failed() -> RpcError {
    refusal(
        5034,
        "CONNECTOR_REQUEST_FAILED",
        "Connector request failed. Try again explicitly.",
    )
}

fn auth_refusal(error: &PortalClientError) -> RpcError {
    if matches!(error.code.as_str(), "no_access" | "ORG_ACCESS_DENIED") {
        return refusal(
            4030,
            "ORG_ACCESS_DENIED",
            "This account cannot manage connectors for this organization.",
        );
    }
    if error.status == Some(401)
        || matches!(
            error.code.as_str(),
            "invalid_token" | "INVALID_TOKEN" | "NO_TOKEN"
        )
    {
        return refusal(4032, "NEEDS_NOUS_AUTH", "Sign in to use connectors.");
    }
    refusal(
        4030,
        "FORBIDDEN_SCOPE",
        "Connector access is not permitted for this account.",
    )
}

fn policy_auth_refusal(error: &PortalClientError) -> RpcError {
    if matches!(error.code.as_str(), "no_access" | "ORG_ACCESS_DENIED") {
        return refusal(
            4030,
            "ORG_ACCESS_DENIED",
            "This account cannot manage connectors for this organization.",
        );
    }
    if error.code == "forbidden" {
        return refusal(
            4030,
            "FORBIDDEN_SCOPE",
            "Connector policy cannot be changed for this member.",
        );
    }
    if error.status == Some(401)
        || matches!(
            error.code.as_str(),
            "invalid_token" | "INVALID_TOKEN" | "NO_TOKEN"
        )
    {
        return refusal(4032, "NEEDS_NOUS_AUTH", "Sign in to use connectors.");
    }
    refusal(
        5034,
        "POLICY_UNAVAILABLE",
        "Connector policy is unavailable.",
    )
}

fn policy_error_refusal(error: &PortalClientError) -> RpcError {
    match error.code.as_str() {
        "policy_changed" => refusal(
            4090,
            "POLICY_CONFLICT",
            "Connector policy changed. Refresh and try again.",
        ),
        "org_required" => refusal(
            4090,
            "ORG_REQUIRED",
            "Select an organization to manage connector rules.",
        ),
        "forbidden" => refusal(
            4030,
            "FORBIDDEN_SCOPE",
            "Connector policy cannot be changed for this member.",
        ),
        "no_access" => refusal(
            4030,
            "ORG_ACCESS_DENIED",
            "This account cannot manage connectors for this organization.",
        ),
        "invalid_connector_policy" => refusal(
            4000,
            "INVALID_POLICY",
            "Connector policy change is invalid.",
        ),
        code if code == format!("HTTP_{}", error.status.unwrap_or(0))
            && error.status == Some(400) =>
        {
            refusal(
                4000,
                "INVALID_POLICY",
                "Connector policy change is invalid.",
            )
        }
        _ => refusal(
            5034,
            "POLICY_UNAVAILABLE",
            "Connector policy is unavailable.",
        ),
    }
}

fn policy_get_error(error: &PortalClientError) -> RpcError {
    if error.kind == PortalClientErrorKind::Auth || matches!(error.status, Some(401 | 403)) {
        policy_auth_refusal(error)
    } else {
        policy_error_refusal(error)
    }
}

fn policy_set_error(error: &PortalClientError) -> RpcError {
    if error.kind == PortalClientErrorKind::Auth && error.status == Some(401) {
        return policy_auth_refusal(error);
    }
    if matches!(
        error.code.as_str(),
        "no_access" | "ORG_ACCESS_DENIED" | "forbidden"
    ) {
        return policy_error_refusal(error);
    }
    if error.status == Some(401)
        || matches!(
            error.code.as_str(),
            "invalid_token" | "INVALID_TOKEN" | "NO_TOKEN"
        )
    {
        return refusal(4032, "NEEDS_NOUS_AUTH", "Sign in to use connectors.");
    }
    policy_error_refusal(error)
}

fn contract_policy_rule_fields(body: &Value, out: &mut Map<String, Value>) {
    let mode = body.get("mode").and_then(Value::as_str).unwrap_or("");
    if !matches!(mode, "allow" | "deny") {
        return;
    }
    let mut tools = Map::new();
    if let Some(rules) = body.get("tools").and_then(Value::as_object) {
        for (connector, rule) in rules {
            let disabled = rule
                .get("disable")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            tools.insert(connector.clone(), Value::Array(disabled));
        }
    }
    out.insert("tools".to_owned(), Value::Object(tools));
    out.insert(
        "tags".to_owned(),
        body.get("tags").cloned().unwrap_or(Value::Null),
    );
    if mode == "allow" {
        out.insert(
            "connectors".to_owned(),
            body.get("connectors").cloned().unwrap_or_else(|| json!([])),
        );
    } else {
        out.insert(
            "disabled_connectors".to_owned(),
            body.get("disabledConnectors")
                .or_else(|| body.get("disabled_connectors"))
                .cloned()
                .unwrap_or_else(|| json!([])),
        );
    }
}

fn contract_policy_body(body: &Value) -> Value {
    let mut out = Map::new();
    if let Some(mode) = body.get("mode") {
        out.insert("mode".to_owned(), mode.clone());
    }
    contract_policy_rule_fields(body, &mut out);
    Value::Object(out)
}

fn contract_policy_effective(effective: &Value) -> Value {
    let mut out = Map::new();
    for key in ["version", "revision"] {
        if let Some(value) = effective.get(key) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    let issued = effective
        .get("issuedAtMs")
        .or_else(|| effective.get("issued_at_ms"))
        .cloned();
    if let Some(issued) = issued {
        out.insert("issued_at_ms".to_owned(), issued);
    }
    if let Some(mode) = effective.get("mode") {
        out.insert("mode".to_owned(), mode.clone());
    }
    contract_policy_rule_fields(effective, &mut out);
    Value::Object(out)
}

fn contract_policy_get(policy: &Value) -> Value {
    let layers: Vec<Value> = policy
        .get("layers")
        .and_then(Value::as_array)
        .map(|layers| {
            layers
                .iter()
                .map(|layer| {
                    json!({
                        "kind": layer.get("kind").cloned().unwrap_or(Value::Null),
                        "revision": layer.get("revision").cloned().unwrap_or(Value::Null),
                        "body": contract_policy_body(layer.get("body").unwrap_or(&Value::Null)),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "layers": layers,
        "effective": contract_policy_effective(policy.get("effective").unwrap_or(&Value::Null)),
    })
}

fn account_row_contract(row: &Value) -> Value {
    let pick = |names: &[&str]| -> Value {
        names
            .iter()
            .find_map(|name| row.get(*name).filter(|value| !value.is_null()).cloned())
            .unwrap_or(Value::Null)
    };
    json!({
        "connection_id": pick(&["connectionId", "connection_id"]),
        "connector": pick(&["connector"]),
        "status": pick(&["status"]),
        "status_reason": pick(&["statusReason", "status_reason"]),
        "label": pick(&["label"]),
        "alias": pick(&["alias"]),
        "active": pick(&["active"]),
        "disabled": row.get("disabled").and_then(Value::as_bool).unwrap_or(false),
        "created_at": pick(&["createdAt", "created_at"]),
        "updated_at": pick(&["updatedAt", "updated_at"]),
    })
}

fn connector_row_contract(row: &Value) -> Value {
    let pick = |names: &[&str]| -> Option<Value> {
        names
            .iter()
            .find_map(|name| row.get(*name).filter(|value| !value.is_null()).cloned())
    };
    let mut out = Map::new();
    out.insert(
        "connector".to_owned(),
        pick(&["connector"]).unwrap_or_else(|| json!("")),
    );
    out.insert(
        "enabled".to_owned(),
        pick(&["enabled"]).unwrap_or(Value::Bool(true)),
    );
    out.insert(
        "connected".to_owned(),
        pick(&["connected"]).unwrap_or(Value::Bool(false)),
    );
    out.insert(
        "connection_status".to_owned(),
        pick(&["connectionStatus", "connection_status"]).unwrap_or(Value::Null),
    );
    out.insert(
        "status_reason".to_owned(),
        pick(&["statusReason", "status_reason"]).unwrap_or(Value::Null),
    );
    out.insert(
        "gateway_disabled_tools".to_owned(),
        pick(&["disabledTools", "gateway_disabled_tools"]).unwrap_or_else(|| json!([])),
    );
    Value::Object(out)
}

fn owner_key(owner: &Value) -> String {
    match owner.get("type").and_then(Value::as_str) {
        Some("session") => format!(
            "session:{}",
            owner
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
        ),
        _ => "account".to_owned(),
    }
}

#[derive(Clone, Debug)]
struct StoredOperation {
    profile_root: PathBuf,
    owner_key: String,
    op_id: String,
    seq: u64,
    deadline_at: f64,
    settled_at: Option<f64>,
    settled_by: Option<String>,
    targets: Vec<Value>,
}

impl StoredOperation {
    fn target_resolved(target: &Value) -> bool {
        matches!(
            target.get("state").and_then(Value::as_str),
            Some("connected" | "skipped")
        )
    }

    fn all_resolved(&self) -> bool {
        !self.targets.is_empty() && self.targets.iter().all(Self::target_resolved)
    }

    fn bump(&mut self) {
        if self.settled_at.is_none() {
            self.seq += 1;
        }
    }

    fn view(&self) -> Value {
        json!({
            "op_id": self.op_id,
            "seq": self.seq,
            "deadline_at": self.deadline_at,
            "settled": self.settled_at.is_some(),
            "settled_at": self.settled_at,
            "settled_by": self.settled_by,
            "targets": self.targets,
        })
    }

    fn settle(&mut self, by: &str, now: f64) {
        if self.settled_at.is_some() {
            return;
        }
        self.settled_at = Some(now);
        self.settled_by = Some(by.to_owned());
        for target in &mut self.targets {
            if !Self::target_resolved(target)
                && let Some(object) = target.as_object_mut()
            {
                object.insert("state".to_owned(), json!("not_connected"));
                object.insert("resolved".to_owned(), json!(false));
            }
        }
        self.bump();
    }

    fn settle_if_all_resolved(&mut self, now: f64) {
        if self.settled_at.is_none() && self.all_resolved() {
            self.settle("all_resolved", now);
        }
    }

    fn poll_accounts(&mut self, hosted: &PortalHostedConnectors, now: f64) {
        if self.settled_at.is_some() {
            return;
        }
        let mut changed = false;
        for target in &mut self.targets {
            if target.get("state").and_then(Value::as_str) != Some("initiated") {
                continue;
            }
            let Some(connection_id) = target
                .get("connection_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            let Ok(Some(row)) = hosted.account_status(&connection_id) else {
                continue;
            };
            let status = row
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let reason = row
                .get("statusReason")
                .or_else(|| row.get("status_reason"))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            let next = match status.as_str() {
                "active" => Some("connected"),
                "failed" | "revoked" | "inactive" => Some("failed"),
                "expired" => Some("expired"),
                _ => None,
            };
            if let Some(next) = next
                && let Some(object) = target.as_object_mut()
            {
                object.insert("state".to_owned(), json!(next));
                object.insert(
                    "resolved".to_owned(),
                    json!(matches!(next, "connected" | "skipped")),
                );
                if let Some(reason) = reason {
                    object.insert("detail".to_owned(), json!(reason));
                }
                changed = true;
            }
        }
        if changed {
            self.bump();
        }
        if now >= self.deadline_at {
            self.settle("deadline", now);
        } else {
            self.settle_if_all_resolved(now);
        }
    }
}

#[derive(Clone)]
pub struct PortalConnectorRegistry {
    transport: Option<Arc<dyn PortalTransport>>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    operations: Arc<Mutex<HashMap<String, StoredOperation>>>,
}

impl Default for PortalConnectorRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for PortalConnectorRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PortalConnectorRegistry")
            .field("has_transport", &self.transport.is_some())
            .finish_non_exhaustive()
    }
}

impl PortalConnectorRegistry {
    pub fn new() -> Self {
        Self {
            transport: None,
            clock: Arc::new(guest_identity::now_epoch),
            operations: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Inject the portal/gateway HTTP transport used by every route and guest mint.
    pub fn with_transport(mut self, transport: Arc<dyn PortalTransport>) -> Self {
        self.transport = Some(transport);
        self
    }

    /// Inject the clock used by operations and cached tool lists.
    pub fn with_clock(mut self, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    fn transport(&self) -> Arc<dyn PortalTransport> {
        self.transport
            .clone()
            .unwrap_or_else(|| Arc::new(ReqwestPortalTransport))
    }

    fn client(&self, profile_root: &Path) -> PortalConnectorClient {
        let client = PortalConnectorClient::from_profile(profile_root);
        match &self.transport {
            Some(transport) => client.with_transport(Arc::clone(transport)),
            None => client,
        }
    }

    fn hosted(&self, profile_root: &Path) -> PortalHostedConnectors {
        let hosted = PortalHostedConnectors::from_profile(profile_root);
        match &self.transport {
            Some(transport) => hosted.with_transport(Arc::clone(transport)),
            None => hosted,
        }
    }

    fn ensure_guest(&self, profile_root: &Path) -> Result<(), RpcError> {
        let transport = self.transport();
        guest_identity::ensure_guest_identity_with(profile_root, transport.as_ref(), self.now())
            .map_err(|error| {
                refusal(
                    5034,
                    "CONNECTOR_REQUEST_FAILED",
                    &guest_identity::setup_failure_copy(&error),
                )
            })
    }

    fn lookup_operation(
        &self,
        profile_root: &Path,
        owner: Option<&Value>,
        op_id: &str,
        now: f64,
    ) -> Result<Option<StoredOperation>, RpcError> {
        let mut operations = self
            .operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(operation) = operations.get_mut(op_id) else {
            return Ok(None);
        };
        if operation.profile_root != profile_root {
            return Ok(None);
        }
        if let Some(owner) = owner
            && operation.owner_key != owner_key(owner)
        {
            return Ok(None);
        }
        if operation.settled_at.is_none() && now >= operation.deadline_at {
            operation.settle("deadline", now);
        }
        Ok(Some(operation.clone()))
    }

    fn store_operation(&self, operation: StoredOperation) {
        self.operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(operation.op_id.clone(), operation);
    }
}

impl ConnectorRegistry for PortalConnectorRegistry {
    fn available(&self, profile_root: &Path) -> bool {
        connections_available_with(profile_root, self.transport().as_ref(), self.now())
    }

    fn list(
        &self,
        profile_root: &Path,
        _owner: &Value,
        _params: &Map<String, Value>,
    ) -> Result<Value, RpcError> {
        if self.client(profile_root).authorization_token().is_none() {
            return Ok(json!({"available": true, "connectors": []}));
        }
        let items = self
            .hosted(profile_root)
            .list_connectors()
            .map_err(|_| request_failed())?;
        let connectors: Vec<Value> = items
            .iter()
            .map(|row| {
                if row.get("connector").and_then(Value::as_str).is_none() {
                    return Err(request_failed());
                }
                Ok(connector_row_contract(row))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({"available": true, "connectors": connectors}))
    }

    fn connect(
        &self,
        profile_root: &Path,
        owner: &Value,
        params: &Map<String, Value>,
    ) -> Result<Value, RpcError> {
        self.ensure_guest(profile_root)?;
        let client = self.client(profile_root);
        let reconnect = params
            .get("reconnect")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let action = if reconnect { "reconnect" } else { "connect" };
        let names: Vec<String> = params
            .get("connectors")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let mut alias = params
            .get("alias")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let repair_id = params
            .get("connection_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if alias.is_none()
            && let Some(id) = repair_id.as_deref()
            && let Ok(accounts) = client.list_accounts()
            && let Some(row) = accounts
                .iter()
                .find(|row| row.get("connectionId").and_then(Value::as_str) == Some(id))
        {
            alias = row
                .get("alias")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    row.get("label")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                });
        }
        let targets: Vec<HostedTarget> = names
            .iter()
            .map(|name| HostedTarget {
                name: name.clone(),
                alias: if names.len() == 1 {
                    alias.clone()
                } else {
                    None
                },
                to: None,
            })
            .collect();
        let rows = self
            .hosted(profile_root)
            .connections(&targets, action, false)
            .map_err(|_| request_failed())?;
        let mut by_name: HashMap<String, Vec<Value>> = HashMap::new();
        for row in rows {
            let name = row
                .get("connector")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            by_name.entry(name).or_default().push(row);
        }
        let now = self.now();
        let op_id: String = uuid::Uuid::new_v4()
            .simple()
            .to_string()
            .chars()
            .take(12)
            .collect();
        let mut operation = StoredOperation {
            profile_root: profile_root.to_path_buf(),
            owner_key: owner_key(owner),
            op_id: op_id.clone(),
            seq: 1,
            deadline_at: now + OPERATION_DEADLINE_SECONDS,
            settled_at: None,
            settled_by: None,
            targets: Vec::new(),
        };
        for target in &targets {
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
            let mut entry = Map::new();
            entry.insert("name".to_owned(), json!(target.name));
            entry.insert("kind".to_owned(), json!("connector"));
            entry.insert("action".to_owned(), json!(action));
            entry.insert("state".to_owned(), json!(state));
            entry.insert(
                "resolved".to_owned(),
                json!(matches!(state, "connected" | "skipped")),
            );
            if let Some(alias) = &target.alias {
                entry.insert("alias".to_owned(), json!(alias));
            }
            if let Some(row) = row {
                let detail = row
                    .get("status_reason")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .or_else(|| row.get("instruction").and_then(Value::as_str));
                if let Some(detail) = detail {
                    entry.insert("detail".to_owned(), json!(detail));
                }
                if let Some(url) = row
                    .get("connect_url")
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty())
                {
                    entry.insert("connect_url".to_owned(), json!(url));
                }
                if let Some(id) = row.get("connection_id").filter(|value| !value.is_null()) {
                    entry.insert("connection_id".to_owned(), id.clone());
                }
            }
            operation.targets.push(Value::Object(entry));
        }
        operation.settle_if_all_resolved(now);
        self.store_operation(operation.clone());
        Ok(operation.view())
    }

    fn catalog(&self, profile_root: &Path) -> Result<Value, RpcError> {
        let client = self.client(profile_root);
        let result = if client.authorization_token().is_some() {
            client.catalog()
        } else {
            client.public_catalog()
        };
        result.map_err(|error| {
            if error.kind == PortalClientErrorKind::Auth {
                auth_refusal(&error)
            } else {
                refusal(
                    5034,
                    "CATALOG_UNAVAILABLE",
                    "Connector catalog is unavailable.",
                )
            }
        })
    }

    fn accounts(&self, profile_root: &Path, connector: Option<&str>) -> Result<Value, RpcError> {
        let client = self.client(profile_root);
        let rows = if client.authorization_token().is_some() {
            client.list_accounts().map_err(|error| {
                if error.kind == PortalClientErrorKind::Auth {
                    auth_refusal(&error)
                } else {
                    refusal(
                        5034,
                        "ACCOUNTS_UNAVAILABLE",
                        "Connector accounts are unavailable.",
                    )
                }
            })?
        } else {
            Vec::new()
        };
        let accounts: Vec<Value> = rows
            .iter()
            .filter(|row| {
                connector.is_none_or(|connector| {
                    row.get("connector")
                        .and_then(Value::as_str)
                        .is_some_and(|name| name == connector)
                })
            })
            .map(account_row_contract)
            .collect();
        Ok(json!({"accounts": accounts}))
    }

    fn account_remove(&self, profile_root: &Path, connection_id: &str) -> Result<Value, RpcError> {
        self.ensure_guest(profile_root)?;
        let removed = self
            .client(profile_root)
            .delete_account(connection_id)
            .map_err(|error| match error.kind {
                PortalClientErrorKind::Auth => auth_refusal(&error),
                PortalClientErrorKind::NotFound => {
                    if error.code == "connection_not_found" {
                        refusal(4041, "CONNECTION_NOT_FOUND", "Connector account not found.")
                    } else {
                        refusal(
                            5034,
                            "ACCOUNTS_UNAVAILABLE",
                            "Connector accounts are unavailable.",
                        )
                    }
                }
                _ if error.code == "org_required" => refusal(
                    4090,
                    "ORG_REQUIRED",
                    "Select an organization to manage connector rules.",
                ),
                _ if error.code == "invalid_connection_id"
                    || matches!(error.status, Some(400))
                    || error.code == "HTTP_400" =>
                {
                    invalid_params("Connection id is invalid.")
                }
                _ => refusal(
                    5034,
                    "ACCOUNTS_UNAVAILABLE",
                    "Connector accounts are unavailable.",
                ),
            })?;
        Ok(json!({
            "connection_id": removed.get("connectionId").cloned().unwrap_or_else(|| json!(connection_id)),
            "connector": removed.get("connector").cloned().unwrap_or(Value::Null),
            "status": "removed",
        }))
    }

    fn account_rename(
        &self,
        profile_root: &Path,
        connection_id: &str,
        alias: &str,
    ) -> Result<Value, RpcError> {
        self.ensure_guest(profile_root)?;
        let account = self
            .client(profile_root)
            .rename_account(connection_id, alias)
            .map_err(|error| match error.kind {
                PortalClientErrorKind::Auth => auth_refusal(&error),
                PortalClientErrorKind::Conflict => {
                    refusal(4090, "ALIAS_TAKEN", "That name is already used.")
                }
                PortalClientErrorKind::NotFound => {
                    if error.code == "connection_not_found" {
                        refusal(4041, "CONNECTION_NOT_FOUND", "Connector account not found.")
                    } else {
                        refusal(
                            5034,
                            "ACCOUNTS_UNAVAILABLE",
                            "Connector accounts are unavailable.",
                        )
                    }
                }
                _ if error.code == "org_required" => refusal(
                    4090,
                    "ORG_REQUIRED",
                    "Select an organization to manage connector rules.",
                ),
                _ if error.status == Some(400)
                    || error.code == "invalid_alias"
                    || error.code == "HTTP_400" =>
                {
                    invalid_params("That name is invalid.")
                }
                _ => refusal(
                    5034,
                    "ACCOUNTS_UNAVAILABLE",
                    "Connector accounts are unavailable.",
                ),
            })?;
        Ok(account_row_contract(&account))
    }

    fn tools(&self, profile_root: &Path, slug: &str, refresh: bool) -> Result<Value, RpcError> {
        self.ensure_guest(profile_root)?;
        let client = self.client(profile_root);
        let listing =
            portal_connectors::read_tools(profile_root, &client, slug, refresh, self.now())
                .map_err(|error| match error.kind {
                    PortalClientErrorKind::InvalidSlug | PortalClientErrorKind::NotFound => {
                        refusal(4041, "CONNECTOR_NOT_FOUND", "Connector not found.")
                    }
                    PortalClientErrorKind::Auth => auth_refusal(&error),
                    _ => refusal(
                        5034,
                        "TOOLS_UNAVAILABLE",
                        "Connector tools are unavailable.",
                    ),
                })?;
        Ok(listing.to_json())
    }

    fn policy_get(&self, profile_root: &Path) -> Result<Value, RpcError> {
        let client = self.client(profile_root);
        client
            .require_authentication()
            .map_err(|error| policy_auth_refusal(&error))?;
        let policy = client.policy().map_err(|error| policy_get_error(&error))?;
        Ok(contract_policy_get(&policy))
    }

    fn policy_set(
        &self,
        profile_root: &Path,
        change: &Value,
        expected_revision: &str,
    ) -> Result<Value, RpcError> {
        self.ensure_guest(profile_root)?;
        let client = self.client(profile_root);
        client
            .require_authentication()
            .map_err(|error| policy_auth_refusal(&error))?;
        let policy = client.policy().map_err(|error| policy_get_error(&error))?;
        let member = policy
            .get("layers")
            .and_then(Value::as_array)
            .and_then(|layers| {
                layers
                    .iter()
                    .find(|layer| layer.get("kind").and_then(Value::as_str) == Some("member"))
            })
            .and_then(|layer| layer.get("body").cloned());
        let change_type = change
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_params("Connector parameters are invalid."))?;
        let connector = change
            .get("connector")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_params("Connector parameters are invalid."))?;
        let mut body = match change_type {
            "connector" => {
                let enabled = change
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| invalid_params("Connector parameters are invalid."))?;
                portal_connectors::compose_connector_write(member.as_ref(), connector, enabled)
            }
            "tools" => {
                let disabled: Vec<String> = change
                    .get("disabled_tools")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .ok_or_else(|| invalid_params("Connector parameters are invalid."))?;
                portal_connectors::compose_tools_write(member.as_ref(), connector, &disabled)
            }
            _ => return Err(invalid_params("Connector parameters are invalid.")),
        }
        .map_err(|_| {
            refusal(
                4000,
                "INVALID_POLICY",
                "Connector policy change is invalid.",
            )
        })?;
        if let Some(object) = body.as_object_mut() {
            object.insert("expectedRevision".to_owned(), json!(expected_revision));
        }
        let written = client
            .set_policy(body)
            .map_err(|error| policy_set_error(&error))?;
        Ok(json!({
            "revision": written.get("revision").cloned().unwrap_or(Value::Null),
            "effective": contract_policy_effective(written.get("effective").unwrap_or(&Value::Null)),
        }))
    }

    fn operation_status(
        &self,
        profile_root: &Path,
        owner: Option<&Value>,
        op_id: &str,
    ) -> Result<Value, RpcError> {
        let now = self.now();
        let operation = self
            .lookup_operation(profile_root, owner, op_id, now)?
            .ok_or_else(unknown_operation)?;
        Ok(operation.view())
    }

    fn operation_wake(
        &self,
        profile_root: &Path,
        owner: Option<&Value>,
        op_id: &str,
    ) -> Result<Value, RpcError> {
        let now = self.now();
        let mut operation = self
            .lookup_operation(profile_root, owner, op_id, now)?
            .ok_or_else(unknown_operation)?;
        operation.poll_accounts(&self.hosted(profile_root), now);
        self.store_operation(operation);
        Ok(json!({"status": "ok"}))
    }

    fn connection_respond(
        &self,
        profile_root: &Path,
        owner: Option<&Value>,
        op_id: &str,
        result: &Value,
    ) -> Result<Value, RpcError> {
        let now = self.now();
        let mut operation = self
            .lookup_operation(profile_root, owner, op_id, now)?
            .ok_or_else(unknown_operation)?;
        let entries = result
            .get("targets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in entries {
            let Some(name) = entry.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(target) = operation
                .targets
                .iter_mut()
                .find(|target| target.get("name").and_then(Value::as_str) == Some(name))
            else {
                continue;
            };
            let status = entry
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if status == "skipped" {
                let resolved = StoredOperation::target_resolved(target);
                if resolved || operation.settled_at.is_some() {
                    continue;
                }
                if let Some(object) = target.as_object_mut() {
                    object.insert("state".to_owned(), json!("skipped"));
                    object.insert("resolved".to_owned(), json!(true));
                    if let Some(detail) = entry
                        .get("detail")
                        .and_then(Value::as_str)
                        .filter(|detail| !detail.is_empty())
                    {
                        object.insert("detail".to_owned(), json!(detail));
                    }
                }
                operation.seq += 1;
            }
        }
        let settled_by = result.get("settled_by").and_then(Value::as_str);
        if matches!(settled_by, Some("continue" | "deadline" | "interrupt"))
            && !operation.all_resolved()
        {
            operation.settle(settled_by.unwrap_or("continue"), now);
        }
        operation.settle_if_all_resolved(now);
        let settled = operation.settled_at.is_some();
        self.store_operation(operation);
        if result
            .get("targets")
            .and_then(Value::as_array)
            .is_some_and(|entries| {
                entries.iter().any(|entry| {
                    !matches!(
                        entry.get("status").and_then(Value::as_str),
                        Some("approved" | "skipped")
                    )
                })
            })
        {
            return Err(invalid_answer());
        }
        Ok(json!({"status": "ok", "settled": settled}))
    }
}

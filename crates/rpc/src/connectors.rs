//! Hosted connector RPCs (`connectors.*` and `connection.respond`).
//!
//! The hosted connector gateway/portal is external to this port, so all operations route through
//! an injectable [`ConnectorRegistry`] seam. The default implementation is fail-closed: `list`
//! answers `{available: false, connectors: []}` and the other methods return upstream's typed
//! refusals (`4031 CONNECTORS_UNAVAILABLE`, `4032 NEEDS_NOUS_AUTH`, `4004 UNKNOWN_OPERATION`,
//! ...). Request/owner validation and refusal envelopes match `tui_gateway/methods_connectors*.py`
//! and `connector_refusals.py`.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

const E_NOT_OWNER: i32 = 4001;
const E_UNKNOWN_OPERATION: i32 = 4004;
const E_CONNECTORS_UNAVAILABLE: i32 = 4031;
const E_NEEDS_NOUS_AUTH: i32 = 4032;
const E_REQUEST_FAILED: i32 = 5034;

fn refusal(code: i32, reason: &str, message: &str) -> RpcError {
    RpcError::new(code, message).with_data(json!({"reason": reason}))
}

fn invalid_params() -> RpcError {
    refusal(4000, "INVALID_PARAMS", "Connector parameters are invalid.")
}

fn not_owner() -> RpcError {
    refusal(
        E_NOT_OWNER,
        "NOT_OWNER",
        "session not found or not owned by this transport",
    )
}

fn connectors_unavailable() -> RpcError {
    refusal(
        E_CONNECTORS_UNAVAILABLE,
        "CONNECTORS_UNAVAILABLE",
        "Connectors are not available in this session.",
    )
}

fn invalid_answer() -> RpcError {
    refusal(4002, "INVALID_ANSWER", "Connection answer is invalid.")
}

pub(crate) fn unknown_operation() -> RpcError {
    refusal(
        E_UNKNOWN_OPERATION,
        "UNKNOWN_OPERATION",
        "No open operation with that op_id.",
    )
}

pub(crate) fn needs_nous_auth() -> RpcError {
    refusal(
        E_NEEDS_NOUS_AUTH,
        "NEEDS_NOUS_AUTH",
        "Sign in to use connectors.",
    )
}

pub(crate) fn request_failed() -> RpcError {
    refusal(
        E_REQUEST_FAILED,
        "CONNECTOR_REQUEST_FAILED",
        "Connector request failed. Try again explicitly.",
    )
}

/// Injectable hosted connector service (`tools.connectors` + portal/gateway clients).
pub trait ConnectorRegistry: Send + Sync {
    fn available(&self, _profile_root: &Path) -> bool {
        false
    }

    fn list(
        &self,
        _profile_root: &Path,
        _owner: &Value,
        _params: &Map<String, Value>,
    ) -> Result<Value, RpcError> {
        Ok(json!({"available": self.available(_profile_root), "connectors": []}))
    }

    fn connect(
        &self,
        _profile_root: &Path,
        _owner: &Value,
        _params: &Map<String, Value>,
    ) -> Result<Value, RpcError> {
        Err(request_failed())
    }

    fn catalog(&self, _profile_root: &Path) -> Result<Value, RpcError> {
        Err(refusal(
            E_REQUEST_FAILED,
            "CATALOG_UNAVAILABLE",
            "Connector catalog is unavailable.",
        ))
    }

    fn accounts(&self, _profile_root: &Path, _connector: Option<&str>) -> Result<Value, RpcError> {
        Err(refusal(
            E_REQUEST_FAILED,
            "ACCOUNTS_UNAVAILABLE",
            "Connector accounts are unavailable.",
        ))
    }

    fn account_remove(
        &self,
        _profile_root: &Path,
        _connection_id: &str,
    ) -> Result<Value, RpcError> {
        Err(refusal(
            E_REQUEST_FAILED,
            "ACCOUNTS_UNAVAILABLE",
            "Connector accounts are unavailable.",
        ))
    }

    fn account_rename(
        &self,
        _profile_root: &Path,
        _connection_id: &str,
        _alias: &str,
    ) -> Result<Value, RpcError> {
        Err(refusal(
            E_REQUEST_FAILED,
            "ACCOUNTS_UNAVAILABLE",
            "Connector accounts are unavailable.",
        ))
    }

    fn tools(&self, _profile_root: &Path, _slug: &str, _refresh: bool) -> Result<Value, RpcError> {
        Err(refusal(
            E_REQUEST_FAILED,
            "TOOLS_UNAVAILABLE",
            "Connector tools are unavailable.",
        ))
    }

    fn policy_get(&self, _profile_root: &Path) -> Result<Value, RpcError> {
        Err(needs_nous_auth())
    }

    fn policy_set(
        &self,
        _profile_root: &Path,
        _change: &Value,
        _expected_revision: &str,
    ) -> Result<Value, RpcError> {
        Err(needs_nous_auth())
    }

    fn operation_status(
        &self,
        _profile_root: &Path,
        _owner: Option<&Value>,
        _op_id: &str,
    ) -> Result<Value, RpcError> {
        Err(unknown_operation())
    }

    fn operation_wake(
        &self,
        _profile_root: &Path,
        _owner: Option<&Value>,
        _op_id: &str,
    ) -> Result<Value, RpcError> {
        Err(unknown_operation())
    }

    fn connection_respond(
        &self,
        _profile_root: &Path,
        _owner: Option<&Value>,
        _op_id: &str,
        _result: &Value,
    ) -> Result<Value, RpcError> {
        Err(unknown_operation())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UnavailableConnectorRegistry;

impl ConnectorRegistry for UnavailableConnectorRegistry {}

fn param_string(params: &Map<String, Value>, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn valid_slug(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

fn valid_alias(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// Parse and validate `ConnectorOwner`. Returns the owner JSON and optional live session id.
fn parse_owner(
    params: &Map<String, Value>,
    live_session: &dyn Fn(&str) -> bool,
) -> Result<(Value, Option<String>), RpcError> {
    let Some(owner) = params.get("owner").and_then(Value::as_object) else {
        return Err(invalid_params());
    };
    let Some(kind) = owner.get("type").and_then(Value::as_str) else {
        return Err(invalid_params());
    };
    match kind {
        "account" => {
            if owner.keys().any(|key| key != "type") {
                return Err(invalid_params());
            }
            Ok((Value::Object(owner.clone()), None))
        }
        "session" => {
            if owner.keys().any(|key| key != "type" && key != "session_id") {
                return Err(invalid_params());
            }
            let Some(session_id) = owner
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|session_id| !session_id.is_empty())
                .map(str::to_owned)
            else {
                return Err(invalid_params());
            };
            if !live_session(&session_id) {
                return Err(not_owner());
            }
            Ok((Value::Object(owner.clone()), Some(session_id)))
        }
        _ => Err(invalid_params()),
    }
}

fn parse_operation_owner(
    params: &Map<String, Value>,
    live_session: &dyn Fn(&str) -> bool,
) -> Result<(Value, Option<String>), RpcError> {
    parse_owner(params, live_session)
}

fn require_op_id(params: &Map<String, Value>) -> Result<String, RpcError> {
    param_string(params, "op_id").ok_or_else(invalid_params)
}

fn validate_answer(result: &Value) -> Result<(), RpcError> {
    let Some(object) = result.as_object() else {
        return Err(invalid_answer());
    };
    if let Some(keys) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "targets" | "settled_by" | "said"))
    {
        let _ = keys;
        return Err(invalid_answer());
    }
    if let Some(targets) = object.get("targets") {
        let Some(targets) = targets.as_array() else {
            return Err(invalid_answer());
        };
        for target in targets {
            let Some(target) = target.as_object() else {
                return Err(invalid_answer());
            };
            if target
                .keys()
                .any(|key| !matches!(key.as_str(), "name" | "status" | "detail" | "env"))
            {
                return Err(invalid_answer());
            }
            let Some(name) = target
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                return Err(invalid_answer());
            };
            let _ = name;
            if !matches!(
                target.get("status").and_then(Value::as_str),
                Some("approved" | "skipped")
            ) {
                return Err(invalid_answer());
            }
            if let Some(detail) = target.get("detail")
                && !detail.is_string()
                && !detail.is_null()
            {
                return Err(invalid_answer());
            }
            if let Some(env) = target.get("env")
                && !env.is_null()
            {
                let Some(env) = env.as_object() else {
                    return Err(invalid_answer());
                };
                if env.values().any(|value| !value.is_string()) {
                    return Err(invalid_answer());
                }
            }
        }
    }
    if let Some(settled_by) = object.get("settled_by")
        && !settled_by.is_null()
        && !matches!(
            settled_by.as_str(),
            Some("all_resolved" | "continue" | "deadline" | "interrupt")
        )
    {
        return Err(invalid_answer());
    }
    if let Some(said) = object.get("said")
        && !said.is_null()
        && !said.is_string()
    {
        return Err(invalid_answer());
    }
    Ok(())
}

pub(crate) fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
    registry: &dyn ConnectorRegistry,
    live_session: &dyn Fn(&str) -> bool,
) -> Result<Value, RpcError> {
    match method {
        "connectors.list" => {
            let (owner, _) = parse_owner(params, live_session)?;
            if !registry.available(profile_root) {
                return Ok(json!({"available": false, "connectors": []}));
            }
            let value = registry.list(profile_root, &owner, params)?;
            Ok(value)
        }
        "connectors.connect" => {
            let (owner, _) = parse_owner(params, live_session)?;
            let connectors = params
                .get("connectors")
                .and_then(Value::as_array)
                .filter(|items| !items.is_empty())
                .ok_or_else(invalid_params)?;
            let mut names = Vec::new();
            for item in connectors {
                let Some(name) = item.as_str().map(str::trim).filter(|name| !name.is_empty())
                else {
                    return Err(invalid_params());
                };
                if !valid_slug(name) {
                    return Err(invalid_params());
                }
                names.push(name.to_owned());
            }
            let reconnect = params
                .get("reconnect")
                .map(Value::as_bool)
                .unwrap_or(Some(false))
                .unwrap_or(false);
            let alias = match params.get("alias") {
                None | Some(Value::Null) => None,
                Some(Value::String(alias)) => {
                    let alias = alias.trim();
                    if !valid_alias(alias) {
                        return Err(invalid_params());
                    }
                    Some(alias.to_owned())
                }
                _ => return Err(invalid_params()),
            };
            let connection_id = match params.get("connection_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(id)) if !id.trim().is_empty() => Some(id.trim().to_owned()),
                _ => return Err(invalid_params()),
            };
            if alias.is_some() && names.len() != 1 {
                return Err(invalid_params());
            }
            if connection_id.is_some() && (!reconnect || names.len() != 1 || alias.is_some()) {
                return Err(invalid_params());
            }
            if !registry.available(profile_root) {
                return Err(connectors_unavailable());
            }
            registry.connect(profile_root, &owner, params)
        }
        "connectors.catalog" => {
            if !registry.available(profile_root) {
                return Err(connectors_unavailable());
            }
            registry.catalog(profile_root)
        }
        "connectors.accounts" => {
            let connector = match params.get("connector") {
                None | Some(Value::Null) => None,
                Some(Value::String(slug)) => {
                    let slug = slug.trim();
                    if !valid_slug(slug) {
                        return Err(refusal(4000, "INVALID_PARAMS", "connector must be a slug."));
                    }
                    Some(slug.to_owned())
                }
                _ => {
                    return Err(refusal(4000, "INVALID_PARAMS", "connector must be a slug."));
                }
            };
            if !registry.available(profile_root) {
                return Err(connectors_unavailable());
            }
            registry.accounts(profile_root, connector.as_deref())
        }
        "connectors.accounts.remove" => {
            let Some(connection_id) = param_string(params, "connection_id") else {
                return Err(refusal(
                    4000,
                    "INVALID_PARAMS",
                    "connection_id is required.",
                ));
            };
            if !registry.available(profile_root) {
                return Err(connectors_unavailable());
            }
            registry.account_remove(profile_root, &connection_id)
        }
        "connectors.accounts.rename" => {
            let Some(connection_id) = param_string(params, "connection_id") else {
                return Err(refusal(
                    4000,
                    "INVALID_PARAMS",
                    "connection_id and a valid alias are required.",
                ));
            };
            let Some(alias) = params
                .get("alias")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|alias| valid_alias(alias))
            else {
                return Err(refusal(
                    4000,
                    "INVALID_PARAMS",
                    "connection_id and a valid alias are required.",
                ));
            };
            if !registry.available(profile_root) {
                return Err(connectors_unavailable());
            }
            registry.account_rename(profile_root, &connection_id, alias)
        }
        "connectors.tools" => {
            let Some(slug) = params
                .get("slug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|slug| valid_slug(slug))
            else {
                return Err(refusal(
                    4000,
                    "INVALID_PARAMS",
                    "slug and refresh are required parameters",
                ));
            };
            let refresh = match params.get("refresh") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(value)) => *value,
                _ => {
                    return Err(refusal(
                        4000,
                        "INVALID_PARAMS",
                        "slug and refresh are required parameters",
                    ));
                }
            };
            if !registry.available(profile_root) {
                return Err(connectors_unavailable());
            }
            registry.tools(profile_root, slug, refresh)
        }
        "connectors.policy.get" => {
            if !registry.available(profile_root) {
                return Err(connectors_unavailable());
            }
            registry.policy_get(profile_root)
        }
        "connectors.policy.set" => {
            let Some(change) = params.get("change").filter(|value| value.is_object()) else {
                return Err(invalid_params());
            };
            let Some(change_type) = change.get("type").and_then(Value::as_str) else {
                return Err(invalid_params());
            };
            match change_type {
                "tools" => {
                    let valid = change
                        .get("connector")
                        .and_then(Value::as_str)
                        .is_some_and(valid_slug)
                        && change
                            .get("disabled_tools")
                            .and_then(Value::as_array)
                            .is_some_and(|items| {
                                items.len() <= 2000 && items.iter().all(Value::is_string)
                            });
                    if !valid {
                        return Err(invalid_params());
                    }
                }
                "connector" => {
                    let valid = change
                        .get("connector")
                        .and_then(Value::as_str)
                        .is_some_and(valid_slug)
                        && change.get("enabled").is_some_and(Value::is_boolean);
                    if !valid {
                        return Err(invalid_params());
                    }
                }
                _ => return Err(invalid_params()),
            }
            let Some(revision) = params
                .get("expected_revision")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|revision| valid_policy_revision(revision))
            else {
                return Err(invalid_params());
            };
            if !registry.available(profile_root) {
                return Err(connectors_unavailable());
            }
            registry.policy_set(profile_root, change, revision)
        }
        "connectors.operation.status" => {
            let (owner, _) = parse_operation_owner(params, live_session)?;
            let op_id = require_op_id(params)?;
            registry.operation_status(profile_root, Some(&owner), &op_id)
        }
        "connectors.operation.wake" => {
            let (owner, _) = parse_operation_owner(params, live_session)?;
            let op_id = require_op_id(params)?;
            registry.operation_wake(profile_root, Some(&owner), &op_id)
        }
        "connection.respond" => {
            let (owner, _) = parse_operation_owner(params, live_session)?;
            let op_id = require_op_id(params)?;
            let result = params.get("result").ok_or_else(invalid_answer)?;
            validate_answer(result)?;
            registry.connection_respond(profile_root, Some(&owner), &op_id, result)
        }
        _ => Err(RpcError::new(
            crate::protocol::METHOD_NOT_FOUND,
            crate::protocol::unknown_method_message(method),
        )),
    }
}

fn valid_policy_revision(raw: &str) -> bool {
    if raw.len() != 26 {
        return false;
    }
    let mut chars = raw.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !('0'..='7').contains(&first) {
        return false;
    }
    chars.all(|ch| {
        ch.is_ascii_digit()
            || ('A'..='H').contains(&ch)
            || matches!(ch, 'J' | 'K' | 'M' | 'N' | 'P'..='T' | 'V'..='Z')
    })
}

//! Portal connector metadata client: policy, catalog, tool listing and account routes.
//!
//! Mirrors `tools/connectors/portal/client.py`, `tools/connectors/portal/policy.py`,
//! `tools/connectors/portal/wire.py` and `tools/connectors/portal/tools_cache.py` at the pinned
//! upstream commit. Everything runs over the shared injectable
//! [`crate::hosted_connectors::PortalTransport`] so tests exercise the exact wire contract
//! without network I/O.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::hosted_connectors::{
    PortalHttpRequest, PortalHttpResponse, PortalTransport, normalize_account_row, parse_error,
    resolve_portal_origin, response_request_id,
};

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 30;
pub const TOOLS_CACHE_TTL_SECONDS: f64 = 24.0 * 60.0 * 60.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortalClientErrorKind {
    Auth,
    NotFound,
    Conflict,
    RateLimited,
    Unavailable,
    InvalidResponse,
    InvalidSlug,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortalClientError {
    pub kind: PortalClientErrorKind,
    pub code: String,
    pub message: String,
    pub status: Option<u16>,
    pub request_id: Option<String>,
    pub retryable: bool,
}

impl PortalClientError {
    fn new(
        kind: PortalClientErrorKind,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            code: code.into(),
            message: message.into(),
            status: None,
            request_id: None,
            retryable: false,
        }
    }

    fn invalid_response(message: &str, status: Option<u16>, request_id: Option<String>) -> Self {
        Self {
            kind: PortalClientErrorKind::InvalidResponse,
            code: "INVALID_RESPONSE".to_owned(),
            message: message.to_owned(),
            status,
            request_id,
            retryable: false,
        }
    }

    fn invalid_slug() -> Self {
        Self::new(
            PortalClientErrorKind::InvalidSlug,
            "INVALID_CONNECTOR_SLUG",
            "connector must be a slug",
        )
    }

    pub fn is_auth(&self) -> bool {
        self.kind == PortalClientErrorKind::Auth
    }

    pub fn is_not_found(&self) -> bool {
        self.kind == PortalClientErrorKind::NotFound
    }
}

impl std::fmt::Display for PortalClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PortalClientError {}

/// Portal slug rule: `^[a-z0-9][a-z0-9_-]*$`.
pub fn validate_slug(slug: &str) -> Result<(), PortalClientError> {
    let bytes = slug.as_bytes();
    if bytes.is_empty()
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
    {
        return Err(PortalClientError::invalid_slug());
    }
    Ok(())
}

fn error_from_response(response: &PortalHttpResponse) -> PortalClientError {
    let parsed = parse_error(response.status, &response.body, &response.headers);
    let request_id = response_request_id(response).or_else(|| {
        response
            .body
            .get("requestId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    });
    let kind = match response.status {
        401 | 403 => PortalClientErrorKind::Auth,
        404 => PortalClientErrorKind::NotFound,
        409 => PortalClientErrorKind::Conflict,
        429 => PortalClientErrorKind::RateLimited,
        status if status >= 500 => PortalClientErrorKind::Unavailable,
        _ => PortalClientErrorKind::Other,
    };
    PortalClientError {
        kind,
        code: parsed.code,
        message: parsed.message,
        status: parsed.status.or(Some(response.status)),
        request_id,
        retryable: response.status >= 500,
    }
}

fn wrap_unavailable(error: PortalClientError, message: &str) -> PortalClientError {
    PortalClientError {
        kind: PortalClientErrorKind::Unavailable,
        message: message.to_owned(),
        ..error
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

/// The result of a tool-list fetch (`ConnectorToolsListing | NotModified`).
#[derive(Clone, Debug, PartialEq)]
pub enum ToolsFetch {
    Listing(Value),
    NotModified,
}

#[derive(Clone)]
pub struct PortalConnectorClient {
    origin: String,
    token_provider: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    transport: Arc<dyn PortalTransport>,
}

impl std::fmt::Debug for PortalConnectorClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PortalConnectorClient")
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

impl PortalConnectorClient {
    /// Production client for `profile`: origin from the profile environment/auth store, bearer
    /// read fresh per request, reqwest transport.
    pub fn from_profile(profile: &Path) -> Self {
        let owned = profile.to_path_buf();
        Self {
            origin: resolve_portal_origin(profile),
            token_provider: Arc::new(move || crate::hosted_connectors::nous_token(&owned)),
            transport: Arc::new(crate::hosted_connectors::ReqwestPortalTransport),
        }
    }

    /// Injectable form for tests and embedders.
    pub fn with_seams(
        origin: impl Into<String>,
        token_provider: impl Fn() -> Option<String> + Send + Sync + 'static,
        transport: Arc<dyn PortalTransport>,
    ) -> Self {
        Self {
            origin: origin.into().trim_end_matches('/').to_owned(),
            token_provider: Arc::new(token_provider),
            transport,
        }
    }

    pub fn with_transport(&self, transport: Arc<dyn PortalTransport>) -> Self {
        Self {
            origin: self.origin.clone(),
            token_provider: Arc::clone(&self.token_provider),
            transport,
        }
    }

    pub fn with_token(&self, token: Option<String>) -> Self {
        Self {
            origin: self.origin.clone(),
            token_provider: Arc::new(move || token.clone()),
            transport: Arc::clone(&self.transport),
        }
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn authorization_token(&self) -> Option<String> {
        (self.token_provider)().filter(|token| !token.trim().is_empty())
    }

    pub fn require_authentication(&self) -> Result<(), PortalClientError> {
        if self.authorization_token().is_some() {
            return Ok(());
        }
        let mut error = PortalClientError::new(
            PortalClientErrorKind::Auth,
            "NO_TOKEN",
            "portal authorization required",
        );
        error.status = Some(401);
        Err(error)
    }

    fn headers(
        &self,
        extra: Option<(&str, &str)>,
        public: bool,
    ) -> Result<BTreeMap<String, String>, PortalClientError> {
        let mut headers = BTreeMap::new();
        headers.insert("Accept".to_owned(), "application/json".to_owned());
        headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        headers.insert(
            "User-Agent".to_owned(),
            format!("hermes-agent/{}", env!("CARGO_PKG_VERSION")),
        );
        if !public {
            let token = self.authorization_token().ok_or_else(|| {
                let mut error = PortalClientError::new(
                    PortalClientErrorKind::Auth,
                    "NO_TOKEN",
                    "portal authorization required",
                );
                error.status = Some(401);
                error
            })?;
            headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
        }
        if let Some((name, value)) = extra {
            headers.insert(name.to_owned(), value.to_owned());
        }
        Ok(headers)
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        extra: Option<(&str, &str)>,
        public: bool,
    ) -> Result<PortalHttpResponse, PortalClientError> {
        let headers = self.headers(extra, public)?;
        let response = self
            .transport
            .send(&PortalHttpRequest {
                method: method.to_owned(),
                url: format!("{}{}", self.origin.trim_end_matches('/'), path),
                headers,
                body,
                timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            })
            .map_err(|_| PortalClientError {
                kind: PortalClientErrorKind::Unavailable,
                code: "TRANSPORT_ERROR".to_owned(),
                message: "portal connector metadata unavailable".to_owned(),
                status: None,
                request_id: None,
                retryable: true,
            })?;
        if response.status == 304 || response.success() {
            return Ok(response);
        }
        Err(error_from_response(&response))
    }

    fn parse_object(
        response: &PortalHttpResponse,
        message: &str,
    ) -> Result<Map<String, Value>, PortalClientError> {
        let request_id = response_request_id(response);
        response.body.as_object().cloned().ok_or_else(|| {
            PortalClientError::invalid_response(message, Some(response.status), request_id.clone())
        })
    }

    fn parse_tools(response: &PortalHttpResponse) -> Result<Value, PortalClientError> {
        let message = "portal tools unavailable";
        let object = Self::parse_object(response, message)?;
        let request_id = response_request_id(response);
        let invalid = || {
            PortalClientError::invalid_response(message, Some(response.status), request_id.clone())
        };
        let connector = object
            .get("connector")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(invalid)?;
        let toolkit_version = object
            .get("toolkitVersion")
            .or_else(|| object.get("toolkit_version"))
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let tools = object
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        let mut normalized_tools = Vec::with_capacity(tools.len());
        for tool in tools {
            let tool_object = tool.as_object().ok_or_else(invalid)?;
            let slug = tool_object
                .get("slug")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            let name = tool_object
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            let description = tool_object
                .get("description")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            let facet = match tool_object.get("facet").and_then(Value::as_str) {
                Some("read" | "write" | "destructive" | "unclassified") => tool_object
                    .get("facet")
                    .and_then(Value::as_str)
                    .unwrap_or("unclassified"),
                Some(_) => "unclassified",
                None => "unclassified",
            };
            let hints: Vec<Value> = tool_object
                .get("hints")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|hint| json!(hint))
                        .collect()
                })
                .unwrap_or_default();
            let categories: Vec<Value> = tool_object
                .get("categories")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|category| json!(category.to_lowercase()))
                        .collect()
                })
                .unwrap_or_default();
            let no_auth = tool_object
                .get("noAuth")
                .or_else(|| tool_object.get("no_auth"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let deprecated = tool_object
                .get("deprecated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            normalized_tools.push(json!({
                "slug": slug,
                "name": name,
                "description": description,
                "facet": facet,
                "hints": hints,
                "categories": categories,
                "no_auth": no_auth,
                "deprecated": deprecated,
            }));
        }
        let etag = response
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("etag"))
            .map(|(_, value)| value.clone())
            .or_else(|| {
                object
                    .get("etag")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        Ok(json!({
            "connector": connector,
            "toolkit_version": toolkit_version,
            "etag": etag,
            "tools": normalized_tools,
        }))
    }

    /// `GET /api/v1/connectors/{slug}/tools` (`If-None-Match` supported).
    pub fn tools(
        &self,
        slug: &str,
        if_none_match: Option<&str>,
    ) -> Result<ToolsFetch, PortalClientError> {
        validate_slug(slug)?;
        let path = format!("/api/v1/connectors/{slug}/tools");
        let extra = if_none_match
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| ("If-None-Match", value));
        let response = match self.request("GET", &path, None, extra, false) {
            Ok(response) => response,
            Err(error) => {
                if error.is_auth() || (error.is_not_found() && error.code == "connector_not_found")
                {
                    return Err(error);
                }
                return Err(wrap_unavailable(error, "portal tools unavailable"));
            }
        };
        if response.status == 304 {
            return Ok(ToolsFetch::NotModified);
        }
        Self::parse_tools(&response).map(ToolsFetch::Listing)
    }

    fn parse_catalog(response: &PortalHttpResponse) -> Result<Value, PortalClientError> {
        let message = "portal catalog unavailable";
        let object = Self::parse_object(response, message)?;
        let request_id = response_request_id(response);
        let invalid = || {
            PortalClientError::invalid_response(message, Some(response.status), request_id.clone())
        };
        let rows = object
            .get("connectors")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        let mut connectors = Vec::with_capacity(rows.len());
        for row in rows {
            let row = row.as_object().ok_or_else(invalid)?;
            let slug = row
                .get("slug")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            let name = row
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            let description = row
                .get("description")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            let category = row
                .get("category")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            let logo_url = row
                .get("logoUrl")
                .or_else(|| row.get("logo_url"))
                .and_then(Value::as_str)
                .map(|value| json!(value))
                .unwrap_or(Value::Null);
            connectors.push(json!({
                "slug": slug,
                "name": name,
                "description": description,
                "category": category,
                "logo_url": logo_url,
            }));
        }
        Ok(json!({"connectors": connectors}))
    }

    /// `GET /api/v1/connectors/catalog` (authenticated member catalog).
    pub fn catalog(&self) -> Result<Value, PortalClientError> {
        let response = self.request("GET", "/api/v1/connectors/catalog", None, None, false)?;
        Self::parse_catalog(&response)
    }

    /// `GET /api/v1/connectors/catalog/public` (sent without a bearer for callers without one).
    pub fn public_catalog(&self) -> Result<Value, PortalClientError> {
        let response =
            self.request("GET", "/api/v1/connectors/catalog/public", None, None, true)?;
        Self::parse_catalog(&response)
    }

    fn parse_account_row(
        row: &Value,
        message: &str,
        status: u16,
        request_id: Option<String>,
    ) -> Result<Value, PortalClientError> {
        let invalid =
            || PortalClientError::invalid_response(message, Some(status), request_id.clone());
        let normalized = normalize_account_row(row).ok_or_else(invalid)?;
        let connection_id = normalized
            .get("connectionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(invalid)?;
        let _ = connection_id;
        let connector = normalized
            .get("connector")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(invalid)?;
        let _ = connector;
        let state = normalized
            .get("status")
            .and_then(Value::as_str)
            .filter(|value| {
                matches!(
                    *value,
                    "pending" | "active" | "failed" | "expired" | "revoked" | "inactive"
                )
            })
            .ok_or_else(invalid)?;
        let _ = state;
        if normalized
            .get("label")
            .and_then(Value::as_str)
            .is_none_or(|label| label.is_empty())
        {
            return Err(invalid());
        }
        if !normalized.get("active").is_some_and(Value::is_boolean) {
            return Err(invalid());
        }
        let mut object = normalized;
        if !object.get("disabled").is_some_and(Value::is_boolean) {
            object["disabled"] = json!(false);
        }
        for key in ["createdAt", "updatedAt"] {
            if object.get(key).and_then(Value::as_str).is_none() {
                return Err(invalid());
            }
        }
        Ok(object)
    }

    /// `GET /api/v1/connectors/accounts`.
    pub fn list_accounts(&self) -> Result<Vec<Value>, PortalClientError> {
        let message = "portal accounts unavailable";
        let response = self.request("GET", "/api/v1/connectors/accounts", None, None, false)?;
        let object = Self::parse_object(&response, message)?;
        let request_id = response_request_id(&response);
        let accounts = object
            .get("accounts")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                PortalClientError::invalid_response(
                    message,
                    Some(response.status),
                    request_id.clone(),
                )
            })?;
        accounts
            .iter()
            .map(|row| Self::parse_account_row(row, message, response.status, request_id.clone()))
            .collect()
    }

    /// `PATCH /api/v1/connectors/accounts/{id}`.
    pub fn rename_account(
        &self,
        connection_id: &str,
        alias: &str,
    ) -> Result<Value, PortalClientError> {
        let path = format!(
            "/api/v1/connectors/accounts/{}",
            url_encode_segment(connection_id)
        );
        let response = self.request("PATCH", &path, Some(json!({"alias": alias})), None, false)?;
        let request_id = response_request_id(&response);
        Self::parse_account_row(
            &response.body,
            "portal accounts unavailable",
            response.status,
            request_id,
        )
    }

    /// `DELETE /api/v1/connectors/accounts/{id}`.
    pub fn delete_account(&self, connection_id: &str) -> Result<Value, PortalClientError> {
        let path = format!(
            "/api/v1/connectors/accounts/{}",
            url_encode_segment(connection_id)
        );
        let response = self.request("DELETE", &path, None, None, false)?;
        let message = "portal accounts unavailable";
        let normalized = normalize_account_row(&response.body).ok_or_else(|| {
            PortalClientError::invalid_response(
                message,
                Some(response.status),
                response_request_id(&response),
            )
        })?;
        if normalized
            .get("connector")
            .and_then(Value::as_str)
            .is_none()
            || normalized
                .get("connectionId")
                .and_then(Value::as_str)
                .is_none()
            || normalized.get("status").and_then(Value::as_str) != Some("removed")
        {
            return Err(PortalClientError::invalid_response(
                message,
                Some(response.status),
                response_request_id(&response),
            ));
        }
        Ok(normalized)
    }

    fn validate_policy_body(body: &Value) -> bool {
        let Some(object) = body.as_object() else {
            return false;
        };
        let Some(mode) = object.get("mode").and_then(Value::as_str) else {
            return false;
        };
        match mode {
            "unrestricted" | "deny-all" => {}
            "allow" => {
                if !object
                    .get("connectors")
                    .and_then(Value::as_array)
                    .is_some_and(|items| items.iter().all(Value::is_string))
                {
                    return false;
                }
            }
            "deny" => {
                let disabled = object
                    .get("disabledConnectors")
                    .or_else(|| object.get("disabled_connectors"));
                if !disabled
                    .and_then(Value::as_array)
                    .is_some_and(|items| items.iter().all(Value::is_string))
                {
                    return false;
                }
            }
            _ => return false,
        }
        if let Some(tools) = object.get("tools") {
            let Some(tools) = tools.as_object() else {
                return false;
            };
            for rule in tools.values() {
                let Some(rule) = rule.as_object() else {
                    return false;
                };
                let disabled = rule.get("disable").and_then(Value::as_array);
                if !disabled.is_some_and(|items| items.iter().all(Value::is_string)) {
                    return false;
                }
            }
        }
        if let Some(tags) = object.get("tags").filter(|value| !value.is_null()) {
            let Some(tags) = tags.as_object() else {
                return false;
            };
            for key in ["enable", "disable"] {
                if let Some(value) = tags.get(key).filter(|value| !value.is_null())
                    && !value
                        .as_array()
                        .is_some_and(|items| items.iter().all(Value::is_string))
                {
                    return false;
                }
            }
        }
        true
    }

    fn validate_effective(effective: &Value) -> bool {
        let Some(object) = effective.as_object() else {
            return false;
        };
        if object.get("version").and_then(Value::as_i64) != Some(1) {
            return false;
        }
        if !object
            .get("revision")
            .and_then(Value::as_str)
            .is_some_and(|revision| !revision.is_empty())
        {
            return false;
        }
        if !object
            .get("issuedAtMs")
            .or_else(|| object.get("issued_at_ms"))
            .and_then(Value::as_i64)
            .is_some()
        {
            return false;
        }
        Self::validate_policy_body(effective)
    }

    fn parse_policy(
        response: &PortalHttpResponse,
        message: &str,
    ) -> Result<Value, PortalClientError> {
        let object = Self::parse_object(response, message)?;
        let request_id = response_request_id(response);
        let invalid = || {
            PortalClientError::invalid_response(message, Some(response.status), request_id.clone())
        };
        let layers = object
            .get("layers")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        for layer in layers {
            let layer = layer.as_object().ok_or_else(invalid)?;
            if !matches!(
                layer.get("kind").and_then(Value::as_str),
                Some("org" | "role" | "member")
            ) {
                return Err(invalid());
            }
            if !layer
                .get("revision")
                .and_then(Value::as_str)
                .is_some_and(|revision| !revision.is_empty())
            {
                return Err(invalid());
            }
            let body = layer.get("body").ok_or_else(invalid)?;
            if !Self::validate_policy_body(body) {
                return Err(invalid());
            }
        }
        let effective = object.get("effective").ok_or_else(invalid)?;
        if !Self::validate_effective(effective) {
            return Err(invalid());
        }
        Ok(response.body.clone())
    }

    /// `GET /api/v1/connectors/policy`.
    pub fn policy(&self) -> Result<Value, PortalClientError> {
        let response = self.request("GET", "/api/v1/connectors/policy", None, None, false)?;
        Self::parse_policy(&response, "portal policy unavailable")
    }

    /// `PUT /api/v1/connectors/policy`.
    pub fn set_policy(&self, body: Value) -> Result<Value, PortalClientError> {
        let response = self.request("PUT", "/api/v1/connectors/policy", Some(body), None, false)?;
        let message = "portal policy unavailable";
        let object = Self::parse_object(&response, message)?;
        let request_id = response_request_id(&response);
        let invalid = || {
            PortalClientError::invalid_response(message, Some(response.status), request_id.clone())
        };
        if !object
            .get("revision")
            .and_then(Value::as_str)
            .is_some_and(|revision| !revision.is_empty())
        {
            return Err(invalid());
        }
        if !object
            .get("effective")
            .is_some_and(Self::validate_effective)
        {
            return Err(invalid());
        }
        Ok(response.body.clone())
    }
}

fn member_layer(member_body: Option<&Value>) -> Result<(&'static str, Vec<String>, bool), String> {
    let Some(body) = member_body else {
        return Ok(("disabledConnectors", Vec::new(), false));
    };
    let Some(object) = body.as_object() else {
        return Err("connector must be a slug".to_owned());
    };
    let mode = object.get("mode").and_then(Value::as_str).unwrap_or("");
    let names = |raw: Option<&Value>| -> Vec<String> {
        raw.and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    match mode {
        "unrestricted" => Ok(("disabledConnectors", Vec::new(), false)),
        "deny-all" => Ok(("connectors", Vec::new(), true)),
        "allow" => Ok(("connectors", names(object.get("connectors")), true)),
        "deny" => Ok((
            "disabledConnectors",
            names(
                object
                    .get("disabledConnectors")
                    .or_else(|| object.get("disabled_connectors")),
            ),
            false,
        )),
        _ => Err("connector must be a slug".to_owned()),
    }
}

fn member_error() -> String {
    "connector must be a slug".to_owned()
}

/// Compose one member connector-policy change (`portal/policy.py::compose_connector_write`).
pub fn compose_connector_write(
    member_body: Option<&Value>,
    connector: &str,
    enabled: bool,
) -> Result<Value, String> {
    validate_slug(connector).map_err(|_| member_error())?;
    let (key, values, allow) = member_layer(member_body)?;
    let mut retained: Vec<Value> = values
        .into_iter()
        .filter(|item| item != connector)
        .map(Value::String)
        .collect();
    if enabled == allow {
        retained.push(Value::String(connector.to_owned()));
    }
    let mut out = Map::new();
    out.insert("scope".to_owned(), json!("member"));
    out.insert(key.to_owned(), Value::Array(retained));
    Ok(Value::Object(out))
}

/// Compose one member tool-list policy change (`portal/policy.py::compose_tools_write`).
pub fn compose_tools_write(
    member_body: Option<&Value>,
    connector: &str,
    disabled_tools: &[String],
) -> Result<Value, String> {
    validate_slug(connector).map_err(|_| member_error())?;
    let (key, values, allow) = member_layer(member_body)?;
    if (values.iter().any(|item| item == connector)) != allow {
        return Err("connector is off in the member policy".to_owned());
    }
    if disabled_tools
        .iter()
        .any(|tool| tool.is_empty() || tool.len() > 256)
    {
        return Err(
            "disabled_tools must contain non-empty tool slugs up to 256 characters".to_owned(),
        );
    }
    let mut out = Map::new();
    out.insert("scope".to_owned(), json!("member"));
    out.insert(
        key.to_owned(),
        Value::Array(values.into_iter().map(Value::String).collect()),
    );
    let mut tools = Map::new();
    tools.insert(
        connector.to_owned(),
        Value::Array(disabled_tools.iter().cloned().map(Value::String).collect()),
    );
    out.insert("tools".to_owned(), Value::Object(tools));
    Ok(Value::Object(out))
}

/// The cached/current tool list returned by [`read_tools`].
#[derive(Clone, Debug, PartialEq)]
pub struct ToolsRead {
    pub connector: String,
    pub toolkit_version: String,
    pub etag: String,
    pub fetched_at: f64,
    pub source: String,
    pub stale: bool,
    pub tools: Vec<Value>,
}

impl ToolsRead {
    fn from_listing(
        listing: &Value,
        fetched_at: f64,
        source: &str,
    ) -> Result<Self, PortalClientError> {
        let message = "portal tools unavailable";
        let object = listing
            .as_object()
            .ok_or_else(|| PortalClientError::invalid_response(message, None, None))?;
        let connector = object
            .get("connector")
            .and_then(Value::as_str)
            .ok_or_else(|| PortalClientError::invalid_response(message, None, None))?;
        let toolkit_version = object
            .get("toolkit_version")
            .and_then(Value::as_str)
            .ok_or_else(|| PortalClientError::invalid_response(message, None, None))?;
        let etag = object
            .get("etag")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let tools = object
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| PortalClientError::invalid_response(message, None, None))?;
        Ok(Self {
            connector: connector.to_owned(),
            toolkit_version: toolkit_version.to_owned(),
            etag,
            fetched_at,
            source: source.to_owned(),
            stale: false,
            tools,
        })
    }

    fn to_cache_json(&self) -> Value {
        json!({
            "etag": self.etag,
            "toolkit_version": self.toolkit_version,
            "connector": self.connector,
            "tools": self.tools,
            "fetched_at": self.fetched_at,
        })
    }

    fn from_cache(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let connector = object.get("connector")?.as_str()?.to_owned();
        let toolkit_version = object.get("toolkit_version")?.as_str()?.to_owned();
        let etag = object.get("etag")?.as_str()?.to_owned();
        let fetched_at = object.get("fetched_at")?.as_f64()?;
        let tools = object.get("tools")?.as_array()?.clone();
        if !tools.iter().all(Value::is_object) {
            return None;
        }
        Some(Self {
            connector,
            toolkit_version,
            etag,
            fetched_at,
            source: "cache".to_owned(),
            stale: false,
            tools,
        })
    }

    /// The contract JSON shape for `connectors.tools`.
    pub fn to_json(&self) -> Value {
        json!({
            "connector": self.connector,
            "toolkit_version": self.toolkit_version,
            "etag": self.etag,
            "fetched_at": self.fetched_at,
            "source": self.source,
            "stale": self.stale,
            "tools": self.tools,
        })
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// First 16 hex chars of SHA-256 of the JWT `sub` claim, or None for an opaque/non-JWT token.
pub fn member_key(token: Option<&str>) -> Option<String> {
    let token = token?;
    if token.matches('.').count() != 2 {
        return None;
    }
    let claims = crate::web::entitlement::decode_jwt_claims(token)?;
    let subject = claims.get("sub").and_then(Value::as_str)?;
    if subject.is_empty() {
        return None;
    }
    Some(hex_digest(subject.as_bytes()).chars().take(16).collect())
}

fn cache_path(home: &Path, origin: &str, member_key: &str, slug: &str) -> PathBuf {
    let origin_key: String = hex_digest(origin.as_bytes()).chars().take(16).collect();
    home.join("cache")
        .join("connectors")
        .join(origin_key)
        .join(member_key)
        .join(format!("{slug}.json"))
}

fn read_cached(path: &Path) -> Option<ToolsRead> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    ToolsRead::from_cache(&value)
}

fn store_cached(path: &Path, entry: &ToolsRead) -> Result<(), PortalClientError> {
    crate::profile_store::write_private_json(path, &entry.to_cache_json()).map_err(|error| {
        PortalClientError::new(
            PortalClientErrorKind::Other,
            "CACHE_WRITE_FAILED",
            format!("could not cache connector tools: {error}"),
        )
    })
}

/// Read a connector's tool list through the member-scoped cache with ETag revalidation.
/// `home` is the Hermes/profile root (the cache lives under `<home>/cache/connectors/`).
pub fn read_tools(
    home: &Path,
    client: &PortalConnectorClient,
    slug: &str,
    refresh: bool,
    now: f64,
) -> Result<ToolsRead, PortalClientError> {
    validate_slug(slug)?;
    let token = client.authorization_token();
    let Some(member_key) = member_key(token.as_deref()) else {
        return match client.tools(slug, None)? {
            ToolsFetch::Listing(listing) => ToolsRead::from_listing(&listing, now, "network"),
            ToolsFetch::NotModified => Err(PortalClientError::invalid_response(
                "portal tools unavailable",
                None,
                None,
            )),
        };
    };
    let path = cache_path(home, client.origin(), &member_key, slug);
    let cached = read_cached(&path);
    let age = cached.as_ref().map(|entry| now - entry.fetched_at);
    if !refresh
        && let Some(entry) = cached.as_ref()
        && age.is_some_and(|age| (0.0..TOOLS_CACHE_TTL_SECONDS).contains(&age))
    {
        return Ok(entry.clone());
    }
    let if_none_match = cached.as_ref().map(|entry| entry.etag.as_str());
    let fetched = client.tools(slug, if_none_match);
    let listing = match fetched {
        Ok(ToolsFetch::Listing(listing)) => listing,
        Ok(ToolsFetch::NotModified) => {
            let Some(mut entry) = cached else {
                return Err(PortalClientError::invalid_response(
                    "portal tools unavailable",
                    None,
                    None,
                ));
            };
            entry.fetched_at = now;
            entry.source = "revalidated".to_owned();
            entry.stale = false;
            store_cached(&path, &entry)?;
            return Ok(entry);
        }
        Err(error) => {
            if error.kind == PortalClientErrorKind::NotFound {
                let _ = std::fs::remove_file(&path);
                return Err(error);
            }
            if error.kind == PortalClientErrorKind::Auth {
                return Err(error);
            }
            if let Some(mut entry) = cached {
                entry.stale = true;
                return Ok(entry);
            }
            return Err(error);
        }
    };
    let entry = ToolsRead::from_listing(&listing, now, "network")?;
    store_cached(&path, &entry)?;
    Ok(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct QueueTransport {
        requests: Arc<Mutex<Vec<PortalHttpRequest>>>,
        responses: Arc<Mutex<VecDeque<Result<PortalHttpResponse, String>>>>,
    }

    impl QueueTransport {
        fn push(&self, status: u16, body: Value) {
            self.push_headers(status, body, BTreeMap::new());
        }

        fn push_headers(&self, status: u16, body: Value, headers: BTreeMap<String, String>) {
            self.responses
                .lock()
                .unwrap()
                .push_back(Ok(PortalHttpResponse {
                    status,
                    headers,
                    body,
                }));
        }

        fn requests(&self) -> Vec<PortalHttpRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl PortalTransport for QueueTransport {
        fn send(&self, request: &PortalHttpRequest) -> Result<PortalHttpResponse, String> {
            self.requests.lock().unwrap().push(request.clone());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("unexpected request".to_owned()))
        }
    }

    fn make_client(transport: &QueueTransport, token: Option<&str>) -> PortalConnectorClient {
        let token = token.map(str::to_owned);
        PortalConnectorClient::with_seams(
            "https://portal.example/",
            move || token.clone(),
            Arc::new(transport.clone()),
        )
    }

    fn jwt(claims: Value) -> String {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = engine.encode(r#"{"alg":"none"}"#);
        let payload = engine.encode(claims.to_string());
        format!("{header}.{payload}.sig")
    }

    #[test]
    fn slug_validation_matches_portal_rule() {
        assert!(validate_slug("gmail").is_ok());
        assert!(validate_slug("google_drive-2").is_ok());
        assert!(validate_slug("").is_err());
        assert!(validate_slug("Gmail").is_err());
        assert!(validate_slug("-gmail").is_err());
        assert!(validate_slug("gmail/../x").is_err());
    }

    #[test]
    fn catalog_public_and_member_routes_normalize_rows() {
        let transport = QueueTransport::default();
        transport.push(
            200,
            json!({"connectors": [{
                "slug": "gmail",
                "name": "Gmail",
                "description": "Mail",
                "category": "Email",
                "logoUrl": "https://logo.example/gmail.png",
                "ignored": true,
            }]}),
        );
        let auth = make_client(&transport, Some("tok"));
        let catalog = auth.catalog().unwrap();
        assert_eq!(
            catalog["connectors"][0],
            json!({"slug": "gmail", "name": "Gmail", "description": "Mail", "category": "Email", "logo_url": "https://logo.example/gmail.png"})
        );
        let requests = transport.requests();
        assert_eq!(
            requests[0].url,
            "https://portal.example/api/v1/connectors/catalog"
        );
        assert_eq!(requests[0].headers["Authorization"], "Bearer tok");

        let transport = QueueTransport::default();
        transport.push(
            200,
            json!({"connectors": [{
                "slug": "linear", "name": "Linear", "description": "Issues", "category": "Work",
            }]}),
        );
        let anon = make_client(&transport, None);
        let public = anon.public_catalog().unwrap();
        assert_eq!(public["connectors"][0]["logo_url"], Value::Null);
        let requests = transport.requests();
        assert_eq!(
            requests[0].url,
            "https://portal.example/api/v1/connectors/catalog/public"
        );
        assert!(!requests[0].headers.contains_key("Authorization"));

        // Invalid catalog payload fails with INVALID_RESPONSE.
        let transport = QueueTransport::default();
        transport.push(200, json!({"connectors": [{"slug": "x"}]}));
        let error = make_client(&transport, Some("tok")).catalog().unwrap_err();
        assert_eq!(error.kind, PortalClientErrorKind::InvalidResponse);
        assert_eq!(error.message, "portal catalog unavailable");
        assert_eq!(error.code, "INVALID_RESPONSE");
    }

    #[test]
    fn tools_listing_normalizes_facets_etag_and_304() {
        let transport = QueueTransport::default();
        let mut headers = BTreeMap::new();
        headers.insert("ETag".to_owned(), "\"etag-1\"".to_owned());
        transport.push_headers(
            200,
            json!({
                "connector": "gmail",
                "toolkitVersion": "v2",
                "etag": "body-etag",
                "tools": [{
                    "slug": "send",
                    "name": "Send",
                    "description": "Send mail",
                    "facet": "weird",
                    "hints": ["x"],
                    "categories": ["Mail", "Email"],
                    "noAuth": true,
                    "deprecated": false,
                }],
            }),
            headers,
        );
        let auth = make_client(&transport, Some("tok"));
        let ToolsFetch::Listing(listing) = auth.tools("gmail", Some("\"old\"")).unwrap() else {
            panic!("expected listing");
        };
        assert_eq!(listing["connector"], "gmail");
        assert_eq!(listing["toolkit_version"], "v2");
        assert_eq!(listing["etag"], "\"etag-1\"");
        assert_eq!(listing["tools"][0]["facet"], "unclassified");
        assert_eq!(listing["tools"][0]["categories"], json!(["mail", "email"]));
        assert_eq!(listing["tools"][0]["no_auth"], true);
        let requests = transport.requests();
        assert_eq!(
            requests[0].url,
            "https://portal.example/api/v1/connectors/gmail/tools"
        );
        assert_eq!(requests[0].headers["If-None-Match"], "\"old\"");
        assert_eq!(requests[0].method, "GET");

        let transport = QueueTransport::default();
        transport.push(304, Value::Null);
        assert_eq!(
            make_client(&transport, Some("tok"))
                .tools("gmail", None)
                .unwrap(),
            ToolsFetch::NotModified
        );

        // connector_not_found propagates NotFound; other 404s become tools unavailable.
        let transport = QueueTransport::default();
        transport.push(
            404,
            json!({"error": {"code": "connector_not_found", "message": "nope"}}),
        );
        let error = make_client(&transport, Some("tok"))
            .tools("gmail", None)
            .unwrap_err();
        assert_eq!(error.kind, PortalClientErrorKind::NotFound);
        assert_eq!(error.code, "connector_not_found");
        let transport = QueueTransport::default();
        transport.push(
            404,
            json!({"error": {"code": "unknown_route", "message": "nope"}}),
        );
        let error = make_client(&transport, Some("tok"))
            .tools("gmail", None)
            .unwrap_err();
        assert_eq!(error.kind, PortalClientErrorKind::Unavailable);
        assert_eq!(error.message, "portal tools unavailable");
        assert_eq!(error.code, "unknown_route");

        // Missing bearer is an auth error.
        let transport = QueueTransport::default();
        let error = make_client(&transport, None)
            .tools("gmail", None)
            .unwrap_err();
        assert_eq!(error.kind, PortalClientErrorKind::Auth);
        assert_eq!(error.code, "NO_TOKEN");
        assert_eq!(error.status, Some(401));
    }

    #[test]
    fn accounts_route_filters_and_errors() {
        let transport = QueueTransport::default();
        transport.push(
            200,
            json!({"accounts": [{
                "connectionId": "ca/1",
                "connector": "gmail",
                "status": "active",
                "label": "work@example.com",
                "alias": "work",
                "active": true,
                "disabled": false,
                "createdAt": "2026-01-01",
                "updatedAt": "2026-01-02",
            }]}),
        );
        let client = make_client(&transport, Some("tok"));
        let accounts = client.list_accounts().unwrap();
        assert_eq!(accounts[0]["connectionId"], "ca/1");
        assert_eq!(accounts[0]["alias"], "work");
        assert_eq!(accounts[0]["disabled"], false);

        let transport = QueueTransport::default();
        transport.push(
            200,
            json!({"connectionId": "ca/1", "connector": "gmail", "status": "active", "label": "Work", "active": true, "createdAt": "a", "updatedAt": "b", "alias": "home"}),
        );
        let renamed = make_client(&transport, Some("tok"))
            .rename_account("ca/1", "home")
            .unwrap();
        assert_eq!(renamed["alias"], "home");
        let request = &transport.requests()[0];
        assert_eq!(request.method, "PATCH");
        assert!(request.url.ends_with("/api/v1/connectors/accounts/ca%2F1"));
        assert_eq!(request.body, Some(json!({"alias": "home"})));

        let transport = QueueTransport::default();
        transport.push(
            200,
            json!({"connectionId": "ca/1", "connector": "gmail", "status": "removed"}),
        );
        let removed = make_client(&transport, Some("tok"))
            .delete_account("ca/1")
            .unwrap();
        assert_eq!(removed["status"], "removed");
        assert_eq!(transport.requests()[0].method, "DELETE");
    }

    #[test]
    fn policy_get_set_and_compose_writes() {
        let transport = QueueTransport::default();
        let policy_body = json!({
            "layers": [{
                "kind": "member",
                "id": "m1",
                "revision": "rev1",
                "body": {"mode": "allow", "connectors": ["gmail"], "tools": {"gmail": {"disable": ["send"]}}},
            }],
            "effective": {
                "version": 1,
                "revision": "rev1",
                "issuedAtMs": 1700000000000_i64,
                "mode": "allow",
                "connectors": ["gmail"],
                "tools": {"gmail": {"disable": ["send"]}},
                "tags": null,
            },
        });
        transport.push(200, policy_body.clone());
        let policy = make_client(&transport, Some("tok")).policy().unwrap();
        assert_eq!(policy, policy_body);
        assert_eq!(
            transport.requests()[0].url,
            "https://portal.example/api/v1/connectors/policy"
        );

        let transport = QueueTransport::default();
        transport.push(
            200,
            json!({"revision": "rev2", "effective": {
                "version": 1, "revision": "rev2", "issuedAtMs": 1, "mode": "deny-all"
            }}),
        );
        let body = compose_connector_write(
            Some(&json!({"mode": "allow", "connectors": ["gmail"]})),
            "gmail",
            false,
        )
        .unwrap();
        assert_eq!(body, json!({"scope": "member", "connectors": []}));
        let mut body = body;
        body["expectedRevision"] = json!("rev1");
        let result = make_client(&transport, Some("tok"))
            .set_policy(body)
            .unwrap();
        assert_eq!(result["revision"], "rev2");
        assert_eq!(transport.requests()[0].method, "PUT");
        assert_eq!(
            transport.requests()[0].body.as_ref().unwrap()["expectedRevision"],
            "rev1"
        );

        // Default unrestricted member layer writes into disabledConnectors.
        assert_eq!(
            compose_connector_write(None, "gmail", true).unwrap(),
            json!({"scope": "member", "disabledConnectors": []})
        );
        assert_eq!(
            compose_connector_write(None, "gmail", false).unwrap(),
            json!({"scope": "member", "disabledConnectors": ["gmail"]})
        );
        // Deny layer keeps existing disabled connectors and adds the new one.
        assert_eq!(
            compose_connector_write(
                Some(&json!({"mode": "deny", "disabledConnectors": ["notion"]})),
                "gmail",
                false,
            )
            .unwrap(),
            json!({"scope": "member", "disabledConnectors": ["notion", "gmail"]})
        );
        // Tools write requires the connector to be on in the member policy.
        let error = compose_tools_write(
            Some(&json!({"mode": "allow", "connectors": ["notion"]})),
            "gmail",
            &[],
        )
        .unwrap_err();
        assert_eq!(error, "connector is off in the member policy");
        let error = compose_tools_write(None, "gmail", &["x".repeat(257)]).unwrap_err();
        assert!(error.contains("disabled_tools must contain"));
        assert_eq!(
            compose_tools_write(None, "gmail", &["send".to_owned()]).unwrap(),
            json!({"scope": "member", "disabledConnectors": [], "tools": {"gmail": ["send"]}})
        );
        let error = compose_connector_write(None, "Bad Slug", true).unwrap_err();
        assert_eq!(error, "connector must be a slug");
    }

    #[test]
    fn tools_cache_ttl_etag_stale_and_not_found() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let member = jwt(json!({"sub": "member-1", "exp": 9_999}));
        let listing = json!({
            "connector": "gmail",
            "toolkit_version": "v1",
            "etag": "e1",
            "tools": [{"slug": "send", "name": "Send", "description": "d", "facet": "write", "hints": [], "categories": [], "no_auth": false, "deprecated": false}],
        });
        let transport = QueueTransport::default();
        transport.push(200, listing.clone());
        let auth = make_client(&transport, Some(&member));
        let first = read_tools(home, &auth, "gmail", false, 1_000.0).unwrap();
        assert_eq!(first.source, "network");
        assert!(!first.stale);
        assert_eq!(transport.requests().len(), 1);
        // Cached entry is under <home>/cache/connectors/<origin>/<member>/gmail.json.
        let cache_file = |root: &Path| {
            let children: Vec<_> = walk_files(root);
            assert_eq!(children.len(), 1, "{children:?}");
            children[0].clone()
        };
        let cached_path = cache_file(home);
        assert!(cached_path.ends_with("gmail.json"));
        // Fresh cache hit makes no request.
        let second = read_tools(home, &auth, "gmail", false, 1_010.0).unwrap();
        assert_eq!(second.source, "cache");
        assert_eq!(second.fetched_at, 1_000.0);
        assert_eq!(transport.requests().len(), 1);
        // Refresh sends If-None-Match and a 304 stores revalidated.
        transport.push(304, Value::Null);
        let third = read_tools(home, &auth, "gmail", true, 1_020.0).unwrap();
        assert_eq!(third.source, "revalidated");
        assert_eq!(third.fetched_at, 1_020.0);
        let requests = transport.requests();
        assert_eq!(requests[1].headers["If-None-Match"], "e1");
        // TTL expiry revalidates; a 500 falls back to the stale cache.
        transport.push(500, json!({"error": {"code": "DOWN", "message": "down"}}));
        let stale = read_tools(
            home,
            &auth,
            "gmail",
            false,
            1_020.0 + TOOLS_CACHE_TTL_SECONDS + 1.0,
        )
        .unwrap();
        assert!(stale.stale);
        assert_eq!(stale.source, "cache");
        // Auth failures propagate and keep the cache; connector_not_found unlinks it.
        transport.push(
            401,
            json!({"error": {"code": "invalid_token", "message": "bad"}}),
        );
        let error = read_tools(home, &auth, "gmail", true, 1_030.0).unwrap_err();
        assert_eq!(error.kind, PortalClientErrorKind::Auth);
        assert!(cached_path.is_file());
        transport.push(
            404,
            json!({"error": {"code": "connector_not_found", "message": "gone"}}),
        );
        let error = read_tools(home, &auth, "gmail", true, 1_040.0).unwrap_err();
        assert_eq!(error.kind, PortalClientErrorKind::NotFound);
        assert!(!cached_path.is_file());
        // Opaque tokens bypass the cache and never send If-None-Match.
        let transport = QueueTransport::default();
        transport.push(200, listing);
        let opaque = make_client(&transport, Some("opaque-token"));
        let direct = read_tools(home, &opaque, "gmail", false, 1_050.0).unwrap();
        assert_eq!(direct.source, "network");
        assert!(
            !transport.requests()[0]
                .headers
                .contains_key("If-None-Match")
        );
        assert_eq!(member_key(Some("opaque")), None);
        assert_eq!(member_key(Some(&member)).unwrap().len(), 16);
    }

    fn walk_files(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(path);
                }
            }
        }
        out
    }
}

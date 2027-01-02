//! Dashboard-mediated MCP OAuth: start a browser PKCE/DCR flow whose redirect URI is the
//! dashboard callback route, poll/cancel the flow, and relay the OAuth provider redirect after
//! constant-time state validation.
//!
//! Mirrors upstream `hermes_cli/web_routers/mcp.py` (`/api/mcp/servers/{name}/auth`,
//! `/api/mcp/oauth/flows/{flow_id}`, `/api/mcp/oauth/callback/{server_name}`) on top of
//! `hermes_tools::mcp::OAuthFlowRegistry`. The callback route is public (the browser arrives
//! without a dashboard credential) and validates state inside the flow registry; start/status/
//! cancel remain behind the dashboard auth gate.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hermes_tools::mcp::manage;
use hermes_tools::mcp::{
    CIMD_HOSTING_PATH, CallbackDeliveryError, CimdDocument, serve_cimd_document,
    validate_dashboard_redirect_uri,
};
use serde::Deserialize;
use serde_json::json;

use super::super::GatewayState;
use super::{CONTENT_SECURITY_POLICY, json_error};

#[derive(Clone, Debug, Default, Deserialize)]
pub(super) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    iss: Option<String>,
}

fn encode_path_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn request_origin(headers: &HeaderMap) -> Result<String, String> {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|host| {
            !host.is_empty()
                && !host
                    .chars()
                    .any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | ' ' | '@' | '?' | '#'))
        })
        .ok_or_else(|| "Missing or invalid Host header".to_owned())?;
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| value.eq_ignore_ascii_case("https"))
        .map(|_| "https")
        .unwrap_or("http");
    Ok(format!("{scheme}://{host}"))
}

fn callback_redirect_uri(
    headers: &HeaderMap,
    name: &str,
    configured_uri: Option<&str>,
) -> Result<String, Response> {
    if let Some(uri) = configured_uri.filter(|uri| !uri.trim().is_empty()) {
        return validate_dashboard_redirect_uri(uri)
            .map_err(|error| json_error(StatusCode::BAD_REQUEST, error));
    }
    let origin =
        request_origin(headers).map_err(|error| json_error(StatusCode::BAD_REQUEST, error))?;
    let uri = format!(
        "{origin}/api/mcp/oauth/callback/{}",
        encode_path_segment(name)
    );
    validate_dashboard_redirect_uri(&uri)
        .map_err(|error| json_error(StatusCode::BAD_REQUEST, error))
}

/// `POST /api/mcp/servers/{name}/auth`.
pub(super) async fn start_mcp_auth(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    let name = name.trim().to_owned();
    if name.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "MCP server name is required");
    }
    let configured = manage::configured_servers(&state.profile_root);
    let Some(entry) = configured.get(&name) else {
        return json_error(StatusCode::NOT_FOUND, format!("Server '{name}' not found"));
    };
    let Some(url) = entry
        .get("url")
        .and_then(serde_json::Value::as_str)
        .filter(|url| !url.trim().is_empty())
    else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "stdio servers authenticate via env keys, not OAuth",
        );
    };
    let has_headers = entry
        .get("headers")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|headers| !headers.is_empty());
    if has_headers && entry.get("auth").and_then(serde_json::Value::as_str) != Some("oauth") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "This server uses header/API-key auth, not OAuth",
        );
    }
    let mut entry = entry.clone();
    entry["auth"] = json!("oauth");
    let config = match manage::parse_entry_config(&state.profile_root, &name, &entry, None) {
        Ok(config) => config,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error),
    };
    let redirect_uri =
        match callback_redirect_uri(&headers, &name, config.oauth.redirect_uri.as_deref()) {
            Ok(uri) => uri,
            Err(response) => return response,
        };
    let registry = state.dashboard.mcp_oauth_flows();
    let started = match registry
        .start_dashboard_flow(
            &state.profile_root,
            &name,
            url,
            &config.oauth,
            &redirect_uri,
        )
        .await
    {
        Ok(started) => started,
        Err(error) if error.contains("already in progress") => {
            return json_error(StatusCode::CONFLICT, error);
        }
        Err(error) if error.contains("Too many") => {
            return json_error(StatusCode::TOO_MANY_REQUESTS, error);
        }
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error),
    };
    let snapshot = registry
        .snapshot_flow_by_id(&state.profile_root, &started.session_id)
        .unwrap_or_else(|_| {
            json!({
                "flow_id": started.session_id,
                "server_name": name,
                "status": "authorization_required",
                "authorization_url": started.auth_url,
                "error": null,
                "tools": [],
                "discovery_error": null,
            })
        });
    Json(snapshot).into_response()
}

/// `GET /api/mcp/oauth/flows/{flow_id}`.
pub(super) async fn mcp_auth_status(
    State(state): State<GatewayState>,
    Path(flow_id): Path<String>,
) -> Response {
    match state
        .dashboard
        .mcp_oauth_flows()
        .snapshot_flow_by_id(&state.profile_root, &flow_id)
    {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(_) => json_error(StatusCode::NOT_FOUND, "OAuth flow not found or expired"),
    }
}

/// `DELETE /api/mcp/oauth/flows/{flow_id}`.
pub(super) async fn cancel_mcp_auth(
    State(state): State<GatewayState>,
    Path(flow_id): Path<String>,
) -> Response {
    match state
        .dashboard
        .mcp_oauth_flows()
        .cancel_flow_by_id(&state.profile_root, &flow_id)
    {
        None => Json(json!({"ok": true, "status": "expired"})).into_response(),
        Some(value) => {
            let status = value
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("error");
            Json(json!({"ok": true, "status": status})).into_response()
        }
    }
}

fn html_page(status: StatusCode, body: &'static str) -> Response {
    let mut response = (status, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    response
}

/// `GET /oauth/client-metadata.json`: host the public CIMD document for self-hosted deployments
/// that point `oauth.client_metadata_url` at this origin. Public (the authorization server
/// fetches it without dashboard credentials) and token-free. A valid profile-published document
/// (`<profile>/oauth/client-metadata.json`) wins; otherwise the built-in default is served.
pub(super) async fn client_metadata_document(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    let _ = tokio::task::spawn_blocking(move || {
        hermes_tools::mcp::reconcile_profile_cimd_document(&root)
    })
    .await;
    let document = hermes_tools::mcp::load_profile_document(&state.profile_root)
        .unwrap_or_else(CimdDocument::hermes_default);
    let rendered = serve_cimd_document(CIMD_HOSTING_PATH, &document);
    let status = StatusCode::from_u16(rendered.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (status, rendered.body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(rendered.content_type),
    );
    if rendered.status == 200 {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=300"),
        );
    }
    response
}

/// `GET /api/mcp/oauth/callback/{server_name}` (public route; state is validated in the registry).
pub(super) async fn mcp_oauth_callback(
    State(state): State<GatewayState>,
    Path(server_name): Path<String>,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let result = state.dashboard.mcp_oauth_flows().deliver_browser_callback(
        &state.profile_root,
        &server_name,
        query.code.as_deref(),
        query.state.as_deref(),
        query.error.as_deref(),
        query.iss.as_deref(),
    );
    let had_error = query.error.is_some_and(|error| !error.trim().is_empty());
    match result {
        Ok(_) if had_error => html_page(
            StatusCode::BAD_REQUEST,
            "<h1>Authorization failed</h1><p>Return to Hermes for details.</p>",
        ),
        Ok(_) => html_page(
            StatusCode::OK,
            "<h1>Authorization received</h1><p>You can close this tab and return to Hermes.</p>",
        ),
        Err(CallbackDeliveryError::NotFound) => html_page(
            StatusCode::NOT_FOUND,
            "<h1>OAuth flow expired</h1><p>Return to Hermes and try again.</p>",
        ),
        Err(CallbackDeliveryError::AlreadyReceived) => html_page(
            StatusCode::CONFLICT,
            "<h1>OAuth callback rejected</h1><p>The callback was invalid or already used.</p>",
        ),
        Err(CallbackDeliveryError::StateMismatch | CallbackDeliveryError::Invalid) => html_page(
            StatusCode::BAD_REQUEST,
            "<h1>OAuth callback rejected</h1><p>The callback was invalid or already used.</p>",
        ),
    }
}

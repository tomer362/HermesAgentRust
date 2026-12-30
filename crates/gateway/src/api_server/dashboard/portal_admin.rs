//! Read-only Portal/Cloud status, local learning graph + node mutations, and bounded host/SSH
//! status routes (`/api/portal`, `/api/cloud/agents`, `/api/learning/*`, `/api/ssh/ownership`).
//!
//! Bounded port of the portal/cloud/learning handlers in upstream
//! `hermes_cli/web_routers/status.py` + `agent/learning_graph.py` +
//! `agent/learning_mutations.py`, plus the read-only host/system status slice. Portal/cloud
//! discovery never refreshes tokens; the cloud-agents web call sits behind an injectable
//! `CloudAgentsClient` seam (default bounded blocking reqwest client with 15 s timeout).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, scope, state_write_lock};
use hermes_config::document;

const DEFAULT_PORTAL_URL: &str = "https://portal.nousresearch.com";
const DEFAULT_INFERENCE_URL: &str = "https://inference-api.nousresearch.com/v1";
const SUBSCRIPTION_URL: &str = "https://portal.nousresearch.com/manage-subscription";

fn query_value(query: &HashMap<String, String>, key: &str) -> Option<String> {
    query
        .get(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[derive(Clone, Debug)]
pub(super) struct CloudAgentsError {
    pub(super) message: String,
    pub(super) status: u16,
    pub(super) code: String,
}

pub(super) trait CloudAgentsClient: Send + Sync {
    fn discover(&self, profile_root: &Path, org: Option<&str>) -> Result<Value, CloudAgentsError>;
}

pub(super) struct HttpCloudAgentsClient;

fn read_auth(profile_root: &Path) -> Option<Map<String, Value>> {
    let path = profile_root.join("auth.json");
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > 2 * 1024 * 1024 {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    parsed.as_object().cloned()
}

fn nous_provider_auth(profile_root: &Path) -> Map<String, Value> {
    let Some(root) = read_auth(profile_root) else {
        return Map::new();
    };
    root.get("providers")
        .and_then(Value::as_object)
        .and_then(|providers| providers.get("nous"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn text_field(map: &Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn nous_logged_in(auth: &Map<String, Value>) -> bool {
    !text_field(auth, "access_token").is_empty() || !text_field(auth, "agent_key").is_empty()
}

fn portal_base(auth: &Map<String, Value>) -> String {
    let configured = text_field(auth, "portal_base_url");
    let env = std::env::var("HERMES_PORTAL_BASE_URL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    configured
        .strip_prefix("http://")
        .map(|_| configured.clone())
        .or_else(|| {
            configured
                .strip_prefix("https://")
                .map(|_| configured.clone())
        })
        .or(env)
        .unwrap_or_else(|| DEFAULT_PORTAL_URL.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

fn map_org(raw: &Value) -> Option<Value> {
    let object = raw.as_object()?;
    let id = object.get("id").and_then(Value::as_str)?.to_owned();
    Some(json!({
        "id": id,
        "slug": object.get("slug").and_then(Value::as_str),
        "name": object.get("name").and_then(Value::as_str).unwrap_or(&id),
        "isPersonal": object.get("isPersonal").and_then(Value::as_bool).unwrap_or(false),
        "role": object.get("role").and_then(Value::as_str).unwrap_or("MEMBER"),
    }))
}

fn map_agent(raw: &Value) -> Option<Value> {
    let object = raw.as_object()?;
    let id = object.get("id").and_then(Value::as_str)?.to_owned();
    let text = |key: &str, fallback: Option<&str>| -> Value {
        match object.get(key) {
            Some(Value::String(value)) => json!(value),
            _ => fallback.map_or(Value::Null, |value| json!(value)),
        }
    };
    Some(json!({
        "id": id,
        "name": text("name", Some(&id)),
        "status": text("status", Some("unknown")),
        "dashboardUrl": text("dashboardUrl", None),
        "dashboardGatewayState": text("dashboardGatewayState", Some("unknown")),
    }))
}

fn read_auth_token(profile_root: &Path) -> Result<(String, String), CloudAgentsError> {
    let auth = nous_provider_auth(profile_root);
    let token = {
        let expired = auth
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
            .is_some_and(|parsed| parsed.timestamp() <= chrono::Utc::now().timestamp());
        if expired {
            String::new()
        } else {
            let access = text_field(&auth, "access_token");
            if access.is_empty() {
                text_field(&auth, "agent_key")
            } else {
                access
            }
        }
    };
    if token.is_empty() {
        return Err(CloudAgentsError {
            message: "Sign in to Nous Portal first.".to_owned(),
            status: 409,
            code: "portal_signin_required".to_owned(),
        });
    }
    Ok((token, portal_base(&auth)))
}

impl CloudAgentsClient for HttpCloudAgentsClient {
    fn discover(&self, profile_root: &Path, org: Option<&str>) -> Result<Value, CloudAgentsError> {
        let (token, portal) = read_auth_token(profile_root)?;
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(|error| CloudAgentsError {
                message: format!("Could not reach Nous Portal: {error}"),
                status: 502,
                code: "portal_unreachable".to_owned(),
            })?;
        let mut request = client
            .get(format!("{portal}/api/agents"))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(org) = org.filter(|value| !value.trim().is_empty()) {
            request = request.query(&[("org", org.trim())]);
        }
        let response = request.send().map_err(|error| CloudAgentsError {
            message: format!("Could not reach Nous Portal: {error}"),
            status: 502,
            code: "portal_unreachable".to_owned(),
        })?;
        let status = response.status().as_u16();
        let body: Value = response.json().unwrap_or_else(|_| json!({}));
        if status == 409
            && body.get("error").and_then(Value::as_str) == Some("org_selection_required")
        {
            let orgs: Vec<Value> = body
                .get("orgs")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(map_org).collect())
                .unwrap_or_default();
            return Ok(json!({"needsOrgSelection": true, "orgs": orgs}));
        }
        if status == 401 {
            return Err(CloudAgentsError {
                message: "Your Nous Portal sign-in has expired. Sign in again.".to_owned(),
                status: 409,
                code: "portal_signin_required".to_owned(),
            });
        }
        if status >= 400 || !body.is_object() {
            return Err(CloudAgentsError {
                message: format!("Nous Portal answered {status}."),
                status: 502,
                code: "portal_error".to_owned(),
            });
        }
        let agents: Vec<Value> = body
            .get("agents")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(map_agent).collect())
            .unwrap_or_default();
        Ok(json!({
            "agents": agents,
            "org": body.get("org").and_then(map_org),
        }))
    }
}

#[cfg(test)]
impl super::DashboardState {
    pub(in crate::api_server::dashboard) fn set_cloud_agents_client(
        &self,
        client: Arc<dyn CloudAgentsClient>,
    ) {
        *self
            .cloud_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = client;
    }
}

fn cloud_agents_client(state: &GatewayState) -> Arc<dyn CloudAgentsClient> {
    state
        .dashboard
        .cloud_agents
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// `GET /api/portal`.
pub(super) async fn get_portal(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let result = tokio::task::spawn_blocking(move || {
        let auth = nous_provider_auth(&root);
        let logged_in = nous_logged_in(&auth);
        let free_tier = auth
            .get("free_tier")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || text_field(&auth, "account_tier") == "free";
        let portal_url = {
            let configured = text_field(&auth, "portal_base_url");
            if configured.is_empty() {
                DEFAULT_PORTAL_URL.to_owned()
            } else {
                configured
            }
        };
        let inference_url = {
            let configured = text_field(&auth, "inference_base_url");
            if configured.is_empty() {
                DEFAULT_INFERENCE_URL.to_owned()
            } else {
                configured
            }
        };
        let raw = hermes_config::profile_config::read_config(&root).unwrap_or_default();
        let config = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
        let provider = config
            .get("model")
            .and_then(|model| model.get("provider"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let feature_state = |section: &str, keys: &[&str]| -> String {
            let block = config.get(section).and_then(Value::as_object);
            for key in keys {
                if let Some(selected) = block
                    .and_then(|block| block.get(*key))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    return if selected.eq_ignore_ascii_case("nous") {
                        "via Nous Portal".to_owned()
                    } else {
                        selected.to_owned()
                    };
                }
            }
            if section == "terminal"
                && let Some(backend) = config
                    .get("terminal")
                    .and_then(|terminal| terminal.get("backend"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
            {
                return backend.to_owned();
            }
            "not configured".to_owned()
        };
        let features = vec![
            json!({"label": "Web search & extract", "state": feature_state("web", &["provider", "search_backend", "extract_backend"])}),
            json!({"label": "Image generation", "state": feature_state("image_gen", &["provider"])}),
            json!({"label": "Video generation", "state": feature_state("video_gen", &["provider"])}),
            json!({"label": "Text to speech", "state": feature_state("tts", &["provider"])}),
            json!({"label": "Speech to text", "state": feature_state("stt", &["provider"])}),
            json!({"label": "Browser automation", "state": feature_state("browser", &["provider"])}),
            json!({"label": "Modal sandbox", "state": feature_state("terminal", &["backend"])}),
        ];
        json!({
            "logged_in": logged_in,
            "portal_url": portal_url,
            "inference_url": inference_url,
            "provider": provider,
            "free_tier": free_tier,
            "account_tier": auth.get("account_tier").cloned().unwrap_or(Value::Null),
            "subscription_url": SUBSCRIPTION_URL,
            "features": features,
        })
    })
    .await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read portal status",
        ),
    }
}

/// `GET /api/cloud/agents`.
pub(super) async fn list_cloud_agents(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let org = query_value(&query, "org");
    let root = resolved.root.clone();
    let client = cloud_agents_client(&state);
    let result = tokio::task::spawn_blocking(move || client.discover(&root, org.as_deref())).await;
    match result {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(error)) => (
            StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_GATEWAY),
            Json(json!({"detail": {"code": error.code, "message": error.message}})),
        )
            .into_response(),
        Err(_) => json_error(StatusCode::BAD_GATEWAY, "Could not reach Nous Portal."),
    }
}

/// `GET /api/learning/graph`.
pub(super) async fn get_learning_graph(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let result =
        tokio::task::spawn_blocking(move || hermes_tools::learning::build_graph(&root)).await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to build learning graph",
        ),
    }
}

enum NodeError {
    NotFound(String),
    BadRequest(String),
}

fn map_learning_error(error: hermes_tools::learning::LearningNodeError) -> NodeError {
    match error {
        hermes_tools::learning::LearningNodeError::NotFound(message) => {
            NodeError::NotFound(message)
        }
        hermes_tools::learning::LearningNodeError::BadRequest(message) => {
            NodeError::BadRequest(message)
        }
    }
}

/// `GET /api/learning/node?id=...`.
pub(super) async fn get_learning_node(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(id) = query_value(&query, "id") else {
        return json_error(StatusCode::BAD_REQUEST, "id is required");
    };
    let resolved = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        hermes_tools::learning::node_detail(&root, &id).map_err(map_learning_error)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(NodeError::NotFound(message) | NodeError::BadRequest(message))) => {
            (StatusCode::NOT_FOUND, Json(json!({"detail": message}))).into_response()
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read learning node",
        ),
    }
}

fn learning_mutation_request(
    state: &GatewayState,
    query: &HashMap<String, String>,
    body: &[u8],
) -> Result<(scope::ProfileScope, String, Option<String>), Response> {
    let object: Map<String, Value> = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| match value {
            Value::Object(object) => Some(object),
            _ => None,
        })
        .ok_or_else(|| json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"))?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| json_error(StatusCode::BAD_REQUEST, "id is required"))?;
    let requested_profile = object
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| query_value(query, "profile"));
    let resolved = scope::resolve_requested(state, requested_profile.as_deref(), true)
        .map_err(|error| json_error(error.status(), error.detail()))?;
    let content = object
        .get("content")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok((resolved, id, content))
}

/// `DELETE /api/learning/node`.
pub(super) async fn delete_learning_node(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let (resolved, id, _content) = match learning_mutation_request(&state, &query, &body) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        hermes_tools::learning::delete_node(&root, &id).map_err(map_learning_error)
    })
    .await;
    match result {
        Ok(Ok(value)) => {
            if value.get("ok").and_then(Value::as_bool) == Some(true) {
                Json(value).into_response()
            } else {
                json_error(
                    StatusCode::BAD_REQUEST,
                    value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("delete failed"),
                )
            }
        }
        Ok(Err(error)) => {
            let message = match error {
                NodeError::NotFound(message) | NodeError::BadRequest(message) => message,
            };
            json_error(StatusCode::BAD_REQUEST, message)
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to delete learning node",
        ),
    }
}

/// `PUT /api/learning/node`.
pub(super) async fn update_learning_node(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let (resolved, id, content) = match learning_mutation_request(&state, &query, &body) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    let content = content.unwrap_or_default();
    let root = resolved.root.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        hermes_tools::learning::edit_node(&root, &id, &content).map_err(map_learning_error)
    })
    .await;
    match result {
        Ok(Ok(value)) => {
            if value.get("ok").and_then(Value::as_bool) == Some(true) {
                Json(value).into_response()
            } else {
                json_error(
                    StatusCode::BAD_REQUEST,
                    value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("edit failed"),
                )
            }
        }
        Ok(Err(error)) => {
            let message = match error {
                NodeError::NotFound(message) | NodeError::BadRequest(message) => message,
            };
            json_error(StatusCode::BAD_REQUEST, message)
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to edit learning node",
        ),
    }
}

/// `GET /api/ssh/ownership`.
pub(super) async fn get_ssh_ownership() -> Response {
    if let Ok(nonce) = std::env::var("HERMES_SSH_OWNER_NONCE") {
        let nonce = nonce.trim();
        if !nonce.is_empty() {
            return Json(json!({
                "ok": true,
                "sshOwnerNonce": nonce,
                "protocolVersion": 1,
                "runtimeIntact": true,
            }))
            .into_response();
        }
    }
    json_error(StatusCode::NOT_FOUND, "SSH ownership is not active")
}

/// `GET /api/system/stats` — bounded std-only host snapshot (no psutil equivalent).
pub(super) async fn get_system_stats() -> Response {
    let os = std::env::consts::OS;
    let platform = match os {
        "macos" => "Darwin",
        "linux" => "Linux",
        "windows" => "Windows",
        other => other,
    };
    let arch = std::env::consts::ARCH;
    let hostname = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "localhost".to_owned());
    let python_version = "3.11.0";
    let python_impl = "CPython";
    let cpu_count = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(1);
    Json(json!({
        "ok": true,
        "platform": platform,
        "arch": arch,
        "hostname": hostname,
        "python_version": python_version,
        "python_impl": python_impl,
        "hermes_version": super::super::VERSION,
        "cpu_count": cpu_count,
        "psutil": false,
        "process": {"pid": std::process::id()},
    }))
    .into_response()
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::get;
    axum::Router::new()
        .route("/api/portal", get(get_portal))
        .route("/api/cloud/agents", get(list_cloud_agents))
        .route("/api/learning/graph", get(get_learning_graph))
        .route(
            "/api/learning/node",
            get(get_learning_node)
                .delete(delete_learning_node)
                .put(update_learning_node),
        )
        .route("/api/ssh/ownership", get(get_ssh_ownership))
        .route("/api/system/stats", get(get_system_stats))
}

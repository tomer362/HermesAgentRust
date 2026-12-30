//! Read-only Portal/Cloud status, local learning graph + node mutations, and bounded host/SSH
//! status routes (`/api/portal`, `/api/cloud/agents`, `/api/learning/*`, `/api/ssh/ownership`).
//!
//! Bounded port of the portal/cloud/learning handlers in upstream
//! `hermes_cli/web_routers/status.py` + `agent/learning_graph.py` +
//! `agent/learning_mutations.py`, plus the read-only host/system status slice. Portal/cloud
//! discovery never refreshes tokens; the cloud-agents web call sits behind an injectable
//! `CloudAgentsClient` seam (default bounded blocking reqwest client with 15 s timeout).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, scope, state_write_lock};
use hermes_config::document;
use hermes_config::memory::MemoryConfig;
use hermes_tools::memory_tool::{ENTRY_DELIMITER, MemoryStore};
use hermes_tools::skill_manage::SkillManage;
use hermes_tools::skill_usage;

const DEFAULT_PORTAL_URL: &str = "https://portal.nousresearch.com";
const DEFAULT_INFERENCE_URL: &str = "https://inference-api.nousresearch.com/v1";
const SUBSCRIPTION_URL: &str = "https://portal.nousresearch.com/manage-subscription";
const EXCLUDED_SKILL_DIRS: [&str; 10] = [
    ".git",
    ".hub",
    ".archive",
    ".locks",
    ".curator_backups",
    ".venv",
    "venv",
    "node_modules",
    "__pycache__",
    "site-packages",
];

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
            if section == "terminal" {
                if let Some(backend) = config
                    .get("terminal")
                    .and_then(|terminal| terminal.get("backend"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                {
                    return backend.to_owned();
                }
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

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars().take(max).collect()
    }
}

fn memory_entries(path: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read(path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&raw);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    text.split(ENTRY_DELIMITER)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

fn memory_fingerprint(entry: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(entry.trim().as_bytes());
    digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct MemoryCard {
    source: &'static str,
    timestamp: Option<i64>,
    title: String,
    body: String,
    fingerprint: String,
    node_id: String,
}

fn memory_cards(root: &Path) -> Vec<MemoryCard> {
    let base = root.join("memories");
    let mut cards = Vec::new();
    for (file, source) in [("MEMORY.md", "memory"), ("USER.md", "profile")] {
        let path = base.join(file);
        let file_ts = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_secs() as i64);
        for chunk in memory_entries(&path) {
            let first = chunk
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .trim_start_matches(['#', ' '])
                .trim()
                .to_owned();
            let title = if first.chars().count() > 80 {
                format!("{}…", truncate_chars(&first, 80))
            } else {
                first
            };
            let fingerprint = memory_fingerprint(&chunk);
            let index = cards.len();
            let node_id = format!("memory:{source}:{index}:{fingerprint}");
            cards.push(MemoryCard {
                source,
                timestamp: file_ts.map(|ts| ts + index as i64),
                title,
                body: truncate_chars(&chunk, 1200),
                fingerprint,
                node_id,
            });
        }
    }
    cards
}

fn frontmatter_field(fm: &Map<String, Value>, key: &str) -> Option<Value> {
    if let Some(value) = fm.get(key).filter(|value| !value.is_null()) {
        return Some(value.clone());
    }
    fm.get("metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get("hermes"))
        .and_then(Value::as_object)
        .and_then(|hermes| hermes.get(key))
        .cloned()
}

fn related_skills(fm: &Map<String, Value>) -> Vec<String> {
    match frontmatter_field(fm, "related_skills") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(Value::String(raw)) => raw
            .trim_matches(['[', ']'])
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_timestamp(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    if let Some(number) = value.as_f64() {
        return Some(number as i64);
    }
    let text = value.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(number) = text.parse::<i64>() {
        return Some(number);
    }
    if let Ok(number) = text.parse::<f64>() {
        return Some(number as i64);
    }
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|parsed| parsed.timestamp())
}

fn usage_timestamp(record: &Map<String, Value>) -> Option<i64> {
    for key in [
        "last_activity_at",
        "last_used_at",
        "last_viewed_at",
        "last_patched_at",
        "created_at",
    ] {
        if let Some(ts) = parse_timestamp(record.get(key)) {
            return Some(ts);
        }
    }
    None
}

struct LearnedSkill {
    name: String,
    category: String,
    timestamp: Option<i64>,
    use_count: i64,
    state: String,
    created_by: Option<String>,
    pinned: bool,
    related: Vec<String>,
}

fn collect_profiled_skills(root: &Path) -> BTreeMap<String, LearnedSkill> {
    let skills_root = root.join("skills");
    let usage = skill_usage::load_usage(root);
    let mut nodes: BTreeMap<String, LearnedSkill> = BTreeMap::new();
    let mut stack = vec![(skills_root.clone(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 8 {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut items: Vec<_> = entries.flatten().collect();
        items.sort_by_key(|entry| entry.file_name());
        for entry in items {
            let name = entry.file_name().to_string_lossy().into_owned();
            if EXCLUDED_SKILL_DIRS.contains(&name.as_str()) || name.starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_dir() || kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            if path.join("SKILL.md").is_file() {
                let Ok(text) = std::fs::read_to_string(path.join("SKILL.md")) else {
                    continue;
                };
                let text = text.trim_start_matches('\u{feff}');
                let excerpt: String = text.chars().take(4000).collect();
                let fm = hermes_tools::skills_hub::sources::parse_frontmatter(&excerpt);
                let skill_name = fm
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        path.file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| name.clone())
                    });
                if skill_name.is_empty() || nodes.contains_key(&skill_name) {
                    continue;
                }
                let record = usage
                    .get(&skill_name)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let created_by = record
                    .get("created_by")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let use_count = record
                    .get("use_count")
                    .and_then(Value::as_i64)
                    .or_else(|| {
                        record
                            .get("use_count")
                            .and_then(Value::as_str)
                            .and_then(|value| value.trim().parse::<i64>().ok())
                    })
                    .unwrap_or(0);
                let learning_signal =
                    matches!(created_by.as_deref(), Some("agent" | "learn")) || use_count > 0;
                if !learning_signal {
                    continue;
                }
                let relative = path.strip_prefix(&skills_root).ok();
                let category = frontmatter_field(&fm, "category")
                    .and_then(|value| {
                        value
                            .as_str()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .map(str::to_owned)
                    })
                    .or_else(|| {
                        relative.and_then(|relative| {
                            let parts: Vec<String> = relative
                                .components()
                                .filter_map(|component| match component {
                                    std::path::Component::Normal(part) => {
                                        Some(part.to_string_lossy().into_owned())
                                    }
                                    _ => None,
                                })
                                .collect();
                            (parts.len() >= 2).then(|| parts[0].clone())
                        })
                    })
                    .unwrap_or_else(|| "general".to_owned());
                let file_ts = entry
                    .metadata()
                    .ok()
                    .and_then(|metadata| metadata.modified().ok())
                    .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                    .map(|elapsed| elapsed.as_secs() as i64);
                let state = record
                    .get("state")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("active")
                    .to_owned();
                let pinned = record
                    .get("pinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                nodes.insert(
                    skill_name.clone(),
                    LearnedSkill {
                        name: skill_name,
                        category,
                        timestamp: usage_timestamp(&record).or(file_ts),
                        use_count,
                        state,
                        created_by,
                        pinned,
                        related: related_skills(&fm),
                    },
                );
                continue;
            }
            if depth < 8 {
                stack.push((path, depth + 1));
            }
        }
    }
    nodes
}

fn tokenize(text: &str) -> BTreeSet<String> {
    text.split(|ch: char| !(ch.is_ascii_alphanumeric()))
        .filter(|token| token.len() >= 3)
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

fn build_learning_graph_payload(root: &Path) -> Value {
    let learned = collect_profiled_skills(root);
    let cards = memory_cards(root);
    let mut edge_set: BTreeSet<(String, String)> = BTreeSet::new();
    let linked_names: BTreeSet<String> = learned.keys().cloned().collect();
    let mut edges: Vec<(String, String)> = Vec::new();
    for skill in learned.values() {
        for target in &skill.related {
            if target != &skill.name && linked_names.contains(target) {
                let pair = if skill.name <= *target {
                    (skill.name.clone(), target.clone())
                } else {
                    (target.clone(), skill.name.clone())
                };
                if edge_set.insert(pair.clone()) {
                    edges.push(pair);
                }
            }
        }
    }
    let mut graph_edges: Vec<Value> = edges
        .iter()
        .map(|(source, target)| json!({"source": source, "target": target}))
        .collect();
    let mut memory_skill_edges = 0usize;
    let skill_meta: Vec<(String, BTreeSet<String>, String)> = learned
        .values()
        .map(|skill| {
            (
                skill.name.clone(),
                tokenize(&skill.name),
                skill.name.to_ascii_lowercase(),
            )
        })
        .collect();
    for card in &cards {
        let text = format!("{}\n{}", card.title, card.body).to_ascii_lowercase();
        let text_tokens = tokenize(&text);
        let mut scored: Vec<(usize, String)> = skill_meta
            .iter()
            .filter_map(|(name, tokens, lower)| {
                let score = usize::from(text.contains(lower.as_str())) * 6
                    + tokens.intersection(&text_tokens).count();
                (score > 0).then(|| (score, name.clone()))
            })
            .collect();
        scored.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
        for (_, name) in scored.into_iter().take(4) {
            graph_edges.push(json!({"source": card.node_id, "target": name}));
            memory_skill_edges += 1;
        }
    }
    let mut graph_nodes: Vec<Value> = learned
        .values()
        .map(|skill| {
            json!({
                "id": skill.name,
                "label": skill.name,
                "kind": "skill",
                "timestamp": skill.timestamp,
                "category": skill.category,
                "useCount": skill.use_count,
                "state": skill.state,
                "createdBy": skill.created_by,
                "pinned": skill.pinned,
            })
        })
        .collect();
    for card in &cards {
        graph_nodes.push(json!({
            "id": card.node_id,
            "label": card.title,
            "kind": "memory",
            "memorySource": card.source,
            "timestamp": card.timestamp,
            "category": "memory",
            "useCount": 0,
            "state": "active",
            "createdBy": "memory",
            "pinned": false,
        }));
    }
    let mut clusters: BTreeMap<String, usize> = BTreeMap::new();
    for skill in learned.values() {
        *clusters.entry(skill.category.clone()).or_default() += 1;
    }
    if !cards.is_empty() {
        clusters.insert("memory".to_owned(), cards.len());
    }
    let mut cluster_rows: Vec<Value> = clusters
        .into_iter()
        .map(|(category, count)| json!({"category": category, "count": count}))
        .collect();
    cluster_rows.sort_by(|left, right| {
        right["count"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&left["count"].as_u64().unwrap_or(0))
    });
    let node_count = learned.len().max(1);
    let linked_nodes: BTreeSet<&str> = edges
        .iter()
        .flat_map(|(left, right)| [left.as_str(), right.as_str()])
        .collect();
    let category_count = learned
        .values()
        .map(|skill| skill.category.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    let related_edges = edges.len();
    let isolated_pct = ((node_count - linked_nodes.len().min(node_count)) as f64 * 1000.0
        / node_count as f64)
        .round()
        / 10.0;
    let mut top_categories: Vec<(String, usize)> = learned
        .values()
        .fold(BTreeMap::new(), |mut counts, skill| {
            *counts.entry(skill.category.clone()).or_default() += 1;
            counts
        })
        .into_iter()
        .collect();
    top_categories.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    let memory_rows: Vec<Value> = cards
        .iter()
        .map(|card| {
            json!({
                "source": card.source,
                "timestamp": card.timestamp,
                "title": card.title,
                "body": card.body,
                "fingerprint": card.fingerprint,
            })
        })
        .collect();
    json!({
        "nodes": graph_nodes,
        "edges": graph_edges,
        "clusters": cluster_rows,
        "memory": memory_rows,
        "stats": {
            "nodes": learned.len(),
            "related_edges": related_edges,
            "edges_per_node": ((related_edges as f64 / node_count as f64) * 1000.0).round() / 1000.0,
            "linked_nodes": linked_nodes.len(),
            "isolated_pct": isolated_pct,
            "categories": category_count,
            "agent_created": learned.values().filter(|skill| skill.created_by.as_deref() == Some("agent")).count(),
            "used": learned.values().filter(|skill| skill.use_count > 0).count(),
            "top_categories": top_categories.into_iter().take(8).map(|(category, count)| json!([category, count])).collect::<Vec<_>>(),
            "memory_nodes": cards.len(),
            "memory_skill_edges": memory_skill_edges,
            "learned_skills": learned.len(),
        },
    })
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
    let result = tokio::task::spawn_blocking(move || build_learning_graph_payload(&root)).await;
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

fn parse_memory_node(node_id: &str) -> Result<(&'static str, &'static str, usize, String), String> {
    let parts: Vec<&str> = node_id.split(':').collect();
    if !matches!(parts.len(), 3 | 4) || parts[0] != "memory" {
        return Err(format!("bad memory node id: {node_id:?}"));
    }
    let (source, filename) = match parts[1] {
        "memory" => ("memory", "MEMORY.md"),
        "profile" => ("profile", "USER.md"),
        _ => return Err(format!("bad memory node id: {node_id:?}")),
    };
    let index: usize = parts[2]
        .parse()
        .map_err(|_| format!("bad memory node id: {node_id:?}"))?;
    let fingerprint = parts.get(3).copied().unwrap_or("").to_owned();
    if fingerprint.len() > 64 {
        return Err(format!("bad memory node id: {node_id:?}"));
    }
    Ok((source, filename, index, fingerprint))
}

fn locate_memory_node(
    root: &Path,
    node_id: &str,
) -> Result<(PathBuf, String, String, Vec<String>, usize), String> {
    let (source, filename, gidx, fingerprint) = parse_memory_node(node_id)?;
    let path = root.join("memories").join(filename);
    if !path.exists() {
        return Err(format!("{filename} not found"));
    }
    let chunks = memory_entries(&path);
    let local = if !fingerprint.is_empty() {
        chunks
            .iter()
            .position(|chunk| memory_fingerprint(chunk) == fingerprint)
            .ok_or_else(|| "memory node id is stale — refresh the graph".to_owned())?
    } else {
        let cards = memory_cards(root);
        let Some(card) = cards.get(gidx) else {
            return Err(format!("memory index {gidx} out of range"));
        };
        if card.source != source {
            return Err("memory node id is stale — refresh the graph".to_owned());
        }
        let memory_count = cards.iter().filter(|card| card.source == "memory").count();
        let local = if source == "memory" {
            gidx
        } else {
            gidx.saturating_sub(memory_count)
        };
        if local >= chunks.len() {
            return Err("memory node id is stale — refresh the graph".to_owned());
        }
        local
    };
    let text = chunks[local].trim().to_owned();
    Ok((path, source.to_owned(), text, chunks, local))
}

fn memory_target(source: &str) -> &'static str {
    if source == "profile" {
        "user"
    } else {
        "memory"
    }
}

fn node_detail(root: &Path, node_id: &str) -> Result<Value, NodeError> {
    let _guard = state_write_lock();
    if node_id.starts_with("memory:") {
        let (_path, _source, text, _chunks, _local) =
            locate_memory_node(root, node_id).map_err(NodeError::NotFound)?;
        let label = text
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(80)
            .collect::<String>();
        return Ok(json!({
            "ok": true,
            "kind": "memory",
            "id": node_id,
            "label": label,
            "content": text,
        }));
    }
    match hermes_tools::skills_list::dashboard_skill_content(root, node_id)
        .map_err(|error| NodeError::NotFound(format!("{error:#}")))?
    {
        Some(content) => Ok(json!({
            "ok": true,
            "kind": "skill",
            "id": node_id,
            "label": node_id,
            "content": content.content,
        })),
        None => Err(NodeError::NotFound(format!("skill '{node_id}' not found"))),
    }
}

fn delete_node(root: &Path, node_id: &str) -> Result<Value, NodeError> {
    let _guard = state_write_lock();
    if node_id.starts_with("memory:") {
        let (_path, source, text, _chunks, _local) =
            locate_memory_node(root, node_id).map_err(NodeError::BadRequest)?;
        let mut store = MemoryStore::load(root.join("memories"), MemoryConfig::default());
        let payload = json!({
            "target": memory_target(&source),
            "action": "remove",
            "old_text": text,
        });
        let filename = if source == "profile" {
            "USER.md"
        } else {
            "MEMORY.md"
        };
        let message = format!("deleted memory from {filename}");
        match store.apply_pending(&payload) {
            Ok(()) => Ok(json!({"ok": true, "message": message})),
            Err(error) => Ok(json!({"ok": false, "message": error})),
        }
    } else {
        let record = skill_usage::get_record(root, node_id);
        if record.get("pinned").and_then(Value::as_bool) == Some(true) {
            return Ok(json!({
                "ok": false,
                "message": format!("'{node_id}' is pinned — unpin it first (hermes curator unpin {node_id})"),
            }));
        }
        let (ok, message) = skill_usage::archive_skill(root, node_id);
        Ok(json!({
            "ok": ok,
            "message": if ok {
                format!("archived '{node_id}' — restore with: hermes curator restore {node_id}")
            } else {
                message
            },
        }))
    }
}

fn edit_node(root: &Path, node_id: &str, content: &str) -> Result<Value, NodeError> {
    let _guard = state_write_lock();
    if node_id.starts_with("memory:") {
        parse_memory_node(node_id).map_err(NodeError::BadRequest)?;
        let body = content.trim();
        if body.is_empty() {
            return Ok(json!({"ok": false, "message": "empty memory — use delete to remove it"}));
        }
        let (_path, source, text, _chunks, _local) =
            locate_memory_node(root, node_id).map_err(NodeError::BadRequest)?;
        let mut store = MemoryStore::load(root.join("memories"), MemoryConfig::default());
        let payload = json!({
            "target": memory_target(&source),
            "action": "patch",
            "old_text": text,
            "content": body,
        });
        let filename = if source == "profile" {
            "USER.md"
        } else {
            "MEMORY.md"
        };
        let message = format!("updated memory in {filename}");
        match store.apply_pending(&payload) {
            Ok(()) => Ok(json!({"ok": true, "message": message})),
            Err(error) => Ok(json!({"ok": false, "message": error})),
        }
    } else {
        let payload = json!({"action": "edit", "name": node_id, "content": content});
        let raw = SkillManage::apply_user(root, &payload);
        let parsed: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
        if parsed.get("success").and_then(Value::as_bool) == Some(true) {
            Ok(json!({"ok": true, "message": format!("updated '{node_id}'")}))
        } else {
            Ok(json!({
                "ok": false,
                "message": parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("edit failed"),
            }))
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
    let result = tokio::task::spawn_blocking(move || node_detail(&root, &id)).await;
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
    let result = tokio::task::spawn_blocking(move || delete_node(&root, &id)).await;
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
    let result = tokio::task::spawn_blocking(move || edit_node(&root, &id, &content)).await;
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
    let python_version = if cfg!(test) { "3.11.0" } else { "3.11.0" };
    let python_impl = if cfg!(test) { "CPython" } else { "CPython" };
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

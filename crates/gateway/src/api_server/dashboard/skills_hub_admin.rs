//! Dashboard Skills Hub REST routes (`/api/skills/hub/*`), backed by `hermes_tools::skills_hub`
//! with an injectable router seam so loopback/fake-source tests stay offline.
//!
//! Bounded port of upstream `hermes_cli/web_routers/skills.py` (`hub_router`):
//! `GET sources|official|search|preview|scan|updates` and `POST install|uninstall|update`.
//! Remote adapters/network remain disabled unless the profile's hub settings enable them; installs
//! go through the shared quarantine + Skills Guard scan and profile-scoped hub lock.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, scope};
use hermes_tools::skills_guard;
use hermes_tools::skills_hub;
use hermes_tools::skills_hub::remote::{HubRouter, HubSettings};
use hermes_tools::skills_hub::sources::{GitHubTap, SkillBundle, SkillMeta};

pub(super) type SkillsHubFactory = Arc<dyn Fn(&Path) -> Option<HubRouter> + Send + Sync>;

const SOURCE_LABELS: [(&str, &str); 9] = [
    ("official", "Official catalog"),
    ("hermes-index", "Hermes Index"),
    ("skills-sh", "skills.sh"),
    ("well-known", "Well-Known"),
    ("url", "Direct URL"),
    ("github", "GitHub"),
    ("clawhub", "ClawHub"),
    ("lobehub", "LobeHub"),
    ("browse-sh", "browse.sh"),
];
const API_SOURCES: [&str; 5] = ["github", "skills-sh", "clawhub", "lobehub", "well-known"];

fn source_label(id: &str) -> &str {
    SOURCE_LABELS
        .iter()
        .find_map(|(key, label)| (*key == id).then_some(*label))
        .unwrap_or(id)
}

fn default_router(profile: &Path) -> Option<HubRouter> {
    let mut settings = HubSettings::from_env(profile);
    if settings.optional_dir.is_none() {
        settings.optional_dir = Some(PathBuf::from("optional-skills"));
    }
    let custom_taps = hermes_tools::skills_admin::list_taps(profile)
        .unwrap_or_default()
        .into_iter()
        .map(|tap| GitHubTap {
            repo: tap.repo,
            path: tap.path,
            bucket: None,
        })
        .collect();
    Some(HubRouter::from_settings(&settings, custom_taps))
}

fn router_for(dashboard: &super::DashboardState, profile: &Path) -> Option<HubRouter> {
    let override_factory = dashboard
        .skills_hub_override
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    match override_factory {
        Some(factory) => factory(profile),
        None => default_router(profile),
    }
}

#[cfg(test)]
impl super::DashboardState {
    pub(in crate::api_server::dashboard) fn set_skills_hub_override(
        &self,
        factory: SkillsHubFactory,
    ) {
        *self
            .skills_hub_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(factory);
    }
}

fn meta_payload(meta: &SkillMeta) -> Value {
    json!({
        "name": meta.name,
        "description": meta.description,
        "source": meta.source,
        "identifier": meta.identifier,
        "trust_level": meta.trust_level,
        "repo": meta.repo,
        "tags": meta.tags,
    })
}

fn installed_identifiers(profile: &Path) -> Value {
    let mut map = Map::new();
    for row in skills_hub::list_installed(profile) {
        let name = row
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let identifier = row
            .get("identifier")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| name.clone());
        map.insert(
            identifier,
            json!({
                "name": name,
                "trust_level": row.get("trust_level").cloned().unwrap_or(json!("community")),
                "scan_verdict": row.get("scan_verdict").cloned().unwrap_or(json!("unknown")),
            }),
        );
    }
    Value::Object(map)
}

fn resolve_profile(
    state: &GatewayState,
    requested: Option<&str>,
) -> Result<scope::ProfileScope, Response> {
    scope::resolve_requested(state, requested, true)
        .map_err(|error| json_error(error.status(), error.detail()))
}

fn query_profile(query: &HashMap<String, String>) -> Option<String> {
    query
        .get("profile")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn parse_object(body: &[u8]) -> Option<Map<String, Value>> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

fn required_string(
    object: &Map<String, Value>,
    key: &str,
    message: &str,
) -> Result<String, Response> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| json_error(StatusCode::BAD_REQUEST, message))
}

fn query_required(uri: &axum::http::Uri, key: &str, message: &str) -> Result<String, Response> {
    super::query_value(uri.query(), key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| json_error(StatusCode::BAD_REQUEST, message))
}

/// `GET /api/skills/hub/sources`.
pub(super) async fn hub_sources(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match resolve_profile(&state, query_profile(&query).as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let dashboard = state.dashboard.clone();
    let result = tokio::task::spawn_blocking(move || {
        let Some(router) = router_for(&dashboard, &root) else {
            return Ok::<Value, String>(json!({
                "sources": [],
                "index_available": false,
                "featured": [],
                "installed": installed_identifiers(&root),
            }));
        };
        let ids = router.source_ids();
        let index_available =
            ids.iter().any(|id| id == "hermes-index") && router.source_is_available("hermes-index");
        let featured: Vec<Value> = if index_available {
            router
                .search("", "hermes-index", 12)
                .into_iter()
                .filter(|meta| meta.source == "hermes-index" || meta.source == "hermes_index")
                .take(12)
                .map(|meta| meta_payload(&meta))
                .collect()
        } else {
            Vec::new()
        };
        let sources: Vec<Value> = ids
            .iter()
            .map(|id| {
                let mut entry = json!({
                    "id": id,
                    "label": source_label(id),
                    "searchable": !(index_available && API_SOURCES.contains(&id.as_str())),
                });
                if id == "github" {
                    entry["rate_limited"] = json!(router.source_is_rate_limited("github"));
                }
                if id == "hermes-index" {
                    entry["available"] = json!(index_available);
                }
                entry
            })
            .collect();
        Ok(json!({
            "sources": sources,
            "index_available": index_available,
            "featured": featured,
            "installed": installed_identifiers(&root),
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(message)) => json_error(StatusCode::BAD_GATEWAY, message),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Hub sources failed"),
    }
}

/// `GET /api/skills/hub/official`.
pub(super) async fn hub_official(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match resolve_profile(&state, query_profile(&query).as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let gateway = state.dashboard.clone();
    let result = tokio::task::spawn_blocking(move || {
        let installed = installed_identifiers(&root);
        let installed_map = installed.as_object().cloned().unwrap_or_default();
        let Some(router) = router_for(&gateway, &root) else {
            return Ok::<Value, String>(json!({"skills": []}));
        };
        let skills: Vec<Value> = router
            .search("", "official", 5_000)
            .into_iter()
            .filter(|meta| meta.source == "official")
            .map(|meta| {
                let identifier = meta.identifier.clone();
                let mut payload = meta_payload(&meta);
                let rel = identifier
                    .split_once('/')
                    .map(|(_, rest)| rest)
                    .unwrap_or(&identifier);
                let category = rel
                    .split_once('/')
                    .map(|(category, _)| category)
                    .filter(|category| !category.is_empty())
                    .unwrap_or("general");
                payload["category"] = json!(category);
                payload["installed"] = json!(installed_map.contains_key(&identifier));
                payload
            })
            .collect();
        Ok(json!({"skills": skills}))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(message)) => json_error(StatusCode::BAD_GATEWAY, message),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Official catalog failed"),
    }
}

/// `GET /api/skills/hub/search`.
pub(super) async fn hub_search(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match resolve_profile(&state, query_profile(&query).as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let q = query
        .get("q")
        .map(|value| value.trim().to_owned())
        .unwrap_or_default();
    let source = query
        .get("source")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "all".to_owned());
    let limit = query
        .get("limit")
        .and_then(|value| value.trim().parse::<i64>().ok())
        .map(|value| value.clamp(1, 50) as usize)
        .unwrap_or(20);
    if q.is_empty() {
        return Json(json!({
            "results": [],
            "source_counts": {},
            "timed_out": [],
            "installed": installed_identifiers(&resolved.root),
        }))
        .into_response();
    }
    let root = resolved.root.clone();
    let gateway = state.dashboard.clone();
    let result = tokio::task::spawn_blocking(move || {
        let Some(router) = router_for(&gateway, &root) else {
            return json!({
                "results": [],
                "source_counts": {},
                "timed_out": [],
                "installed": installed_identifiers(&root),
            });
        };
        let (all, source_counts, timed_out) =
            router.search_with_progress_timed(&q, &source, limit, None);
        let mut metas = skills_hub::sources::dedupe_by_trust(all.iter());
        metas.sort_by_key(|meta| match meta.trust_level.as_str() {
            "builtin" => 0,
            "trusted" => 1,
            _ => 2,
        });
        metas.truncate(limit.max(1));
        let results: Vec<Value> = metas.iter().map(meta_payload).collect();
        let counts: Map<String, Value> = source_counts
            .into_iter()
            .map(|(key, value)| (key, json!(value)))
            .collect();
        json!({
            "results": results,
            "source_counts": Value::Object(counts),
            "timed_out": timed_out,
            "installed": installed_identifiers(&root),
        })
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => json_error(StatusCode::BAD_GATEWAY, "Hub search failed"),
    }
}

/// `GET /api/skills/hub/preview?identifier=...`.
pub(super) async fn hub_preview(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    uri: axum::http::Uri,
) -> Response {
    let ident = match query_required(&uri, "identifier", "identifier is required") {
        Ok(ident) => ident,
        Err(response) => return response,
    };
    let resolved = match resolve_profile(&state, query_profile(&query).as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let gateway = state.dashboard.clone();
    let ident_for_work = ident.clone();
    let result = tokio::task::spawn_blocking(move || {
        let Some(router) = router_for(&gateway, &root) else {
            return Ok::<Option<Value>, String>(None);
        };
        let (meta, bundle) = match router.resolve(&ident_for_work, None) {
            Some((meta, bundle, _source)) => (meta, Some(bundle)),
            None => match router.inspect(&ident_for_work, None) {
                Some(meta) => (Some(meta), None),
                None => return Ok(None),
            },
        };
        let mut files = BTreeMap::new();
        let mut skill_md = String::new();
        if let Some(bundle) = bundle.as_ref() {
            for (rel, bytes) in &bundle.files {
                let text = match std::str::from_utf8(bytes) {
                    Ok(text) => text.to_owned(),
                    Err(_) => "(binary file)".to_owned(),
                };
                if rel == "SKILL.md" {
                    skill_md = text.clone();
                }
                files.insert(rel.clone(), text);
            }
        }
        let identifier = meta
            .as_ref()
            .map(|meta| meta.identifier.clone())
            .or_else(|| bundle.as_ref().map(|bundle| bundle.identifier.clone()))
            .unwrap_or_else(|| ident_for_work.clone());
        let name = meta
            .as_ref()
            .map(|meta| meta.name.clone())
            .or_else(|| bundle.as_ref().map(|bundle| bundle.name.clone()))
            .unwrap_or_else(|| ident_for_work.clone());
        let description = meta
            .as_ref()
            .map(|meta| meta.description.clone())
            .unwrap_or_default();
        let source = meta
            .as_ref()
            .map(|meta| meta.source.clone())
            .or_else(|| bundle.as_ref().map(|bundle| bundle.source.clone()))
            .unwrap_or_default();
        let trust_level = meta
            .as_ref()
            .map(|meta| meta.trust_level.clone())
            .or_else(|| bundle.as_ref().map(|bundle| bundle.trust_level.clone()))
            .unwrap_or_else(|| "community".to_owned());
        let repo = meta.as_ref().and_then(|meta| meta.repo.clone());
        let tags = meta
            .as_ref()
            .map(|meta| meta.tags.clone())
            .unwrap_or_default();
        Ok(Some(json!({
            "name": name,
            "description": description,
            "source": source,
            "identifier": identifier,
            "trust_level": trust_level,
            "repo": repo,
            "tags": tags,
            "skill_md": skill_md,
            "files": files.keys().cloned().collect::<Vec<_>>(),
        })))
    })
    .await;
    match result {
        Ok(Ok(Some(value))) => Json(value).into_response(),
        Ok(Ok(None)) => json_error(StatusCode::NOT_FOUND, format!("Skill not found: {ident}")),
        Ok(Err(message)) => json_error(
            StatusCode::BAD_GATEWAY,
            format!("Hub preview failed: {message}"),
        ),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Hub preview failed"),
    }
}

fn scan_source_for(
    meta: Option<&SkillMeta>,
    bundle: &SkillBundle,
    source_id: &str,
) -> (String, Option<String>) {
    if source_id == "official" {
        let upstream_repo = bundle
            .metadata
            .get("upstream_repo")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if bundle.trust_level == "builtin" && upstream_repo.is_empty() {
            return ("official".to_owned(), None);
        }
        let source = if upstream_repo.is_empty() {
            "community".to_owned()
        } else {
            upstream_repo
        };
        let trust = if matches!(bundle.trust_level.as_str(), "trusted" | "community") {
            bundle.trust_level.clone()
        } else {
            "trusted".to_owned()
        };
        return (source, Some(trust));
    }
    let candidate = if bundle.identifier.is_empty() {
        meta.map(|meta| meta.identifier.clone())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| source_id.to_owned())
    } else {
        bundle.identifier.clone()
    };
    (
        skills_hub::untrusted_scan_source(&candidate, source_id),
        None,
    )
}

/// `GET /api/skills/hub/scan?identifier=...`.
pub(super) async fn hub_scan(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    uri: axum::http::Uri,
) -> Response {
    let ident = match query_required(&uri, "identifier", "identifier is required") {
        Ok(ident) => ident,
        Err(response) => return response,
    };
    let resolved = match resolve_profile(&state, query_profile(&query).as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let gateway = state.dashboard.clone();
    let ident_for_work = ident.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Option<Value>, String> {
        let Some(router) = router_for(&gateway, &root) else {
            return Ok(None);
        };
        let Some((meta, bundle, source_id)) = router.resolve(&ident_for_work, None) else {
            return Ok(None);
        };
        let (scan_source, scan_trust) = scan_source_for(meta.as_ref(), &bundle, &source_id);
        let staging = tempfile::tempdir().map_err(|error| error.to_string())?;
        let skill_dir = staging
            .path()
            .join(skills_hub::validate_skill_name(&bundle.name)?);
        std::fs::create_dir_all(&skill_dir).map_err(|error| error.to_string())?;
        for (rel, bytes) in &bundle.files {
            let safe_rel = skills_hub::validate_bundle_rel_path(rel, true)?;
            let target = skill_dir.join(&safe_rel);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            std::fs::write(&target, bytes).map_err(|error| error.to_string())?;
        }
        let scanned =
            skills_guard::scan_skill(&skill_dir, &scan_source, scan_trust.as_deref(), None);
        let (allowed, reason) = skills_guard::should_allow_install(&scanned, false);
        let policy = match allowed {
            Some(true) => "allow",
            None => "ask",
            Some(false) => "block",
        };
        let findings: Vec<Value> = scanned
            .findings
            .iter()
            .map(|finding| {
                json!({
                    "severity": finding.severity,
                    "category": finding.category,
                    "file": finding.file,
                    "line": finding.line,
                    "description": finding.description,
                })
            })
            .collect();
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for finding in &scanned.findings {
            if matches!(
                finding.severity.as_str(),
                "critical" | "high" | "medium" | "low"
            ) {
                *counts.entry(finding.severity.as_str()).or_default() += 1;
            }
        }
        let counts = json!({
            "critical": counts.get("critical").copied().unwrap_or(0),
            "high": counts.get("high").copied().unwrap_or(0),
            "medium": counts.get("medium").copied().unwrap_or(0),
            "low": counts.get("low").copied().unwrap_or(0),
        });
        Ok(Some(json!({
            "name": scanned.skill_name,
            "identifier": ident_for_work,
            "source": scanned.source,
            "trust_level": scanned.trust_level,
            "verdict": scanned.verdict,
            "summary": scanned.summary,
            "policy": policy,
            "policy_reason": reason,
            "findings": findings,
            "severity_counts": counts,
            "tier1": null,
        })))
    })
    .await;
    match result {
        Ok(Ok(Some(value))) => Json(value).into_response(),
        Ok(Ok(None)) => json_error(StatusCode::NOT_FOUND, format!("Skill not found: {ident}")),
        Ok(Err(message)) => json_error(
            StatusCode::BAD_GATEWAY,
            format!("Hub scan failed: {message}"),
        ),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Hub scan failed"),
    }
}

/// `GET /api/skills/hub/updates`.
pub(super) async fn hub_updates(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match resolve_profile(&state, query_profile(&query).as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let gateway = state.dashboard.clone();
    let result = tokio::task::spawn_blocking(move || {
        let rows = match router_for(&gateway, &root) {
            Some(router) => router.check_for_updates(&root, None),
            None => skills_hub::check_for_skill_updates(&root, None),
        };
        let updates: Vec<Value> = rows
            .into_iter()
            .filter(|row| row.get("status").and_then(Value::as_str) == Some("update_available"))
            .map(|row| {
                json!({
                    "name": row.get("name").and_then(Value::as_str).unwrap_or(""),
                    "identifier": row.get("identifier").and_then(Value::as_str).unwrap_or(""),
                    "source": row.get("source").and_then(Value::as_str).unwrap_or(""),
                })
            })
            .collect();
        json!({"updates": updates})
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => json_error(StatusCode::BAD_GATEWAY, "Update check failed"),
    }
}

/// `POST /api/skills/hub/install`.
pub(super) async fn hub_install(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let identifier = match required_string(&object, "identifier", "identifier is required") {
        Ok(identifier) => identifier,
        Err(response) => return response,
    };
    let requested_profile = object
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| query_profile(&query));
    let resolved = match resolve_profile(&state, requested_profile.as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let gateway = state.dashboard.clone();
    let identifier_for_work = identifier.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let Some(router) = router_for(&gateway, &root) else {
            return Err((
                StatusCode::NOT_FOUND,
                format!("Skill not found: {identifier_for_work}"),
            ));
        };
        let resolved_identifier = router
            .resolve_identifier(&identifier_for_work, "all")
            .unwrap_or_else(|_| identifier_for_work.clone());
        let Some((_meta, bundle, _source)) = router.resolve(&resolved_identifier, None) else {
            return Err((
                StatusCode::NOT_FOUND,
                format!("Skill not found: {identifier_for_work}"),
            ));
        };
        let outcome = skills_hub::install_bundle(&root, &bundle, "", None, false)
            .map_err(|error| (StatusCode::BAD_REQUEST, super::redact::redact_text(&error)))?;
        Ok(json!({
            "ok": true,
            "name": outcome.name,
            "identifier": resolved_identifier,
            "install_path": outcome.install_path,
            "verdict": outcome.verdict,
            "already_installed": outcome.already_installed,
            "updated": outcome.updated,
            "files": outcome.files,
            "report": outcome.report,
            "source_url": outcome.source_url,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, message))) => json_error(status, message),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to install skill"),
    }
}

/// `POST /api/skills/hub/uninstall`.
pub(super) async fn hub_uninstall(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let name = match required_string(&object, "name", "name is required") {
        Ok(name) => name,
        Err(response) => return response,
    };
    let requested_profile = object
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| query_profile(&query));
    let resolved = match resolve_profile(&state, requested_profile.as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let result =
        tokio::task::spawn_blocking(move || skills_hub::uninstall_skill(&root, &name)).await;
    match result {
        Ok((true, message)) => Json(json!({"ok": true, "message": message})).into_response(),
        Ok((false, message)) => {
            let status = if message.to_ascii_lowercase().contains("not a hub-installed") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            json_error(status, super::redact::redact_text(&message))
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to uninstall skill",
        ),
    }
}

/// `POST /api/skills/hub/update`.
pub(super) async fn hub_update(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let object = if body.is_empty() {
        Map::new()
    } else {
        match parse_object(&body) {
            Some(object) => object,
            None => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
        }
    };
    let requested_profile = object
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| query_profile(&query));
    let resolved = match resolve_profile(&state, requested_profile.as_deref()) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let gateway = state.dashboard.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let Some(router) = router_for(&gateway, &root) else {
            return Ok(json!({"ok": true, "updated": [], "failed": []}));
        };
        let rows = router.check_for_updates(&root, None);
        let mut updated = Vec::new();
        let mut failed = Vec::new();
        for row in rows {
            if row.get("status").and_then(Value::as_str) != Some("update_available") {
                continue;
            }
            let name = row
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if name.is_empty() {
                continue;
            }
            let identifier = row
                .get("identifier")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default();
            let Some((_, bundle, _)) = router.resolve(&identifier, None) else {
                failed.push(json!({"name": name, "error": "bundle unavailable"}));
                continue;
            };
            let existing_path = skills_hub::get_installed(&root, &name)
                .and_then(|entry| {
                    entry
                        .get("install_path")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            let category = existing_path
                .rsplit_once('/')
                .map(|(parent, _)| parent.to_owned())
                .unwrap_or_default();
            match skills_hub::reinstall_bundle(&root, &bundle, &category, Some(&name)) {
                Ok(_) => updated.push(json!(name)),
                Err(error) => failed.push(json!({"name": name, "error": error})),
            }
        }
        Ok(json!({"ok": true, "updated": updated, "failed": failed}))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(message)) => json_error(StatusCode::BAD_REQUEST, message),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update skills"),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/skills/hub/sources", get(hub_sources))
        .route("/api/skills/hub/official", get(hub_official))
        .route("/api/skills/hub/search", get(hub_search))
        .route("/api/skills/hub/preview", get(hub_preview))
        .route("/api/skills/hub/scan", get(hub_scan))
        .route("/api/skills/hub/updates", get(hub_updates))
        .route("/api/skills/hub/install", post(hub_install))
        .route("/api/skills/hub/uninstall", post(hub_uninstall))
        .route("/api/skills/hub/update", post(hub_update))
}

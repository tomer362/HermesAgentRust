//! Dashboard import routes (`POST /api/ops/import`, `POST /api/ops/import-upload`).
//!
//! Bounded port of the import half of `hermes_cli/web_routers/ops.py`: profile-scoped archive
//! validation, bounded multipart staging under `<profile>/backups/` with safe names and
//! `0600` create-new writes, zip signature/EOCD validation and an injectable `ImportRunner` seam.
//! The CLI import pipeline is not embedded in this build; the default seam answers `501` while
//! tests/embedders can inject a runner that returns the spawned pid.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::uploads_admin::{boundary_from_content_type, parse_multipart_parts};
use super::{json_error, scope};

const MAX_UPLOAD_BYTES: usize = 100 * 1024 * 1024;
const MULTIPART_OVERHEAD: usize = 256 * 1024;
const MAX_BODY_BYTES: usize = MAX_UPLOAD_BYTES + MULTIPART_OVERHEAD;

/// Failure class raised by an injected import runner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api_server::dashboard) enum ImportStartError {
    /// The import pipeline is not present in this build (`501`).
    Unsupported(String),
    /// The runner failed while starting the import (`500`).
    #[allow(dead_code)]
    Failed(String),
}

/// Injectable import runner seam used by both import routes.
pub(in crate::api_server::dashboard) trait ImportRunner:
    Send + Sync
{
    fn start(
        &self,
        profile_root: &Path,
        profile_name: &str,
        archive: &Path,
        force: bool,
        keep_host: bool,
    ) -> Result<Option<u32>, ImportStartError>;
}

pub(in crate::api_server::dashboard) struct UnavailableImportRunner;

impl ImportRunner for UnavailableImportRunner {
    fn start(
        &self,
        _profile_root: &Path,
        _profile_name: &str,
        _archive: &Path,
        _force: bool,
        _keep_host: bool,
    ) -> Result<Option<u32>, ImportStartError> {
        Err(ImportStartError::Unsupported(
            "The CLI import pipeline is not available in this build; no archive was imported."
                .to_owned(),
        ))
    }
}

pub(in crate::api_server::dashboard) fn default_import_runner() -> std::sync::Arc<dyn ImportRunner>
{
    std::sync::Arc::new(UnavailableImportRunner)
}

fn parse_object(body: &[u8]) -> Result<Map<String, Value>, Response> {
    if body.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
        )),
        Err(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
        )),
    }
}

fn optional_bool(object: &Map<String, Value>, key: &str) -> Result<bool, Response> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            format!("{key} must be a boolean"),
        )),
    }
}

fn runner_response(
    result: Result<Option<u32>, ImportStartError>,
    extra: Vec<(&str, Value)>,
) -> Response {
    match result {
        Ok(pid) => {
            let mut payload = Map::new();
            payload.insert("ok".to_owned(), json!(true));
            payload.insert("pid".to_owned(), json!(pid));
            payload.insert("name".to_owned(), json!("import"));
            for (key, value) in extra {
                payload.insert(key.to_owned(), value);
            }
            Json(Value::Object(payload)).into_response()
        }
        Err(ImportStartError::Unsupported(message)) => {
            json_error(StatusCode::NOT_IMPLEMENTED, message)
        }
        Err(ImportStartError::Failed(message)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            if message.trim().is_empty() {
                "Failed to start import".to_owned()
            } else {
                format!("Failed to start import: {message}")
            },
        ),
    }
}

fn resolve_scope(
    state: &GatewayState,
    query: &HashMap<String, String>,
) -> Result<scope::ProfileScope, Response> {
    scope::resolve_query(state, query, true)
}

/// `POST /api/ops/import`.
pub(super) async fn run_import(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let resolved = match resolve_scope(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let object = match parse_object(&body) {
        Ok(object) => object,
        Err(response) => return response,
    };
    let archive_raw = object
        .get("archive")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if archive_raw.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "archive path is required");
    }
    let force = match optional_bool(&object, "force") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let keep_host = match optional_bool(&object, "keep_host") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let archive_for_check = archive_raw.clone();
    let resolved_check = tokio::task::spawn_blocking(move || -> Result<PathBuf, Response> {
        let metadata = std::fs::metadata(&archive_for_check).map_err(|_| {
            json_error(
                StatusCode::NOT_FOUND,
                format!("Archive not found: {archive_for_check}"),
            )
        })?;
        if !metadata.is_file() {
            return Err(json_error(
                StatusCode::NOT_FOUND,
                format!("Archive not found: {archive_for_check}"),
            ));
        }
        std::fs::canonicalize(&archive_for_check).map_err(|_| {
            json_error(
                StatusCode::NOT_FOUND,
                format!("Archive not found: {archive_for_check}"),
            )
        })
    })
    .await;
    let archive = match resolved_check {
        Ok(Ok(path)) => path,
        Ok(Err(response)) => return response,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to inspect import archive",
            );
        }
    };
    let runner = state.dashboard.import_runner();
    let root = resolved.root.clone();
    let name = resolved.name.clone();
    let archive_for_run = archive.clone();
    let result = tokio::task::spawn_blocking(move || {
        runner.start(&root, &name, &archive_for_run, force, keep_host)
    })
    .await;
    match result {
        Ok(outcome) => runner_response(
            outcome,
            vec![
                ("archive", json!(archive.display().to_string())),
                ("force", json!(force)),
                ("keep_host", json!(keep_host)),
            ],
        ),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to start import"),
    }
}

fn safe_backup_upload_name(raw: Option<&str>) -> String {
    let replaced = raw.unwrap_or("backup.zip").replace('\\', "/");
    let base = replaced.rsplit('/').next().unwrap_or("backup.zip").trim();
    let mut cleaned = String::new();
    let mut last_dash = false;
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            cleaned.push(ch);
            last_dash = false;
        } else if !last_dash {
            cleaned.push('-');
            last_dash = true;
        }
    }
    let trimmed = cleaned.trim_matches(['.', '-']);
    let mut name = if trimmed.is_empty() {
        "backup.zip".to_owned()
    } else {
        trimmed.to_owned()
    };
    if name.chars().count() > 160 {
        let keep = 156usize.saturating_sub(4);
        name = name.chars().take(keep).collect::<String>();
        name = name.trim_end_matches(['.', '-']).to_owned();
        if name.is_empty() {
            name = "backup".to_owned();
        }
    }
    if !name.to_ascii_lowercase().ends_with(".zip") {
        name.push_str(".zip");
    }
    name
}

fn random_hex(bytes: usize) -> String {
    let mut out = String::new();
    while out.len() < bytes * 2 {
        out.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    out.truncate(bytes * 2);
    out
}

fn multipart_force(parts: &[super::uploads_admin::MultipartPart]) -> bool {
    parts
        .iter()
        .find(|part| part.name == "force")
        .and_then(|part| std::str::from_utf8(&part.content).ok())
        .map(str::trim)
        .is_some_and(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}

/// `POST /api/ops/import-upload`.
pub(super) async fn run_import_upload(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(declared) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<usize>().ok())
        && declared > MAX_BODY_BYTES
    {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Archive is too large");
    }
    if body.len() > MAX_BODY_BYTES {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Archive is too large");
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !content_type
        .to_ascii_lowercase()
        .starts_with("multipart/form-data")
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Expected multipart/form-data upload",
        );
    }
    let Some(boundary) = boundary_from_content_type(content_type) else {
        return json_error(StatusCode::BAD_REQUEST, "Missing multipart boundary");
    };
    let resolved = match resolve_scope(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let parts = match parse_multipart_parts(&body, &boundary) {
        Ok(parts) => parts,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    let force = multipart_force(&parts);
    let Some(file_part) = parts.into_iter().find(|part| part.name == "file") else {
        return json_error(StatusCode::BAD_REQUEST, "file is required");
    };
    if file_part.content.len() > MAX_UPLOAD_BYTES {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Archive is too large");
    }
    let safe_name = safe_backup_upload_name(file_part.filename.as_deref());
    let root = resolved.root.clone();
    let profile_name = resolved.name.clone();
    let data = file_part.content;
    let staged = tokio::task::spawn_blocking(move || -> Result<(PathBuf, u64), Response> {
        let backups = root.join("backups");
        std::fs::create_dir_all(&backups).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not create import staging directory: {error}"),
            )
        })?;
        let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
        let target = backups.join(format!(
            "dashboard-import-{stamp}-{}-{safe_name}",
            random_hex(4)
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&target).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not write uploaded archive: {error}"),
            )
        })?;
        file.write_all(&data)
            .and_then(|()| file.flush())
            .and_then(|()| file.sync_all())
            .map_err(|error| {
                let _ = std::fs::remove_file(&target);
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not write uploaded archive: {error}"),
                )
            })?;
        drop(file);
        if !super::transfer_admin::looks_like_zip(&target) {
            let _ = std::fs::remove_file(&target);
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "Uploaded archive is not a valid zip file",
            ));
        }
        let size = data.len() as u64;
        Ok((target, size))
    })
    .await;
    let (target, uploaded_bytes) = match staged {
        Ok(Ok(value)) => value,
        Ok(Err(response)) => return response,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stage import archive",
            );
        }
    };
    let runner = state.dashboard.import_runner();
    let root = resolved.root.clone();
    let archive_for_run = target.clone();
    let result = tokio::task::spawn_blocking(move || {
        runner.start(&root, &profile_name, &archive_for_run, force, false)
    })
    .await;
    match result {
        Ok(outcome) => {
            if outcome.is_err() {
                let _ = std::fs::remove_file(&target);
            }
            runner_response(
                outcome,
                vec![
                    ("archive", json!(target.display().to_string())),
                    ("uploaded_bytes", json!(uploaded_bytes)),
                    ("force", json!(force)),
                ],
            )
        }
        Err(_) => {
            let _ = std::fs::remove_file(&target);
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to start import")
        }
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::post;
    axum::Router::new()
        .route("/api/ops/import", post(run_import))
        .route(
            "/api/ops/import-upload",
            post(run_import_upload).layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
}

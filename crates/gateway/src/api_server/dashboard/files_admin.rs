//! Bounded dashboard filesystem browser/editor and clipboard-image routes.
//!
//! Ports the host-local core of `hermes_cli/web_routers/files.py` and the JSON
//! `/api/chat/image-upload` route from that file: `GET /api/fs/list`, `GET /api/fs/read-text`,
//! `POST /api/fs/write-text`, `GET /api/fs/read-data-url`, `GET`/`HEAD /api/fs/download`,
//! `GET /api/fs/git-root`, `GET /api/fs/default-cwd`, `GET /api/media` and
//! `POST /api/chat/image-upload`, with profile- and session-scoped path resolution (`session_id`
//! resolves against that session's stored cwd), `file:` URL decoding, credential/sensitive-file
//! denial, hidden-directory filtering, regular-file-only and size bounds, ETag/304 validators on
//! `read-data-url`, single-range downloads, atomic writes and git-branch probing from `.git/HEAD`
//! (no subprocess). Managed-root `/api/files/*` lives in `managed_files_admin.rs`; SSH
//! workspaces and session-sandbox path translation remain explicit gaps in `DASHBOARD_PARITY.md`.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::super::GatewayState;
use super::file_http;
use super::fs_safety;
use super::{json_error, read_config, scope};
use hermes_config::document;
use hermes_sqlite::{SessionTargetLookup, dashboard_session_detail, lookup_session_target};

const HIDDEN_NAMES: [&str; 13] = [
    ".git",
    ".hg",
    ".svn",
    ".cache",
    ".next",
    ".turbo",
    ".venv",
    "__pycache__",
    "build",
    "dist",
    "node_modules",
    "target",
    "venv",
];
const TEXT_SOURCE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const TEXT_PREVIEW_MAX_BYTES: u64 = 512 * 1024;
const TEXT_WRITE_MAX_BYTES: usize = 8 * 1024 * 1024;
const DATA_URL_MAX_BYTES: u64 = 16 * 1024 * 1024;
const DOWNLOAD_MAX_BYTES: u64 = 128 * 1024 * 1024;
const MEDIA_MAX_BYTES: u64 = 25 * 1024 * 1024;
const CHAT_IMAGE_MAX_BYTES: usize = 25 * 1024 * 1024;
const FS_WRITE_BODY_LIMIT: usize = TEXT_WRITE_MAX_BYTES + 256 * 1024;
const CHAT_IMAGE_BODY_LIMIT: usize = CHAT_IMAGE_MAX_BYTES * 4 / 3 + 128 * 1024;
const PREVIEW_LANGUAGE_BY_EXT: [(&str, &str); 32] = [
    (".c", "c"),
    (".conf", "ini"),
    (".cpp", "cpp"),
    (".css", "css"),
    (".csv", "csv"),
    (".go", "go"),
    (".graphql", "graphql"),
    (".h", "c"),
    (".hpp", "cpp"),
    (".html", "html"),
    (".java", "java"),
    (".js", "javascript"),
    (".json", "json"),
    (".jsx", "jsx"),
    (".kt", "kotlin"),
    (".lua", "lua"),
    (".md", "markdown"),
    (".mjs", "javascript"),
    (".py", "python"),
    (".rb", "ruby"),
    (".rs", "rust"),
    (".sh", "shell"),
    (".sql", "sql"),
    (".svg", "xml"),
    (".toml", "toml"),
    (".ts", "typescript"),
    (".tsx", "tsx"),
    (".txt", "text"),
    (".xml", "xml"),
    (".yaml", "yaml"),
    (".yml", "yaml"),
    (".zsh", "shell"),
];
const MIME_TYPES: [(&str, &str); 39] = [
    (".avi", "video/x-msvideo"),
    (".bmp", "image/bmp"),
    (".css", "text/css"),
    (".csv", "text/csv"),
    (".flac", "audio/flac"),
    (".gif", "image/gif"),
    (".gz", "application/gzip"),
    (".htm", "text/html"),
    (".html", "text/html"),
    (".jpeg", "image/jpeg"),
    (".jpg", "image/jpeg"),
    (".js", "application/javascript"),
    (".json", "application/json"),
    (".jsx", "text/jsx"),
    (".m4a", "audio/mp4"),
    (".md", "text/markdown"),
    (".mjs", "application/javascript"),
    (".mkv", "video/x-matroska"),
    (".mov", "video/quicktime"),
    (".mp3", "audio/mpeg"),
    (".mp4", "video/mp4"),
    (".ogg", "audio/ogg"),
    (".opus", "audio/ogg; codecs=opus"),
    (".pdf", "application/pdf"),
    (".png", "image/png"),
    (".py", "text/x-python"),
    (".rs", "text/x-rust"),
    (".sh", "text/x-shellscript"),
    (".svg", "image/svg+xml"),
    (".toml", "application/toml"),
    (".ts", "text/typescript"),
    (".tsx", "text/tsx"),
    (".txt", "text/plain"),
    (".wav", "audio/wav"),
    (".webm", "video/webm"),
    (".webp", "image/webp"),
    (".xml", "application/xml"),
    (".yaml", "application/yaml"),
    (".zip", "application/zip"),
];

fn extension_lower(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
        .unwrap_or_default()
}

fn language_for(ext: &str) -> &'static str {
    PREVIEW_LANGUAGE_BY_EXT
        .iter()
        .find(|(suffix, _)| *suffix == ext)
        .map(|(_, language)| *language)
        .unwrap_or("text")
}

fn mime_for_ext(ext: &str) -> Option<&'static str> {
    MIME_TYPES
        .iter()
        .find(|(suffix, _)| *suffix == ext)
        .map(|(_, mime)| *mime)
}

fn preview_ext(raw: &str, target: &Path) -> String {
    let mut alias = raw.trim().to_owned();
    if alias.to_ascii_lowercase().starts_with("file:")
        && let Ok(decoded) = fs_safety::file_url_path(&alias)
    {
        alias = decoded;
    }
    let alias_ext = extension_lower(&alias);
    if PREVIEW_LANGUAGE_BY_EXT
        .iter()
        .any(|(suffix, _)| *suffix == alias_ext)
        || mime_for_ext(&alias_ext).is_some()
    {
        alias_ext
    } else {
        extension_lower(&target.to_string_lossy())
    }
}

fn profile_root_and_query(
    state: &GatewayState,
    query: &HashMap<String, String>,
) -> Result<(PathBuf, PathBuf), Response> {
    let scope = scope::resolve_query(state, query, true)?;
    let root = scope.root;
    let cwd = default_cwd(&root);
    Ok((root, cwd))
}

/// Resolve `?profile=` plus an optional `session_id` for the `/api/fs/*` routes. A named session
/// must belong to the scoped profile (blank/unknown/absent fail closed 404); its stored `cwd`
/// becomes the base for relative paths, matching upstream session-workspace resolution.
fn fs_context(
    state: &GatewayState,
    query: &HashMap<String, String>,
    session_id: Option<&str>,
) -> Result<PathBuf, Response> {
    let scope = scope::resolve_query(state, query, true)?;
    let mut cwd = default_cwd(&scope.root);
    if let Some(raw_session) = session_id {
        let trimmed = raw_session.trim();
        if trimmed.is_empty() {
            return Err(json_error(StatusCode::NOT_FOUND, "Session not found"));
        }
        let resolved = match lookup_session_target(&scope.root, trimmed) {
            Ok(SessionTargetLookup::Resolved(id)) => id,
            _ => return Err(json_error(StatusCode::NOT_FOUND, "Session not found")),
        };
        let detail = match dashboard_session_detail(&scope.root, &resolved, &scope.name) {
            Ok(Some(detail)) => detail,
            _ => return Err(json_error(StatusCode::NOT_FOUND, "Session not found")),
        };
        if let Some(session_cwd) = detail
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            cwd = PathBuf::from(session_cwd);
        }
    }
    Ok(cwd)
}

fn fs_query_context(
    state: &GatewayState,
    query: &HashMap<String, String>,
) -> Result<PathBuf, Response> {
    fs_context(state, query, query.get("session_id").map(String::as_str))
}

fn non_placeholder_cwd(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || matches!(trimmed.to_ascii_lowercase().as_str(), "." | "auto" | "cwd") {
        return None;
    }
    let candidate = fs_safety::resolve_fs_path(trimmed, Path::new(".")).ok()?;
    candidate.is_dir().then_some(candidate)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub(super) fn default_cwd(profile_root: &Path) -> PathBuf {
    let raw = read_config(profile_root).unwrap_or_default();
    if let Ok(config) = document::parse_document(&raw)
        && let Ok(Some(Value::String(cwd))) = document::get_path(&config, "terminal.cwd")
        && let Some(candidate) = non_placeholder_cwd(cwd)
    {
        return candidate.canonicalize().unwrap_or(candidate);
    }
    let home = home_dir();
    home.canonicalize().unwrap_or(home)
}

fn ensure_not_sensitive(target: &Path) -> Result<(), Response> {
    if fs_safety::is_resolved_sensitive_path(target) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Access to sensitive files is not allowed",
        ));
    }
    Ok(())
}

fn resolve_param(raw: &str, cwd: &Path) -> Result<PathBuf, Response> {
    fs_safety::resolve_fs_path(raw, cwd)
        .map_err(|detail| json_error(StatusCode::BAD_REQUEST, detail))
}

fn required_query(query: &HashMap<String, String>, name: &str) -> Result<String, Response> {
    query.get(name).cloned().ok_or_else(|| {
        json_error(
            StatusCode::BAD_REQUEST,
            format!("Missing required query parameter '{name}'"),
        )
    })
}

fn list_entries(target: &Path) -> Value {
    let read = match fs::read_dir(target) {
        Ok(read) => read,
        Err(error) => {
            let code = match error.kind() {
                std::io::ErrorKind::NotFound => "ENOENT",
                std::io::ErrorKind::PermissionDenied => "EACCES",
                std::io::ErrorKind::NotADirectory => "ENOTDIR",
                _ => "read-error",
            };
            return json!({"entries": [], "error": code});
        }
    };
    let mut entries = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if HIDDEN_NAMES.contains(&name.as_str()) {
            continue;
        }
        let path = target.join(&name);
        if fs_safety::is_resolved_sensitive_path(&path) {
            continue;
        }
        let is_directory = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        entries.push(json!({
            "name": name,
            "path": path.display().to_string(),
            "isDirectory": is_directory,
        }));
    }
    entries.sort_by(|left, right| {
        let left_dir = left["isDirectory"].as_bool().unwrap_or(false);
        let right_dir = right["isDirectory"].as_bool().unwrap_or(false);
        let left_name = left["name"].as_str().unwrap_or_default();
        let right_name = right["name"].as_str().unwrap_or_default();
        (!left_dir)
            .cmp(&(!right_dir))
            .then_with(|| left_name.to_lowercase().cmp(&right_name.to_lowercase()))
            .then_with(|| left_name.cmp(right_name))
    });
    json!({"entries": entries})
}

fn regular_file(target: &Path) -> Result<(u64, fs::Metadata), Response> {
    ensure_not_sensitive(target)?;
    let metadata = match fs::metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(json_error(StatusCode::NOT_FOUND, "File not found"));
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(json_error(StatusCode::FORBIDDEN, "File is not readable"));
        }
        Err(error) => {
            return Err(json_error(StatusCode::BAD_REQUEST, error.to_string()));
        }
    };
    if metadata.is_dir() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Path points to a directory",
        ));
    }
    if !metadata.is_file() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Only regular files can be read",
        ));
    }
    Ok((metadata.len(), metadata))
}

fn read_prefix(target: &Path, limit: u64) -> Result<Vec<u8>, Response> {
    let file = fs::File::open(target).map_err(|error| {
        let status = if error.kind() == std::io::ErrorKind::PermissionDenied {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::BAD_REQUEST
        };
        json_error(status, error.to_string())
    })?;
    let mut data = Vec::new();
    file.take(limit).read_to_end(&mut data).map_err(|error| {
        json_error(
            StatusCode::BAD_REQUEST,
            format!("File read failed: {error}"),
        )
    })?;
    Ok(data)
}

/// `GET /api/fs/list`.
pub(super) async fn fs_list(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let cwd = match fs_context(&state, &query, None) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    let raw = match required_query(&query, "path") {
        Ok(raw) => raw,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let target = resolve_param(&raw, &cwd)?;
        ensure_not_sensitive(&target)?;
        let metadata = match fs::metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) => {
                let code = match error.kind() {
                    std::io::ErrorKind::NotFound => "ENOENT",
                    std::io::ErrorKind::PermissionDenied => "EACCES",
                    std::io::ErrorKind::NotADirectory => "ENOTDIR",
                    _ => "read-error",
                };
                return Ok(json!({"entries": [], "error": code}));
            }
        };
        if !metadata.is_dir() {
            return Ok(json!({"entries": [], "error": "ENOTDIR"}));
        }
        Ok(list_entries(&target))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list directory",
        ),
    }
}

/// `GET /api/fs/read-text`.
pub(super) async fn fs_read_text(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let cwd = match fs_query_context(&state, &query) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    let raw = match required_query(&query, "path") {
        Ok(raw) => raw,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let target = resolve_param(&raw, &cwd)?;
        let (size, _) = regular_file(&target)?;
        if size > TEXT_SOURCE_MAX_BYTES {
            return Err(json_error(StatusCode::PAYLOAD_TOO_LARGE, "File too large"));
        }
        let data = read_prefix(&target, size.min(TEXT_PREVIEW_MAX_BYTES))?;
        let ext = preview_ext(&raw, &target);
        let mime = mime_for_ext(&ext).unwrap_or("application/octet-stream");
        Ok(json!({
            "binary": fs_safety::looks_binary(&data[..data.len().min(4096)]),
            "byteSize": size,
            "language": language_for(&ext),
            "mimeType": mime,
            "path": target.display().to_string(),
            "text": String::from_utf8_lossy(&data),
            "truncated": size > TEXT_PREVIEW_MAX_BYTES,
        }))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file"),
    }
}

fn json_object(body: &[u8]) -> Result<serde_json::Map<String, Value>, Response> {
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

fn write_text_atomic(target: &Path, content: &[u8]) -> Result<(), String> {
    let parent = target.parent().ok_or_else(|| "Invalid path".to_owned())?;
    #[cfg(unix)]
    let existing_mode: Option<u32> = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(target)
            .ok()
            .map(|metadata| metadata.permissions().mode() & 0o777)
    };
    let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    staged
        .write_all(content)
        .map_err(|error| error.to_string())?;
    staged.flush().map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = existing_mode.unwrap_or(0o644);
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|error| error.to_string())?;
    }
    staged
        .persist(target)
        .map_err(|error| error.error.to_string())?;
    Ok(())
}

/// `POST /api/fs/write-text`.
pub(super) async fn fs_write_text(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if let Err(response) = profile_root_and_query(&state, &query) {
        return response;
    }
    let payload = match json_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let session_id = match payload.get("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "session_id must be a string"),
    };
    let cwd = match fs_context(&state, &query, session_id.as_deref()) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    let Some(raw) = payload.get("path").and_then(Value::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "Path is required");
    };
    let Some(content) = payload.get("content").and_then(Value::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "content is required");
    };
    let raw = raw.to_owned();
    let content = content.to_owned();
    if fs_safety::is_nt_namespace_path(&raw) {
        return json_error(
            StatusCode::FORBIDDEN,
            "Access to sensitive files is not allowed",
        );
    }
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let target = resolve_param(&raw, &cwd)?;
        if fs_safety::is_resolved_sensitive_path(&target)
            || fs_safety::has_sensitive_link_chain(&target)
        {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                "Access to sensitive files is not allowed",
            ));
        }
        if content.len() > TEXT_WRITE_MAX_BYTES {
            return Err(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Content too large",
            ));
        }
        if let Ok(parent) = target
            .parent()
            .ok_or_else(|| json_error(StatusCode::BAD_REQUEST, "Invalid path"))
            && fs_safety::is_resolved_sensitive_path(parent)
        {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                "Access to sensitive files is not allowed",
            ));
        }
        match fs::symlink_metadata(&target) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    if let Ok(canonical) = target.canonicalize()
                        && fs_safety::is_sensitive_path(&canonical)
                    {
                        return Err(json_error(
                            StatusCode::FORBIDDEN,
                            "Access to sensitive files is not allowed",
                        ));
                    }
                    return Err(json_error(
                        StatusCode::BAD_REQUEST,
                        "Only regular files can be written",
                    ));
                }
                if metadata.is_dir() {
                    return Err(json_error(
                        StatusCode::BAD_REQUEST,
                        "Path points to a directory",
                    ));
                }
                if !metadata.is_file() {
                    return Err(json_error(
                        StatusCode::BAD_REQUEST,
                        "Only regular files can be written",
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(json_error(StatusCode::FORBIDDEN, "File is not writable"));
            }
            Err(error) => {
                return Err(json_error(StatusCode::BAD_REQUEST, error.to_string()));
            }
        }
        let parent_ok = target.parent().is_some_and(|parent| parent.is_dir());
        if !parent_ok {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "Parent directory does not exist",
            ));
        }
        if let Some(parent) = target.parent() {
            if fs_safety::is_resolved_sensitive_path(parent) {
                return Err(json_error(
                    StatusCode::FORBIDDEN,
                    "Access to sensitive files is not allowed",
                ));
            }
            if fs_safety::is_sensitive_filename(
                target
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default(),
            ) {
                return Err(json_error(
                    StatusCode::FORBIDDEN,
                    "Writing sensitive files is not allowed",
                ));
            }
        }
        write_text_atomic(&target, content.as_bytes()).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not write file: {error}"),
            )
        })?;
        Ok(json!({
            "ok": true,
            "path": target.display().to_string(),
            "byteSize": content.len(),
        }))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to write file"),
    }
}

/// `GET /api/fs/read-data-url`.
pub(super) async fn fs_read_data_url(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let cwd = match fs_query_context(&state, &query) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    let raw = match required_query(&query, "path") {
        Ok(raw) => raw,
        Err(response) => return response,
    };
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let result = tokio::task::spawn_blocking(move || -> Result<DataUrlOutcome, Response> {
        let target = resolve_param(&raw, &cwd)?;
        let (size, metadata) = regular_file(&target)?;
        if size > DATA_URL_MAX_BYTES {
            return Err(json_error(StatusCode::PAYLOAD_TOO_LARGE, "File too large"));
        }
        let etag = fs_etag(&target, &metadata);
        if if_none_match
            .as_deref()
            .is_some_and(|value| if_none_match_hits(value, &etag))
        {
            return Ok(DataUrlOutcome::NotModified(etag));
        }
        let data = read_prefix(&target, size)?;
        let ext = preview_ext(&raw, &target);
        let mime = mime_for_ext(&ext).unwrap_or("application/octet-stream");
        Ok(DataUrlOutcome::Payload {
            etag,
            body: json!({
                "dataUrl": format!("data:{mime};base64,{}", BASE64.encode(data)),
            }),
        })
    })
    .await;
    match result {
        Ok(Ok(DataUrlOutcome::NotModified(etag))) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            add_data_url_headers(response.headers_mut(), &etag);
            response
        }
        Ok(Ok(DataUrlOutcome::Payload { etag, body })) => {
            let mut response = Json(body).into_response();
            add_data_url_headers(response.headers_mut(), &etag);
            response
        }
        Ok(Err(response)) => response,
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file"),
    }
}

enum DataUrlOutcome {
    NotModified(String),
    Payload { etag: String, body: Value },
}

fn fs_etag(target: &Path, metadata: &fs::Metadata) -> String {
    let mut hasher = Sha256::new();
    hasher.update(target.to_string_lossy().as_bytes());
    hasher.update([0u8]);
    hasher.update(metadata.len().to_le_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        hasher.update(metadata.dev().to_le_bytes());
        hasher.update(metadata.ino().to_le_bytes());
        hasher.update(metadata.mtime().to_le_bytes());
        hasher.update(metadata.mtime_nsec().to_le_bytes());
    }
    if let Ok(modified) = metadata.modified()
        && let Ok(elapsed) = modified.duration_since(UNIX_EPOCH)
    {
        hasher.update(elapsed.as_secs().to_le_bytes());
        hasher.update(elapsed.subsec_nanos().to_le_bytes());
    }
    let digest = hasher.finalize();
    let hex: String = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("\"{hex}\"")
}

fn if_none_match_hits(header_value: &str, etag: &str) -> bool {
    header_value.split(',').any(|tag| {
        let tag = tag.trim();
        let tag = tag.strip_prefix("W/").unwrap_or(tag);
        tag == "*" || tag == etag
    })
}

fn add_data_url_headers(headers: &mut HeaderMap, etag: &str) {
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    if let Ok(value) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
}

fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut directory = start.to_path_buf();
    if directory.is_file() {
        directory.pop();
    }
    for _ in 0..50 {
        if directory.join(".git").exists() {
            return Some(directory);
        }
        let parent = directory.parent()?.to_path_buf();
        if parent == directory {
            return None;
        }
        directory = parent;
    }
    None
}

fn git_branch(cwd: &Path) -> String {
    let Some(root) = find_git_root(cwd) else {
        return String::new();
    };
    let dot_git = root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let Ok(contents) = fs::read_to_string(&dot_git) else {
            return String::new();
        };
        let Some(rest) = contents.trim().strip_prefix("gitdir:") else {
            return String::new();
        };
        let path = PathBuf::from(rest.trim());
        if path.is_absolute() {
            path
        } else {
            root.join(path)
        }
    };
    let Ok(head) = fs::read_to_string(git_dir.join("HEAD")) else {
        return String::new();
    };
    let head = head.trim();
    head.strip_prefix("ref: refs/heads/")
        .unwrap_or("")
        .to_owned()
}

/// `GET /api/fs/git-root`.
pub(super) async fn fs_git_root(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (_, cwd) = match profile_root_and_query(&state, &query) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let raw = match required_query(&query, "path") {
        Ok(raw) => raw,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let target = resolve_param(&raw, &cwd)?;
        ensure_not_sensitive(&target)?;
        let start = match fs::metadata(&target) {
            Ok(metadata) if metadata.is_dir() => target.clone(),
            Ok(_) => target
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| target.clone()),
            Err(_) => target.clone(),
        };
        Ok(json!({
            "root": find_git_root(&start).map(|root| root.display().to_string()),
        }))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to locate git root",
        ),
    }
}

/// `GET /api/fs/default-cwd`.
pub(super) async fn fs_default_cwd(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (_, cwd) = match profile_root_and_query(&state, &query) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || {
        let branch = git_branch(&cwd);
        json!({"cwd": cwd.display().to_string(), "branch": branch})
    })
    .await;
    match result {
        Ok(body) => Json(body).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to resolve default cwd",
        ),
    }
}

fn decode_data_url(data_url: &str) -> Result<(Vec<u8>, String), Response> {
    let text = data_url.trim();
    if !text.starts_with("data:") {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Upload payload must be a data URL",
        ));
    }
    let Some((header, encoded)) = text.split_once(',') else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Upload payload must be a data URL",
        ));
    };
    let mime = header[5..]
        .split(';')
        .next()
        .filter(|mime| !mime.is_empty())
        .unwrap_or("application/octet-stream")
        .to_owned();
    if !header.contains(";base64") {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Upload payload must be base64 encoded",
        ));
    }
    let data = BASE64.decode(encoded).map_err(|_| {
        json_error(
            StatusCode::BAD_REQUEST,
            "Upload payload is not valid base64",
        )
    })?;
    Ok((data, mime))
}

fn chat_image_extension(data: &[u8]) -> Option<&'static str> {
    let head = &data[..data.len().min(16)];
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return Some(".webp");
    }
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(".png");
    }
    if head.starts_with(b"\xff\xd8\xff") {
        return Some(".jpg");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some(".gif");
    }
    if head.starts_with(b"BM") {
        return Some(".bmp");
    }
    None
}

fn sanitize_stem(filename: Option<&str>) -> String {
    let raw = filename.unwrap_or("");
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .chars()
        .map(|ch| if ch.is_control() { '_' } else { ch })
        .collect::<String>();
    let trimmed = base.trim_matches(|ch: char| ch == '.' || ch.is_whitespace());
    let base = if trimmed.is_empty() {
        "pasted-image"
    } else {
        trimmed
    };
    let stem = Path::new(base)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(base);
    let sanitized: String = stem
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = sanitized.trim_matches(|ch| ch == '.' || ch == '_' || ch == '-');
    if cleaned.is_empty() {
        "pasted-image".to_owned()
    } else {
        cleaned.chars().take(80).collect()
    }
}

fn image_dir(root: &Path) -> PathBuf {
    let legacy = root.join("image_cache");
    let legacy_populated = fs::read_dir(&legacy)
        .map(|mut read| read.next().is_some())
        .unwrap_or(false);
    if legacy_populated {
        legacy
    } else {
        root.join("cache").join("images")
    }
}

/// `POST /api/chat/image-upload?profile=`.
pub(super) async fn chat_image_upload(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let payload = match json_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(data_url) = payload.get("data_url").and_then(Value::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "data_url is required");
    };
    let filename = payload.get("filename").and_then(Value::as_str);
    let (data, mime) = match decode_data_url(data_url) {
        Ok(decoded) => decoded,
        Err(response) => return response,
    };
    if !mime.to_ascii_lowercase().starts_with("image/") {
        return json_error(StatusCode::BAD_REQUEST, "Upload payload must be an image");
    }
    if data.len() > CHAT_IMAGE_MAX_BYTES {
        let cap_mib = CHAT_IMAGE_MAX_BYTES / (1024 * 1024);
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("Image is too large; cap is {cap_mib} MB"),
        );
    }
    let Some(ext) = chat_image_extension(&data) else {
        return json_error(StatusCode::BAD_REQUEST, "Unsupported image type");
    };
    let stem = sanitize_stem(filename);
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || -> Result<Option<Value>, String> {
        let images = image_dir(&root);
        fs::create_dir_all(&images)
            .map_err(|error| format!("Could not create image directory: {error}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&images, fs::Permissions::from_mode(0o700));
        }
        let token: String = uuid::Uuid::new_v4()
            .simple()
            .to_string()
            .chars()
            .take(8)
            .collect();
        let stamp = chrono::Utc::now().format("%Y%m%d_%H%M%S");
        let name = format!("dashboard_{stamp}_{token}_{stem}{ext}");
        let target = images.join(&name);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&target)
            .map_err(|error| format!("Could not write image: {error}"))?;
        if let Err(error) = file
            .write_all(&data)
            .and_then(|()| file.flush())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = fs::remove_file(&target);
            return Err(format!("Could not write image: {error}"));
        }
        drop(file);
        if !root.is_dir() {
            let _ = fs::remove_file(&target);
            return Ok(None);
        }
        Ok(Some(json!({
            "ok": true,
            "path": target.display().to_string(),
            "name": name,
            "bytes": data.len(),
            "mime_type": mime,
        })))
    })
    .await;
    match result {
        Ok(Ok(Some(body))) => Json(body).into_response(),
        Ok(Ok(None)) => json_error(StatusCode::NOT_FOUND, "Profile was deleted during upload"),
        Ok(Err(error)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to write image"),
    }
}

const MEDIA_CONTENT_TYPES: [(&str, &str); 8] = [
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
    (".svg", "image/svg+xml"),
    (".bmp", "image/bmp"),
    (".ico", "image/x-icon"),
];

fn media_mime(ext: &str) -> Option<&'static str> {
    MEDIA_CONTENT_TYPES
        .iter()
        .find(|(suffix, _)| *suffix == ext)
        .map(|(_, mime)| *mime)
}

fn media_roots(root: &Path) -> Vec<PathBuf> {
    ["images", "screenshots", "cache"]
        .iter()
        .filter_map(|name| fs::canonicalize(root.join(name)).ok())
        .collect()
}

/// `GET` / `HEAD /api/fs/download`.
pub(super) async fn fs_download(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    method: Method,
) -> Response {
    let cwd = match fs_query_context(&state, &query) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    let raw = match required_query(&query, "path") {
        Ok(raw) => raw,
        Err(response) => return response,
    };
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let head = method == Method::HEAD;
    let result = tokio::task::spawn_blocking(move || {
        let target = resolve_param(&raw, &cwd)?;
        let (size, _) = regular_file(&target)?;
        if size > DOWNLOAD_MAX_BYTES {
            return Err(json_error(StatusCode::PAYLOAD_TOO_LARGE, "File too large"));
        }
        let ext = preview_ext(&raw, &target);
        let mime = mime_for_ext(&ext).unwrap_or("application/octet-stream");
        Ok::<(PathBuf, &'static str), Response>((target, mime))
    })
    .await;
    let (target, mime) = match result {
        Ok(Ok(value)) => value,
        Ok(Err(response)) => return response,
        Err(_) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file");
        }
    };
    let mut response = file_http::file_response(
        &target,
        mime,
        "attachment",
        head,
        range.as_deref(),
        false,
        false,
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    response
}

/// `GET /api/media` — gateway-local image as a base64 data URL (media roots + size caps).
pub(super) async fn get_media(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (root, cwd) = match profile_root_and_query(&state, &query) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let raw = match required_query(&query, "path") {
        Ok(raw) => raw,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let target = resolve_param(&raw, &cwd)?;
        let target = match fs::canonicalize(&target) {
            Ok(target) => target,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(json_error(StatusCode::NOT_FOUND, "File not found"));
            }
            Err(_) => return Err(json_error(StatusCode::BAD_REQUEST, "Invalid path")),
        };
        let ext = extension_lower(&target.to_string_lossy());
        let Some(mime) = media_mime(&ext) else {
            return Err(json_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Unsupported media type",
            ));
        };
        let roots = media_roots(&root);
        if !roots
            .iter()
            .any(|base| target == *base || target.starts_with(base))
        {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                "Path outside media roots",
            ));
        }
        let metadata = match fs::metadata(&target) {
            Ok(metadata) => metadata,
            Err(_) => return Err(json_error(StatusCode::NOT_FOUND, "File not found")),
        };
        if !metadata.is_file() {
            return Err(json_error(StatusCode::NOT_FOUND, "File not found"));
        }
        if metadata.len() > MEDIA_MAX_BYTES {
            return Err(json_error(StatusCode::PAYLOAD_TOO_LARGE, "File too large"));
        }
        let data = fs::read(&target)
            .map_err(|_| json_error(StatusCode::BAD_REQUEST, "File read failed"))?;
        Ok(json!({
            "data_url": format!("data:{mime};base64,{}", BASE64.encode(data)),
        }))
    })
    .await;
    match result {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read media"),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/fs/list", get(fs_list))
        .route("/api/fs/read-text", get(fs_read_text))
        .route(
            "/api/fs/write-text",
            post(fs_write_text).layer(DefaultBodyLimit::max(FS_WRITE_BODY_LIMIT)),
        )
        .route("/api/fs/read-data-url", get(fs_read_data_url))
        .route("/api/fs/download", get(fs_download).head(fs_download))
        .route("/api/fs/git-root", get(fs_git_root))
        .route("/api/fs/default-cwd", get(fs_default_cwd))
        .route("/api/media", get(get_media))
        .route(
            "/api/chat/image-upload",
            post(chat_image_upload).layer(DefaultBodyLimit::max(CHAT_IMAGE_BODY_LIMIT)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_directories_first_and_hides_sensitive_and_build_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("zeta")).unwrap();
        fs::create_dir_all(root.join("node_modules")).unwrap();
        fs::write(root.join("alpha.txt"), "a").unwrap();
        fs::write(root.join("Beta.txt"), "b").unwrap();
        fs::write(root.join(".env"), "SECRET=1").unwrap();
        let listing = list_entries(root);
        let rows = listing["entries"].as_array().unwrap();
        let names: Vec<&str> = rows
            .iter()
            .map(|row| row["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["zeta", "alpha.txt", "Beta.txt"]);
    }

    #[test]
    fn previews_use_requested_alias_extension_and_git_branch_reads_head() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".git/refs/heads")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/feature/demo\n").unwrap();
        assert_eq!(git_branch(root), "feature/demo");
        fs::write(root.join(".git/HEAD"), "deadbeef\n").unwrap();
        assert_eq!(git_branch(root), "");

        let target = root.join("cache-blob");
        assert_eq!(preview_ext("/tmp/report.html", &target), ".html");
        assert_eq!(preview_ext("/tmp/latest", &root.join("notes.md")), ".md");
    }

    #[test]
    fn data_url_decoding_and_image_extension_detection() {
        let encoded = BASE64.encode(b"\x89PNG\r\n\x1a\nrest");
        let (data, mime) = decode_data_url(&format!("data:image/png;base64,{encoded}")).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(chat_image_extension(&data), Some(".png"));
        assert!(decode_data_url("data:image/png,raw").is_err());
        assert!(decode_data_url("not-a-url").is_err());
        assert_eq!(sanitize_stem(Some("../My Photo.png")), "My_Photo");
        assert_eq!(sanitize_stem(Some("...")), "pasted-image");
    }

    #[test]
    fn default_cwd_reads_profile_terminal_cwd_with_placeholders_falling_back() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let work = dir.path().join("work");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::write(
            profile.join("config.yaml"),
            format!("terminal:\n  cwd: {}\n", work.join(".").display()),
        )
        .unwrap();
        let cwd = default_cwd(&profile);
        assert_eq!(cwd, work.canonicalize().unwrap());
        fs::write(profile.join("config.yaml"), "terminal:\n  cwd: auto\n").unwrap();
        assert_eq!(
            default_cwd(&profile),
            home_dir().canonicalize().unwrap_or_else(|_| home_dir())
        );
    }
}

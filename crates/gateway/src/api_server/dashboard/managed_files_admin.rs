//! Managed-root files browser, browser file tickets and remote media proxy
//! (`/api/files*`, `/api/media/proxy`).
//!
//! Bounded host-local port of the managed-files half of upstream
//! `hermes_cli/web_routers/files.py` / `hermes_cli/web_server_files.py` and
//! `hermes_cli/web_server_file_tickets.py`: configurable managed root (`HERMES_DASHBOARD_FILES_ROOT`
//! or an injectable test override), canonical containment, sensitive-path denial, base64/multipart
//! uploads (100 MiB cap), mkdir/delete, Range-aware inline media streaming and attachment downloads,
//! path/query-bound in-memory download/stream tickets admitted by the dashboard gate, and the
//! allowlisted CDN image proxy with an injectable fetch seam. No SSH workspace, Docker sandbox
//! translation or live-SQLite serving is embedded.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::uploads_admin::{boundary_from_content_type, parse_multipart_parts};
use super::{DashboardState, fs_safety, json_error, scope};
use hermes_sqlite::{SessionTargetLookup, lookup_session_target};

const MANAGED_FILE_MAX_BYTES: u64 = 100 * 1024 * 1024;
const MEDIA_MAX_BYTES: u64 = 25 * 1024 * 1024;
const MANAGED_UPLOAD_BODY_LIMIT: usize = (MANAGED_FILE_MAX_BYTES as usize) * 4 / 3 + 1024 * 1024;
const MANAGED_STREAM_BODY_LIMIT: usize = (MANAGED_FILE_MAX_BYTES as usize) + 1024 * 1024;
const MEDIA_PROXY_TIMEOUT: Duration = Duration::from_secs(20);
const MEDIA_PROXY_MAX_REDIRECTS: usize = 3;
const MEDIA_PROXY_ALLOWED_HOSTS: [&str; 5] = [
    "fal.media",
    "fal.run",
    "v3.fal.media",
    "storage.googleapis.com",
    "*.fal.media",
];
const STREAMABLE_MEDIA_EXTENSIONS_TYPED: [&str; 11] = [
    ".avi", ".flac", ".m4a", ".mkv", ".mov", ".mp3", ".mp4", ".ogg", ".opus", ".wav", ".webm",
];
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
const MIME_TYPES: [(&str, &str); 24] = [
    (".avi", "video/x-msvideo"),
    (".bmp", "image/bmp"),
    (".flac", "audio/flac"),
    (".gif", "image/gif"),
    (".jpeg", "image/jpeg"),
    (".jpg", "image/jpeg"),
    (".json", "application/json"),
    (".m4a", "audio/mp4"),
    (".mkv", "video/x-matroska"),
    (".mov", "video/quicktime"),
    (".mp3", "audio/mpeg"),
    (".mp4", "video/mp4"),
    (".ogg", "audio/ogg"),
    (".opus", "audio/ogg; codecs=opus"),
    (".pdf", "application/pdf"),
    (".png", "image/png"),
    (".svg", "image/svg+xml"),
    (".txt", "text/plain"),
    (".wav", "audio/wav"),
    (".webm", "video/webm"),
    (".webp", "image/webp"),
    (".xml", "application/xml"),
    (".yaml", "application/yaml"),
    (".yml", "application/yaml"),
];

const DOWNLOAD_TTL: Duration = Duration::from_secs(60);
const DOWNLOAD_MAX_REDEMPTIONS: u32 = 3;
const STREAM_TTL: Duration = Duration::from_secs(60 * 60);
const MAX_FILE_TICKETS: usize = 1024;
const DOWNLOAD_ROUTE: &str = "/api/fs/download";
const STREAM_ROUTE: &str = "/api/files/stream";

/// One in-memory path/query-bound browser file ticket.
#[derive(Clone, Debug)]
pub(super) struct FileTicket {
    route_path: String,
    query: Vec<(String, String)>,
    expires_at: Instant,
    uses_left: Option<u32>,
    homes: Vec<PathBuf>,
}

/// Result of one media-proxy fetch hop.
#[derive(Clone, Debug)]
pub(super) struct MediaFetchResponse {
    pub status: u16,
    pub content_type: String,
    pub location: Option<String>,
    pub body: Vec<u8>,
}

/// Injectable HTTP fetch seam for `/api/media/proxy` (tests inject deterministic responses).
pub(super) trait MediaProxyFetcher: Send + Sync {
    fn get(&self, url: &str) -> Result<MediaFetchResponse, String>;
}

pub(super) struct ReqwestMediaProxyFetcher;

impl MediaProxyFetcher for ReqwestMediaProxyFetcher {
    fn get(&self, url: &str) -> Result<MediaFetchResponse, String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(MEDIA_PROXY_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.to_string())?;
        let response = client.get(url).send().map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response
            .bytes()
            .map_err(|error| error.to_string())?
            .to_vec();
        Ok(MediaFetchResponse {
            status,
            content_type,
            location,
            body,
        })
    }
}

pub(super) fn default_media_proxy_fetcher() -> std::sync::Arc<dyn MediaProxyFetcher> {
    std::sync::Arc::new(ReqwestMediaProxyFetcher)
}

#[derive(Clone, Debug)]
struct ManagedPolicy {
    default_path: PathBuf,
    locked_root: Option<PathBuf>,
    can_change_path: bool,
}

impl ManagedPolicy {
    fn meta(&self) -> Map<String, Value> {
        let locked = self
            .locked_root
            .as_ref()
            .map(|root| Value::String(root.display().to_string()))
            .unwrap_or(Value::Null);
        let mut meta = Map::new();
        meta.insert("root".to_owned(), locked.clone());
        meta.insert("locked_root".to_owned(), locked);
        meta.insert(
            "can_change_path".to_owned(),
            Value::Bool(self.can_change_path),
        );
        meta
    }
}

fn expand_home(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn lexical_absolute(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_allow_missing(path: &Path) -> Result<PathBuf, String> {
    if let Ok(resolved) = fs::canonicalize(path) {
        return Ok(resolved);
    }
    let mut suffix = Vec::new();
    let mut cursor = path;
    loop {
        if cursor.exists() {
            break;
        }
        let Some(name) = cursor.file_name() else {
            return Ok(lexical_absolute(path));
        };
        suffix.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            return Ok(lexical_absolute(path));
        };
        cursor = parent;
    }
    let mut base = fs::canonicalize(cursor).map_err(|_| "Invalid path".to_owned())?;
    for name in suffix.into_iter().rev() {
        base.push(name);
    }
    Ok(base)
}

fn ensure_managed_root(raw: &Path, create_root: bool) -> Result<PathBuf, Response> {
    if create_root && let Err(error) = fs::create_dir_all(raw) {
        return Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Managed files root is unavailable: {error}"),
        ));
    }
    let resolved = if raw.exists() {
        fs::canonicalize(raw).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Managed files root is unavailable: {error}"),
            )
        })?
    } else {
        canonicalize_allow_missing(raw).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Managed files root is unavailable: {error}"),
            )
        })?
    };
    if resolved.exists() && !resolved.is_dir() {
        return Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Managed files root is not a directory",
        ));
    }
    Ok(resolved)
}

fn managed_policy(state: &GatewayState, create_root: bool) -> Result<ManagedPolicy, Response> {
    let forced = state.dashboard.managed_files_root_override().or_else(|| {
        std::env::var("HERMES_DASHBOARD_FILES_ROOT")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    });
    if let Some(raw) = forced {
        let root = ensure_managed_root(&raw, create_root)?;
        return Ok(ManagedPolicy {
            default_path: root.clone(),
            locked_root: Some(root),
            can_change_path: false,
        });
    }
    if scope::state_root(&state.profile_root) == Path::new("/opt/data")
        || state.profile_root == Path::new("/opt/data")
    {
        let root = ensure_managed_root(Path::new("/opt/data"), create_root)?;
        return Ok(ManagedPolicy {
            default_path: root.clone(),
            locked_root: Some(root),
            can_change_path: false,
        });
    }
    let home = home_dir();
    let canonical = fs::canonicalize(&home).unwrap_or_else(|_| lexical_absolute(&home));
    Ok(ManagedPolicy {
        default_path: canonical,
        locked_root: None,
        can_change_path: true,
    })
}

fn resolve_managed_path(
    state: &GatewayState,
    raw: Option<&str>,
    for_write: bool,
    create_root: bool,
) -> Result<(ManagedPolicy, PathBuf, String), Response> {
    let policy = managed_policy(state, create_root)?;
    let text = raw.unwrap_or("").trim().to_owned();
    if text.contains('\0') {
        return Err(json_error(StatusCode::BAD_REQUEST, "Invalid path"));
    }
    let locked = policy.locked_root.as_deref();
    let candidate = if locked.is_some() && (text.is_empty() || text == "." || text == "/") {
        locked.map(Path::to_path_buf).unwrap_or_default()
    } else if text.is_empty() {
        policy.default_path.clone()
    } else {
        let expanded = expand_home(&text);
        if let Some(root) = locked
            && !expanded.is_absolute()
        {
            if expanded
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "Path cannot contain '..'",
                ));
            }
            root.join(expanded)
        } else if !expanded.is_absolute() {
            return Err(json_error(StatusCode::BAD_REQUEST, "Path must be absolute"));
        } else {
            expanded
        }
    };
    if candidate
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Path cannot contain '..'",
        ));
    }
    let resolved = if for_write && !candidate.exists() {
        let parent = candidate
            .parent()
            .ok_or_else(|| json_error(StatusCode::BAD_REQUEST, "Invalid path"))?;
        let resolved_parent = canonicalize_allow_missing(parent)
            .map_err(|error| json_error(StatusCode::BAD_REQUEST, error))?;
        match candidate.file_name() {
            Some(name) => resolved_parent.join(name),
            None => resolved_parent,
        }
    } else {
        match fs::canonicalize(&candidate) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(json_error(StatusCode::NOT_FOUND, "Path not found"));
            }
            Err(_) => return Err(json_error(StatusCode::BAD_REQUEST, "Invalid path")),
        }
    };
    if let Some(root) = locked
        && resolved != root
        && !resolved.starts_with(root)
    {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Path outside managed files root",
        ));
    }
    let display = resolved.display().to_string();
    Ok((policy, resolved, display))
}

fn is_managed_sensitive(path: &Path) -> bool {
    if fs_safety::is_sensitive_path(path) {
        return true;
    }
    let lowered_parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    if lowered_parts.iter().any(|part| part == "mcp-tokens") {
        return true;
    }
    if let Ok(real) = fs::canonicalize(path) {
        if fs_safety::is_sensitive_path(&real) {
            return true;
        }
        let real_parts: Vec<String> = real
            .components()
            .filter_map(|component| match component {
                Component::Normal(part) => Some(part.to_string_lossy().to_ascii_lowercase()),
                _ => None,
            })
            .collect();
        if real_parts.iter().any(|part| part == "mcp-tokens") {
            return true;
        }
    }
    false
}

fn decode_raw_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.to_ascii_lowercase().starts_with("file:")
        && let Ok(decoded) = fs_safety::file_url_path(trimmed)
    {
        return decoded;
    }
    trimmed.to_owned()
}

fn refuse_sensitive_write(target: &Path, requested: &str) -> Result<(), Response> {
    let raw = decode_raw_path(requested);
    let raw_path = PathBuf::from(&raw);
    if fs_safety::is_sensitive_path(&raw_path)
        || fs_safety::is_sensitive_path(target)
        || target
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(fs_safety::is_sensitive_filename)
        || target.parent().is_some_and(fs_safety::is_sensitive_path)
        || is_managed_sensitive(target)
    {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Writing sensitive files is not allowed",
        ));
    }
    Ok(())
}

fn extension_lower(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
        .unwrap_or_default()
}

fn mime_for_target(target: &Path) -> &'static str {
    let ext = extension_lower(target);
    MIME_TYPES
        .iter()
        .find(|(suffix, _)| *suffix == ext)
        .map(|(_, mime)| *mime)
        .unwrap_or("application/octet-stream")
}

fn media_mime(ext: &str) -> Option<&'static str> {
    MEDIA_CONTENT_TYPES
        .iter()
        .find(|(suffix, _)| *suffix == ext)
        .map(|(_, mime)| *mime)
}

fn is_streamable_media(target: &Path) -> bool {
    let ext = extension_lower(target);
    STREAMABLE_MEDIA_EXTENSIONS_TYPED.contains(&ext.as_str())
}

fn mtime_secs(metadata: &fs::Metadata) -> Option<f64> {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs_f64())
}

fn managed_entry(
    policy: &ManagedPolicy,
    target: &Path,
    skip_missing: bool,
) -> Result<Option<Value>, Response> {
    let symlink_metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if skip_missing {
                return Ok(None);
            }
            return Err(json_error(StatusCode::NOT_FOUND, "Path not found"));
        }
        Err(error) => {
            return Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not stat path: {error}"),
            ));
        }
    };
    if symlink_metadata
        .as_ref()
        .is_some_and(|metadata| metadata.file_type().is_symlink())
    {
        match fs::canonicalize(target) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(root) = policy.locked_root.as_deref() {
                    let parent = target.parent().unwrap_or(target);
                    let placeholder = fs::canonicalize(parent)
                        .map(|parent| parent.join(target.file_name().unwrap_or_default()))
                        .unwrap_or_else(|_| target.to_path_buf());
                    if !placeholder.starts_with(root) {
                        return Err(json_error(
                            StatusCode::FORBIDDEN,
                            "Path outside managed files root",
                        ));
                    }
                }
                return Ok(Some(json!({
                    "name": target
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(""),
                    "path": target.display().to_string(),
                    "is_directory": false,
                    "broken_link": true,
                    "size": null,
                    "mtime": null,
                    "mime_type": null,
                })));
            }
            Err(error) => {
                return Err(json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not stat path: {error}"),
                ));
            }
        }
    }
    let resolved = match fs::canonicalize(target) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if skip_missing {
                return Ok(None);
            }
            return Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not stat path: {error}"),
            ));
        }
        Err(error) => {
            return Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not stat path: {error}"),
            ));
        }
    };
    if let Some(root) = policy.locked_root.as_deref()
        && resolved != root
        && !resolved.starts_with(root)
    {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Path outside managed files root",
        ));
    }
    let metadata = match fs::metadata(&resolved) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && skip_missing => {
            return Ok(None);
        }
        Err(error) => {
            return Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not stat path: {error}"),
            ));
        }
    };
    let is_dir = metadata.is_dir();
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            resolved
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("")
                .to_owned()
        });
    Ok(Some(json!({
        "name": name,
        "path": resolved.display().to_string(),
        "is_directory": is_dir,
        "size": if is_dir { Value::Null } else { json!(metadata.len()) },
        "mtime": mtime_secs(&metadata),
        "mime_type": if is_dir { Value::Null } else { json!(mime_for_target(&resolved)) },
    })))
}

fn add_meta(object: &mut Map<String, Value>, policy: &ManagedPolicy) {
    for (key, value) in policy.meta() {
        object.insert(key, value);
    }
}

fn managed_readable(
    state: &GatewayState,
    raw: &str,
    create_root: bool,
) -> Result<(ManagedPolicy, PathBuf, String, &'static str), Response> {
    let (policy, target, display) = resolve_managed_path(state, Some(raw), false, create_root)?;
    let metadata = match fs::metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(json_error(StatusCode::NOT_FOUND, "File not found"));
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(json_error(StatusCode::FORBIDDEN, "File is not readable"));
        }
        Err(error) => return Err(json_error(StatusCode::BAD_REQUEST, error.to_string())),
    };
    if metadata.is_dir() {
        return Err(json_error(StatusCode::BAD_REQUEST, "Path is not a file"));
    }
    if !metadata.is_file() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Only regular files can be read",
        ));
    }
    if is_managed_sensitive(&target) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Access to sensitive files is not allowed",
        ));
    }
    let mime = mime_for_target(&target);
    Ok((policy, target, display, mime))
}

fn json_object(body: &[u8]) -> Result<Map<String, Value>, Response> {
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
    if data.len() as u64 > MANAGED_FILE_MAX_BYTES {
        return Err(json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "File is too large",
        ));
    }
    Ok((data, mime))
}

fn write_bytes_atomic(target: &Path, data: &[u8]) -> Result<(), Response> {
    let Some(parent) = target.parent() else {
        return Err(json_error(StatusCode::BAD_REQUEST, "Invalid path"));
    };
    if let Err(error) = fs::create_dir_all(parent) {
        return Err(if error.kind() == std::io::ErrorKind::PermissionDenied {
            json_error(StatusCode::FORBIDDEN, "File is not writable")
        } else {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not write file: {error}"),
            )
        });
    }
    #[cfg(unix)]
    let existing_mode = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(target)
            .ok()
            .map(|metadata| metadata.permissions().mode() & 0o777)
    };
    let mut staged = match tempfile::NamedTempFile::new_in(parent) {
        Ok(staged) => staged,
        Err(error) => {
            return Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not write file: {error}"),
            ));
        }
    };
    if let Err(error) = staged.write_all(data).and_then(|_| staged.flush()) {
        return Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not write file: {error}"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = existing_mode.unwrap_or(0o644);
        let _ = staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode));
    }
    if let Err(error) = staged.persist(target) {
        return Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not write file: {}", error.error),
        ));
    }
    Ok(())
}

fn write_result(policy: &ManagedPolicy, target: &Path, display: &str) -> Result<Value, Response> {
    let entry = managed_entry(policy, target, false)?.ok_or_else(|| {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not stat path: File not found",
        )
    })?;
    let mut object = Map::new();
    object.insert("ok".to_owned(), Value::Bool(true));
    object.insert("entry".to_owned(), entry);
    object.insert("path".to_owned(), Value::String(display.to_owned()));
    add_meta(&mut object, policy);
    Ok(Value::Object(object))
}

fn encoded_content_disposition(kind: &str, filename: &str) -> String {
    let mut encoded = String::new();
    for byte in filename.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(*byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("{kind}; filename*=UTF-8''{encoded}")
}

/// `Range: bytes=start-end` (single range; `bytes=start-` and `bytes=-suffix` supported).
fn parse_range(header_value: Option<&str>, len: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(raw) = header_value else {
        return Ok(None);
    };
    let raw = raw.trim();
    let Some(spec) = raw.strip_prefix("bytes=") else {
        return Ok(None);
    };
    if spec.contains(',') {
        return Err(());
    }
    let (start_raw, end_raw) = spec.split_once('-').ok_or(())?;
    let start_raw = start_raw.trim();
    let end_raw = end_raw.trim();
    if start_raw.is_empty() {
        let suffix: u64 = end_raw.parse().map_err(|_| ())?;
        if suffix == 0 || len == 0 {
            return Err(());
        }
        let start = len.saturating_sub(suffix);
        return Ok(Some((start, len - 1)));
    }
    let start: u64 = start_raw.parse().map_err(|_| ())?;
    if start >= len {
        return Err(());
    }
    let end = if end_raw.is_empty() {
        len - 1
    } else {
        let requested: u64 = end_raw.parse().map_err(|_| ())?;
        if requested < start {
            return Err(());
        }
        requested.min(len - 1)
    };
    Ok(Some((start, end)))
}

fn read_range(target: &Path, start: u64, end: u64) -> std::io::Result<Vec<u8>> {
    let mut file = fs::File::open(target)?;
    file.seek(SeekFrom::Start(start))?;
    let mut data = vec![0u8; (end - start + 1) as usize];
    file.read_exact(&mut data)?;
    Ok(data)
}

fn file_response(
    target: &Path,
    mime: &str,
    disposition: &str,
    head: bool,
    range: Option<&str>,
    nosniff: bool,
) -> Response {
    let metadata = match fs::metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return json_error(StatusCode::NOT_FOUND, "File not found");
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return json_error(StatusCode::FORBIDDEN, "File is not readable");
        }
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    let len = metadata.len();
    let parsed = match parse_range(range, len) {
        Ok(parsed) => parsed,
        Err(()) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            if let Ok(value) = HeaderValue::from_str(&format!("bytes */{len}")) {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            return response;
        }
    };
    let (status, body, content_length, content_range) = match parsed {
        Some((start, end)) => {
            let data = if head {
                Vec::new()
            } else {
                match read_range(target, start, end) {
                    Ok(data) => data,
                    Err(_) => {
                        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "File read failed");
                    }
                }
            };
            (
                StatusCode::PARTIAL_CONTENT,
                data,
                end - start + 1,
                Some(format!("bytes {start}-{end}/{len}")),
            )
        }
        None => {
            let data = if head {
                Vec::new()
            } else {
                match fs::read(target) {
                    Ok(data) => data,
                    Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                        return json_error(StatusCode::FORBIDDEN, "File is not readable");
                    }
                    Err(error) => {
                        return json_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("File read failed: {error}"),
                        );
                    }
                }
            };
            (StatusCode::OK, data, len, None)
        }
    };
    let filename = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download");
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(mime) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    if let Ok(value) = HeaderValue::from_str(&encoded_content_disposition(disposition, filename)) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(content_length));
    if let Some(range) = content_range
        && let Ok(value) = HeaderValue::from_str(&range)
    {
        headers.insert(header::CONTENT_RANGE, value);
    }
    if nosniff {
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
    }
    response
}

/// `GET /api/files?path=` — list one directory of the managed files root.
pub(super) async fn list_managed_files(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let raw = query.get("path").cloned();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let (policy, target, display) = resolve_managed_path(&state, raw.as_deref(), false, true)?;
        let metadata = match fs::metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(json_error(StatusCode::NOT_FOUND, "Path not found"));
            }
            Err(error) => {
                return Err(json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not stat path: {error}"),
                ));
            }
        };
        if !metadata.is_dir() {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "Path is not a directory",
            ));
        }
        let read = fs::read_dir(&target).map_err(|error| {
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                json_error(StatusCode::FORBIDDEN, "Directory is not readable")
            } else {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not read directory: {error}"),
                )
            }
        })?;
        let mut entries = Vec::new();
        for entry in read {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            let path = entry.path();
            if is_managed_sensitive(&path) {
                continue;
            }
            if let Ok(canonical) = fs::canonicalize(&path)
                && is_managed_sensitive(&canonical)
            {
                continue;
            }
            if let Some(metadata) = managed_entry(&policy, &path, true)? {
                entries.push(metadata);
            }
        }
        entries.sort_by(|left, right| {
            let left_dir = left["is_directory"].as_bool().unwrap_or(false);
            let right_dir = right["is_directory"].as_bool().unwrap_or(false);
            let left_name = left["name"].as_str().unwrap_or_default();
            let right_name = right["name"].as_str().unwrap_or_default();
            (!left_dir)
                .cmp(&(!right_dir))
                .then_with(|| left_name.to_lowercase().cmp(&right_name.to_lowercase()))
                .then_with(|| left_name.cmp(right_name))
        });
        let parent = if target.parent() == Some(target.as_path())
            || policy
                .locked_root
                .as_ref()
                .is_some_and(|root| root == &target)
        {
            Value::Null
        } else {
            target
                .parent()
                .map(|parent| Value::String(parent.display().to_string()))
                .unwrap_or(Value::Null)
        };
        let mut object = Map::new();
        object.insert("path".to_owned(), Value::String(display));
        object.insert("parent".to_owned(), parent);
        object.insert("entries".to_owned(), Value::Array(entries));
        add_meta(&mut object, &policy);
        Ok(Value::Object(object))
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

/// `GET /api/files/read?path=` — base64 data URL for one managed file.
pub(super) async fn read_managed_file(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(raw) = query.get("path").cloned() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Missing required query parameter 'path'",
        );
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let (policy, target, display, mime) = managed_readable(&state, &raw, true)?;
        let metadata = fs::metadata(&target).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not stat file: {error}"),
            )
        })?;
        let size = metadata.len();
        if size > MANAGED_FILE_MAX_BYTES {
            return Err(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "File is too large",
            ));
        }
        let data = fs::read(&target).map_err(|error| {
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                json_error(StatusCode::FORBIDDEN, "File is not readable")
            } else {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not read file: {error}"),
                )
            }
        })?;
        let mut object = Map::new();
        object.insert(
            "name".to_owned(),
            Value::String(
                target
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
                    .to_owned(),
            ),
        );
        object.insert("path".to_owned(), Value::String(display));
        object.insert("size".to_owned(), json!(size));
        object.insert("mime_type".to_owned(), Value::String(mime.to_owned()));
        object.insert(
            "data_url".to_owned(),
            Value::String(format!("data:{mime};base64,{}", BASE64.encode(data))),
        );
        add_meta(&mut object, &policy);
        Ok(Value::Object(object))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file"),
    }
}

/// `GET /api/files/download?path=` — attachment download (inline media subresource + Range).
pub(super) async fn download_managed_file(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    method: Method,
) -> Response {
    let Some(raw) = query.get("path").cloned() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Missing required query parameter 'path'",
        );
    };
    let fetch_destination = headers
        .get("sec-fetch-dest")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let media_only = matches!(fetch_destination.as_str(), "audio" | "video");
    let range_header = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let head = method == Method::HEAD;
    let result =
        tokio::task::spawn_blocking(move || -> Result<(PathBuf, &'static str), Response> {
            let (_policy, target, _display, mime) = managed_readable(&state, &raw, true)?;
            if media_only && !is_streamable_media(&target) {
                return Err(json_error(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "Unsupported media type",
                ));
            }
            if !media_only {
                let metadata = fs::metadata(&target).map_err(|error| {
                    json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Could not stat file: {error}"),
                    )
                })?;
                if metadata.len() > MANAGED_FILE_MAX_BYTES {
                    return Err(json_error(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "File is too large",
                    ));
                }
            }
            Ok((target, mime))
        })
        .await;
    let (target, mime) = match result {
        Ok(Ok(value)) => value,
        Ok(Err(response)) => return response,
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file"),
    };
    file_response(
        &target,
        mime,
        if media_only { "inline" } else { "attachment" },
        head,
        range_header.as_deref(),
        media_only,
    )
}

fn validate_session_query(
    state: &GatewayState,
    query: &HashMap<String, String>,
) -> Result<(), Response> {
    if let Some(profile) = query.get("profile") {
        scope::resolve_query(
            state,
            &HashMap::from([("profile".to_owned(), profile.clone())]),
            true,
        )?;
    }
    if let Some(session_id) = query.get("session_id") {
        let scope = scope::resolve_query(state, query, true)?;
        if session_id.trim().is_empty() {
            return Err(json_error(StatusCode::NOT_FOUND, "Session not found"));
        }
        match lookup_session_target(&scope.root, session_id) {
            Ok(SessionTargetLookup::Resolved(_)) => {}
            _ => return Err(json_error(StatusCode::NOT_FOUND, "Session not found")),
        }
    }
    Ok(())
}

/// `GET`/`HEAD /api/files/stream?path=` — Range-aware inline audio/video stream.
pub(super) async fn stream_managed_file(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    method: Method,
) -> Response {
    if let Err(response) = validate_session_query(&state, &query) {
        return response;
    }
    let Some(raw) = query.get("path").cloned() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Missing required query parameter 'path'",
        );
    };
    let range_header = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let head = method == Method::HEAD;
    let result =
        tokio::task::spawn_blocking(move || -> Result<(PathBuf, &'static str), Response> {
            let (_policy, target, _display, mime) = managed_readable(&state, &raw, true)?;
            if !is_streamable_media(&target) {
                return Err(json_error(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "Unsupported media type",
                ));
            }
            Ok((target, mime))
        })
        .await;
    let (target, mime) = match result {
        Ok(Ok(value)) => value,
        Ok(Err(response)) => return response,
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file"),
    };
    file_response(&target, mime, "inline", head, range_header.as_deref(), true)
}

/// `POST /api/files/upload` — JSON data-URL upload.
pub(super) async fn upload_managed_file(
    State(state): State<GatewayState>,
    body: Bytes,
) -> Response {
    let payload = match json_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(raw_path) = payload.get("path").and_then(Value::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "path is required");
    };
    let Some(data_url) = payload.get("data_url").and_then(Value::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "data_url is required");
    };
    let overwrite = match payload.get("overwrite") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "overwrite must be a boolean"),
    };
    let (data, _mime) = match decode_data_url(data_url) {
        Ok(decoded) => decoded,
        Err(response) => return response,
    };
    let raw_path = raw_path.to_owned();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let (policy, target, display) = resolve_managed_path(&state, Some(&raw_path), true, true)?;
        refuse_sensitive_write(&target, &raw_path)?;
        if target.exists() && target.is_dir() {
            return Err(json_error(
                StatusCode::CONFLICT,
                "A directory already exists at that path",
            ));
        }
        if target.exists() && !overwrite {
            return Err(json_error(StatusCode::CONFLICT, "File already exists"));
        }
        write_bytes_atomic(&target, &data)?;
        write_result(&policy, &target, &display)
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to write file"),
    }
}

fn parse_bool_form(raw: &str, default: bool) -> Result<bool, Response> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(default),
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(json_error(
            StatusCode::BAD_REQUEST,
            "overwrite must be a boolean",
        )),
    }
}

/// `POST /api/files/upload-stream` — multipart `file` + `path` (+ optional `overwrite`).
pub(super) async fn upload_managed_file_stream(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !content_type
        .trim()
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
    let parts = match parse_multipart_parts(&body, &boundary) {
        Ok(parts) => parts,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error),
    };
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut raw_path: Option<String> = None;
    let mut overwrite = true;
    for part in parts {
        match part.name.as_str() {
            "file" => file_bytes = Some(part.content),
            "path" => {
                raw_path = Some(String::from_utf8_lossy(&part.content).trim().to_owned());
            }
            "overwrite" => {
                let text = String::from_utf8_lossy(&part.content).into_owned();
                overwrite = match parse_bool_form(&text, true) {
                    Ok(value) => value,
                    Err(response) => return response,
                };
            }
            _ => {}
        }
    }
    let Some(data) = file_bytes else {
        return json_error(StatusCode::BAD_REQUEST, "file is required");
    };
    let Some(raw_path) = raw_path.filter(|path| !path.is_empty()) else {
        return json_error(StatusCode::BAD_REQUEST, "path is required");
    };
    if data.len() as u64 > MANAGED_FILE_MAX_BYTES {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "File is too large");
    }
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let (policy, target, display) = resolve_managed_path(&state, Some(&raw_path), true, true)?;
        refuse_sensitive_write(&target, &raw_path)?;
        if target.exists() && target.is_dir() {
            return Err(json_error(
                StatusCode::CONFLICT,
                "A directory already exists at that path",
            ));
        }
        if target.exists() && !overwrite {
            return Err(json_error(StatusCode::CONFLICT, "File already exists"));
        }
        write_bytes_atomic(&target, &data)?;
        write_result(&policy, &target, &display)
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to write file"),
    }
}

/// `POST /api/files/mkdir` — create one directory.
pub(super) async fn create_managed_directory(
    State(state): State<GatewayState>,
    body: Bytes,
) -> Response {
    let payload = match json_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(raw_path) = payload.get("path").and_then(Value::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "path is required");
    };
    let raw_path = raw_path.to_owned();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let (policy, target, display) = resolve_managed_path(&state, Some(&raw_path), true, true)?;
        refuse_sensitive_write(&target, &raw_path)?;
        if target.exists() && !target.is_dir() {
            return Err(json_error(
                StatusCode::CONFLICT,
                "A file already exists at that path",
            ));
        }
        if let Err(error) = fs::create_dir_all(&target) {
            return Err(if error.kind() == std::io::ErrorKind::PermissionDenied {
                json_error(StatusCode::FORBIDDEN, "Directory is not writable")
            } else {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not create directory: {error}"),
                )
            });
        }
        write_result(&policy, &target, &display)
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create directory",
        ),
    }
}

/// `DELETE /api/files` — delete one managed file/directory (JSON body `{path, recursive}`).
pub(super) async fn delete_managed_file(
    State(state): State<GatewayState>,
    body: Bytes,
) -> Response {
    let payload = match json_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(raw_path) = payload.get("path").and_then(Value::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "path is required");
    };
    let recursive = match payload.get("recursive") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "recursive must be a boolean"),
    };
    let raw_path = raw_path.to_owned();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let (policy, target, display) = resolve_managed_path(&state, Some(&raw_path), false, true)?;
        refuse_sensitive_write(&target, &raw_path)?;
        if policy
            .locked_root
            .as_ref()
            .is_some_and(|root| root == &target)
        {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "Cannot delete the managed files root",
            ));
        }
        if target.parent().is_none() {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "Cannot delete the filesystem root",
            ));
        }
        if !target.exists() {
            return Err(json_error(StatusCode::NOT_FOUND, "Path not found"));
        }
        if target.is_dir() {
            if recursive {
                if let Err(error) = fs::remove_dir_all(&target) {
                    return Err(json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Could not delete path: {error}"),
                    ));
                }
            } else if let Err(error) = fs::remove_dir(&target) {
                return Err(json_error(
                    StatusCode::CONFLICT,
                    format!("Could not delete path: {error}"),
                ));
            }
        } else if let Err(error) = fs::remove_file(&target) {
            return Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not delete path: {error}"),
            ));
        }
        let mut object = Map::new();
        object.insert("ok".to_owned(), Value::Bool(true));
        object.insert("path".to_owned(), Value::String(display));
        add_meta(&mut object, &policy);
        Ok(Value::Object(object))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to delete path"),
    }
}

fn decode_query_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&raw[index + 1..index + 3], 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        if bytes[index] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[index]);
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_pairs(query: Option<&str>) -> Vec<(String, String)> {
    query
        .unwrap_or("")
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (decode_query_component(key), decode_query_component(value)),
            None => (decode_query_component(pair), String::new()),
        })
        .collect()
}

/// Validate and spend one `?ticket=` for a ticketed GET/HEAD file request.
pub(super) fn redeem_file_ticket(state: &DashboardState, method: &Method, uri: &Uri) -> bool {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return false;
    }
    let route_path = uri.path();
    if route_path != DOWNLOAD_ROUTE && route_path != STREAM_ROUTE {
        return false;
    }
    let pairs = query_pairs(uri.query());
    let mut ticket_value = None;
    let mut scope_query = Vec::new();
    for (key, value) in pairs {
        if key == "ticket" {
            if ticket_value.is_some() {
                return false;
            }
            ticket_value = Some(value);
        } else {
            scope_query.push((key, value));
        }
    }
    let Some(ticket) = ticket_value.filter(|value| !value.is_empty()) else {
        return false;
    };
    scope_query.sort();
    let now = Instant::now();
    let mut tickets = state
        .file_tickets()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(entry) = tickets.get_mut(&ticket) else {
        return false;
    };
    if entry.expires_at <= now
        || entry.route_path != route_path
        || entry.query != scope_query
        || entry.homes.iter().any(|home| !home.exists())
    {
        tickets.remove(&ticket);
        return false;
    }
    match entry.uses_left {
        None => true,
        Some(remaining) if remaining > 1 => {
            entry.uses_left = Some(remaining - 1);
            true
        }
        Some(_) => {
            tickets.remove(&ticket);
            true
        }
    }
}

/// `POST /api/files/ticket` — mint a path/query-bound download/stream ticket.
pub(super) async fn issue_file_ticket(State(state): State<GatewayState>, body: Bytes) -> Response {
    let payload = match json_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let route = match payload.get("route") {
        Some(Value::String(route)) => route.clone(),
        _ => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "route must be 'download' or 'stream'",
            );
        }
    };
    if route != "download" && route != "stream" {
        return json_error(
            StatusCode::BAD_REQUEST,
            "route must be 'download' or 'stream'",
        );
    }
    let Some(raw_path) = payload.get("path").and_then(Value::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "path is required");
    };
    let profile = match payload.get("profile") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.trim().is_empty() => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "profile must be a string"),
    };
    let session_id = match payload.get("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.trim().is_empty() => {
            return json_error(StatusCode::NOT_FOUND, "Session not found");
        }
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "session_id must be a string"),
    };
    let scope = match scope::resolve_requested(&state, profile.as_deref(), true) {
        Ok(scope) => scope,
        Err(error) => return json_error(error.status(), error.detail()),
    };
    if let Some(session_id) = session_id.as_deref() {
        match lookup_session_target(&scope.root, session_id) {
            Ok(SessionTargetLookup::Resolved(_)) => {}
            _ => return json_error(StatusCode::NOT_FOUND, "Session not found"),
        }
    }
    let raw_path = raw_path.to_owned();
    let route_for_check = route.clone();
    let closure_path = raw_path.clone();
    let closure_state = state.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Vec<PathBuf>, Response> {
        if route_for_check == "stream" {
            let _ = managed_readable(&closure_state, &closure_path, false)?;
        } else {
            let cwd = super::files_admin::default_cwd(&scope.root);
            let target = fs_safety::resolve_fs_path(&closure_path, &cwd)
                .map_err(|detail| json_error(StatusCode::BAD_REQUEST, detail))?;
            let target = fs::canonicalize(&target)
                .map_err(|_| json_error(StatusCode::NOT_FOUND, "File not found"))?;
            let metadata = fs::metadata(&target)
                .map_err(|_| json_error(StatusCode::NOT_FOUND, "File not found"))?;
            if metadata.is_dir() {
                return Err(json_error(StatusCode::BAD_REQUEST, "Path is not a file"));
            }
            if !metadata.is_file() {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "Only regular files can be read",
                ));
            }
            if is_managed_sensitive(&target) {
                return Err(json_error(
                    StatusCode::FORBIDDEN,
                    "Access to sensitive files is not allowed",
                ));
            }
        }
        let mut homes = vec![scope.root.clone()];
        if let Ok(resolved_root) = fs::canonicalize(&scope.root)
            && !homes.contains(&resolved_root)
        {
            homes.push(resolved_root);
        }
        Ok(homes)
    })
    .await;
    let homes = match result {
        Ok(Ok(homes)) => homes,
        Ok(Err(response)) => return response,
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to issue ticket"),
    };
    let mut scope_query = vec![("path".to_owned(), raw_path)];
    if let Some(profile) = profile {
        scope_query.push(("profile".to_owned(), profile));
    }
    if let Some(session_id) = session_id {
        scope_query.push(("session_id".to_owned(), session_id));
    }
    scope_query.sort();
    let ticket = super::random_secret();
    let download = route == "download";
    let entry = FileTicket {
        route_path: if download {
            DOWNLOAD_ROUTE
        } else {
            STREAM_ROUTE
        }
        .to_owned(),
        query: scope_query,
        expires_at: Instant::now() + if download { DOWNLOAD_TTL } else { STREAM_TTL },
        uses_left: download.then_some(DOWNLOAD_MAX_REDEMPTIONS),
        homes,
    };
    {
        let mut tickets = state
            .dashboard
            .file_tickets()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        tickets.retain(|_, value| value.expires_at > now);
        while tickets.len() >= MAX_FILE_TICKETS {
            let Some(first) = tickets.keys().next().cloned() else {
                break;
            };
            tickets.remove(&first);
        }
        tickets.insert(ticket.clone(), entry);
    }
    let mut response = Json(json!({"ticket": ticket})).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn media_proxy_host_allowed(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    MEDIA_PROXY_ALLOWED_HOSTS.iter().any(|allowed| {
        if let Some(suffix) = allowed.strip_prefix("*.") {
            host.as_str() == suffix || host.ends_with(&format!(".{suffix}"))
        } else {
            host == *allowed
        }
    })
}

fn proxy_media_sync(
    fetcher: std::sync::Arc<dyn MediaProxyFetcher>,
    raw_url: &str,
) -> Result<Value, (StatusCode, String)> {
    let url = raw_url.trim();
    let parsed = reqwest::Url::parse(url).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "A remote image URL is required".to_owned(),
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            "A remote image URL is required".to_owned(),
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err((
            StatusCode::BAD_REQUEST,
            "A remote image URL is required".to_owned(),
        ));
    };
    if !media_proxy_host_allowed(host) {
        return Err((StatusCode::FORBIDDEN, "Image host not allowed".to_owned()));
    }
    let path = parsed.path();
    let suffix = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()));
    if let Some(suffix) = suffix
        && media_mime(&suffix).is_none()
    {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Unsupported media type".to_owned(),
        ));
    }
    let mut current = parsed;
    let mut response = None;
    for hop in 0..=MEDIA_PROXY_MAX_REDIRECTS {
        let fetched = fetcher.get(current.as_str()).map_err(|error| {
            (
                StatusCode::BAD_GATEWAY,
                format!("Image fetch failed: {error}"),
            )
        })?;
        let redirect = matches!(fetched.status, 301 | 302 | 303 | 307 | 308);
        if !redirect || hop == MEDIA_PROXY_MAX_REDIRECTS {
            response = Some(fetched);
            break;
        }
        let Some(location) = fetched.location.as_deref() else {
            response = Some(fetched);
            break;
        };
        let next = current.join(location).map_err(|_| {
            (
                StatusCode::FORBIDDEN,
                "Image redirect host not allowed".to_owned(),
            )
        })?;
        if !matches!(next.scheme(), "http" | "https")
            || next
                .host_str()
                .is_none_or(|host| !media_proxy_host_allowed(host))
        {
            return Err((
                StatusCode::FORBIDDEN,
                "Image redirect host not allowed".to_owned(),
            ));
        }
        current = next;
    }
    let Some(response) = response else {
        return Err((
            StatusCode::BAD_GATEWAY,
            "Image fetch returned HTTP 0".to_owned(),
        ));
    };
    if response.status != 200 {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("Image fetch returned HTTP {}", response.status),
        ));
    }
    let content_type = response
        .content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !MEDIA_CONTENT_TYPES
        .iter()
        .any(|(_, mime)| *mime == content_type)
    {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Unsupported media type".to_owned(),
        ));
    }
    if response.body.len() as u64 > MEDIA_MAX_BYTES {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "File too large".to_owned()));
    }
    Ok(json!({
        "data_url": format!("data:{content_type};base64,{}", BASE64.encode(&response.body)),
    }))
}

/// `GET /api/media/proxy?url=` — allowlisted CDN image fetch as a data URL.
pub(super) async fn proxy_remote_media(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let raw_url = query.get("url").cloned().unwrap_or_default();
    let fetcher = state.dashboard.media_fetcher();
    let result = tokio::task::spawn_blocking(move || proxy_media_sync(fetcher, &raw_url)).await;
    match result {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to fetch remote image",
        ),
    }
}

/// Dashboard router fragment for managed files, file tickets and media proxying.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/media/proxy", get(proxy_remote_media))
        .route(
            "/api/files",
            get(list_managed_files).delete(delete_managed_file),
        )
        .route("/api/files/read", get(read_managed_file))
        .route("/api/files/download", get(download_managed_file))
        .route(
            "/api/files/stream",
            get(stream_managed_file).head(stream_managed_file),
        )
        .route(
            "/api/files/upload",
            post(upload_managed_file).layer(DefaultBodyLimit::max(MANAGED_UPLOAD_BODY_LIMIT)),
        )
        .route(
            "/api/files/upload-stream",
            post(upload_managed_file_stream)
                .layer(DefaultBodyLimit::max(MANAGED_STREAM_BODY_LIMIT)),
        )
        .route("/api/files/mkdir", post(create_managed_directory))
        .route("/api/files/ticket", post(issue_file_ticket))
}

//! Dashboard backup, transfer and checkpoint maintenance routes:
//!
//! * `POST /api/ops/backup`, `GET /api/ops/backup/download`, `GET /api/ops/backup/chunk` — create
//!   a bounded stored ZIP of the selected profile under `<profile>/backups/`, then serve/download
//!   slices only from that profile's backup directory (path confinement + strict containment);
//! * `POST /api/ops/transfer/chunk`, `POST /api/ops/transfer/restore` — bounded JSON base64 slice
//!   uploads with non-truncating idempotent appends, offset-gap/different-byte refusals, stale
//!   upload pruning, zip validation and an injectable restore seam (default reports 501; the
//!   port does not embed the CLI import pipeline);
//! * `POST /api/ops/checkpoints/prune` — bounded legacy checkpoint archive retention pass.
//!
//! Bounded port of upstream `hermes_cli/web_routers/{ops,transfer}.py` with dashboard auth/CSRF
//! and profile scoping preserved.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, scope, state_write_lock};

const CHUNK_MAX: i64 = 8 * 1024 * 1024;
const TRANSFER_MAX_BYTES: u64 = 32 * 1024 * 1024 * 1024;
const UPLOAD_PREFIX: &str = "transfer-upload-";
const UPLOAD_STALE_SECONDS: u64 = 3600;
const BACKUP_WALK_LIMIT: usize = 100_000;
const BACKUP_BYTES_LIMIT: u64 = 512 * 1024 * 1024;
const MAX_ARCHIVE_DOWNLOAD: u64 = 2 * 1024 * 1024 * 1024;

fn body_max() -> usize {
    (CHUNK_MAX as usize) * 4 / 3 + 4096
}

fn detail_value(status: StatusCode, detail: Value) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

fn resolve_root(
    state: &GatewayState,
    query: &HashMap<String, String>,
) -> Result<PathBuf, Response> {
    scope::resolve_query(state, query, true).map(|resolved| resolved.root)
}

fn backups_dir(root: &Path) -> PathBuf {
    root.join("backups")
}

fn absolute_lexical(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn expand_user(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

fn backup_dir_resolved(root: &Path) -> Result<PathBuf, Response> {
    let dir = backups_dir(root);
    let expanded = absolute_lexical(&dir);
    if dir.exists() {
        std::fs::canonicalize(&dir)
            .map_err(|_| json_error(StatusCode::BAD_REQUEST, "Invalid backup path"))
    } else {
        Ok(expanded)
    }
}

fn backup_path(root: &Path, archive: &str) -> Result<PathBuf, Response> {
    let raw = archive.trim();
    if raw.is_empty() || raw.contains('\0') {
        return Err(json_error(StatusCode::BAD_REQUEST, "Invalid backup path"));
    }
    let backup_dir = backup_dir_resolved(root)?;
    let candidate = expand_user(raw);
    let target = std::fs::canonicalize(&candidate).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => json_error(StatusCode::NOT_FOUND, "Backup not found"),
        _ => json_error(StatusCode::BAD_REQUEST, "Invalid backup path"),
    })?;
    if !target.starts_with(&backup_dir) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Backup is outside the dashboard backup directory",
        ));
    }
    let metadata = std::fs::symlink_metadata(&target)
        .map_err(|_| json_error(StatusCode::NOT_FOUND, "Backup not found"))?;
    if !metadata.file_type().is_file() {
        return Err(json_error(StatusCode::NOT_FOUND, "Backup not found"));
    }
    Ok(target)
}

fn query_i64(query: &HashMap<String, String>, key: &str, default: i64) -> Result<i64, Response> {
    match query
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        None => Ok(default),
        Some(raw) => raw
            .parse::<i64>()
            .map_err(|_| json_error(StatusCode::BAD_REQUEST, "offset/length out of range")),
    }
}

// ---- ZIP writer (stored entries, CRC-32) ---------------------------------

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn zip_store(entries: &[(String, Vec<u8>)]) -> Result<Vec<u8>, String> {
    let mut data: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    let mut count = 0u16;
    for (name, contents) in entries {
        if name.is_empty() || name.contains('\0') || count == u16::MAX {
            continue;
        }
        let name_bytes = name.as_bytes();
        let offset =
            u32::try_from(data.len()).map_err(|_| "backup archive is too large".to_owned())?;
        let size =
            u32::try_from(contents.len()).map_err(|_| "backup member is too large".to_owned())?;
        let crc = crc32(contents);
        data.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        data.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        data.extend_from_slice(&crc.to_le_bytes());
        data.extend_from_slice(&size.to_le_bytes());
        data.extend_from_slice(&size.to_le_bytes());
        data.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(name_bytes);
        data.extend_from_slice(contents);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
        count += 1;
    }
    let central_offset =
        u32::try_from(data.len()).map_err(|_| "backup archive is too large".to_owned())?;
    let central_size =
        u32::try_from(central.len()).map_err(|_| "backup archive is too large".to_owned())?;
    data.extend_from_slice(&central);
    data.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    data.extend_from_slice(&count.to_le_bytes());
    data.extend_from_slice(&count.to_le_bytes());
    data.extend_from_slice(&central_size.to_le_bytes());
    data.extend_from_slice(&central_offset.to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    Ok(data)
}

fn backup_excluded_dir(name: &str) -> bool {
    matches!(
        name,
        "backups"
            | "logs"
            | "cache"
            | "pending"
            | "tmp"
            | "temp"
            | "node_modules"
            | ".git"
            | "checkpoints"
    )
}

struct BackupCollector {
    entries: Vec<(String, Vec<u8>)>,
    total_bytes: u64,
    skipped: usize,
}

impl BackupCollector {
    fn walk(&mut self, directory: &Path, prefix: &str, depth: usize) {
        if depth > 32 || self.entries.len() >= BACKUP_WALK_LIMIT {
            return;
        }
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        let mut items: Vec<_> = entries.flatten().collect();
        items.sort_by_key(|entry| entry.file_name());
        for entry in items {
            if self.entries.len() >= BACKUP_WALK_LIMIT || self.total_bytes >= BACKUP_BYTES_LIMIT {
                self.skipped += 1;
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if metadata.is_dir() {
                if !backup_excluded_dir(&name) {
                    self.walk(&path, &rel, depth + 1);
                }
                continue;
            }
            if !metadata.file_type().is_file() {
                continue;
            }
            if metadata.len() > 64 * 1024 * 1024
                || self.total_bytes.saturating_add(metadata.len()) > BACKUP_BYTES_LIMIT
            {
                self.skipped += 1;
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            self.total_bytes = self.total_bytes.saturating_add(bytes.len() as u64);
            self.entries.push((rel, bytes));
        }
    }
}

fn random_hex(bytes: usize) -> String {
    let mut out = String::new();
    while out.len() < bytes * 2 {
        out.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    out.truncate(bytes * 2);
    out
}

fn timestamp_slug() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let timestamp =
        chrono::DateTime::from_timestamp(seconds as i64, 0).unwrap_or_else(chrono::Utc::now);
    timestamp.format("%Y-%m-%d-%H%M%S").to_string()
}

/// `POST /api/ops/backup`.
pub(super) async fn run_backup(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let root = match resolve_root(&state, &query) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let output = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(object)) => object
                .get("output")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            Ok(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
        }
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let dir = backups_dir(&root);
        std::fs::create_dir_all(&dir).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not create backup directory: {error}"),
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let archive_path = match output {
            None => dir.join(format!(
                "hermes-backup-{}-{}.zip",
                timestamp_slug(),
                random_hex(4)
            )),
            Some(raw) => {
                let candidate = expand_user(&raw);
                let resolved_dir =
                    std::fs::canonicalize(&dir).unwrap_or_else(|_| absolute_lexical(&dir));
                let absolute = if candidate.is_absolute() {
                    candidate
                } else {
                    dir.join(candidate)
                };
                let file_name = absolute
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned);
                let Some(file_name) = file_name else {
                    return Err(json_error(
                        StatusCode::BAD_REQUEST,
                        "Invalid backup output path",
                    ));
                };
                let target = resolved_dir.join(file_name);
                if !target.starts_with(&resolved_dir) {
                    return Err(json_error(
                        StatusCode::FORBIDDEN,
                        "Backup output must stay inside the dashboard backup directory",
                    ));
                }
                target
            }
        };
        let mut collector = BackupCollector {
            entries: Vec::new(),
            total_bytes: 0,
            skipped: 0,
        };
        collector.walk(&root, "", 0);
        let archive = zip_store(&collector.entries)
            .map_err(|message| json_error(StatusCode::INTERNAL_SERVER_ERROR, message))?;
        let mut temp = tempfile::NamedTempFile::new_in(&dir).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not stage backup archive: {error}"),
            )
        })?;
        temp.write_all(&archive)
            .and_then(|()| temp.as_file().sync_all())
            .map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not write backup archive: {error}"),
                )
            })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = temp
                .as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        temp.persist(&archive_path).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not publish backup archive: {}", error.error),
            )
        })?;
        Ok(json!({
            "ok": true,
            "name": "backup",
            "archive": archive_path.display().to_string(),
            "bytes": archive.len(),
            "files": collector.entries.len(),
            "skipped": collector.skipped,
            "completed": true,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create backup archive",
        ),
    }
}

/// `GET /api/ops/backup/download`.
pub(super) async fn download_backup(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let archive = query.get("archive").cloned().unwrap_or_default();
    let root = match resolve_root(&state, &query) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || -> Result<(String, Vec<u8>), Response> {
        let target = backup_path(&root, &archive)?;
        let metadata = std::fs::metadata(&target)
            .map_err(|_| json_error(StatusCode::NOT_FOUND, "Backup not found"))?;
        if metadata.len() > MAX_ARCHIVE_DOWNLOAD {
            return Err(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Backup is too large to download through this route",
            ));
        }
        let bytes = std::fs::read(&target)
            .map_err(|_| json_error(StatusCode::NOT_FOUND, "Backup not found"))?;
        let filename = target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("backup.zip")
            .replace(['\r', '\n', '"'], "_");
        Ok((filename, bytes))
    })
    .await;
    match result {
        Ok(Ok((filename, bytes))) => {
            let mut response = (StatusCode::OK, bytes).into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/zip"),
            );
            if let Ok(value) =
                axum::http::HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
            {
                response
                    .headers_mut()
                    .insert(header::CONTENT_DISPOSITION, value);
            }
            response
        }
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to download backup",
        ),
    }
}

/// `GET /api/ops/backup/chunk`.
pub(super) async fn read_backup_chunk(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let archive = query.get("archive").cloned().unwrap_or_default();
    let offset = match query_i64(&query, "offset", 0) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let length = match query_i64(&query, "length", CHUNK_MAX) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if offset < 0 || length <= 0 || length > CHUNK_MAX {
        return json_error(StatusCode::BAD_REQUEST, "offset/length out of range");
    }
    let root = match resolve_root(&state, &query) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let target = backup_path(&root, &archive)?;
        let mut file = std::fs::File::open(&target)
            .map_err(|_| json_error(StatusCode::NOT_FOUND, "Backup not found"))?;
        let size = file
            .metadata()
            .map_err(|_| json_error(StatusCode::NOT_FOUND, "Backup not found"))?
            .len();
        file.seek(SeekFrom::Start(offset as u64))
            .map_err(|_| json_error(StatusCode::BAD_REQUEST, "Invalid backup path"))?;
        let mut buffer = vec![0u8; length as usize];
        let read = file
            .read(&mut buffer)
            .map_err(|_| json_error(StatusCode::BAD_REQUEST, "Invalid backup path"))?;
        buffer.truncate(read);
        Ok(json!({
            "data": base64::engine::general_purpose::STANDARD.encode(&buffer),
            "offset": offset,
            "size": size,
            "done": (offset as u64).saturating_add(read as u64) >= size,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read backup chunk",
        ),
    }
}

// ---- Transfer upload/restore ---------------------------------------------

pub(super) trait TransferRestore: Send + Sync {
    fn restore(
        &self,
        profile_root: &Path,
        archive: &Path,
        keep_host: bool,
        messaging_off: bool,
    ) -> Result<Value, String>;
}

pub(super) struct UnavailableTransferRestore;

impl TransferRestore for UnavailableTransferRestore {
    fn restore(
        &self,
        _profile_root: &Path,
        _archive: &Path,
        _keep_host: bool,
        _messaging_off: bool,
    ) -> Result<Value, String> {
        Err(
            "Transfer restore requires the CLI import pipeline (not ported in this build)."
                .to_owned(),
        )
    }
}

#[cfg(test)]
impl super::DashboardState {
    pub(in crate::api_server::dashboard) fn set_transfer_restore(
        &self,
        restore: Arc<dyn TransferRestore>,
    ) {
        *self
            .transfer_restore
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = restore;
    }
}

fn transfer_restore_seam(state: &GatewayState) -> Arc<dyn TransferRestore> {
    state
        .dashboard
        .transfer_restore
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn transfer_upload_path(root: &Path, upload_id: &str) -> Result<PathBuf, Response> {
    if upload_id.len() != 24
        || !upload_id
            .chars()
            .all(|ch| matches!(ch, '0'..='9' | 'a'..='f'))
    {
        return Err(json_error(StatusCode::NOT_FOUND, "Unknown upload"));
    }
    Ok(backups_dir(root).join(format!("{UPLOAD_PREFIX}{upload_id}.zip")))
}

fn prune_stale_uploads(dir: &Path, current: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    for entry in entries.flatten() {
        let path = entry.path();
        if path == current {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with(UPLOAD_PREFIX) || !name.ends_with(".zip") {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_file() {
            continue;
        }
        let modified = metadata
            .modified()
            .ok()
            .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_secs());
        if now.saturating_sub(modified) > UPLOAD_STALE_SECONDS {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn append_chunk(path: &Path, offset: i64, data: &[u8], create: bool) -> Result<i64, Response> {
    let _guard = state_write_lock();
    if create {
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            return Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not create upload directory: {error}"),
            ));
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                json_error(StatusCode::CONFLICT, "Upload already exists")
            } else {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not start upload: {error}"),
                )
            }
        })?;
        file.write_all(data)
            .and_then(|()| file.flush())
            .map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not write upload chunk: {error}"),
                )
            })?;
        return Ok(data.len() as i64);
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|_| json_error(StatusCode::NOT_FOUND, "Unknown upload"))?;
    let received = file
        .metadata()
        .map_err(|_| json_error(StatusCode::NOT_FOUND, "Unknown upload"))?
        .len();
    let offset_u64 = offset as u64;
    if offset_u64 > received {
        return Err(detail_value(
            StatusCode::CONFLICT,
            json!({
                "code": "offset_gap",
                "received": received,
                "message": format!("offset_gap: received {received}"),
            }),
        ));
    }
    if offset_u64.saturating_add(data.len() as u64) > TRANSFER_MAX_BYTES {
        return Err(json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "The backup is too large to transfer",
        ));
    }
    file.seek(SeekFrom::Start(offset_u64))
        .map_err(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not seek upload"))?;
    let mut held = vec![0u8; data.len()];
    let held_len = file.read(&mut held).unwrap_or(0);
    held.truncate(held_len);
    if held != data[..held_len] {
        return Err(json_error(
            StatusCode::CONFLICT,
            "The chunk differs from the bytes already received",
        ));
    }
    if held_len < data.len() {
        file.seek(SeekFrom::Start(offset_u64 + held_len as u64))
            .and_then(|_| file.write_all(&data[held_len..]))
            .and_then(|()| file.flush())
            .map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not write upload chunk: {error}"),
                )
            })?;
    }
    Ok(received.max(offset_u64 + data.len() as u64) as i64)
}

fn parse_bounded_json(body: &[u8]) -> Result<Map<String, Value>, Response> {
    if body.len() > body_max() {
        return Err(json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Chunk is too large",
        ));
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Body is not a JSON object",
        )),
        Err(_) => Err(json_error(StatusCode::BAD_REQUEST, "Body is not JSON")),
    }
}

/// `POST /api/ops/transfer/chunk`.
pub(super) async fn append_transfer_chunk(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(declared) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i64>().ok())
        && declared > body_max() as i64
    {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Chunk is too large");
    }
    let root = match resolve_root(&state, &query) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let object = match parse_bounded_json(&body) {
        Ok(object) => object,
        Err(response) => return response,
    };
    let offset = match object.get("offset") {
        Some(Value::Number(number)) => match number.as_i64() {
            Some(value) if value >= 0 => value,
            _ => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "offset must be a non-negative integer",
                );
            }
        },
        _ => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "offset must be a non-negative integer",
            );
        }
    };
    let upload_id = object
        .get("upload_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let data_text = object.get("data").and_then(Value::as_str).unwrap_or("");
    let data = match base64::engine::general_purpose::STANDARD.decode(data_text) {
        Ok(data) => data,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "data is not base64"),
    };
    if data.len() as i64 > CHUNK_MAX {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Chunk is too large");
    }
    let create = upload_id.is_empty();
    let upload_id = if create {
        if offset != 0 {
            return json_error(StatusCode::BAD_REQUEST, "A new upload starts at offset 0");
        }
        random_hex(12)
    } else {
        upload_id
    };
    let path = match transfer_upload_path(&root, &upload_id) {
        Ok(path) => path,
        Err(response) => return response,
    };
    if !create && !path.is_file() {
        return json_error(StatusCode::NOT_FOUND, "Unknown upload");
    }
    let path_for_write = path.clone();
    let data_len = data.len();
    let result = tokio::task::spawn_blocking(move || {
        let received = append_chunk(&path_for_write, offset, &data, create)?;
        if create {
            if let Some(dir) = path_for_write.parent() {
                prune_stale_uploads(dir, &path_for_write);
            }
        }
        Ok::<Value, Response>(json!({
            "upload_id": upload_id,
            "received": received,
            "written": data_len,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to append upload chunk",
        ),
    }
}

fn looks_like_zip(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if metadata.len() < 22 {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 4];
    if file.read_exact(&mut head).is_err() {
        return false;
    }
    let local = matches!(&head, b"PK\x03\x04" | b"PK\x05\x06" | b"PK\x07\x08");
    if !local {
        return false;
    }
    let tail_len = metadata.len().min(65_557) as usize;
    let mut tail = vec![0u8; tail_len];
    if file
        .seek(SeekFrom::End(-(tail_len as i64)))
        .and_then(|_| file.read_exact(&mut tail))
        .is_err()
    {
        return false;
    }
    tail.windows(4).any(|window| window == b"PK\x05\x06")
}

/// `POST /api/ops/transfer/restore`.
pub(super) async fn restore_transfer(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let root = match resolve_root(&state, &query) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let object = match parse_bounded_json(&body) {
        Ok(object) => object,
        Err(response) => return response,
    };
    let upload_id = object
        .get("upload_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let size = object.get("size").and_then(Value::as_i64);
    let path = match transfer_upload_path(&root, &upload_id) {
        Ok(path) => path,
        Err(response) => return response,
    };
    let restore = transfer_restore_seam(&state);
    let restore_root = root.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        if !path.is_file() {
            return Err(json_error(StatusCode::NOT_FOUND, "Unknown upload"));
        }
        let received = std::fs::metadata(&path)
            .map_err(|_| json_error(StatusCode::NOT_FOUND, "Unknown upload"))?
            .len();
        if size.is_none_or(|size| size < 0 || received != size as u64) {
            return Err(json_error(
                StatusCode::CONFLICT,
                format!(
                    "The upload holds {received} bytes, not {}",
                    size.map_or_else(|| "null".to_owned(), |value| value.to_string())
                ),
            ));
        }
        if !looks_like_zip(&path) {
            let _ = std::fs::remove_file(&path);
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "The upload is not a valid zip file",
            ));
        }
        match restore.restore(&restore_root, &path, true, true) {
            Ok(started) => {
                let archive = path.display().to_string();
                if let Some(dir) = path.parent() {
                    prune_stale_uploads(dir, &path);
                }
                let mut payload = started;
                if let Some(object) = payload.as_object_mut() {
                    object
                        .entry("name".to_owned())
                        .or_insert_with(|| json!("import"));
                    object.entry("ok".to_owned()).or_insert_with(|| json!(true));
                    object.insert("archive".to_owned(), json!(archive));
                    object.insert("keep_host".to_owned(), json!(true));
                }
                Ok(payload)
            }
            Err(message) => Err(json_error(StatusCode::NOT_IMPLEMENTED, message)),
        }
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to restore upload",
        ),
    }
}

/// `POST /api/ops/checkpoints/prune` — bounded legacy checkpoint archive retention pass.
pub(super) async fn prune_checkpoints(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match resolve_root(&state, &query) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || -> Value {
        let raw = hermes_config::profile_config::read_config(&root).unwrap_or_default();
        let settings = hermes_tools::checkpoints::CheckpointSettings::from_source(&raw);
        let cutoff_days = settings.retention_days.max(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64());
        let cutoff = if cutoff_days > 0 {
            now - cutoff_days as f64 * 86_400.0
        } else {
            f64::NEG_INFINITY
        };
        let base = root.join("checkpoints");
        let mut scanned = 0usize;
        let mut deleted = 0usize;
        let mut bytes_freed = 0u64;
        let mut errors = 0usize;
        if let Ok(entries) = std::fs::read_dir(&base) {
            let mut items: Vec<_> = entries.flatten().collect();
            items.sort_by_key(|entry| entry.file_name());
            for entry in items.into_iter().take(2000) {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("legacy-") {
                    continue;
                }
                let path = entry.path();
                let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if metadata.file_type().is_symlink() {
                    continue;
                }
                scanned += 1;
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
                    .map_or(0.0, |elapsed| elapsed.as_secs_f64());
                if cutoff_days <= 0 || modified >= cutoff {
                    continue;
                }
                let freed = if metadata.is_dir() {
                    dir_size(&path)
                } else {
                    metadata.len()
                };
                let removed = if metadata.is_dir() {
                    std::fs::remove_dir_all(&path).is_ok()
                } else if metadata.is_file() {
                    std::fs::remove_file(&path).is_ok()
                } else {
                    false
                };
                if removed {
                    deleted += 1;
                    bytes_freed = bytes_freed.saturating_add(freed);
                } else {
                    errors += 1;
                }
            }
        }
        json!({
            "ok": true,
            "name": "checkpoints-prune",
            "scanned": scanned,
            "deleted": deleted,
            "bytes_freed": bytes_freed,
            "errors": errors,
            "retention_days": cutoff_days,
            "completed": true,
        })
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to prune checkpoints",
        ),
    }
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![(path.to_path_buf(), 0usize)];
    while let Some((current, depth)) = stack.pop() {
        if depth > 32 {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let child = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&child) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                stack.push((child, depth + 1));
            } else if metadata.file_type().is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    total
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::extract::DefaultBodyLimit;
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/ops/backup", post(run_backup))
        .route("/api/ops/backup/download", get(download_backup))
        .route("/api/ops/backup/chunk", get(read_backup_chunk))
        .route(
            "/api/ops/transfer/chunk",
            post(append_transfer_chunk).layer(DefaultBodyLimit::max(body_max() + 64 * 1024)),
        )
        .route(
            "/api/ops/transfer/restore",
            post(restore_transfer).layer(DefaultBodyLimit::max(body_max() + 64 * 1024)),
        )
        .route("/api/ops/checkpoints/prune", post(prune_checkpoints))
}

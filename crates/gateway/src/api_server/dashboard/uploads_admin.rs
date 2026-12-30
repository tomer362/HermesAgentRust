//! Browser attachment staging (`POST /api/chat/file-upload`).
//!
//! Bounded port of upstream `hermes_cli/web_routers/uploads.py` + `staged_uploads.py`: parse one
//! multipart `file` part with a bounded body, enforce the 16 MiB attachment cap on the actual
//! bytes, publish an owner-only `web-<hex>-<safe-name>` file under `<profile>/uploads/` (0700 dir,
//! 0600 file, stale seven-day `web-*` pruning without following symlinks), refuse a deleted
//! profile home, and return the optional staged-upload receipt when `monitoring.install_id` is
//! configured.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::super::GatewayState;
use super::{json_error, scope};

const MAX_UPLOAD_BYTES: usize = 16 * 1024 * 1024;
const MULTIPART_OVERHEAD: usize = 256 * 1024;
const MAX_BODY_BYTES: usize = MAX_UPLOAD_BYTES + MULTIPART_OVERHEAD;
const UPLOAD_RETENTION_SECONDS: u64 = 7 * 24 * 60 * 60;
const STAGED_PREFIX: &str = "web-";

pub(super) fn boundary_from_content_type(value: &str) -> Option<String> {
    for part in value.split(';').skip(1) {
        let part = part.trim();
        let Some(rest) = part.strip_prefix("boundary=") else {
            continue;
        };
        let boundary = rest.trim().trim_matches('"');
        if !boundary.is_empty() {
            return Some(boundary.to_owned());
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn header_param(header: &str, key: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let needle = format!("{key}=");
    let index = lower.find(&needle)?;
    let rest = &header[index + needle.len()..];
    if let Some(quoted) = rest.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = quoted.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    if let Some(next) = chars.next() {
                        out.push(next);
                    }
                }
                '"' => break,
                other => out.push(other),
            }
        }
        Some(out)
    } else {
        Some(rest.split(';').next().unwrap_or("").trim().to_owned())
    }
}

/// One parsed multipart/form-data part (small bounded uploads only; the whole body is buffered).
pub(super) struct MultipartPart {
    pub(super) name: String,
    pub(super) filename: Option<String>,
    pub(super) content: Vec<u8>,
}

/// Parse every multipart part in `body` for `boundary`, keeping file/field names and raw bytes.
pub(super) fn parse_multipart_parts(
    body: &[u8],
    boundary: &str,
) -> Result<Vec<MultipartPart>, String> {
    let delimiter = format!("--{boundary}");
    let delimiter_bytes = delimiter.as_bytes();
    let mut offset = 0usize;
    let mut parts = Vec::new();
    while let Some(found) = find_bytes(&body[offset..], delimiter_bytes) {
        let mut cursor = offset + found + delimiter_bytes.len();
        if body.get(cursor..cursor + 2) == Some(b"--") {
            break;
        }
        if body.get(cursor..cursor + 2) == Some(b"\r\n") {
            cursor += 2;
        } else if body.get(cursor..cursor + 1) == Some(b"\n") {
            cursor += 1;
        } else {
            offset = cursor;
            continue;
        }
        let Some(headers_end) = find_bytes(&body[cursor..], b"\r\n\r\n") else {
            break;
        };
        let headers = String::from_utf8_lossy(&body[cursor..cursor + headers_end]).into_owned();
        let content_start = cursor + headers_end + 4;
        let next_delim = format!("\r\n--{boundary}");
        let Some(content_end) = find_bytes(&body[content_start..], next_delim.as_bytes()) else {
            break;
        };
        let content = body[content_start..content_start + content_end].to_vec();
        let disposition = headers
            .lines()
            .find(|line| {
                line.to_ascii_lowercase()
                    .starts_with("content-disposition:")
            })
            .unwrap_or("");
        let name = header_param(disposition, "name").unwrap_or_default();
        let filename = header_param(disposition, "filename");
        if !name.is_empty() {
            parts.push(MultipartPart {
                name,
                filename,
                content,
            });
        }
        offset = content_start + content_end;
    }
    Ok(parts)
}

fn parse_file_part(body: &[u8], boundary: &str) -> Result<(String, Vec<u8>), String> {
    let parts = parse_multipart_parts(body, boundary)?;
    for part in parts {
        if part.name == "file" {
            let filename = part.filename.unwrap_or_else(|| "attachment".to_owned());
            return Ok((filename, part.content));
        }
    }
    Err("file is required".to_owned())
}

fn sanitize_filename(value: &str) -> String {
    let replaced = value.replace('\\', "/");
    let basename = replaced.rsplit('/').next().unwrap_or("attachment");
    let (stem_raw, suffix_raw) = match basename.rsplit_once('.') {
        Some((stem, suffix)) if !stem.is_empty() => (stem, format!(".{suffix}")),
        _ => (basename, String::new()),
    };
    let clean_part = |text: &str| -> String {
        let mut out = String::new();
        let mut last_dash = false;
        for ch in text.chars() {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                out.push(ch);
                last_dash = false;
            } else if !last_dash {
                out.push('-');
                last_dash = true;
            }
        }
        out
    };
    let suffix: String = clean_part(&suffix_raw)
        .trim_end_matches(['.', '-'])
        .chars()
        .take(119)
        .collect();
    let suffix = if suffix.is_empty() || suffix == "." {
        String::new()
    } else {
        suffix
    };
    let stem = clean_part(stem_raw).trim_matches(['.', '-']).to_owned();
    let stem = if stem.is_empty() {
        "attachment".to_owned()
    } else {
        stem
    };
    let max_stem = 120usize.saturating_sub(suffix.chars().count()).max(1);
    let stem: String = stem.chars().take(max_stem).collect();
    format!("{stem}{suffix}")
}

fn prune_stale_uploads(upload_root: &Path) {
    let Ok(entries) = std::fs::read_dir(upload_root) else {
        return;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let cutoff = now.saturating_sub(UPLOAD_RETENTION_SECONDS);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(STAGED_PREFIX) {
            continue;
        }
        let path = entry.path();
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
        if modified < cutoff {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn install_id_for_profile(root: &Path) -> Option<String> {
    let raw = hermes_config::profile_config::read_config(root).ok()?;
    let config = hermes_config::document::parse_document(&raw).ok()?;
    config
        .get("monitoring")
        .and_then(|monitoring| monitoring.get("install_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// `POST /api/chat/file-upload`.
pub(super) async fn upload_chat_file(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > MAX_BODY_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "File is too large; cap is 16 MiB",
        );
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
    let (filename, data) = match parse_file_part(&body, &boundary) {
        Ok(parsed) => parsed,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    if data.len() > MAX_UPLOAD_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "File is too large; cap is 16 MiB",
        );
    }
    let resolved = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let safe_name = sanitize_filename(&filename);
    let result =
        tokio::task::spawn_blocking(move || -> Result<(std::path::PathBuf, usize), Response> {
            if !root.is_dir() {
                return Err(json_error(
                    StatusCode::NOT_FOUND,
                    "Profile home is unavailable",
                ));
            }
            let upload_root = root.join("uploads");
            std::fs::create_dir_all(&upload_root).map_err(|error| {
                if error.kind() == std::io::ErrorKind::PermissionDenied {
                    json_error(StatusCode::FORBIDDEN, "Upload directory is not writable")
                } else {
                    json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Could not create upload directory: {error}"),
                    )
                }
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&upload_root, std::fs::Permissions::from_mode(0o700));
            }
            prune_stale_uploads(&upload_root);
            let target = upload_root.join(format!(
                "{STAGED_PREFIX}{}-{safe_name}",
                uuid::Uuid::new_v4()
                    .simple()
                    .to_string()
                    .chars()
                    .take(16)
                    .collect::<String>()
            ));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = match options.open(&target) {
                Ok(file) => file,
                Err(error) => {
                    return Err(json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Could not stage file: {error}"),
                    ));
                }
            };
            let write_result = file
                .write_all(&data)
                .and_then(|()| file.flush())
                .and_then(|()| file.sync_all());
            if let Err(error) = write_result {
                let _ = std::fs::remove_file(&target);
                return Err(json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not stage file: {error}"),
                ));
            }
            drop(file);
            if !root.is_dir() {
                let _ = std::fs::remove_file(&target);
                return Err(json_error(
                    StatusCode::NOT_FOUND,
                    "Profile was deleted during upload",
                ));
            }
            Ok((target, data.len()))
        })
        .await;
    match result {
        Ok(Ok((target, size))) => {
            let install_id = install_id_for_profile(&resolved.root);
            let mut payload = json!({
                "ok": true,
                "path": target.display().to_string(),
                "size": size,
            });
            if let Some(install_id) = install_id {
                payload["staged_upload"] = json!({
                    "install_id": install_id,
                    "path": target.display().to_string(),
                    "profile_home": resolved.root.display().to_string(),
                });
            }
            Json(payload).into_response()
        }
        Ok(Err(response)) => response,
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to stage upload"),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::extract::DefaultBodyLimit;
    use axum::routing::post;
    axum::Router::new().route(
        "/api/chat/file-upload",
        post(upload_chat_file).layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
    )
}

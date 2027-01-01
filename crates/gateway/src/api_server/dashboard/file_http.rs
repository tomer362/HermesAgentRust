//! Shared bounded file-response helpers for the dashboard filesystem routes.
//!
//! `file_response` implements single-range HTTP byte serving (`Range` / `Accept-Ranges` /
//! `Content-Range` / 416) shared by the managed files root (`/api/files/download`,
//! `/api/files/stream`) and the host filesystem download (`/api/fs/download`). It is bounded:
//! one range at a time, buffered reads, and `HEAD` never reads the body.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;

use super::json_error;

/// RFC 5987/6266 `filename*` encoding for a Content-Disposition header.
pub(super) fn encoded_content_disposition(kind: &str, filename: &str) -> String {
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
pub(super) fn parse_range(header_value: Option<&str>, len: u64) -> Result<Option<(u64, u64)>, ()> {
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

fn content_type_value(mime: &str, charset: bool) -> String {
    if charset && mime.starts_with("text/") && !mime.to_ascii_lowercase().contains("charset=") {
        format!("{mime}; charset=utf-8")
    } else {
        mime.to_owned()
    }
}

/// Serve one regular file with single-range support and optional text charset.
pub(super) fn file_response(
    target: &Path,
    mime: &str,
    disposition: &str,
    head: bool,
    range: Option<&str>,
    nosniff: bool,
    charset: bool,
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
    if let Ok(value) = HeaderValue::from_str(&content_type_value(mime, charset)) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_range_forms_and_unsatisfiable_ranges() {
        assert_eq!(parse_range(None, 10).unwrap(), None);
        assert_eq!(parse_range(Some("items=0-1"), 10).unwrap(), None);
        assert_eq!(parse_range(Some("bytes=1-3"), 10).unwrap(), Some((1, 3)));
        assert_eq!(parse_range(Some("bytes=5-"), 10).unwrap(), Some((5, 9)));
        assert_eq!(parse_range(Some("bytes=-4"), 10).unwrap(), Some((6, 9)));
        assert_eq!(parse_range(Some("bytes=2-99"), 10).unwrap(), Some((2, 9)));
        assert!(parse_range(Some("bytes=0-1,3-4"), 10).is_err());
        assert!(parse_range(Some("bytes=10-"), 10).is_err());
        assert!(parse_range(Some("bytes=-0"), 10).is_err());
        assert!(parse_range(Some("bytes=4-2"), 10).is_err());
    }

    #[test]
    fn content_type_charset_only_applies_to_text() {
        assert_eq!(
            content_type_value("text/plain", true),
            "text/plain; charset=utf-8"
        );
        assert_eq!(content_type_value("text/plain", false), "text/plain");
        assert_eq!(
            content_type_value("text/plain; charset=iso-8859-1", true),
            "text/plain; charset=iso-8859-1"
        );
        assert_eq!(
            content_type_value("application/json", true),
            "application/json"
        );
    }

    #[test]
    fn encoded_disposition_percent_encodes_unsafe_names() {
        assert_eq!(
            encoded_content_disposition("attachment", "a b.txt"),
            "attachment; filename*=UTF-8''a%20b.txt"
        );
    }
}

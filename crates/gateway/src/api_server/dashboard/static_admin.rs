//! Dashboard static asset routes (`/fonts/<file>`, `/fonts-terminal/<file>`, `/ds-assets/<file>`)
//! and the shared missing-asset response.
//!
//! Bounded port of the static-asset half of upstream `hermes_cli/web_server_dashboard.py` and
//! `hermes_cli/web_server_static_assets.py`: fonts and design-system assets are served from the
//! configured web dist root (`HERMES_WEB_DIST`, a state-root `web/dist` or `web/public`, or the
//! test/embedder override on `DashboardState`) with canonical root containment, a browser-asset
//! MIME allowlist and a JSON 404 for misses (never the SPA shell). The embedded dashboard ships
//! its own CSS/JS under `/assets/`; this route serves host-provided font/design assets referenced
//! by user themes.

use std::fs;
use std::path::{Component, Path, PathBuf};

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::super::GatewayState;
use super::scope;

const ASSET_CONTENT_TYPES: [(&str, &str); 20] = [
    ("woff2", "font/woff2"),
    ("woff", "font/woff"),
    ("ttf", "font/ttf"),
    ("otf", "font/otf"),
    ("eot", "application/vnd.ms-fontobject"),
    ("css", "text/css; charset=utf-8"),
    ("js", "application/javascript; charset=utf-8"),
    ("mjs", "application/javascript; charset=utf-8"),
    ("json", "application/json"),
    ("map", "application/json"),
    ("html", "text/html; charset=utf-8"),
    ("svg", "image/svg+xml"),
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("avif", "image/avif"),
    ("ico", "image/x-icon"),
    ("txt", "text/plain; charset=utf-8"),
];

const STATIC_ASSET_PREFIXES: [&str; 4] = ["assets/", "ds-assets/", "fonts/", "fonts-terminal/"];
const STATIC_ASSET_FILES: [&str; 2] = ["apple-touch-icon.png", "favicon.ico"];

/// `is_static_asset_path`: paths that are files, never client-side SPA routes.
pub(super) fn is_static_asset_path(path: &str) -> bool {
    STATIC_ASSET_FILES.contains(&path)
        || STATIC_ASSET_PREFIXES
            .iter()
            .any(|prefix| path.starts_with(prefix))
}

/// JSON 404 for a missing static asset (matches upstream `{"error": "not found"}`).
pub(super) fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        axum::Json(serde_json::json!({"error": "not found"})),
    )
        .into_response()
}

fn candidate_roots(state: &GatewayState) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(root) = state.dashboard.web_dist_override() {
        roots.push(root);
    }
    if let Ok(raw) = std::env::var("HERMES_WEB_DIST") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            roots.push(PathBuf::from(trimmed));
        }
    }
    let state_root = scope::state_root(&state.profile_root);
    roots.push(state_root.join("web").join("dist"));
    roots.push(state_root.join("web"));
    roots.push(state_root.join("web").join("public"));
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd.join("web").join("dist"));
        roots.push(cwd.join("web").join("public"));
    }
    roots
}

fn mime_for(path: &Path) -> Option<&'static str> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())?
        .to_ascii_lowercase();
    ASSET_CONTENT_TYPES
        .iter()
        .find(|(name, _)| *name == extension)
        .map(|(_, mime)| *mime)
}

/// Normalize the wildcard path into safe relative components (no `..`, no absolute, no
/// backslash/NUL/percent-encoded separators). Returns `None` when the request path is invalid.
fn safe_relative(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') {
        return None;
    }
    let decoded = percent_decode(raw)?;
    if decoded.is_empty() || decoded.contains('\0') || decoded.contains('\\') {
        return None;
    }
    let mut relative = PathBuf::new();
    for component in Path::new(&decoded).components() {
        match component {
            Component::Normal(part) => {
                let text = part.to_str()?;
                if text.is_empty() {
                    return None;
                }
                relative.push(text);
            }
            _ => return None,
        }
    }
    if relative.as_os_str().is_empty() {
        return None;
    }
    Some(relative)
}

fn percent_decode(raw: &str) -> Option<String> {
    if raw.contains('%') {
        let bytes = raw.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' {
                let high = *bytes.get(index + 1)?;
                let low = *bytes.get(index + 2)?;
                let value = |byte: u8| -> Option<u8> {
                    match byte {
                        b'0'..=b'9' => Some(byte - b'0'),
                        b'a'..=b'f' => Some(byte - b'a' + 10),
                        b'A'..=b'F' => Some(byte - b'A' + 10),
                        _ => None,
                    }
                };
                out.push((value(high)? << 4) | value(low)?);
                index += 3;
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        }
        return String::from_utf8(out).ok();
    }
    Some(raw.to_owned())
}

fn serve_from_roots(state: &GatewayState, relative: &Path) -> Response {
    for root in candidate_roots(state) {
        let Ok(root_canonical) = fs::canonicalize(&root) else {
            continue;
        };
        let candidate = root.join(relative);
        let Ok(resolved) = fs::canonicalize(&candidate) else {
            continue;
        };
        if !resolved.starts_with(&root_canonical) {
            continue;
        }
        let Ok(metadata) = fs::metadata(&resolved) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Some(content_type) = mime_for(&resolved) else {
            return not_found();
        };
        let Ok(bytes) = fs::read(&resolved) else {
            continue;
        };
        let mut response = Response::new(Body::from(bytes));
        *response.status_mut() = StatusCode::OK;
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, no-cache, must-revalidate"),
        );
        return response;
    }
    not_found()
}

fn serve_prefixed(state: &GatewayState, prefix: &str, raw: &str) -> Response {
    let Some(relative) = safe_relative(raw) else {
        return not_found();
    };
    serve_from_roots(state, &Path::new(prefix).join(relative))
}

/// `GET /fonts/{*path}`.
pub(super) async fn serve_font(
    State(state): State<GatewayState>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    serve_prefixed(&state, "fonts", &path)
}

/// `GET /fonts-terminal/{*path}`.
pub(super) async fn serve_terminal_font(
    State(state): State<GatewayState>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    serve_prefixed(&state, "fonts-terminal", &path)
}

/// `GET /ds-assets/{*path}`.
pub(super) async fn serve_ds_asset(
    State(state): State<GatewayState>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    serve_prefixed(&state, "ds-assets", &path)
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::get;
    axum::Router::new()
        .route("/fonts/{*path}", get(serve_font))
        .route("/fonts-terminal/{*path}", get(serve_terminal_font))
        .route("/ds-assets/{*path}", get(serve_ds_asset))
}

//! Deterministic download seam for plugin catalog, feeds, packs and archives.
//!
//! Real CLI use fetches `https://` URLs (loopback `http://` is allowed only with
//! `HERMES_PLUGIN_ALLOW_INSECURE_HTTP=1` for local tests). Tests and offline deployments can
//! inject every URL through `HERMES_PLUGIN_DOWNLOAD_MAP` (a JSON file mapping URL -> local path)
//! or place archive artifacts by file name under `HERMES_PLUGIN_ARCHIVE_DIR`. No URL is ever
//! derived from a response body and redirects are bounded and scheme-checked.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use flate2::read::GzDecoder;
use serde_json::Value;

pub(crate) const MAX_CATALOG_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_FEED_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_PACK_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_ARCHIVE_BYTES: usize = 128 * 1024 * 1024;

/// Test/offline seam: `HERMES_PLUGIN_DOWNLOAD_MAP` points at a JSON object mapping URL -> path.
fn download_map() -> BTreeMap<String, PathBuf> {
    let Some(path) = std::env::var_os("HERMES_PLUGIN_DOWNLOAD_MAP") else {
        return BTreeMap::new();
    };
    let path = PathBuf::from(path);
    let Ok(text) = fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return BTreeMap::new();
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    map.into_iter()
        .filter_map(|(url, target)| {
            let target = target.as_str()?.trim();
            if target.is_empty() {
                return None;
            }
            let target = if let Some(rest) = target.strip_prefix("file://") {
                PathBuf::from(percent_decode(rest))
            } else if Path::new(target).is_absolute() {
                PathBuf::from(target)
            } else {
                parent.join(target)
            };
            Some((url, target))
        })
        .collect()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                (bytes[index + 1] as char).to_digit(16),
                (bytes[index + 2] as char).to_digit(16),
            )
        {
            out.push(((high << 4) | low) as u8);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Decode a `file://` URL to a local path across Unix and Windows.
pub(crate) fn file_url_path(url: &str) -> PathBuf {
    let decoded = percent_decode(url.strip_prefix("file://").unwrap_or(url));
    if cfg!(windows) {
        let trimmed = decoded.trim_start_matches('/');
        if trimmed.as_bytes().get(1) == Some(&b':') {
            return PathBuf::from(trimmed);
        }
    }
    PathBuf::from(decoded)
}

pub(crate) fn loopback_http_allowed() -> bool {
    std::env::var("HERMES_PLUGIN_ALLOW_INSECURE_HTTP")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
        .unwrap_or(false)
}

pub(crate) fn is_loopback_url(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

/// Validate an HTTP(S) endpoint for plugin downloads. Non-loopback plaintext HTTP is refused,
/// including after redirects; `HERMES_PLUGIN_ALLOW_INSECURE_HTTP=1` relaxes this for local tests.
pub(crate) fn validate_http_url(url: &str) -> Result<reqwest::Url> {
    let parsed =
        reqwest::Url::parse(url).map_err(|error| anyhow!("invalid URL {url:?}: {error}"))?;
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback_url(&parsed) || loopback_http_allowed() => {}
        scheme => bail!("unsupported URL scheme '{scheme}' (expected https://)"),
    }
    if parsed.host_str().is_none_or(|host| host.is_empty()) {
        bail!("URL is missing a host: {url:?}");
    }
    Ok(parsed)
}

/// Normalize a manifest `update_url`; requires `https://` (or loopback HTTP under the explicit
/// test seam). Plaintext, `file://` and `ftp://` feeds are refused.
pub(crate) fn https_update_url(value: &str) -> std::result::Result<String, String> {
    let text = value.trim();
    if text.is_empty() {
        return Err("update_url must be an https:// URL, got ''".to_owned());
    }
    if let Ok(parsed) = reqwest::Url::parse(text) {
        let loopback_http =
            parsed.scheme() == "http" && is_loopback_url(&parsed) && loopback_http_allowed();
        if parsed.scheme() == "https" || loopback_http {
            if parsed.host_str().is_none_or(|host| host.is_empty()) {
                return Err(format!("update_url must be an https:// URL, got {text:?}"));
            }
            return Ok(text.to_owned());
        }
    }
    Err(format!("update_url must be an https:// URL, got {text:?}"))
}

/// Fetch a URL through the deterministic seam. Supports `file://`, local paths, the download map,
/// archive-directory injection and bounded HTTP(S) with manual redirect validation.
pub(crate) fn fetch_bytes(url: &str, label: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let url = url.trim();
    if url.is_empty() {
        bail!("{label}: URL is empty");
    }
    if let Some(mapped) = download_map().get(url) {
        return read_bounded(mapped, label, max_bytes);
    }
    if url.starts_with("file://") {
        return read_bounded(&file_url_path(url), label, max_bytes);
    }
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        let path = Path::new(url);
        if path.is_file() {
            return read_bounded(path, label, max_bytes);
        }
        bail!("{label}: unsupported URL or missing local file {url:?}");
    }
    let parsed = validate_http_url(url)?;
    let mut current = parsed;
    for _ in 0..=5 {
        let response = http_get_once(current.as_str(), max_bytes)
            .with_context(|| format!("{label}: fetch {url}"))?;
        if matches!(response.status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            let Some(location) = response.location else {
                bail!("{label}: redirect from {} omitted Location", current);
            };
            let next = current.join(&location).map_err(|error| {
                anyhow!("{label}: invalid redirect Location {location:?}: {error}")
            })?;
            current = validate_http_url(next.as_str())
                .with_context(|| format!("{label}: refusing redirect"))?;
            continue;
        }
        if !(200..300).contains(&response.status.as_u16()) {
            bail!(
                "{label}: request failed with HTTP {}",
                response.status.as_u16()
            );
        }
        let encoding = response
            .encoding
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let body = match encoding.as_str() {
            "" | "identity" => response.body,
            "gzip" => decode_gzip_bounded(&response.body, max_bytes)
                .with_context(|| format!("{label}: decode gzip response"))?,
            other => bail!("{label}: unsupported content-encoding {other:?}"),
        };
        if body.len() > max_bytes {
            bail!("{label}: payload exceeds the {max_bytes} byte limit");
        }
        return Ok(body);
    }
    bail!("{label}: too many redirects")
}

fn decode_gzip_bounded(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let decoder = GzDecoder::new(raw);
    let mut limited = decoder.take(max_bytes as u64 + 1);
    let mut body = Vec::new();
    limited
        .read_to_end(&mut body)
        .context("inflate gzip payload")?;
    if body.len() > max_bytes {
        bail!("download expands past the bounded response size");
    }
    Ok(body)
}

struct HttpBody {
    status: reqwest::StatusCode,
    location: Option<String>,
    encoding: Option<String>,
    body: Vec<u8>,
}

fn http_get_once(url: &str, max_bytes: usize) -> Result<HttpBody> {
    let owned = url.to_owned();
    std::thread::Builder::new()
        .name("hermes-plugin-download".into())
        .spawn(move || -> Result<HttpBody> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build download runtime")?;
            runtime.block_on(async move {
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(20))
                    .build()
                    .context("build HTTP client")?;
                let mut response = client
                    .get(&owned)
                    .header("Accept-Encoding", "gzip, identity")
                    .send()
                    .await
                    .context("send HTTP request")?;
                let status = response.status();
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                let encoding = response
                    .headers()
                    .get(reqwest::header::CONTENT_ENCODING)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                let mut body = Vec::new();
                while let Some(chunk) = response.chunk().await.context("read HTTP response")? {
                    if body.len().saturating_add(chunk.len()) > max_bytes {
                        bail!("download exceeds the bounded response size");
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(HttpBody {
                    status,
                    location,
                    encoding,
                    body,
                })
            })
        })
        .context("spawn download thread")?
        .join()
        .map_err(|_| anyhow!("download thread panicked"))?
}

/// Read an archive bundle through the deterministic seams: download map, direct path/`file://`,
/// `HERMES_PLUGIN_ARCHIVE_DIR/<basename>`, or a bounded HTTP(S) fetch.
pub(crate) fn fetch_archive_bytes(url: &str) -> Result<Vec<u8>> {
    let url = url.trim();
    if let Some(mapped) = download_map().get(url) {
        return read_bounded(mapped, "plugin archive", MAX_ARCHIVE_BYTES);
    }
    if let Ok(archive_dir) = std::env::var("HERMES_PLUGIN_ARCHIVE_DIR") {
        let basename = url
            .split(['?', '#'])
            .next()
            .unwrap_or(url)
            .rsplit('/')
            .next()
            .unwrap_or_default();
        if !basename.is_empty()
            && basename != "."
            && basename != ".."
            && !basename.contains(['/', '\\', '\0'])
        {
            let candidate = Path::new(&archive_dir).join(basename);
            if candidate.is_file() {
                return read_bounded(&candidate, "plugin archive", MAX_ARCHIVE_BYTES);
            }
        }
    }
    if url.starts_with("file://") {
        return read_bounded(&file_url_path(url), "plugin archive", MAX_ARCHIVE_BYTES);
    }
    if let Some(path) = url.strip_prefix("local:") {
        return read_bounded(Path::new(path), "plugin archive", MAX_ARCHIVE_BYTES);
    }
    let path = Path::new(url);
    if !url.contains("://") && path.is_file() {
        return read_bounded(path, "plugin archive", MAX_ARCHIVE_BYTES);
    }
    fetch_bytes(url, "plugin archive", MAX_ARCHIVE_BYTES)
}

fn read_bounded(path: &Path, label: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("{label}: read metadata for {}", path.display()))?;
    if metadata.len() > max_bytes as u64 {
        bail!(
            "{label}: file '{}' exceeds the {max_bytes} byte limit",
            path.display()
        );
    }
    fs::read(path).with_context(|| format!("{label}: read {}", path.display()))
}

/// Fetch a text document (catalog JSON, feed YAML, pack YAML) with a bounded size.
pub(crate) fn fetch_text(url: &str, label: &str, max_bytes: usize) -> Result<String> {
    let bytes = fetch_bytes(url, label, max_bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Strip embedded credentials and query/fragment data from an HTTP(S) URL before displaying or
/// persisting it.
pub(crate) fn scrub_url(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return url.to_owned();
    };
    if matches!(parsed.scheme(), "http" | "https") {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return parsed.to_string();
    }
    url.to_owned()
}

//! Live CDP endpoint overrides set by `/browser connect` and the dashboard browser route.
//!
//! Mirrors upstream `browser/session_cdp.py`'s per-profile live override map and generation
//! counter: a live override wins over `BROWSER_CDP_URL` and `browser.cdp_url`, is keyed by the
//! profile directory (so a multiplexed gateway serves every profile its own endpoint), and bumps
//! a generation number on every publish for callers that cache endpoint resolution.
//!
//! This module also owns the pure URL normalization shared by the CLI and dashboard connect
//! paths (upstream `cli_browser_gateway._normalize_cdp_url`): a full
//! `.../devtools/browser/<id>` endpoint is kept verbatim; any other URL is reduced to its origin.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

pub const DEFAULT_BROWSER_CDP_PORT: u16 = 9222;
pub const DEFAULT_BROWSER_CDP_URL: &str = "http://127.0.0.1:9222";

#[derive(Default)]
struct OverrideState {
    endpoints: HashMap<PathBuf, String>,
    generations: HashMap<PathBuf, u64>,
}

static STATE: LazyLock<Mutex<OverrideState>> =
    LazyLock::new(|| Mutex::new(OverrideState::default()));

fn profile_key(profile: &Path) -> PathBuf {
    std::fs::canonicalize(profile).unwrap_or_else(|_| profile.to_path_buf())
}

/// The current profile's live `/browser connect` endpoint, if any.
pub fn live_cdp_override(profile: &Path) -> Option<String> {
    STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .endpoints
        .get(&profile_key(profile))
        .cloned()
}

/// Publish (or with `None` clear) the current profile's live endpoint and bump its generation.
pub fn set_live_cdp_override(profile: &Path, url: Option<&str>) -> u64 {
    let key = profile_key(profile);
    let mut state = STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match url.map(str::trim).filter(|value| !value.is_empty()) {
        Some(url) => {
            state.endpoints.insert(key.clone(), url.to_owned());
        }
        None => {
            state.endpoints.remove(&key);
        }
    }
    let generation = state.generations.get(&key).copied().unwrap_or(0) + 1;
    state.generations.insert(key, generation);
    generation
}

/// Per-profile publish counter used to notice endpoint changes between calls.
pub fn live_cdp_generation(profile: &Path) -> u64 {
    STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .generations
        .get(&profile_key(profile))
        .copied()
        .unwrap_or(0)
}

/// Validate and normalize a `/browser connect` URL: `(cdp_url, port)`.
///
/// A full `/devtools/browser/<id>` path is kept; a bare host/port defaults to `http://`; any
/// other path/query/fragment is reduced to the origin, matching upstream.
pub fn normalize_cdp_url(raw: &str) -> Result<(String, u16), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Missing CDP URL. Use the default http://127.0.0.1:9222 or pass a ws(s)/http(s) endpoint.".to_owned());
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let (scheme, rest) = with_scheme
        .split_once("://")
        .ok_or_else(|| format!("Invalid CDP URL {raw:?}"))?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "ws" | "wss") {
        return Err(format!(
            "Unsupported CDP URL scheme {:?}; use http, https, ws or wss.",
            scheme
        ));
    }
    if rest.is_empty() {
        return Err(format!("Invalid CDP URL {raw:?}: missing host"));
    }
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(format!("Invalid CDP URL {raw:?}: missing host"));
    }
    let (host, port) = parse_authority(authority)
        .ok_or_else(|| format!("Invalid CDP URL {raw:?}: invalid host or port"))?;
    let default_port = if matches!(scheme.as_str(), "https" | "wss") {
        443
    } else {
        80
    };
    let port = port.unwrap_or(default_port);
    if port == 0 {
        return Err(format!("Invalid CDP URL {raw:?}: invalid port"));
    }
    let _ = host;
    if path.starts_with("/devtools/browser/") {
        return Ok((with_scheme, port));
    }
    Ok((format!("{scheme}://{authority}"), port))
}

fn parse_authority(authority: &str) -> Option<(String, Option<u16>)> {
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if let Some(stripped) = authority.strip_prefix('[') {
        let (host, tail) = stripped.split_once(']')?;
        let port = match tail {
            "" => None,
            other => Some(other.strip_prefix(':')?.parse::<u16>().ok()?),
        };
        return (!host.is_empty()).then(|| (host.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => {
            Some((host.to_owned(), Some(port.parse::<u16>().ok()?)))
        }
        _ => Some((authority.to_owned(), None)),
    }
}

/// Resolve the endpoint a connect attempt should probe: validate the URL, then reduce bare
/// `ws://host:port` roots to their HTTP discovery origin.
pub fn connectable_cdp_url(raw: &str) -> Result<String, String> {
    let (url, _port) = normalize_cdp_url(raw)?;
    if url.starts_with("ws://") && !url.contains("/devtools/browser/") {
        return Ok(format!("http://{}", url.trim_start_matches("ws://")));
    }
    if url.starts_with("wss://") && !url.contains("/devtools/browser/") {
        return Ok(format!("https://{}", url.trim_start_matches("wss://")));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_keeps_devtools_path_and_reduces_other_urls_to_origin() {
        let (url, port) = normalize_cdp_url("ws://127.0.0.1:9333/devtools/browser/abc").unwrap();
        assert_eq!(url, "ws://127.0.0.1:9333/devtools/browser/abc");
        assert_eq!(port, 9333);
        assert_eq!(
            normalize_cdp_url("127.0.0.1:9222/json/version").unwrap(),
            ("http://127.0.0.1:9222".to_owned(), 9222)
        );
        assert_eq!(
            normalize_cdp_url("http://127.0.0.1:9222").unwrap(),
            ("http://127.0.0.1:9222".to_owned(), 9222)
        );
        assert!(normalize_cdp_url("ftp://example.com").is_err());
        assert!(normalize_cdp_url("http://").is_err());
        assert!(normalize_cdp_url("http://u:p@127.0.0.1:9222").is_err());
    }

    #[test]
    fn live_override_is_profile_scoped_and_bumps_generation() {
        let root = tempfile::tempdir().unwrap();
        let one = root.path().join("one");
        let two = root.path().join("two");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        assert_eq!(live_cdp_generation(&one), 0);
        assert!(live_cdp_override(&one).is_none());
        assert_eq!(
            set_live_cdp_override(&one, Some("ws://127.0.0.1:9222/devtools/browser/a")),
            1
        );
        assert_eq!(
            live_cdp_override(&one).as_deref(),
            Some("ws://127.0.0.1:9222/devtools/browser/a")
        );
        assert!(live_cdp_override(&two).is_none());
        assert_eq!(set_live_cdp_override(&one, None), 2);
        assert!(live_cdp_override(&one).is_none());
        assert_eq!(live_cdp_generation(&one), 2);
    }
}

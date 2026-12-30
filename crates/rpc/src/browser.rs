//! CDP browser management RPC (`browser.manage`).
//!
//! Mirrors upstream `tui_gateway/methods_browser.py` validation/normalization: status reads the
//! profile's live override, config `browser.cdp_url` or `BROWSER_CDP_URL`/`HERMES_CDP_URL` without
//! network I/O; connect validates/normalizes a CDP URL (loopback default `127.0.0.1:9222`,
//! `ws[s]://…/devtools/browser/…` preserved); disconnect drops the override. Network reachability
//! probing/launching is an injectable [`BrowserController`] seam; the default treats a validated
//! endpoint as connected and performs no network I/O.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::protocol::RpcError;
use crate::settings;

const E_BROWSER: i32 = 4015;
const E_REACH: i32 = 5031;
const DEFAULT_LOCAL_CDP: &str = "http://127.0.0.1:9222";

/// Injectable browser/CDP seam. `connect` returns the normalized endpoint to publish, or `None`
/// when discovery found no reachable browser (the RPC answers `connected: false`).
pub trait BrowserController: Send + Sync {
    fn configured_url(&self, profile_root: &Path) -> Option<String> {
        for key in ["BROWSER_CDP_URL", "HERMES_CDP_URL"] {
            if let Ok(value) = std::env::var(key) {
                let value = value.trim();
                if !value.is_empty() {
                    return Some(value.to_owned());
                }
            }
        }
        settings::get_value(profile_root, "browser.cdp_url")
            .and_then(|value| value.as_str().map(str::trim).map(str::to_owned))
            .filter(|value| !value.is_empty())
    }

    fn connect(
        &self,
        _profile_root: &Path,
        normalized_url: &str,
    ) -> Result<Option<String>, String> {
        Ok(Some(normalized_url.to_owned()))
    }

    fn disconnect(&self, _profile_root: &Path) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PassiveBrowserController;

impl BrowserController for PassiveBrowserController {}

#[derive(Clone, Debug, Default)]
pub(crate) struct BrowserRuntimeState {
    override_url: Option<String>,
}

fn validation_error(message: impl Into<String>) -> RpcError {
    RpcError::new(E_BROWSER, message.into())
}

fn parse_port(authority: &str, raw: &str) -> Result<(String, Option<u16>), RpcError> {
    if authority.is_empty() {
        return Err(validation_error(format!(
            "missing host in browser url: {raw}"
        )));
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Err(validation_error(format!(
                "missing host in browser url: {raw}"
            )));
        };
        if host.is_empty() {
            return Err(validation_error(format!(
                "missing host in browser url: {raw}"
            )));
        }
        if tail.is_empty() {
            return Ok((format!("[{host}]"), None));
        }
        let Some(port_text) = tail.strip_prefix(':') else {
            return Err(validation_error(format!(
                "invalid port in browser url: {raw}"
            )));
        };
        let port = port_text
            .parse::<u16>()
            .map_err(|_| validation_error(format!("invalid port in browser url: {raw}")))?;
        return Ok((format!("[{host}]"), Some(port)));
    }
    match authority.rsplit_once(':') {
        Some((host, port_text)) => {
            if host.is_empty() {
                return Err(validation_error(format!(
                    "missing host in browser url: {raw}"
                )));
            }
            if host.contains(':') {
                return Err(validation_error(format!(
                    "invalid port in browser url: {raw}"
                )));
            }
            let port = port_text
                .parse::<u16>()
                .map_err(|_| validation_error(format!("invalid port in browser url: {raw}")))?;
            Ok((host.to_owned(), Some(port)))
        }
        None => Ok((authority.to_owned(), None)),
    }
}

fn normalize_url(raw: &str) -> Result<String, RpcError> {
    let trimmed = raw.trim();
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let Some((scheme, rest)) = with_scheme.split_once("://") else {
        return Err(validation_error(format!("unsupported browser url: {raw}")));
    };
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "ws" | "wss") {
        return Err(validation_error(format!("unsupported browser url: {raw}")));
    }
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, String::new()),
    };
    let (host, port) = parse_port(authority, raw)?;
    let default_port = if matches!(scheme.as_str(), "https" | "wss") {
        443
    } else {
        80
    };
    let effective_port = port.unwrap_or(default_port);
    let is_default_local = matches!(scheme.as_str(), "http" | "ws")
        && matches!(host.as_str(), "127.0.0.1" | "localhost")
        && effective_port == 9222
        && matches!(path.as_str(), "" | "/" | "/json" | "/json/version");
    if is_default_local {
        return Ok(DEFAULT_LOCAL_CDP.to_owned());
    }
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host
    };
    let authority = match port {
        Some(port) => format!("{host_part}:{port}"),
        None => host_part,
    };
    if path.starts_with("/devtools/browser/") {
        Ok(format!("{scheme}://{authority}{path}"))
    } else {
        Ok(format!("{scheme}://{authority}"))
    }
}

pub(crate) fn handle(
    profile_root: &Path,
    params: &Map<String, Value>,
    state: &mut BrowserRuntimeState,
    controller: Option<&dyn BrowserController>,
) -> Result<Value, RpcError> {
    let fallback = PassiveBrowserController;
    let controller = controller.unwrap_or(&fallback);
    let action = match params.get("action") {
        None | Some(Value::Null) => "status".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    };
    match action.as_str() {
        "status" => {
            let url = state
                .override_url
                .clone()
                .or_else(|| controller.configured_url(profile_root));
            Ok(json!({
                "connected": url.is_some(),
                "url": url,
            }))
        }
        "disconnect" => {
            controller
                .disconnect(profile_root)
                .map_err(|error| RpcError::new(E_REACH, error))?;
            state.override_url = None;
            Ok(json!({"connected": false}))
        }
        "connect" => {
            let raw = match params.get("url") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(text)) => text.trim().to_owned(),
                Some(other) => {
                    return Err(validation_error(format!(
                        "browser url must be a string, got {}",
                        json_type(other)
                    )));
                }
            };
            let candidate = if raw.is_empty() {
                DEFAULT_LOCAL_CDP.to_owned()
            } else {
                raw
            };
            let normalized = normalize_url(&candidate)?;
            let connected_url = controller
                .connect(profile_root, &normalized)
                .map_err(|error| RpcError::new(E_REACH, error))?;
            match connected_url {
                Some(url) => {
                    state.override_url = Some(url.clone());
                    Ok(json!({"connected": true, "url": url}))
                }
                None => Ok(json!({"connected": false, "url": normalized})),
            }
        }
        other => Err(validation_error(format!("unknown action: {other}"))),
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

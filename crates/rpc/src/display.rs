//! Bot Screen RPCs (`display.status`, `thumbnail`, `start`, `stop`, `observe`, `install`,
//! `switchSandboxImage`, `lease.acquire`, `lease.release`).
//!
//! Runtime behavior is an injectable [`DisplayBackend`] seam; the default reports an unsupported
//! host (Bot Desktop is Linux-only upstream) and fails start/install with the typed `5300`
//! refusal. The takeover lease, per-connection minted viewer ids, single-use ticket strings and
//! `display.lease` push payloads live in [`DisplayRuntimeState`]. The raw holder viewer id is
//! never disclosed — only its 12-hex `viewer_hash`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::protocol::RpcError;

const E_DISPLAY: i32 = 5300;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// Injectable Bot Desktop runtime seam (`bots.desktop.runtime` / `thumbnail` / `install`).
pub trait DisplayBackend: Send + Sync {
    /// Status fields as the upstream runtime returns them (`supported`, `installed`, `running`,
    /// `geometry`, `missing`, ...). Missing contract fields are filled by the dispatcher.
    fn status(&self, _profile_root: &Path) -> Result<Value, String> {
        Ok(json!({}))
    }

    fn start(&self, _profile_root: &Path) -> Result<Value, String> {
        Err("Bot Desktop runs on Linux gateway hosts only".to_owned())
    }

    fn stop(&self, _profile_root: &Path) -> Result<bool, String> {
        Ok(false)
    }

    fn thumbnail(&self, _profile_root: &Path) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn observe_ready(&self, profile_root: &Path) -> bool {
        self.status(profile_root)
            .ok()
            .and_then(|value| value.get("running").and_then(Value::as_bool))
            .unwrap_or(false)
    }

    fn install(&self, _profile_root: &Path) -> Result<Option<String>, String> {
        Err("Bot Desktop runs on Linux gateway hosts only".to_owned())
    }

    fn switch_sandbox_image(&self, _profile_root: &Path, _approve: bool) -> Result<String, String> {
        Err("no sandbox image switch is pending for this profile".to_owned())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UnsupportedDisplayBackend;

impl DisplayBackend for UnsupportedDisplayBackend {}

#[derive(Clone, Debug)]
struct Lease {
    holder: &'static str,
    viewer_id: Option<String>,
    since: f64,
    epoch: u64,
    reason: String,
}

impl Default for Lease {
    fn default() -> Self {
        Self {
            holder: "agent",
            viewer_id: None,
            since: now_secs(),
            epoch: 0,
            reason: String::new(),
        }
    }
}

/// What a single-use `/api/display/ws` ticket admits: the profile home whose RFB socket the
/// viewer may dial and the viewer id its lease belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayTicketInfo {
    pub hermes_home: String,
    pub viewer_id: String,
}

#[derive(Clone, Debug)]
struct DisplayTicket {
    expires_at: f64,
    info: DisplayTicketInfo,
}

const DISPLAY_TICKET_TTL_SECONDS: f64 = 30.0;

#[derive(Clone, Debug, Default)]
pub(crate) struct DisplayRuntimeState {
    lease: Lease,
    viewers: HashMap<Option<u64>, HashSet<String>>,
    tickets: HashMap<String, DisplayTicket>,
}

impl DisplayRuntimeState {
    /// Mint a single-use 30s ticket pinned to this profile home + viewer id.
    pub(crate) fn mint_ticket(&mut self, profile_root: &Path, viewer_id: &str) -> String {
        let now = now_secs();
        self.tickets.retain(|_, ticket| ticket.expires_at > now);
        let ticket = format!("display_{}", uuid::Uuid::new_v4().simple());
        self.tickets.insert(
            ticket.clone(),
            DisplayTicket {
                expires_at: now + DISPLAY_TICKET_TTL_SECONDS,
                info: DisplayTicketInfo {
                    hermes_home: profile_root.display().to_string(),
                    viewer_id: viewer_id.to_owned(),
                },
            },
        );
        ticket
    }

    /// Consume a display ticket once; expired/unknown tickets answer None.
    pub(crate) fn consume_ticket(&mut self, ticket: &str) -> Option<DisplayTicketInfo> {
        let now = now_secs();
        self.tickets.retain(|_, record| record.expires_at > now);
        let record = self.tickets.remove(ticket)?;
        (record.expires_at > now).then_some(record.info)
    }
}

fn viewer_hash(viewer_id: &str) -> String {
    let digest = Sha256::digest(viewer_id.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    hex[..12].to_owned()
}

fn lease_public(lease: &Lease) -> Value {
    let viewer_hash = if lease.holder == "human" {
        lease
            .viewer_id
            .as_deref()
            .map(viewer_hash)
            .map(Value::String)
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    json!({
        "holder": lease.holder,
        "viewer_id": null,
        "viewer_hash": viewer_hash,
        "since": lease.since,
        "epoch": lease.epoch,
        "reason": lease.reason,
    })
}

fn profile_key(profile_root: &Path) -> String {
    profile_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("default")
        .to_owned()
}

fn profile_name(profile_root: &Path, params: &Map<String, Value>) -> String {
    params
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|profile| !profile.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| profile_key(profile_root))
}

fn snapshot(
    profile_root: &Path,
    params: &Map<String, Value>,
    lease: &Lease,
    runtime: Value,
) -> Value {
    let key = profile_key(profile_root);
    let name = profile_name(profile_root, params);
    let mut map = Map::new();
    map.insert("profile".to_owned(), json!(name));
    map.insert("supported".to_owned(), json!(false));
    map.insert("installed".to_owned(), json!(false));
    map.insert("missing".to_owned(), json!([]));
    map.insert("running".to_owned(), json!(false));
    map.insert("pid".to_owned(), Value::Null);
    map.insert("display".to_owned(), Value::Null);
    map.insert("socket".to_owned(), Value::Null);
    map.insert("geometry".to_owned(), json!("1280x800"));
    map.insert("install_command".to_owned(), Value::Null);
    map.insert("browser".to_owned(), Value::Null);
    map.insert("blocker".to_owned(), Value::Null);
    map.insert("memory_available_mb".to_owned(), Value::Null);
    map.insert("memory_limit_mb".to_owned(), Value::Null);
    map.insert("placement".to_owned(), json!("gateway"));
    map.insert("image_switch".to_owned(), Value::Null);
    if let Value::Object(runtime) = runtime {
        for (key, value) in runtime {
            if key == "lease" || key == "profile_key" {
                continue;
            }
            map.insert(key, value);
        }
    }
    map.insert("lease".to_owned(), lease_public(lease));
    map.insert("profile_key".to_owned(), json!(key));
    Value::Object(map)
}

fn display_error(message: impl Into<String>) -> RpcError {
    RpcError::new(E_DISPLAY, message.into())
}

fn viewer_mismatch(message: impl Into<String>) -> RpcError {
    display_error(message).with_data(json!({"code": "viewer_mismatch"}))
}

fn mint_viewer_id(
    state: &mut DisplayRuntimeState,
    peer_id: Option<u64>,
    requested: &str,
) -> String {
    if !requested.is_empty()
        && state
            .viewers
            .get(&peer_id)
            .is_some_and(|ids| ids.contains(requested))
    {
        return requested.to_owned();
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    state.viewers.entry(peer_id).or_default().insert(id.clone());
    id
}

fn caller_minted(state: &DisplayRuntimeState, peer_id: Option<u64>, viewer_id: &str) -> bool {
    state
        .viewers
        .get(&peer_id)
        .is_some_and(|ids| ids.contains(viewer_id))
}

fn lease_event(profile_root: &Path, lease: &Lease) -> Value {
    json!({
        "profile_key": profile_key(profile_root),
        "lease": lease_public(lease),
    })
}

fn release_to_agent(state: &mut DisplayRuntimeState, reason: &str) {
    state.lease = Lease {
        holder: "agent",
        viewer_id: None,
        since: now_secs(),
        epoch: state.lease.epoch.saturating_add(1),
        reason: reason.to_owned(),
    };
}

pub(crate) fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
    state: &mut DisplayRuntimeState,
    backend: Option<&dyn DisplayBackend>,
    peer_id: Option<u64>,
) -> Result<(Value, Option<Value>), RpcError> {
    let fallback = UnsupportedDisplayBackend;
    let backend = backend.unwrap_or(&fallback);
    match method {
        "display.status" => {
            let runtime = backend.status(profile_root).map_err(display_error)?;
            Ok((snapshot(profile_root, params, &state.lease, runtime), None))
        }
        "display.thumbnail" => {
            if state.lease.holder == "human" {
                return Ok((
                    json!({"data_url": null, "suppressed": "human_has_control"}),
                    None,
                ));
            }
            let epoch = state.lease.epoch;
            let data_url = backend.thumbnail(profile_root).map_err(display_error)?;
            if state.lease.epoch != epoch || state.lease.holder == "human" {
                return Ok((
                    json!({"data_url": null, "suppressed": "human_has_control"}),
                    None,
                ));
            }
            Ok((json!({"data_url": data_url}), None))
        }
        "display.start" => {
            let runtime = backend.start(profile_root).map_err(display_error)?;
            Ok((snapshot(profile_root, params, &state.lease, runtime), None))
        }
        "display.stop" => {
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut event = None;
            if state.lease.holder == "human" {
                if !force {
                    return Err(viewer_mismatch(
                        "a human holds this screen; pass force: true to stop it anyway",
                    ));
                }
                release_to_agent(state, "");
                event = Some(lease_event(profile_root, &state.lease));
            }
            let stopped = backend.stop(profile_root).map_err(display_error)?;
            let runtime = backend.status(profile_root).map_err(display_error)?;
            let mut result = snapshot(profile_root, params, &state.lease, runtime);
            if let Some(object) = result.as_object_mut() {
                object.insert("stopped".to_owned(), json!(stopped));
            }
            Ok((result, event))
        }
        "display.observe" => {
            if !backend.observe_ready(profile_root) {
                return Err(display_error(
                    "this profile's Bot Desktop is not running; call display.start first",
                ));
            }
            let requested = params
                .get("viewer_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            let viewer_id = mint_viewer_id(state, peer_id, &requested);
            let ticket = state.mint_ticket(profile_root, &viewer_id);
            let runtime = backend.status(profile_root).map_err(display_error)?;
            let mut result = snapshot(profile_root, params, &state.lease, runtime);
            if let Some(object) = result.as_object_mut() {
                object.insert("ticket".to_owned(), json!(ticket));
                object.insert("path".to_owned(), json!("/api/display/ws"));
                object.insert("viewer_id".to_owned(), json!(viewer_id));
            }
            Ok((result, None))
        }
        "display.install" => {
            let command = backend.install(profile_root).map_err(display_error)?;
            let Some(command) = command else {
                return Err(display_error(
                    "no supported package manager (apt-get, dnf, pacman) on this host",
                ));
            };
            Ok((
                json!({
                    "started": true,
                    "command": command,
                    "profile_key": profile_key(profile_root),
                }),
                None,
            ))
        }
        "display.switchSandboxImage" => {
            let approve = params
                .get("approve")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let image = backend
                .switch_sandbox_image(profile_root, approve)
                .map_err(display_error)?;
            let runtime = backend.status(profile_root).map_err(display_error)?;
            let mut result = snapshot(profile_root, params, &state.lease, runtime);
            if let Some(object) = result.as_object_mut() {
                object.insert("docker_image".to_owned(), json!(image));
            }
            Ok((result, None))
        }
        "display.lease.acquire" => {
            let viewer_id = params
                .get("viewer_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            if viewer_id.is_empty() {
                return Err(display_error("viewer_id required"));
            }
            if !caller_minted(state, peer_id, &viewer_id) {
                return Err(viewer_mismatch(
                    "viewer_id was not minted for this connection; call display.observe first",
                ));
            }
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            state.lease = Lease {
                holder: "human",
                viewer_id: Some(viewer_id),
                since: now_secs(),
                epoch: state.lease.epoch.saturating_add(1),
                reason,
            };
            let lease = lease_public(&state.lease);
            let event = lease_event(profile_root, &state.lease);
            Ok((json!({"lease": lease}), Some(event)))
        }
        "display.lease.release" => {
            let viewer_id = params
                .get("viewer_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|viewer_id| !viewer_id.is_empty())
                .map(str::to_owned);
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(viewer_id) = viewer_id.as_deref()
                && !caller_minted(state, peer_id, viewer_id)
            {
                return Err(viewer_mismatch(
                    "viewer_id was not minted for this connection; call display.observe first",
                ));
            }
            if state.lease.holder == "human" {
                let allowed = force
                    || viewer_id.as_deref().is_some_and(|viewer_id| {
                        state.lease.viewer_id.as_deref() == Some(viewer_id)
                    });
                if !allowed {
                    return Err(viewer_mismatch(
                        "a human holds this screen; pass force: true to stop it anyway",
                    ));
                }
                release_to_agent(state, "");
                let lease = lease_public(&state.lease);
                let event = lease_event(profile_root, &state.lease);
                return Ok((json!({"lease": lease}), Some(event)));
            }
            Ok((json!({"lease": lease_public(&state.lease)}), None))
        }
        _ => Err(RpcError::new(
            crate::protocol::METHOD_NOT_FOUND,
            crate::protocol::unknown_method_message(method),
        )),
    }
}

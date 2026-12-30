//! Hermes self-update dashboard routes (`/api/hermes/update`, `/api/hermes/update/check`,
//! `/api/hermes/update/receipt`).
//!
//! Bounded port of the update routes in `hermes_cli/web_routers/actions.py` +
//! `hermes_cli/update_contract.py` + `hermes_cli/update_receipt.py`: commit-build / managed-runtime
//! / docker / apt / nix admission refusals, git-only in-place apply, update-availability checks
//! with held/rollback release wording and bounded commit rows, and receipt summary/full reads from
//! `<home>/logs/update_receipts/latest.json`. Admission policy, source check (network), detached
//! spawn, running-update registry and receipt storage are injectable through [`UpdateRuntime`];
//! tests inject deterministic fakes. Refusals still write a minimal `refused` receipt best-effort
//! and return HTTP 200 with `{ok:false, ...}` like upstream. No request path can raise an
//! unredacted string; no update is spawned for a refused install.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{audit, json_error, redact::redact_bounded_line, scope};

pub(in crate::api_server::dashboard) const COMMIT_BUILD_UPDATE_MESSAGE: &str =
    "This build doesn't get updates. Ask the developer who gave it to you for a new build.";
pub(in crate::api_server::dashboard) const MANAGED_EXTERNALLY_MESSAGE: &str =
    "Hermes updates are managed outside this dashboard in containerized environments.";
const DOCKER_UPDATE_MESSAGE: &str = "Hermes is image-managed for Docker; update by pulling a fresh image:\n  docker pull nousresearch/hermes-agent:latest\n  # then restart your container";
const NIX_UPDATE_MESSAGE: &str =
    "Hermes is managed by Nix; update it through your Nix profile or system configuration.";
const APT_UPDATE_MESSAGE: &str = "Hermes is managed by Termux APT; run `pkg upgrade hermes-agent`.";

#[derive(Clone, Debug, Default)]
pub(in crate::api_server::dashboard) struct UpdateCheck {
    pub(in crate::api_server::dashboard) behind: Option<i64>,
    pub(in crate::api_server::dashboard) held: Option<String>,
    pub(in crate::api_server::dashboard) rollback: bool,
    pub(in crate::api_server::dashboard) source_version: Option<String>,
    pub(in crate::api_server::dashboard) channel: Option<String>,
    pub(in crate::api_server::dashboard) branch: Option<String>,
    pub(in crate::api_server::dashboard) commits: Vec<Value>,
}

#[derive(Clone, Debug)]
pub(in crate::api_server::dashboard) enum UpdateAdmission {
    Allowed,
    Refused {
        code: String,
        message: String,
        update_command: String,
    },
}

/// Injectable seam for update policy, checks, spawn and receipts.
pub(in crate::api_server::dashboard) trait UpdateRuntime:
    Send + Sync
{
    fn admission(&self, _profile_root: &Path) -> UpdateAdmission {
        UpdateAdmission::Allowed
    }

    fn managed_externally(&self) -> bool {
        false
    }

    fn install_method(&self, _profile_root: &Path) -> String {
        "git".to_owned()
    }

    fn current_version(&self) -> String {
        super::VERSION.to_owned()
    }

    fn check(&self, _profile_root: &Path, _force: bool) -> Option<UpdateCheck> {
        None
    }

    fn running_update(&self) -> Option<(u32, Option<String>)> {
        None
    }

    fn spawn_update(&self, profile_root: &Path, _action_id: &str) -> Result<u32, String> {
        spawn_update_process(profile_root)
    }

    fn record_refusal(&self, profile_root: &Path, code: &str, message: &str, update_command: &str) {
        write_refusal_receipt(profile_root, code, message, update_command);
    }

    fn read_latest_receipt(&self, profile_root: &Path) -> Option<Value> {
        read_latest_receipt(profile_root)
    }
}

pub(in crate::api_server::dashboard) fn default_update_runtime() -> std::sync::Arc<dyn UpdateRuntime>
{
    std::sync::Arc::new(DefaultUpdateRuntime)
}

pub(super) struct DefaultUpdateRuntime;

fn project_root(profile_root: &Path) -> PathBuf {
    if let Some(root) = std::env::var_os("HERMES_PROJECT_ROOT")
        && !root.is_empty()
    {
        return PathBuf::from(root);
    }
    scope::state_root(profile_root)
}

fn install_method_stamp(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let method = text
        .trim_start_matches('\u{feff}')
        .trim()
        .to_ascii_lowercase();
    matches!(
        method.as_str(),
        "apt" | "docker" | "nix" | "nixos" | "home-manager" | "git" | "unknown"
    )
    .then_some(method)
}

fn detect_install_method(profile_root: &Path) -> String {
    if let Ok(explicit) = std::env::var("HERMES_INSTALL_METHOD") {
        let method = explicit.trim().to_ascii_lowercase();
        if !method.is_empty() {
            return method;
        }
    }
    let root = project_root(profile_root);
    if let Some(method) = install_method_stamp(&root.join(".install_method")) {
        return method;
    }
    if let Some(method) = install_method_stamp(&profile_root.join(".install_method")) {
        return method;
    }
    if std::env::var("HERMES_MANAGED_SYSTEM")
        .ok()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return "managed".to_owned();
    }
    let resolved = root.canonicalize().unwrap_or(root.clone());
    if resolved.to_string_lossy().starts_with("/nix/store/") {
        return "nix".to_owned();
    }
    let git = root.join(".git");
    if git.is_dir()
        || std::fs::read_to_string(&git).ok().is_some_and(|text| {
            text.trim_start_matches('\u{feff}')
                .trim()
                .starts_with("gitdir:")
        })
    {
        return "git".to_owned();
    }
    "unknown".to_owned()
}

fn is_commit_build(profile_root: &Path) -> bool {
    let root = project_root(profile_root);
    let text = std::fs::read_to_string(root.join("install-stamp.json")).ok();
    let Some(text) = text else {
        return false;
    };
    serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
        .ok()
        .and_then(|value| {
            value
                .get("source")
                .and_then(Value::as_str)
                .map(|source| source == "commit-build")
        })
        .unwrap_or(false)
}

fn recommended_update_command_for_method(method: &str) -> String {
    match method {
        "docker" => "docker pull nousresearch/hermes-agent:latest".to_owned(),
        "apt" => "pkg upgrade hermes-agent".to_owned(),
        "nix" | "nixos" | "home-manager" => "nix profile upgrade hermes-agent".to_owned(),
        _ => "hermes update".to_owned(),
    }
}

fn refusal_for_method(method: &str) -> Option<(String, String, String)> {
    let command = recommended_update_command_for_method(method);
    match method {
        "docker" => Some((
            "docker_update_unsupported".to_owned(),
            DOCKER_UPDATE_MESSAGE.to_owned(),
            command,
        )),
        "apt" => Some((
            "apt_update_required".to_owned(),
            APT_UPDATE_MESSAGE.to_owned(),
            command,
        )),
        "nix" | "nixos" | "home-manager" => Some((
            "nix_update_unsupported".to_owned(),
            NIX_UPDATE_MESSAGE.to_owned(),
            command,
        )),
        _ => None,
    }
}

impl UpdateRuntime for DefaultUpdateRuntime {
    fn admission(&self, profile_root: &Path) -> UpdateAdmission {
        if is_commit_build(profile_root) {
            return UpdateAdmission::Refused {
                code: "commit-build".to_owned(),
                message: COMMIT_BUILD_UPDATE_MESSAGE.to_owned(),
                update_command: String::new(),
            };
        }
        if self.managed_externally() {
            return UpdateAdmission::Refused {
                code: "dashboard_update_managed_externally".to_owned(),
                message: format!(
                    "{MANAGED_EXTERNALLY_MESSAGE} The built-in local updater is disabled here."
                ),
                update_command: String::new(),
            };
        }
        let method = detect_install_method(profile_root);
        match refusal_for_method(&method) {
            Some((code, message, update_command)) => UpdateAdmission::Refused {
                code,
                message,
                update_command,
            },
            None => UpdateAdmission::Allowed,
        }
    }

    fn managed_externally(&self) -> bool {
        std::env::var("HERMES_DASHBOARD_UPDATE_MANAGED_EXTERNALLY")
            .ok()
            .is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
    }

    fn install_method(&self, profile_root: &Path) -> String {
        detect_install_method(profile_root)
    }
}

fn spawn_update_process(profile_root: &Path) -> Result<u32, String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = std::process::Command::new(executable);
    let profile = profile_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty());
    if let Some(profile) = profile
        && profile != "default"
    {
        command.arg("-p").arg(profile);
    }
    command
        .arg("update")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
        .spawn()
        .map(|child| child.id())
        .map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// Receipts
// ---------------------------------------------------------------------------

fn receipt_dir(profile_root: &Path) -> PathBuf {
    scope::state_root(profile_root)
        .join("logs")
        .join("update_receipts")
}

fn read_latest_receipt(profile_root: &Path) -> Option<Value> {
    let path = receipt_dir(profile_root).join("latest.json");
    let text = std::fs::read_to_string(path).ok()?;
    let value = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok()?;
    value.is_object().then_some(value)
}

fn write_private_json(path: &Path, value: &Value) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "receipt path has no parent".to_owned())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    temp.write_all(&bytes)
        .and_then(|()| temp.write_all(b"\n"))
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    temp.persist(path)
        .map_err(|error| error.error.to_string())?;
    Ok(())
}

fn write_refusal_receipt(profile_root: &Path, code: &str, message: &str, update_command: &str) {
    let now = chrono::Utc::now().to_rfc3339();
    let detail = if update_command.is_empty() {
        format!("not updatable in place ({code}); {message}")
    } else {
        format!("not updatable in place ({code}); use: {update_command}")
    };
    let receipt = json!({
        "schema": 1,
        "started_at": now,
        "finished_at": now,
        "argv": [],
        "pid": std::process::id(),
        "outcome": "refused",
        "update_id": uuid::Uuid::new_v4().simple().to_string(),
        "action_id": Value::Null,
        "pre_update": {},
        "post_update": {},
        "steps": [{
            "name": "admission",
            "ok": false,
            "detail": detail,
            "at": now,
        }],
        "skips": [],
        "gateway_restart": {},
        "fleet": [],
        "stop_reason": code,
    });
    let dir = receipt_dir(profile_root);
    let _ = std::fs::create_dir_all(&dir);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let _ = write_private_json(
        &dir.join(format!("update_{stamp}_{}.json", std::process::id())),
        &receipt,
    );
    let _ = write_private_json(&dir.join("latest.json"), &receipt);
}

fn latest_receipt_summary(receipt: &Value) -> Value {
    let post = receipt.get("post_update").and_then(Value::as_object);
    let pre_sha = receipt
        .get("pre_update")
        .and_then(|pre| pre.get("sha"))
        .cloned()
        .unwrap_or(Value::Null);
    let fleet_states: Vec<String> = receipt
        .get("fleet")
        .and_then(Value::as_array)
        .map(|entries| {
            let mut states: Vec<String> = entries
                .iter()
                .filter_map(|entry| entry.get("state").and_then(Value::as_str))
                .map(str::to_owned)
                .collect();
            states.sort();
            states.dedup();
            states
        })
        .unwrap_or_default();
    let followups: Vec<Value> = receipt
        .get("followups")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .map(|entry| {
                    let step = entry.get("step").and_then(Value::as_str).unwrap_or("");
                    let reason = entry.get("reason").and_then(Value::as_str).unwrap_or("");
                    json!({"step": step, "reason": reason})
                })
                .collect()
        })
        .unwrap_or_default();
    let user_action = receipt
        .get("user_action")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "outcome": receipt.get("outcome").cloned().unwrap_or(Value::Null),
        "started_at": receipt.get("started_at").cloned().unwrap_or(Value::Null),
        "finished_at": receipt.get("finished_at").cloned().unwrap_or(Value::Null),
        "action_id": receipt.get("action_id").cloned().unwrap_or(Value::Null),
        "pre_sha": pre_sha,
        "post_sha": post.map(|post| post.get("sha").cloned().unwrap_or(Value::Null)).unwrap_or(Value::Null),
        "post_version": post.map(|post| post.get("version").cloned().unwrap_or(Value::Null)).unwrap_or(Value::Null),
        "fleet_states": fleet_states,
        "followups": followups,
        "user_action": user_action,
    })
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn random_action_id() -> String {
    let mut out = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    out.truncate(32);
    out
}

fn source_release_label(status: &UpdateCheck) -> String {
    let version = status.source_version.as_deref().unwrap_or("").trim();
    format!(
        "{} release{}",
        status.channel.as_deref().unwrap_or("stable"),
        if version.is_empty() {
            String::new()
        } else {
            format!(" v{version}")
        }
    )
}

fn refused_update_response(
    runtime: &dyn UpdateRuntime,
    profile_root: &Path,
    code: &str,
    message: &str,
    update_command: &str,
) -> Response {
    runtime.record_refusal(profile_root, code, message, update_command);
    audit::log(
        profile_root,
        "hermes_update_refused",
        &[("code", json!(code))],
    );
    Json(json!({
        "ok": false,
        "pid": Value::Null,
        "name": "hermes-update",
        "error": code,
        "message": message,
        "update_command": update_command,
    }))
    .into_response()
}

/// `POST /api/hermes/update`.
pub(super) async fn update_hermes(
    State(state): State<GatewayState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let profile_root = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved.root,
        Err(response) => return response,
    };
    let runtime = state.dashboard.update_runtime();
    let admission = runtime.admission(&profile_root);
    if let UpdateAdmission::Refused {
        code,
        message,
        update_command,
    } = admission
    {
        return refused_update_response(
            runtime.as_ref(),
            &profile_root,
            &code,
            &message,
            &update_command,
        );
    }
    if let Some((pid, action_id)) = runtime.running_update() {
        let mut payload = json!({
            "ok": true,
            "pid": pid,
            "name": "hermes-update",
            "already_running": true,
        });
        if let Some(action_id) = action_id {
            payload["action_id"] = json!(action_id);
        }
        return Json(payload).into_response();
    }
    let action_id = random_action_id();
    let spawn_runtime = std::sync::Arc::clone(&runtime);
    let spawn_root = profile_root.clone();
    let spawn_action_id = action_id.clone();
    let spawned = tokio::task::spawn_blocking(move || {
        spawn_runtime.spawn_update(&spawn_root, &spawn_action_id)
    })
    .await;
    match spawned {
        Ok(Ok(pid)) => {
            audit::log(
                &profile_root,
                "hermes_update",
                &[
                    ("action", json!("spawn")),
                    ("pid", json!(pid)),
                    ("action_id", json!(action_id)),
                    ("at", json!(now_secs())),
                ],
            );
            Json(json!({
                "ok": true,
                "pid": pid,
                "name": "hermes-update",
                "action_id": action_id,
            }))
            .into_response()
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "Failed to start update: {}",
                redact_bounded_line(&error, 300)
            ),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to start update: launcher task failed",
        ),
    }
}

/// `GET /api/hermes/update/check`.
pub(super) async fn check_update(
    State(state): State<GatewayState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let profile_root = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved.root,
        Err(response) => return response,
    };
    let force = query.get("force").is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    });
    let runtime = state.dashboard.update_runtime();
    let current_version = runtime.current_version();
    if is_commit_build(&profile_root) {
        return Json(json!({
            "install_method": "desktop-app",
            "current_version": current_version,
            "behind": Value::Null,
            "update_available": false,
            "can_apply": false,
            "update_command": "",
            "message": COMMIT_BUILD_UPDATE_MESSAGE,
        }))
        .into_response();
    }
    if runtime.managed_externally() {
        return Json(json!({
            "install_method": "managed-runtime",
            "current_version": current_version,
            "behind": Value::Null,
            "update_available": false,
            "can_apply": false,
            "update_command": "",
            "message": MANAGED_EXTERNALLY_MESSAGE,
        }))
        .into_response();
    }
    let install_method = runtime.install_method(&profile_root);
    let update_command = recommended_update_command_for_method(&install_method);
    let mut payload = Map::new();
    payload.insert("install_method".to_owned(), json!(install_method));
    payload.insert("current_version".to_owned(), json!(current_version));
    payload.insert("behind".to_owned(), Value::Null);
    payload.insert("update_available".to_owned(), json!(false));
    payload.insert("can_apply".to_owned(), json!(install_method == "git"));
    payload.insert("update_command".to_owned(), json!(update_command));
    payload.insert("message".to_owned(), Value::Null);
    if let Some((_code, message, _command)) = refusal_for_method(&install_method) {
        payload.insert("message".to_owned(), json!(message));
        return Json(Value::Object(payload)).into_response();
    }
    let check_runtime = std::sync::Arc::clone(&runtime);
    let check_root = profile_root.clone();
    let status = tokio::task::spawn_blocking(move || check_runtime.check(&check_root, force))
        .await
        .ok()
        .flatten();
    let Some(status) = status else {
        payload.insert(
            "message".to_owned(),
            json!("Couldn't reach the update source — try again later."),
        );
        return Json(Value::Object(payload)).into_response();
    };
    payload.insert(
        "behind".to_owned(),
        status.behind.map_or(Value::Null, |behind| json!(behind)),
    );
    match status.behind {
        None => {
            payload.insert(
                "message".to_owned(),
                json!("Couldn't reach the update source — try again later."),
            );
        }
        Some(0) if status.held.is_some() => {
            let label = source_release_label(&status);
            payload.insert(
                "held".to_owned(),
                status.held.clone().map_or(Value::Null, Value::String),
            );
            payload.insert(
                "source_version".to_owned(),
                status
                    .source_version
                    .clone()
                    .map_or(Value::Null, Value::String),
            );
            payload.insert(
                "message".to_owned(),
                json!(format!(
                    "This build is newer than {label}, which predates the gateway runtime its sessions use. It stays on this build until a newer release ships."
                )),
            );
        }
        Some(0) => {
            payload.insert("message".to_owned(), json!("You're on the latest version."));
        }
        Some(_) => {
            payload.insert("update_available".to_owned(), json!(true));
            if status.rollback {
                let label = source_release_label(&status);
                payload.insert(
                    "rollback_to".to_owned(),
                    status
                        .source_version
                        .clone()
                        .map_or(Value::Null, Value::String),
                );
                payload.insert(
                    "message".to_owned(),
                    json!(format!(
                        "This build is newer than {label}. Updating moves it back to that release."
                    )),
                );
            }
            payload.insert(
                "channel".to_owned(),
                status.channel.clone().map_or(Value::Null, Value::String),
            );
            payload.insert(
                "branch".to_owned(),
                status.branch.clone().map_or(Value::Null, Value::String),
            );
            payload.insert(
                "source_version".to_owned(),
                status
                    .source_version
                    .clone()
                    .map_or(Value::Null, Value::String),
            );
            let commits: Vec<Value> = status
                .commits
                .iter()
                .take(20)
                .map(|row| {
                    let sha = row
                        .get("sha")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .chars()
                        .take(7)
                        .collect::<String>();
                    let at_ms = row.get("at").and_then(Value::as_i64).unwrap_or(0);
                    json!({
                        "sha": sha,
                        "summary": row.get("summary").cloned().unwrap_or(Value::Null),
                        "author": row.get("author").cloned().unwrap_or(Value::Null),
                        "at": at_ms / 1000,
                    })
                })
                .collect();
            payload.insert("commits".to_owned(), Value::Array(commits));
        }
    }
    Json(Value::Object(payload)).into_response()
}

/// `GET /api/hermes/update/receipt`.
pub(super) async fn get_update_receipt(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    let runtime = state.dashboard.update_runtime();
    let receipt = tokio::task::spawn_blocking(move || runtime.read_latest_receipt(&root))
        .await
        .ok()
        .flatten();
    let Some(receipt) = receipt else {
        return json_error(
            StatusCode::NOT_FOUND,
            "No update receipt found (no `hermes update` run recorded).",
        );
    };
    let summary = latest_receipt_summary(&receipt);
    Json(json!({"receipt": receipt, "summary": summary})).into_response()
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/hermes/update", post(update_hermes))
        .route("/api/hermes/update/check", get(check_update))
        .route("/api/hermes/update/receipt", get(get_update_receipt))
}

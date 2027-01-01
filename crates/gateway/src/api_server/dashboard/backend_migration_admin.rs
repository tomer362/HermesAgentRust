//! Gateway multiplexer and backend-migration dashboard routes.
//!
//! Bounded port of `hermes_cli/web_routers/actions.py` (`GET /api/gateway/migrate/plan`,
//! `POST /api/gateway/migrate`) and `hermes_cli/web_routers/backend_migration.py`
//! (`GET /api/gateway/migrate/backends/{plan,status}`, `POST /api/gateway/migrate/backends/{apply,restore}`).
//! The backend scan, liveness probe and detached launcher are injectable through
//! [`MigrationHost`]; manifest/refusal/log reads are real file reads under the target profile home
//! (`backend_migration.json`, `backend_migration/detached-refused.json`,
//! `logs/backend-migration.log`). Every apply/restore refusal is fail-closed: unknown profile 404,
//! unreadable manifest / live run / unfinished run / plan drift / unsupported / blockers all answer
//! 409 with upstream error codes and start nothing. Responses carry key names only, never argv/cwd
//! or environment, and scrub this home's `HERMES_DASHBOARD_*` values and URL userinfo.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hermes_config::document;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::super::GatewayState;
use super::{audit, json_error, scope};

const MANIFEST_NAME: &str = "backend_migration.json";
const REFUSED_NAME: &str = "detached-refused.json";
const MULTIPLEX_MANIFEST_NAME: &str = "gateway_migration.json";
const ACTION_NAME: &str = "gateway-migrate-backends";
const LOG_TAIL_LINES: usize = 40;
const MAX_LOG_BYTES: u64 = 256 * 1024;
const SECRET_PREFIX: &str = "HERMES_DASHBOARD_";
const TOKEN_KEY: &str = "expect_token";
const ROLLBACK_SUFFIXES: [&str; 2] = ["; rolled back", "; rollback incomplete"];

#[derive(Clone, Debug, Default)]
pub(in crate::api_server::dashboard) struct BackendApplyRequest {
    pub(in crate::api_server::dashboard) address: Option<String>,
    pub(in crate::api_server::dashboard) keep_webapp_address: bool,
    pub(in crate::api_server::dashboard) force_interrupt: bool,
    pub(in crate::api_server::dashboard) expect: Option<String>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(in crate::api_server::dashboard) enum MigrationLaunchOutcome {
    Started {
        pid: Option<u32>,
    },
    Unconfirmed {
        pid: Option<u32>,
        exit_code: Option<i32>,
    },
    Busy {
        pid: Option<u32>,
    },
    Refused {
        pid: Option<u32>,
        message: String,
        exit_code: Option<i32>,
    },
    Unsupported {
        pid: Option<u32>,
        exit_code: Option<i32>,
    },
    SpawnFailed {
        message: String,
    },
}

/// Injectable seam for host backend discovery, plan building, process liveness and detached runs.
pub(in crate::api_server::dashboard) trait MigrationHost:
    Send + Sync
{
    /// Raw backend plan (`BackendPlan.to_dict()` fields). The route adds `text`/`expect_token`/`found`
    /// and strips secret-bearing fields from the view.
    fn backend_plan(
        &self,
        profile_root: &Path,
        profile: Option<&str>,
        request: &BackendApplyRequest,
    ) -> Value;

    fn backend_report(&self, profile_root: &Path) -> Vec<Value> {
        let _ = profile_root;
        Vec::new()
    }

    fn backend_same_process(
        &self,
        profile_root: &Path,
        pid: Option<i64>,
        start_time: Option<f64>,
    ) -> bool {
        let _ = (profile_root, pid, start_time);
        false
    }

    fn launcher_busy(&self, profile_root: &Path) -> bool {
        let _ = profile_root;
        false
    }

    fn launch_backend(
        &self,
        profile_root: &Path,
        profile: Option<&str>,
        mode: &str,
        request: &BackendApplyRequest,
    ) -> MigrationLaunchOutcome;

    fn multiplex_plan(&self, profile_root: &Path) -> Value;

    fn launch_multiplex(
        &self,
        profile_root: &Path,
        profile: Option<&str>,
    ) -> MigrationLaunchOutcome;

    fn now(&self) -> f64 {
        now_epoch()
    }
}

pub(in crate::api_server::dashboard) fn default_migration_host() -> std::sync::Arc<dyn MigrationHost>
{
    std::sync::Arc::new(DefaultMigrationHost)
}

pub(super) struct DefaultMigrationHost;

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn spawn_detached(executable: PathBuf, args: &[String]) -> MigrationLaunchOutcome {
    let mut command = std::process::Command::new(executable);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match command.spawn() {
        Ok(child) => MigrationLaunchOutcome::Started {
            pid: Some(child.id()),
        },
        Err(error) => MigrationLaunchOutcome::SpawnFailed {
            message: error.to_string(),
        },
    }
}

fn profile_selector(profile: Option<&str>) -> Vec<String> {
    profile
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| vec!["-p".to_owned(), name.to_owned()])
        .unwrap_or_default()
}

impl MigrationHost for DefaultMigrationHost {
    fn backend_plan(
        &self,
        profile_root: &Path,
        _profile: Option<&str>,
        request: &BackendApplyRequest,
    ) -> Value {
        let done = read_manifest(profile_root)
            .ok()
            .flatten()
            .is_some_and(|manifest| manifest.get("state").and_then(Value::as_str) == Some("done"));
        if done {
            return json!({
                "home": profile_root.display().to_string(),
                "old_backend": null,
                "old_address": null,
                "new_address": null,
                "keep_webapp_address": request.keep_webapp_address,
                "copy_env_keys": [],
                "generate_secret": false,
                "public_url": null,
                "auth_before": null,
                "gateway": {},
                "linger": null,
                "webapp_bundle_missing": null,
                "running_turns": 0,
                "blockers": [],
                "forceable_blockers": [],
                "takes_over": [],
                "unsupported": [],
                "notices": [],
                "nothing_to_do": true,
            });
        }
        json!({
            "home": profile_root.display().to_string(),
            "old_backend": null,
            "old_address": null,
            "new_address": null,
            "keep_webapp_address": request.keep_webapp_address,
            "copy_env_keys": [],
            "generate_secret": false,
            "public_url": null,
            "auth_before": null,
            "gateway": {},
            "linger": null,
            "webapp_bundle_missing": null,
            "running_turns": 0,
            "blockers": [],
            "forceable_blockers": [],
            "takes_over": [],
            "unsupported": [],
            "notices": ["No old backend scanner is configured for this host."],
            "nothing_to_do": true,
        })
    }

    fn launch_backend(
        &self,
        _profile_root: &Path,
        profile: Option<&str>,
        mode: &str,
        request: &BackendApplyRequest,
    ) -> MigrationLaunchOutcome {
        let Ok(executable) = std::env::current_exe() else {
            return MigrationLaunchOutcome::SpawnFailed {
                message: "resolve hermes executable".to_owned(),
            };
        };
        let mut args = profile_selector(profile);
        args.extend(["gateway", "migrate", "--backends"].map(str::to_owned));
        if mode == "restore" {
            args.extend(["--restore", "--yes", "--detach", "--json"].map(str::to_owned));
        } else {
            args.extend(["--apply", "--yes", "--detach", "--json"].map(str::to_owned));
            if let Some(address) = &request.address {
                args.push("--address".to_owned());
                args.push(address.clone());
            }
            if let Some(expect) = &request.expect {
                args.push("--expect".to_owned());
                args.push(expect.clone());
            }
            if request.keep_webapp_address {
                args.push("--keep-webapp-address".to_owned());
            }
            if request.force_interrupt {
                args.push("--force-interrupt".to_owned());
            }
        }
        spawn_detached(executable, &args)
    }

    fn multiplex_plan(&self, profile_root: &Path) -> Value {
        let root = scope::state_root(profile_root);
        let mut profiles: Vec<(String, PathBuf)> = Vec::new();
        let default_config = root.join("config.yaml");
        let served_name = profile_root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("default")
            .to_owned();
        if default_config.is_file() || root == profile_root {
            profiles.push(("default".to_owned(), root.clone()));
        } else {
            profiles.push((served_name, profile_root.to_path_buf()));
        }
        if let Ok(entries) = std::fs::read_dir(root.join("profiles")) {
            let mut named: Vec<(String, PathBuf)> = entries
                .flatten()
                .filter(|entry| entry.path().is_dir())
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.')
                        || profiles.iter().any(|(_, home)| home == &entry.path())
                    {
                        return None;
                    }
                    Some((name, entry.path()))
                })
                .collect();
            named.sort_by(|left, right| left.0.cmp(&right.0));
            profiles.extend(named);
        }
        let profile_rows: Vec<Value> = profiles
            .iter()
            .map(|(name, home)| {
                json!({
                    "profile": name,
                    "home": home.display().to_string(),
                    "pid": null,
                    "service": null,
                    "services": [],
                    "run_as_user": null,
                    "uid": null,
                    "runtime_home": null,
                })
            })
            .collect();
        let multiplex_flag_on = document::parse_document(
            &hermes_config::profile_config::read_config(&root).unwrap_or_default(),
        )
        .ok()
        .and_then(|config| {
            config
                .get("gateway")
                .and_then(|gateway| gateway.get("multiplex_profiles"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);
        let live_served: Option<Vec<String>> =
            std::fs::read_to_string(root.join("gateway_state.json"))
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| {
                    value
                        .get("served_profiles")
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                });
        let manifest = read_manifest_file(&root.join(MULTIPLEX_MANIFEST_NAME));
        let mut standalone_by_config = Vec::new();
        for (name, home) in profiles.iter().skip(1) {
            let config = document::parse_document(
                &hermes_config::profile_config::read_config(home).unwrap_or_default(),
            )
            .unwrap_or_else(|_| json!({}));
            if config
                .get("gateway")
                .and_then(|gateway| gateway.get("standalone"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                standalone_by_config.push(name.clone());
            }
        }
        let interrupted = multiplex_flag_on
            && manifest.is_some()
            && live_served
                .as_ref()
                .is_none_or(|served| served.len() < profiles.len());
        let already_multiplexed = !interrupted
            && (multiplex_flag_on || live_served.as_ref().is_some_and(|served| served.len() > 1));
        let mut notices = Vec::new();
        if profiles.len() < 2 {
            notices.push("Only one profile exists: nothing to multiplex.".to_owned());
        } else {
            notices.push(
                "Profiles created after the migration are served by the running multiplexer as soon as they exist (it rescans profiles/ on create/delete and every 30s)."
                    .to_owned(),
            );
        }
        json!({
            "default_home": root.display().to_string(),
            "profiles": profile_rows,
            "standalone_by_config": standalone_by_config,
            "multiplex_flag_on": multiplex_flag_on,
            "live_served": live_served,
            "already_multiplexed": already_multiplexed,
            "interrupted": interrupted,
            "blockers": [],
            "notices": notices,
            "eligible": false,
            "command": "hermes gateway migrate --multiplex",
        })
    }

    fn launch_multiplex(
        &self,
        _profile_root: &Path,
        profile: Option<&str>,
    ) -> MigrationLaunchOutcome {
        let Ok(executable) = std::env::current_exe() else {
            return MigrationLaunchOutcome::SpawnFailed {
                message: "resolve hermes executable".to_owned(),
            };
        };
        let mut args = profile_selector(profile);
        args.extend(["gateway", "migrate", "--multiplex", "--yes"].map(str::to_owned));
        spawn_detached(executable, &args)
    }
}

fn read_manifest_file(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim_start_matches('\u{feff}');
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Some(Value::Object(map)),
        _ => None,
    }
}

fn manifest_path(home: &Path) -> PathBuf {
    home.join(MANIFEST_NAME)
}

fn read_manifest(home: &Path) -> Result<Option<Value>, String> {
    let path = manifest_path(home);
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path).map_err(|_| {
        format!(
            "{} exists but cannot be read as a migration record",
            path.display()
        )
    })?;
    let text = text.trim_start_matches('\u{feff}');
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Ok(Some(Value::Object(map))),
        _ => Err(format!(
            "{} exists but cannot be read as a migration record",
            path.display()
        )),
    }
}

fn unreadable_manifest(home: &Path) -> Option<String> {
    let path = manifest_path(home);
    if !path.exists() {
        return None;
    }
    let Ok(Some(Value::Object(data))) = read_manifest(home) else {
        return Some(format!(
            "{} exists but cannot be read as a migration record",
            path.display()
        ));
    };
    let state = data.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        state,
        "running" | "failed" | "done" | "rolled_back" | "restored"
    ) {
        return Some(format!(
            "{} has an unrecognized migration state",
            path.display()
        ));
    }
    let mut missing = Vec::new();
    for key in [
        "state",
        "steps",
        "old_backend",
        "gateway",
        "backups",
        "dial",
    ] {
        if !data.contains_key(key) {
            missing.push(key);
        }
    }
    if missing.is_empty() {
        None
    } else {
        Some(format!(
            "{} is missing {}",
            path.display(),
            missing.join(", ")
        ))
    }
}

fn read_refusal(home: &Path) -> Option<Value> {
    let path = home.join("backend_migration").join(REFUSED_NAME);
    let value = read_manifest_file(&path)?;
    value.get("at").and_then(Value::as_f64)?;
    Some(value)
}

fn refusal_status(refusal: &Value, manifest: Option<&Value>) -> Option<Value> {
    if let Some(manifest) = manifest {
        if manifest.get("state").and_then(Value::as_str) == Some("running") {
            return None;
        }
        let last = manifest
            .get("finished_at")
            .and_then(Value::as_f64)
            .or_else(|| manifest.get("started_at").and_then(Value::as_f64))
            .unwrap_or(0.0);
        if last > refusal.get("at").and_then(Value::as_f64).unwrap_or(0.0) {
            return None;
        }
    }
    let at = refusal.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    let what = if refusal.get("mode").and_then(Value::as_str) == Some("restore") {
        "restore"
    } else {
        "migration"
    };
    let exit = refusal
        .get("exit_code")
        .and_then(Value::as_i64)
        .unwrap_or(3);
    let reason = refusal
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("refused");
    let manual_steps = refusal
        .get("manual_steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Some(json!({
        "state": "failed",
        "step": "preflight",
        "steps": [{"name": "preflight", "state": "failed"}],
        "message": format!("the background {what} did not start (exit {exit}): {reason}; nothing changed"),
        "old_address": refusal.get("old_address").cloned().unwrap_or(json!("")),
        "new_address": refusal.get("new_address").cloned().unwrap_or(json!("")),
        "started_at": at,
        "finished_at": at,
        "manual_steps": manual_steps,
        "refused": true,
    }))
}

fn status_payload_from(host: &dyn MigrationHost, home: &Path, manifest: &Value) -> Value {
    let state = manifest
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let mut message = manifest
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if state == "running" {
        let pid = manifest.get("pid").and_then(Value::as_i64);
        let start_time = manifest.get("pid_start_time").and_then(Value::as_f64);
        if !host.backend_same_process(home, pid, start_time) {
            if !message.is_empty() {
                message.push_str("; ");
            }
            message.push_str("interrupted: the next run rolls it back");
        }
    }
    let steps: Vec<Value> = manifest
        .get("steps")
        .and_then(Value::as_array)
        .map(|steps| {
            steps
                .iter()
                .filter_map(|step| {
                    Some(json!({
                        "name": step.get("name").and_then(Value::as_str)?.to_owned(),
                        "state": step.get("state").and_then(Value::as_str).unwrap_or("pending"),
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    let manual_steps = if state == "failed" {
        manifest
            .get("manual_steps")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    json!({
        "state": state,
        "step": manifest.get("step").and_then(Value::as_str).unwrap_or(""),
        "steps": steps,
        "message": message,
        "old_address": manifest.get("old_address").and_then(Value::as_str).unwrap_or(""),
        "new_address": manifest.get("new_address").and_then(Value::as_str).unwrap_or(""),
        "started_at": manifest.get("started_at").and_then(Value::as_f64).unwrap_or(0.0),
        "finished_at": manifest.get("finished_at").cloned().unwrap_or(Value::Null),
        "manual_steps": manual_steps,
    })
}

fn run_view(host: &dyn MigrationHost, home: &Path, profile: Option<&str>) -> Value {
    if let Some(problem) = unreadable_manifest(home) {
        return json!({
            "state": "failed",
            "step": "",
            "steps": [],
            "message": format!("{problem}; nothing can be undone automatically"),
            "old_address": "",
            "new_address": "",
            "started_at": 0.0,
            "finished_at": null,
            "manual_steps": [],
            "reason": null,
        });
    }
    let manifest = read_manifest(home).ok().flatten();
    let refusal = read_refusal(home);
    let mut payload = refusal
        .as_ref()
        .and_then(|refusal| refusal_status(refusal, manifest.as_ref()))
        .unwrap_or_else(|| {
            let manifest_value = manifest.clone().unwrap_or_else(|| json!({}));
            if manifest.is_none() {
                json!({
                    "state": "none",
                    "step": "",
                    "steps": [],
                    "message": "",
                    "old_address": "",
                    "new_address": "",
                    "started_at": 0.0,
                    "finished_at": null,
                    "manual_steps": [],
                })
            } else {
                status_payload_from(host, home, &manifest_value)
            }
        });
    if let Some(steps) = payload.get_mut("manual_steps") {
        *steps = qualify_value(steps.clone(), profile);
    }
    let state = payload
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .to_owned();
    if state == "running" {
        let manifest = manifest.unwrap_or_else(|| json!({}));
        let alive = host.backend_same_process(
            home,
            manifest.get("pid").and_then(Value::as_i64),
            manifest.get("pid_start_time").and_then(Value::as_f64),
        );
        if let Some(object) = payload.as_object_mut() {
            object.insert("alive".to_owned(), json!(alive));
            object.insert("reason".to_owned(), Value::Null);
        }
        return payload;
    }
    let reason = if matches!(state.as_str(), "rolled_back" | "failed")
        && payload.get("refused").and_then(Value::as_bool) != Some(true)
    {
        let mut reason = payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        for suffix in ROLLBACK_SUFFIXES {
            if let Some((head, _)) = reason.split_once(suffix) {
                reason = head.to_owned();
            }
        }
        let trimmed = reason.trim().to_owned();
        (!trimmed.is_empty()).then_some(trimmed)
    } else {
        None
    };
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "reason".to_owned(),
            reason.map(Value::String).unwrap_or(Value::Null),
        );
    }
    payload
}

fn qualify_text(text: &str, profile: Option<&str>) -> String {
    let Some(profile) = profile else {
        return text.to_owned();
    };
    let Ok(pattern) = regex::Regex::new(r"(^|[^\w./-])hermes ") else {
        return text.to_owned();
    };
    let mut out = String::with_capacity(text.len() + 32);
    let mut last = 0usize;
    for captures in pattern.captures_iter(text) {
        let Some(whole) = captures.get(0) else {
            continue;
        };
        let Some(prefix) = captures.get(1) else {
            continue;
        };
        let rest = &text[whole.end()..];
        if rest.starts_with("-p ") || rest.starts_with("--profile") {
            continue;
        }
        out.push_str(&text[last..prefix.start()]);
        out.push_str(prefix.as_str());
        out.push_str(&format!("hermes -p {profile} "));
        last = whole.end();
    }
    out.push_str(&text[last..]);
    out
}

fn qualify_value(value: Value, profile: Option<&str>) -> Value {
    if profile.is_none() {
        return value;
    }
    match value {
        Value::String(text) => Value::String(qualify_text(&text, profile)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| qualify_value(item, profile))
                .collect(),
        ),
        other => other,
    }
}

fn strip_url_userinfo(value: &str) -> String {
    if !value.contains('@') {
        return value.to_owned();
    }
    let Ok(mut parsed) = reqwest::Url::parse(value) else {
        return value.to_owned();
    };
    if parsed.username().is_empty() && parsed.password().is_none() && !value.contains("://") {
        return value.to_owned();
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.to_string()
}

fn command_for(home: &Path, profile: Option<&str>, flags: &str) -> String {
    let prefix = match profile {
        Some(name) => format!("hermes -p {name}"),
        None => {
            let root = scope::state_root(home);
            let default_root = std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".hermes"))
                .unwrap_or_else(|| root.clone());
            if root == default_root {
                "hermes".to_owned()
            } else {
                format!(
                    "HERMES_HOME={} hermes",
                    shell_quote(&home.display().to_string())
                )
            }
        }
    };
    format!("{prefix} gateway migrate --backends {flags}")
}

fn shell_quote(value: &str) -> String {
    let mut out = String::from("'");
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn commands_for(home: &Path, profile: Option<&str>) -> Value {
    json!({
        "status": command_for(home, profile, "--status"),
        "restore": command_for(home, profile, "--restore"),
        "webapp": match profile {
            Some(name) => format!("hermes -p {name} webapp"),
            None => "hermes webapp".to_owned(),
        },
    })
}

fn plan_token(raw: &Value) -> Option<String> {
    let old_backend = raw.get("old_backend").and_then(Value::as_object)?;
    let old_address = raw.get("old_address").and_then(Value::as_str)?;
    let new_address = raw.get("new_address").and_then(Value::as_str)?;
    let supervisor = old_backend.get("supervisor").and_then(Value::as_str);
    let unit = old_backend.get("unit").and_then(Value::as_str);
    let managed = supervisor != Some("manual") && unit.is_some();
    let identity = json!({
        "old": old_address,
        "new": new_address,
        "supervisor": supervisor,
        "unit": if managed { unit } else { None },
        "scope": if managed { old_backend.get("scope").and_then(Value::as_str) } else { None },
        "pid": if managed { Value::Null } else { old_backend.get("pid").cloned().unwrap_or(Value::Null) },
        "start_time": if managed { Value::Null } else { old_backend.get("start_time").cloned().unwrap_or(Value::Null) },
    });
    let digest = Sha256::digest(identity.to_string().as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(hex[..32].to_owned())
}

fn standard_steps() -> Vec<Value> {
    [
        (
            "preflight",
            "check that the move can run (nothing changed yet)",
        ),
        (
            "manifest",
            "record the current state in backend_migration.json (backups of config.yaml and .env)",
        ),
        ("webapp_bundle", "check the Webapp bundle"),
        ("write_config", "write .env and webapp.*"),
        (
            "gateway_service",
            "make sure the gateway runs as a user service",
        ),
        ("stop_old_backend", "stop the old backend"),
        ("start_gateway", "start or restart the gateway"),
        (
            "verify",
            "verify the gateway answers /api/status and serves the Webapp",
        ),
    ]
    .into_iter()
    .map(|(name, title)| json!({"name": name, "title": title}))
    .collect()
}

fn format_plan_text(view: &Value) -> String {
    let mut lines = vec![
        "Backend migration plan (dry run — nothing changed)".to_owned(),
        format!(
            "  home:          {}",
            view.get("home").and_then(Value::as_str).unwrap_or("")
        ),
    ];
    if view.get("nothing_to_do").and_then(Value::as_bool) == Some(true) {
        lines.push(
            "  ✓ No old backend (hermes dashboard / serve) serves this home: nothing to migrate."
                .to_owned(),
        );
        return lines.join("\n");
    }
    if let Some(old) = view.get("old_backend").and_then(Value::as_object) {
        let supervisor = old
            .get("supervisor")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let unit = old.get("unit").and_then(Value::as_str).unwrap_or("");
        lines.push(
            format!("  old backend:   {supervisor} {unit}")
                .trim_end()
                .to_owned(),
        );
    }
    if let Some(old) = view.get("old_address").and_then(Value::as_str) {
        lines.push(format!("  old address:   {old}"));
    }
    if let Some(new) = view.get("new_address").and_then(Value::as_str) {
        lines.push(format!("  new address:   {new}"));
    }
    if let Some(steps) = view.get("steps").and_then(Value::as_array)
        && !steps.is_empty()
    {
        lines.push(String::new());
        lines.push("  Steps:".to_owned());
        for (index, step) in steps.iter().enumerate() {
            if let Some(title) = step.get("title").and_then(Value::as_str) {
                lines.push(format!("    {}. {title}", index + 1));
            }
        }
    }
    if let Some(blockers) = view.get("blockers").and_then(Value::as_array)
        && !blockers.is_empty()
    {
        lines.push(String::new());
        lines.push("  ✗ Blockers (nothing will be changed):".to_owned());
        for blocker in blockers {
            if let Some(blocker) = blocker.as_str() {
                lines.push(format!("    • {blocker}"));
            }
        }
    }
    if let Some(notices) = view.get("notices").and_then(Value::as_array)
        && !notices.is_empty()
    {
        lines.push(String::new());
        lines.push("  Notices:".to_owned());
        for notice in notices {
            if let Some(notice) = notice.as_str() {
                lines.push(format!("    • {notice}"));
            }
        }
    }
    lines.join("\n")
}

fn plan_view(raw: &Value, home: &Path, profile: Option<&str>) -> Value {
    let mut view = Map::new();
    view.insert("home".to_owned(), json!(home.display().to_string()));
    let allowed_backend = [
        "supervisor",
        "unit",
        "scope",
        "pid",
        "unit_file_state",
        "was_active",
    ];
    let old_backend = raw
        .get("old_backend")
        .and_then(Value::as_object)
        .map(|old| {
            let mut out = Map::new();
            for key in allowed_backend {
                out.insert(key.to_owned(), old.get(key).cloned().unwrap_or(Value::Null));
            }
            Value::Object(out)
        });
    view.insert(
        "old_backend".to_owned(),
        old_backend.clone().unwrap_or(Value::Null),
    );
    for key in ["old_address", "new_address"] {
        view.insert(key.to_owned(), raw.get(key).cloned().unwrap_or(Value::Null));
    }
    view.insert(
        "keep_webapp_address".to_owned(),
        raw.get("keep_webapp_address")
            .cloned()
            .unwrap_or(json!(false)),
    );
    view.insert(
        "copy_env_keys".to_owned(),
        raw.get("copy_env_keys").cloned().unwrap_or(json!([])),
    );
    view.insert(
        "generate_secret".to_owned(),
        raw.get("generate_secret").cloned().unwrap_or(json!(false)),
    );
    let public_url = raw
        .get("public_url")
        .and_then(Value::as_str)
        .map(strip_url_userinfo);
    view.insert(
        "public_url".to_owned(),
        public_url.map(Value::String).unwrap_or(Value::Null),
    );
    for key in [
        "auth_before",
        "gateway",
        "linger",
        "webapp_bundle_missing",
        "running_turns",
    ] {
        view.insert(key.to_owned(), raw.get(key).cloned().unwrap_or(Value::Null));
    }
    let blockers: Vec<Value> = raw
        .get("blockers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let unsupported: Vec<Value> = raw
        .get("unsupported")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let mut out = Map::new();
                    for key in ["supervisor", "unit", "pid"] {
                        out.insert(
                            key.to_owned(),
                            item.get(key).cloned().unwrap_or(Value::Null),
                        );
                    }
                    out.insert(
                        "instructions".to_owned(),
                        qualify_value(
                            item.get("instructions").cloned().unwrap_or(Value::Null),
                            profile,
                        ),
                    );
                    out.insert(
                        "steps".to_owned(),
                        qualify_value(item.get("steps").cloned().unwrap_or(json!([])), profile),
                    );
                    Value::Object(out)
                })
                .collect()
        })
        .unwrap_or_default();
    let nothing_to_do = raw
        .get("nothing_to_do")
        .and_then(Value::as_bool)
        .unwrap_or(old_backend.is_none() && unsupported.is_empty() && blockers.is_empty());
    let shows_steps = old_backend.is_some()
        && view.get("new_address").and_then(Value::as_str).is_some()
        && blockers.is_empty()
        && unsupported.is_empty();
    let steps = if shows_steps {
        raw.get("steps")
            .and_then(Value::as_array)
            .filter(|steps| !steps.is_empty())
            .cloned()
            .unwrap_or_else(standard_steps)
    } else {
        Vec::new()
    };
    view.insert(
        "blockers".to_owned(),
        Value::Array(
            qualify_value(Value::Array(blockers.clone()), profile)
                .as_array()
                .cloned()
                .unwrap_or_default(),
        ),
    );
    view.insert(
        "forceable_blockers".to_owned(),
        raw.get("forceable_blockers").cloned().unwrap_or(json!([])),
    );
    view.insert(
        "takes_over".to_owned(),
        raw.get("takes_over").cloned().unwrap_or(json!([])),
    );
    view.insert("unsupported".to_owned(), Value::Array(unsupported.clone()));
    view.insert(
        "notices".to_owned(),
        raw.get("notices").cloned().unwrap_or(json!([])),
    );
    view.insert("nothing_to_do".to_owned(), json!(nothing_to_do));
    view.insert("steps".to_owned(), Value::Array(steps));
    let token = plan_token(raw);
    view.insert(
        TOKEN_KEY.to_owned(),
        token.map(Value::String).unwrap_or(Value::Null),
    );
    view.insert(
        "found".to_owned(),
        json!(old_backend.is_some() || !unsupported.is_empty()),
    );
    let mut object = view;
    let text = format_plan_text(&Value::Object(object.clone()));
    object.insert("text".to_owned(), json!(qualify_text(&text, profile)));
    Value::Object(object)
}

fn plan_exit_code(view: &Value) -> i64 {
    let blockers = view
        .get("blockers")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    if blockers {
        return 3;
    }
    let unsupported = view
        .get("unsupported")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    if unsupported { 6 } else { 0 }
}

// ---------------------------------------------------------------------------
// Secret scrubbing
// ---------------------------------------------------------------------------

fn secret_values(home: &Path) -> Vec<String> {
    let mut values: Vec<String> = std::env::vars()
        .filter(|(key, _)| key.starts_with(SECRET_PREFIX))
        .map(|(_, value)| value)
        .collect();
    if let Ok(text) = std::fs::read_to_string(home.join(".env")) {
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            if !key.starts_with(SECRET_PREFIX) {
                continue;
            }
            let mut value = value.trim();
            if value.len() >= 2
                && ((value.starts_with('"') && value.ends_with('"'))
                    || (value.starts_with('\'') && value.ends_with('\'')))
            {
                value = &value[1..value.len() - 1];
            }
            if !value.is_empty() {
                values.push(value.to_owned());
            }
        }
    }
    values.retain(|value| value.len() >= 4);
    values.sort_by_key(|value| std::cmp::Reverse(value.len()));
    values.dedup();
    values
}

fn scrub_value(value: &Value, secrets: &[String]) -> Value {
    match value {
        Value::String(text) => {
            let mut out = text.clone();
            for secret in secrets {
                if out.contains(secret) {
                    out = out.replace(secret, "***");
                }
            }
            let userinfo = regex::Regex::new(r"(\b[A-Za-z][A-Za-z0-9+.-]*://)[^/?#\s]*@")
                .expect("userinfo regex");
            Value::String(userinfo.replace_all(&out, "$1***@").into_owned())
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| scrub_value(item, secrets))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                if key == TOKEN_KEY {
                    out.insert(key.clone(), item.clone());
                } else {
                    out.insert(key.clone(), scrub_value(item, secrets));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn respond(home: &Path, status: StatusCode, payload: Value) -> Response {
    let secrets = secret_values(home);
    let scrubbed = scrub_value(&payload, &secrets);
    (status, Json(scrubbed)).into_response()
}

fn refuse(home: &Path, status: StatusCode, code: &str, message: &str, extra: Value) -> Response {
    let mut payload = Map::new();
    payload.insert("ok".to_owned(), json!(false));
    payload.insert("error".to_owned(), json!(code));
    payload.insert("message".to_owned(), json!(message));
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            payload.insert(key, value);
        }
    }
    respond(home, status, Value::Object(payload))
}

// ---------------------------------------------------------------------------
// Profile target
// ---------------------------------------------------------------------------

struct Target {
    root: PathBuf,
    profile: Option<String>,
}

fn resolve_target(
    state: &GatewayState,
    query: &Query<HashMap<String, String>>,
) -> Result<Target, Response> {
    let requested = query
        .get("profile")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    let scope = scope::resolve_requested(state, requested, true).map_err(|_error| {
        let raw = requested.unwrap_or("");
        respond(
            &state.profile_root,
            StatusCode::NOT_FOUND,
            json!({
                "ok": false,
                "error": "unknown_profile",
                "message": format!("This server has no profile named {raw:?}."),
            }),
        )
        .into_response()
    })?;
    Ok(Target {
        profile: Some(scope.name),
        root: scope.root,
    })
}

// ---------------------------------------------------------------------------
// Manifest helpers for apply/restore/status
// ---------------------------------------------------------------------------

fn unfinished(host: &dyn MigrationHost, target: &Target) -> Option<Response> {
    let home = &target.root;
    if let Some(elsewhere) = hermes_config::profiles_run_elsewhere::run_elsewhere_refusal(home) {
        return Some(refuse(
            home,
            StatusCode::CONFLICT,
            "blocked",
            "Nothing was started.",
            json!({"blockers": [format!("{elsewhere} Nothing changed.")]}),
        ));
    }
    if let Some(problem) = unreadable_manifest(home) {
        let command = command_for(home, target.profile.as_deref(), "--status");
        return Some(refuse(
            home,
            StatusCode::CONFLICT,
            "manifest_unreadable",
            &format!("{problem}. Nothing changed; see {command} on this machine."),
            json!({"command": command}),
        ));
    }
    let manifest = read_manifest(home).ok().flatten()?;
    let state = manifest.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "running" | "failed") {
        return None;
    }
    let status_command = command_for(home, target.profile.as_deref(), "--status");
    if state == "running"
        && host.backend_same_process(
            home,
            manifest.get("pid").and_then(Value::as_i64),
            manifest.get("pid_start_time").and_then(Value::as_f64),
        )
    {
        let step = manifest.get("step").cloned().unwrap_or(Value::Null);
        return Some(refuse(
            home,
            StatusCode::CONFLICT,
            "already_running",
            "A move is already running.",
            json!({"step": step, "status_command": status_command}),
        ));
    }
    let step = manifest
        .get("step")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let command = command_for(home, target.profile.as_deref(), "--apply");
    Some(refuse(
        home,
        StatusCode::CONFLICT,
        "unfinished_run",
        &format!(
            "An earlier move did not finish (state {state}, step {step}). Open a terminal on this machine and run: {command} (it undoes the earlier run first)."
        ),
        json!({"command": command}),
    ))
}

fn launch_response(
    _host: &dyn MigrationHost,
    target: &Target,
    outcome: MigrationLaunchOutcome,
    what: &str,
    extra: Value,
) -> Response {
    let home = &target.root;
    let status_command = command_for(home, target.profile.as_deref(), "--status");
    match outcome {
        MigrationLaunchOutcome::Busy { .. } => refuse(
            home,
            StatusCode::CONFLICT,
            "already_running",
            &format!("A {what} is already running for this home."),
            json!({"status_command": status_command}),
        ),
        MigrationLaunchOutcome::Refused { message, .. } => {
            let message = if message.trim().is_empty() {
                format!("The {what} could not be started; nothing changed.")
            } else {
                message
            };
            refuse(
                home,
                StatusCode::CONFLICT,
                "not_started",
                &message,
                json!({"status_command": status_command}),
            )
        }
        MigrationLaunchOutcome::Unsupported { pid, exit_code } => refuse(
            home,
            StatusCode::CONFLICT,
            "unsupported",
            "This server cannot be moved automatically.",
            json!({"launcher_exit_code": exit_code, "pid": pid}),
        ),
        MigrationLaunchOutcome::SpawnFailed { message } => refuse(
            home,
            StatusCode::INTERNAL_SERVER_ERROR,
            "spawn_failed",
            &format!("Could not start the {what}: {message}"),
            json!({}),
        ),
        MigrationLaunchOutcome::Started { pid } => {
            let mut payload = Map::new();
            payload.insert("ok".to_owned(), json!(true));
            payload.insert("name".to_owned(), json!(ACTION_NAME));
            payload.insert("pid".to_owned(), json!(pid));
            payload.insert("confirmed".to_owned(), json!(true));
            payload.insert("outcome".to_owned(), json!("started"));
            payload.insert("launcher_exit_code".to_owned(), json!(0));
            payload.insert("status_command".to_owned(), json!(status_command));
            payload.insert("profile".to_owned(), json!(target.profile));
            if let Value::Object(extra) = extra {
                for (key, value) in extra {
                    payload.insert(key, value);
                }
            }
            respond(home, StatusCode::OK, Value::Object(payload))
        }
        MigrationLaunchOutcome::Unconfirmed { pid, exit_code } => {
            let mut payload = Map::new();
            payload.insert("ok".to_owned(), json!(true));
            payload.insert("name".to_owned(), json!(ACTION_NAME));
            payload.insert("pid".to_owned(), json!(pid));
            payload.insert("confirmed".to_owned(), json!(false));
            payload.insert("outcome".to_owned(), json!("unconfirmed"));
            payload.insert("launcher_exit_code".to_owned(), json!(exit_code));
            payload.insert("status_command".to_owned(), json!(status_command));
            payload.insert("profile".to_owned(), json!(target.profile));
            if let Value::Object(extra) = extra {
                for (key, value) in extra {
                    payload.insert(key, value);
                }
            }
            respond(home, StatusCode::ACCEPTED, Value::Object(payload))
        }
    }
}

fn parse_apply_body(body: &[u8]) -> Result<BackendApplyRequest, Response> {
    if body.is_empty() {
        return Ok(BackendApplyRequest::default());
    }
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(body) else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
        ));
    };
    let allowed = [
        "address",
        "keep_webapp_address",
        "force_interrupt",
        "expect",
    ];
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                format!("Unknown field: {key}"),
            ));
        }
    }
    let address = match object.get("address") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if parse_address(trimmed).is_none() {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "address must be HOST:PORT",
                ));
            }
            Some(trimmed.to_owned())
        }
        Some(_) => {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "address must be HOST:PORT",
            ));
        }
    };
    let bool_field = |name: &str| -> Result<bool, Response> {
        match object.get(name) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(value)) => Ok(*value),
            Some(_) => Err(json_error(
                StatusCode::BAD_REQUEST,
                format!("{name} must be a boolean"),
            )),
        }
    };
    let expect = match object.get("expect") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.trim().to_owned()),
        Some(_) => {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "expect must be a string",
            ));
        }
    };
    Ok(BackendApplyRequest {
        address,
        keep_webapp_address: bool_field("keep_webapp_address")?,
        force_interrupt: bool_field("force_interrupt")?,
        expect,
    })
}

fn parse_address(value: &str) -> Option<(String, u16)> {
    let (host, port) = value.trim().rsplit_once(':')?;
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some((host.to_owned(), port))
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

/// `GET /api/gateway/migrate/backends/plan`.
pub(super) async fn backend_plan_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let query = Query(query);
    let target = match resolve_target(&state, &query) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let host = state.dashboard.migration_host();
    let home = target.root.clone();
    let address = query.get("address").map(|value| value.trim().to_owned());
    if let Some(address) = address.as_deref()
        && parse_address(address).is_none()
    {
        return json_error(StatusCode::BAD_REQUEST, "address must be HOST:PORT");
    }
    let keep = query
        .get("keep_webapp_address")
        .is_some_and(|value| query_bool(value));
    let force = query
        .get("force_interrupt")
        .is_some_and(|value| query_bool(value));
    let request = BackendApplyRequest {
        address,
        keep_webapp_address: keep,
        force_interrupt: force,
        expect: None,
    };
    let host_for_task = std::sync::Arc::clone(&host);
    let target_for_task = target.profile.clone();
    let home_for_task = home.clone();
    let result = tokio::task::spawn_blocking(move || {
        let raw = host_for_task.backend_plan(&home_for_task, target_for_task.as_deref(), &request);
        let report = host_for_task.backend_report(&home_for_task);
        let view = plan_view(&raw, &home_for_task, target_for_task.as_deref());
        let run = run_view(
            host_for_task.as_ref(),
            &home_for_task,
            target_for_task.as_deref(),
        );
        let exit_code = plan_exit_code(&view);
        let commands = commands_for(&home_for_task, target_for_task.as_deref());
        let payload = json!({
            "applied": false,
            "dry_run": true,
            "exit_code": exit_code,
            "plan": view,
            "report": report,
            "run": run,
            "profile": target_for_task,
            "commands": commands,
        });
        (payload, home_for_task)
    })
    .await;
    match result {
        Ok((payload, home)) => respond(&home, StatusCode::OK, payload),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to build backend migration plan",
        ),
    }
}

/// `POST /api/gateway/migrate/backends/apply`.
pub(super) async fn backend_apply_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let query = Query(query);
    let target = match resolve_target(&state, &query) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let request = match parse_apply_body(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let home = target.root.clone();
    let host = state.dashboard.migration_host();
    if host.launcher_busy(&home) {
        let status_command = command_for(&home, target.profile.as_deref(), "--status");
        return refuse(
            &home,
            StatusCode::CONFLICT,
            "already_running",
            "A move is already starting.",
            json!({"status_command": status_command}),
        );
    }
    if let Some(response) = unfinished(host.as_ref(), &target) {
        return response;
    }
    let host_for_plan = std::sync::Arc::clone(&host);
    let home_for_plan = home.clone();
    let profile_for_plan = target.profile.clone();
    let request_for_plan = request.clone();
    let planned = tokio::task::spawn_blocking(move || {
        let raw = host_for_plan.backend_plan(
            &home_for_plan,
            profile_for_plan.as_deref(),
            &request_for_plan,
        );
        let view = plan_view(&raw, &home_for_plan, profile_for_plan.as_deref());
        (raw, view)
    })
    .await;
    let Ok((raw, view)) = planned else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to build backend migration plan",
        );
    };
    if view.get("nothing_to_do").and_then(Value::as_bool) == Some(true) {
        return refuse(
            &home,
            StatusCode::CONFLICT,
            "nothing_to_do",
            "No older Hermes server serves this home: nothing to move.",
            json!({}),
        );
    }
    let token = plan_token(&raw);
    if let Some(expected) = request.expect.as_deref()
        && token.as_deref() != Some(expected)
    {
        let fresh_view = if request.address.is_none() {
            view.clone()
        } else {
            let fresh_request = BackendApplyRequest {
                address: None,
                ..request.clone()
            };
            let host_for_fresh = std::sync::Arc::clone(&host);
            let home_for_fresh = home.clone();
            let profile_for_fresh = target.profile.clone();
            match tokio::task::spawn_blocking(move || {
                let raw = host_for_fresh.backend_plan(
                    &home_for_fresh,
                    profile_for_fresh.as_deref(),
                    &fresh_request,
                );
                plan_view(&raw, &home_for_fresh, profile_for_fresh.as_deref())
            })
            .await
            {
                Ok(view) => view,
                Err(_) => view.clone(),
            }
        };
        return refuse(
            &home,
            StatusCode::CONFLICT,
            "plan_changed",
            "What this server would move changed since it was shown. Check the new details and confirm again.",
            json!({"plan": fresh_view}),
        );
    }
    let unsupported = view
        .get("unsupported")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !unsupported.is_empty() {
        return refuse(
            &home,
            StatusCode::CONFLICT,
            "unsupported",
            "This server cannot be moved automatically.",
            json!({"unsupported": unsupported}),
        );
    }
    let blockers = view
        .get("blockers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !blockers.is_empty() {
        return refuse(
            &home,
            StatusCode::CONFLICT,
            "blocked",
            "The move cannot start yet.",
            json!({"blockers": blockers}),
        );
    }
    let requested_at = host.now();
    let launch_host = std::sync::Arc::clone(&host);
    let launch_home = home.clone();
    let launch_profile = target.profile.clone();
    let launch_request = request.clone();
    let launched = tokio::task::spawn_blocking(move || {
        launch_host.launch_backend(
            &launch_home,
            launch_profile.as_deref(),
            "apply",
            &launch_request,
        )
    })
    .await;
    let outcome = match launched {
        Ok(outcome) => outcome,
        Err(_) => MigrationLaunchOutcome::SpawnFailed {
            message: "launcher task failed".to_owned(),
        },
    };
    if matches!(outcome, MigrationLaunchOutcome::Unsupported { .. }) {
        let host_for_fresh = std::sync::Arc::clone(&host);
        let home_for_fresh = home.clone();
        let profile_for_fresh = target.profile.clone();
        let request_for_fresh = request.clone();
        let fresh = tokio::task::spawn_blocking(move || {
            let raw = host_for_fresh.backend_plan(
                &home_for_fresh,
                profile_for_fresh.as_deref(),
                &request_for_fresh,
            );
            plan_view(&raw, &home_for_fresh, profile_for_fresh.as_deref())
        })
        .await
        .ok()
        .and_then(|view| view.get("unsupported").cloned());
        let exit_code = match &outcome {
            MigrationLaunchOutcome::Unsupported { exit_code, .. } => *exit_code,
            _ => None,
        };
        return refuse(
            &home,
            StatusCode::CONFLICT,
            "unsupported",
            "This server cannot be moved automatically.",
            json!({"unsupported": fresh.unwrap_or(json!([])), "launcher_exit_code": exit_code}),
        );
    }
    let extra = json!({
        "requested_at": requested_at,
        "old_address": view.get("old_address").cloned().unwrap_or(Value::Null),
        "new_address": view.get("new_address").cloned().unwrap_or(Value::Null),
    });
    let response = launch_response(host.as_ref(), &target, outcome, "move", extra);
    audit::log(
        &state.profile_root,
        "gateway_migrate_backends",
        &[
            ("action", json!("apply")),
            ("profile", json!(target.profile)),
        ],
    );
    response
}

/// `POST /api/gateway/migrate/backends/restore`.
pub(super) async fn backend_restore_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let query = Query(query);
    let target = match resolve_target(&state, &query) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let home = target.root.clone();
    let host = state.dashboard.migration_host();
    if host.launcher_busy(&home) {
        let status_command = command_for(&home, target.profile.as_deref(), "--status");
        return refuse(
            &home,
            StatusCode::CONFLICT,
            "already_running",
            "A move is already starting.",
            json!({"status_command": status_command}),
        );
    }
    if let Some(response) = unfinished(host.as_ref(), &target) {
        return response;
    }
    let manifest = read_manifest(&home).ok().flatten();
    let done = manifest
        .as_ref()
        .and_then(|manifest| manifest.get("state").and_then(Value::as_str))
        == Some("done");
    if !done {
        return refuse(
            &home,
            StatusCode::CONFLICT,
            "nothing_to_restore",
            "There is no finished move to undo.",
            json!({}),
        );
    }
    let requested_at = host.now();
    let launch_host = std::sync::Arc::clone(&host);
    let launch_home = home.clone();
    let launch_profile = target.profile.clone();
    let request = BackendApplyRequest::default();
    let launched = tokio::task::spawn_blocking(move || {
        launch_host.launch_backend(&launch_home, launch_profile.as_deref(), "restore", &request)
    })
    .await;
    let outcome = match launched {
        Ok(outcome) => outcome,
        Err(_) => MigrationLaunchOutcome::SpawnFailed {
            message: "launcher task failed".to_owned(),
        },
    };
    let response = launch_response(
        host.as_ref(),
        &target,
        outcome,
        "move or undo",
        json!({"requested_at": requested_at}),
    );
    audit::log(
        &state.profile_root,
        "gateway_migrate_backends",
        &[
            ("action", json!("restore")),
            ("profile", json!(target.profile)),
        ],
    );
    response
}

/// `GET /api/gateway/migrate/backends/status`.
pub(super) async fn backend_status_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let query = Query(query);
    let target = match resolve_target(&state, &query) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let host = state.dashboard.migration_host();
    let home = target.root.clone();
    let profile = target.profile.clone();
    let served_by = state.dashboard.ui_surface();
    let result = tokio::task::spawn_blocking(move || {
        let mut payload = run_view(host.as_ref(), &home, profile.as_deref());
        let log_tail = log_tail(&home, LOG_TAIL_LINES);
        let commands = commands_for(&home, profile.as_deref());
        if let Some(object) = payload.as_object_mut() {
            object.insert("log_tail".to_owned(), json!(log_tail));
            object.insert("launcher".to_owned(), Value::Null);
            object.insert("served_by".to_owned(), json!(served_by));
            object.insert("now".to_owned(), json!(host.now()));
            object.insert("profile".to_owned(), json!(profile));
            object.insert("commands".to_owned(), commands);
        }
        (payload, home)
    })
    .await;
    match result {
        Ok((payload, home)) => respond(&home, StatusCode::OK, payload),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read backend migration status",
        ),
    }
}

fn log_tail(home: &Path, max_lines: usize) -> Vec<String> {
    let path = home.join("logs").join("backend-migration.log");
    let Ok(mut file) = std::fs::File::open(&path) else {
        return Vec::new();
    };
    let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let start = size.saturating_sub(MAX_LOG_BYTES);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let mut lines: Vec<String> = String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::to_owned)
        .collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let skip = lines.len().saturating_sub(max_lines);
    lines[skip..]
        .iter()
        .map(|line| super::redact::redact_bounded_line(line, 512))
        .collect()
}

fn query_bool(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// `GET /api/gateway/migrate/plan` (multiplexer preflight).
pub(super) async fn multiplex_plan_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let query = Query(query);
    let target = match resolve_target(&state, &query) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let host = state.dashboard.migration_host();
    let home = target.root.clone();
    let result = tokio::task::spawn_blocking(move || host.multiplex_plan(&home)).await;
    match result {
        Ok(plan) => respond(&target.root, StatusCode::OK, plan),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to build multiplex migration plan",
        ),
    }
}

/// `POST /api/gateway/migrate` (multiplexer apply).
pub(super) async fn multiplex_apply_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let query = Query(query);
    let target = match resolve_target(&state, &query) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let home = target.root.clone();
    let host = state.dashboard.migration_host();
    let plan_host = std::sync::Arc::clone(&host);
    let plan_home = home.clone();
    let plan = tokio::task::spawn_blocking(move || plan_host.multiplex_plan(&plan_home))
        .await
        .ok();
    let Some(Value::Object(plan)) = plan else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to build multiplex migration plan",
        );
    };
    let blockers = plan
        .get("blockers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !blockers.is_empty() {
        return refuse(
            &home,
            StatusCode::CONFLICT,
            "blocked",
            "The migration cannot start yet.",
            json!({"blockers": blockers}),
        );
    }
    if plan.get("already_multiplexed").and_then(Value::as_bool) == Some(true) {
        return refuse(
            &home,
            StatusCode::CONFLICT,
            "already_multiplexed",
            "This host is already multiplexed.",
            json!({}),
        );
    }
    let profile_count = plan
        .get("profiles")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if profile_count < 2 {
        return refuse(
            &home,
            StatusCode::CONFLICT,
            "nothing_to_do",
            "Only one profile exists: nothing to multiplex.",
            json!({}),
        );
    }
    let launch_host = std::sync::Arc::clone(&host);
    let launch_home = home.clone();
    let launch_profile = target.profile.clone();
    let launched = tokio::task::spawn_blocking(move || {
        launch_host.launch_multiplex(&launch_home, launch_profile.as_deref())
    })
    .await;
    let outcome = match launched {
        Ok(outcome) => outcome,
        Err(_) => MigrationLaunchOutcome::SpawnFailed {
            message: "launcher task failed".to_owned(),
        },
    };
    match outcome {
        MigrationLaunchOutcome::Started { pid } => {
            audit::log(
                &state.profile_root,
                "gateway_migrate",
                &[
                    ("action", json!("multiplex")),
                    ("profile", json!(target.profile)),
                    ("pid", json!(pid)),
                ],
            );
            Json(json!({
                "ok": true,
                "pid": pid,
                "name": "gateway-migrate",
                "profile": target.profile,
            }))
            .into_response()
        }
        MigrationLaunchOutcome::Busy { .. } => refuse(
            &home,
            StatusCode::CONFLICT,
            "already_running",
            "A gateway migration is already running for this home.",
            json!({}),
        ),
        MigrationLaunchOutcome::Refused { message, .. } => refuse(
            &home,
            StatusCode::CONFLICT,
            "not_started",
            if message.trim().is_empty() {
                "The gateway migration could not be started; nothing changed."
            } else {
                &message
            },
            json!({}),
        ),
        MigrationLaunchOutcome::Unsupported { .. } => refuse(
            &home,
            StatusCode::CONFLICT,
            "unsupported",
            "This host cannot be migrated automatically.",
            json!({}),
        ),
        MigrationLaunchOutcome::Unconfirmed { .. } => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Gateway migration launcher did not confirm",
        ),
        MigrationLaunchOutcome::SpawnFailed { message } => refuse(
            &home,
            StatusCode::INTERNAL_SERVER_ERROR,
            "spawn_failed",
            &format!("Could not start gateway migration: {message}"),
            json!({}),
        ),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/gateway/migrate/plan", get(multiplex_plan_route))
        .route("/api/gateway/migrate", post(multiplex_apply_route))
        .route(
            "/api/gateway/migrate/backends/plan",
            get(backend_plan_route),
        )
        .route(
            "/api/gateway/migrate/backends/apply",
            post(backend_apply_route),
        )
        .route(
            "/api/gateway/migrate/backends/restore",
            post(backend_restore_route),
        )
        .route(
            "/api/gateway/migrate/backends/status",
            get(backend_status_route),
        )
}

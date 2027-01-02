//! Dashboard profile administration routes.
//!
//! Bounded port of upstream `hermes_cli/web_routers/profiles.py` profile management using the
//! existing `hermes_config::profiles` / `profile_create` / `profile_remove` APIs:
//!
//! * `GET /api/profiles` — profile rows (model/provider, env presence, skill count, metadata);
//! * `POST /api/profiles` — fresh create or `--clone` / `--clone-all` from a source profile;
//! * `GET/POST /api/profiles/active` — sticky active profile read/switch (does not retarget the
//!   running listener);
//! * `PATCH /api/profiles/{name}` — rename (or set `display_name` for `default`), updating the
//!   wrapper alias;
//! * `GET/PUT /api/profiles/{name}/soul` and `PUT /api/profiles/{name}/description` — persona and
//!   metadata editing with atomic writes;
//! * `POST /api/profiles/{name}/export`, `POST /api/profiles/import` and
//!   `GET /api/profiles/{name}/desktop-overlay` — portable profile archives, alias creation on
//!   import;
//! * `DELETE /api/profiles/{name}` — simulated preview (`?dry_run=1` / `{"dry_run":true}`) vs
//!   destructive delete guarded against `default` and the profile currently served by this
//!   dashboard, removing its wrapper alias;
//! * `POST /api/profiles` also spawns async Skills Hub installs through an injectable installer
//!   seam (`hub_skills`).
//!
//! Model pinning, describe-auto and open-terminal live in `profiles_extras.rs`; live multiplexer
//! control-socket hot-serving remains an explicit gap recorded in `DASHBOARD_PARITY.md`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::{json_error, state_write_lock};
use hermes_config::document;
use hermes_config::profile_alias;
use hermes_config::profile_config::{SOUL_FILE, read_identity_text, write_identity_text};
use hermes_config::profile_create::CreateOptions;
use hermes_config::profile_meta::read_meta;
use hermes_config::profile_provision::{self, ProvisionOptions};
use hermes_config::profile_remove::{gateway_running, stop_gateway};
use hermes_config::profile_transfer;
use hermes_config::profiles::{Profiles, normalize_name};
use hermes_tools::memory_provider::RegistryProfileLifecycleHook;

/// Outcome of a best-effort wrapper alias operation for dashboard profile lifecycle routes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::api_server::dashboard) enum ProfileAliasOutcome {
    Created,
    Collision,
    Skipped,
}

/// Injectable wrapper alias manager (`~/.local/bin/<name>`), shared by dashboard create, rename,
/// delete and import routes (upstream `profiles.py` wrapper generation/removal).
pub(in crate::api_server::dashboard) trait ProfileAliasManager:
    Send + Sync
{
    fn create_for(&self, profile_name: &str) -> ProfileAliasOutcome;
    fn remove_for(&self, profile_name: &str) -> bool;
}

pub(in crate::api_server::dashboard) struct SystemProfileAliasManager;

impl ProfileAliasManager for SystemProfileAliasManager {
    fn create_for(&self, profile_name: &str) -> ProfileAliasOutcome {
        if profile_alias::check_alias_collision(profile_name).is_some() {
            return ProfileAliasOutcome::Collision;
        }
        match profile_alias::create_wrapper_script(profile_name, None) {
            Ok(Some(_)) => ProfileAliasOutcome::Created,
            _ => ProfileAliasOutcome::Skipped,
        }
    }

    fn remove_for(&self, profile_name: &str) -> bool {
        profile_alias::remove_wrapper_script(profile_name)
    }
}

pub(in crate::api_server::dashboard) fn default_profile_alias_manager()
-> Arc<dyn ProfileAliasManager> {
    Arc::new(SystemProfileAliasManager)
}

/// Outcome of spawning one async Skills Hub install for a new profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api_server::dashboard) enum ProfileHubSkillOutcome {
    Started(Option<u32>),
    Failed(String),
}

/// Injectable hub-skill installer seam for `POST /api/profiles` (`hub_skills`).
pub(in crate::api_server::dashboard) trait ProfileHubSkillInstaller:
    Send + Sync
{
    fn install(&self, profile_name: &str, identifier: &str) -> ProfileHubSkillOutcome;
}

/// Default installer: spawns `hermes -p <profile> skills install <identifier> --yes` detached and
/// returns its pid for the UI to poll.
pub(in crate::api_server::dashboard) struct ProcessProfileHubSkillInstaller;

impl ProfileHubSkillInstaller for ProcessProfileHubSkillInstaller {
    fn install(&self, profile_name: &str, identifier: &str) -> ProfileHubSkillOutcome {
        let Ok(executable) = std::env::current_exe() else {
            return ProfileHubSkillOutcome::Failed(
                "could not resolve the hermes executable".to_owned(),
            );
        };
        let mut command = std::process::Command::new(executable);
        command
            .args(["-p", profile_name, "skills", "install", identifier, "--yes"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            use std::os::windows::process::CommandExt;
            command.creation_flags(DETACHED_PROCESS);
        }
        match command.spawn() {
            Ok(mut child) => {
                let pid = child.id();
                // Reap the short-lived install child; the gateway stays long-lived.
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                ProfileHubSkillOutcome::Started(Some(pid))
            }
            Err(error) => ProfileHubSkillOutcome::Failed(error.to_string()),
        }
    }
}

pub(in crate::api_server::dashboard) fn default_profile_hub_skill_installer()
-> Arc<dyn ProfileHubSkillInstaller> {
    Arc::new(ProcessProfileHubSkillInstaller)
}

fn state_root(profile_root: &Path) -> PathBuf {
    let Some(parent) = profile_root.parent() else {
        return profile_root.to_path_buf();
    };
    if parent.file_name().and_then(|name| name.to_str()) == Some("profiles") {
        parent
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    } else {
        profile_root.to_path_buf()
    }
}

fn current_profile(state: &GatewayState) -> String {
    state
        .profile_name
        .clone()
        .or_else(|| super::super::selected_profile_name(&state.profile_root))
        .unwrap_or_else(|| "default".to_owned())
}

fn read_model(dir: &Path) -> (Option<String>, Option<String>) {
    let Ok(source) = hermes_config::profile_config::read_config(dir) else {
        return (None, None);
    };
    let Ok(config) = document::parse_document(&source) else {
        return (None, None);
    };
    let field = |key: &str| {
        config
            .get("model")
            .and_then(|model| model.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    match config.get("model") {
        Some(Value::String(model)) if !model.trim().is_empty() => {
            (Some(model.trim().to_owned()), None)
        }
        Some(Value::Object(_)) => (
            field("default").or_else(|| field("model")),
            field("provider"),
        ),
        _ => (None, None),
    }
}

fn count_skills(dir: &Path, depth: usize) -> usize {
    if depth > 16 {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            count += count_skills(&entry.path(), depth + 1);
        } else if file_type.is_file() && entry.file_name() == std::ffi::OsStr::new("SKILL.md") {
            count += 1;
        }
    }
    count
}

fn profile_row(profiles: &Profiles, name: &str, active: &str) -> Option<Value> {
    let dir = profiles.show_details(name).ok()?.path;
    let meta = read_meta(&dir);
    let (model, provider) = read_model(&dir);
    let has_env = std::fs::symlink_metadata(dir.join(".env"))
        .is_ok_and(|metadata| metadata.file_type().is_file());
    let elsewhere = hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(&dir);
    Some(json!({
        "name": name,
        "path": dir.display().to_string(),
        "is_default": name == "default",
        "model": model,
        "provider": provider,
        "has_env": has_env,
        "skill_count": count_skills(&dir.join("skills"), 0),
        "gateway_running": gateway_running(&dir),
        "description": meta.description,
        "description_auto": meta.description_auto,
        "display_name": meta.display_name,
        "active": name == active,
        "runs_elsewhere": elsewhere.is_some(),
        "runs_elsewhere_plugin": elsewhere.as_ref().and_then(|entry| entry.plugin.clone()),
        "runs_elsewhere_note": elsewhere.as_ref().map(|entry| entry.message()),
    }))
}

/// `GET /api/profiles`.
pub(super) async fn list_profiles(State(state): State<GatewayState>) -> Response {
    let root = state_root(&state.profile_root);
    let result = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
        let profiles = Profiles::at(root).map_err(|error| format!("{error:#}"))?;
        let listed = profiles.list(None).map_err(|error| format!("{error:#}"))?;
        let active = profiles
            .active_name()
            .unwrap_or_else(|_| "default".to_owned());
        Ok(listed
            .into_iter()
            .filter_map(|(name, _)| profile_row(&profiles, &name, &active))
            .collect())
    })
    .await;
    match result {
        Ok(Ok(rows)) => Json(json!({"profiles": rows})).into_response(),
        Ok(Err(message)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to list profiles: {message}"),
        ),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to list profiles"),
    }
}

fn parse_object(body: &[u8]) -> Option<serde_json::Map<String, Value>> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

/// `POST /api/profiles`.
pub(super) async fn create_profile(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(raw_name) = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return json_error(StatusCode::BAD_REQUEST, "name is required");
    };
    let name = match normalize_name(raw_name) {
        Ok(name) => name,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    if name == "default" {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Cannot create a profile named 'default' — it is the built-in profile.",
        );
    }
    let explicit_source = object
        .get("clone_from")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|source| !source.is_empty())
        .map(str::to_owned);
    let clone_all = object
        .get("clone_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let clone_from_default = object
        .get("clone_from_default")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let clone_channels = object
        .get("clone_channels")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sync_imports = object
        .get("sync_imports")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mirror_credentials = object
        .get("mirror_credentials")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let share_auth = object
        .get("share_auth")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let no_skills = object
        .get("no_skills")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let description = object
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let soul = object
        .get("soul")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let soul_set = soul.is_some();
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let provider = object
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let mcp_servers = match object.get("mcp_servers") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) if items.iter().all(Value::is_object) => items.clone(),
        Some(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "mcp_servers must be a list of MCPServerCreate objects",
            );
        }
    };
    let keep_skills = match object.get("keep_skills") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "keep_skills must be a list of strings",
            );
        }
    };
    let hub_skills: Vec<String> = match object.get("hub_skills") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "hub_skills must be a list of strings",
            );
        }
    };
    let dry_run = object
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || query
            .get("dry_run")
            .or_else(|| query.get("simulate"))
            .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"));
    let source_name = if let Some(source) = explicit_source {
        Some(source)
    } else if clone_all || clone_from_default {
        Some("default".to_owned())
    } else {
        None
    };
    if no_skills && source_name.is_some() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "--no-skills is mutually exclusive with --clone / --clone-from / --clone-all (cloning explicitly copies skills from the source profile).",
        );
    }
    if clone_channels && source_name.is_none() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "--clone-channels only applies to a clone (--clone, --clone-from or --clone-all).",
        );
    }
    if sync_imports && source_name.is_none() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "--sync-imports requires --clone or --clone-from (there is no import manifest to carry over without a source profile).",
        );
    }
    if !mirror_credentials && source_name.is_some() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "--no-credentials cannot be combined with --clone / --clone-from / --clone-all (a clone copies the source's keys); create without cloning instead.",
        );
    }
    let root = state.profile_root.clone();
    let name_for_write = name.clone();
    let source_for_write = source_name.clone();
    let description_for_write = description.clone();
    let memory_registry = state.dashboard.memory_registry();
    let alias_manager = state.dashboard.profile_alias_manager();
    let hub_installer = state.dashboard.profile_hub_skill_installer();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?
            .with_lifecycle_hook(Arc::new(RegistryProfileLifecycleHook::new(memory_registry)));
        let source = match source_for_write.as_deref() {
            Some(source) => {
                let details = profiles.show_details(source).map_err(|error| {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("Source profile does not exist: {error:#}"),
                    )
                })?;
                if !details.path.is_dir() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        format!(
                            "Source profile does not exist at {}",
                            details.path.display()
                        ),
                    ));
                }
                Some(details.path)
            }
            None => None,
        };
        let target = if name_for_write == "default" {
            profiles.state_root().to_path_buf()
        } else {
            profiles.state_root().join("profiles").join(&name_for_write)
        };
        if dry_run {
            if std::fs::symlink_metadata(&target).is_ok() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("A profile named '{name_for_write}' already exists."),
                ));
            }
            return Ok(json!({
                "ok": true,
                "dry_run": true,
                "name": name_for_write,
                "path": target.display().to_string(),
                "clone_from": source_name,
                "clone_all": source.is_some() && clone_all,
                "clone_channels": clone_channels,
                "sync_imports": sync_imports,
                "no_skills": no_skills,
                "model": model,
                "provider": provider,
                "soul_set": soul_set,
                "mcp_server_count": mcp_servers.len(),
                "keep_skills": keep_skills,
                "mirror_credentials": mirror_credentials,
                "share_auth": share_auth,
            }));
        }
        let fresh = source.is_none();
        let _guard = state_write_lock();
        let options = CreateOptions {
            clone_from: source,
            clone_all,
            clone_channels,
            sync_imports,
            soul,
            no_skills,
            description: description_for_write,
            launch_home: None,
            mirror_credentials,
            share_auth,
        };
        let created = profiles
            .create_with_report(&name_for_write, &options)
            .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        let path = created.path;
        let mut warnings: Vec<String> = created.mirror.warnings.clone();
        if fresh
            && !no_skills
            && let Some(bundled) = hermes_config::skills::bundled_skills_dir()
        {
            match hermes_tools::skills_sync::sync_skills(&path, &bundled, true) {
                Ok(_) => {}
                Err(error) => warnings.push(format!(
                    "Skills could not be seeded. Run `{name_for_write} update` to retry. ({error})"
                )),
            }
        }
        let provision_options = ProvisionOptions {
            model,
            provider,
            mcp_servers,
            keep_skills,
        };
        let validate_mcp = |server: &str, entry: &Value| {
            hermes_tools::mcp::security::validate_mcp_server_entry(server, entry)
        };
        let validate_model = |provider: &str, _model: &str| -> Result<(), String> {
            if provider_known_for_create(&profiles, &path, provider) {
                Ok(())
            } else {
                Err(format!("Unknown provider '{provider}'."))
            }
        };
        let report = profile_provision::apply_provisioning(
            &path,
            &provision_options,
            Some(&validate_mcp),
            Some(&validate_model),
        );
        warnings.extend(report.warnings);
        let _ = alias_manager.create_for(&name_for_write);
        let mut hub_installs = Vec::new();
        for identifier in &hub_skills {
            match hub_installer.install(&name_for_write, identifier) {
                ProfileHubSkillOutcome::Started(pid) => {
                    hub_installs.push(json!({"identifier": identifier, "pid": pid}));
                }
                ProfileHubSkillOutcome::Failed(error) => {
                    hub_installs.push(json!({"identifier": identifier, "pid": null}));
                    warnings.push(format!(
                        "Spawning hub-skill install {identifier} for new profile {} failed: {error}",
                        name_for_write
                    ));
                }
            }
        }
        Ok(json!({
            "ok": true,
            "name": name_for_write,
            "path": path.display().to_string(),
            "clone_from": source_name,
            "clone_all": clone_all,
            "clone_channels": clone_channels,
            "sync_imports": sync_imports,
            "soul_set": soul_set,
            "no_skills": no_skills,
            "model_set": report.model_set,
            "model_error": report.model_error.unwrap_or_default(),
            "mcp_written": report.mcp_written,
            "skills_disabled": report.skills_disabled,
            "hub_installs": hub_installs,
            "mirrored": created.mirror.to_json(),
            "warnings": warnings,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create profile",
        ),
    }
}

fn provider_known_for_create(profiles: &Profiles, target: &Path, provider: &str) -> bool {
    let trimmed = provider.trim();
    if trimmed.is_empty() {
        return false;
    }
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "auto" | "custom" | "local" | "moa"
    ) {
        return true;
    }
    let normalized = hermes_providers::catalog::normalize_provider(trimmed);
    if hermes_providers::registry::profile(trimmed).is_some()
        || hermes_providers::registry::route_profile(trimmed).is_some()
        || hermes_providers::registry::profile(&normalized).is_some()
        || hermes_providers::registry::route_profile(&normalized).is_some()
    {
        return true;
    }
    let builtin = hermes_providers::registry::is_builtin_name(
        &hermes_config::providers::normalize_name(trimmed),
    );
    for root in [profiles.state_root().to_path_buf(), target.to_path_buf()] {
        let Ok(raw) = hermes_config::profile_config::read_config(&root) else {
            continue;
        };
        let Ok(config) = hermes_config::model::ModelConfig::parse(&raw) else {
            continue;
        };
        if config.custom_providers.find(trimmed, builtin).is_some() {
            return true;
        }
    }
    false
}

fn profiles_for_state_root(profile_root: &Path) -> Result<Profiles, (StatusCode, String)> {
    Profiles::at(state_root(profile_root))
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))
}

fn resolve_profile_dir(
    profiles: &Profiles,
    raw_name: &str,
) -> Result<(String, PathBuf), (StatusCode, String)> {
    let name =
        normalize_name(raw_name).map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
    let dir = profiles.meta_dir(&name).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            format!("Profile '{name}' does not exist."),
        )
    })?;
    Ok((name, dir))
}

fn transfer_error_status(message: &str) -> StatusCode {
    let lower = message.to_lowercase();
    if lower.contains("no profile named")
        || lower.contains("archive not found")
        || lower.contains("does not exist")
        || lower.contains("unavailable")
    {
        StatusCode::NOT_FOUND
    } else if lower.contains("already exists") {
        StatusCode::CONFLICT
    } else if lower.contains("unsafe archive")
        || lower.contains("unsupported archive")
        || lower.contains("invalid")
        || lower.contains("could not determine")
        || lower.contains("must contain")
        || lower.contains("cannot import")
        || lower.contains("cannot delete")
        || lower.contains("no safe automatic")
        || lower.contains("symlink")
        || lower.contains("archive is")
        || lower.contains("archive has")
        || lower.contains("archive root")
    {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// `PATCH /api/profiles/{name}`.
pub(super) async fn rename_profile(
    State(state): State<GatewayState>,
    AxumPath(raw_name): AxumPath<String>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(new_name) = object.get("new_name").and_then(Value::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "new_name is required");
    };
    let new_name = new_name.trim().to_owned();
    let name = match normalize_name(&raw_name) {
        Ok(name) => name,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    let current = current_profile(&state);
    if name != "default" && name == current.to_ascii_lowercase() {
        return json_error(
            StatusCode::CONFLICT,
            format!("Cannot rename profile '{name}': this dashboard is serving it."),
        );
    }
    if name == "default" {
        if new_name.is_empty() {
            return json_error(StatusCode::BAD_REQUEST, "Display name cannot be empty.");
        }
        let root = state.profile_root.clone();
        let cleaned = new_name.clone();
        let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
            let profiles = profiles_for_state_root(&root)?;
            let _guard = state_write_lock();
            let cleaned = profiles
                .set_display_name("default", &cleaned)
                .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
            Ok(json!({
                "ok": true,
                "name": "default",
                "display_name": cleaned,
                "path": profiles.state_root().display().to_string(),
            }))
        })
        .await;
        return match result {
            Ok(Ok(value)) => Json(value).into_response(),
            Ok(Err((status, detail))) => json_error(status, detail),
            Err(_) => json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to rename profile",
            ),
        };
    }
    let root = state.profile_root.clone();
    let old_for_write = name.clone();
    let new_for_write = new_name.clone();
    let memory_registry = state.dashboard.memory_registry();
    let alias_manager = state.dashboard.profile_alias_manager();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?
            .with_lifecycle_hook(Arc::new(RegistryProfileLifecycleHook::new(memory_registry)));
        let (old_canon, old_dir) = profiles
            .rename_preflight(&old_for_write, &new_for_write)
            .map_err(|error| {
                let message = format!("{error:#}");
                let status = if message.contains("No profile named") {
                    StatusCode::NOT_FOUND
                } else if message.contains("already exists") {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::BAD_REQUEST
                };
                (status, message)
            })?;
        let _guard = state_write_lock();
        if gateway_running(&old_dir) {
            stop_gateway(&old_dir);
        }
        let new_dir = profiles
            .rename(&old_canon, &new_for_write)
            .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        let new_canon = new_dir
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| new_for_write.clone());
        let _ =
            hermes_sqlite::rekey_profile_identity(profiles.state_root(), &old_canon, &new_canon);
        let _ = hermes_sqlite::rekey_profile_identity(&new_dir, &old_canon, &new_canon);
        let retargeted = profiles.retarget_active(&old_canon, &new_for_write);
        let _ = alias_manager.remove_for(&old_canon);
        let _ = alias_manager.create_for(&new_canon);
        Ok(json!({
            "ok": true,
            "name": new_canon,
            "path": new_dir.display().to_string(),
            "active_retargeted": retargeted,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to rename profile",
        ),
    }
}

/// `GET /api/profiles/{name}/soul`.
pub(super) async fn get_profile_soul(
    State(state): State<GatewayState>,
    AxumPath(raw_name): AxumPath<String>,
) -> Response {
    let root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?;
        let (_, dir) = resolve_profile_dir(&profiles, &raw_name)?;
        match read_identity_text(&dir, SOUL_FILE) {
            Ok(Some(content)) => Ok(json!({"content": content, "exists": true})),
            Ok(None) => Ok(json!({"content": "", "exists": false})),
            Err(error) => Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not read SOUL.md: {error:#}"),
            )),
        }
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read SOUL.md"),
    }
}

/// `PUT /api/profiles/{name}/soul`.
pub(super) async fn update_profile_soul(
    State(state): State<GatewayState>,
    AxumPath(raw_name): AxumPath<String>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(content) = object.get("content").and_then(Value::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "content is required");
    };
    let content = content.to_owned();
    let root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?;
        let (_, dir) = resolve_profile_dir(&profiles, &raw_name)?;
        let _guard = state_write_lock();
        write_identity_text(&dir, SOUL_FILE, &content).map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not write SOUL.md: {error:#}"),
            )
        })?;
        Ok(json!({"ok": true}))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to write SOUL.md"),
    }
}

/// `PUT /api/profiles/{name}/description`.
pub(super) async fn update_profile_description(
    State(state): State<GatewayState>,
    AxumPath(raw_name): AxumPath<String>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let text = object
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let root = state.profile_root.clone();
    let for_write = text.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?;
        profiles
            .set_description(&raw_name, &for_write)
            .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        Ok(json!({"ok": true, "description": for_write, "description_auto": false}))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update profile description",
        ),
    }
}

/// `POST /api/profiles/{name}/export`.
pub(super) async fn export_profile(
    State(state): State<GatewayState>,
    AxumPath(raw_name): AxumPath<String>,
    body: Bytes,
) -> Response {
    let object = if body.is_empty() {
        None
    } else {
        match parse_object(&body) {
            Some(object) => Some(object),
            None => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
        }
    };
    let output = object
        .as_ref()
        .and_then(|object| object.get("output"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(PathBuf::from);
    let mut extra_files = std::collections::BTreeMap::new();
    if let Some(value) = object.as_ref().and_then(|object| object.get("extra_files")) {
        let Some(map) = value.as_object() else {
            return json_error(
                StatusCode::BAD_REQUEST,
                "extra_files must be an object mapping paths to strings",
            );
        };
        for (path, content) in map {
            let Some(text) = content.as_str() else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "extra_files must be an object mapping paths to strings",
                );
            };
            extra_files.insert(path.clone(), text.to_owned());
        }
    }
    let root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?;
        let scrub = |text: &str| hermes_tools::redact::redact_sensitive_text(text, true);
        let archive = profile_transfer::export_profile_with_extra(
            &profiles,
            &raw_name,
            output.as_deref(),
            &scrub,
            &extra_files,
        )
        .map_err(|error| {
            let message = format!("{error:#}");
            (transfer_error_status(&message), message)
        })?;
        Ok(json!({"ok": true, "archive": archive.display().to_string()}))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to export profile",
        ),
    }
}

/// `POST /api/profiles/import`.
pub(super) async fn import_profile(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(archive) = object
        .get("archive")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    else {
        return json_error(StatusCode::BAD_REQUEST, "archive path is required");
    };
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let root = state.profile_root.clone();
    let alias_manager = state.dashboard.profile_alias_manager();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?;
        let _guard = state_write_lock();
        let profile_dir = profile_transfer::import_profile(&profiles, &archive, name.as_deref())
            .map_err(|error| {
                let message = format!("{error:#}");
                (transfer_error_status(&message), message)
            })?;
        let imported = profile_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_owned();
        let _ = alias_manager.create_for(&imported);
        let overlay_path = profile_dir.join("desktop.json");
        let desktop = if overlay_path.is_file() {
            std::fs::read_to_string(&overlay_path)
                .ok()
                .and_then(|text| {
                    serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok()
                })
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        Ok(json!({
            "ok": true,
            "name": imported,
            "path": profile_dir.display().to_string(),
            "desktop": desktop,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to import profile",
        ),
    }
}

/// `GET /api/profiles/{name}/desktop-overlay`.
pub(super) async fn get_desktop_overlay(
    State(state): State<GatewayState>,
    AxumPath(raw_name): AxumPath<String>,
) -> Response {
    let root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?;
        let (_, dir) = resolve_profile_dir(&profiles, &raw_name)?;
        let path = dir.join("desktop.json");
        if !path.is_file() {
            return Ok(json!({"exists": false, "desktop": null}));
        }
        let text = std::fs::read_to_string(&path).map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not read desktop.json: {error}"),
            )
        })?;
        let desktop: Value =
            serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not read desktop.json: {error}"),
                )
            })?;
        Ok(json!({"exists": true, "desktop": desktop}))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read desktop overlay",
        ),
    }
}

/// `GET /api/profiles/active`.
pub(super) async fn get_active_profile(State(state): State<GatewayState>) -> Response {
    let root = state_root(&state.profile_root);
    let current = current_profile(&state);
    let result = tokio::task::spawn_blocking(move || -> String {
        Profiles::at(root)
            .ok()
            .and_then(|profiles| profiles.active_name().ok())
            .unwrap_or_else(|| "default".to_owned())
    })
    .await;
    match result {
        Ok(active) => Json(json!({"active": active, "current": current})).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read active profile",
        ),
    }
}

/// `POST /api/profiles/active`.
pub(super) async fn set_active_profile(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(raw_name) = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return json_error(StatusCode::BAD_REQUEST, "name is required");
    };
    let name = match normalize_name(raw_name) {
        Ok(name) => name,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    let root = state.profile_root.clone();
    let name_for_write = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?;
        let _guard = state_write_lock();
        profiles.set_active(&name_for_write).map_err(|error| {
            let message = format!("{error:#}");
            if message.contains("unavailable") || message.contains("does not exist") {
                (
                    StatusCode::NOT_FOUND,
                    format!("Profile '{name_for_write}' does not exist."),
                )
            } else {
                (StatusCode::BAD_REQUEST, message)
            }
        })
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true, "active": name})).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to switch active profile",
        ),
    }
}

/// `DELETE /api/profiles/{name}`.
pub(super) async fn delete_profile(
    State(state): State<GatewayState>,
    AxumPath(raw_name): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let name = match normalize_name(&raw_name) {
        Ok(name) => name,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    if name == "default" {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Cannot delete the default profile.",
        );
    }
    let current = current_profile(&state);
    if name == current.to_ascii_lowercase() {
        return json_error(
            StatusCode::CONFLICT,
            format!("Cannot delete profile '{name}': this dashboard is serving it."),
        );
    }
    let body_dry_run = parse_object(&body)
        .and_then(|object| object.get("dry_run").and_then(Value::as_bool))
        .unwrap_or(false);
    let dry_run = body_dry_run
        || query
            .get("dry_run")
            .or_else(|| query.get("simulate"))
            .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"));
    let root = state.profile_root.clone();
    let name_for_delete = name.clone();
    let alias_manager = state.dashboard.profile_alias_manager();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?;
        let (canon, dir) = profiles.delete_target(&name_for_delete).map_err(|error| {
            let message = format!("{error:#}");
            let status =
                if message.contains("No profile named") || message.contains("does not exist") {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::BAD_REQUEST
                };
            (status, message)
        })?;
        let running = gateway_running(&dir);
        if dry_run {
            return Ok(json!({
                "ok": true,
                "dry_run": true,
                "name": canon,
                "path": dir.display().to_string(),
                "gateway_running": running,
                "would_delete": true,
            }));
        }
        let _guard = state_write_lock();
        let stopped = if running {
            Some(format!("{:?}", stop_gateway(&dir)))
        } else {
            None
        };
        let retargeted = profiles.retarget_active(&canon, "default");
        profiles
            .remove_dir(&dir)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        let _ = hermes_sqlite::purge_profile_identity(profiles.state_root(), &canon);
        let _ = alias_manager.remove_for(&canon);
        Ok(json!({
            "ok": true,
            "name": canon,
            "path": dir.display().to_string(),
            "deleted": true,
            "retargeted_active": retargeted,
            "gateway_stopped": stopped,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to delete profile",
        ),
    }
}

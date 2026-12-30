//! Profile management RPCs (`profiles.create`, `profiles.describe`, `profiles.configure`,
//! `profiles.get_asset`, `profiles.set_asset`) and profile roster metadata helpers.
//!
//! Profile directories, config and metadata primitives come from `hermes_config`; this module
//! adds the RPC validation/error envelopes, profile asset storage (`<profile>/assets/avatar.*`)
//! and the `profile.yaml` `ui_meta` compare-and-swap fields.

use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_config::document::{self, get_path, set_text, unset_text};
use hermes_config::profile_config::{read_config, read_soul, write_config_text};
use hermes_config::profile_provision::write_profile_model;
use hermes_config::profiles::{ProfileShowDetails, Profiles};
use hermes_tools::mcp::manage;
use serde_json::{Map, Value, json};

use crate::files;
use crate::protocol::RpcError;

const E_NAME_REQUIRED_CREATE: i32 = 4061;
const E_CREATE_REFUSED: i32 = 4062;
const E_CREATE_FAILED: i32 = 5062;
const E_NAME_REQUIRED: i32 = 4063;
const E_NOT_FOUND: i32 = 4064;
const E_CONFIG: i32 = 5064;
const E_ASSET_IO: i32 = 5065;
const E_ASSET_GET: i32 = 5066;
const E_ASSET_KIND: i32 = 4066;
const E_ASSET_DATA_REQUIRED: i32 = 4067;
const E_ASSET_BASE64: i32 = 4068;
const E_ASSET_TOO_LARGE: i32 = 4069;
const E_ASSET_FORMAT: i32 = 4070;
const MAX_ASSET_BYTES: usize = 2_000_000;
const ASSET_EXTS: [(&str, &str); 3] = [
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("webp", "image/webp"),
];

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => {
            !text.trim().is_empty()
                && !matches!(
                    text.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
        }
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn truthy_or(value: Option<&Value>, default: bool) -> bool {
    match value {
        None | Some(Value::Null) => default,
        Some(_) => truthy(value),
    }
}

fn clean_names(values: &[Value]) -> Vec<String> {
    let mut names = Vec::new();
    for value in values {
        let Some(text) = value.as_str() else {
            continue;
        };
        let text = text.trim();
        if !text.is_empty() && !names.iter().any(|name: &String| name == text) {
            names.push(text.to_owned());
        }
    }
    names
}

fn resolve_profile(profiles: &Profiles, name: &str) -> Result<(String, PathBuf), RpcError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(RpcError::new(E_NAME_REQUIRED, "name required"));
    }
    let normalized = hermes_config::profiles::normalize_name(name)
        .map_err(|_| RpcError::new(E_NOT_FOUND, format!("profile '{name}' not found")))?;
    let details: ProfileShowDetails = profiles
        .show_details(&normalized)
        .map_err(|_| RpcError::new(E_NOT_FOUND, format!("profile '{name}' not found")))?;
    if !details.path.is_dir() {
        return Err(RpcError::new(
            E_NOT_FOUND,
            format!("profile '{name}' not found"),
        ));
    }
    Ok((normalized, details.path))
}

fn active_profile_path(profiles: &Profiles) -> Result<PathBuf, RpcError> {
    let listed = profiles
        .list(None)
        .map_err(|error| RpcError::new(E_CREATE_FAILED, format!("{error:#}")))?;
    let active = listed
        .iter()
        .find(|(_, selected)| *selected)
        .map(|(name, _)| name.clone())
        .unwrap_or_else(|| "default".to_owned());
    profiles
        .show_details(&active)
        .map(|details| details.path)
        .map_err(|error| RpcError::new(E_CREATE_FAILED, format!("{error:#}")))
}

fn read_profile_yaml(profile_dir: &Path) -> Map<String, Value> {
    let path = profile_dir.join("profile.yaml");
    let Ok(text) = fs::read_to_string(&path) else {
        return Map::new();
    };
    document::parse_document(text.trim_start_matches('\u{feff}'))
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn clean_revisions(raw: Option<&Value>) -> Map<String, Value> {
    let mut revisions = Map::new();
    let Some(object) = raw.and_then(Value::as_object) else {
        return revisions;
    };
    for (key, value) in object {
        if let Some(number) = value.as_i64() {
            revisions.insert(key.clone(), json!(number.max(0)));
        }
    }
    revisions
}

/// `(ui_meta, ui_meta_revisions, has_avatar)` fields attached to `profiles.list` rows.
pub(crate) fn roster_ui_fields(profile_dir: &Path) -> (Value, Value, bool) {
    let raw = read_profile_yaml(profile_dir);
    let revisions = Value::Object(clean_revisions(raw.get("_ui_meta_revisions")));
    let ui_meta = raw
        .get("ui_meta")
        .filter(|value| value.as_object().is_some_and(|object| !object.is_empty()))
        .cloned()
        .unwrap_or(Value::Null);
    let has_avatar = ASSET_EXTS.iter().any(|(ext, _)| {
        profile_dir
            .join("assets")
            .join(format!("avatar.{ext}"))
            .is_file()
    });
    (ui_meta, revisions, has_avatar)
}

fn write_profile_yaml(profile_dir: &Path, text: &str) -> Result<(), String> {
    files::atomic_replace(&profile_dir.join("profile.yaml"), text.as_bytes())
        .map_err(|error| error.to_string())
}

fn configure_ui_meta(
    profile_dir: &Path,
    params: &Map<String, Value>,
    applied: &mut Map<String, Value>,
) {
    applied.insert("ui_meta".to_owned(), json!(false));
    let Some(incoming) = params.get("ui_meta").and_then(Value::as_object) else {
        return;
    };
    if serde_json::to_string(incoming)
        .map(|text| text.len() > 65536)
        .unwrap_or(true)
    {
        return;
    }
    let expected = match params.get("ui_meta_expected_revisions") {
        None | Some(Value::Null) => None,
        Some(Value::Object(expected)) => Some(expected.clone()),
        Some(_) => return,
    };
    let path = profile_dir.join("profile.yaml");
    let text = fs::read_to_string(&path)
        .unwrap_or_default()
        .trim_start_matches('\u{feff}')
        .to_owned();
    let existing = document::parse_document(&text).unwrap_or_else(|_| json!({}));
    let raw_meta = existing.as_object().cloned().unwrap_or_default();
    let mut revisions = clean_revisions(raw_meta.get("_ui_meta_revisions"));
    if let Some(expected) = expected.as_ref() {
        let mut conflicts = Map::new();
        for key in incoming.keys() {
            let actual = revisions.get(key).and_then(Value::as_i64).unwrap_or(0);
            let wanted = expected.get(key).and_then(Value::as_i64);
            let valid_wanted = expected.get(key).is_none_or(|value| {
                value
                    .as_i64()
                    .is_some_and(|number| number >= 0 && *value == json!(number))
            });
            if !valid_wanted || wanted != Some(actual) {
                conflicts.insert(
                    key.clone(),
                    json!({
                        "expected": expected.get(key).cloned().unwrap_or(Value::Null),
                        "actual": actual,
                    }),
                );
            }
        }
        if !conflicts.is_empty() {
            let mut revision_rows = Map::new();
            for key in incoming.keys() {
                revision_rows.insert(
                    key.clone(),
                    json!(revisions.get(key).and_then(Value::as_i64).unwrap_or(0)),
                );
            }
            applied.insert("ui_meta_conflicts".to_owned(), Value::Object(conflicts));
            applied.insert("ui_meta_revisions".to_owned(), Value::Object(revision_rows));
            return;
        }
    }
    let mut current = raw_meta
        .get("ui_meta")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut touched = Map::new();
    for (key, value) in incoming {
        if value.is_null() {
            current.remove(key);
        } else {
            current.insert(key.clone(), value.clone());
        }
        let next = revisions.get(key).and_then(Value::as_i64).unwrap_or(0) + 1;
        revisions.insert(key.clone(), json!(next));
        touched.insert(key.clone(), json!(next));
    }
    let mut updated = text;
    let ui_result = if current.is_empty() {
        unset_text(&updated, "ui_meta").map(|next| next.unwrap_or(updated.clone()))
    } else {
        set_text(&updated, "ui_meta", &Value::Object(current), true)
    };
    let Ok(next) = ui_result else {
        return;
    };
    updated = next;
    let Ok(next) = set_text(
        &updated,
        "_ui_meta_revisions",
        &Value::Object(revisions),
        true,
    ) else {
        return;
    };
    updated = next;
    if write_profile_yaml(profile_dir, &updated).is_err() {
        return;
    }
    applied.insert("ui_meta".to_owned(), json!(true));
    applied.insert("ui_meta_revisions".to_owned(), Value::Object(touched));
}

fn edit_config(
    profile_dir: &Path,
    edit: impl FnOnce(&str) -> Result<String, String>,
) -> Result<(), String> {
    let raw = read_config(profile_dir).map_err(|error| format!("{error:#}"))?;
    let updated = edit(raw.trim_start_matches('\u{feff}'))?;
    write_config_text(profile_dir, &updated).map_err(|error| format!("{error:#}"))
}

fn configure_toolsets(profile_dir: &Path, names: &[String]) -> bool {
    let result = edit_config(profile_dir, |raw| {
        if names.is_empty() {
            Ok(unset_text(raw, "platform_toolsets.cli")
                .map_err(|error| format!("{error:#}"))?
                .unwrap_or_else(|| raw.to_owned()))
        } else {
            let value = Value::Array(names.iter().map(|name| json!(name)).collect());
            set_text(raw, "platform_toolsets.cli", &value, true)
                .map_err(|error| format!("{error:#}"))
        }
    });
    if result.is_err() {
        return false;
    }
    let Ok(raw) = read_config(profile_dir) else {
        return false;
    };
    match hermes_config::toolsets::platform_toolsets(&raw, "cli") {
        Ok(Some(saved)) => {
            let mut expected = names.to_vec();
            let mut saved = saved;
            expected.sort();
            expected.dedup();
            saved.sort();
            saved.dedup();
            saved == expected
        }
        Ok(None) => names.is_empty(),
        Err(_) => false,
    }
}

fn configure_skills(profile_dir: &Path, names: &[String]) -> bool {
    let result = edit_config(profile_dir, |raw| {
        if names.is_empty() {
            Ok(unset_text(raw, "skills.disabled")
                .map_err(|error| format!("{error:#}"))?
                .unwrap_or_else(|| raw.to_owned()))
        } else {
            let value = Value::Array(names.iter().map(|name| json!(name)).collect());
            set_text(raw, "skills.disabled", &value, true).map_err(|error| format!("{error:#}"))
        }
    });
    if result.is_err() {
        return false;
    }
    let Ok(raw) = read_config(profile_dir) else {
        return false;
    };
    let Ok(config) = document::parse_document(&raw) else {
        return false;
    };
    let saved = hermes_config::skills::config_string_list(
        get_path(&config, "skills.disabled").ok().flatten(),
    );
    saved == names
}

fn configure_mcp_servers(profile_dir: &Path, launch_root: &Path, names: &[String]) -> bool {
    let launch_raw = read_config(launch_root).unwrap_or_default();
    let launch_config = document::parse_document(&launch_raw).unwrap_or(Value::Null);
    let launch_servers = launch_config
        .get("mcp_servers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let result = edit_config(profile_dir, |raw| {
        let existing = document::parse_document(raw).unwrap_or(Value::Null);
        let mut servers = existing
            .get("mcp_servers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for name in names {
            if !servers.contains_key(name)
                && let Some(entry) = launch_servers.get(name)
            {
                servers.insert(name.clone(), entry.clone());
            }
        }
        for (name, entry) in servers.iter_mut() {
            let Some(object) = entry.as_object_mut() else {
                continue;
            };
            object.insert(
                "enabled".to_owned(),
                json!(names.iter().any(|wanted| wanted == name)),
            );
            object.remove("disabled");
        }
        if servers.is_empty() {
            Ok(unset_text(raw, "mcp_servers")
                .map_err(|error| format!("{error:#}"))?
                .unwrap_or_else(|| raw.to_owned()))
        } else {
            set_text(raw, "mcp_servers", &Value::Object(servers), true)
                .map_err(|error| format!("{error:#}"))
        }
    });
    if result.is_err() {
        return false;
    }
    let Ok(raw) = read_config(profile_dir) else {
        return false;
    };
    let Ok(config) = document::parse_document(&raw) else {
        return false;
    };
    let Some(servers) = config.get("mcp_servers").and_then(Value::as_object) else {
        return names.is_empty() || names.iter().all(|name| !launch_servers.contains_key(name));
    };
    servers.iter().all(|(name, entry)| {
        let Some(object) = entry.as_object() else {
            return false;
        };
        let wanted = names.iter().any(|wanted| wanted == name);
        object.get("enabled").and_then(Value::as_bool) == Some(wanted)
            && !object.contains_key("disabled")
    })
}

pub(crate) fn create(
    launch_profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let name = param_string(params, "name");
    if name.is_empty() {
        return Err(RpcError::new(E_NAME_REQUIRED_CREATE, "name required"));
    }
    let profiles = Profiles::at(launch_profile_root.to_path_buf())
        .map_err(|error| RpcError::new(E_CREATE_FAILED, format!("{error:#}")))?;
    let clone_all = truthy(params.get("clone_all"));
    let clone_config = truthy(params.get("clone_config"));
    let explicit_source = params
        .get("clone_from")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|source| !source.is_empty())
        .map(str::to_owned);
    let clone_from = match explicit_source.as_deref() {
        Some(source) => {
            let direct = PathBuf::from(source);
            if direct.is_dir() {
                Some(direct)
            } else {
                let details = profiles.show_details(source).map_err(|_| {
                    RpcError::new(
                        E_CREATE_REFUSED,
                        format!("Source profile does not exist at {}", direct.display()),
                    )
                })?;
                Some(details.path)
            }
        }
        None if clone_all || clone_config => active_profile_path(&profiles).ok(),
        None => None,
    };
    let soul = params
        .get("soul")
        .and_then(Value::as_str)
        .filter(|soul| !soul.trim().is_empty())
        .map(str::to_owned);
    let description = params
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .map(str::to_owned);
    let options = hermes_config::profile_create::CreateOptions {
        clone_from: clone_from.clone(),
        clone_all: clone_all || (explicit_source.is_none() && clone_all),
        clone_channels: truthy(params.get("clone_channels")),
        sync_imports: truthy(params.get("sync_imports")),
        soul: soul.clone(),
        no_skills: truthy(params.get("no_skills")),
        description,
        launch_home: None,
        // The RPC handler mirrors credentials itself after honoring mirror_credentials/share_auth.
        mirror_credentials: false,
        share_auth: false,
    };
    let path = profiles.create_with(&name, &options).map_err(|error| {
        let message = format!("{error:#}");
        let code = if message.contains("already exists")
            || message.contains("invalid profile name")
            || message.contains("mutually exclusive")
            || message.contains("Source profile does not exist")
            || message.contains("--clone")
        {
            E_CREATE_REFUSED
        } else {
            E_CREATE_FAILED
        };
        RpcError::new(code, message)
    })?;
    let mut warnings: Vec<String> = Vec::new();
    let mut model_set = false;
    let model = param_string(params, "model");
    let provider = param_string(params, "provider");
    if !model.is_empty() && !provider.is_empty() {
        match write_profile_model(&path, &provider, &model) {
            Ok(()) => model_set = true,
            Err(error) => warnings.push(format!("model pin failed: {error:#}")),
        }
    }
    let launch_root =
        active_profile_path(&profiles).unwrap_or_else(|_| launch_profile_root.to_path_buf());
    let mirror_credentials = truthy_or(params.get("mirror_credentials"), true);
    let share_auth = truthy_or(params.get("share_auth"), true);
    let mirrored = mirror_profile_state(
        &launch_root,
        &path,
        &mut warnings,
        mirror_credentials,
        share_auth,
        model_set,
    );
    let mut result = Map::new();
    result.insert("ok".to_owned(), json!(true));
    result.insert("name".to_owned(), json!(name));
    result.insert("path".to_owned(), json!(path.to_string_lossy()));
    result.insert("soul_written".to_owned(), json!(soul.is_some()));
    result.insert("model_set".to_owned(), json!(model_set));
    result.insert("mirrored".to_owned(), mirrored.clone());
    result.insert("warnings".to_owned(), json!(warnings));
    if truthy(params.get("report")) {
        result.insert(
            "receipt".to_owned(),
            json!({
                "name": name,
                "path": path.to_string_lossy(),
                "soul_written": soul.is_some(),
                "model_set": model_set,
                "mirrored": mirrored,
                "warnings": warnings,
            }),
        );
    }
    Ok(Value::Object(result))
}

fn env_has_assignments(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|text| {
        text.lines().any(|line| {
            let line = line.trim();
            !line.is_empty() && !line.starts_with('#') && line.contains('=')
        })
    })
}

fn mirror_profile_state(
    launch_root: &Path,
    target: &Path,
    warnings: &mut Vec<String>,
    mirror_credentials: bool,
    share_auth: bool,
    model_set: bool,
) -> Value {
    let mut env_mirrored = false;
    let launch_env = launch_root.join(".env");
    let target_env = target.join(".env");
    if (mirror_credentials || share_auth)
        && launch_env.is_file()
        && !env_has_assignments(&target_env)
    {
        match fs::read(&launch_env) {
            Ok(bytes) => match files::atomic_replace(&target_env, &bytes) {
                Ok(()) => {
                    env_mirrored = true;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&target_env, fs::Permissions::from_mode(0o600));
                    }
                }
                Err(error) => warnings.push(format!("env mirror failed: {error}")),
            },
            Err(error) => warnings.push(format!("env mirror failed: {error}")),
        }
    } else if launch_env.is_file() && target_env.is_file() {
        env_mirrored = true;
    }
    let mut auth_mirrored = false;
    let launch_auth = launch_root.join("auth.json");
    let target_auth = target.join("auth.json");
    if (mirror_credentials || share_auth) && launch_auth.is_file() && !target_auth.exists() {
        match fs::read(&launch_auth) {
            Ok(bytes) => match files::atomic_replace(&target_auth, &bytes) {
                Ok(()) => {
                    auth_mirrored = true;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ =
                            fs::set_permissions(&target_auth, fs::Permissions::from_mode(0o600));
                    }
                }
                Err(error) => warnings.push(format!("auth mirror failed: {error}")),
            },
            Err(error) => warnings.push(format!("auth mirror failed: {error}")),
        }
    } else if target_auth.is_file() {
        auth_mirrored = true;
    }
    let model_inherited = !model_set
        && read_config(target)
            .ok()
            .and_then(|raw| document::parse_document(&raw).ok())
            .and_then(|config| {
                config
                    .pointer("/model/default")
                    .and_then(Value::as_str)
                    .map(|model| !model.trim().is_empty())
            })
            .unwrap_or(false);
    json!({
        "env": env_mirrored,
        "auth": auth_mirrored,
        "model_inherited": model_inherited,
        "voice": false,
    })
}

pub(crate) fn describe(
    launch_profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let profiles = Profiles::at(launch_profile_root.to_path_buf())
        .map_err(|error| RpcError::new(E_NAME_REQUIRED, format!("{error:#}")))?;
    let name = param_string(params, "name");
    let (name, profile_dir) = resolve_profile(&profiles, &name)?;
    let raw = read_config(&profile_dir).unwrap_or_default();
    let config = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
    let meta = profiles.read_meta(&name).unwrap_or_default();
    let soul = read_soul(&profile_dir).ok().flatten().unwrap_or_default();
    let provider = config
        .pointer("/model/provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let default_model = config
        .pointer("/model/default")
        .or_else(|| config.pointer("/model/model"))
        .or_else(|| config.pointer("/model/name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let disabled: Vec<String> = hermes_config::skills::config_string_list(
        get_path(&config, "skills.disabled").ok().flatten(),
    )
    .into_iter()
    .map(|skill| skill.to_ascii_lowercase())
    .collect();
    let skills: Vec<Value> = hermes_config::profile_provision::installed_skill_names(&profile_dir)
        .into_iter()
        .map(|skill| {
            json!({
                "name": skill,
                "enabled": !disabled.contains(&skill.to_ascii_lowercase()),
            })
        })
        .collect();
    let enabled_toolsets = crate::server::enabled_toolset_names(&raw, "cli");
    let pinned = hermes_config::toolsets::platform_toolsets(&raw, "cli")
        .ok()
        .flatten();
    let mut toolset_names: Vec<&'static str> = hermes_tools::registry::TOOLSETS
        .iter()
        .map(|toolset| toolset.name())
        .filter(|name| hermes_config::toolsets::toolset_allowed_for_platform(name, "cli"))
        .collect();
    toolset_names.sort_unstable();
    let toolsets: Vec<Value> = toolset_names
        .into_iter()
        .map(|name| {
            let label = crate::server::toolset_label(name);
            json!({
                "name": name,
                "label": label,
                "description": label,
                "tool_count": hermes_tools::toolset_scope::tool_names_for_toolset(name).len(),
                "enabled": enabled_toolsets.iter().any(|enabled| enabled == name),
            })
        })
        .collect();
    let mcp_servers: Vec<Value> = manage::configured_servers(&profile_dir)
        .into_iter()
        .map(|(name, entry)| {
            let transport = if entry.get("url").is_some_and(Value::is_string) {
                "http"
            } else {
                "stdio"
            };
            json!({
                "name": name,
                "enabled": manage::entry_enabled(&entry),
                "transport": transport,
            })
        })
        .collect();
    Ok(json!({
        "name": name,
        "description": meta.description,
        "soul": soul,
        "model": {"provider": provider, "default": default_model},
        "skills": skills,
        "toolsets": toolsets,
        "toolsets_pinned": pinned.is_some(),
        "mcp_servers": mcp_servers,
    }))
}

fn ignored_user_config() -> bool {
    std::env::var("HERMES_IGNORE_USER_CONFIG")
        .ok()
        .is_some_and(|value| truthy(Some(&json!(value))))
}

pub(crate) fn configure(
    launch_profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    if ignored_user_config() {
        return Err(RpcError::new(
            E_CONFIG,
            "configuration writes are ignored because --ignore-user-config is active",
        ));
    }
    let profiles = Profiles::at(launch_profile_root.to_path_buf())
        .map_err(|error| RpcError::new(E_CONFIG, format!("{error:#}")))?;
    let name = param_string(params, "name");
    let (name, profile_dir) = resolve_profile(&profiles, &name)?;
    let launch_root =
        active_profile_path(&profiles).unwrap_or_else(|_| launch_profile_root.to_path_buf());
    let mut applied = Map::new();
    if params.get("ui_meta").is_some_and(Value::is_object) {
        configure_ui_meta(&profile_dir, params, &mut applied);
    }
    if let Some(soul) = params.get("soul").and_then(Value::as_str) {
        let ok = hermes_config::profile_config::write_soul(&profile_dir, soul).is_ok();
        applied.insert("soul".to_owned(), json!(ok));
    }
    if let Some(description) = params.get("description").and_then(Value::as_str) {
        let ok = profiles.set_description(&name, description).is_ok();
        applied.insert("description".to_owned(), json!(ok));
    }
    let model = param_string(params, "model");
    let provider = param_string(params, "provider");
    if !model.is_empty() && !provider.is_empty() {
        let ok = write_profile_model(&profile_dir, &provider, &model).is_ok();
        applied.insert("model".to_owned(), json!(ok));
    }
    if let Some(items) = params.get("disabled_skills").and_then(Value::as_array) {
        let names = clean_names(items);
        let ok = configure_skills(&profile_dir, &names);
        applied.insert("skills".to_owned(), json!(ok));
    }
    if let Some(items) = params.get("enabled_toolsets").and_then(Value::as_array) {
        let names = clean_names(items);
        let ok = configure_toolsets(&profile_dir, &names);
        applied.insert("toolsets".to_owned(), json!(ok));
    }
    if let Some(items) = params.get("enabled_mcp_servers").and_then(Value::as_array) {
        let names = clean_names(items);
        let ok = configure_mcp_servers(&profile_dir, &launch_root, &names);
        applied.insert("mcp_servers".to_owned(), json!(ok));
    }
    let ok = applied.values().all(|value| match value {
        Value::Bool(flag) => *flag,
        _ => true,
    });
    Ok(json!({"ok": ok, "applied": applied}))
}

fn decode_asset_data(data: &str) -> Result<Vec<u8>, RpcError> {
    let payload = if data.starts_with("data:") {
        let Some((prefix, rest)) = data.split_once(",") else {
            return Err(RpcError::new(E_ASSET_BASE64, "data is not valid base64"));
        };
        if !matches!(
            prefix,
            "data:image/png;base64" | "data:image/jpeg;base64" | "data:image/webp;base64"
        ) {
            return Err(RpcError::new(E_ASSET_BASE64, "data is not valid base64"));
        }
        rest
    } else {
        data
    };
    BASE64
        .decode(payload.trim())
        .map_err(|_| RpcError::new(E_ASSET_BASE64, "data is not valid base64"))
}

fn asset_magic_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some("jpg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

fn list_asset_files(assets_dir: &Path, asset: &str) -> Vec<PathBuf> {
    ASSET_EXTS
        .iter()
        .map(|(ext, _)| assets_dir.join(format!("{asset}.{ext}")))
        .filter(|path| path.is_file())
        .collect()
}

pub(crate) fn set_asset(
    launch_profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let raw_name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw_name.is_empty() {
        return Err(RpcError::new(E_NAME_REQUIRED, "name required"));
    }
    let asset = params
        .get("asset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|asset| !asset.is_empty())
        .unwrap_or("avatar")
        .to_ascii_lowercase();
    if asset != "avatar" {
        return Err(RpcError::new(
            E_ASSET_KIND,
            format!("unknown asset '{asset}' (supported: avatar)"),
        ));
    }
    let profiles = Profiles::at(launch_profile_root.to_path_buf())
        .map_err(|error| RpcError::new(E_ASSET_IO, format!("{error:#}")))?;
    let (_, profile_dir) = resolve_profile(&profiles, raw_name)?;
    let assets_dir = profile_dir.join("assets");
    if truthy(params.get("clear")) {
        let existing = list_asset_files(&assets_dir, &asset);
        let mut removed = 0usize;
        for path in existing {
            if fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        return Ok(json!({
            "ok": true,
            "asset": asset,
            "size": 0,
            "removed": removed,
        }));
    }
    let data = params.get("data").and_then(Value::as_str).unwrap_or("");
    if data.trim().is_empty() {
        return Err(RpcError::new(
            E_ASSET_DATA_REQUIRED,
            "data required (data URL or base64)",
        ));
    }
    let blob = decode_asset_data(data)?;
    if blob.len() > MAX_ASSET_BYTES {
        return Err(RpcError::new(
            E_ASSET_TOO_LARGE,
            format!("asset too large ({} bytes; max 2MB)", blob.len()),
        ));
    }
    let Some(ext) = asset_magic_ext(&blob) else {
        return Err(RpcError::new(
            E_ASSET_FORMAT,
            "unsupported image format (PNG/JPEG/WebP only)",
        ));
    };
    if let Err(error) = fs::create_dir_all(&assets_dir) {
        return Err(RpcError::new(E_ASSET_IO, error.to_string()));
    }
    for path in list_asset_files(&assets_dir, &asset) {
        let _ = fs::remove_file(path);
    }
    let target = assets_dir.join(format!("{asset}.{ext}"));
    if let Err(error) = files::atomic_replace(&target, &blob) {
        return Err(RpcError::new(E_ASSET_IO, error.to_string()));
    }
    Ok(json!({
        "ok": true,
        "asset": asset,
        "size": blob.len(),
    }))
}

pub(crate) fn get_asset(
    launch_profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let raw_name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let asset = params
        .get("asset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|asset| !asset.is_empty())
        .unwrap_or("avatar")
        .to_ascii_lowercase();
    let profiles = Profiles::at(launch_profile_root.to_path_buf())
        .map_err(|error| RpcError::new(E_ASSET_GET, format!("{error:#}")))?;
    let (_, profile_dir) = resolve_profile(&profiles, raw_name)?;
    let assets_dir = profile_dir.join("assets");
    for (ext, mime) in ASSET_EXTS {
        let target = assets_dir.join(format!("{asset}.{ext}"));
        if target.is_file() {
            let blob =
                fs::read(&target).map_err(|error| RpcError::new(E_ASSET_GET, error.to_string()))?;
            return Ok(json!({
                "found": true,
                "mime": mime,
                "size": blob.len(),
                "data": format!("data:{mime};base64,{}", BASE64.encode(&blob)),
            }));
        }
    }
    Ok(json!({"found": false}))
}

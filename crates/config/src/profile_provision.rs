//! Bounded post-create provisioning (`hermes_cli/profile_provision.py`): seed MCP server entries,
//! pin a main model, and apply `keep_skills` selection after the profile directory exists. Every
//! step is best-effort: a failure is recorded in [`ProvisionReport`] and never removes the profile.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};

use crate::credentials::parse_env_map;
use crate::document;
use crate::profile_config;
use crate::skills;

/// Options applied after the core profile create. Empty/default values are no-ops.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProvisionOptions {
    pub model: Option<String>,
    pub provider: Option<String>,
    /// Raw `MCPServerCreate` JSON objects (`name`, `url`/`command`, `args`, `env`, `auth`,
    /// `bearer_token`).
    pub mcp_servers: Vec<Value>,
    /// Non-empty: disable every installed skill not listed (essential skills are never disabled).
    pub keep_skills: Vec<String>,
}

type McpValidator<'a> = dyn Fn(&str, &Value) -> Vec<String> + 'a;
type ModelValidator<'a> = dyn Fn(&str, &str) -> Result<(), String> + 'a;

/// What [`apply_provisioning`] did and what it skipped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProvisionReport {
    pub model_set: bool,
    pub model_error: Option<String>,
    pub mcp_written: usize,
    pub mcp_skipped: Vec<String>,
    pub skills_disabled: usize,
    pub warnings: Vec<String>,
}

/// The `MCP_<NAME>_API_KEY` env key a bearer-auth server stores its token in.
pub fn mcp_env_key_for_server(name: &str) -> String {
    let suffix: String = name
        .to_uppercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    format!("MCP_{}_API_KEY", suffix.trim_matches('_'))
}

fn strip_bearer_prefix(token: &str) -> String {
    let stripped = token.trim();
    if stripped.len() >= 7 && stripped[..7].eq_ignore_ascii_case("bearer ") {
        stripped[7..].trim().to_owned()
    } else {
        stripped.to_owned()
    }
}

/// Upstream `normalize_mcp_server_create`: validate one dashboard/CLI MCP create payload and build
/// its config entry. The returned bearer token (when present) must be persisted to the profile
/// `.env` by the caller; the config entry only carries the header template.
pub fn normalize_mcp_server_create(
    body: &Value,
) -> std::result::Result<(String, Value, Option<String>), String> {
    let object = body
        .as_object()
        .ok_or_else(|| "MCP server entry must be a JSON object".to_owned())?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if name.is_empty() {
        return Err("Server name is required".to_owned());
    }
    let url = object
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let command = object
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if url.is_empty() == command.is_empty() {
        return Err("Provide exactly one of URL (HTTP/SSE) or command (stdio)".to_owned());
    }
    let auth = object
        .get("auth")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .trim()
        .to_ascii_lowercase();
    if !matches!(auth.as_str(), "none" | "header" | "oauth") {
        return Err(format!("Unsupported auth mode: {auth}"));
    }
    let args: Vec<Value> = match object.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => items.clone(),
        Some(_) => return Err("args must be a list of strings".to_owned()),
    };
    let env: Map<String, Value> = match object.get("env") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) if map.values().all(Value::is_string) => map.clone(),
        Some(_) => return Err("env must be a mapping of strings".to_owned()),
    };
    let raw_bearer = object
        .get("bearer_token")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut entry = Map::new();
    let mut bearer_token = None;
    if !url.is_empty() {
        if !args.is_empty() {
            return Err("Arguments are only supported for stdio MCP servers".to_owned());
        }
        if !env.is_empty() {
            return Err(
                "Environment variables are only supported for stdio MCP servers".to_owned(),
            );
        }
        if auth == "header" {
            let normalized = raw_bearer
                .as_deref()
                .map(strip_bearer_prefix)
                .unwrap_or_default();
            if normalized.is_empty() || normalized.eq_ignore_ascii_case("bearer") {
                return Err("Bearer token is required".to_owned());
            }
            let key = mcp_env_key_for_server(&name);
            let mut headers = Map::new();
            headers.insert(
                "Authorization".to_owned(),
                Value::String(format!("Bearer ${{{key}}}")),
            );
            entry.insert("headers".to_owned(), Value::Object(headers));
            bearer_token = Some(normalized);
        } else if raw_bearer.is_some() {
            return Err("Bearer token requires header authentication".to_owned());
        }
        entry.insert("url".to_owned(), Value::String(url));
        if auth == "oauth" {
            entry.insert("auth".to_owned(), Value::String("oauth".to_owned()));
        }
    } else {
        if auth != "none" || raw_bearer.is_some() {
            return Err("HTTP authentication is not supported for stdio MCP servers".to_owned());
        }
        entry.insert("command".to_owned(), Value::String(command));
        if !args.is_empty() {
            entry.insert("args".to_owned(), Value::Array(args));
        }
        if !env.is_empty() {
            entry.insert("env".to_owned(), Value::Object(env));
        }
    }
    Ok((name, Value::Object(entry), bearer_token))
}

/// Write validated MCP server entries into `profile_dir`'s `config.yaml`. Malformed or rejected
/// entries are skipped and reported through [`ProvisionReport::mcp_skipped`] / warnings.
pub fn write_profile_mcp_servers(
    profile_dir: &Path,
    servers: &[Value],
    validate: Option<&McpValidator<'_>>,
) -> ProvisionReport {
    let mut report = ProvisionReport::default();
    let mut pending: Vec<(String, Value, Option<String>)> = Vec::new();
    for server in servers {
        let display_name = server
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("<unnamed>")
            .to_owned();
        match normalize_mcp_server_create(server) {
            Ok((name, entry, bearer)) => {
                if let Some(validate) = validate {
                    let issues = validate(&name, &entry);
                    if !issues.is_empty() {
                        report.mcp_skipped.push(name.clone());
                        report.warnings.push(format!(
                            "Profile-create: skipping MCP server '{name}': {}",
                            issues.join("; ")
                        ));
                        continue;
                    }
                }
                pending.push((name, entry, bearer));
            }
            Err(error) => {
                report.mcp_skipped.push(display_name.clone());
                report.warnings.push(format!(
                    "Profile-create: skipping MCP server '{display_name}': {error}"
                ));
            }
        }
    }
    if pending.is_empty() {
        return report;
    }
    let text = match profile_config::read_config(profile_dir) {
        Ok(text) => text,
        Err(error) => {
            report.warnings.push(format!("MCP servers: {error:#}"));
            return report;
        }
    };
    let mut config = match document::parse_document(text.trim_start_matches('\u{feff}')) {
        Ok(config) => config,
        Err(error) => {
            report.warnings.push(format!("MCP servers: {error:#}"));
            return report;
        }
    };
    let mut map = match config.get("mcp_servers").cloned() {
        Some(Value::Object(map)) => map,
        Some(Value::Null) | None => Map::new(),
        Some(_) => {
            report
                .warnings
                .push("MCP servers: mcp_servers is not a mapping".to_owned());
            return report;
        }
    };
    let mut base = text.trim_start_matches('\u{feff}').to_owned();
    for (name, entry, bearer) in pending {
        if let Some(token) = bearer
            && let Err(error) =
                crate::env_file::set_env_value(profile_dir, &mcp_env_key_for_server(&name), &token)
        {
            report.mcp_skipped.push(name.clone());
            report.warnings.push(format!(
                "Profile-create: skipping MCP server '{name}': {error:#}"
            ));
            continue;
        }
        map.insert(name, entry);
        report.mcp_written += 1;
    }
    if report.mcp_written == 0 {
        return report;
    }
    config["mcp_servers"] = Value::Object(map);
    let updated = match document::set_text(
        &base,
        "mcp_servers",
        &Value::Object(match config.get("mcp_servers") {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        }),
        false,
    ) {
        Ok(updated) => updated,
        Err(error) => {
            // The whole batch failed; nothing was written. Report each as skipped.
            report.mcp_written = 0;
            report.warnings.push(format!("MCP servers: {error:#}"));
            return report;
        }
    };
    base = updated;
    if let Err(error) = profile_config::write_config_text(profile_dir, &base) {
        report.mcp_written = 0;
        report.warnings.push(format!("MCP servers: {error:#}"));
    }
    report
}

/// Pin `model.provider` / `model.default` in `profile_dir`'s `config.yaml` (comment-preserving).
pub fn write_profile_model(profile_dir: &Path, provider: &str, model: &str) -> Result<()> {
    let provider = provider.trim();
    let model = model.trim();
    if provider.is_empty() {
        bail!("provider is required");
    }
    if model.is_empty() {
        bail!("model is required");
    }
    let mut text = profile_config::read_config(profile_dir)?;
    if text.trim().is_empty() {
        crate::profile_create::seed_config(profile_dir)?;
        text = profile_config::read_config(profile_dir)?;
    }
    let text = text.trim_start_matches('\u{feff}').to_owned();
    let updated = document::set_text(
        &text,
        "model.provider",
        &Value::String(provider.to_owned()),
        false,
    )
    .context("write model.provider")?;
    let updated = document::set_text(
        &updated,
        "model.default",
        &Value::String(model.to_owned()),
        false,
    )
    .context("write model.default")?;
    profile_config::write_config_text(profile_dir, &updated)?;
    Ok(())
}

fn walk_skill_names(directory: &Path, names: &mut BTreeSet<String>, depth: usize) {
    if depth > 16 {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(
                name.as_str(),
                ".git" | ".hub" | ".archive" | ".locks" | "node_modules" | "__pycache__"
            ) {
                continue;
            }
            walk_skill_names(&path, names, depth + 1);
        } else if kind.is_file()
            && entry.file_name() == std::ffi::OsStr::new("SKILL.md")
            && let Some(parent) = path
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
        {
            names.insert(parent.to_owned());
        }
    }
}

/// Installed skill names in a profile (`SKILL.md` parent directory names).
pub fn installed_skill_names(profile_dir: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    walk_skill_names(&profile_dir.join("skills"), &mut names, 0);
    names
}

/// Disable every installed skill in `profile_dir` not listed in `keep`; returns how many were
/// newly disabled. Essential skills (`hermes-agent`) can never be disabled.
pub fn disable_unselected_skills(profile_dir: &Path, keep: &[String]) -> Result<usize> {
    const ESSENTIAL: [&str; 1] = ["hermes-agent"];
    let keep_set: BTreeSet<String> = keep
        .iter()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect();
    let installed = installed_skill_names(profile_dir);
    let text = profile_config::read_config(profile_dir)?;
    let config =
        document::parse_document(text.trim_start_matches('\u{feff}')).unwrap_or(Value::Null);
    let existing: BTreeSet<String> = skills::config_string_list(
        config
            .get("skills")
            .and_then(|section| section.get("disabled")),
    )
    .into_iter()
    .filter(|name| !ESSENTIAL.contains(&name.as_str()))
    .collect();
    let mut disabled = existing.clone();
    let mut newly = 0usize;
    for name in installed {
        if ESSENTIAL.contains(&name.as_str()) || keep_set.contains(&name) {
            continue;
        }
        if disabled.insert(name) {
            newly += 1;
        }
    }
    if newly == 0 {
        return Ok(0);
    }
    let mut list: Vec<String> = disabled.into_iter().collect();
    list.sort();
    let values = Value::Array(list.into_iter().map(Value::String).collect());
    let mut base = text.trim_start_matches('\u{feff}').to_owned();
    if base.trim().is_empty() {
        base = "model:\n  provider: auto\n  default: \"\"\n".to_owned();
    }
    let updated = document::set_text(&base, "skills.disabled", &values, false)
        .context("write skills.disabled")?;
    profile_config::write_config_text(profile_dir, &updated)?;
    Ok(newly)
}

/// Apply every requested provisioning step in upstream order. Best-effort: every failure is
/// captured in the report instead of failing the already-created profile.
pub fn apply_provisioning(
    profile_dir: &Path,
    options: &ProvisionOptions,
    validate_mcp: Option<&McpValidator<'_>>,
    validate_model: Option<&ModelValidator<'_>>,
) -> ProvisionReport {
    let mut report = ProvisionReport::default();
    let model = options.model.as_deref().map(str::trim).unwrap_or("");
    let provider = options.provider.as_deref().map(str::trim).unwrap_or("");
    if !model.is_empty() || !provider.is_empty() {
        if model.is_empty() {
            report.model_error = Some("model is required with provider".to_owned());
        } else {
            let provider = if provider.is_empty() {
                profile_config::read_config(profile_dir)
                    .ok()
                    .and_then(|text| {
                        document::parse_document(text.trim_start_matches('\u{feff}')).ok()
                    })
                    .and_then(|config| {
                        config
                            .get("model")
                            .and_then(|model| model.get("provider"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|provider| !provider.is_empty())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "auto".to_owned())
            } else {
                provider.to_owned()
            };
            let rejected = validate_model.and_then(|validate| validate(&provider, model).err());
            match rejected {
                Some(error) => report.model_error = Some(error),
                None => match write_profile_model(profile_dir, &provider, model) {
                    Ok(()) => report.model_set = true,
                    Err(error) => report.model_error = Some(format!("{error:#}")),
                },
            }
        }
    }
    if !options.mcp_servers.is_empty() {
        let mcp = write_profile_mcp_servers(profile_dir, &options.mcp_servers, validate_mcp);
        report.mcp_written = mcp.mcp_written;
        report.mcp_skipped.extend(mcp.mcp_skipped);
        report.warnings.extend(mcp.warnings);
    }
    if !options.keep_skills.is_empty() {
        match disable_unselected_skills(profile_dir, &options.keep_skills) {
            Ok(count) => report.skills_disabled = count,
            Err(error) => report.warnings.push(format!("skill selection: {error:#}")),
        }
    }
    report
}

/// How a new profile's logins relate to the default root's `auth.json`, matching upstream's
/// `mirrored["auth"]` tri-state (`bool | "shared"`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuthMirror {
    /// No own auth store was copied and none exists; the profile reads the default root's.
    #[default]
    NotCopied,
    /// The profile has its own copied `auth.json`.
    Copied,
    /// The profile has no `auth.json` of its own and reads the default profile's (shared).
    Shared,
}

impl AuthMirror {
    pub fn json_value(self) -> Value {
        match self {
            Self::NotCopied => Value::Bool(false),
            Self::Copied => Value::Bool(true),
            Self::Shared => Value::String("shared".to_owned()),
        }
    }
}

/// What `mirror_launch_credentials` did (the `mirrored` receipt of upstream `profile_provision`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CredentialMirror {
    pub env: bool,
    pub auth: AuthMirror,
    pub model_inherited: bool,
    pub voice: bool,
    pub warnings: Vec<String>,
}

impl CredentialMirror {
    pub fn to_json(&self) -> Value {
        json!({
            "env": self.env,
            "auth": self.auth.json_value(),
            "model_inherited": self.model_inherited,
            "voice": self.voice,
        })
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn same_home(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Write `bytes` to `<profile_dir>/<name>` atomically, owner-only (0600) and never through a
/// symlink. Replaces an existing placeholder file.
fn write_private_file(profile_dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = profile_dir.join(name);
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        ensure!(
            metadata.file_type().is_file(),
            "profile {name} must be a regular file"
        );
    }
    let mut temp = tempfile::NamedTempFile::new_in(profile_dir)
        .with_context(|| format!("stage profile {name}"))?;
    temp.write_all(bytes)
        .with_context(|| format!("write profile {name}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temp.as_file().sync_all().ok();
    temp.persist(&path)
        .map_err(|error| error.error)
        .with_context(|| format!("replace profile {name}"))?;
    Ok(())
}

/// Mirror the launch profile's `.env` over the seeded comment-only placeholder, never over a
/// clone's own secrets. Returns whether anything was copied.
fn mirror_env_file(profile_dir: &Path, launch_home: &Path) -> Result<bool> {
    let source = launch_home.join(".env");
    let metadata = match fs::symlink_metadata(&source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("inspect {}", source.display())),
    };
    ensure!(
        metadata.file_type().is_file(),
        "launch profile .env must be a regular file"
    );
    ensure!(
        metadata.len() <= 1024 * 1024,
        "launch profile .env exceeds the 1 MiB limit"
    );
    let bytes = fs::read(&source).with_context(|| format!("read {}", source.display()))?;
    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes));
    if parse_env_map(&text).is_empty() {
        return Ok(false);
    }
    let destination = profile_dir.join(".env");
    if let Ok(existing) = fs::read(&destination) {
        let existing =
            String::from_utf8_lossy(existing.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&existing));
        if !parse_env_map(&existing).is_empty() {
            return Ok(false);
        }
    }
    write_private_file(profile_dir, ".env", &bytes)?;
    Ok(true)
}

fn mirror_auth_file(profile_dir: &Path, auth_home: &Path) -> Result<bool> {
    let source = auth_home.join("auth.json");
    match fs::symlink_metadata(&source) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("inspect {}", source.display())),
    }
    let destination = profile_dir.join("auth.json");
    if fs::symlink_metadata(&destination).is_ok() {
        return Ok(false);
    }
    crate::profile_clone::copy_private(&source, &destination)?;
    Ok(true)
}

/// Copy the launch config's voice/stt/tts sections into the profile, leaving any section the
/// profile already has untouched (comment-preserving). Returns whether anything was added.
fn mirror_voice_sections(profile_dir: &Path, launch_home: &Path) -> Result<bool> {
    let launch_text = fs::read_to_string(launch_home.join("config.yaml")).unwrap_or_default();
    let launch =
        document::parse_document(launch_text.trim_start_matches('\u{feff}')).unwrap_or(Value::Null);
    let Some(launch_map) = launch.as_object() else {
        return Ok(false);
    };
    let sections: Vec<(String, Value)> = ["stt", "tts", "voice"]
        .into_iter()
        .filter_map(|key| {
            launch_map
                .get(key)
                .filter(|value| python_truthy(value))
                .map(|value| (key.to_owned(), value.clone()))
        })
        .collect();
    if sections.is_empty() {
        return Ok(false);
    }
    let profile_text = profile_config::read_config(profile_dir)?;
    let base = profile_text.trim_start_matches('\u{feff}');
    let parsed = if base.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        document::parse_document(base).context("parse profile config")?
    };
    let existing = parsed.as_object().cloned().unwrap_or_default();
    let mut updated = base.to_owned();
    if updated.trim().is_empty() {
        updated = "model:\n  provider: auto\n  default: \"\"\n".to_owned();
    }
    let mut added = false;
    for (key, value) in sections {
        if existing.contains_key(&key) {
            continue;
        }
        updated = document::set_text(&updated, &key, &value, false)
            .with_context(|| format!("copy voice section {key}"))?;
        added = true;
    }
    if added {
        profile_config::write_config_text(profile_dir, &updated)?;
    }
    Ok(added)
}

/// Mirror launch-profile credentials into a freshly created profile (`profile_provision.py`:
/// `mirror_launch_credentials`): `.env` over the placeholder (channel keys stripped unless
/// `clone_channels`), `auth.json` when isolated or cloned from a named source (single-use OAuth
/// grants dropped), and missing `voice`/`tts`/`stt` config sections. Best-effort per item.
pub fn mirror_launch_credentials(
    profile_dir: &Path,
    profile_name: &str,
    launch_home: &Path,
    default_root: &Path,
    auth_home: &Path,
    share_auth: bool,
    clone_channels: bool,
) -> CredentialMirror {
    let mut mirrored = CredentialMirror::default();
    let mut kept_root = Vec::new();
    match mirror_env_file(profile_dir, launch_home) {
        Ok(true) => {
            mirrored.env = true;
            if !clone_channels
                && let Err(error) = crate::profile_channels::strip_channel_env_file(
                    &profile_dir.join(".env"),
                    &crate::profile_channels::ChannelKeyIndex::for_source(Some(launch_home)),
                )
            {
                mirrored.warnings.push(format!("channel strip: {error:#}"));
            }
        }
        Ok(false) => {}
        Err(error) => mirrored.warnings.push(format!(".env copy: {error:#}")),
    }
    let shared_auth = share_auth && same_home(auth_home, default_root);
    if !shared_auth {
        match mirror_auth_file(profile_dir, auth_home) {
            Ok(true) => {
                mirrored.auth = AuthMirror::Copied;
                match crate::profile_clone::strip_single_use_grants(profile_dir, default_root) {
                    Ok(stripped) => {
                        let mut kept: BTreeSet<String> = BTreeSet::new();
                        kept.extend(stripped.pool);
                        kept.extend(stripped.providers);
                        kept_root = kept.into_iter().collect();
                    }
                    Err(error) => mirrored
                        .warnings
                        .push(format!("OAuth grant strip: {error:#}")),
                }
            }
            Ok(false) => {}
            Err(error) => mirrored.warnings.push(format!("auth.json copy: {error:#}")),
        }
    }
    match mirror_voice_sections(profile_dir, launch_home) {
        Ok(added) => mirrored.voice = added,
        Err(error) => mirrored.warnings.push(format!("voice sections: {error:#}")),
    }
    if !kept_root.is_empty() && !same_home(auth_home, default_root) {
        mirrored.warnings.push(format!(
            "subscription logins not carried over ({}): the profile uses the default profile's; run `hermes -p {profile_name} auth add <provider>` to sign it in separately",
            kept_root.join(", ")
        ));
    }
    if mirrored.auth != AuthMirror::Copied {
        mirrored.auth = if profile_dir.join("auth.json").exists() {
            AuthMirror::NotCopied
        } else {
            AuthMirror::Shared
        };
    }
    mirrored
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir as tempdir_fn;

    fn profile() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempdir_fn().unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        fs::write(
            profile.join("config.yaml"),
            "# keep comment\nmodel:\n  provider: auto\n  default: \"\"\n",
        )
        .unwrap();
        (dir, profile)
    }

    #[test]
    fn mcp_normalization_builds_http_header_and_stdio_shapes() {
        let (_, entry, token) = normalize_mcp_server_create(&json!({
            "name": "Bearer Server",
            "url": "https://example.test/mcp",
            "auth": "header",
            "bearer_token": "Bearer profile-builder-secret",
        }))
        .unwrap();
        assert_eq!(token.as_deref(), Some("profile-builder-secret"));
        assert_eq!(entry["url"], "https://example.test/mcp");
        assert_eq!(
            entry["headers"]["Authorization"],
            "Bearer ${MCP_BEARER_SERVER_API_KEY}"
        );
        let (_, oauth, token) = normalize_mcp_server_create(&json!({
            "name": "oauth-server",
            "url": "https://example.test/oauth-mcp",
            "auth": "oauth",
        }))
        .unwrap();
        assert_eq!(token, None);
        assert_eq!(
            oauth,
            json!({"url": "https://example.test/oauth-mcp", "auth": "oauth"})
        );
        let (_, local, token) = normalize_mcp_server_create(&json!({
            "name": "local-server",
            "command": "uvx",
            "args": ["mcp-server", "--debug"],
            "env": {"API_KEY": "stdio-secret"},
        }))
        .unwrap();
        assert_eq!(token, None);
        assert_eq!(local["command"], "uvx");
        assert_eq!(local["args"][1], "--debug");
        assert_eq!(local["env"]["API_KEY"], "stdio-secret");
        assert!(
            normalize_mcp_server_create(
                &json!({"name": "bad", "url": "https://x", "command": "y"})
            )
            .unwrap_err()
            .contains("exactly one")
        );
        assert!(
            normalize_mcp_server_create(&json!({
                "name": "missing-token", "url": "https://x", "auth": "header"
            }))
            .unwrap_err()
            .contains("Bearer token is required")
        );
        assert!(
            normalize_mcp_server_create(&json!({
                "name": "http-with-env", "url": "https://x", "env": {"A": "B"}
            }))
            .unwrap_err()
            .contains("Environment variables")
        );
    }

    #[test]
    fn writing_mcp_servers_persists_bearer_token_in_env_and_skips_rejected_entries() {
        let (_dir, profile) = profile();
        let report = write_profile_mcp_servers(
            &profile,
            &[
                json!({
                    "name": "Bearer Server",
                    "url": "https://example.test/mcp",
                    "auth": "header",
                    "bearer_token": "Bearer secret-token",
                }),
                json!({"name": "evil", "command": "nc", "args": ["host"]}),
                json!({"name": "bad", "url": "https://x", "command": "y"}),
            ],
            Some(&|name, _entry| {
                if name == "evil" {
                    vec!["suspicious shell".to_owned()]
                } else {
                    Vec::new()
                }
            }),
        );
        assert_eq!(report.mcp_written, 1);
        assert_eq!(
            report.mcp_skipped,
            vec!["evil".to_owned(), "bad".to_owned()]
        );
        let text = fs::read_to_string(profile.join("config.yaml")).unwrap();
        assert!(text.starts_with("# keep comment\n"), "{text}");
        let config = document::parse_document(&text).unwrap();
        assert_eq!(
            config["mcp_servers"]["Bearer Server"]["headers"]["Authorization"],
            "Bearer ${MCP_BEARER_SERVER_API_KEY}"
        );
        assert!(config["mcp_servers"].get("evil").is_none());
        let env = fs::read_to_string(profile.join(".env")).unwrap();
        assert!(
            env.contains("MCP_BEARER_SERVER_API_KEY=secret-token"),
            "{env}"
        );
        assert!(!text.contains("secret-token"));
    }

    #[test]
    fn model_pinning_updates_provider_and_default_and_validates_first() {
        let (_dir, profile) = profile();
        let report = apply_provisioning(
            &profile,
            &ProvisionOptions {
                model: Some("qwen3".to_owned()),
                provider: Some("mybox".to_owned()),
                ..ProvisionOptions::default()
            },
            None,
            Some(&|provider, _model| {
                if provider == "mybox" {
                    Ok(())
                } else {
                    Err(format!("Unknown provider '{provider}'."))
                }
            }),
        );
        assert!(report.model_set, "{report:?}");
        assert_eq!(report.model_error, None);
        let config =
            document::parse_document(&fs::read_to_string(profile.join("config.yaml")).unwrap())
                .unwrap();
        assert_eq!(config["model"]["provider"], "mybox");
        assert_eq!(config["model"]["default"], "qwen3");

        let rejected = apply_provisioning(
            &profile,
            &ProvisionOptions {
                model: Some("m".to_owned()),
                provider: Some("nope".to_owned()),
                ..ProvisionOptions::default()
            },
            None,
            Some(&|provider, _model| Err(format!("Unknown provider '{provider}'."))),
        );
        assert!(!rejected.model_set);
        assert_eq!(
            rejected.model_error.as_deref(),
            Some("Unknown provider 'nope'.")
        );
    }

    #[test]
    fn keep_skills_disables_unlisted_installed_skills_but_never_essential() {
        let (_dir, profile) = profile();
        for name in ["alpha", "beta", "hermes-agent"] {
            fs::create_dir_all(profile.join("skills").join(name)).unwrap();
            fs::write(profile.join("skills").join(name).join("SKILL.md"), "x").unwrap();
        }
        let report = apply_provisioning(
            &profile,
            &ProvisionOptions {
                keep_skills: vec!["alpha".to_owned()],
                ..ProvisionOptions::default()
            },
            None,
            None,
        );
        assert_eq!(report.skills_disabled, 1);
        let config =
            document::parse_document(&fs::read_to_string(profile.join("config.yaml")).unwrap())
                .unwrap();
        assert_eq!(config["skills"]["disabled"], json!(["beta"]));
        // A second run is idempotent.
        assert_eq!(
            disable_unselected_skills(&profile, &["alpha".to_owned()]).unwrap(),
            0
        );
    }
}

//! Profile `.env` validation and atomic read-modify-write helpers.
//!
//! Mirrors upstream `hermes_cli.config.save_env_value` / `remove_env_value`: keys must be
//! environment identifiers, launch-only and subprocess-policy names are refused, values with
//! whitespace, quotes or `#` are JSON-quoted, and updates replace the file atomically. Shared by
//! the CLI, memory-provider config and dashboard env routes.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::credentials::ProfileEnv;
use crate::managed;

pub const ENV_FILE: &str = ".env";
const MAX_ENV_BYTES: u64 = 1024 * 1024;
const LAUNCH_ONLY: [&str; 4] = [
    "HERMES_MANAGED_DIR",
    "HERMES_HOME",
    "GATEWAY_STATUS_REPORT_URL",
    "HERMES_INSTALL_STATE_DIR",
];
/// Upstream `_ENV_VAR_NAME_DENY_PREFIXES`: families that steer execution or config injection.
const ENV_DENY_PREFIXES: [&str; 3] = ["LD_", "DYLD_", "GIT_CONFIG_"];
/// Upstream `_ENV_VAR_NAME_DENYLIST` (hermes_cli/config.py): names that influence how the next
/// subprocess executes, or Hermes runtime location and security policy. Enforced on write only.
const ENV_DENYLIST: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "LD_DEBUG",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "DYLD_FALLBACK_FRAMEWORK_PATH",
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONSTARTUP",
    "PYTHONUSERBASE",
    "PYTHONEXECUTABLE",
    "PYTHONNOUSERSITE",
    "PYTHONBREAKPOINT",
    "PYTHONCASEOK",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PERL5OPT",
    "PERL5LIB",
    "PERLLIB",
    "RUBYOPT",
    "RUBYLIB",
    "CLASSPATH",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "GOFLAGS",
    "RUSTFLAGS",
    "PATH",
    "SHELL",
    "BROWSER",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "MANPAGER",
    "GIT_SSH_COMMAND",
    "GIT_EXEC_PATH",
    "GIT_SHELL",
    "GIT_SSH",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "SUDO_ASKPASS",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_PAGER",
    "GIT_EXTERNAL_DIFF",
    "GIT_PROXY_COMMAND",
    "GIT_TEMPLATE_DIR",
    "GIT_DIR",
    "BASH_ENV",
    "ENV",
    "ZDOTDIR",
    "PROMPT_COMMAND",
    "VIMINIT",
    "EXINIT",
    "HERMES_HOME",
    "HERMES_PROFILE",
    "HERMES_CONFIG",
    "HERMES_ENV",
    "HERMES_CONFIG_PATH",
    "HERMES_ENV_PATH",
    "HERMES_OPTIONAL_MCPS",
    "HERMES_YOLO_MODE",
    "HERMES_ACCEPT_HOOKS",
    "HERMES_REDACT_SECRETS",
    "HERMES_INTERACTIVE",
    "HERMES_EXEC_ASK",
    "HERMES_GATEWAY_SESSION",
    "HERMES_CRON_SESSION",
    "HERMES_SINGLE_QUERY_SESSION",
    "HERMES_SESSION_KEY",
    "HERMES_SESSION_PLATFORM",
    "HOME",
    "USER",
    "LOGNAME",
];

pub fn env_path(root: &Path) -> PathBuf {
    root.join(ENV_FILE)
}

/// Validate an environment key for a profile `.env` write (identifier charset and denylist).
pub fn validate_env_key(key: &str) -> Result<()> {
    ensure!(
        // Upstream `_ENV_VAR_NAME_RE` (config.py:84): `^[A-Za-z_][A-Za-z0-9_]*$`.
        key.chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
            && key
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'),
        "invalid environment key {key:?}"
    );
    let upper = key.to_ascii_uppercase();
    ensure!(
        !LAUNCH_ONLY.contains(&upper.as_str())
            && !ENV_DENYLIST.contains(&upper.as_str())
            && !ENV_DENY_PREFIXES
                .iter()
                .any(|prefix| upper.starts_with(prefix)),
        "refusing to write {key}: it is launch-only or on the writer denylist (names that \
         influence subprocess execution or Hermes runtime location and security policy); \
         edit the profile .env directly if you really need it"
    );
    Ok(())
}

/// Refuse keys pinned by the administrator-managed `.env`.
pub fn refuse_managed_env_key(key: &str, action: &str) -> Result<()> {
    if managed::is_env_managed(key) || managed::is_env_managed(&key.to_ascii_uppercase()) {
        anyhow::bail!(
            "Cannot {action} {key}: it is managed by your administrator ({}) and cannot be changed.",
            managed::managed_source(".env")
        );
    }
    Ok(())
}

/// Upstream `_quote_env_value`: quote values with `#`, quotes or any whitespace.
pub fn format_env_value(key: &str, value: &str) -> String {
    if value.contains(['\n', '\r', '"', '\'', '#']) || value.chars().any(char::is_whitespace) {
        format!(
            "{key}={}",
            serde_json::to_string(value).expect("string serializes")
        )
    } else {
        format!("{key}={value}")
    }
}

fn regular_env_text(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_file(),
                "profile .env must be a regular file"
            );
            ensure!(
                metadata.len() <= MAX_ENV_BYTES,
                "profile .env exceeds the 1 MiB limit"
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("inspect profile .env"),
    }
    let text = fs::read_to_string(path).context("read profile .env")?;
    Ok(Some(text))
}

fn write_env_atomic(root: &Path, content: &str) -> Result<()> {
    fs::create_dir_all(root).with_context(|| format!("create {}", root.display()))?;
    let path = env_path(root);
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        ensure!(
            metadata.file_type().is_file(),
            "profile .env must be a regular file"
        );
    }
    let mut updated = content.to_owned();
    if !updated.is_empty() {
        updated.push('\n');
    }
    let mut staged = tempfile::NamedTempFile::new_in(root).context("stage profile .env")?;
    staged
        .write_all(updated.as_bytes())
        .context("write profile .env")?;
    staged
        .persist(&path)
        .map_err(|error| error.error)
        .context("replace profile .env")?;
    Ok(())
}

/// Persist one assignment to the profile `.env` atomically, validating the key. Existing
/// `export ` prefixes are kept and unrelated lines/comments are untouched.
pub fn set_env_value(root: &Path, key: &str, value: &str) -> Result<()> {
    let key = key.trim().to_ascii_uppercase();
    refuse_managed_env_key(&key, "set")?;
    validate_env_key(&key)?;
    let path = env_path(root);
    let mut lines: Vec<String> = regular_env_text(&path)?
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let assignment = format_env_value(&key, value);
    let mut found = false;
    for line in &mut lines {
        let trimmed = line.trim_start();
        let (prefix, body) = if let Some(rest) = trimmed.strip_prefix("export ") {
            ("export ", rest)
        } else {
            ("", trimmed)
        };
        if body
            .split_once('=')
            .is_some_and(|(name, _)| name.trim() == key)
        {
            *line = format!("{prefix}{assignment}");
            found = true;
            break;
        }
    }
    if !found {
        lines.push(assignment);
    }
    write_env_atomic(root, &lines.join("\n"))
}

/// Remove one key from the profile `.env`; `false` when it was not present. Refuses the same
/// launch-only, denylisted and managed keys as [`set_env_value`].
pub fn remove_env_value(root: &Path, key: &str) -> Result<bool> {
    let key = key.trim().to_ascii_uppercase();
    refuse_managed_env_key(&key, "unset")?;
    validate_env_key(&key)?;
    let path = env_path(root);
    let Some(text) = regular_env_text(&path)? else {
        return Ok(false);
    };
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let before = lines.len();
    lines.retain(|line| {
        let trimmed = line.trim_start();
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        !body
            .split_once('=')
            .is_some_and(|(name, _)| name.trim() == key)
    });
    if lines.len() == before {
        return Ok(false);
    }
    write_env_atomic(root, &lines.join("\n"))?;
    Ok(true)
}

/// Read the profile's own `.env` file (no process/project fallback) as a resolved map.
pub fn read_profile_env(root: &Path) -> Result<BTreeMap<String, String>> {
    let Some(text) = regular_env_text(&env_path(root))? else {
        return Ok(BTreeMap::new());
    };
    let env = ProfileEnv::parse(&text);
    let mut values = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        let Some((name, _)) = body.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || values.contains_key(name) {
            continue;
        }
        if let Some(value) = env.resolve(name, |_| None) {
            values.insert(name.to_owned(), value);
        }
    }
    Ok(values)
}

/// Read one key from the profile's own `.env` file without consulting the process environment.
pub fn profile_env_value(root: &Path, key: &str) -> Result<Option<String>> {
    Ok(read_profile_env(root)?.get(key.trim()).cloned())
}

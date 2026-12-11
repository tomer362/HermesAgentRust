//! Wrapper scripts under `~/.local/bin` (`hermes_cli/profiles.py:279-290,309-330,418-430,
//! 522-654` and `profile_cmd.py:_profile_alias`): `<alias>` runs `hermes -p <profile> "$@"`.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// `_RESERVED_NAMES` plus `default` (profiles.py:280).
const RESERVED: [&str; 6] = ["hermes", "default", "test", "tmp", "root", "sudo"];
/// `_HERMES_SUBCOMMANDS` (profiles.py:283-287).
const SUBCOMMANDS: [&str; 25] = [
    "chat",
    "model",
    "gateway",
    "setup",
    "whatsapp",
    "login",
    "logout",
    "status",
    "cron",
    "doctor",
    "dump",
    "config",
    "pairing",
    "skills",
    "tools",
    "mcp",
    "connectors",
    "sessions",
    "insights",
    "version",
    "update",
    "uninstall",
    "profile",
    "plugins",
    "acp",
];
/// `_WRAPPER_READ_LIMIT`.
const READ_LIMIT: usize = 8192;
const RULE: &str = "Use lowercase letters, numbers, '-' or '_', starting with a letter or number, up to 64 characters";

/// `Path.home() / ".local" / "bin"`.
pub fn wrapper_dir() -> Result<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = std::env::var_os(var).with_context(|| format!("{var} is not set"))?;
    Ok(PathBuf::from(home).join(".local").join("bin"))
}

pub fn wrapper_path(alias: &str) -> Result<PathBuf> {
    let file = if cfg!(windows) {
        format!("{alias}.bat")
    } else {
        alias.to_owned()
    };
    Ok(wrapper_dir()?.join(file))
}

/// `normalize_profile_name` for names that reach the wrapper dir.
fn canon(name: &str) -> String {
    name.trim().to_lowercase()
}

/// `_PROFILE_ID_RE`: `^[a-z0-9][a-z0-9_-]{0,63}$`.
fn is_profile_id(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_digit() || bytes[0].is_ascii_lowercase())
        && bytes
            .iter()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase() || matches!(b, b'-' | b'_'))
}

/// `validate_alias_name`: the alias is a verbatim filename, so no traversal.
pub fn validate_alias_name(name: &str) -> std::result::Result<(), String> {
    if is_profile_id(name) {
        Ok(())
    } else {
        Err(format!("Invalid alias name '{name}'. {RULE}."))
    }
}

fn head(path: &Path) -> Option<String> {
    let mut buffer = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(READ_LIMIT as u64)
        .read_to_end(&mut buffer)
        .ok()?;
    let text = String::from_utf8(buffer).ok()?;
    Some(text.trim_start_matches('\u{feff}').to_owned())
}

/// `_is_our_wrapper`: `hermes -p` in the head (a quoted executable path ends `hermes' -p`).
pub fn is_our_wrapper(path: &Path) -> bool {
    head(path).is_some_and(|text| text.contains("hermes -p") || text.contains("hermes' -p"))
}

fn find_our_wrapper(alias: &str) -> Option<PathBuf> {
    let mut candidates = vec![wrapper_path(alias).ok()?];
    if cfg!(windows) {
        candidates.push(wrapper_dir().ok()?.join(alias));
    }
    candidates.into_iter().find(|path| is_our_wrapper(path))
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn which(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

/// `check_alias_collision`: a human-readable message, or `None` when the name is safe.
pub fn check_alias_collision(name: &str) -> Option<String> {
    let canon = canon(name);
    if let Err(message) = validate_alias_name(&canon) {
        return Some(message);
    }
    if RESERVED.contains(&canon.as_str()) {
        return Some(format!("'{canon}' is a reserved name"));
    }
    if SUBCOMMANDS.contains(&canon.as_str()) {
        return Some(format!("'{canon}' conflicts with a hermes subcommand"));
    }
    let expected = wrapper_path(&canon).ok()?;
    if let Some(existing) = which(&canon) {
        if existing == expected && is_our_wrapper(&expected) {
            return None; // our own wrapper, safe to overwrite
        }
        return Some(format!(
            "'{canon}' conflicts with an existing command ({})",
            existing.display()
        ));
    }
    // Not on PATH, but a foreign file at the wrapper path would still be overwritten.
    if fs::symlink_metadata(&expected).is_ok() && !is_our_wrapper(&expected) {
        return Some(format!(
            "'{canon}' conflicts with an existing command ({})",
            expected.display()
        ));
    }
    None
}

pub fn wrapper_dir_in_path() -> bool {
    let (Ok(dir), Some(paths)) = (wrapper_dir(), std::env::var_os("PATH")) else {
        return false;
    };
    std::env::split_paths(&paths).any(|entry| entry == dir)
}

/// `shlex.quote`.
fn shell_quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&b))
    {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\"'\"'"))
    }
}

/// `create_wrapper_script(name, target)`: the wrapper for `alias` activating `target`.
/// `None` (with a warning) when the file cannot be written.
pub fn create_wrapper_script(alias: &str, target: Option<&str>) -> Result<Option<PathBuf>> {
    let alias = canon(alias);
    let profile = target.map(canon).unwrap_or_else(|| alias.clone());
    validate_alias_name(&alias).map_err(anyhow::Error::msg)?;
    let dir = wrapper_dir()?;
    if let Err(error) = fs::create_dir_all(&dir) {
        println!("\u{26a0} Could not create {}: {error}", dir.display());
        return Ok(None);
    }
    let path = wrapper_path(&alias)?;
    let body = if cfg!(windows) {
        format!("@echo off\r\nhermes -p {profile} %*\r\n")
    } else {
        let exe = which("hermes")
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "hermes".to_owned());
        format!(
            "#!/bin/sh\nexec {} -p {profile} \"$@\"\n",
            shell_quote(&exe)
        )
    };
    let written = (|| -> std::io::Result<()> {
        let mut temporary = tempfile::NamedTempFile::new_in(&dir)?;
        temporary.write_all(body.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temporary
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        temporary.persist(&path).map_err(|error| error.error)?;
        Ok(())
    })();
    match written {
        Ok(()) => Ok(Some(path)),
        Err(error) => {
            println!(
                "\u{26a0} Could not create wrapper at {}: {error}",
                path.display()
            );
            Ok(None)
        }
    }
}

/// `remove_wrapper_script`: only a Hermes-generated wrapper is removed.
pub fn remove_wrapper_script(name: &str) -> bool {
    let alias = canon(name);
    if validate_alias_name(&alias).is_err() {
        return false;
    }
    find_our_wrapper(&alias).is_some_and(|path| fs::remove_file(path).is_ok())
}

/// `build_alias_map`: `{canonical profile -> alias}` from one pass over the wrapper dir. A custom
/// alias (file name != profile) wins over the profile-named wrapper.
pub fn build_alias_map() -> std::collections::HashMap<String, String> {
    let mut result = std::collections::HashMap::new();
    let Ok(dir) = wrapper_dir() else {
        return result;
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return result;
    };
    let mut entries: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    entries.sort();
    for path in entries {
        if !path.is_file() {
            continue;
        }
        let extension = path.extension().is_some();
        if extension && !(cfg!(windows) && path.extension().is_some_and(|e| e == "bat")) {
            continue;
        }
        let Some(text) = head(&path) else { continue };
        let prefix = "hermes -p ";
        let Some(index) = text.find(prefix) else {
            continue;
        };
        let Some(token) = text[index + prefix.len()..].split_whitespace().next() else {
            continue;
        };
        let profile = canon(token);
        let alias = if cfg!(windows) {
            path.file_stem()
        } else {
            path.file_name()
        }
        .and_then(|name| name.to_str())
        .map(str::to_owned);
        let Some(alias) = alias else { continue };
        if alias == profile {
            result.entry(profile).or_insert(alias); // never overwrite a custom alias
        } else {
            result.insert(profile, alias);
        }
    }
    result
}

pub fn find_alias_for_profile(profile: &str) -> Option<String> {
    build_alias_map().remove(&canon(profile))
}

/// Result of `hermes profile alias`.
pub enum Outcome {
    Created(PathBuf),
    Removed(String),
    NothingToRemove(String),
}

/// `_profile_alias` after argument parsing. `profile_exists` answers for the target profile.
pub fn run(
    profile_name: &str,
    alias_name: Option<&str>,
    remove: bool,
    profile_exists: impl Fn(&str) -> bool,
) -> std::result::Result<Outcome, String> {
    let alias = alias_name.unwrap_or(profile_name);
    let alias = canon(alias);
    validate_alias_name(&alias)?;
    if remove {
        // Runs without the profile: an orphan alias outlives it.
        let exists = profile_exists(profile_name);
        if alias_name.is_some() && !exists {
            return Err(format!("Profile '{profile_name}' does not exist."));
        }
        if remove_wrapper_script(&alias) {
            return Ok(Outcome::Removed(alias));
        }
        if !exists {
            return Err(format!(
                "No alias '{alias}' and no profile '{profile_name}'. `hermes doctor` lists orphan aliases."
            ));
        }
        return Ok(Outcome::NothingToRemove(alias));
    }
    if !profile_exists(profile_name) {
        return Err(format!("Profile '{profile_name}' does not exist."));
    }
    if let Some(collision) = check_alias_collision(&alias) {
        return Err(collision);
    }
    let target = alias_name.map(|_| profile_name);
    match create_wrapper_script(&alias, target).map_err(|error| error.to_string())? {
        Some(path) => Ok(Outcome::Created(path)),
        None => Err("could not create the wrapper".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_names_follow_the_profile_id_rule() {
        for good in ["a", "work-1", "x_y", "0day"] {
            assert!(validate_alias_name(good).is_ok(), "{good}");
        }
        for bad in ["", "-x", "_x", "../../.bashrc", "a/b", "A", &"a".repeat(65)] {
            assert!(validate_alias_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn collisions_cover_reserved_and_subcommand_names() {
        assert_eq!(
            check_alias_collision("hermes").unwrap(),
            "'hermes' is a reserved name"
        );
        assert_eq!(
            check_alias_collision("Gateway").unwrap(),
            "'gateway' conflicts with a hermes subcommand"
        );
        assert!(
            check_alias_collision("bad/name")
                .unwrap()
                .contains("Invalid alias name")
        );
    }

    #[test]
    fn quoting_matches_shlex() {
        assert_eq!(shell_quote("/usr/bin/hermes"), "/usr/bin/hermes");
        assert_eq!(shell_quote("/a b/hermes"), "'/a b/hermes'");
        assert_eq!(shell_quote("it's"), "'it'\"'\"'s'");
    }
}

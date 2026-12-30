//! Oversized memory-provider recall spill (`agent/hook_output_spill.py` + the external
//! prefetch path in `agent/memory_manager.py`).
//!
//! Provider-ranked recall stays inline unless the profile's spill switches permit it:
//! `hooks.output_spill.enabled` (default on) and `memory.prefetch_spill_enabled` (default
//! off). Without the memory opt-in the ceiling is raised to `max(default * 10, 100_000)`
//! chars so a runaway provider can never overflow the context while normal ranked recall is
//! untouched. Files are private, exclusive and never follow a symlinked directory.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;
use uuid::Uuid;

pub const DEFAULT_MAX_CHARS: usize = 10_000;
pub const DEFAULT_PREVIEW_HEAD: usize = 500;
pub const DEFAULT_PREVIEW_TAIL: usize = 500;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpillConfig {
    pub enabled: bool,
    pub max_chars: usize,
    pub preview_head: usize,
    pub preview_tail: usize,
    pub directory: Option<PathBuf>,
}

impl Default for SpillConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_chars: DEFAULT_MAX_CHARS,
            preview_head: DEFAULT_PREVIEW_HEAD,
            preview_tail: DEFAULT_PREVIEW_TAIL,
            directory: None,
        }
    }
}

fn positive_int(value: Option<&Value>, default: usize) -> usize {
    match value {
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| *value > 0)
            .unwrap_or(default),
        Some(Value::String(text)) => text
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|value| *value > 0)
            .unwrap_or(default),
        _ => default,
    }
}

fn non_negative_int(value: Option<&Value>, default: usize) -> usize {
    match value {
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or(default),
        Some(Value::String(text)) => text.trim().parse::<usize>().ok().unwrap_or(default),
        _ => default,
    }
}

fn truthy(value: Option<&Value>, default: bool) -> bool {
    match value {
        None | Some(Value::Null) => default,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        ),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// Parse `hooks.output_spill` from a profile document. Missing/malformed values keep the
/// upstream defaults; a malformed `max_chars` falls back (never disables the ceiling).
pub fn parse_spill_config(document: &str) -> SpillConfig {
    let value = hermes_config::document::parse_document(document).unwrap_or(Value::Null);
    let section = value
        .get("hooks")
        .and_then(|hooks| hooks.get("output_spill"))
        .and_then(Value::as_object);
    let Some(section) = section else {
        return SpillConfig::default();
    };
    let directory = section
        .get("directory")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(expand_home);
    SpillConfig {
        enabled: truthy(section.get("enabled"), true),
        max_chars: positive_int(section.get("max_chars"), DEFAULT_MAX_CHARS),
        preview_head: non_negative_int(section.get("preview_head"), DEFAULT_PREVIEW_HEAD),
        preview_tail: non_negative_int(section.get("preview_tail"), DEFAULT_PREVIEW_TAIL),
        directory,
    }
}

/// External recall snapshot: apply the memory-prefetch opt-in ceiling rule.
pub fn external_prefetch_spill_config(profile: &Path) -> SpillConfig {
    let document = hermes_config::profile_config::read_config(profile).unwrap_or_default();
    let mut config = parse_spill_config(&document);
    let opt_in = hermes_config::document::parse_document(&document)
        .ok()
        .and_then(|value| {
            value
                .get("memory")
                .and_then(|memory| memory.get("prefetch_spill_enabled"))
                .cloned()
        });
    if !matches!(opt_in, Some(Value::Bool(true))) {
        config.max_chars = (config.max_chars * 10).max(100_000);
    }
    config
}

fn expand_home(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

fn safe_segment(session_id: &str) -> String {
    let raw = if session_id.trim().is_empty() {
        "no-session"
    } else {
        session_id.trim()
    };
    raw.replace(['/', '\\'], "_").replace("..", "_")
}

fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(std::io::Error::other("spill directory is a symlink"));
    }
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    Ok(())
}

fn spill_dir(config: &SpillConfig, home: &Path, session_id: &str) -> PathBuf {
    let base = config
        .directory
        .clone()
        .unwrap_or_else(|| home.join("hook_outputs"));
    base.join(safe_segment(session_id))
}

/// Spill oversized recall to a private per-session file and return the preview placeholder;
/// under cap, disabled, empty or on an I/O failure the input (or a path-less preview) returns.
pub fn spill_if_oversized(
    text: &str,
    home: &Path,
    session_id: &str,
    source: &str,
    config: &SpillConfig,
) -> String {
    if !config.enabled || text.chars().count() <= config.max_chars {
        return text.to_owned();
    }
    let total = text.chars().count();
    let saved_path = (|| -> std::io::Result<PathBuf> {
        let dir = spill_dir(config, home, session_id);
        ensure_private_dir(&dir)?;
        let path = dir.join(format!("{}.txt", Uuid::new_v4().simple()));
        let body = if text.ends_with('\n') {
            text.to_owned()
        } else {
            format!("{text}\n")
        };
        write_private(&path, &body)?;
        Ok(path)
    })()
    .ok();
    let location = saved_path
        .as_ref()
        .map(|path| format!("saved to {}", path.display()))
        .unwrap_or_else(|| "unavailable \u{2014} spill write failed".to_owned());
    let mut parts = vec![format!(
        "[{source} output truncated \u{2014} {} chars; full content {location}]",
        hermes_runtime::compaction::marker::thousands(total)
    )];
    let chars: Vec<char> = text.chars().collect();
    if config.preview_head > 0 && !chars.is_empty() {
        let head: String = chars
            .iter()
            .take(config.preview_head.min(chars.len()))
            .collect();
        if !head.is_empty() {
            parts.push("--- head ---".to_owned());
            parts.push(head);
        }
    }
    if config.preview_tail > 0 && total > config.preview_head {
        let start = total.saturating_sub(config.preview_tail);
        let tail: String = chars[start..].iter().collect();
        if !tail.is_empty() {
            parts.push("--- tail ---".to_owned());
            parts.push(tail);
        }
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_opt_in_and_garbage() {
        assert_eq!(parse_spill_config(""), SpillConfig::default());
        let config = parse_spill_config(
            "hooks:\n  output_spill:\n    enabled: false\n    max_chars: 40\n    preview_head: 0\n    preview_tail: '12'\n    directory: /tmp/spill-test\n",
        );
        assert!(!config.enabled);
        assert_eq!(config.max_chars, 40);
        assert_eq!(config.preview_head, 0);
        assert_eq!(config.preview_tail, 12);
        assert_eq!(
            config.directory.as_deref(),
            Some(Path::new("/tmp/spill-test"))
        );
        let malformed = parse_spill_config(
            "hooks:\n  output_spill:\n    max_chars: 0\n    preview_head: -3\n    preview_tail: nope\n",
        );
        assert_eq!(malformed.max_chars, DEFAULT_MAX_CHARS);
        assert_eq!(malformed.preview_head, DEFAULT_PREVIEW_HEAD);
        assert_eq!(malformed.preview_tail, DEFAULT_PREVIEW_TAIL);
        assert!(malformed.enabled);
    }

    #[test]
    fn opt_in_ceiling_matches_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        std::fs::write(
            profile.join("config.yaml"),
            "memory:\n  prefetch_spill_enabled: false\n",
        )
        .unwrap();
        assert_eq!(external_prefetch_spill_config(profile).max_chars, 100_000);
        std::fs::write(
            profile.join("config.yaml"),
            "memory:\n  prefetch_spill_enabled: true\nhooks:\n  output_spill:\n    max_chars: 50\n",
        )
        .unwrap();
        assert_eq!(external_prefetch_spill_config(profile).max_chars, 50);
        std::fs::write(
            profile.join("config.yaml"),
            "hooks:\n  output_spill:\n    max_chars: 20000\n",
        )
        .unwrap();
        assert_eq!(external_prefetch_spill_config(profile).max_chars, 200_000);
    }
}

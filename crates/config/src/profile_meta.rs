//! `profile.yaml` — per-profile metadata (`hermes_cli/profiles.py:read_profile_meta` /
//! `write_profile_meta` / `set_profile_display_name`, profiles.py:876-972).
//!
//! Reads never fail on a corrupt file (upstream returns empty defaults). Writes edit the text in
//! place so comments, key order and block scalars of unrelated keys survive, and the description
//! and the display name go through the same editor so they keep comments identically.

use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use saphyr::Scalar;
use serde_json::Value;
use tempfile::NamedTempFile;

use crate::document;
use crate::profiles::{DEFAULT, Profiles, normalize};

pub const META_FILE: &str = "profile.yaml";
/// Upstream `set_profile_display_name` limit.
pub const DISPLAY_NAME_MAX: usize = 64;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfileMeta {
    pub description: String,
    pub description_auto: bool,
    pub display_name: String,
    pub previous_names: Vec<String>,
}

/// Fields to change; `None` leaves the stored value untouched.
#[derive(Default)]
pub struct MetaUpdate<'a> {
    pub description: Option<&'a str>,
    pub description_auto: Option<bool>,
    /// An empty (after trimming) string clears the key.
    pub display_name: Option<&'a str>,
    pub previous_names: Option<&'a [String]>,
}

fn scalar_text(node: &saphyr::Yaml<'_>) -> Option<String> {
    match crate::yaml::scalar(node)? {
        Scalar::String(text) => Some(text.trim().to_owned()),
        Scalar::Null => None,
        Scalar::Boolean(value) => Some(value.to_string()),
        Scalar::Integer(value) => Some(value.to_string()),
        Scalar::FloatingPoint(value) => Some(value.to_string()),
    }
}

/// `read_profile_meta`: empty defaults when the file is missing or unreadable.
pub fn read_meta(profile_dir: &Path) -> ProfileMeta {
    let Ok(source) = fs::read_to_string(profile_dir.join(META_FILE)) else {
        return ProfileMeta::default();
    };
    let source = source.trim_start_matches('\u{feff}');
    let Ok(Some(root)) = crate::yaml::document_for(source) else {
        return ProfileMeta::default();
    };
    if root.as_mapping().is_none() {
        return ProfileMeta::default();
    }
    let text = |key: &str| {
        crate::yaml::field(&root, key)
            .and_then(scalar_text)
            .unwrap_or_default()
    };
    ProfileMeta {
        description: text("description"),
        description_auto: crate::yaml::field(&root, "description_auto")
            .and_then(crate::yaml::scalar)
            .is_some_and(|value| matches!(value, Scalar::Boolean(true))),
        display_name: text("display_name"),
        previous_names: crate::yaml::field(&root, "previous_names")
            .and_then(|node| node.as_sequence())
            .map(|items| clean_previous_names(items.iter().filter_map(scalar_text)))
            .unwrap_or_default(),
    }
}

/// `_clean_previous_names`: non-empty, stripped, de-duplicated in order.
pub fn clean_previous_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut cleaned: Vec<String> = Vec::new();
    for name in names {
        let name = name.trim().to_owned();
        if !name.is_empty() && !cleaned.contains(&name) {
            cleaned.push(name);
        }
    }
    cleaned
}

/// The text editor replaces only a key's first line, which strands the continuation lines of a
/// block scalar (`description: |`), a folded or multi-line quoted value, or a nested value.
/// Collapse such a top-level key to one placeholder line first so the replacement is whole.
fn collapse_key(text: &str, key: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let prefix = format!("{key}:");
    let Some(start) = lines.iter().position(|line| line.starts_with(&prefix)) else {
        return text.to_owned();
    };
    let mut end = start + 1;
    while end < lines.len()
        && (lines[end].trim().is_empty()
            || lines[end].starts_with(' ')
            || lines[end].starts_with('\t'))
    {
        end += 1;
    }
    // Blank lines after the value belong to the document, not the value.
    while end > start + 1 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    if end == start + 1 {
        return text.to_owned();
    }
    let mut collapsed: Vec<String> = lines[..start]
        .iter()
        .map(|line| (*line).to_owned())
        .collect();
    collapsed.push(format!("{key}: x"));
    collapsed.extend(lines[end..].iter().map(|line| (*line).to_owned()));
    collapsed.join("\n") + "\n"
}

fn apply(text: String, key: &str, value: &Value) -> Result<String> {
    document::set_text(&collapse_key(&text, key), key, value, true)
        .with_context(|| format!("write {key}"))
}

/// `write_profile_meta`: update only the passed fields, creating the file when missing.
pub fn write_meta(profile_dir: &Path, update: &MetaUpdate<'_>) -> Result<()> {
    ensure!(
        profile_dir.is_dir(),
        "profile directory does not exist: {}",
        profile_dir.display()
    );
    let file = profile_dir.join(META_FILE);
    let mut text = match fs::read_to_string(&file) {
        Ok(text) => text.trim_start_matches('\u{feff}').to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("read {}", file.display())),
    };
    if !text.trim().is_empty() {
        let root = crate::yaml::document_for(&text)
            .ok()
            .flatten()
            .filter(|root| root.as_mapping().is_some());
        ensure!(
            root.is_some(),
            "{} is not a YAML mapping; fix or remove it first",
            file.display()
        );
    }
    if let Some(description) = update.description {
        text = apply(
            text,
            "description",
            &Value::String(description.trim().to_owned()),
        )?;
    }
    if let Some(auto) = update.description_auto {
        text = apply(text, "description_auto", &Value::Bool(auto))?;
    }
    if let Some(display) = update.display_name {
        let display = display.trim();
        text = if display.is_empty() {
            document::unset_text(&text, "display_name")?.unwrap_or(text)
        } else {
            apply(text, "display_name", &Value::String(display.to_owned()))?
        };
    }
    if let Some(names) = update.previous_names {
        let cleaned = clean_previous_names(names.iter().cloned());
        text = if cleaned.is_empty() {
            document::unset_text(&text, "previous_names")?.unwrap_or(text)
        } else {
            apply(
                text,
                "previous_names",
                &Value::Array(cleaned.into_iter().map(Value::String).collect()),
            )?
        };
    }
    // Atomic replace: a crashed truncating write would silently drop the unspecified fields.
    let mut tmp = NamedTempFile::new_in(profile_dir)?;
    tmp.write_all(text.as_bytes())?;
    tmp.persist(&file).context("write profile.yaml")?;
    Ok(())
}

/// `format_profile_label`: `display_name (id)`, or the bare id.
pub fn format_label(name: &str, display_name: &str) -> String {
    let display = display_name.trim();
    if !display.is_empty() && display != name {
        format!("{display} ({name})")
    } else {
        name.to_owned()
    }
}

impl Profiles {
    /// Directory of an existing profile for metadata operations: `default` is the state root.
    pub fn meta_dir(&self, name: &str) -> Result<std::path::PathBuf> {
        let name = normalize(name)?;
        if name == DEFAULT {
            return Ok(self.root.clone());
        }
        self.existing(&name).map(|(_, path)| path)
    }

    pub fn read_meta(&self, name: &str) -> Result<ProfileMeta> {
        Ok(read_meta(&self.meta_dir(name)?))
    }

    /// `profile describe <name> --text`: user-authored, so `description_auto` is cleared.
    pub fn set_description(&self, name: &str, description: &str) -> Result<()> {
        write_meta(
            &self.meta_dir(name)?,
            &MetaUpdate {
                description: Some(description),
                description_auto: Some(false),
                ..MetaUpdate::default()
            },
        )
    }

    /// `set_profile_display_name`: presentation only; empty clears. Returns the stored value.
    pub fn set_display_name(&self, name: &str, display_name: &str) -> Result<String> {
        let dir = self.meta_dir(name)?;
        let cleaned = display_name.trim();
        let length = cleaned.chars().count();
        ensure!(
            length <= DISPLAY_NAME_MAX,
            "Display name too long ({length} chars, max {DISPLAY_NAME_MAX})."
        );
        write_meta(
            &dir,
            &MetaUpdate {
                display_name: Some(cleaned),
                ..MetaUpdate::default()
            },
        )?;
        Ok(cleaned.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn describe_replaces_a_block_scalar_without_corrupting_neighbours() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join(META_FILE),
            "# keep me\ndescription: |\n  first line\n  second line\ndisplay_name: Old\nextra: 1 # note\n",
        )
        .unwrap();
        write_meta(
            dir.path(),
            &MetaUpdate {
                description: Some("new text"),
                description_auto: Some(false),
                ..MetaUpdate::default()
            },
        )
        .unwrap();
        let text = fs::read_to_string(dir.path().join(META_FILE)).unwrap();
        assert!(text.starts_with("# keep me\n"), "{text}");
        assert!(text.contains("description: new text"), "{text}");
        assert!(
            !text.contains("first line") && !text.contains("second line"),
            "{text}"
        );
        assert!(text.contains("display_name: Old\n"), "{text}");
        assert!(text.contains("extra: 1 # note"), "{text}");
        let meta = read_meta(dir.path());
        assert_eq!(meta.description, "new text");
        assert_eq!(meta.display_name, "Old");
        assert!(!meta.description_auto);
    }

    #[test]
    fn multiline_description_and_display_name_keep_comments_the_same_way() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join(META_FILE), "# top\ndescription: a\n").unwrap();
        write_meta(
            dir.path(),
            &MetaUpdate {
                description: Some("line one\nline two"),
                display_name: Some("Pretty"),
                ..MetaUpdate::default()
            },
        )
        .unwrap();
        let text = fs::read_to_string(dir.path().join(META_FILE)).unwrap();
        assert!(text.starts_with("# top\n"), "{text}");
        let meta = read_meta(dir.path());
        assert_eq!(meta.description, "line one\nline two");
        assert_eq!(meta.display_name, "Pretty");
        write_meta(
            dir.path(),
            &MetaUpdate {
                display_name: Some("  "),
                ..MetaUpdate::default()
            },
        )
        .unwrap();
        assert_eq!(read_meta(dir.path()).display_name, "");
        assert!(
            fs::read_to_string(dir.path().join(META_FILE))
                .unwrap()
                .starts_with("# top\n")
        );
    }

    #[test]
    fn corrupt_files_read_as_defaults_but_are_never_overwritten() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join(META_FILE), "- just\n- a list\n").unwrap();
        assert_eq!(read_meta(dir.path()), ProfileMeta::default());
        assert!(
            write_meta(
                dir.path(),
                &MetaUpdate {
                    description: Some("x"),
                    ..MetaUpdate::default()
                }
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(META_FILE)).unwrap(),
            "- just\n- a list\n"
        );
    }

    #[test]
    fn labels_and_previous_names() {
        assert_eq!(format_label("work", ""), "work");
        assert_eq!(format_label("work", "work"), "work");
        assert_eq!(format_label("work", "Work Bot"), "Work Bot (work)");
        assert_eq!(
            clean_previous_names(["a".into(), " ".into(), "a".into(), " b ".into()]),
            vec!["a".to_owned(), "b".to_owned()]
        );
        let dir = tempdir().unwrap();
        write_meta(
            dir.path(),
            &MetaUpdate {
                previous_names: Some(&["old".to_owned(), "older".to_owned()]),
                ..MetaUpdate::default()
            },
        )
        .unwrap();
        assert_eq!(read_meta(dir.path()).previous_names, vec!["old", "older"]);
    }
}

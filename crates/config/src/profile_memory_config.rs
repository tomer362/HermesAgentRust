//! Carry the active memory provider's own config into a profile clone.
//!
//! Port of upstream `hermes_cli/profile_memory_config.py`: `--clone` copies `config.yaml`
//! (including `memory.provider`) but providers keep settings outside it under a
//! `<profile>/<provider>/` directory or a flat `<profile>/<provider>.json`. Copying by
//! convention keeps this free of provider code imports; a provider name is validated so a
//! hand-edited config cannot aim the copy outside the source profile.

use std::fs;
use std::io;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::memory_provider::{is_core_memory_provider, is_valid_provider_name};

/// The external `memory.provider` named in a parsed `config.yaml`, or `None` for the built-in
/// store or an unsafe name.
pub fn active_memory_provider(config: Option<&Value>) -> Option<String> {
    let name = config?.get("memory")?.get("provider")?.as_str()?;
    if is_core_memory_provider(Some(name)) {
        return None;
    }
    let name = name.trim();
    if name == "." || name == ".." || !is_valid_provider_name(name) {
        return None;
    }
    Some(name.to_owned())
}

fn load_config_document(profile_dir: &Path) -> Option<Value> {
    let text = fs::read_to_string(profile_dir.join("config.yaml")).ok()?;
    crate::document::parse_document(text.trim_start_matches('\u{feff}')).ok()
}

fn tighten_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn copy_provider_dir(source: &Path, destination: &Path) -> Result<bool> {
    let metadata = match fs::symlink_metadata(source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("inspect {}", source.display())),
    };
    if !metadata.file_type().is_dir() {
        return Ok(false);
    }
    fs::create_dir_all(destination).with_context(|| format!("create {}", destination.display()))?;
    let mut copied = false;
    for entry in fs::read_dir(source).with_context(|| format!("read {}", source.display()))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        if kind.is_dir() {
            let nested = copy_provider_dir(&from, &to)?;
            copied |= nested;
        } else if kind.is_file() {
            fs::copy(&from, &to)
                .with_context(|| format!("copy {} to {}", from.display(), to.display()))?;
            tighten_private(&to);
            copied = true;
        }
    }
    Ok(copied)
}

/// Copy `<provider>/` and/or `<provider>.json` from *source_dir* into *profile_dir* when
/// present. Copied files are tightened owner-only (they can hold an API key). Returns true
/// when anything was copied.
pub fn clone_memory_provider_config(
    source_dir: &Path,
    profile_dir: &Path,
    provider: Option<&str>,
) -> Result<bool> {
    let Some(provider) = provider.filter(|name| is_valid_provider_name(name)) else {
        return Ok(false);
    };
    let mut copied = copy_provider_dir(&source_dir.join(provider), &profile_dir.join(provider))?;
    let source_file = source_dir.join(format!("{provider}.json"));
    let metadata = match fs::symlink_metadata(&source_file) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", source_file.display()));
        }
    };
    if let Some(metadata) = metadata
        && metadata.file_type().is_file()
    {
        fs::create_dir_all(profile_dir)
            .with_context(|| format!("create {}", profile_dir.display()))?;
        let destination = profile_dir.join(format!("{provider}.json"));
        fs::copy(&source_file, &destination).with_context(|| {
            format!(
                "copy {} to {}",
                source_file.display(),
                destination.display()
            )
        })?;
        tighten_private(&destination);
        copied = true;
    }
    Ok(copied)
}

/// Name of the external provider whose config state *profile_dir* now carries.
pub fn cloned_memory_provider(profile_dir: &Path) -> Option<String> {
    let provider = active_memory_provider(load_config_document(profile_dir).as_ref())?;
    let has_state = profile_dir.join(&provider).is_dir()
        || profile_dir.join(format!("{provider}.json")).is_file();
    has_state.then_some(provider)
}

/// Clone the source profile's active provider state into a freshly built clone.
pub(crate) fn clone_for_profile(source_dir: &Path, profile_dir: &Path) -> Result<bool> {
    let provider = active_memory_provider(load_config_document(source_dir).as_ref());
    clone_memory_provider_config(source_dir, profile_dir, provider.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_provider_rejects_builtin_and_unsafe_names() {
        assert_eq!(
            active_memory_provider(Some(&serde_json::json!({"memory": {"provider": "honcho"}}))),
            Some("honcho".to_owned())
        );
        assert_eq!(
            active_memory_provider(Some(
                &serde_json::json!({"memory": {"provider": "builtin"}})
            )),
            None
        );
        assert_eq!(
            active_memory_provider(Some(
                &serde_json::json!({"memory": {"provider": "../escape"}})
            )),
            None
        );
        assert_eq!(active_memory_provider(None), None);
    }

    #[test]
    fn clones_provider_directory_and_flat_json_privately() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        let destination = temporary.path().join("dest");
        fs::create_dir_all(source.join("honcho")).unwrap();
        fs::write(source.join("honcho/config.json"), "{\"workspace\":\"w\"}").unwrap();
        fs::write(source.join("honcho.json"), "{\"mode\":\"cloud\"}").unwrap();
        assert!(clone_memory_provider_config(&source, &destination, Some("honcho")).unwrap());
        assert_eq!(
            fs::read_to_string(destination.join("honcho/config.json")).unwrap(),
            "{\"workspace\":\"w\"}"
        );
        assert_eq!(
            fs::read_to_string(destination.join("honcho.json")).unwrap(),
            "{\"mode\":\"cloud\"}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(destination.join("honcho.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert!(!clone_memory_provider_config(&source, &destination, None).unwrap());
        assert!(!clone_memory_provider_config(&source, &destination, Some("../bad")).unwrap());
    }

    #[test]
    fn cloned_notice_requires_config_and_copied_state() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        assert_eq!(cloned_memory_provider(profile), None);
        fs::create_dir_all(profile.join("honcho")).unwrap();
        fs::write(profile.join("config.yaml"), "memory:\n  provider: honcho\n").unwrap();
        assert_eq!(cloned_memory_provider(profile), Some("honcho".to_owned()));
        fs::write(profile.join("config.yaml"), "memory: [unclosed\n").unwrap();
        assert_eq!(cloned_memory_provider(profile), None);
    }
}

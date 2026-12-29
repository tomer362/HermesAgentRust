//! Provider auth-store helpers (`auth.json` `providers.<id>` blocks and `active_provider`).
//!
//! The credential pool owns `credential_pool.<provider>`; several upstream OAuth providers
//! (xAI, MiniMax, Nous singletons) also persist a flat block under `providers.<provider>`.
//! These helpers read and rewrite that block atomically with owner-only permissions while
//! preserving every other key of the store.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// The profile's `auth.json`.
pub fn auth_path(profile_root: &Path) -> PathBuf {
    profile_root.join("auth.json")
}

/// Read the whole store as a JSON object (an absent file is an empty object).
pub fn read_document(profile_root: &Path) -> io::Result<Map<String, Value>> {
    let path = auth_path(profile_root);
    match fs::read_to_string(&path) {
        Ok(text) if text.trim().is_empty() => Ok(Map::new()),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => Ok(map),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not a JSON object", path.display()),
            )),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err(error),
    }
}

/// Atomically write `value` as owner-only JSON to `path`, creating parent directories.
pub fn write_private_json(path: &Path, value: &Value) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(file.path(), fs::Permissions::from_mode(0o600))?;
    }
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// Atomically replace `auth.json` with owner-only permissions.
pub fn write_document(profile_root: &Path, document: &Map<String, Value>) -> io::Result<()> {
    write_private_json(&auth_path(profile_root), &Value::Object(document.clone()))
}

/// `providers.<provider>` from the profile's auth store.
pub fn load_provider_state(profile_root: &Path, provider: &str) -> Option<Value> {
    read_document(profile_root)
        .ok()?
        .get("providers")?
        .get(provider)
        .filter(|value| value.is_object())
        .cloned()
}

/// Save `providers.<provider>`, preserving every other key. `set_active` also promotes the
/// provider to `active_provider` only when it is currently unset (`mark_provider_active_if_unset`
/// callers); when explicitly requested it is written unconditionally.
pub fn save_provider_state(
    profile_root: &Path,
    provider: &str,
    state: &Value,
    active: ActiveMode,
) -> io::Result<()> {
    let _lock = crate::auth_store::AuthStoreLock::acquire(profile_root).ok();
    let mut document = read_document(profile_root)?;
    let providers = document
        .entry("providers")
        .or_insert_with(|| Value::Object(Map::new()));
    if !providers.is_object() {
        *providers = Value::Object(Map::new());
    }
    if let Some(map) = providers.as_object_mut() {
        map.insert(provider.to_owned(), state.clone());
    }
    match active {
        ActiveMode::Keep => {}
        ActiveMode::IfUnset => {
            let unset = document
                .get("active_provider")
                .and_then(Value::as_str)
                .is_none_or(|value| value.trim().is_empty());
            if unset {
                document.insert(
                    "active_provider".to_owned(),
                    Value::String(provider.to_owned()),
                );
            }
        }
        ActiveMode::Set => {
            document.insert(
                "active_provider".to_owned(),
                Value::String(provider.to_owned()),
            );
        }
        ActiveMode::Clear => {
            document.insert("active_provider".to_owned(), Value::Null);
        }
    }
    write_document(profile_root, &document)
}

/// How saving a provider state touches `active_provider`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActiveMode {
    Keep,
    IfUnset,
    Set,
    Clear,
}

/// Remove `providers.<provider>` and clear `active_provider` when it names the provider.
pub fn clear_provider_state(profile_root: &Path, provider: &str) -> io::Result<bool> {
    let _lock = crate::auth_store::AuthStoreLock::acquire(profile_root).ok();
    let mut document = read_document(profile_root)?;
    let mut cleared = false;
    if let Some(providers) = document.get_mut("providers").and_then(Value::as_object_mut)
        && providers.remove(provider).is_some()
    {
        cleared = true;
    }
    if document.get("active_provider").and_then(Value::as_str) == Some(provider) {
        document.insert("active_provider".to_owned(), Value::Null);
        cleared = true;
    }
    if cleared {
        write_document(profile_root, &document)?;
    }
    Ok(cleared)
}

/// `active_provider` from the store, when non-empty.
pub fn active_provider(profile_root: &Path) -> Option<String> {
    read_document(profile_root)
        .ok()?
        .get("active_provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Mark `provider` active only when `active_provider` is currently unset/empty.
pub fn mark_provider_active_if_unset(profile_root: &Path, provider: &str) -> io::Result<bool> {
    let _lock = crate::auth_store::AuthStoreLock::acquire(profile_root).ok();
    let mut document = read_document(profile_root)?;
    let unset = document
        .get("active_provider")
        .and_then(Value::as_str)
        .is_none_or(|value| value.trim().is_empty());
    if !unset {
        return Ok(false);
    }
    document.insert(
        "active_provider".to_owned(),
        Value::String(provider.to_owned()),
    );
    write_document(profile_root, &document)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_state_preserves_other_keys_and_active_modes() {
        let root = tempfile::tempdir().unwrap();
        let mut doc = Map::new();
        doc.insert("keep".into(), json!({"x": 1}));
        doc.insert("providers".into(), json!({"other": {"v": 2}}));
        write_document(root.path(), &doc).unwrap();

        save_provider_state(
            root.path(),
            "xai-oauth",
            &json!({"a": 1}),
            ActiveMode::IfUnset,
        )
        .unwrap();
        assert_eq!(active_provider(root.path()).as_deref(), Some("xai-oauth"));
        save_provider_state(
            root.path(),
            "minimax-oauth",
            &json!({"b": 2}),
            ActiveMode::IfUnset,
        )
        .unwrap();
        assert_eq!(active_provider(root.path()).as_deref(), Some("xai-oauth"));
        save_provider_state(
            root.path(),
            "minimax-oauth",
            &json!({"b": 3}),
            ActiveMode::Set,
        )
        .unwrap();
        assert_eq!(
            active_provider(root.path()).as_deref(),
            Some("minimax-oauth")
        );
        assert_eq!(
            load_provider_state(root.path(), "minimax-oauth").unwrap()["b"],
            3
        );
        assert_eq!(load_provider_state(root.path(), "other").unwrap()["v"], 2);
        assert_eq!(read_document(root.path()).unwrap()["keep"]["x"], 1);
        assert!(!mark_provider_active_if_unset(root.path(), "other").unwrap());
        assert!(clear_provider_state(root.path(), "minimax-oauth").unwrap());
        assert_eq!(active_provider(root.path()), None);
        assert!(load_provider_state(root.path(), "minimax-oauth").is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(auth_path(root.path()))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}

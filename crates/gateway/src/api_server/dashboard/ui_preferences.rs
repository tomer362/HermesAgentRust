//! Machine-level Webapp/Desktop UI preferences (`GET`/`PATCH /api/ui-preferences`).
//!
//! Bounded port of upstream `hermes_cli/ui_preferences.py` and
//! `hermes_cli/web_routers/ui_preferences.py`: one JSON document per machine beside the root
//! Hermes home (`ui-preferences.json`, never a profile's `HERMES_HOME`), written under a
//! directory lock with per-key merge/delete, `seed` add-only writes, revision/generation
//! tracking, corrupt-store preservation and 0600 atomic replacement. Only the Desktop-style key
//! prefixes are accepted and values/sizes are bounded like upstream.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, scope};

const STORE_NAME: &str = "ui-preferences.json";
const KEY_PREFIXES: [&str; 3] = ["hermes.desktop.", "hermes-desktop-", "hermes-onboarding-"];
const MAX_KEY_CHARS: usize = 256;
const MAX_VALUE_CHARS: usize = 256 * 1024;
const MAX_KEYS: usize = 512;
const MAX_TOTAL_CHARS: usize = 2 * 1024 * 1024;
const LOCK_STALE_SECONDS: u64 = 10;

#[derive(Clone, Debug, PartialEq)]
struct PreferencesError(String);

#[derive(Clone, Debug, PartialEq)]
struct PreferencesBusy(String);

#[derive(Clone, Debug, PartialEq)]
struct StoreSnapshot {
    exists: bool,
    revision: i64,
    values: BTreeMap<String, String>,
    /// Present (possibly empty) once a document was read; omitted for a missing/corrupt store.
    generation: Option<String>,
}

impl StoreSnapshot {
    fn missing() -> Self {
        Self {
            exists: false,
            revision: 0,
            values: BTreeMap::new(),
            generation: None,
        }
    }

    fn to_json(&self) -> Value {
        let mut body = Map::new();
        body.insert("exists".to_owned(), json!(self.exists));
        body.insert("revision".to_owned(), json!(self.revision));
        body.insert(
            "values".to_owned(),
            Value::Object(
                self.values
                    .iter()
                    .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                    .collect(),
            ),
        );
        if let Some(generation) = &self.generation {
            body.insert("generation".to_owned(), json!(generation));
        }
        Value::Object(body)
    }
}

fn random_hex(bytes: usize) -> String {
    uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(bytes * 2)
        .collect()
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

/// Resolve the machine-level preferences file for a served profile root (`<root>/profiles/<name>`
/// names `<root>`; any other home is its own root).
fn store_path(profile_root: &Path) -> PathBuf {
    scope::state_root(profile_root).join(STORE_NAME)
}

fn sanitize_values(raw: Option<&Value>) -> BTreeMap<String, String> {
    raw.and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|text| (key.clone(), text.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn read_store(path: &Path) -> Result<(StoreSnapshot, bool), PreferencesBusy> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((StoreSnapshot::missing(), false));
        }
        Err(error) => {
            return Err(PreferencesBusy(format!(
                "preferences store is unreadable: {error}"
            )));
        }
    };
    let parsed = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}').trim());
    let Ok(Value::Object(document)) = parsed else {
        return Ok((StoreSnapshot::missing(), true));
    };
    let revision = document
        .get("revision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let generation = document
        .get("generation")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Ok((
        StoreSnapshot {
            exists: true,
            revision,
            values: sanitize_values(document.get("values")),
            generation: Some(generation),
        },
        false,
    ))
}

fn validate_changes(changes: &BTreeMap<String, Option<String>>) -> Result<(), PreferencesError> {
    for (key, value) in changes {
        if key.chars().count() > MAX_KEY_CHARS
            || !KEY_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
        {
            return Err(PreferencesError(format!(
                "unsupported preference key: {key:?}"
            )));
        }
        if let Some(value) = value
            && value.chars().count() > MAX_VALUE_CHARS
        {
            return Err(PreferencesError(format!("unsupported value for {key}")));
        }
    }
    Ok(())
}

struct StoreLock {
    dir: PathBuf,
    token: String,
}

impl StoreLock {
    fn owns(&self) -> bool {
        fs::read_to_string(self.dir.join("owner"))
            .map(|owner| owner == self.token)
            .unwrap_or(false)
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        if !self.owns() {
            return;
        }
        let _ = fs::remove_file(self.dir.join("owner"));
        let _ = fs::remove_dir(&self.dir);
    }
}

fn acquire_lock(store: &Path) -> Result<StoreLock, PreferencesBusy> {
    if let Some(parent) = store.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            PreferencesBusy(format!("could not create preferences directory: {error}"))
        })?;
    }
    let lock_dir = store.with_file_name(format!(
        "{}.lock",
        store
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(STORE_NAME)
    ));
    for attempt in 0..2 {
        match fs::create_dir(&lock_dir) {
            Ok(()) => {
                let token = format!("{}-{:016x}", std::process::id(), now_millis());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&lock_dir, fs::Permissions::from_mode(0o700));
                }
                if let Err(error) = fs::write(lock_dir.join("owner"), &token) {
                    let _ = fs::remove_dir(&lock_dir);
                    return Err(PreferencesBusy(format!(
                        "preferences store is unreadable: {error}"
                    )));
                }
                return Ok(StoreLock {
                    dir: lock_dir,
                    token,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = fs::metadata(&lock_dir)
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|elapsed| elapsed.as_secs() > LOCK_STALE_SECONDS);
                if stale && attempt == 0 {
                    let _ = fs::remove_file(lock_dir.join("owner"));
                    let _ = fs::remove_dir(&lock_dir);
                    continue;
                }
                return Err(PreferencesBusy("preferences store is busy".to_owned()));
            }
            Err(error) => {
                return Err(PreferencesBusy(format!(
                    "preferences store is unreadable: {error}"
                )));
            }
        }
    }
    Err(PreferencesBusy("preferences store is busy".to_owned()))
}

fn write_private_json(path: &Path, value: &Value) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "preferences store has no parent directory".to_owned())?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    serde_json::to_writer_pretty(&mut staged, value).map_err(|error| error.to_string())?;
    staged.write_all(b"\n").map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    staged
        .persist(path)
        .map_err(|error| error.error.to_string())?;
    Ok(())
}

fn merge_values(
    current: &BTreeMap<String, String>,
    changes: &BTreeMap<String, Option<String>>,
    seed: bool,
) -> BTreeMap<String, String> {
    let mut values = current.clone();
    for (key, value) in changes {
        if seed {
            if let Some(value) = value {
                values.entry(key.clone()).or_insert_with(|| value.clone());
            }
        } else if let Some(value) = value {
            values.insert(key.clone(), value.clone());
        } else {
            values.remove(key);
        }
    }
    values
}

fn read_preferences(path: &Path) -> Result<Value, PreferencesBusy> {
    let (snapshot, _) = read_store(path)?;
    Ok(snapshot.to_json())
}

fn write_preferences(
    path: &Path,
    changes: BTreeMap<String, Option<String>>,
    seed: bool,
) -> Result<Result<Value, PreferencesError>, PreferencesBusy> {
    if let Err(error) = validate_changes(&changes) {
        return Ok(Err(error));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| PreferencesBusy(format!("could not create store: {error}")))?;
    }
    let lock = acquire_lock(path)?;
    let (current, corrupt) = read_store(path)?;
    let values = merge_values(&current.values, &changes, seed);
    if values.len() > MAX_KEYS
        || values
            .iter()
            .map(|(key, value)| key.chars().count() + value.chars().count())
            .sum::<usize>()
            > MAX_TOTAL_CHARS
    {
        return Ok(Err(PreferencesError(
            "preferences store is full".to_owned(),
        )));
    }
    if values == current.values && (current.exists || values.is_empty()) {
        return Ok(Ok(current.to_json()));
    }
    if !lock.owns() {
        return Err(PreferencesBusy(
            "preferences store lock was taken over".to_owned(),
        ));
    }
    if corrupt {
        let backup = path.with_file_name(format!(
            "{}.corrupt-{}",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(STORE_NAME),
            now_millis()
        ));
        let _ = fs::copy(path, backup);
    }
    let revision = current.revision + 1;
    let generation = current
        .generation
        .clone()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| random_hex(8));
    let snapshot = StoreSnapshot {
        exists: true,
        revision,
        values,
        generation: Some(generation.clone()),
    };
    let document = json!({
        "version": 1,
        "generation": generation,
        "revision": revision,
        "values": snapshot.values,
    });
    if let Err(error) = write_private_json(path, &document) {
        return Err(PreferencesBusy(format!(
            "could not write preferences store: {error}"
        )));
    }
    Ok(Ok(snapshot.to_json()))
}

/// `GET /api/ui-preferences`.
pub(super) async fn get_ui_preferences(State(state): State<GatewayState>) -> Response {
    let path = store_path(&state.profile_root);
    match tokio::task::spawn_blocking(move || read_preferences(&path)).await {
        Ok(Ok(snapshot)) => Json(snapshot).into_response(),
        Ok(Err(busy)) => json_error(StatusCode::SERVICE_UNAVAILABLE, busy.0),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read UI preferences",
        ),
    }
}

/// `PATCH /api/ui-preferences`.
pub(super) async fn patch_ui_preferences(
    State(state): State<GatewayState>,
    body: Bytes,
) -> Response {
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let mut changes = BTreeMap::new();
    match payload.get("values") {
        None => {}
        Some(Value::Object(map)) => {
            for (key, value) in map {
                match value {
                    Value::Null => {
                        changes.insert(key.clone(), None);
                    }
                    Value::String(text) => {
                        changes.insert(key.clone(), Some(text.clone()));
                    }
                    _ => {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            format!("unsupported value for {key}"),
                        );
                    }
                }
            }
        }
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "values must be a mapping"),
    }
    let seed = match payload.get("seed") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "seed must be a boolean"),
    };
    let path = store_path(&state.profile_root);
    let result = tokio::task::spawn_blocking(move || write_preferences(&path, changes, seed)).await;
    match result {
        Ok(Ok(Ok(snapshot))) => Json(snapshot).into_response(),
        Ok(Ok(Err(error))) => json_error(StatusCode::BAD_REQUEST, error.0),
        Ok(Err(busy)) => json_error(StatusCode::SERVICE_UNAVAILABLE, busy.0),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save UI preferences",
        ),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::get;
    axum::Router::new().route(
        "/api/ui-preferences",
        get(get_ui_preferences).patch(patch_ui_preferences),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changes(pairs: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.map(str::to_owned)))
            .collect()
    }

    #[test]
    fn merges_deletes_seeds_and_tracks_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-preferences.json");
        let missing = read_preferences(&path).unwrap();
        assert_eq!(missing["exists"], json!(false));
        assert_eq!(missing["revision"], json!(0));
        assert_eq!(missing["values"], json!({}));

        let written = write_preferences(
            &path,
            changes(&[
                ("hermes.desktop.theme", Some("midnight")),
                ("hermes-onboarding-done", Some("1")),
            ]),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(written["exists"], json!(true));
        assert_eq!(written["revision"], json!(1));
        assert_eq!(written["values"]["hermes.desktop.theme"], json!("midnight"));
        let generation = written["generation"].as_str().unwrap().to_owned();
        assert!(!generation.is_empty());

        // Seed only adds missing keys and never overwrites/deletes.
        let seeded = write_preferences(
            &path,
            changes(&[
                ("hermes.desktop.theme", Some("ember")),
                ("hermes.desktop.new", Some("yes")),
                ("hermes-onboarding-done", None),
            ]),
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(seeded["revision"], json!(2));
        assert_eq!(seeded["values"]["hermes.desktop.theme"], json!("midnight"));
        assert_eq!(seeded["values"]["hermes.desktop.new"], json!("yes"));
        assert_eq!(seeded["values"]["hermes-onboarding-done"], json!("1"));
        assert_eq!(seeded["generation"], json!(generation));

        // Null deletes; no-op writes keep the stored revision.
        let deleted = write_preferences(&path, changes(&[("hermes.desktop.new", None)]), false)
            .unwrap()
            .unwrap();
        assert_eq!(deleted["revision"], json!(3));
        assert!(deleted["values"].get("hermes.desktop.new").is_none());
        let noop = write_preferences(&path, changes(&[]), false)
            .unwrap()
            .unwrap();
        assert_eq!(noop["revision"], json!(3));

        // Seed into a missing store does not create it.
        let other = dir.path().join("other.json");
        let seeded_missing =
            write_preferences(&other, changes(&[("hermes.desktop.a", Some("b"))]), true)
                .unwrap()
                .unwrap();
        assert_eq!(seeded_missing["revision"], json!(1));
    }

    #[test]
    fn rejects_bad_keys_values_and_oversized_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-preferences.json");
        assert!(
            write_preferences(&path, changes(&[("localStorage.token", Some("x"))]), false)
                .unwrap()
                .is_err()
        );
        let long_key = format!("hermes.desktop.{}", "a".repeat(MAX_KEY_CHARS));
        assert!(
            write_preferences(&path, changes(&[(&long_key, Some("x"))]), false)
                .unwrap()
                .is_err()
        );
        let too_many: Vec<(String, Option<String>)> = (0..=MAX_KEYS)
            .map(|index| (format!("hermes.desktop.k{index}"), Some("v".to_owned())))
            .collect();
        assert!(
            write_preferences(&path, too_many.into_iter().collect(), false)
                .unwrap()
                .is_err()
        );
        assert!(!path.exists());
    }

    #[test]
    fn corrupt_store_is_preserved_before_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-preferences.json");
        fs::write(&path, "{not json").unwrap();
        let read = read_preferences(&path).unwrap();
        assert_eq!(read["exists"], json!(false));
        let written = write_preferences(
            &path,
            changes(&[("hermes.desktop.theme", Some("mono"))]),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(written["revision"], json!(1));
        let backups: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("ui-preferences.json.corrupt-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read_to_string(backups[0].path()).unwrap(), "{not json");
    }

    #[test]
    fn live_lock_reports_busy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-preferences.json");
        let lock_dir = dir.path().join("ui-preferences.json.lock");
        fs::create_dir(&lock_dir).unwrap();
        fs::write(lock_dir.join("owner"), "other").unwrap();
        let busy = write_preferences(
            &path,
            changes(&[("hermes.desktop.theme", Some("mono"))]),
            false,
        )
        .unwrap_err();
        assert!(busy.0.contains("busy"), "{busy:?}");
        assert!(!path.exists());
    }
}

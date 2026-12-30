//! Small profile `config.yaml` read/write helpers shared by RPC settings methods
//! (`onboarding.*`, `voice.*`/`wake.*`, `plugins.manage`).

use std::path::Path;

use hermes_config::document::{get_path, merged_config, set_text};
use hermes_config::profile_config::{read_config, write_config_text};
use serde_json::Value;

pub(crate) fn merged_profile_config(profile_root: &Path) -> Value {
    let raw = read_config(profile_root).unwrap_or_default();
    merged_config(&raw).unwrap_or(Value::Null)
}

pub(crate) fn get_value(profile_root: &Path, key: &str) -> Option<Value> {
    get_path(&merged_profile_config(profile_root), key)
        .ok()
        .flatten()
        .cloned()
}

pub(crate) fn set_value(profile_root: &Path, key: &str, value: &Value) -> Result<(), String> {
    let text = read_config(profile_root).unwrap_or_default();
    let updated = set_text(&text, key, value, true).map_err(|error| error.to_string())?;
    write_config_text(profile_root, &updated).map_err(|error| error.to_string())
}

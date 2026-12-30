//! Shared-root credential-pool fallback and single-use fork healing, mirroring the multi-profile
//! ownership rules in upstream `hermes_cli/auth_oauth_grants.py` and `agent/credential_pool.py`.
//!
//! Named profiles read a provider's pool rows from the global root `auth.json` when the profile
//! has no rows of its own. For single-use refresh providers (`anthropic`, `openai-codex`,
//! `xai-oauth`, `nous`) that borrowed grant must never be copied into the profile: rotations and
//! health updates write back to the root rows update-only, and legacy forked copies are
//! consolidated into the root (freshest rotation wins) and stripped from the profile.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use base64::Engine;
use hermes_config::oauth_grants::{
    DEVICE_CODE_BLOCK_PROVIDERS, SINGLE_USE_POOL_PROVIDERS, block_has_refresh_token,
    is_forkable_pool_row, is_oauth_pool_payload,
};
use serde_json::{Map, Value, json};

use super::{Credential, auth_path, read_document, write_document};
use crate::auth_store::AuthStoreLock;

const OAUTH_TOKEN_FIELDS: [&str; 5] = [
    "access_token",
    "refresh_token",
    "expires_at",
    "expires_at_ms",
    "last_refresh",
];
const POOL_STATUS_FIELDS: [&str; 7] = [
    "last_status",
    "last_status_at",
    "last_error_code",
    "last_error_reason",
    "last_error_message",
    "last_error_reset_at",
    "status_cleared_at",
];

pub(super) fn is_single_use(provider: &str) -> bool {
    let normalized = provider.trim().to_ascii_lowercase();
    SINGLE_USE_POOL_PROVIDERS.contains(&normalized.as_str())
}

/// The state root that owns a profile: `<root>/profiles/<name>` -> `<root>`, else the profile
/// root itself (classic single-home mode).
pub(super) fn state_root(profile_root: &Path) -> PathBuf {
    if let Some(parent) = profile_root.parent()
        && parent.file_name().is_some_and(|name| name == "profiles")
        && let Some(root) = parent.parent()
    {
        return if root.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            root.to_path_buf()
        };
    }
    profile_root.to_path_buf()
}

/// The global root `auth.json` for a named profile, or `None` in classic mode.
pub(super) fn root_auth_path(profile_root: &Path) -> Option<PathBuf> {
    let root = state_root(profile_root);
    (root != profile_root).then(|| root.join("auth.json"))
}

/// Whether two paths resolve to the same store (same path, symlink, or hard link). Any error is
/// treated as "different" only when both paths exist and can be stat'ed; callers that must fail
/// closed check store identity before mutating.
pub(super) fn same_store(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    if let (Ok(left_canon), Ok(right_canon)) = (fs::canonicalize(left), fs::canonicalize(right))
        && left_canon == right_canon
    {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(left_meta), Ok(right_meta)) = (fs::metadata(left), fs::metadata(right)) {
            return left_meta.dev() == right_meta.dev() && left_meta.ino() == right_meta.ino();
        }
    }
    false
}

fn parse_time(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().map(|value| {
            if value > 1_000_000_000_000.0 {
                value / 1000.0
            } else {
                value
            }
        }),
        Value::String(text) => {
            let text = text.trim();
            if let Ok(number) = text.parse::<f64>() {
                return Some(if number > 1_000_000_000_000.0 {
                    number / 1000.0
                } else {
                    number
                });
            }
            chrono::DateTime::parse_from_rfc3339(&text.replace(' ', "T"))
                .ok()
                .map(|at| at.timestamp_millis() as f64 / 1000.0)
        }
        _ => None,
    }
    .filter(|value| *value > 0.0)
}

fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn first_time(values: impl IntoIterator<Item = Option<f64>>) -> Option<f64> {
    values.into_iter().flatten().next()
}

fn oauth_stamps(row: &Value) -> (Option<f64>, Option<f64>, Option<f64>) {
    let object = row.as_object();
    let token = object
        .and_then(|object| object.get("access_token"))
        .and_then(Value::as_str);
    let claims = token.and_then(jwt_claims);
    let claim_iat = claims
        .as_ref()
        .and_then(|claims| claims.get("iat"))
        .and_then(parse_time);
    let claim_exp = claims
        .as_ref()
        .and_then(|claims| claims.get("exp"))
        .and_then(parse_time);
    let local_issue = object.map(|object| {
        first_time(
            ["last_refresh", "obtained_at"]
                .into_iter()
                .map(|key| object.get(key).and_then(parse_time)),
        )
    });
    let expires = object.map(|object| {
        first_time(
            [object.get("expires_at_ms"), object.get("expires_at")]
                .into_iter()
                .map(|value| value.and_then(parse_time)),
        )
    });
    (
        claim_iat,
        local_issue.flatten(),
        claim_exp.or(expires.flatten()),
    )
}

fn sign(left: Option<f64>, right: Option<f64>) -> Option<i8> {
    let (Some(left), Some(right)) = (left, right) else {
        return None;
    };
    Some(if left > right {
        1
    } else if left < right {
        -1
    } else {
        0
    })
}

/// `oauth_pair_order`: 1 when `left` holds the later-issued OAuth pair, -1 earlier, 0 tied,
/// `None` when neither side carries a stamp.
fn oauth_pair_order(left: &Value, right: &Value) -> Option<i8> {
    let (left_iat, left_local, left_exp) = oauth_stamps(left);
    let (right_iat, right_local, right_exp) = oauth_stamps(right);
    if left_iat.is_some() && right_iat.is_some() {
        return sign(left_iat, right_iat)
            .or_else(|| sign(left_local, right_local))
            .or(Some(0));
    }
    if let Some(issued) = sign(left_iat.or(left_local), right_iat.or(right_local)) {
        return Some(issued);
    }
    if let Some(expiry) = sign(left_exp, right_exp)
        && expiry != 0
    {
        return Some(expiry);
    }
    let left_any = left_iat.is_some() || left_local.is_some() || left_exp.is_some();
    let right_any = right_iat.is_some() || right_local.is_some() || right_exp.is_some();
    if !left_any && !right_any {
        return None;
    }
    if left_any == right_any {
        Some(0)
    } else if left_any {
        Some(1)
    } else {
        Some(-1)
    }
}

fn non_empty_string(object: &Map<String, Value>, key: &str) -> bool {
    object
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
}

fn adopt_oauth_material(target: &mut Map<String, Value>, winner: &Map<String, Value>) {
    for field in OAUTH_TOKEN_FIELDS {
        match winner.get(field).filter(|value| !value.is_null()) {
            Some(value) => {
                target.insert(field.to_owned(), value.clone());
            }
            None => {
                target.remove(field);
            }
        }
    }
    for field in POOL_STATUS_FIELDS {
        target.remove(field);
    }
}

fn adopt_row(target: &mut Value, winner: &Value) {
    if let (Some(target), Some(winner)) = (target.as_object_mut(), winner.as_object()) {
        adopt_oauth_material(target, winner);
    }
}

fn find_root_counterpart(profile_row: &Value, root_rows: &[Value]) -> Option<usize> {
    let candidates: Vec<usize> = root_rows
        .iter()
        .enumerate()
        .filter(|(_, row)| is_oauth_pool_payload(row))
        .map(|(index, _)| index)
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let profile_object = profile_row.as_object()?;
    if let Some(id) = profile_object
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        && let Some(index) = candidates.iter().copied().find(|index| {
            root_rows[*index]
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|candidate| candidate == id)
        })
    {
        return Some(index);
    }
    for key in ["refresh_token", "access_token"] {
        if !non_empty_string(profile_object, key) {
            continue;
        }
        let value = profile_object.get(key);
        if let Some(index) = candidates
            .iter()
            .copied()
            .find(|index| root_rows[*index].get(key) == value)
        {
            return Some(index);
        }
    }
    None
}

fn pool_rows(document: &Map<String, Value>, provider: &str) -> Vec<Value> {
    document
        .get("credential_pool")
        .and_then(|pools| pools.get(provider))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn set_pool_rows(document: &mut Map<String, Value>, provider: &str, rows: &[Value]) {
    let pools = document
        .entry("credential_pool")
        .or_insert_with(|| Value::Object(Map::new()));
    if !pools.is_object() {
        *pools = Value::Object(Map::new());
    }
    if let Some(pools) = pools.as_object_mut() {
        if rows.is_empty() {
            pools.remove(provider);
        } else {
            pools.insert(provider.to_owned(), Value::Array(rows.to_vec()));
        }
    }
}

fn flat_block(block: &Value) -> Value {
    let mut object = block
        .get("tokens")
        .filter(|tokens| tokens.is_object())
        .and_then(Value::as_object)
        .or_else(|| block.as_object())
        .cloned()
        .unwrap_or_default();
    if let Some(last_refresh) = block.get("last_refresh").filter(|value| !value.is_null()) {
        object.insert("last_refresh".to_owned(), last_refresh.clone());
    }
    Value::Object(object)
}

fn singleton_as_row(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let access = object
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())?;
    let mut row = Map::new();
    row.insert("access_token".to_owned(), json!(access));
    if let Some(refresh) = object
        .get("refreshToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        row.insert("refresh_token".to_owned(), json!(refresh));
    }
    if let Some(expires) = object.get("expiresAt").filter(|value| !value.is_null()) {
        row.insert("expires_at_ms".to_owned(), expires.clone());
    }
    Some(Value::Object(row))
}

fn update_singleton_from_row(singleton: &mut Value, row: &Value) {
    let Some(singleton) = singleton.as_object_mut() else {
        return;
    };
    if let Some(access) = row
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        singleton.insert("accessToken".to_owned(), json!(access));
    }
    match row
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        Some(refresh) => {
            singleton.insert("refreshToken".to_owned(), json!(refresh));
        }
        None => {
            singleton.remove("refreshToken");
        }
    }
    match row.get("expires_at_ms").filter(|value| !value.is_null()) {
        Some(expires) => {
            singleton.insert("expiresAt".to_owned(), expires.clone());
        }
        None => {
            singleton.remove("expiresAt");
        }
    }
}

fn read_json_object(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
        .ok()
        .filter(Value::is_object)
}

#[derive(Default)]
struct HealSummary {
    profile_changed: bool,
    root_changed: bool,
    adopted: bool,
    stripped_ids: Vec<Value>,
    files: Vec<String>,
    providers_block: bool,
}

/// One-time heal for installs that already forked a single-use OAuth grant into a named profile.
/// Returns the summary (`{"adopted", "stripped_ids", "files", "providers_block"}`) when something
/// healed, else `None`. Never fails the caller: unreadable stores are left untouched.
pub fn heal_forked_single_use_grants(profile_root: &Path, provider: &str) -> Option<Value> {
    let provider = provider.trim().to_ascii_lowercase();
    if !is_single_use(&provider) {
        return None;
    }
    let root_path = root_auth_path(profile_root)?;
    let profile_path = auth_path(profile_root);
    if same_store(&profile_path, &root_path) {
        return None;
    }
    let profile_singleton =
        (provider == "anthropic").then(|| profile_root.join(".anthropic_oauth.json"));
    let root_singleton = (provider == "anthropic").then(|| {
        root_path
            .parent()
            .unwrap_or(profile_root)
            .join(".anthropic_oauth.json")
    });
    let profile_has_store =
        profile_path.exists() || profile_singleton.as_ref().is_some_and(|path| path.exists());
    if !profile_has_store {
        return None;
    }
    let _profile_lock = AuthStoreLock::acquire_path(&profile_path).ok()?;
    let _root_lock = AuthStoreLock::acquire_path(&root_path).ok()?;
    let profile_exists = profile_path.exists();
    let mut profile_doc = if profile_exists {
        read_document(&profile_path).ok()?
    } else {
        Map::new()
    };
    let mut root_doc = read_document(&root_path).unwrap_or_default();
    let mut summary = HealSummary::default();

    let mut root_singleton_json = root_singleton
        .as_ref()
        .and_then(|path| read_json_object(path));
    let mut root_singleton_row = root_singleton_json.as_ref().and_then(singleton_as_row);
    let mut root_singleton_changed = false;
    let mut root_rows = pool_rows(&root_doc, &provider);
    let profile_rows = pool_rows(&profile_doc, &provider);
    let mut new_profile_rows = Vec::new();
    let mut lineage_proven = false;
    let mut rows_changed = false;

    if !profile_rows.is_empty() {
        for row in profile_rows {
            if !is_forkable_pool_row(&provider, &row) {
                new_profile_rows.push(row);
                continue;
            }
            if let Some(index) = find_root_counterpart(&row, &root_rows) {
                lineage_proven = true;
                if oauth_pair_order(&row, &root_rows[index]) == Some(1) {
                    adopt_row(&mut root_rows[index], &row);
                    summary.root_changed = true;
                    summary.adopted = true;
                }
                summary
                    .stripped_ids
                    .push(row.get("id").cloned().unwrap_or(Value::Null));
                summary.profile_changed = true;
                rows_changed = true;
            } else if provider == "anthropic"
                && row.get("source").and_then(Value::as_str) == Some("hermes_pkce")
                && root_singleton_row.is_some()
                && !root_rows.iter().any(is_oauth_pool_payload)
            {
                if oauth_pair_order(&row, root_singleton_row.as_ref().unwrap()) == Some(1) {
                    if let Some(singleton) = root_singleton_json.as_mut() {
                        update_singleton_from_row(singleton, &row);
                    }
                    root_singleton_row = Some(row.clone());
                    root_singleton_changed = true;
                    summary.adopted = true;
                }
                summary
                    .stripped_ids
                    .push(row.get("id").cloned().unwrap_or(Value::Null));
                summary.profile_changed = true;
                rows_changed = true;
            } else {
                new_profile_rows.push(row);
            }
        }
    }
    if rows_changed {
        set_pool_rows(&mut profile_doc, &provider, &new_profile_rows);
    }

    // Forked `providers.<id>` device-code block: root's next load re-seeds its pool row from it,
    // so an older copy on either side would undo the pool-row heal.
    if DEVICE_CODE_BLOCK_PROVIDERS.contains(&provider.as_str()) {
        let profile_block = profile_doc
            .get("providers")
            .and_then(|providers| providers.get(&provider))
            .cloned();
        let root_block = root_doc
            .get("providers")
            .and_then(|providers| providers.get(&provider))
            .cloned();
        if let (Some(profile_block), Some(root_block)) = (profile_block, root_block)
            && block_has_refresh_token(&profile_block)
            && root_block
                .as_object()
                .is_some_and(|object| !object.is_empty())
        {
            let profile_flat = flat_block(&profile_block);
            let root_flat = flat_block(&root_block);
            let shared = ["access_token", "refresh_token"].iter().any(|key| {
                profile_flat
                    .get(*key)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
                    && profile_flat.get(*key) == root_flat.get(*key)
            });
            if lineage_proven || shared {
                if oauth_pair_order(&profile_flat, &root_flat) == Some(1) {
                    let providers = root_doc
                        .entry("providers")
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(providers) = providers.as_object_mut() {
                        providers.insert(provider.clone(), profile_block);
                    }
                    summary.root_changed = true;
                    summary.adopted = true;
                }
                if let Some(providers) = profile_doc
                    .get_mut("providers")
                    .and_then(Value::as_object_mut)
                {
                    providers.remove(&provider);
                }
                summary.profile_changed = true;
                summary.providers_block = true;
            }
        }
    }

    // Profile `.anthropic_oauth.json`: a copied singleton is stripped once root holds the grant;
    // its fresher pair is folded into root's singleton (or root's matching hermes_pkce row).
    let mut remove_singleton: Option<PathBuf> = None;
    if provider == "anthropic"
        && let (Some(profile_singleton_path), Some(_root_singleton_path)) =
            (&profile_singleton, &root_singleton)
        && profile_singleton_path.exists()
        && !same_store(profile_singleton_path, root_singleton.as_ref().unwrap())
        && let Some(profile_singleton_json) = read_json_object(profile_singleton_path)
        && let Some(profile_singleton_row) = singleton_as_row(&profile_singleton_json)
    {
        let root_has_grant =
            root_singleton_row.is_some() || root_rows.iter().any(is_oauth_pool_payload);
        if root_has_grant {
            if let Some(current_root) = root_singleton_row.clone() {
                if oauth_pair_order(&profile_singleton_row, &current_root) == Some(1) {
                    if let Some(singleton) = root_singleton_json.as_mut() {
                        update_singleton_from_row(singleton, &profile_singleton_row);
                    }
                    root_singleton_row = Some(profile_singleton_row);
                    root_singleton_changed = true;
                    summary.adopted = true;
                }
            } else if let Some(index) = root_rows.iter().position(|row| {
                is_oauth_pool_payload(row)
                    && row.get("source").and_then(Value::as_str) == Some("hermes_pkce")
            }) && oauth_pair_order(&profile_singleton_row, &root_rows[index]) == Some(1)
            {
                adopt_row(&mut root_rows[index], &profile_singleton_row);
                summary.root_changed = true;
                summary.adopted = true;
            }
            summary.files.push(".anthropic_oauth.json".to_owned());
            remove_singleton = Some(profile_singleton_path.clone());
        }
    }

    // Keep root's `.anthropic_oauth.json` and root's hermes_pkce row in step so root's next load
    // cannot resurrect a spent pair from the stale side.
    if provider == "anthropic"
        && let Some(singleton_row) = root_singleton_row.clone()
        && let Some(index) = root_rows.iter().position(|row| {
            is_oauth_pool_payload(row)
                && row.get("source").and_then(Value::as_str) == Some("hermes_pkce")
        })
    {
        match oauth_pair_order(&root_rows[index], &singleton_row) {
            Some(1) => {
                if let Some(singleton) = root_singleton_json.as_mut() {
                    update_singleton_from_row(singleton, &root_rows[index]);
                    root_singleton_changed = true;
                }
            }
            Some(-1) => {
                adopt_row(&mut root_rows[index], &singleton_row);
                summary.root_changed = true;
            }
            _ => {}
        }
    }

    let existing_root_rows = pool_rows(&root_doc, &provider);
    if existing_root_rows != root_rows {
        set_pool_rows(&mut root_doc, &provider, &root_rows);
        summary.root_changed = true;
    }

    if summary.root_changed && write_document(&root_path, &root_doc).is_err() {
        return None;
    }
    if root_singleton_changed
        && let (Some(path), Some(value)) = (&root_singleton, root_singleton_json.as_ref())
    {
        let _ = crate::oauth::store::write_private_json(path, value);
    }
    if summary.profile_changed
        && profile_exists
        && write_document(&profile_path, &profile_doc).is_err()
    {
        return None;
    }
    if let Some(path) = remove_singleton {
        let _ = fs::remove_file(path);
    }
    if !(summary.profile_changed || summary.root_changed || summary.adopted) {
        return None;
    }
    Some(json!({
        "adopted": summary.adopted,
        "stripped_ids": summary.stripped_ids,
        "files": summary.files,
        "providers_block": summary.providers_block,
    }))
}

/// UPDATE-ONLY merge of a borrowing profile's in-memory pool rows into the root store: updates
/// rows matching a root row id (rotation, request count, cooldown status) and never adds or
/// deletes root rows, keeping root/the default profile as the sole owner of the grant lifecycle.
pub(super) fn update_root_pool_rows(
    root_path: &Path,
    provider: &str,
    entries: &[Credential],
) -> io::Result<()> {
    let _lock = AuthStoreLock::acquire_path(root_path).ok();
    let mut document = read_document(root_path)?;
    let incoming: BTreeMap<String, Value> = entries
        .iter()
        .filter_map(|entry| {
            let value = serde_json::to_value(entry).ok()?;
            let id = value.get("id")?.as_str()?.to_owned();
            Some((id, value))
        })
        .collect();
    let Some(rows) = document
        .get_mut("credential_pool")
        .and_then(Value::as_object_mut)
        .and_then(|pools| pools.get_mut(provider))
        .and_then(Value::as_array_mut)
    else {
        return Ok(());
    };
    let mut changed = false;
    for row in rows.iter_mut() {
        let Some(id) = row.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        if let Some(updated) = incoming.get(&id)
            && *row != *updated
        {
            *row = updated.clone();
            changed = true;
        }
    }
    if changed {
        write_document(root_path, &document)?;
    }
    Ok(())
}

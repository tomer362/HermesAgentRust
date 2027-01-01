//! Derived ACP session-provenance metadata (`acp_adapter/provenance.py`).
//!
//! Everything is derived from the profile's existing `session_metadata` rows
//! (`parent_session_id` / `end_reason`): compression continuations form a chain where each
//! parent ended with `end_reason = "compression"`. Delegate/branch children also carry a
//! `parent_session_id` but are not counted as compression depth, matching upstream.

use std::collections::HashSet;
use std::path::Path;

use serde_json::{Value, json};

const MAX_WALK: usize = 100;

fn row(profile_root: &Path, session_id: &str) -> Option<hermes_sqlite::ApiSession> {
    hermes_sqlite::get_session_api(profile_root, session_id)
        .ok()
        .flatten()
}

fn is_compression_end(row: Option<&hermes_sqlite::ApiSession>) -> bool {
    row.and_then(|row| row.end_reason.as_deref()) == Some("compression")
}

/// Build `_meta.hermes.sessionProvenance` for one ACP session from the profile store.
///
/// Returns `None` when the current Hermes row does not exist (best-effort attach boundary).
pub fn build_session_provenance(
    profile_root: &Path,
    acp_session_id: &str,
    current_hermes_session_id: &str,
    previous_hermes_session_id: Option<&str>,
) -> Option<Value> {
    let current = row(profile_root, current_hermes_session_id)?;
    let parent_id = current.parent_session_id.clone();
    let mut root_id = current_hermes_session_id.to_owned();
    let mut compression_depth = 0u64;
    let mut cursor = parent_id.clone();
    let mut seen = HashSet::from([current_hermes_session_id.to_owned()]);
    for _ in 0..MAX_WALK {
        let Some(parent) = cursor.clone() else {
            break;
        };
        if !seen.insert(parent.clone()) {
            break;
        }
        let Some(parent_row) = row(profile_root, &parent) else {
            break;
        };
        root_id = parent.clone();
        if is_compression_end(Some(&parent_row)) {
            compression_depth += 1;
        }
        cursor = parent_row.parent_session_id;
    }
    let is_continuation = parent_id
        .as_deref()
        .and_then(|parent| row(profile_root, parent))
        .is_some_and(|parent| is_compression_end(Some(&parent)));
    Some(provenance_value(
        acp_session_id,
        current_hermes_session_id,
        &root_id,
        parent_id.as_deref(),
        is_continuation,
        compression_depth,
        previous_hermes_session_id,
    ))
}

/// Root-shaped fallback used when no profile store row exists (scripted/in-memory hosts).
pub fn fallback_provenance(
    acp_session_id: &str,
    current_hermes_session_id: &str,
    previous_hermes_session_id: Option<&str>,
) -> Value {
    provenance_value(
        acp_session_id,
        current_hermes_session_id,
        current_hermes_session_id,
        None,
        false,
        0,
        previous_hermes_session_id,
    )
}

#[allow(clippy::too_many_arguments)]
fn provenance_value(
    acp_session_id: &str,
    current_hermes_session_id: &str,
    root_hermes_session_id: &str,
    parent_hermes_session_id: Option<&str>,
    is_continuation: bool,
    compression_depth: u64,
    previous_hermes_session_id: Option<&str>,
) -> Value {
    let mut provenance = json!({
        "acpSessionId": acp_session_id,
        "currentHermesSessionId": current_hermes_session_id,
        "rootHermesSessionId": root_hermes_session_id,
        "parentHermesSessionId": parent_hermes_session_id,
        "sessionKind": if is_continuation { "continuation" } else { "root" },
        "compressionDepth": compression_depth,
    });
    if let Some(previous) = previous_hermes_session_id.filter(|previous| !previous.is_empty()) {
        provenance["previousHermesSessionId"] = json!(previous);
        if previous != current_hermes_session_id {
            provenance["reason"] = json!("compression");
            provenance["creatorKind"] = json!("compression");
        }
    }
    provenance
}

/// Ready `_meta` payload: `{"hermes":{"sessionProvenance": ...}}`.
pub fn session_provenance_meta(
    profile_root: Option<&Path>,
    acp_session_id: &str,
    current_hermes_session_id: &str,
    previous_hermes_session_id: Option<&str>,
) -> Value {
    let provenance = profile_root
        .and_then(|root| {
            build_session_provenance(
                root,
                acp_session_id,
                current_hermes_session_id,
                previous_hermes_session_id,
            )
        })
        .unwrap_or_else(|| {
            fallback_provenance(
                acp_session_id,
                current_hermes_session_id,
                previous_hermes_session_id,
            )
        });
    json!({ "hermes": { "sessionProvenance": provenance } })
}

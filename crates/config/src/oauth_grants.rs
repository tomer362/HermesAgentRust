//! Single-use OAuth grant helpers shared by profile cloning and snapshot restore.
//!
//! Ports the merge half of upstream `hermes_cli/auth_oauth_grants.py`
//! (`merge_snapshot_auth_preserving_live_single_use_grants`). A historical snapshot may contain a
//! rotated (spent) single-use refresh grant; restoring it over the live `auth.json` would roll the
//! credential generation back. Static credentials and metadata still come from the snapshot while
//! live single-use generations survive.

use serde_json::{Map, Value};

/// `SINGLE_USE_REFRESH_POOL_PROVIDERS`.
pub const SINGLE_USE_POOL_PROVIDERS: [&str; 4] = ["anthropic", "openai-codex", "xai-oauth", "nous"];
/// `_DEVICE_CODE_BLOCK_PROVIDERS`.
pub const DEVICE_CODE_BLOCK_PROVIDERS: [&str; 3] = ["openai-codex", "xai-oauth", "nous"];
/// `SINGLE_USE_OAUTH_SINGLETON_FILES`.
pub const SINGLETON_FILES: [&str; 1] = [".anthropic_oauth.json"];

/// `_POOL_TOKEN_GENERATION_FIELDS` (`hermes_cli/auth.py`).
const TOKEN_GENERATION_FIELDS: [&str; 15] = [
    "access_token",
    "refresh_token",
    "expires_at",
    "expires_at_ms",
    "expires_in",
    "obtained_at",
    "last_refresh",
    "agent_key",
    "agent_key_expires_at",
    "agent_key_expires_in",
    "agent_key_id",
    "agent_key_obtained_at",
    "agent_key_reused",
    "scope",
    "inference_base_url",
];
/// `_POOL_STATUS_FIELDS` (`hermes_cli/auth.py`).
const STATUS_FIELDS: [&str; 7] = [
    "last_status",
    "last_status_at",
    "last_error_code",
    "last_error_reason",
    "last_error_message",
    "last_error_reset_at",
    "status_cleared_at",
];

fn non_empty(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
}

/// `_is_oauth_pool_payload`.
pub fn is_oauth_pool_payload(entry: &Value) -> bool {
    let Some(map) = entry.as_object() else {
        return false;
    };
    map.get("auth_type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("oauth"))
        || non_empty(map.get("refresh_token"))
        || map
            .get("access_token")
            .and_then(Value::as_str)
            .is_some_and(|token| token.starts_with("sk-ant-oat"))
}

/// `_is_forkable_pool_row`: an agent-key-only `nous` row is not a forkable single-use grant.
pub fn is_forkable_pool_row(provider: &str, entry: &Value) -> bool {
    is_oauth_pool_payload(entry) && (provider != "nous" || non_empty(entry.get("refresh_token")))
}

/// `_block_tokens(...).get("refresh_token")`.
pub fn block_has_refresh_token(block: &Value) -> bool {
    let tokens = block.get("tokens").filter(|tokens| tokens.is_object());
    non_empty(tokens.unwrap_or(block).get("refresh_token"))
}

fn token_pair(row: &Value) -> (Option<&Value>, Option<&Value>) {
    let Some(map) = row.as_object() else {
        return (None, None);
    };
    (map.get("access_token"), map.get("refresh_token"))
}

fn take_fields(target: &mut Map<String, Value>, source: &Map<String, Value>, fields: &[&str]) {
    for field in fields {
        if let Some(value) = source.get(*field) {
            target.insert((*field).to_owned(), value.clone());
        } else {
            target.remove(*field);
        }
    }
}

/// `_merge_pool_row_generation` (bounded): keep the snapshot row's metadata but take the live
/// token generation when it differs, and carry live health state for a dead snapshot row.
fn merge_pool_row_generation(snapshot_row: &Value, live_row: &Value) -> Value {
    let mut merged = snapshot_row.clone();
    let snapshot_pair = token_pair(snapshot_row);
    let live_pair = token_pair(live_row);
    if live_pair == (None, None) || live_pair == snapshot_pair {
        return merged;
    }
    let (Some(target), Some(live)) = (merged.as_object_mut(), live_row.as_object()) else {
        return merged;
    };
    take_fields(target, live, &TOKEN_GENERATION_FIELDS);
    if snapshot_row.get("last_status").and_then(Value::as_str) == Some("dead") {
        take_fields(target, live, &STATUS_FIELDS);
        take_fields(target, live, &["failure_reason"]);
    }
    merged
}

/// `merge_snapshot_auth_preserving_live_single_use_grants`.
///
/// Returns a deep copy of `snapshot` where single-use OAuth pool rows and device-code blocks keep
/// the live generation, while static/api-key credentials and other auth state restore from the
/// snapshot.
pub fn merge_snapshot_auth_preserving_live_single_use_grants(
    snapshot: &Value,
    live: &Value,
) -> Value {
    let mut restored = snapshot.clone();
    let live_pool = live.get("credential_pool").and_then(Value::as_object);
    let mut snapshot_pool = restored
        .get("credential_pool")
        .and_then(Value::as_object)
        .cloned();
    let mut pool_changed = false;

    for provider_id in SINGLE_USE_POOL_PROVIDERS {
        let live_rows: Vec<Value> = live_pool
            .and_then(|pool| pool.get(provider_id))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let snapshot_rows: Vec<Value> = snapshot_pool
            .as_ref()
            .and_then(|pool| pool.get(provider_id))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let live_grants: Vec<Value> = live_rows
            .iter()
            .filter(|row| is_forkable_pool_row(provider_id, row))
            .cloned()
            .collect();
        let snapshot_has_grants = snapshot_rows
            .iter()
            .any(|row| is_forkable_pool_row(provider_id, row));
        if live_grants.is_empty() && !snapshot_has_grants {
            continue;
        }

        let mut live_rows_by_id: Map<String, Value> = Map::new();
        for row in &live_rows {
            if let Some(id) = row
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                && row.is_object()
            {
                live_rows_by_id.insert(id.to_owned(), row.clone());
            }
        }
        let live_grants_by_id: Vec<(String, Value)> = live_grants
            .iter()
            .filter_map(|row| {
                row.get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(|id| (id.to_owned(), row.clone()))
            })
            .collect();
        let live_without_id: Vec<Value> = live_grants
            .iter()
            .filter(|row| {
                !row.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
            })
            .cloned()
            .collect();

        let mut merged_snapshot = Vec::new();
        let mut consumed_ids = std::collections::BTreeSet::new();
        for snapshot_row in &snapshot_rows {
            let row_id = snapshot_row
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            let live_row = row_id.and_then(|id| live_rows_by_id.get(id));
            let live_is_grant = live_row.is_some_and(|row| is_forkable_pool_row(provider_id, row));
            let snapshot_is_grant = is_forkable_pool_row(provider_id, snapshot_row);

            if snapshot_is_grant {
                // A snapshot-only generation may already have spent its refresh token upstream.
                // A stable id with a current row is the only local proof of lineage.
                let Some(live_row) = live_row else {
                    continue;
                };
                let Some(row_id) = row_id else {
                    continue;
                };
                if !consumed_ids.insert(row_id.to_owned()) {
                    continue;
                }
                if live_is_grant {
                    merged_snapshot.push(merge_pool_row_generation(snapshot_row, live_row));
                } else {
                    merged_snapshot.push(live_row.clone());
                }
                continue;
            }

            if live_is_grant {
                let Some(live_row) = live_row else {
                    continue;
                };
                if let Some(row_id) = row_id
                    && !consumed_ids.insert(row_id.to_owned())
                {
                    continue;
                }
                merged_snapshot.push(live_row.clone());
            } else {
                merged_snapshot.push(snapshot_row.clone());
            }
        }

        let live_only: Vec<Value> = live_grants_by_id
            .into_iter()
            .filter(|(id, _)| !consumed_ids.contains(id))
            .map(|(_, row)| row)
            .collect();
        let mut combined = live_without_id;
        combined.extend(live_only);
        combined.extend(merged_snapshot);

        let mut pool = snapshot_pool.take().unwrap_or_default();
        pool.insert(provider_id.to_owned(), Value::Array(combined));
        snapshot_pool = Some(pool);
        pool_changed = true;
    }

    if let Some(pool) = snapshot_pool {
        if let Some(object) = restored.as_object_mut() {
            object.insert("credential_pool".to_owned(), Value::Object(pool));
        } else if pool_changed {
            restored = snapshot.clone();
        }
    }

    let live_providers = live.get("providers").and_then(Value::as_object);
    let mut snapshot_providers = restored
        .get("providers")
        .and_then(Value::as_object)
        .cloned();
    let mut providers_changed = false;
    for provider_id in DEVICE_CODE_BLOCK_PROVIDERS {
        let snapshot_block = snapshot_providers
            .as_ref()
            .and_then(|providers| providers.get(provider_id));
        let live_block = live_providers.and_then(|providers| providers.get(provider_id));
        let snapshot_has_refresh = snapshot_block.is_some_and(block_has_refresh_token);
        let live_has_refresh = live_block.is_some_and(block_has_refresh_token);
        if !snapshot_has_refresh && !live_has_refresh {
            continue;
        }
        let mut providers = snapshot_providers.take().unwrap_or_default();
        if let Some(live_block) = live_block {
            providers.insert(provider_id.to_owned(), live_block.clone());
        } else {
            // No current generation exists; never resurrect a possibly spent historical refresh.
            providers.remove(provider_id);
        }
        snapshot_providers = Some(providers);
        providers_changed = true;
    }
    if providers_changed
        && let Some(providers) = snapshot_providers
        && let Some(object) = restored.as_object_mut()
    {
        object.insert("providers".to_owned(), Value::Object(providers));
    }
    restored
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn snapshot_restore_keeps_live_single_use_grants_and_restores_static_credentials() {
        let live = json!({
            "version": 1,
            "providers": {
                "openai-codex": {
                    "tokens": {
                        "access_token": "access-rotated",
                        "refresh_token": "refresh-rotated"
                    }
                }
            },
            "credential_pool": {
                "openai-codex": [{
                    "id": "shared",
                    "label": "shared",
                    "auth_type": "oauth",
                    "priority": 0,
                    "source": "manual",
                    "access_token": "access-rotated",
                    "refresh_token": "refresh-rotated"
                }],
                "openrouter": [{
                    "id": "static",
                    "auth_type": "api_key",
                    "priority": 0,
                    "api_key": "live-static"
                }]
            }
        });
        let snapshot = json!({
            "version": 1,
            "providers": {
                "openai-codex": {
                    "tokens": {
                        "access_token": "access-spent",
                        "refresh_token": "refresh-spent"
                    }
                }
            },
            "credential_pool": {
                "openai-codex": [{
                    "id": "shared",
                    "label": "shared",
                    "auth_type": "oauth",
                    "priority": 0,
                    "source": "manual",
                    "access_token": "access-spent",
                    "refresh_token": "refresh-spent"
                }],
                "openrouter": [{
                    "id": "static",
                    "auth_type": "api_key",
                    "priority": 0,
                    "api_key": "snapshot-static"
                }]
            }
        });
        let merged = merge_snapshot_auth_preserving_live_single_use_grants(&snapshot, &live);
        assert_eq!(
            merged["credential_pool"]["openai-codex"][0]["refresh_token"],
            "refresh-rotated"
        );
        assert_eq!(
            merged["providers"]["openai-codex"]["tokens"]["refresh_token"],
            "refresh-rotated"
        );
        assert_eq!(
            merged["credential_pool"]["openrouter"][0]["api_key"],
            "snapshot-static"
        );
    }

    #[test]
    fn spent_snapshot_only_grants_are_dropped_and_live_only_grants_survive() {
        let live = json!({
            "credential_pool": {
                "anthropic": [{
                    "id": "live-only",
                    "auth_type": "oauth",
                    "refresh_token": "live-refresh",
                    "access_token": "sk-ant-oat01-live"
                }],
                "nous": [{"auth_type": "oauth", "agent_key": "keep-agent-only"}]
            },
            "providers": {"nous": {"refresh_token": "live-nous"}}
        });
        let snapshot = json!({
            "credential_pool": {
                "anthropic": [
                    {"id": "spent", "auth_type": "oauth", "refresh_token": "spent-refresh"},
                    {"id": "live-only", "auth_type": "oauth", "refresh_token": "old"}
                ],
                "nous": [{"auth_type": "oauth", "agent_key": "agent-only"}]
            },
            "providers": {"nous": {"refresh_token": "spent-nous"}}
        });
        let merged = merge_snapshot_auth_preserving_live_single_use_grants(&snapshot, &live);
        let anthropic = merged["credential_pool"]["anthropic"].as_array().unwrap();
        assert_eq!(anthropic.len(), 1);
        assert_eq!(anthropic[0]["id"], "live-only");
        assert_eq!(anthropic[0]["refresh_token"], "live-refresh");
        assert_eq!(
            merged["credential_pool"]["nous"][0]["agent_key"],
            "agent-only"
        );
        assert_eq!(merged["providers"]["nous"]["refresh_token"], "live-nous");
    }

    #[test]
    fn provider_block_refresh_is_removed_when_live_has_no_generation() {
        let live = json!({"providers": {}});
        let snapshot = json!({
            "providers": {
                "openai-codex": {"tokens": {"refresh_token": "spent"}},
                "other": {"api_key": "keep"}
            }
        });
        let merged = merge_snapshot_auth_preserving_live_single_use_grants(&snapshot, &live);
        assert!(merged["providers"].get("openai-codex").is_none());
        assert_eq!(merged["providers"]["other"]["api_key"], "keep");
    }
}

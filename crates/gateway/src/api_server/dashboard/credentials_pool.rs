//! Credential-pool dashboard routes (`/api/credentials/pool*`).
//!
//! Bounded port of the credential-pool half of `hermes_cli/web_routers/ops.py`: lists redacted
//! pooled credentials from the profile's `auth.json` (`credential_pool.<provider>`), appends a
//! manual API-key entry (`Credential::api_key` with a provider-derived base URL) and lifts
//! source suppression on re-add, and removes an entry by 1-based index while suppressing the
//! removed non-manual source so a seeder cannot resurrect it on the next pool load. External
//! source cleanup steps (env/OAuth/provider files) are not performed in this bounded slice;
//! suppression is recorded and reported with empty `cleaned`/`hints` arrays.

use std::collections::HashMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::redact::redact_text;
use super::{json_error, read_config, scope, state_write_lock};
use hermes_config::document;
use hermes_providers::pool::{
    Credential, Pool, Strategy, suppress_credential_source, suppressed_sources,
    unsuppress_credential_source,
};

fn provider_base_url(root: &std::path::Path, provider: &str) -> Option<String> {
    let raw = read_config(root).unwrap_or_default();
    if let Ok(config) = document::parse_document(&raw) {
        if let Ok(Some(value)) =
            document::get_path(&config, &format!("providers.{provider}.base_url"))
            && let Some(text) = value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
        {
            return Some(text.to_owned());
        }
        if let Some(stripped) = provider.strip_prefix("custom:") {
            if let Ok(Some(Value::Array(entries))) = document::get_path(&config, "custom_providers")
            {
                for entry in entries {
                    let name = entry
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .replace(' ', "-");
                    if name == stripped
                        && let Some(base_url) = entry
                            .get("base_url")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                    {
                        return Some(base_url.to_owned());
                    }
                }
            }
            if let Ok(Some(Value::Object(entries))) =
                document::get_path(&config, "custom_providers")
            {
                if let Some(entry) = entries.get(stripped)
                    && let Some(base_url) = entry
                        .get("base_url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                {
                    return Some(base_url.to_owned());
                }
            }
        }
    }
    let normalized = hermes_config::providers::normalize_name(provider);
    hermes_providers::registry::profile(&normalized)
        .or_else(|| hermes_providers::registry::route_profile(&normalized))
        .map(|profile| profile.base_url.to_owned())
        .filter(|url| !url.is_empty())
}

fn entry_summary(entry: &Credential, index: usize) -> Value {
    let preview = if entry.access_token.is_empty() {
        String::new()
    } else {
        document::mask_secret(&entry.access_token)
    };
    json!({
        "index": index,
        "id": entry.id,
        "label": entry.label,
        "auth_type": entry.auth_type,
        "source": entry.source,
        "priority": entry.priority,
        "last_status": entry.last_status,
        "request_count": entry.request_count,
        "token_preview": preview,
        "has_refresh": entry
            .refresh_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty()),
    })
}

fn list_pool(root: &std::path::Path) -> Result<Value, String> {
    let keys = Pool::stored_keys(root).map_err(|error| redact_text(&error.to_string()))?;
    let mut providers = Vec::new();
    for provider in keys {
        let strategy = Strategy::for_profile(root, &provider);
        let Ok(pool) = Pool::load(root, &provider, strategy) else {
            continue;
        };
        let entries = pool.entries();
        if entries.is_empty() {
            continue;
        }
        providers.push(json!({
            "provider": provider,
            "entries": entries
                .iter()
                .enumerate()
                .map(|(index, entry)| entry_summary(entry, index + 1))
                .collect::<Vec<_>>(),
        }));
    }
    Ok(json!({"providers": providers}))
}

/// `GET /api/credentials/pool?profile=`.
pub(super) async fn list_credentials(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || list_pool(&root)).await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list credential pools",
        ),
    }
}

/// `POST /api/credentials/pool?profile=`.
pub(super) async fn add_credential(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let api_key = payload
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if provider.is_empty() || api_key.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "provider and api_key are required");
    }
    let label = payload
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_owned);
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let _guard = state_write_lock();
        let strategy = Strategy::for_profile(&root, &provider);
        let mut pool = Pool::load(&root, &provider, strategy).map_err(|error| error.to_string())?;
        let label = label.unwrap_or_else(|| format!("key #{}", pool.entries().len() + 1));
        let base_url = provider_base_url(&root, &provider);
        pool.add(Credential::api_key(label, api_key, base_url))
            .map_err(|error| error.to_string())?;
        if !provider.starts_with("custom:") {
            if let Ok(suppressed) = suppressed_sources(&root, &provider) {
                for source in suppressed {
                    let _ = unsuppress_credential_source(&root, &provider, &source);
                }
            }
        }
        Ok(json!({
            "ok": true,
            "provider": provider,
            "count": pool.entries().len(),
        }))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => json_error(StatusCode::BAD_REQUEST, redact_text(&error)),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to add credential pool entry",
        ),
    }
}

/// `DELETE /api/credentials/pool/{provider}/{index}?profile=`.
pub(super) async fn remove_credential(
    State(state): State<GatewayState>,
    AxumPath((provider, index)): AxumPath<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let provider = provider.trim().to_ascii_lowercase();
    let Ok(index) = index.trim().parse::<usize>() else {
        return json_error(StatusCode::BAD_REQUEST, "index must be an integer");
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || -> Result<Option<Value>, String> {
        let _guard = state_write_lock();
        let strategy = Strategy::for_profile(&root, &provider);
        let mut pool = Pool::load(&root, &provider, strategy).map_err(|error| error.to_string())?;
        if index == 0 {
            return Ok(None);
        }
        let Some(removed) = pool
            .remove_index(index - 1)
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        let source = removed.source.trim().to_owned();
        if !source.is_empty()
            && source != "manual"
            && !source.to_ascii_lowercase().starts_with("manual:")
        {
            let _ = suppress_credential_source(&root, &provider, &source);
        }
        Ok(Some(json!({
            "ok": true,
            "provider": provider,
            "count": pool.entries().len(),
            "cleaned": [],
            "hints": [],
        })))
    })
    .await;
    match result {
        Ok(Ok(Some(body))) => Json(body).into_response(),
        Ok(Ok(None)) => json_error(StatusCode::NOT_FOUND, "No pool entry at that index"),
        Ok(Err(error)) => json_error(StatusCode::BAD_REQUEST, redact_text(&error)),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to remove credential pool entry",
        ),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{delete, get};
    axum::Router::new()
        .route(
            "/api/credentials/pool",
            get(list_credentials).post(add_credential),
        )
        .route(
            "/api/credentials/pool/{provider}/{index}",
            delete(remove_credential),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_redact_tokens_and_report_refresh() {
        let mut credential = Credential::api_key(
            "key #1".to_owned(),
            "sk-secret-value-123456".to_owned(),
            Some("https://api.example.test".to_owned()),
        );
        credential.refresh_token = Some("refresh-secret".to_owned());
        credential.request_count = 3;
        let row = entry_summary(&credential, 2);
        assert_eq!(row["index"], json!(2));
        assert_eq!(row["token_preview"], json!("sk-s...3456"));
        assert_eq!(row["has_refresh"], json!(true));
        assert!(!row.to_string().contains("sk-secret-value-123456"));
        assert!(!row.to_string().contains("refresh-secret"));
    }
}

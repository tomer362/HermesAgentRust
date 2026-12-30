//! RoomLink room-member grant routes (`/v1/room-members/*`).
//!
//! Mirrors the bounded grant authority surface of the pinned API server: API-key invitations
//! mint an HMAC-signed scoped bearer grant and reserve the peer room in shared-state.db; a
//! grant authenticates capabilities/refresh/revoke/run-close, fails closed on revocation,
//! superseded authority, expiry and wrong target profile, and keeps the signing secret
//! installation-owned in `.room-link-grant-secret`.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use hermes_rpc::roomlink::{
    EXPOSED_IDENTITY_FIELDS, GRANT_PERMISSIONS, GrantClaims, MAX_DISPATCH_GRANT_TTL,
    MAX_STATUS_GRANT_TTL, ROOM_IDENTITY_FIELDS, constant_time_eq, decode_room_grant,
    execution_policy, float_field, grant_secret, identity_from_body, issue_room_grant,
    local_authority_gateway_id, local_room_catalog, sha256_hex, validate_identifier,
};
use hermes_sqlite::{
    FindOrClose, SqliteRunStore, hosted_room_authority_permits, peer_room_grant_is_current,
    reserve_peer_room, revoke_room_grant_scope, room_grant_is_revoked,
};
use serde_json::{Map, Value, json};

use super::{GatewayState, auth_error, authorized};

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn redact(message: &str) -> String {
    hermes_tools::redact::redact_sensitive_text(message, true)
}

fn json_error(status: StatusCode, message: &str, err_type: &str, code: Option<&str>) -> Response {
    (
        status,
        Json(json!({"error": {
            "message": redact(message),
            "type": err_type,
            "param": null,
            "code": code,
        }})),
    )
        .into_response()
}

fn error_response(status: StatusCode, message: &str, code: Option<&str>) -> Response {
    json_error(status, message, "invalid_request_error", code)
}

fn parse_json_object(body: &Bytes) -> Result<Map<String, Value>, Response> {
    if body.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(error_response(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
            None,
        )),
        Err(_) => Err(error_response(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
            None,
        )),
    }
}

fn served_profile(state: &GatewayState) -> String {
    state
        .profile_name
        .clone()
        .unwrap_or_else(|| "default".to_owned())
}

pub(super) fn room_grant_token(headers: &HeaderMap) -> String {
    let Some(value) = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
    else {
        return String::new();
    };
    let (scheme, token) = value.trim().split_once(' ').unwrap_or((value, ""));
    if scheme.eq_ignore_ascii_case("hermesroom") {
        token.trim().to_owned()
    } else {
        String::new()
    }
}

fn grant_error_response(error: GrantError) -> Response {
    match error {
        GrantError::Reauth(_) => json_error(
            StatusCode::FORBIDDEN,
            "Room authorization needs to be renewed.",
            "gateway_auth_error",
            Some("room_reauthorization_required"),
        ),
        GrantError::Invalid(_) => json_error(
            StatusCode::UNAUTHORIZED,
            "Room authorization is invalid or expired.",
            "gateway_auth_error",
            Some("invalid_room_grant"),
        ),
        GrantError::Store(_) => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Room grant store is unavailable.",
            "server_error",
            Some("room_grant_store_unavailable"),
        ),
    }
}

#[allow(dead_code)]
#[derive(Debug)]
enum GrantError {
    Reauth(String),
    Invalid(String),
    Store(String),
}

fn local_target(
    state: &GatewayState,
    claims: &GrantClaims,
) -> Result<(String, String), GrantError> {
    let profile = served_profile(state);
    let installation_id =
        local_authority_gateway_id(&state.profile_root).map_err(GrantError::Store)?;
    let target_profile = claims.text("target_profile").map_err(GrantError::Invalid)?;
    let target_install_id = claims
        .text("target_install_id")
        .map_err(GrantError::Invalid)?;
    if target_profile != profile || target_install_id != installation_id {
        return Err(GrantError::Invalid(
            "room grant target does not match this profile".to_owned(),
        ));
    }
    Ok((profile, installation_id))
}

fn verify_claims(
    state: &GatewayState,
    headers: &HeaderMap,
    permission: &str,
) -> Result<GrantClaims, GrantError> {
    let token = room_grant_token(headers);
    if token.is_empty() {
        return Err(GrantError::Invalid("room grant is missing".to_owned()));
    }
    let secret = grant_secret(&state.profile_root).map_err(GrantError::Store)?;
    let claims =
        decode_room_grant(&secret, &token, permission, now()).map_err(GrantError::Invalid)?;
    let scope = claims.scope().map_err(GrantError::Invalid)?;
    let at = now();
    if room_grant_is_revoked(&state.profile_root, &scope, at).map_err(GrantError::Store)? {
        return Err(GrantError::Reauth("room grant is revoked".to_owned()));
    }
    if !peer_room_grant_is_current(&state.profile_root, &scope, at).map_err(GrantError::Store)? {
        return Err(GrantError::Reauth(
            "room grant is no longer current".to_owned(),
        ));
    }
    let room_id = claims.text("room_id").map_err(GrantError::Invalid)?;
    let authority_gateway_id = claims
        .text("authority_gateway_id")
        .map_err(GrantError::Invalid)?;
    let authority_epoch = claims
        .payload
        .get("authority_epoch")
        .and_then(Value::as_i64)
        .ok_or_else(|| GrantError::Invalid("authority_epoch is invalid".to_owned()))?;
    if !hosted_room_authority_permits(
        &state.profile_root,
        &room_id,
        &authority_gateway_id,
        authority_epoch,
    )
    .map_err(GrantError::Store)?
    {
        return Err(GrantError::Reauth("room authority changed".to_owned()));
    }
    Ok(claims)
}

/// `POST /v1/room-members/invitations`.
pub(super) async fn issue_invitation(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let required: std::collections::HashSet<&str> = ROOM_IDENTITY_FIELDS.into_iter().collect();
    let allowed: std::collections::HashSet<&str> = required
        .iter()
        .copied()
        .chain(["grant_id", "ttl_seconds", "status_ttl_seconds"])
        .collect();
    let keys: std::collections::HashSet<&str> = map.keys().map(String::as_str).collect();
    if !required.is_subset(&keys) || keys.iter().any(|key| !allowed.contains(*key)) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Invitation is missing required room authority fields.",
            Some("invalid_room_invitation"),
        );
    }
    let profile = served_profile(&state);
    let target_install_id = match local_authority_gateway_id(&state.profile_root) {
        Ok(id) => id,
        Err(error) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &error,
                Some("invalid_room_invitation"),
            );
        }
    };
    let result = (|| -> Result<Value, String> {
        let identity = identity_from_body(&map)?;
        if !hosted_room_authority_permits(
            &state.profile_root,
            &identity.room_id,
            &identity.authority_gateway_id,
            identity.authority_epoch,
        )? {
            return Err("room authority changed".to_owned());
        }
        let ttl = float_field(map.get("ttl_seconds"))?.unwrap_or(3600.0);
        if !(60.0..=MAX_DISPATCH_GRANT_TTL).contains(&ttl) {
            return Err("ttl_seconds must be between 60 and 86400".to_owned());
        }
        let status_ttl = float_field(map.get("status_ttl_seconds"))?.unwrap_or(ttl);
        if !(ttl..=MAX_STATUS_GRANT_TTL).contains(&status_ttl) {
            return Err(
                "status_ttl_seconds must be at least ttl_seconds and no more than 2592000"
                    .to_owned(),
            );
        }
        let grant_id = map
            .get("grant_id")
            .filter(|value| !value.is_null())
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("grant-{}", uuid::Uuid::new_v4().simple()));
        let (policy, catalog) =
            local_room_catalog(&state.profile_root, &profile, &target_install_id)?;
        let policy_digest = policy
            .get("policy_digest")
            .and_then(Value::as_str)
            .ok_or("execution policy digest is missing")?;
        let secret = grant_secret(&state.profile_root)?;
        let permissions: Vec<String> = GRANT_PERMISSIONS
            .iter()
            .map(|permission| (*permission).to_owned())
            .collect();
        let at = now();
        let (token, payload) = issue_room_grant(
            &secret,
            &grant_id,
            &identity,
            &target_install_id,
            &profile,
            policy_digest,
            &permissions,
            at,
            ttl,
            Some(at + status_ttl),
        )?;
        let claims = decode_room_grant(&secret, &token, "status", at)?;
        let scope = claims.scope()?;
        reserve_peer_room(&state.profile_root, &scope, claims.hard_expiry(), at)?;
        Ok(json!({
            "grant": token,
            "target_profile": profile,
            "catalog": catalog,
            "expires_at": payload.get("expires_at"),
            "status_expires_at": payload.get("status_expires_at"),
        }))
    })();
    match result {
        Ok(invitation) => {
            let mut response = json!({"object": "hermes.room_member.invitation"});
            if let (Some(target), Some(invitation)) =
                (response.as_object_mut(), invitation.as_object())
            {
                for (key, value) in invitation {
                    target.insert(key.clone(), value.clone());
                }
            }
            (StatusCode::CREATED, Json(response)).into_response()
        }
        Err(error) => error_response(
            StatusCode::BAD_REQUEST,
            &error,
            Some("invalid_room_invitation"),
        ),
    }
}

/// `GET /v1/room-members/capabilities`.
pub(super) async fn capabilities(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    let result = (|| -> Result<Value, GrantError> {
        let claims = verify_claims(&state, &headers, "status")?;
        let (profile, installation_id) = local_target(&state, &claims)?;
        let (_, catalog) = local_room_catalog(&state.profile_root, &profile, &installation_id)
            .map_err(GrantError::Invalid)?;
        let mut response = Map::new();
        response.insert(
            "object".to_owned(),
            json!("hermes.room_member.capabilities"),
        );
        for field in EXPOSED_IDENTITY_FIELDS {
            if let Some(value) = claims.payload.get(field) {
                response.insert(field.to_owned(), value.clone());
            }
        }
        response.insert("target_profile".to_owned(), json!(profile));
        response.insert("catalog".to_owned(), catalog);
        Ok(Value::Object(response))
    })();
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(error) => grant_error_response(error),
    }
}

/// `POST /v1/room-members/grants/refresh`.
pub(super) async fn refresh(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    if map.keys().any(|key| key != "ttl_seconds") {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Grant refresh accepts only ttl_seconds.",
            Some("invalid_room_grant_refresh"),
        );
    }
    let result = (|| -> Result<Value, GrantError> {
        let claims = verify_claims(&state, &headers, "dispatch")?;
        let (profile, installation_id) = local_target(&state, &claims)?;
        let at = now();
        let hard_expiry = claims.hard_expiry();
        let remaining = hard_expiry - at;
        let requested = float_field(map.get("ttl_seconds"))
            .map_err(GrantError::Invalid)?
            .unwrap_or(MAX_DISPATCH_GRANT_TTL);
        if remaining <= 0.0 || requested <= 0.0 {
            return Err(GrantError::Invalid(
                "room grant renewal horizon expired".to_owned(),
            ));
        }
        let dispatch_ttl = requested.min(MAX_DISPATCH_GRANT_TTL).min(remaining);
        let policy =
            execution_policy(&state.profile_root, &profile).map_err(GrantError::Invalid)?;
        let policy_digest = policy
            .get("policy_digest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let claimed_digest = claims
            .payload
            .get("execution_policy_digest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if policy_digest != claimed_digest {
            return Err(GrantError::Reauth(
                "room execution policy changed".to_owned(),
            ));
        }
        let identity = claims.identity().map_err(GrantError::Invalid)?;
        let secret = grant_secret(&state.profile_root).map_err(GrantError::Store)?;
        let (token, payload) = issue_room_grant(
            &secret,
            &format!("grant-refresh-{}", uuid::Uuid::new_v4().simple()),
            &identity,
            &installation_id,
            &profile,
            policy_digest,
            &claims.permissions,
            at,
            dispatch_ttl,
            Some(hard_expiry),
        )
        .map_err(GrantError::Invalid)?;
        Ok(json!({
            "object": "hermes.room_member.grant",
            "grant": token,
            "expires_at": payload.get("expires_at"),
            "status_expires_at": hard_expiry,
            "execution_policy": policy,
        }))
    })();
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(error) => grant_error_response(error),
    }
}

/// `POST /v1/room-members/grants/revoke`.
pub(super) async fn revoke(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    if !map.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Grant revoke accepts no fields.",
            Some("invalid_room_grant_revoke"),
        );
    }
    let result = (|| -> Result<Value, GrantError> {
        let token = room_grant_token(&headers);
        if token.is_empty() {
            return Err(GrantError::Invalid("room grant is missing".to_owned()));
        }
        let secret = grant_secret(&state.profile_root).map_err(GrantError::Store)?;
        let claims =
            decode_room_grant(&secret, &token, "status", now()).map_err(GrantError::Invalid)?;
        let _ = local_target(&state, &claims)?;
        let scope = claims.scope().map_err(GrantError::Invalid)?;
        revoke_room_grant_scope(&state.profile_root, &scope, claims.hard_expiry(), now())
            .map_err(GrantError::Store)?;
        Ok(json!({
            "object": "hermes.room_member.grant.revocation",
            "revoked": true,
        }))
    })();
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(error) => grant_error_response(error),
    }
}

fn room_run_scope(claims: &GrantClaims) -> Result<String, String> {
    let parts = [
        claims.text("room_id")?,
        claims.text("home_install_id")?,
        claims.text("authority_gateway_id")?,
        claims
            .payload
            .get("authority_epoch")
            .and_then(Value::as_i64)
            .map(|epoch| epoch.to_string())
            .ok_or("authority_epoch is invalid")?,
        claims.text("member_id")?,
        claims.text("target_install_id")?,
        claims.text("target_profile")?,
    ];
    Ok(sha256_hex(parts.join("\0").as_bytes()))
}

/// `POST /v1/room-members/runs/close`.
pub(super) async fn run_close(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let claims = match verify_claims(&state, &headers, "stop") {
        Ok(claims) => claims,
        Err(error) => return grant_error_response(error),
    };
    if let Err(error) = local_target(&state, &claims) {
        return grant_error_response(error);
    }
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let keys: std::collections::HashSet<&str> = map.keys().map(String::as_str).collect();
    let expected: std::collections::HashSet<&str> =
        ["task_id", "execution_generation"].into_iter().collect();
    let task_id = map
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|task_id| !task_id.is_empty());
    let generation = map
        .get("execution_generation")
        .and_then(Value::as_i64)
        .filter(|generation| {
            *generation >= 1
                && !map
                    .get("execution_generation")
                    .is_some_and(Value::is_boolean)
        });
    let (Some(task_id), Some(generation)) = (task_id, generation) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Run close takes task_id and execution_generation.",
            Some("invalid_room_run_close"),
        );
    };
    if keys != expected {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Run close takes task_id and execution_generation.",
            Some("invalid_room_run_close"),
        );
    }
    let scope = match room_run_scope(&claims) {
        Ok(scope) => scope,
        Err(error) => return grant_error_response(GrantError::Invalid(error)),
    };
    let root = state.profile_root.clone();
    let key = format!("room:{task_id}:{generation}");
    let result = tokio::task::spawn_blocking(move || -> Result<FindOrClose, String> {
        let store = SqliteRunStore::open(root, hermes_sqlite::RETENTION_SECONDS)
            .map_err(|error| error.to_string())?;
        store
            .find_or_close(&scope, &key, now())
            .map_err(|error| error.to_string())
    })
    .await;
    match result {
        Ok(Ok(FindOrClose::Closed)) => Json(json!({
            "object": "hermes.room_member.run_close",
            "closed": true,
        }))
        .into_response(),
        Ok(Ok(FindOrClose::Found(record))) => Json(json!({
            "object": "hermes.room_member.run_close",
            "closed": false,
            "run_id": record.run_id,
        }))
        .into_response(),
        Ok(Err(error)) => {
            eprintln!("[api_server] room run close store error: {error}");
            json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Run store is unavailable.",
                "server_error",
                Some("run_store_unavailable"),
            )
        }
        Err(error) => {
            eprintln!("[api_server] room run close worker error: {error}");
            json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Run store is unavailable.",
                "server_error",
                Some("run_store_unavailable"),
            )
        }
    }
}

/// Authenticate a `/v1/runs` control request: a room grant on the `Authorization: HermesRoom`
/// scheme uses its scoped run namespace, otherwise the gateway API key uses the listener scope.
pub(super) fn authorize_run(
    state: &GatewayState,
    headers: &HeaderMap,
    permission: Option<&str>,
) -> Result<String, Response> {
    let token = room_grant_token(headers);
    if token.is_empty() || permission.is_none() {
        if !authorized(headers, &state.api_key) {
            return Err(auth_error());
        }
        return Ok(state.idempotency_scope.to_string());
    }
    let permission = permission.unwrap_or("status");
    let claims = verify_claims(state, headers, permission).map_err(grant_error_response)?;
    if let Err(error) = local_target(state, &claims) {
        return Err(grant_error_response(error));
    }
    room_run_scope(&claims).map_err(|error| grant_error_response(GrantError::Invalid(error)))
}

/// `/v1/runs` control auth with the dashboard surface as an alternate principal. An API-key
/// or room-grant failure keeps its existing error shape; a valid dashboard token/cookie runs
/// through the dashboard host/auth/CSRF gate and shares the listener's run scope.
pub(super) fn authorize_run_request(
    state: &GatewayState,
    headers: &HeaderMap,
    permission: Option<&str>,
    method: &Method,
    uri: &Uri,
) -> Result<String, Response> {
    match authorize_run(state, headers, permission) {
        Ok(owner) => Ok(owner),
        Err(api_error) => {
            if !super::dashboard::is_dashboard_authenticated(state, headers) {
                return Err(api_error);
            }
            super::dashboard::gate_check(state, method, uri.path(), uri.query(), headers)?;
            Ok(state.idempotency_scope.to_string())
        }
    }
}

fn dispatch_error(status: StatusCode, code: &str, message: &str) -> Response {
    json_error(status, message, "invalid_request_error", Some(code))
}

fn dispatch_digest(value: &Value, field: &str) -> Result<String, String> {
    let text = value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{field} must be a sha256 digest"))?;
    if text.len() != 64 || !text.chars().all(|ch| matches!(ch, '0'..='9' | 'a'..='f')) {
        return Err(format!("{field} must be a sha256 digest"));
    }
    Ok(text.to_owned())
}

fn dispatch_positive_int(value: &Value, field: &str) -> Result<i64, String> {
    value
        .get(field)
        .and_then(Value::as_i64)
        .filter(|number| *number >= 1)
        .ok_or_else(|| format!("{field} must be a positive integer"))
}

fn dispatch_identifier(value: &Value, field: &str) -> Result<String, String> {
    let text = value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{field} must be a string"))?;
    validate_identifier(text, field)
}

/// Validate and normalize a RoomLink dispatch sent to `POST /v1/runs`, returning the body with
/// the hidden member session selected. Non-room bodies pass through untouched.
pub(super) async fn normalize_run_dispatch(
    state: &GatewayState,
    headers: &HeaderMap,
    body: Value,
) -> Result<Value, Response> {
    let token = room_grant_token(headers);
    if token.is_empty() {
        if body.as_object().is_some_and(|map| {
            map.contains_key("hosted_room_dispatch") || map.contains_key("_room_execution_policy")
        }) {
            return Err(dispatch_error(
                StatusCode::FORBIDDEN,
                "room_grant_required",
                "hosted_room_dispatch and _room_execution_policy require a room grant.",
            ));
        }
        return Ok(body);
    }
    let Some(map) = body.as_object() else {
        return Err(dispatch_error(
            StatusCode::BAD_REQUEST,
            "invalid_room_dispatch",
            "Room dispatch accepts only input and hosted_room_dispatch.",
        ));
    };
    if map
        .keys()
        .any(|key| key != "input" && key != "hosted_room_dispatch")
    {
        return Err(dispatch_error(
            StatusCode::BAD_REQUEST,
            "invalid_room_dispatch",
            "Room dispatch accepts only input and hosted_room_dispatch.",
        ));
    }
    let claims = verify_claims(state, headers, "dispatch").map_err(grant_error_response)?;
    let (profile, installation_id) = local_target(state, &claims).map_err(grant_error_response)?;
    let result = (|| -> Result<Value, String> {
        let dispatch = map
            .get("hosted_room_dispatch")
            .and_then(Value::as_object)
            .ok_or_else(|| "hosted_room_dispatch must be an object".to_owned())?;
        let required: std::collections::HashSet<&str> = [
            "protocol_version",
            "room_id",
            "home_install_id",
            "authority_gateway_id",
            "authority_epoch",
            "member_id",
            "target_install_id",
            "target_profile",
            "task_id",
            "execution_generation",
            "source_event_seq",
            "cancellation_scope_id",
            "prompt",
            "prompt_digest",
            "capability_digest",
            "execution_policy_digest",
            "trace_id",
        ]
        .into_iter()
        .collect();
        let keys: std::collections::HashSet<&str> = dispatch.keys().map(String::as_str).collect();
        if let Some(mode) = dispatch.get("link_mode").and_then(Value::as_str)
            && let Err(error) = crate::hosted_room::require_dispatch_link_mode(mode)
        {
            return Err(error);
        }
        if keys != required {
            let missing: Vec<&str> = required.difference(&keys).copied().collect();
            let unknown: Vec<&str> = keys.difference(&required).copied().collect();
            if !missing.is_empty() {
                return Err(format!("dispatch missing fields: {}", missing.join(", ")));
            }
            if !unknown.is_empty() {
                return Err(format!("dispatch unknown fields: {}", unknown.join(", ")));
            }
        }
        let dispatch_value = Value::Object(dispatch.clone());
        let protocol_version = dispatch_positive_int(&dispatch_value, "protocol_version")?;
        let authority_epoch = dispatch_positive_int(&dispatch_value, "authority_epoch")?;
        let execution_generation = dispatch_positive_int(&dispatch_value, "execution_generation")?;
        let _source_event_seq = dispatch_positive_int(&dispatch_value, "source_event_seq")?;
        let room_id = dispatch_identifier(&dispatch_value, "room_id")?;
        let home_install_id = dispatch_identifier(&dispatch_value, "home_install_id")?;
        let authority_gateway_id = dispatch_identifier(&dispatch_value, "authority_gateway_id")?;
        let member_id = dispatch_identifier(&dispatch_value, "member_id")?;
        let target_install_id = dispatch_identifier(&dispatch_value, "target_install_id")?;
        let target_profile = dispatch_identifier(&dispatch_value, "target_profile")?;
        let task_id = dispatch_identifier(&dispatch_value, "task_id")?;
        let _cancellation_scope_id = dispatch_identifier(&dispatch_value, "cancellation_scope_id")?;
        let _trace_id = dispatch_identifier(&dispatch_value, "trace_id")?;
        let prompt = dispatch
            .get("prompt")
            .and_then(Value::as_str)
            .ok_or_else(|| "prompt must be a non-empty string".to_owned())?;
        if prompt.trim().is_empty() {
            return Err("prompt must be a non-empty string".to_owned());
        }
        if prompt.len() > 256 * 1024 {
            return Err("prompt is too large".to_owned());
        }
        let prompt_digest = dispatch_digest(&dispatch_value, "prompt_digest")?;
        if sha256_hex(prompt.as_bytes()) != prompt_digest {
            return Err("prompt_digest does not match prompt".to_owned());
        }
        let capability_digest = dispatch_digest(&dispatch_value, "capability_digest")?;
        let execution_policy_digest = dispatch_digest(&dispatch_value, "execution_policy_digest")?;
        if claims.payload.get("version").and_then(Value::as_i64) != Some(protocol_version) {
            return Err("room grant protocol does not match dispatch".to_owned());
        }
        let claim_epoch = claims
            .payload
            .get("authority_epoch")
            .and_then(Value::as_i64);
        let claim_text = |key: &str| claims.payload.get(key).and_then(Value::as_str);
        let scope_mismatch = claim_text("room_id") != Some(room_id.as_str())
            || claim_text("home_install_id") != Some(home_install_id.as_str())
            || claim_text("authority_gateway_id") != Some(authority_gateway_id.as_str())
            || claim_text("member_id") != Some(member_id.as_str())
            || claim_text("target_install_id") != Some(target_install_id.as_str())
            || claim_text("target_profile") != Some(target_profile.as_str())
            || claim_text("execution_policy_digest") != Some(execution_policy_digest.as_str())
            || claim_epoch != Some(authority_epoch);
        if scope_mismatch {
            return Err("room grant scope does not match dispatch".to_owned());
        }
        if target_profile != profile || target_install_id != installation_id {
            return Err("room dispatch target does not match this profile".to_owned());
        }
        let (policy, catalog) =
            local_room_catalog(&state.profile_root, &profile, &installation_id)?;
        let policy_digest = policy
            .get("policy_digest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !constant_time_eq(policy_digest.as_bytes(), execution_policy_digest.as_bytes()) {
            return Err("room execution policy changed".to_owned());
        }
        let catalog_digest = catalog
            .get("catalog_digest")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !constant_time_eq(catalog_digest.as_bytes(), capability_digest.as_bytes()) {
            return Err("room capability catalog changed".to_owned());
        }
        match map.get("input") {
            None | Some(Value::Null) => {}
            Some(Value::String(input)) if input == prompt => {}
            Some(_) => return Err("room dispatch input does not match its prompt".to_owned()),
        }
        let expected_key = format!("room:{task_id}:{execution_generation}");
        let supplied_key = headers
            .get("Idempotency-Key")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .unwrap_or("");
        if supplied_key != expected_key {
            return Err("room dispatch idempotency key is invalid".to_owned());
        }
        let seed = format!("{home_install_id}\0{room_id}\0{member_id}\0{target_profile}");
        let session_id = format!("room_{}", &sha256_hex(seed.as_bytes())[..32]);
        let title = format!("Group: {room_id}");
        let root = state.profile_root.clone();
        let existing = hermes_sqlite::get_session_api(&root, &session_id)
            .map_err(|error| error.to_string())?;
        if let Some(existing) = existing {
            if existing.title.as_deref() != Some(title.as_str()) {
                return Err("room member session conflicts with another session".to_owned());
            }
        } else {
            match hermes_sqlite::create_session_api(
                &root,
                hermes_sqlite::NewSession {
                    id: Some(session_id.clone()),
                    source: "bot_room".to_owned(),
                    title: Some(title),
                    system_prompt: None,
                    model: None,
                    model_config: None,
                    hidden: true,
                    parent_session_id: None,
                },
            ) {
                Ok(_) | Err(hermes_sqlite::SessionResourceError::Exists(_)) => {}
                Err(hermes_sqlite::SessionResourceError::Deleted(_)) => {
                    return Err("room member session was deleted".to_owned());
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(json!({
            "input": prompt,
            "session_id": session_id,
            "hosted_room_dispatch": dispatch_value,
            "_room_execution_policy": policy,
        }))
    })();
    match result {
        Ok(normalized) => Ok(normalized),
        Err(message) => {
            let lowered = message.to_ascii_lowercase();
            if lowered.contains("execution policy") {
                Err(dispatch_error(
                    StatusCode::FORBIDDEN,
                    "room_execution_policy_changed",
                    "Room execution policy changed; reauthorization is required.",
                ))
            } else if lowered.contains("capability catalog") {
                Err(dispatch_error(
                    StatusCode::FORBIDDEN,
                    "room_capability_catalog_changed",
                    "Room capability catalog changed; reauthorization is required.",
                ))
            } else {
                Err(dispatch_error(
                    StatusCode::FORBIDDEN,
                    "invalid_room_dispatch",
                    &message,
                ))
            }
        }
    }
}

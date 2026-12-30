//! Scoped HTTP client for peer hosted-room member turns.
//!
//! Bounded port of `tui_gateway/hosted_room_peer_http.py`: drives a peer's dedicated group
//! session through `/v1/runs` with `Authorization: HermesRoom <grant>` (never falling back to a
//! broad bearer key), classifies HTTP/transport failures as retryable/ambiguous/not-admitted for
//! safe admission recovery, and exposes stop, exact approval and close-admission calls.

use std::time::Duration;

use serde_json::{Value, json};

use crate::hosted_room::validate_room_link_url;

pub const MAX_PEER_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_PEER_ERROR_RESPONSE_BYTES: usize = 16 * 1024;
const MAX_ERROR_CHARS: usize = 500;

const REAUTHORIZATION_CODES: &[&str] = &[
    "invalid_room_grant",
    "room_reauthorization_required",
    "room_execution_policy_changed",
    "room_capability_catalog_changed",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerRunsHttpError {
    pub message: String,
    pub retryable: bool,
    pub ambiguous: bool,
    pub not_admitted: bool,
    pub status_code: Option<u16>,
    pub error_code: Option<String>,
}

impl PeerRunsHttpError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            ambiguous: false,
            not_admitted: false,
            status_code: None,
            error_code: None,
        }
    }

    pub fn needs_reauthorization(&self) -> bool {
        matches!(self.status_code, Some(401 | 403))
            && self
                .error_code
                .as_deref()
                .is_some_and(|code| REAUTHORIZATION_CODES.contains(&code))
    }
}

impl std::fmt::Display for PeerRunsHttpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PeerRunsHttpError {}

fn valid_code(code: &str) -> Option<String> {
    let mut chars = code.chars();
    let first = chars.next()?;
    if !first.is_ascii_lowercase() {
        return None;
    }
    if code.len() > 64
        || !chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
    {
        return None;
    }
    Some(code.to_owned())
}

fn response_error_code(detail: &str) -> Option<String> {
    let payload: Value = serde_json::from_str(detail).ok()?;
    let object = payload.as_object()?;
    if let Some(error) = object.get("error").and_then(Value::as_object) {
        let raw = error.get("code").and_then(Value::as_str)?;
        let code = valid_code(raw)?;
        if code == "invalid_room_dispatch" {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            for (needle, normalized) in [
                ("room grant", "invalid_room_grant"),
                (
                    "capability catalog changed",
                    "room_capability_catalog_changed",
                ),
                ("execution policy changed", "room_execution_policy_changed"),
            ] {
                if message.contains(needle) {
                    return Some(normalized.to_owned());
                }
            }
        }
        return Some(code);
    }
    object
        .get("code")
        .and_then(Value::as_str)
        .and_then(valid_code)
}

fn reauthorization_message(code: &str) -> &'static str {
    match code {
        "invalid_room_grant" | "room_reauthorization_required" => {
            "peer room authorization needs renewal"
        }
        "room_execution_policy_changed" => "peer room execution policy needs reauthorization",
        "room_capability_catalog_changed" => "peer room capabilities need reauthorization",
        _ => "peer request needs reauthorization",
    }
}

fn classify_http_error(status: u16, method: &str, path: &str, detail: &str) -> PeerRunsHttpError {
    let error_code = response_error_code(detail);
    let admission = method == "POST" && path == "/v1/runs";
    let conflict = admission
        && status == 409
        && error_code
            .as_deref()
            .is_none_or(|code| code == "idempotency_key_conflict");
    let ambiguous = method == "POST" && (status >= 500 || conflict);
    let not_admitted = admission && (400..500).contains(&status) && !conflict;
    let retryable = matches!(status, 408 | 425 | 429) || status >= 500;
    let renewal = matches!(status, 401 | 403)
        && error_code.as_deref().is_some_and(|code| {
            matches!(code, "invalid_room_grant" | "room_reauthorization_required")
        });
    let drift = status == 403
        && error_code.as_deref().is_some_and(|code| {
            matches!(
                code,
                "room_execution_policy_changed" | "room_capability_catalog_changed"
            )
        });
    let message = if renewal || drift {
        reauthorization_message(error_code.as_deref().unwrap_or_default()).to_owned()
    } else {
        format!("peer rejected {method} {path} with HTTP {status}")
    };
    PeerRunsHttpError {
        message,
        retryable,
        ambiguous,
        not_admitted,
        status_code: Some(status),
        error_code,
    }
}

fn valid_run_id(run_id: &str) -> bool {
    let run_id = run_id.trim();
    !run_id.is_empty()
        && run_id.len() <= 256
        && run_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'))
}

fn valid_identifier(value: &str, label: &str) -> Result<String, PeerRunsHttpError> {
    let value = value.trim();
    let mut chars = value.chars();
    let valid_start = chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric());
    let valid_rest = chars
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '@' | '/' | '-'));
    if !value.is_empty() && value.len() <= 256 && valid_start && valid_rest {
        Ok(value.to_owned())
    } else {
        Err(PeerRunsHttpError::new(format!("{label} is invalid")))
    }
}

pub struct PeerRunsHttpClient {
    base_url: String,
    grant: String,
    client: reqwest::Client,
    timeout: Duration,
}

impl std::fmt::Debug for PeerRunsHttpClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PeerRunsHttpClient")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl PeerRunsHttpClient {
    pub fn new(
        base_url: &str,
        grant: &str,
        timeout_seconds: f64,
    ) -> Result<Self, PeerRunsHttpError> {
        let Some((base_url, _)) = validate_room_link_url(base_url) else {
            return Err(PeerRunsHttpError::new("peer RoomLink endpoint is invalid"));
        };
        let grant = grant.trim();
        if grant.is_empty() || matches!(grant, "compat" | "compatibility-only") {
            return Err(PeerRunsHttpError::new("a scoped room grant is required"));
        }
        if grant.len() > 16 * 1024 {
            return Err(PeerRunsHttpError::new("room grant is too large"));
        }
        if !timeout_seconds.is_finite() || timeout_seconds <= 0.0 {
            return Err(PeerRunsHttpError::new("peer timeout must be positive"));
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                PeerRunsHttpError::new(format!("peer client setup failed: {error}"))
            })?;
        Ok(Self {
            base_url,
            grant: grant.to_owned(),
            client,
            timeout: Duration::from_secs_f64(timeout_seconds),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn read_bounded(
        response: reqwest::Response,
        max_bytes: usize,
        ambiguous: bool,
    ) -> Result<Vec<u8>, PeerRunsHttpError> {
        if response
            .content_length()
            .is_some_and(|length| length as usize > max_bytes)
        {
            return Err(PeerRunsHttpError {
                message: "peer response exceeded the RoomLink size limit".to_owned(),
                retryable: false,
                ambiguous,
                not_admitted: false,
                status_code: response.status().as_u16().into(),
                error_code: None,
            });
        }
        let mut response = response;
        let mut body = Vec::new();
        loop {
            let chunk = response.chunk().await.map_err(|error| PeerRunsHttpError {
                message: format!("peer response read failed: {error}"),
                retryable: true,
                ambiguous,
                not_admitted: false,
                status_code: None,
                error_code: None,
            })?;
            let Some(chunk) = chunk else {
                break;
            };
            if body.len() + chunk.len() > max_bytes {
                return Err(PeerRunsHttpError {
                    message: "peer response exceeded the RoomLink size limit".to_owned(),
                    retryable: false,
                    ambiguous,
                    not_admitted: false,
                    status_code: None,
                    error_code: None,
                });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
    ) -> Result<Value, PeerRunsHttpError> {
        let url = format!("{}{}", self.base_url.trim_end_matches('/'), path);
        let admission = method == "POST" && path == "/v1/runs";
        let mut request = self
            .client
            .request(
                reqwest::Method::from_bytes(method.as_bytes())
                    .map_err(|_| PeerRunsHttpError::new("invalid peer HTTP method"))?,
                &url,
            )
            .timeout(self.timeout)
            .header("authorization", format!("HermesRoom {}", self.grant))
            .header("content-type", "application/json")
            .header("user-agent", "Hermes-RoomLink/1.0");
        if let Some(key) = idempotency_key {
            request = request.header("idempotency-key", key);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                let not_admitted = admission && error.is_connect();
                return Err(PeerRunsHttpError {
                    message: "peer RoomLink endpoint is unreachable".to_owned(),
                    retryable: true,
                    ambiguous: method == "POST" && !not_admitted,
                    not_admitted,
                    status_code: None,
                    error_code: None,
                });
            }
        };
        let status = response.status();
        if !status.is_success() {
            let detail = Self::read_bounded(
                response,
                MAX_PEER_ERROR_RESPONSE_BYTES,
                method == "POST" && (status.as_u16() >= 500 || status.as_u16() == 409),
            )
            .await
            .map(|bytes| {
                String::from_utf8_lossy(&bytes)
                    .chars()
                    .take(MAX_ERROR_CHARS)
                    .collect::<String>()
            })
            .unwrap_or_default();
            return Err(classify_http_error(status.as_u16(), method, path, &detail));
        }
        let bytes = Self::read_bounded(response, MAX_PEER_RESPONSE_BYTES, method == "POST").await?;
        let payload: Value = serde_json::from_slice(&bytes).map_err(|_| PeerRunsHttpError {
            message: "peer returned non-JSON data".to_owned(),
            retryable: method == "POST",
            ambiguous: method == "POST",
            not_admitted: false,
            status_code: Some(status.as_u16()),
            error_code: None,
        })?;
        if !payload.is_object() {
            return Err(PeerRunsHttpError {
                message: "peer returned a non-object response".to_owned(),
                retryable: method == "POST",
                ambiguous: method == "POST",
                not_admitted: false,
                status_code: Some(status.as_u16()),
                error_code: None,
            });
        }
        Ok(payload)
    }

    async fn admit_once(
        &self,
        task_id: &str,
        execution_generation: i64,
        prompt: &str,
        dispatch: &Value,
    ) -> Result<Value, PeerRunsHttpError> {
        let key = format!("room:{task_id}:{execution_generation}");
        let result = self
            .request(
                "POST",
                "/v1/runs",
                Some(&json!({"input": prompt, "hosted_room_dispatch": dispatch})),
                Some(&key),
            )
            .await?;
        if result
            .get("run_id")
            .and_then(Value::as_str)
            .is_none_or(|run_id| run_id.trim().is_empty())
        {
            return Err(PeerRunsHttpError {
                message: "peer did not return a run id".to_owned(),
                retryable: true,
                ambiguous: true,
                not_admitted: false,
                status_code: None,
                error_code: None,
            });
        }
        Ok(result)
    }

    /// POST one fenced member dispatch to `/v1/runs`, retrying once only when the first POST was
    /// ambiguous (5xx/409/transport) so the idempotency key recovers or replays the admission.
    pub async fn dispatch(
        &self,
        task_id: &str,
        execution_generation: i64,
        dispatch: &Value,
    ) -> Result<Value, PeerRunsHttpError> {
        let task_id = valid_identifier(task_id, "task_id")?;
        if execution_generation < 1 {
            return Err(PeerRunsHttpError::new(
                "execution_generation must be a positive integer",
            ));
        }
        let prompt = dispatch
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|prompt| !prompt.trim().is_empty())
            .ok_or_else(|| PeerRunsHttpError::new("dispatch prompt is required"))?;
        let result = match self
            .admit_once(&task_id, execution_generation, prompt, dispatch)
            .await
        {
            Ok(result) => result,
            Err(first) if first.ambiguous => match self
                .admit_once(&task_id, execution_generation, prompt, dispatch)
                .await
            {
                Ok(result) => result,
                Err(second) => {
                    return Err(PeerRunsHttpError {
                        retryable: first.retryable || second.retryable,
                        ambiguous: true,
                        not_admitted: false,
                        status_code: second.status_code,
                        error_code: second.error_code,
                        message: second.message,
                    });
                }
            },
            Err(error) => return Err(error),
        };
        let run_id = result
            .get("run_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut accepted = json!({
            "status": "accepted",
            "task_id": task_id,
            "execution_generation": execution_generation,
            "run_id": run_id,
            "replayed": result.get("replayed").and_then(Value::as_bool).unwrap_or(false),
        });
        if let Some(session_id) = result.get("session_id").and_then(Value::as_str) {
            accepted["session_id"] = json!(session_id);
        }
        Ok(accepted)
    }

    fn run_path(run_id: &str, suffix: Option<&str>) -> Result<String, PeerRunsHttpError> {
        if !valid_run_id(run_id) {
            return Err(PeerRunsHttpError::new("run_id is invalid"));
        }
        Ok(match suffix {
            Some(suffix) => format!("/v1/runs/{}/{suffix}", run_id.trim()),
            None => format!("/v1/runs/{}", run_id.trim()),
        })
    }

    pub async fn status(&self, run_id: &str) -> Result<Value, PeerRunsHttpError> {
        let path = Self::run_path(run_id, None)?;
        self.request("GET", &path, None, None).await
    }

    pub async fn stop(&self, run_id: &str) -> Result<Value, PeerRunsHttpError> {
        let path = Self::run_path(run_id, Some("stop"))?;
        self.request("POST", &path, Some(&json!({})), None).await
    }

    /// Resolve one exact approval for the remote run (`once` or `deny` only, exact request id).
    pub async fn approve(
        &self,
        run_id: &str,
        request_id: &str,
        choice: &str,
        execution_generation: Option<i64>,
    ) -> Result<Value, PeerRunsHttpError> {
        let request_id = request_id.trim();
        if request_id.is_empty() || request_id.len() > 256 {
            return Err(PeerRunsHttpError::new(
                "an exact approval request_id is required",
            ));
        }
        if !matches!(choice, "once" | "deny") {
            return Err(PeerRunsHttpError::new(
                "room approval choice must be once or deny",
            ));
        }
        let path = Self::run_path(run_id, Some("approval"))?;
        let mut body = json!({"choice": choice, "request_id": request_id});
        if let Some(generation) = execution_generation {
            if generation < 1 {
                return Err(PeerRunsHttpError::new(
                    "execution_generation must be a positive integer",
                ));
            }
            body["execution_generation"] = json!(generation);
        }
        match self.request("POST", &path, Some(&body), None).await {
            Ok(result) => Ok(result),
            Err(mut error)
                if error.error_code.as_deref().is_some_and(|code| {
                    matches!(
                        code,
                        "stale_generation" | "approval_not_pending" | "approval_not_active"
                    )
                }) =>
            {
                error.message = "room approval is no longer pending".to_owned();
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    /// Ask a peer whether anything runs under one task admission key, closing it when unused.
    pub async fn close_admission(
        &self,
        task_id: &str,
        execution_generation: i64,
    ) -> Result<Value, PeerRunsHttpError> {
        let task_id = valid_identifier(task_id, "task_id")?;
        if execution_generation < 1 {
            return Err(PeerRunsHttpError::new(
                "execution_generation must be a positive integer",
            ));
        }
        self.request(
            "POST",
            "/v1/room-members/runs/close",
            Some(&json!({
                "task_id": task_id,
                "execution_generation": execution_generation,
            })),
            None,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path as AxumPath, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::sync::{Arc, Mutex};

    type CapturedRequest = (String, String, String, String, Value);

    #[derive(Clone, Default)]
    struct Capture {
        requests: Arc<Mutex<Vec<CapturedRequest>>>,
        run_calls: Arc<Mutex<usize>>,
        approve_error: Arc<Mutex<bool>>,
    }

    async fn record(state: &Capture, method: &str, path: &str, headers: &HeaderMap, body: Value) {
        let auth = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let key = headers
            .get("idempotency-key")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        state
            .requests
            .lock()
            .unwrap()
            .push((method.to_owned(), path.to_owned(), auth, key, body));
    }

    async fn create_run(
        State(state): State<Capture>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        record(&state, "POST", "/v1/runs", &headers, body).await;
        let mut calls = state.run_calls.lock().unwrap();
        *calls += 1;
        if *calls == 1 {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": {"code": "overloaded", "message": "retry"}})),
            );
        }
        (
            StatusCode::ACCEPTED,
            Json(json!({"run_id": "run_peer", "status": "running", "replayed": true})),
        )
    }

    async fn status_run(
        State(state): State<Capture>,
        AxumPath(run_id): AxumPath<String>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        record(
            &state,
            "GET",
            &format!("/v1/runs/{run_id}"),
            &headers,
            Value::Null,
        )
        .await;
        (
            StatusCode::OK,
            Json(json!({"run_id": run_id, "status": "waiting_for_approval"})),
        )
    }

    async fn stop_run(
        State(state): State<Capture>,
        AxumPath(run_id): AxumPath<String>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        record(
            &state,
            "POST",
            &format!("/v1/runs/{run_id}/stop"),
            &headers,
            body,
        )
        .await;
        (
            StatusCode::OK,
            Json(json!({"run_id": run_id, "status": "stopping"})),
        )
    }

    async fn approve_run(
        State(state): State<Capture>,
        AxumPath(run_id): AxumPath<String>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        record(
            &state,
            "POST",
            &format!("/v1/runs/{run_id}/approval"),
            &headers,
            body,
        )
        .await;
        if *state.approve_error.lock().unwrap() {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": {"code": "stale_generation", "message": "stale"}})),
            );
        }
        (
            StatusCode::OK,
            Json(json!({"run_id": run_id, "resolved": 1})),
        )
    }

    async fn close_run(
        State(state): State<Capture>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        record(
            &state,
            "POST",
            "/v1/room-members/runs/close",
            &headers,
            body,
        )
        .await;
        (StatusCode::OK, Json(json!({"closed": true})))
    }

    async fn start_peer() -> (Capture, String) {
        let state = Capture {
            approve_error: Arc::new(Mutex::new(false)),
            ..Capture::default()
        };
        let app = Router::new()
            .route("/v1/runs", post(create_run))
            .route("/v1/runs/{run_id}", get(status_run))
            .route("/v1/runs/{run_id}/stop", post(stop_run))
            .route("/v1/runs/{run_id}/approval", post(approve_run))
            .route("/v1/room-members/runs/close", post(close_run))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (state, format!("http://{address}"))
    }

    #[test]
    fn validates_endpoint_and_scoped_grant() {
        assert!(PeerRunsHttpClient::new("http://peer.example.test", "grant", 5.0).is_err());
        assert!(PeerRunsHttpClient::new("http://127.0.0.1:9", "compat", 5.0).is_err());
        assert!(PeerRunsHttpClient::new("https://peer.example.test", "grant", 0.0).is_err());
        assert!(PeerRunsHttpClient::new("https://peer.example.test", "grant", 5.0).is_ok());
    }

    #[tokio::test]
    async fn dispatch_retries_ambiguous_once_and_carries_scoped_auth_and_key() {
        let (state, base) = start_peer().await;
        let client = PeerRunsHttpClient::new(&base, "grant-token", 5.0).unwrap();
        let dispatch = json!({"prompt": "hello", "task_id": "dtask:1", "execution_generation": 1});
        let accepted = client.dispatch("dtask:1", 1, &dispatch).await.unwrap();
        assert_eq!(accepted["status"], "accepted");
        assert_eq!(accepted["run_id"], "run_peer");
        assert_eq!(accepted["replayed"], true);
        let requests = state.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        for (method, path, auth, key, body) in &requests {
            assert_eq!(method, "POST");
            assert_eq!(path, "/v1/runs");
            assert_eq!(auth, "HermesRoom grant-token");
            assert_eq!(key, "room:dtask:1:1");
            assert_eq!(body["input"], "hello");
            assert_eq!(body["hosted_room_dispatch"], dispatch);
        }
        let status = client.status("run_peer").await.unwrap();
        assert_eq!(status["status"], "waiting_for_approval");
        let stopped = client.stop("run_peer").await.unwrap();
        assert_eq!(stopped["status"], "stopping");
        let approved = client
            .approve("run_peer", "req-1", "once", Some(2))
            .await
            .unwrap();
        assert_eq!(approved["resolved"], 1);
        let closed = client.close_admission("dtask:1", 1).await.unwrap();
        assert_eq!(closed["closed"], true);
        let requests = state.requests.lock().unwrap().clone();
        let approve = requests
            .iter()
            .find(|request| request.1.ends_with("/approval"))
            .unwrap();
        assert_eq!(approve.4["choice"], "once");
        assert_eq!(approve.4["request_id"], "req-1");
        assert_eq!(approve.4["execution_generation"], 2);
        assert_eq!(approve.2, "HermesRoom grant-token");
        *state.approve_error.lock().unwrap() = true;
        let err = client
            .approve("run_peer", "req-1", "deny", None)
            .await
            .unwrap_err();
        assert_eq!(err.message, "room approval is no longer pending");
        assert_eq!(err.error_code.as_deref(), Some("stale_generation"));
        assert_eq!(err.status_code, Some(409));
    }

    #[tokio::test]
    async fn room_grant_and_validation_errors_fail_closed() {
        let client = PeerRunsHttpClient::new("http://127.0.0.1:9", "grant", 10.0).unwrap();
        let err = client.status("bad/run").await.unwrap_err();
        assert!(err.message.contains("run_id"));
        let err = client
            .approve("run_peer", "req-1", "session", None)
            .await
            .unwrap_err();
        assert!(err.message.contains("once or deny"));
        let err = client
            .dispatch("dtask:1", 1, &json!({"prompt": "hello"}))
            .await
            .unwrap_err();
        assert!(err.retryable);
        assert!(err.not_admitted);
        assert!(!err.ambiguous);
        assert_eq!(
            classify_http_error(
                403,
                "POST",
                "/v1/runs",
                r#"{"error":{"code":"invalid_room_grant"}}"#,
            )
            .message,
            "peer room authorization needs renewal"
        );
        let drift = classify_http_error(
            403,
            "POST",
            "/v1/runs",
            r#"{"error":{"code":"invalid_room_dispatch","message":"execution policy changed"}}"#,
        );
        assert_eq!(
            drift.error_code.as_deref(),
            Some("room_execution_policy_changed")
        );
        assert!(drift.not_admitted);
        let conflict = classify_http_error(409, "POST", "/v1/runs", "{}");
        assert!(conflict.ambiguous && !conflict.not_admitted);
        let bad_request = classify_http_error(
            400,
            "POST",
            "/v1/runs",
            r#"{"error":{"code":"invalid_room_dispatch"}}"#,
        );
        assert!(bad_request.not_admitted && !bad_request.ambiguous);
    }
}

//! Production one-shot auxiliary task calls (`auxiliary.<task>` → `call_llm(task=...)`).
//!
//! Goal judging, `/loop --until` and `/goal draft` share this client. It resolves the task's
//! `provider/model/base_url/api_key/key_env/api_mode` route through [`crate::auxiliary`] (named
//! custom providers with `key_cmd`/TLS/affinity, OAuth providers, builtin credential pools and
//! environment credentials), falls back to the profile's main route with a task model override,
//! applies `extra_body`/`reasoning_effort`, and bounds the call with `auxiliary.<task>.timeout`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_config::auxiliary_config::task_settings_for_profile;
use hermes_config::credentials;
use hermes_config::model::{AuxiliaryRoute, ModelConfig};
use hermes_config::profile_config::read_config;
use hermes_config::secret_refs::aux_api_key_env;
use hermes_contracts::Message;
use hermes_runtime::goal::{AsyncGoalJudge, JudgeError};

use crate::auxiliary;
use crate::model::ChatModel;

const DEFAULT_AUX_TIMEOUT_SECONDS: f64 = 30.0;

/// A profile-scoped auxiliary task caller. Reading config per call keeps a `/model` or config edit
/// effective without rebuilding callers.
#[derive(Clone, Debug)]
pub struct AuxiliaryTaskClient {
    profile_root: PathBuf,
    session_id: Option<String>,
    task: String,
}

impl AuxiliaryTaskClient {
    pub fn new(profile_root: impl Into<PathBuf>, session_id: Option<String>, task: &str) -> Self {
        Self {
            profile_root: profile_root.into(),
            session_id,
            task: task.to_owned(),
        }
    }

    pub fn task(&self) -> &str {
        &self.task
    }

    pub fn profile_root(&self) -> &Path {
        &self.profile_root
    }

    pub fn with_task(&self, task: &str) -> Self {
        Self {
            task: task.to_owned(),
            ..self.clone()
        }
    }

    /// Send one system/user prompt pair and return the visible reply text.
    pub async fn complete(
        &self,
        system_prompt: Option<&str>,
        user_prompt: &str,
    ) -> Result<String, String> {
        let raw = read_config(&self.profile_root).map_err(|error| error.to_string())?;
        let config = ModelConfig::parse_for_profile(&self.profile_root, &raw)
            .map_err(|error| error.to_string())?;
        let settings = task_settings_for_profile(&self.profile_root, &raw, &self.task)?;
        let timeout = Duration::from_secs_f64(
            settings
                .timeout_seconds
                .unwrap_or(DEFAULT_AUX_TIMEOUT_SECONDS)
                .max(0.001),
        );
        let mut model = self.build_model(&config, &settings, system_prompt.map(str::to_owned))?;
        if let Some(extra_body) = settings.extra_body.clone() {
            model = model.with_extra_body(Some(extra_body));
        }
        if let Some(reasoning) = settings.reasoning_effort.clone() {
            model.set_reasoning(Some(reasoning));
        }
        let messages = [Message::User {
            content: user_prompt.to_owned(),
        }];
        match tokio::time::timeout(
            timeout,
            hermes_runtime::complete_text(&mut model, &messages),
        )
        .await
        {
            Err(_) => Err(format!(
                "auxiliary {} call timed out after {:.1}s",
                self.task,
                timeout.as_secs_f64()
            )),
            Ok(Err(error)) => Err(error.to_string()),
            Ok(Ok((text, _usage))) => Ok(text),
        }
    }

    fn build_model(
        &self,
        config: &ModelConfig,
        settings: &hermes_config::auxiliary_config::AuxiliaryTaskSettings,
        system_prompt: Option<String>,
    ) -> Result<ChatModel, String> {
        let main_model = config.model.clone().unwrap_or_default();
        let main_reasoning = config.reasoning_for_model(&main_model);
        let task_key = credentials::secret(&aux_api_key_env(&self.task));
        if let Some(route) = settings.route.clone() {
            let mut route: AuxiliaryRoute = route;
            if route.model.is_none() {
                route.model = settings.model.clone();
            }
            if route.api_key.is_none() {
                route.api_key = task_key;
            }
            if let Some((mut model, _label)) = auxiliary::resolve_for_native(
                &self.profile_root,
                self.session_id.as_deref(),
                &route,
                &main_model,
                &config.custom_providers,
                Vec::new(),
                system_prompt,
                &config.native,
            ) {
                if settings.reasoning_effort.is_none() {
                    model.set_reasoning(main_reasoning);
                }
                return Ok(model);
            }
            return Err(format!(
                "auxiliary {} route provider={:?} model={:?} could not be resolved (check config.yaml)",
                self.task, route.provider, route.model
            ));
        }

        let provider = config
            .provider
            .clone()
            .map(|provider| provider.trim().to_owned())
            .filter(|provider| !provider.is_empty() && !provider.eq_ignore_ascii_case("auto"));
        let route = AuxiliaryRoute {
            provider,
            model: settings
                .model
                .clone()
                .or_else(|| config.model.clone())
                .filter(|model| !model.trim().is_empty()),
            base_url: config.base_url.clone(),
            api_mode: config.api_mode.clone(),
            api_key: task_key.or_else(|| config.native.api_key.clone()),
            key_env: config.native.key_env.clone(),
            region: config.native.region.clone(),
            deployment: config.native.deployment.clone(),
            api_version: config.native.api_version.clone(),
            auth_mode: config.native.auth_mode.clone(),
            credentials: config.native.credentials.clone(),
            profile: config.native.profile.clone(),
            project_id: config.native.project_id.clone(),
            entra_scope: config.native.entra_scope.clone(),
        };
        let Some((mut model, _label)) = auxiliary::resolve_for_native(
            &self.profile_root,
            self.session_id.as_deref(),
            &route,
            &main_model,
            &config.custom_providers,
            Vec::new(),
            system_prompt,
            &config.native,
        ) else {
            return Err(format!(
                "auxiliary {} unavailable: no provider/key configured in the selected profile",
                self.task
            ));
        };
        if settings.reasoning_effort.is_none() {
            model.set_reasoning(main_reasoning);
        }
        Ok(model)
    }
}

#[async_trait::async_trait]
impl AsyncGoalJudge for AuxiliaryTaskClient {
    async fn judge_prompt(
        &self,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<String, JudgeError> {
        self.complete(Some(system_prompt), user_prompt)
            .await
            .map_err(JudgeError::transport)
    }
}

/// Convenience entry point for one one-shot auxiliary call under `task`.
pub async fn call_task_text(
    profile_root: &Path,
    session_id: Option<&str>,
    task: &str,
    system_prompt: Option<&str>,
    user_prompt: &str,
) -> Result<String, String> {
    AuxiliaryTaskClient::new(
        profile_root.to_path_buf(),
        session_id.map(str::to_owned),
        task,
    )
    .complete(system_prompt, user_prompt)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::{Value, json};

    type CapturedRequests = Arc<Mutex<Vec<(Option<String>, Value)>>>;

    #[derive(Clone)]
    struct Capture {
        requests: CapturedRequests,
    }

    async fn respond(
        State(capture): State<Capture>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let auth = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        capture.requests.lock().unwrap().push((auth, body));
        Json(json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"role": "assistant", "content": "done"}
            }]
        }))
    }

    async fn serve() -> (String, Capture) {
        let capture = Capture {
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let app = Router::new()
            .route("/v1/chat/completions", post(respond))
            .with_state(capture.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}/v1"), capture)
    }

    #[tokio::test]
    async fn named_custom_task_route_uses_key_cmd_and_extra_body() {
        let (base_url, capture) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "providers:\n  judge_proxy:\n    api: {base_url}\n    key_cmd: echo minted-judge-token\nauxiliary:\n  goal_judge:\n    provider: judge_proxy\n    model: judge-model\n    timeout: 10\n    extra_body: {{temperature: 0}}\n"
            ),
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(dir.path(), Some("sess-1".into()), "goal_judge");
        let reply = client
            .complete(Some("judge system"), "judge user prompt")
            .await
            .unwrap();
        assert_eq!(reply, "done");
        let requests = capture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let (auth, body) = &requests[0];
        assert_eq!(auth.as_deref(), Some("Bearer minted-judge-token"));
        assert_eq!(body["model"], "judge-model");
        assert_eq!(body["temperature"], 0);
        assert!(body["messages"].to_string().contains("judge system"));
        assert!(body["messages"].to_string().contains("judge user prompt"));
    }

    #[tokio::test]
    async fn builtin_task_route_leases_pooled_credential_and_base_url() {
        let (base_url, capture) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            crate::pool::auth_path(dir.path()),
            json!({"credential_pool": {"openrouter": [{
                "id": "k1",
                "label": "primary",
                "auth_type": "api_key",
                "priority": 0,
                "source": "manual",
                "access_token": "sk-pooled-judge",
                "base_url": base_url,
            }]}})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "auxiliary:\n  goal_judge:\n    provider: openrouter\n    model: judge-model\n    timeout: 10\n",
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(dir.path(), None, "goal_judge");
        let reply = client.complete(None, "judge prompt").await.unwrap();
        assert_eq!(reply, "done");
        let requests = capture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0.as_deref(), Some("Bearer sk-pooled-judge"));
        assert_eq!(requests[0].1["model"], "judge-model");
    }

    #[tokio::test]
    async fn auto_task_route_falls_back_to_main_route_with_model_override() {
        let (base_url, capture) = serve().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            format!(
                "model:\n  provider: custom\n  base_url: {base_url}\n  default: main-model\nauxiliary:\n  goal_judge:\n    provider: auto\n    model: cheap-judge\n    timeout: 10\n"
            ),
        )
        .unwrap();
        let client = AuxiliaryTaskClient::new(dir.path(), None, "goal_judge");
        let reply = client.complete(Some("system"), "user").await.unwrap();
        assert_eq!(reply, "done");
        let requests = capture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1["model"], "cheap-judge");
    }
}

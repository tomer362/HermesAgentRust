//! Slack delivery-depth helpers: status-bubble editing (`send_or_update_status`, issue #30045)
//! and native task-card progress streams (`chat.startStream`/`chat.appendStream`/`chat.stopStream`
//! with `plan_update`/`task_update` chunks), ported from upstream `SlackAdapter`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::SlackPlatform;
use crate::platform::{Platform, SendErrorKind, SendResult};

const STATUS_MESSAGE_IDS_MAX: usize = 100;
const NATIVE_TASK_CARD_TITLE: &str = "Hermes is working";
const TASK_TITLE_LIMIT: usize = 256;

#[derive(Default)]
pub(super) struct NativeTaskCardState {
    pub stream_ts: String,
    pub stopped: bool,
}

pub(super) struct NativeTaskCardStream {
    pub lock: tokio::sync::Mutex<NativeTaskCardState>,
}

impl Default for NativeTaskCardStream {
    fn default() -> Self {
        Self {
            lock: tokio::sync::Mutex::new(NativeTaskCardState::default()),
        }
    }
}

fn first_truthy(metadata: Option<&Value>, keys: &[&str]) -> Option<String> {
    let metadata = metadata?;
    for key in keys {
        if let Some(value) = metadata.get(*key) {
            match value {
                Value::String(text) if !text.trim().is_empty() => {
                    return Some(text.trim().to_owned());
                }
                Value::Number(number) => return Some(number.to_string()),
                _ => {}
            }
        }
    }
    None
}

fn task_update_chunk(task: &Value) -> Value {
    let status = task
        .get("status")
        .and_then(Value::as_str)
        .filter(|status| matches!(*status, "in_progress" | "complete" | "error"))
        .unwrap_or("in_progress");
    let task_id = task
        .get("id")
        .or_else(|| task.get("task_id"))
        .map(|value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "task".to_owned());
    let title = task
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or(&task_id);
    json!({
        "type": "task_update",
        "id": task_id,
        "title": title.chars().take(TASK_TITLE_LIMIT).collect::<String>(),
        "status": status,
    })
}

fn is_stream_expired(error: &super::ApiError) -> bool {
    error.code.as_deref() == Some("message_not_in_streaming_state")
}

impl SlackPlatform {
    /// Whether Slack-native task-card progress is explicitly enabled
    /// (`native_task_cards` / `nativeTaskCards`, also under `streaming.progress`).
    pub fn native_task_cards_enabled(&self) -> bool {
        fn truthy(value: &Value) -> bool {
            match value {
                Value::Bool(flag) => *flag,
                Value::String(text) => matches!(
                    text.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                ),
                Value::Number(number) => number.as_f64() == Some(1.0),
                _ => false,
            }
        }
        let scoped = |scope: &Value| -> Option<bool> {
            let object = scope.as_object()?;
            object
                .get("native_task_cards")
                .or_else(|| object.get("nativeTaskCards"))
                .map(truthy)
        };
        if let Some(flag) = scoped(&Value::Object(self.extra.clone().into_iter().collect())) {
            return flag;
        }
        self.extra
            .get("streaming")
            .and_then(|streaming| streaming.get("progress"))
            .and_then(scoped)
            .unwrap_or(false)
    }

    fn native_task_card_key(
        &self,
        chat_id: &str,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> Option<(String, String, String)> {
        let thread_ts = Self::resolve_thread_ts(reply_to, metadata)?;
        if thread_ts.is_empty() {
            return None;
        }
        Some((
            self.metadata_team_id(metadata),
            chat_id.to_owned(),
            thread_ts,
        ))
    }

    /// Placement eligibility for native task progress, independent of stream state.
    pub fn native_task_card_destination_supported(
        &self,
        chat_id: &str,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> bool {
        self.native_task_card_key(chat_id, reply_to, metadata)
            .is_some()
    }

    async fn start_native_task_card_stream(
        &self,
        stream: &NativeTaskCardState,
        chat_id: &str,
        thread_ts: &str,
        metadata: Option<&Value>,
    ) -> Result<String, super::ApiError> {
        let _ = stream;
        let mut body = json!({
            "channel": chat_id,
            "thread_ts": thread_ts,
            "task_display_mode": "plan",
        });
        if let Some(team) =
            first_truthy(metadata, &["recipient_team_id", "team_id", "slack_team_id"])
        {
            body["recipient_team_id"] = json!(team);
        }
        if let Some(user) = first_truthy(metadata, &["recipient_user_id", "user_id"]) {
            body["recipient_user_id"] = json!(user);
        }
        let response = self
            .call_api(
                "chat.startStream",
                &self.bot_token,
                &body,
                Duration::from_secs(30),
            )
            .await?;
        let ts = response
            .get("ts")
            .or_else(|| response.get("message_ts"))
            .and_then(|value| match value {
                Value::String(text) if !text.is_empty() => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .filter(|value| !value.is_empty())
            .ok_or_else(|| super::ApiError {
                status: None,
                code: Some("no_stream_ts".to_owned()),
                description: "Slack startStream returned no stream timestamp".to_owned(),
                retry_after: None,
            })?;
        self.register_bot_message_ts(&self.metadata_team_id(metadata), &ts);
        Ok(ts)
    }

    async fn append_native_task_card(
        &self,
        chat_id: &str,
        stream_ts: &str,
        chunks: &[Value],
    ) -> Result<Value, super::ApiError> {
        self.call_api(
            "chat.appendStream",
            &self.bot_token,
            &json!({"channel": chat_id, "ts": stream_ts, "chunks": chunks}),
            Duration::from_secs(30),
        )
        .await
    }

    /// Start or update a Slack-native plan/task progress stream in a thread.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_native_task_card_progress(
        &self,
        chat_id: &str,
        tasks: &[Value],
        title: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
        _fallback_text: Option<&str>,
    ) -> SendResult {
        let title = title
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or(NATIVE_TASK_CARD_TITLE);
        if tasks.is_empty() {
            return SendResult::failed("No tasks", SendErrorKind::BadFormat);
        }
        let Some(key) = self.native_task_card_key(chat_id, reply_to, metadata) else {
            return SendResult::failed("No Slack thread target", SendErrorKind::BadFormat);
        };
        let stream = {
            let mut streams = self
                .native_task_card_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            streams
                .entry(key.clone())
                .or_insert_with(|| Arc::new(NativeTaskCardStream::default()))
                .clone()
        };
        let mut state = stream.lock.lock().await;
        if state.stopped {
            return SendResult::failed("Progress stream already stopped", SendErrorKind::Unknown);
        }
        if state.stream_ts.is_empty() {
            match self
                .start_native_task_card_stream(&state, chat_id, &key.2, metadata)
                .await
            {
                Ok(ts) => state.stream_ts = ts,
                Err(error) => {
                    return SendResult {
                        success: false,
                        error: Some(error.to_string()),
                        error_kind: Some(error.kind()),
                        retryable: true,
                        ..SendResult::default()
                    };
                }
            }
        }
        let mut chunks = vec![json!({
            "type": "plan_update",
            "title": title.chars().take(TASK_TITLE_LIMIT).collect::<String>(),
        })];
        chunks.extend(tasks.iter().map(task_update_chunk));
        let mut stream_ts = state.stream_ts.clone();
        if let Err(error) = self
            .append_native_task_card(chat_id, &stream_ts, &chunks)
            .await
        {
            if !is_stream_expired(&error) {
                return SendResult {
                    success: false,
                    error: Some(error.to_string()),
                    error_kind: Some(error.kind()),
                    retryable: true,
                    ..SendResult::default()
                };
            }
            // Slack seals a native stream server-side after a few minutes. Reopen one fresh card
            // in the same thread once; the full visible projection rides this update.
            state.stream_ts.clear();
            match self
                .start_native_task_card_stream(&state, chat_id, &key.2, metadata)
                .await
            {
                Ok(ts) => {
                    state.stream_ts = ts.clone();
                    stream_ts = ts;
                }
                Err(start_error) => {
                    return SendResult {
                        success: false,
                        error: Some(start_error.to_string()),
                        error_kind: Some(start_error.kind()),
                        retryable: true,
                        ..SendResult::default()
                    };
                }
            }
            if let Err(retry_error) = self
                .append_native_task_card(chat_id, &stream_ts, &chunks)
                .await
            {
                return SendResult {
                    success: false,
                    error: Some(retry_error.to_string()),
                    error_kind: Some(retry_error.kind()),
                    retryable: true,
                    ..SendResult::default()
                };
            }
        }
        SendResult::ok(Some(stream_ts))
    }

    async fn stop_native_task_card_stream(
        &self,
        key: &(String, String, String),
        stream: &Arc<NativeTaskCardStream>,
    ) {
        let mut state = stream.lock.lock().await;
        if state.stopped {
            return;
        }
        state.stopped = true;
        let ts = state.stream_ts.clone();
        if !ts.is_empty() {
            let _ = self
                .call_api(
                    "chat.stopStream",
                    &self.bot_token,
                    &json!({"channel": key.1, "ts": ts}),
                    Duration::from_secs(30),
                )
                .await;
        }
        drop(state);
        let mut streams = self
            .native_task_card_streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if streams
            .get(key)
            .is_some_and(|existing| Arc::ptr_eq(existing, stream))
        {
            streams.remove(key);
        }
    }

    /// Finalize an active Slack-native progress stream exactly once.
    pub async fn stop_native_task_card_progress(
        &self,
        chat_id: &str,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) {
        let Some(key) = self.native_task_card_key(chat_id, reply_to, metadata) else {
            return;
        };
        let stream = self
            .native_task_card_streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned();
        if let Some(stream) = stream {
            self.stop_native_task_card_stream(&key, &stream).await;
        }
    }

    pub(super) async fn stop_all_native_task_cards(&self) {
        let streams: Vec<_> = self
            .native_task_card_streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(key, stream)| (key.clone(), stream.clone()))
            .collect();
        for (key, stream) in streams {
            self.stop_native_task_card_stream(&key, &stream).await;
        }
    }

    /// Send a status message or edit the previous one with the same `(channel, thread, status_key)`
    /// so progress callbacks edit one bubble. If the edit fails the cached ts is dropped and a
    /// fresh message is sent.
    pub async fn send_or_update_status(
        &self,
        chat_id: &str,
        status_key: &str,
        content: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let team_id = self.metadata_team_id_for_chat(metadata, chat_id);
        let thread_ts = Self::resolve_thread_ts(None, metadata).unwrap_or_default();
        let key = format!("{team_id}:{chat_id}:{thread_ts}:{status_key}");
        let cached_id = self
            .status_message_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned();
        if let Some(cached_id) = cached_id {
            let result = self
                .edit_message_inner(chat_id, &cached_id, content, false, metadata)
                .await;
            if result.success {
                if let Some(new_id) = result.message_id.as_deref() {
                    let mut ids = self
                        .status_message_ids
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if ids.get(&key).map(String::as_str) == Some(cached_id.as_str()) {
                        ids.insert(key.clone(), new_id.to_owned());
                    }
                }
                return result;
            }
            self.status_message_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key);
        }
        let result = SlackPlatform::send(self, chat_id, content, None, metadata).await;
        if result.success
            && let Some(message_id) = result.message_id.as_deref()
        {
            let mut ids = self
                .status_message_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ids.len() >= STATUS_MESSAGE_IDS_MAX && !ids.contains_key(&key) {
                ids.clear();
            }
            ids.insert(key, message_id.to_owned());
        }
        result
    }
}

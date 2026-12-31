//! Discord flat single-select choice picker (`/reasoning`, `/fast`), ported from upstream
//! `ChoicePickerView` and `send_choice_picker`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Value, json};

use super::DiscordPlatform;
use crate::platform::{SendErrorKind, SendResult};

pub const CHOICE_PICKER_SELECT: &str = "hermes_choice_select";
const CHOICE_PICKER_STATE_MAX: usize = 100;
const SELECT_FIELD_LIMIT: usize = 100;
const SELECT_MAX_OPTIONS: usize = 25;
const EXPIRED_NOTICE: &str = "⏱ Selection expired — no change made.";
const DEFAULT_TITLE: &str = "Choose an option";

/// Future returned by a choice selection callback.
pub type ChoiceSelectedFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
/// Callback invoked when a user picks a choice (`chat_id`, `value`).
pub type ChoiceSelectedCallback = Arc<dyn Fn(String, String) -> ChoiceSelectedFuture + Send + Sync>;

#[derive(Clone)]
pub(super) struct ChoicePickerState {
    pub choices: Vec<Value>,
    pub session_key: String,
    pub chat_id: String,
    pub on_choice_selected: Option<ChoiceSelectedCallback>,
    pub requester_id: Option<String>,
}

pub(super) fn is_choice_picker_component(custom_id: &str) -> bool {
    custom_id == CHOICE_PICKER_SELECT
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    if limit == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn choice_value(choice: &Value) -> String {
    choice
        .get("value")
        .map(|value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default()
}

fn choice_label(choice: &Value) -> String {
    choice
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| choice_value(choice))
}

fn picker_content(title: &str) -> String {
    let title = title.trim();
    let mut lines = title.lines();
    let first = lines
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .unwrap_or(DEFAULT_TITLE);
    let rest: Vec<&str> = lines.collect();
    let mut content = format!("⚙ **{}**", truncate_chars(first, 256));
    if !rest.is_empty() {
        let body = rest.join("\n").trim().to_owned();
        if !body.is_empty() {
            content.push('\n');
            content.push_str(&truncate_chars(&body, 2000));
        }
    }
    truncate_chars(&content, 2000)
}

fn choice_components(choices: &[Value]) -> Vec<Value> {
    let options: Vec<Value> = choices
        .iter()
        .take(SELECT_MAX_OPTIONS)
        .map(|choice| {
            let mut option = json!({
                "label": truncate_chars(&choice_label(choice), SELECT_FIELD_LIMIT),
                "value": truncate_chars(&choice_value(choice), SELECT_FIELD_LIMIT),
            });
            if choice
                .get("is_current")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                option["description"] = json!("Current");
            }
            option
        })
        .collect();
    vec![json!({
        "type": 1,
        "components": [{
            "type": 3,
            "custom_id": CHOICE_PICKER_SELECT,
            "placeholder": truncate_chars("Choose an option...", 150),
            "min_values": 1,
            "max_values": 1,
            "options": options,
        }],
    })]
}

fn update_callback_body(content: &str, components: Vec<Value>) -> Value {
    json!({
        "type": 7,
        "data": {
            "content": truncate_chars(content, 2000),
            "components": components,
            "allowed_mentions": {"parse": [], "replied_user": false},
        },
    })
}

impl DiscordPlatform {
    async fn update_choice_callback(
        &self,
        id: &str,
        token: &str,
        content: &str,
        components: Vec<Value>,
    ) {
        let body = update_callback_body(content, components);
        if let Err(error) = self.interaction_callback(id, token, &body).await {
            eprintln!(
                "[discord] choice picker interaction update failed: {}",
                super::redact(&error.to_string(), self.token())
            );
        }
    }

    async fn reply_choice_ephemeral(&self, id: &str, token: &str, content: &str) {
        let _ = self
            .interaction_callback(
                id,
                token,
                &json!({
                    "type": 4,
                    "data": {"content": content, "flags": 64},
                }),
            )
            .await;
    }

    /// Send a flat single-select Discord choice picker.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_choice_picker(
        &self,
        chat_id: &str,
        title: &str,
        choices: &[Value],
        session_key: &str,
        on_choice_selected: Option<ChoiceSelectedCallback>,
        metadata: Option<&Value>,
    ) -> SendResult {
        let valid: Vec<Value> = choices
            .iter()
            .filter(|choice| !choice_value(choice).is_empty())
            .take(SELECT_MAX_OPTIONS)
            .cloned()
            .collect();
        if valid.is_empty() {
            return SendResult::failed("No choices", SendErrorKind::BadFormat);
        }
        let target = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|value| super::id_text(Some(value)))
            .unwrap_or_else(|| chat_id.to_owned());
        let body = json!({
            "content": picker_content(title),
            "components": choice_components(&valid),
            "allowed_mentions": {"parse": [], "replied_user": false},
        });
        match self.send_body(&target, &body).await {
            Ok(payload) => {
                let Some(message_id) = super::id_text(payload.get("id")) else {
                    return SendResult::failed(
                        "Discord message response missing id",
                        SendErrorKind::Unknown,
                    );
                };
                let state = ChoicePickerState {
                    choices: valid,
                    session_key: session_key.to_owned(),
                    chat_id: target,
                    on_choice_selected,
                    requester_id: metadata
                        .and_then(|metadata| {
                            metadata
                                .get("requester_user_id")
                                .or_else(|| metadata.get("requester_id"))
                                .or_else(|| metadata.get("user_id"))
                                .or_else(|| metadata.get("author_id"))
                        })
                        .and_then(Value::as_str)
                        .filter(|id| !id.trim().is_empty())
                        .map(str::to_owned),
                };
                let mut states = self
                    .choice_picker_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if states.len() >= CHOICE_PICKER_STATE_MAX
                    && !states.contains_key(&message_id)
                    && let Some(oldest) = states.keys().next().cloned()
                {
                    states.remove(&oldest);
                }
                states.insert(message_id.clone(), state);
                SendResult::ok(Some(message_id))
            }
            Err(error) => {
                eprintln!(
                    "[discord] send_choice_picker failed: {}",
                    super::redact(&error.to_string(), self.token())
                );
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    /// Handle a choice picker select interaction.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_choice_picker_component(
        &self,
        payload: &Value,
        id: &str,
        token: &str,
        custom_id: &str,
        user_id: &str,
        user_name: &str,
    ) -> Option<Value> {
        let message_id = payload
            .get("message")
            .and_then(|message| message.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let channel_id = super::interaction_channel_id(payload).unwrap_or_default();
        let Some(state) = self
            .choice_picker_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&message_id)
            .cloned()
        else {
            self.update_choice_callback(id, token, EXPIRED_NOTICE, Vec::new())
                .await;
            return None;
        };
        if let Some(requester) = state.requester_id.as_deref()
            && requester != user_id
        {
            self.reply_choice_ephemeral(
                id,
                token,
                &format!("Only <@{requester}> can answer this choice picker."),
            )
            .await;
            return None;
        }
        let selected = payload
            .pointer("/data/values/0")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let matched = state
            .choices
            .iter()
            .find(|choice| choice_value(choice) == selected)
            .or_else(|| {
                state.choices.iter().find(|choice| {
                    truncate_chars(&choice_value(choice), SELECT_FIELD_LIMIT) == selected
                })
            })
            .map(choice_value);
        let Some(value) = matched else {
            self.choice_picker_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&message_id);
            self.update_choice_callback(id, token, EXPIRED_NOTICE, Vec::new())
                .await;
            return None;
        };
        let Some(callback) = state.on_choice_selected.clone() else {
            self.choice_picker_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&message_id);
            self.update_choice_callback(
                id,
                token,
                "Error applying selection: no selector configured",
                Vec::new(),
            )
            .await;
            return None;
        };
        self.choice_picker_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&message_id);
        let outcome = callback(state.chat_id.clone(), value.clone()).await;
        let (success, result_text) = match outcome {
            Ok(confirmation) if !confirmation.starts_with("Error:") => (true, confirmation),
            Ok(error) => (false, error),
            Err(error) => (false, format!("Error applying selection: {error}")),
        };
        self.update_choice_callback(id, token, &result_text, Vec::new())
            .await;
        let decision = json!({
            "kind": "choice_picker",
            "custom_id": custom_id,
            "value": value,
            "session_key": state.session_key,
            "user_id": user_id,
            "user_name": user_name,
            "channel_id": if channel_id.is_empty() { state.chat_id.clone() } else { channel_id },
            "message_id": message_id,
            "success": success,
            "confirmation": result_text,
            "authorized": true,
        });
        self.record_interaction_decision(decision.clone());
        Some(decision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choice_components_render_options_cap_and_current_marker() {
        let choices: Vec<Value> = (0..30)
            .map(|index| json!({"value": format!("v{index}"), "label": format!("L{index}")}))
            .collect();
        let components = choice_components(&choices);
        let select = &components[0]["components"][0];
        assert_eq!(select["custom_id"], CHOICE_PICKER_SELECT);
        assert_eq!(
            select["options"].as_array().unwrap().len(),
            SELECT_MAX_OPTIONS
        );
        assert_eq!(select["options"][0]["value"], "v0");
        assert!(select["options"][0].get("description").is_none());
        let marked = choice_components(&[json!({"value": "x", "label": "X", "is_current": true})]);
        assert_eq!(
            marked[0]["components"][0]["options"][0]["description"],
            "Current"
        );
        assert!(is_choice_picker_component(CHOICE_PICKER_SELECT));
        assert!(!is_choice_picker_component("model_provider_select"));
    }

    #[test]
    fn picker_content_keeps_title_and_body_within_cap() {
        let content = picker_content("Reasoning\nChoose an effort");
        assert!(content.contains("Reasoning"));
        assert!(content.contains("Choose an effort"));
        let huge = picker_content(&"x".repeat(3000));
        assert!(huge.chars().count() <= 2000);
    }
}

//! Discord two-step select-menu model picker.
//!
//! Ports `send_model_picker` and `ModelPickerView` from upstream
//! `plugins/platforms/discord/adapter.py`: provider dropdown -> partitioned model dropdowns
//! (up to 3 selects of 25 models), Back/Cancel buttons, bounded per-message state and visible
//! expiry when controls outlive the picker state.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Value, json};

use super::DiscordPlatform;
use crate::platform::{SendErrorKind, SendResult};

pub const MODEL_PICKER_PROVIDER_SELECT: &str = "model_provider_select";
pub const MODEL_PICKER_MODEL_SELECT_PREFIX: &str = "model_model_select_";
pub const MODEL_PICKER_BACK_BUTTON: &str = "model_back";
pub const MODEL_PICKER_CANCEL_BUTTON: &str = "model_cancel";
pub const MODEL_PICKER_CANCEL_BUTTON_MODEL: &str = "model_cancel2";
pub const MODEL_PICKER_EXPENSIVE_CONFIRM: &str = "model_expensive_confirm";
pub const MODEL_PICKER_EXPENSIVE_CANCEL: &str = "model_expensive_cancel";

const SELECT_FIELD_LIMIT: usize = 100;
const SELECT_PLACEHOLDER_LIMIT: usize = 150;
const SELECT_MAX_OPTIONS: usize = 25;
const MODEL_SELECT_ROWS: usize = 3;
const MODEL_SELECT_CAPACITY: usize = SELECT_MAX_OPTIONS * MODEL_SELECT_ROWS;
const MODEL_PICKER_STATE_MAX: usize = 100;

const EXPIRED_NOTICE: &str = "This model picker has expired. Run `/model` again to open a new one.";
const CANCELLED_NOTICE: &str = "Model selection cancelled.";

/// Future returned by a model selection callback.
pub type ModelSelectedFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
/// Callback invoked when the user picks a model (`chat_id`, `model_id`, `provider_slug`).
pub type ModelSelectedCallback =
    Arc<dyn Fn(String, String, String) -> ModelSelectedFuture + Send + Sync>;

/// Selection warning returned by a host-provided guard (expensive model, data policy, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelWarning {
    pub title: String,
    pub message: String,
}

/// Warning guard callback: `(provider_slug, model_id)` -> optional confirmation warning.
pub type ModelWarningCallback = Arc<
    dyn Fn(String, String) -> Pin<Box<dyn Future<Output = Option<ModelWarning>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub(super) struct ModelPickerState {
    pub providers: Vec<Value>,
    pub session_key: String,
    pub chat_id: String,
    pub current_model: String,
    pub current_provider: String,
    pub on_model_selected: Option<ModelSelectedCallback>,
    pub requester_id: Option<String>,
    pub stage: String,
    pub selected_provider_slug: String,
    pub pending_expensive_model: String,
}

pub(super) fn is_model_picker_component(custom_id: &str) -> bool {
    custom_id == MODEL_PICKER_PROVIDER_SELECT
        || custom_id.starts_with(MODEL_PICKER_MODEL_SELECT_PREFIX)
        || matches!(
            custom_id,
            MODEL_PICKER_BACK_BUTTON
                | MODEL_PICKER_CANCEL_BUTTON
                | MODEL_PICKER_CANCEL_BUTTON_MODEL
                | MODEL_PICKER_EXPENSIVE_CONFIRM
                | MODEL_PICKER_EXPENSIVE_CANCEL
        )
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

fn provider_slug(provider: &Value) -> String {
    provider
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned()
}

fn provider_name(provider: &Value) -> String {
    provider
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let slug = provider_slug(provider);
            if slug.is_empty() {
                "provider".to_owned()
            } else {
                slug
            }
        })
}

fn provider_models(provider: &Value) -> Vec<String> {
    provider
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
        .collect()
}

fn provider_option_description(provider: &Value) -> Option<Value> {
    provider
        .get("is_current")
        .and_then(Value::as_bool)
        .filter(|current| *current)
        .map(|_| json!("Current"))
}

fn provider_components(providers: &[Value]) -> Vec<Value> {
    let options: Vec<Value> = providers
        .iter()
        .filter(|provider| !provider_slug(provider).is_empty())
        .take(SELECT_MAX_OPTIONS)
        .map(|provider| {
            let count = provider
                .get("total_models")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| provider_models(provider).len() as u64);
            let label = truncate_chars(
                &format!("{} ({count} models)", provider_name(provider)),
                SELECT_FIELD_LIMIT,
            );
            let mut option = json!({
                "label": label,
                "value": truncate_chars(&provider_slug(provider), SELECT_FIELD_LIMIT),
            });
            if let Some(description) = provider_option_description(provider) {
                option["description"] = description;
            }
            option
        })
        .collect();
    vec![
        json!({
            "type": 1,
            "components": [{
                "type": 3,
                "custom_id": MODEL_PICKER_PROVIDER_SELECT,
                "placeholder": truncate_chars("Choose a model provider...", SELECT_PLACEHOLDER_LIMIT),
                "min_values": 1,
                "max_values": 1,
                "options": options,
            }],
        }),
        json!({
            "type": 1,
            "components": [{
                "type": 2,
                "style": 4,
                "label": "Cancel",
                "custom_id": MODEL_PICKER_CANCEL_BUTTON,
            }],
        }),
    ]
}

fn model_label_suffix(provider: &Value, model_id: &str) -> Option<String> {
    let labels = provider.get("model_labels")?.as_object()?;
    let label = labels.get(model_id)?.as_str()?.trim();
    (!label.is_empty()).then(|| truncate_chars(label, SELECT_FIELD_LIMIT))
}

fn model_components(providers: &[Value], provider_slug_value: &str) -> Vec<Value> {
    let Some(provider) = providers
        .iter()
        .find(|provider| provider_slug(provider) == provider_slug_value)
    else {
        return Vec::new();
    };
    let models = provider_models(provider);
    if models.is_empty() {
        return Vec::new();
    }
    let chunks: Vec<&[String]> = models
        .chunks(SELECT_MAX_OPTIONS)
        .take(MODEL_SELECT_ROWS)
        .collect();
    let base_placeholder = format!("Choose a model ({})", provider_name(provider));
    let mut rows = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        let options: Vec<Value> = chunk
            .iter()
            .map(|model_id| {
                let short = model_id.rsplit('/').next().unwrap_or(model_id);
                let mut option = json!({
                    "label": truncate_chars(short, SELECT_FIELD_LIMIT),
                    "value": truncate_chars(model_id, SELECT_FIELD_LIMIT),
                });
                if let Some(description) = model_label_suffix(provider, model_id) {
                    option["description"] = json!(description);
                }
                option
            })
            .collect();
        let suffix = if chunks.len() > 1 {
            format!(" ({}/{})", index + 1, chunks.len())
        } else {
            String::new()
        };
        rows.push(json!({
            "type": 1,
            "components": [{
                "type": 3,
                "custom_id": format!("{MODEL_PICKER_MODEL_SELECT_PREFIX}{index}"),
                "placeholder": truncate_chars(
                    &format!("{base_placeholder}{suffix}..."),
                    SELECT_PLACEHOLDER_LIMIT,
                ),
                "min_values": 1,
                "max_values": 1,
                "options": options,
            }],
        }));
    }
    rows.push(json!({
        "type": 1,
        "components": [
            {
                "type": 2,
                "style": 2,
                "label": "Back",
                "custom_id": MODEL_PICKER_BACK_BUTTON,
            },
            {
                "type": 2,
                "style": 4,
                "label": "Cancel",
                "custom_id": MODEL_PICKER_CANCEL_BUTTON_MODEL,
            },
        ],
    }));
    rows
}

fn provider_content(current_model: &str, current_provider: &str) -> String {
    let model = if current_model.trim().is_empty() {
        "unknown"
    } else {
        current_model.trim()
    };
    let provider = if current_provider.trim().is_empty() {
        "unknown"
    } else {
        current_provider.trim()
    };
    truncate_chars(
        &format!(
            "⚙ **Model picker**\nCurrent model: `{}` via `{provider}`\nChoose a provider below.",
            truncate_chars(model, SELECT_FIELD_LIMIT),
        ),
        2000,
    )
}

fn model_content(providers: &[Value], provider_slug_value: &str) -> String {
    let Some(provider) = providers
        .iter()
        .find(|provider| provider_slug(provider) == provider_slug_value)
    else {
        return truncate_chars("⚙ **Model picker**\nChoose a model below.", 2000);
    };
    let total = provider
        .get("total_models")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| provider_models(provider).len() as u64);
    let shown = provider_models(provider).len().min(MODEL_SELECT_CAPACITY) as u64;
    let extra = if total > shown {
        format!("\n*{} more model(s) are available.*", total - shown)
    } else {
        String::new()
    };
    let plan_line = provider
        .get("plan_line")
        .and_then(Value::as_str)
        .filter(|line| !line.trim().is_empty())
        .map(|line| format!("⚠️ {line}\n"))
        .unwrap_or_default();
    truncate_chars(
        &format!(
            "{plan_line}⚙ **Model picker**\nProvider: {}\nChoose a model below.{extra}",
            provider_name(provider)
        ),
        2000,
    )
}

fn ephemeral_callback_body(content: &str) -> Value {
    json!({
        "type": 4,
        "data": {"content": content, "flags": 64},
    })
}

fn update_callback_body(content: &str, components: Vec<Value>) -> Value {
    json!({
        "type": 7,
        "data": {
            "content": content,
            "components": components,
            "allowed_mentions": {"parse": [], "replied_user": false},
        },
    })
}

impl DiscordPlatform {
    async fn reply_picker_ephemeral(&self, id: &str, token: &str, content: &str) {
        let _ = self
            .interaction_callback(id, token, &ephemeral_callback_body(content))
            .await;
    }

    async fn update_picker_callback(
        &self,
        id: &str,
        token: &str,
        content: &str,
        components: Vec<Value>,
    ) {
        let body = update_callback_body(content, components);
        if let Err(error) = self.interaction_callback(id, token, &body).await {
            eprintln!(
                "[discord] model picker interaction update failed: {}",
                super::redact(&error.to_string(), self.token())
            );
        }
    }

    /// Send a two-stage Discord model picker (provider select -> model selects).
    #[allow(clippy::too_many_arguments)]
    pub async fn send_model_picker(
        &self,
        chat_id: &str,
        providers: &[Value],
        current_model: &str,
        current_provider: &str,
        session_key: &str,
        on_model_selected: Option<ModelSelectedCallback>,
        metadata: Option<&Value>,
    ) -> SendResult {
        if providers.is_empty() {
            return SendResult::failed("No providers available", SendErrorKind::Unknown);
        }
        let target = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|value| super::id_text(Some(value)))
            .unwrap_or_else(|| chat_id.to_owned());
        let components = provider_components(providers);
        if components[0]["components"][0]["options"]
            .as_array()
            .is_none_or(|options| options.is_empty())
        {
            return SendResult::failed("No providers available", SendErrorKind::Unknown);
        }
        let body = json!({
            "content": provider_content(current_model, current_provider),
            "components": components,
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
                let state = ModelPickerState {
                    providers: providers.to_vec(),
                    session_key: session_key.to_owned(),
                    chat_id: target.clone(),
                    current_model: current_model.to_owned(),
                    current_provider: current_provider.to_owned(),
                    on_model_selected,
                    requester_id: metadata
                        .and_then(|metadata| {
                            metadata
                                .get("user_id")
                                .or_else(|| metadata.get("author_id"))
                        })
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned),
                    stage: "provider".to_owned(),
                    selected_provider_slug: String::new(),
                    pending_expensive_model: String::new(),
                };
                let mut pickers = self
                    .model_picker_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if pickers.len() >= MODEL_PICKER_STATE_MAX
                    && !pickers.contains_key(&message_id)
                    && let Some(oldest) = pickers.keys().next().cloned()
                {
                    pickers.remove(&oldest);
                }
                pickers.insert(message_id.clone(), state);
                SendResult::ok(Some(message_id))
            }
            Err(error) => {
                eprintln!(
                    "[discord] send_model_picker failed: {}",
                    super::redact(&error.to_string(), self.token())
                );
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    fn expensive_confirm_components() -> Vec<Value> {
        vec![json!({
            "type": 1,
            "components": [
                {
                    "type": 2,
                    "style": 4,
                    "label": "Switch anyway",
                    "custom_id": MODEL_PICKER_EXPENSIVE_CONFIRM,
                },
                {
                    "type": 2,
                    "style": 2,
                    "label": "Cancel",
                    "custom_id": MODEL_PICKER_EXPENSIVE_CANCEL,
                },
            ],
        })]
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_model_switch(
        &self,
        payload: &Value,
        id: &str,
        token: &str,
        custom_id: &str,
        state: ModelPickerState,
        model_id: String,
        user_id: &str,
        user_name: &str,
        message_id: &str,
        channel_id: &str,
    ) -> Option<Value> {
        let Some(callback) = state.on_model_selected.clone() else {
            self.model_picker_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(message_id);
            self.update_picker_callback(id, token, EXPIRED_NOTICE, Vec::new())
                .await;
            return None;
        };
        let slug = state.selected_provider_slug.clone();
        self.model_picker_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(message_id);
        let switching = format!("⚙ **Switching model**\nSwitching to `{model_id}`...");
        self.update_picker_callback(id, token, &switching, Vec::new())
            .await;
        let outcome = callback(state.chat_id.clone(), model_id.clone(), slug.clone()).await;
        let (success, confirmation) = match outcome {
            Ok(confirmation) if !confirmation.starts_with("Error:") => (true, confirmation),
            Ok(error) => (false, error),
            Err(error) => (false, format!("Failed to switch model: {error}")),
        };
        let final_content = if success {
            format!("✅ **Model switched to `{model_id}`**\n{confirmation}")
        } else {
            format!("❌ **Model switch failed**\n{confirmation}")
        };
        let application_id = payload
            .get("application_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if application_id.is_empty() {
            eprintln!("[discord] model picker interaction missing application_id");
        } else {
            let body = json!({
                "content": final_content,
                "components": [],
                "allowed_mentions": {"parse": [], "replied_user": false},
            });
            if let Err(error) = self
                .edit_interaction_original(application_id, token, &body)
                .await
            {
                eprintln!(
                    "[discord] model picker final edit failed: {}",
                    super::redact(&error.to_string(), self.token())
                );
            }
        }
        let decision = json!({
            "kind": "model_picker",
            "custom_id": custom_id,
            "model_id": model_id,
            "provider_slug": slug,
            "session_key": state.session_key,
            "user_id": user_id,
            "user_name": user_name,
            "channel_id": if channel_id.is_empty() { state.chat_id.clone() } else { channel_id.to_owned() },
            "message_id": message_id,
            "success": success,
            "confirmation": confirmation,
            "authorized": true,
        });
        self.record_interaction_decision(decision.clone());
        Some(decision)
    }

    /// Handle a model picker select/button component interaction.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_model_picker_component(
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
            .model_picker_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&message_id)
            .cloned()
        else {
            self.update_picker_callback(id, token, EXPIRED_NOTICE, Vec::new())
                .await;
            return None;
        };
        if let Some(requester) = state.requester_id.as_deref()
            && requester != user_id
        {
            self.reply_picker_ephemeral(
                id,
                token,
                &format!("Only <@{requester}> can answer this model picker."),
            )
            .await;
            return None;
        }
        if matches!(
            custom_id,
            MODEL_PICKER_CANCEL_BUTTON
                | MODEL_PICKER_CANCEL_BUTTON_MODEL
                | MODEL_PICKER_EXPENSIVE_CANCEL
        ) {
            self.model_picker_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&message_id);
            self.update_picker_callback(id, token, CANCELLED_NOTICE, Vec::new())
                .await;
            return None;
        }
        if custom_id == MODEL_PICKER_EXPENSIVE_CONFIRM {
            if state.pending_expensive_model.trim().is_empty() {
                self.reply_picker_ephemeral(id, token, "Model selection expired.")
                    .await;
                return None;
            }
            let model_id = state.pending_expensive_model.clone();
            return self
                .finish_model_switch(
                    payload,
                    id,
                    token,
                    custom_id,
                    state,
                    model_id,
                    user_id,
                    user_name,
                    &message_id,
                    &channel_id,
                )
                .await;
        }
        if custom_id == MODEL_PICKER_BACK_BUTTON {
            let mut state = state;
            state.stage = "provider".to_owned();
            state.selected_provider_slug.clear();
            self.model_picker_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(message_id.clone(), state.clone());
            let content = provider_content(&state.current_model, &state.current_provider);
            self.update_picker_callback(id, token, &content, provider_components(&state.providers))
                .await;
            return None;
        }
        if custom_id == MODEL_PICKER_PROVIDER_SELECT {
            let selected = payload
                .pointer("/data/values/0")
                .and_then(Value::as_str)
                .unwrap_or("");
            let provider = state
                .providers
                .iter()
                .find(|provider| provider_slug(provider) == selected)
                .cloned();
            let Some(provider) = provider else {
                self.model_picker_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&message_id);
                self.update_picker_callback(id, token, EXPIRED_NOTICE, Vec::new())
                    .await;
                return None;
            };
            let slug = provider_slug(&provider);
            if provider_models(&provider).is_empty() {
                self.model_picker_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&message_id);
                let content = format!("No models are available for provider `{slug}`.");
                self.update_picker_callback(id, token, &content, Vec::new())
                    .await;
                return None;
            }
            let mut state = state;
            state.stage = "model".to_owned();
            state.selected_provider_slug = slug.clone();
            self.model_picker_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(message_id.clone(), state.clone());
            let content = model_content(&state.providers, &slug);
            let components = model_components(&state.providers, &slug);
            self.update_picker_callback(id, token, &content, components)
                .await;
            return None;
        }
        if custom_id.starts_with(MODEL_PICKER_MODEL_SELECT_PREFIX) {
            if state.stage != "model" {
                return None;
            }
            let model_id = payload
                .pointer("/data/values/0")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let provider = state
                .providers
                .iter()
                .find(|provider| provider_slug(provider) == state.selected_provider_slug);
            let models = provider.map(provider_models).unwrap_or_default();
            let matched_model = models
                .iter()
                .find(|candidate| *candidate == &model_id)
                .or_else(|| {
                    models
                        .iter()
                        .find(|candidate| truncate_chars(candidate, SELECT_FIELD_LIMIT) == model_id)
                })
                .cloned();
            let Some(model_id) = matched_model else {
                self.model_picker_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&message_id);
                self.update_picker_callback(id, token, EXPIRED_NOTICE, Vec::new())
                    .await;
                return None;
            };
            let slug = state.selected_provider_slug.clone();
            let warning_callback = self
                .model_warning
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(warning_callback) = warning_callback
                && let Some(warning) = warning_callback(slug.clone(), model_id.clone()).await
            {
                let mut state = state;
                state.pending_expensive_model = model_id;
                self.model_picker_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(message_id.clone(), state);
                let content = truncate_chars(
                    &format!("⚠ **{}**\n{}", warning.title, warning.message),
                    2000,
                );
                self.update_picker_callback(
                    id,
                    token,
                    &content,
                    Self::expensive_confirm_components(),
                )
                .await;
                return None;
            }
            return self
                .finish_model_switch(
                    payload,
                    id,
                    token,
                    custom_id,
                    state,
                    model_id,
                    user_id,
                    user_name,
                    &message_id,
                    &channel_id,
                )
                .await;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn provider_components_use_slugs_and_cap_options() {
        let providers: Vec<Value> = (0..30)
            .map(|index| {
                json!({"slug": format!("p{index}"), "name": format!("P{index}"), "models": ["m"]})
            })
            .collect();
        let components = provider_components(&providers);
        let select = &components[0]["components"][0];
        assert_eq!(select["custom_id"], MODEL_PICKER_PROVIDER_SELECT);
        assert_eq!(select["options"].as_array().unwrap().len(), 25);
        assert_eq!(select["options"][0]["value"], "p0");
        assert_eq!(
            components[1]["components"][0]["custom_id"],
            MODEL_PICKER_CANCEL_BUTTON
        );
    }

    #[test]
    fn model_components_partition_large_provider_and_keep_tail() {
        let models: Vec<String> = (0..37)
            .map(|index| format!("provider/model-{index}"))
            .collect();
        let providers = vec![json!({
            "slug": "provider",
            "name": "Provider",
            "models": models,
            "total_models": 37,
            "model_labels": {"provider/model-36": "Free"},
        })];
        let components = model_components(&providers, "provider");
        assert_eq!(components.len(), 3);
        let first = components[0]["components"][0]["options"]
            .as_array()
            .unwrap();
        let second = components[1]["components"][0]["options"]
            .as_array()
            .unwrap();
        assert_eq!(first.len(), 25);
        assert_eq!(second.len(), 12);
        assert_eq!(first[0]["label"], "model-0");
        assert_eq!(second[11]["value"], "provider/model-36");
        assert_eq!(second[11]["description"], "Free");
        let buttons = components[2]["components"].as_array().unwrap();
        assert_eq!(buttons[0]["custom_id"], MODEL_PICKER_BACK_BUTTON);
        assert_eq!(buttons[1]["custom_id"], MODEL_PICKER_CANCEL_BUTTON_MODEL);
    }

    #[test]
    fn component_ids_cover_all_picker_controls() {
        let ids = HashSet::from([
            MODEL_PICKER_PROVIDER_SELECT,
            MODEL_PICKER_BACK_BUTTON,
            MODEL_PICKER_CANCEL_BUTTON,
            MODEL_PICKER_CANCEL_BUTTON_MODEL,
        ]);
        for id in ids {
            assert!(is_model_picker_component(id));
        }
        assert!(is_model_picker_component("model_model_select_2"));
        assert!(!is_model_picker_component("hermes_approve_once"));
        assert_eq!(truncate_chars("abcdef", 4), "abc…");
    }
}

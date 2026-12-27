//! Slack Block Kit model picker.
//!
//! Ports `send_model_picker`, `_build_model_picker_provider_blocks`,
//! `_build_model_picker_model_blocks` and `_handle_model_picker_action` from upstream
//! `plugins/platforms/slack/adapter.py`: a two-stage provider -> model `static_select`
//! drill-down with Back/Cancel buttons, index-valued options (avoiding Slack's 75-char option
//! value cap), a bounded per-workspace state map and visible expiry on stale controls.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::SlackPlatform;
use crate::platform::{SendErrorKind, SendResult};

pub const MODEL_PICKER_PROVIDER_ACTION: &str = "hermes_model_provider";
pub const MODEL_PICKER_MODEL_ACTION: &str = "hermes_model_model";
pub const MODEL_PICKER_BACK_ACTION: &str = "hermes_model_back";
pub const MODEL_PICKER_CANCEL_ACTION: &str = "hermes_model_cancel";
pub const MODEL_PICKER_ACTION_IDS: [&str; 4] = [
    MODEL_PICKER_PROVIDER_ACTION,
    MODEL_PICKER_MODEL_ACTION,
    MODEL_PICKER_BACK_ACTION,
    MODEL_PICKER_CANCEL_ACTION,
];
const MODEL_PICKER_STATE_MAX: usize = 100;

const EXPIRED_NOTICE: &str = "This model picker has expired. Run `/model` to open a new one.";
const CANCELLED_NOTICE: &str = "Model selection cancelled.";
const FALLBACK_PROVIDER: &str = "Choose a model provider";
const FALLBACK_MODEL: &str = "Choose a model";

/// Result of a model selection: `Ok(confirmation)` or `Err(error)`.
pub type ModelSelectedFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
/// Callback invoked when the user picks a model (`chat_id`, `model_id`, `provider_slug`).
pub type ModelSelectedCallback =
    Arc<dyn Fn(String, String, String) -> ModelSelectedFuture + Send + Sync>;

#[derive(Clone)]
pub(super) struct ModelPickerState {
    pub providers: Vec<Value>,
    pub session_key: String,
    pub chat_id: String,
    pub team_id: String,
    pub current_model: String,
    pub current_provider: String,
    pub on_model_selected: Option<ModelSelectedCallback>,
    pub requester_id: Option<String>,
    pub stage: String,
    pub selected_provider_slug: String,
}

fn provider_models(provider: &Value) -> Vec<String> {
    provider
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn provider_name(provider: &Value) -> String {
    provider
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| provider.get("slug").and_then(Value::as_str))
        .unwrap_or("provider")
        .to_owned()
}

fn provider_slug(provider: &Value) -> String {
    provider
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn provider_blocks(providers: &[Value], current_model: &str, provider_label: &str) -> Vec<Value> {
    let options: Vec<Value> = providers
        .iter()
        .take(100)
        .enumerate()
        .map(|(index, provider)| {
            let count = provider
                .get("total_models")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| provider_models(provider).len() as u64);
            json!({
                "text": {
                    "type": "plain_text",
                    "text": truncate_chars(&format!("{} ({count} models)", provider_name(provider)), 75),
                    "emoji": true,
                },
                "value": index.to_string(),
            })
        })
        .collect();
    let extra = if providers.len() > 100 {
        format!(" (+{} more)", providers.len() - 100)
    } else {
        String::new()
    };
    let model_label = if current_model.is_empty() {
        "unknown"
    } else {
        current_model
    };
    let header = format!("*Current model:* `{model_label}`\n*Provider:* {provider_label}{extra}");
    vec![
        json!({"type": "section", "text": {"type": "mrkdwn", "text": truncate_chars(&header, 3000)}}),
        json!({"type": "actions", "elements": [
            {
                "type": "static_select",
                "placeholder": {"type": "plain_text", "text": "Choose a provider", "emoji": true},
                "action_id": MODEL_PICKER_PROVIDER_ACTION,
                "options": options,
            },
            {
                "type": "button",
                "text": {"type": "plain_text", "text": "Cancel", "emoji": true},
                "style": "danger",
                "action_id": MODEL_PICKER_CANCEL_ACTION,
                "value": "cancel",
            },
        ]}),
    ]
}

fn model_blocks(providers: &[Value], provider_slug_value: &str) -> Vec<Value> {
    let provider = providers
        .iter()
        .find(|provider| provider_slug(provider) == provider_slug_value);
    let name = provider.map_or_else(|| provider_slug_value.to_owned(), provider_name);
    let models: Vec<String> = provider
        .map(provider_models)
        .unwrap_or_default()
        .into_iter()
        .take(100)
        .collect();
    let options: Vec<Value> = models
        .iter()
        .enumerate()
        .map(|(index, model_id)| {
            let short = model_id.rsplit('/').next().unwrap_or(model_id);
            json!({
                "text": {
                    "type": "plain_text",
                    "text": truncate_chars(short, 75),
                    "emoji": true,
                },
                "value": index.to_string(),
            })
        })
        .collect();
    let total = provider
        .and_then(|provider| provider.get("total_models"))
        .and_then(Value::as_u64)
        .unwrap_or(models.len() as u64);
    let extra = if total > models.len() as u64 {
        format!(" (+{} more)", total - models.len() as u64)
    } else {
        String::new()
    };
    let plan_line = provider
        .and_then(|provider| provider.get("plan_line"))
        .and_then(Value::as_str)
        .filter(|line| !line.trim().is_empty())
        .map(|line| format!("⚠️ {line}\n"))
        .unwrap_or_default();
    let header = format!("{plan_line}*Choose a model for {name}*{extra}");
    let mut elements = vec![json!({
        "type": "static_select",
        "placeholder": {
            "type": "plain_text",
            "text": truncate_chars(&format!("Choose a model ({name})"), 150),
            "emoji": true,
        },
        "action_id": MODEL_PICKER_MODEL_ACTION,
        "options": options,
    })];
    if !provider_slug_value.is_empty() {
        elements.push(json!({
            "type": "button",
            "text": {"type": "plain_text", "text": "Back", "emoji": true},
            "action_id": MODEL_PICKER_BACK_ACTION,
            "value": provider_slug_value,
        }));
    }
    elements.push(json!({
        "type": "button",
        "text": {"type": "plain_text", "text": "Cancel", "emoji": true},
        "style": "danger",
        "action_id": MODEL_PICKER_CANCEL_ACTION,
        "value": "cancel",
    }));
    vec![
        json!({"type": "section", "text": {"type": "mrkdwn", "text": truncate_chars(&header, 3000)}}),
        json!({"type": "actions", "elements": elements}),
    ]
}

impl SlackPlatform {
    async fn update_picker_message(
        &self,
        channel_id: &str,
        team_id: &str,
        msg_ts: &str,
        section_text: &str,
    ) {
        let body = json!({
            "channel": channel_id,
            "ts": msg_ts,
            "text": truncate_chars(section_text, 3000),
            "blocks": super::sanitize_blocks(Some(vec![json!({
                "type": "section",
                "text": {"type": "mrkdwn", "text": truncate_chars(section_text, 3000)},
            })])).unwrap_or_default(),
        });
        let token = self.token_for_team(Some(team_id));
        if let Err(error) = self
            .call_api("chat.update", &token, &body, Duration::from_secs(15))
            .await
        {
            eprintln!(
                "[slack] Failed to update model picker message: {}",
                super::redact(&error.to_string(), &self.secrets())
            );
        }
    }

    /// Send an interactive Block Kit model picker (provider -> model drill-down).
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
        let team_id = self.metadata_team_id(metadata);
        let chat = self.dm_target(chat_id, Some(&team_id)).await;
        let thread_ts = Self::resolve_thread_ts(None, metadata);
        let provider_label = if current_provider.is_empty() {
            "unknown"
        } else {
            current_provider
        };
        let blocks = provider_blocks(providers, current_model, provider_label);
        let result = self
            .post_interactive_blocks(&chat, FALLBACK_PROVIDER, blocks, metadata)
            .await;
        match result {
            Ok(payload) => {
                let Some(msg_ts) = super::id_text(payload.get("ts")) else {
                    return SendResult::failed(
                        "No message timestamp returned",
                        SendErrorKind::Unknown,
                    );
                };
                let marker = self.marker(&team_id, &msg_ts);
                let state = ModelPickerState {
                    providers: providers.to_vec(),
                    session_key: session_key.to_owned(),
                    chat_id: chat.clone(),
                    team_id: team_id.clone(),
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
                };
                {
                    let mut pickers = self
                        .model_picker_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if pickers.len() >= MODEL_PICKER_STATE_MAX
                        && !pickers.contains_key(&marker)
                        && let Some(oldest) = pickers.keys().next().cloned()
                    {
                        pickers.remove(&oldest);
                    }
                    pickers.insert(marker, state);
                }
                let _ = thread_ts;
                SendResult::ok(Some(msg_ts))
            }
            Err(error) => {
                eprintln!(
                    "[slack] send_model_picker failed: {}",
                    super::redact(&error.to_string(), &self.secrets())
                );
                Self::failure(&error)
            }
        }
    }

    /// Handle a model picker Block Kit action (`_handle_model_picker_action`).
    pub async fn handle_model_picker_action(
        &self,
        action: &Value,
        payload: &Value,
    ) -> Option<Value> {
        let team_id = self.resolve_team_id(&Value::Null, payload);
        let action_id = action
            .get("action_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let message = payload.get("message").cloned().unwrap_or(Value::Null);
        let msg_ts = message.get("ts").and_then(Value::as_str).unwrap_or("");
        let channel_id = payload
            .get("channel")
            .and_then(|channel| channel.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let user_id = payload
            .get("user")
            .and_then(|user| user.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !self.interactive_user_authorized(user_id, channel_id) {
            eprintln!("[slack] Unauthorized model picker click by {user_id}");
            return None;
        }
        let marker = if self
            .model_picker_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(msg_ts)
        {
            msg_ts.to_owned()
        } else {
            self.marker(&team_id, msg_ts)
        };
        let Some(mut state) = self
            .model_picker_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&marker)
            .cloned()
        else {
            self.update_picker_message(channel_id, &team_id, msg_ts, EXPIRED_NOTICE)
                .await;
            return None;
        };
        let effective_team = if state.team_id.is_empty() {
            team_id.clone()
        } else {
            state.team_id.clone()
        };
        if let Some(requester) = state.requester_id.as_deref()
            && requester != user_id
        {
            let token = self.token_for_team(Some(&effective_team));
            let _ = self
                .call_api(
                    "chat.postEphemeral",
                    &token,
                    &json!({
                        "channel": channel_id,
                        "user": user_id,
                        "text": format!("Only <@{requester}> can answer this model picker."),
                        "thread_ts": message.get("thread_ts").cloned().unwrap_or(Value::Null),
                    }),
                    Duration::from_secs(15),
                )
                .await;
            return None;
        }

        if action_id == MODEL_PICKER_CANCEL_ACTION {
            self.model_picker_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&marker);
            self.update_picker_message(channel_id, &effective_team, msg_ts, CANCELLED_NOTICE)
                .await;
            return None;
        }
        if action_id == MODEL_PICKER_PROVIDER_ACTION {
            let index_token = action
                .pointer("/selected_option/value")
                .and_then(Value::as_str)
                .unwrap_or("");
            let provider = index_token
                .parse::<usize>()
                .ok()
                .and_then(|index| state.providers.get(index))
                .cloned();
            let Some(provider) = provider else {
                self.model_picker_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&marker);
                self.update_picker_message(channel_id, &effective_team, msg_ts, EXPIRED_NOTICE)
                    .await;
                return None;
            };
            let slug = provider_slug(&provider);
            if provider_models(&provider).is_empty() {
                self.model_picker_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&marker);
                self.update_picker_message(
                    channel_id,
                    &effective_team,
                    msg_ts,
                    &format!("No models are available for provider `{slug}`."),
                )
                .await;
                return None;
            }
            state.stage = "model".to_owned();
            state.selected_provider_slug = slug.clone();
            {
                let mut pickers = self
                    .model_picker_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                pickers.insert(marker.clone(), state.clone());
            }
            let blocks = model_blocks(&state.providers, &slug);
            let body = json!({
                "channel": channel_id,
                "ts": msg_ts,
                "text": truncate_chars(&format!("{FALLBACK_MODEL} ({})", provider_name(&provider)), 3000),
                "blocks": super::sanitize_blocks(Some(blocks)).unwrap_or_default(),
            });
            let token = self.token_for_team(Some(&effective_team));
            if let Err(error) = self
                .call_api("chat.update", &token, &body, Duration::from_secs(15))
                .await
            {
                eprintln!(
                    "[slack] Failed to update model picker (provider->model): {}",
                    super::redact(&error.to_string(), &self.secrets())
                );
            }
            return None;
        }
        if action_id == MODEL_PICKER_BACK_ACTION {
            state.stage = "provider".to_owned();
            state.selected_provider_slug.clear();
            {
                let mut pickers = self
                    .model_picker_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                pickers.insert(marker.clone(), state.clone());
            }
            let label = if state.current_provider.is_empty() {
                "unknown".to_owned()
            } else {
                state.current_provider.clone()
            };
            let blocks = provider_blocks(&state.providers, &state.current_model, &label);
            let body = json!({
                "channel": channel_id,
                "ts": msg_ts,
                "text": FALLBACK_PROVIDER,
                "blocks": super::sanitize_blocks(Some(blocks)).unwrap_or_default(),
            });
            let token = self.token_for_team(Some(&effective_team));
            if let Err(error) = self
                .call_api("chat.update", &token, &body, Duration::from_secs(15))
                .await
            {
                eprintln!(
                    "[slack] Failed to update model picker (back): {}",
                    super::redact(&error.to_string(), &self.secrets())
                );
            }
            return None;
        }
        if action_id == MODEL_PICKER_MODEL_ACTION && state.stage == "model" {
            let index_token = action
                .pointer("/selected_option/value")
                .and_then(Value::as_str)
                .unwrap_or("");
            let provider = state
                .providers
                .iter()
                .find(|provider| provider_slug(provider) == state.selected_provider_slug);
            let models = provider.map(provider_models).unwrap_or_default();
            let model_id = index_token
                .parse::<usize>()
                .ok()
                .and_then(|index| models.get(index).cloned());
            let Some(model_id) = model_id else {
                self.model_picker_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&marker);
                self.update_picker_message(channel_id, &effective_team, msg_ts, EXPIRED_NOTICE)
                    .await;
                return None;
            };
            let slug = state.selected_provider_slug.clone();
            self.model_picker_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&marker);
            self.update_picker_message(
                channel_id,
                &effective_team,
                msg_ts,
                &format!("Switching model to `{model_id}`..."),
            )
            .await;
            let Some(callback) = state.on_model_selected.clone() else {
                self.update_picker_message(channel_id, &effective_team, msg_ts, EXPIRED_NOTICE)
                    .await;
                return None;
            };
            let outcome = callback(state.chat_id.clone(), model_id.clone(), slug.clone()).await;
            let (success, confirmation) = match outcome {
                Ok(confirmation) if !confirmation.starts_with("Error:") => (true, confirmation),
                Ok(error) => (false, error),
                Err(error) => (false, format!("Failed to switch model: {error}")),
            };
            let notice = if success {
                format!("✅ **Model switched to `{model_id}`**\n{confirmation}")
            } else {
                format!("❌ **Model switch failed**\n{confirmation}")
            };
            self.update_picker_message(channel_id, &effective_team, msg_ts, &notice)
                .await;
            let decision = json!({
                "kind": "model_picker",
                "action_id": action_id,
                "model_id": model_id,
                "provider_slug": slug,
                "session_key": state.session_key,
                "user_id": user_id,
                "channel_id": channel_id,
                "message_ts": msg_ts,
                "success": success,
                "confirmation": confirmation,
                "authorized": true,
            });
            self.record_decision(decision.clone());
            return Some(decision);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_blocks_use_index_values_and_cap_options() {
        let providers: Vec<Value> = (0..105)
            .map(|index| json!({"slug": format!("p{index}"), "name": format!("P{index}"), "models": ["m"]}))
            .collect();
        let blocks = provider_blocks(&providers, "m1", "OpenRouter");
        let elements = blocks[1]["elements"].as_array().unwrap();
        assert_eq!(elements[0]["action_id"], MODEL_PICKER_PROVIDER_ACTION);
        assert_eq!(elements[0]["options"].as_array().unwrap().len(), 100);
        assert_eq!(elements[0]["options"][0]["value"], "0");
        let header = blocks[0]["text"]["text"].as_str().unwrap();
        assert!(header.contains("OpenRouter"));
        assert!(header.contains("+5 more"));
    }

    #[test]
    fn model_blocks_include_back_and_cancel_and_shorten_slashed_ids() {
        let providers = vec![json!({
            "slug": "openrouter", "name": "OpenRouter", "total_models": 3,
            "models": ["anthropic/claude-sonnet-4", "openai/gpt-5"]
        })];
        let blocks = model_blocks(&providers, "openrouter");
        let elements = blocks[1]["elements"].as_array().unwrap();
        assert_eq!(elements[0]["action_id"], MODEL_PICKER_MODEL_ACTION);
        assert_eq!(elements[0]["options"][0]["text"]["text"], "claude-sonnet-4");
        assert_eq!(elements[1]["action_id"], MODEL_PICKER_BACK_ACTION);
        assert_eq!(elements[2]["action_id"], MODEL_PICKER_CANCEL_ACTION);
        assert!(
            blocks[0]["text"]["text"]
                .as_str()
                .unwrap()
                .contains("+1 more")
        );
    }
}

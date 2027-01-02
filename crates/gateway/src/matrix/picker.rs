//! Matrix reaction-driven model and choice pickers, ported from upstream
//! `plugins/platforms/matrix/adapter.py` (`send_model_picker`, `send_choice_picker`,
//! `_send_picker`, `_handle_model_picker_reaction`, `_handle_choice_picker_reaction`).
//!
//! The prompt is a normal room message whose numbered rows map to emoji reactions. The bot seeds
//! one reaction per row and resolves the live callback when an authorized reactor taps one of
//! them. Requester binding, room scoping, lazy expiry and bounded state all fail closed.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::MatrixPlatform;
use crate::approval::ApprovalAuthority;
use crate::platform::{Platform, SendErrorKind, SendResult};

/// Keycap 1-9 + 🔟; model pickers expose at most ten choices.
pub const MATRIX_MODEL_PICKER_REACTIONS: [&str; 10] = [
    "1\u{FE0F}\u{20E3}",
    "2\u{FE0F}\u{20E3}",
    "3\u{FE0F}\u{20E3}",
    "4\u{FE0F}\u{20E3}",
    "5\u{FE0F}\u{20E3}",
    "6\u{FE0F}\u{20E3}",
    "7\u{FE0F}\u{20E3}",
    "8\u{FE0F}\u{20E3}",
    "9\u{FE0F}\u{20E3}",
    "\u{1F51F}",
];
/// Choice pickers (`/reasoning`, `/fast`) may need twelve slots, so they add 🅰️ 🅱️.
pub const MATRIX_CHOICE_PICKER_REACTIONS: [&str; 12] = [
    "1\u{FE0F}\u{20E3}",
    "2\u{FE0F}\u{20E3}",
    "3\u{FE0F}\u{20E3}",
    "4\u{FE0F}\u{20E3}",
    "5\u{FE0F}\u{20E3}",
    "6\u{FE0F}\u{20E3}",
    "7\u{FE0F}\u{20E3}",
    "8\u{FE0F}\u{20E3}",
    "9\u{FE0F}\u{20E3}",
    "\u{1F51F}",
    "\u{1F170}\u{FE0F}",
    "\u{1F171}\u{FE0F}",
];

pub const MODEL_PICKER_TITLE: &str = "⚙ **Model Configuration**";
pub const MODEL_PICKER_EXPIRED: &str = "⏳ This model picker expired — please run /model again.";
pub const PICKER_INVALID_MODEL_REACTION: &str =
    "That reaction is not one of the available model choices.";
pub const PICKER_INVALID_CHOICE_REACTION: &str =
    "That reaction is not one of the available choices.";
pub const PICKER_UNAUTHORIZED: &str = "Only an authorized Matrix user can use these controls.";
pub const PICKER_NOT_REQUESTER: &str =
    "Only the user who requested this action can use these controls.";
const PICKER_STATE_MAX: usize = 100;

/// Future returned by a picker selection callback.
pub type PickerSelectedFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
/// Model picker callback: `(room_id, model_id, provider_slug)`.
pub type ModelSelectedCallback =
    Arc<dyn Fn(String, String, String) -> PickerSelectedFuture + Send + Sync>;
/// Choice picker callback: `(room_id, value)`.
pub type ChoiceSelectedCallback = Arc<dyn Fn(String, String) -> PickerSelectedFuture + Send + Sync>;

#[derive(Clone)]
pub(super) enum PickerSelection {
    Model {
        model_id: String,
        provider_slug: String,
    },
    Choice {
        value: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PickerKind {
    Model,
    Choice,
}

#[derive(Clone)]
pub(super) enum PickerCallback {
    Model(Option<ModelSelectedCallback>),
    Choice(Option<ChoiceSelectedCallback>),
}

#[derive(Clone)]
pub(super) struct MatrixPickerPrompt {
    pub room_id: String,
    pub message_id: String,
    pub kind: PickerKind,
    pub choices: HashMap<String, PickerSelection>,
    pub callback: PickerCallback,
    pub requester_id: Option<String>,
    pub authority: Option<ApprovalAuthority>,
    pub expires_at: Option<Instant>,
    pub bot_reactions: Vec<String>,
}

impl MatrixPlatform {
    pub(super) fn picker_timeout(&self) -> Duration {
        self.picker_timeout
    }

    pub(super) fn picker_requester(metadata: Option<&Value>) -> Option<String> {
        metadata.and_then(|metadata| {
            metadata
                .get("requester_user_id")
                .or_else(|| metadata.get("requester_id"))
                .or_else(|| metadata.get("user_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
    }

    fn picker_id_list(value: Option<&Value>) -> Vec<String> {
        match value {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| match item {
                    Value::String(text) => Some(text.trim().to_owned()),
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                })
                .filter(|item| !item.is_empty())
                .collect(),
            Some(Value::String(text)) => text
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect(),
            Some(Value::Number(number)) => vec![number.to_string()],
            _ => Vec::new(),
        }
    }

    /// Upstream `opener_authority` / `picker_refusal` metadata: `prompt_authority` (or
    /// `authority`) carries the opener, optional approvers, chat type and `approvers_only`.
    /// Platform `allow_admin_from` / `group_allow_admin_from` admins answer any card of that chat
    /// scope. An absent or empty object keeps the existing open behavior.
    pub(super) fn picker_authority(
        metadata: Option<&Value>,
        extra: &BTreeMap<String, Value>,
    ) -> Option<ApprovalAuthority> {
        let metadata = metadata?;
        let raw = metadata
            .get("prompt_authority")
            .or_else(|| metadata.get("authority"))?;
        let object = raw.as_object()?;
        if object.is_empty() {
            return None;
        }
        let text = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let requester_id = text("requester_id")
            .or_else(|| text("requester_user_id"))
            .or_else(|| text("user_id"))
            .unwrap_or_default();
        let requester_name = text("requester_name").unwrap_or_else(|| requester_id.clone());
        let chat_type = text("chat_type").unwrap_or_else(|| "group".to_owned());
        let approvers = if object.contains_key("approvers") {
            Self::picker_id_list(object.get("approvers"))
        } else {
            Vec::new()
        };
        let admin_key = if chat_type == "dm" {
            "allow_admin_from"
        } else {
            "group_allow_admin_from"
        };
        let admin_ids = Self::picker_id_list(extra.get(admin_key));
        Some(ApprovalAuthority {
            requester_id,
            requester_name,
            chat_type,
            approvers,
            approvers_only: false,
            admin_ids,
            allowed_commands: Vec::new(),
            slash_gated: false,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_picker_prompt(
        &self,
        chat_id: &str,
        lines: &[String],
        choices: Vec<(String, PickerSelection)>,
        kind: PickerKind,
        _session_key: &str,
        callback: PickerCallback,
        metadata: Option<&Value>,
        label: &str,
    ) -> SendResult {
        let text = lines.join("\n");
        let result = self.send(chat_id, &text, None, metadata).await;
        if !result.success {
            return result;
        }
        let Some(message_id) = result.message_id.clone() else {
            return SendResult::failed(
                format!("Matrix {label} prompt had no event id"),
                SendErrorKind::Unknown,
            );
        };
        let timeout = self.picker_timeout();
        let expires_at = Some(Instant::now() + timeout);
        let mut emoji_choices = HashMap::new();
        let mut bot_reactions = Vec::new();
        for (emoji, selection) in choices {
            emoji_choices.insert(emoji.clone(), selection);
            bot_reactions.push(emoji);
        }
        let prompt = MatrixPickerPrompt {
            room_id: chat_id.to_owned(),
            message_id: message_id.clone(),
            kind,
            choices: emoji_choices,
            callback,
            requester_id: Self::picker_requester(metadata),
            authority: Self::picker_authority(metadata, &self.extra),
            expires_at,
            bot_reactions: bot_reactions.clone(),
        };
        {
            let mut prompts = self
                .picker_prompts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if prompts.len() >= PICKER_STATE_MAX
                && !prompts.contains_key(&message_id)
                && let Some(oldest) = prompts.keys().next().cloned()
            {
                prompts.remove(&oldest);
            }
            prompts.insert(message_id.clone(), prompt);
        }
        for emoji in &bot_reactions {
            let _ =
                <Self as crate::platform::Platform>::react(self, chat_id, &message_id, emoji).await;
        }
        result
    }

    /// Send a reaction-driven model picker (flat list of every provider model, capped at ten).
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
        let mut flat: Vec<(String, String, String, String)> = Vec::new();
        for provider in providers {
            let slug = provider
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let name = provider
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(&slug)
                .to_owned();
            let labels = provider.get("model_labels").and_then(Value::as_object);
            let Some(models) = provider.get("models").and_then(Value::as_array) else {
                continue;
            };
            for model in models {
                let Some(model_id) = model.as_str().map(str::trim).filter(|id| !id.is_empty())
                else {
                    continue;
                };
                let label = labels
                    .and_then(|labels| labels.get(model_id))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                flat.push((model_id.to_owned(), slug.clone(), name.clone(), label));
                if flat.len() >= MATRIX_MODEL_PICKER_REACTIONS.len() {
                    break;
                }
            }
            if flat.len() >= MATRIX_MODEL_PICKER_REACTIONS.len() {
                break;
            }
        }
        if flat.is_empty() {
            return self
                .send(
                    chat_id,
                    "No authenticated models are available for this session.",
                    None,
                    metadata,
                )
                .await;
        }
        let provider_label = providers
            .iter()
            .find(|provider| provider.get("slug").and_then(Value::as_str) == Some(current_provider))
            .and_then(|provider| provider.get("name").and_then(Value::as_str))
            .unwrap_or(current_provider);
        let unknown = "unknown";
        let mut lines = vec![
            MODEL_PICKER_TITLE.to_owned(),
            format!(
                "Current model: `{}`",
                if current_model.trim().is_empty() {
                    unknown
                } else {
                    current_model.trim()
                }
            ),
            format!(
                "Provider: {}",
                if provider_label.trim().is_empty() {
                    unknown
                } else {
                    provider_label.trim()
                }
            ),
        ];
        for provider in providers {
            if let Some(plan_line) = provider
                .get("plan_line")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|line| !line.is_empty())
            {
                lines.push(format!("⚠️ {plan_line}"));
            }
        }
        lines.push(String::new());
        lines.push("React to choose a model:".to_owned());
        let mut choices = Vec::new();
        for (index, (model_id, slug, name, label)) in flat.into_iter().enumerate() {
            let emoji = MATRIX_MODEL_PICKER_REACTIONS[index];
            let suffix = if label.is_empty() {
                String::new()
            } else {
                format!(" · {label}")
            };
            lines.push(format!("{emoji} `{model_id}` — {name}{suffix}"));
            choices.push((
                emoji.to_owned(),
                PickerSelection::Model {
                    model_id,
                    provider_slug: slug,
                },
            ));
        }
        self.send_picker_prompt(
            chat_id,
            &lines,
            choices,
            PickerKind::Model,
            session_key,
            PickerCallback::Model(on_model_selected),
            metadata,
            "model picker",
        )
        .await
    }

    /// Send a reaction-driven single-choice picker (`/reasoning`, `/fast`).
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
        let mut lines = vec![title.to_owned(), String::new()];
        let mut emoji_choices = Vec::new();
        for (emoji, choice) in MATRIX_CHOICE_PICKER_REACTIONS.iter().zip(choices.iter()) {
            let value = choice
                .get("value")
                .map(|value| match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            let label = choice
                .get("label")
                .and_then(Value::as_str)
                .filter(|label| !label.trim().is_empty())
                .unwrap_or(&value);
            let label = if choice
                .get("is_current")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                format!("{label} \u{2190} current")
            } else {
                label.to_owned()
            };
            lines.push(format!("{emoji} {label}"));
            emoji_choices.push((
                (*emoji).to_owned(),
                PickerSelection::Choice {
                    value: value.clone(),
                },
            ));
        }
        if emoji_choices.is_empty() {
            return SendResult::failed("No choices", SendErrorKind::BadFormat);
        }
        lines.push(String::new());
        lines.push("React to choose.".to_owned());
        self.send_picker_prompt(
            chat_id,
            &lines,
            emoji_choices,
            PickerKind::Choice,
            session_key,
            PickerCallback::Choice(on_choice_selected),
            metadata,
            "choice picker",
        )
        .await
    }

    async fn redact_picker_reactions(&self, prompt: &MatrixPickerPrompt) {
        for emoji in &prompt.bot_reactions {
            let _ = <Self as crate::platform::Platform>::remove_reaction(
                self,
                &prompt.room_id,
                &prompt.message_id,
                emoji,
            )
            .await;
        }
    }

    async fn send_picker_feedback(&self, room_id: &str, target: &str, text: &str) {
        let _ = self.send(room_id, text, Some(target), None).await;
    }

    /// Apply one reaction against a pending picker prompt. Returns true when the reaction targeted
    /// a picker event (resolved, refused or invalid); false lets the caller ignore it.
    pub(super) async fn handle_picker_reaction(
        &self,
        room_id: &str,
        target: &str,
        emoji: &str,
        sender: &str,
    ) -> bool {
        let prompt = {
            let prompts = self
                .picker_prompts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            prompts.get(target).cloned()
        };
        let Some(prompt) = prompt else {
            return false;
        };
        if prompt.room_id != room_id {
            return true;
        }
        if prompt
            .expires_at
            .is_some_and(|expires_at| Instant::now() > expires_at)
        {
            self.picker_prompts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(target);
            match prompt.kind {
                PickerKind::Model => {
                    self.redact_picker_reactions(&prompt).await;
                    self.send_picker_feedback(&prompt.room_id, target, MODEL_PICKER_EXPIRED)
                        .await;
                }
                PickerKind::Choice => {}
            }
            return true;
        }
        if !self.user_authorized(sender, room_id) {
            self.send_picker_feedback(&prompt.room_id, target, PICKER_UNAUTHORIZED)
                .await;
            return true;
        }
        if let Some(authority) = prompt.authority.as_ref() {
            if let Err(refusal) = authority.check_picker(sender) {
                self.send_picker_feedback(&prompt.room_id, target, &refusal.text())
                    .await;
                return true;
            }
        } else if let Some(requester) = prompt.requester_id.as_deref()
            && requester != sender
        {
            self.send_picker_feedback(&prompt.room_id, target, PICKER_NOT_REQUESTER)
                .await;
            return true;
        }
        let Some(selection) = prompt.choices.get(emoji).cloned() else {
            let invalid = match prompt.kind {
                PickerKind::Model => PICKER_INVALID_MODEL_REACTION,
                PickerKind::Choice => PICKER_INVALID_CHOICE_REACTION,
            };
            self.send_picker_feedback(&prompt.room_id, target, invalid)
                .await;
            return true;
        };
        // Claim before awaiting the callback so a duplicate tap cannot fire twice.
        self.picker_prompts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(target);
        let (outcome, action) = match (prompt.callback.clone(), selection) {
            (
                PickerCallback::Model(callback),
                PickerSelection::Model {
                    model_id,
                    provider_slug,
                },
            ) => {
                let result = match callback {
                    Some(callback) => {
                        callback(prompt.room_id.clone(), model_id, provider_slug).await
                    }
                    None => Err("no model selector configured".to_owned()),
                };
                (result, "switch model")
            }
            (PickerCallback::Choice(callback), PickerSelection::Choice { value }) => {
                let result = match callback {
                    Some(callback) => callback(prompt.room_id.clone(), value).await,
                    None => Err("no choice selector configured".to_owned()),
                };
                (result, "apply selection")
            }
            _ => (
                Err("picker selection mismatch".to_owned()),
                "apply selection",
            ),
        };
        match prompt.kind {
            PickerKind::Model => self.redact_picker_reactions(&prompt).await,
            PickerKind::Choice => {}
        }
        match outcome {
            Ok(confirmation) if !confirmation.trim().is_empty() => {
                self.send_picker_feedback(&prompt.room_id, target, &confirmation)
                    .await;
            }
            Ok(_) => {}
            Err(error) => {
                let cleaned = self.redact(&error);
                self.send_picker_feedback(
                    &prompt.room_id,
                    target,
                    &format!("Failed to {action}: {cleaned}"),
                )
                .await;
            }
        }
        true
    }

    /// Remove every pending picker (disconnect/teardown cleanup).
    pub(super) fn clear_picker_prompts(&self) {
        self.picker_prompts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

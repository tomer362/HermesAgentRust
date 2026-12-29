//! Discord browser-vault one-time verification code card and modal.
//!
//! Ports `plugins/platforms/discord/adapter_vault_code.py`: the card's "Enter code" button opens
//! a private Discord modal for the turn's author only, and the submitted code goes solely to the
//! `submit` callback — never posted, echoed, logged, patched or recorded in interaction decisions.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::DiscordPlatform;
use crate::platform::{SendErrorKind, SendResult};

pub const VAULT_CODE_OPEN_BUTTON: &str = "hermes_vault_code_open";
pub const VAULT_CODE_SUBMIT_MODAL_PREFIX: &str = "hermes_vault_code_submit:";
pub const VAULT_CODE_INPUT_ID: &str = "hermes_vault_code_value";

const HINT_LIMIT: usize = 300;
const MODAL_TITLE_LIMIT: usize = 45;
const MODAL_LABEL_LIMIT: usize = 45;
const REQUESTS_MAX: usize = 200;
const CARD_CAP: usize = 2000;

/// Submit callback receiving the trimmed one-time code.
pub type VaultCodeSubmit = Arc<dyn Fn(String) -> bool + Send + Sync>;

#[derive(Clone)]
pub(super) struct VaultCodeCard {
    pub submit: VaultCodeSubmit,
    pub user_id: String,
    pub channel_id: String,
    pub message_id: String,
    pub site: String,
    pub content: String,
    pub expires_at: Instant,
}

fn single_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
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

fn expiry_after(timeout_secs: f64) -> Instant {
    let duration = if !timeout_secs.is_finite() || timeout_secs <= 0.0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f64(timeout_secs.min(24.0 * 3600.0))
    };
    Instant::now() + duration
}

fn ephemeral_body(content: &str) -> Value {
    json!({
        "type": 4,
        "data": {"content": content, "flags": 64},
    })
}

fn card_retired_content(card: &VaultCodeCard, notice: &str) -> String {
    truncate_chars(
        &format!("{}\n\n{notice}", card.content.trim_end()),
        CARD_CAP,
    )
}

impl DiscordPlatform {
    fn vault_code_cards(&self) -> std::sync::MutexGuard<'_, HashMap<String, VaultCodeCard>> {
        self.vault_code_cards
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn reply_vault_ephemeral(&self, id: &str, token: &str, content: &str) {
        let _ = self
            .interaction_callback(id, token, &ephemeral_body(content))
            .await;
    }

    async fn retire_vault_card(&self, card: &VaultCodeCard, notice: &str) {
        let path = format!("channels/{}/messages/{}", card.channel_id, card.message_id);
        let body = json!({
            "content": card_retired_content(card, notice),
            "components": [],
            "allowed_mentions": {"parse": [], "replied_user": false},
        });
        if let Err(error) = self
            .request(
                reqwest::Method::PATCH,
                &path,
                Some(&body),
                Duration::from_secs(15),
            )
            .await
        {
            eprintln!(
                "[discord] failed to retire vault code card: {}",
                super::redact(&error.to_string(), self.token())
            );
        }
    }

    /// Post the "Enter verification code" card bound to `submit`; only the author may open it.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_vault_code_prompt(
        &self,
        chat_id: &str,
        site: &str,
        hint: &str,
        user_id: &str,
        submit: VaultCodeSubmit,
        timeout_secs: f64,
        metadata: Option<&Value>,
    ) -> SendResult {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let site_line = truncate_chars(&single_line(site), 150);
        let mut content = format!(
            "🔐 **Verification code for {site_line}**\nClick the button below to enter your one-time verification code privately."
        );
        let hint = single_line(hint);
        if !hint.is_empty() {
            content.push('\n');
            content.push_str(&truncate_chars(&hint, HINT_LIMIT));
        }
        let content = truncate_chars(&content, CARD_CAP);
        let target = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|value| super::id_text(Some(value)))
            .unwrap_or_else(|| chat_id.to_owned());
        let body = json!({
            "content": content,
            "components": [{
                "type": 1,
                "components": [{
                    "type": 2,
                    "style": 1,
                    "label": "Enter code",
                    "custom_id": VAULT_CODE_OPEN_BUTTON,
                    "value": token,
                }],
            }],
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
                let card = VaultCodeCard {
                    submit,
                    user_id: user_id.to_owned(),
                    channel_id: target,
                    message_id: message_id.clone(),
                    site: site_line,
                    content: content.clone(),
                    expires_at: expiry_after(timeout_secs),
                };
                let mut cards = self.vault_code_cards();
                if cards.len() >= REQUESTS_MAX
                    && !cards.contains_key(&token)
                    && let Some(oldest) = cards
                        .iter()
                        .min_by_key(|(_, card)| card.expires_at)
                        .map(|(key, _)| key.clone())
                {
                    cards.remove(&oldest);
                }
                cards.insert(token, card);
                SendResult::ok(Some(message_id))
            }
            Err(error) => {
                eprintln!(
                    "[discord] send_vault_code_prompt failed: {}",
                    super::redact(&error.to_string(), self.token())
                );
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    /// Handle the card button: author only, opens a Discord modal (callback type 9).
    pub(super) async fn handle_vault_code_open(
        &self,
        payload: &Value,
        id: &str,
        token: &str,
        user_id: &str,
    ) -> bool {
        let card_token = payload
            .pointer("/data/value")
            .and_then(Value::as_str)
            .unwrap_or("");
        let live = self.vault_code_cards().get(card_token).cloned();
        let Some(card) = live else {
            self.reply_vault_ephemeral(id, token, "This verification request has ended.")
                .await;
            return true;
        };
        if Instant::now() >= card.expires_at {
            self.vault_code_cards().remove(card_token);
            self.reply_vault_ephemeral(id, token, "This verification request has ended.")
                .await;
            return true;
        }
        if card.user_id != user_id {
            self.reply_vault_ephemeral(
                id,
                token,
                "Only the person who started this verification request can enter the code.",
            )
            .await;
            return true;
        }
        let title = truncate_chars("Verification code", MODAL_TITLE_LIMIT);
        let label = truncate_chars(
            &format!("Enter code for {}", truncate_chars(&card.site, 28)),
            MODAL_LABEL_LIMIT,
        );
        let modal = json!({
            "type": 9,
            "data": {
                "custom_id": format!("{VAULT_CODE_SUBMIT_MODAL_PREFIX}{card_token}"),
                "title": title,
                "components": [{
                    "type": 1,
                    "components": [{
                        "type": 4,
                        "custom_id": VAULT_CODE_INPUT_ID,
                        "label": label,
                        "style": 1,
                        "min_length": 1,
                        "max_length": 32,
                        "required": true,
                        "placeholder": "Paste the one-time code",
                    }],
                }],
            },
        });
        if let Err(error) = self.interaction_callback(id, token, &modal).await {
            eprintln!(
                "[discord] failed to open vault code modal: {}",
                super::redact(&error.to_string(), self.token())
            );
        }
        true
    }

    fn vault_modal_code(payload: &Value) -> String {
        let rows = payload
            .pointer("/data/components")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for row in rows {
            let components = row
                .get("components")
                .and_then(Value::as_array)
                .into_iter()
                .flatten();
            for component in components {
                if component.get("custom_id").and_then(Value::as_str) == Some(VAULT_CODE_INPUT_ID)
                    && let Some(code) = component.get("value").and_then(Value::as_str)
                {
                    return code.trim().to_owned();
                }
            }
        }
        String::new()
    }

    /// Handle a modal submit for the vault-code prompt; the code value never leaves the callback.
    pub(super) async fn handle_vault_code_modal_submit(
        &self,
        payload: &Value,
        id: &str,
        token: &str,
        user_id: &str,
    ) -> bool {
        let custom_id = payload
            .pointer("/data/custom_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(card_token) = custom_id.strip_prefix(VAULT_CODE_SUBMIT_MODAL_PREFIX) else {
            return true;
        };
        let live = self.vault_code_cards().get(card_token).cloned();
        let Some(card) = live else {
            self.reply_vault_ephemeral(id, token, "This verification request has ended.")
                .await;
            return true;
        };
        if Instant::now() >= card.expires_at {
            self.vault_code_cards().remove(card_token);
            self.reply_vault_ephemeral(id, token, "This verification request has ended.")
                .await;
            self.retire_vault_card(&card, "Verification request ended.")
                .await;
            return true;
        }
        if card.user_id != user_id {
            self.reply_vault_ephemeral(
                id,
                token,
                "Only the person who started this verification request can enter the code.",
            )
            .await;
            return true;
        }
        let code = Self::vault_modal_code(payload);
        if code.is_empty() {
            self.reply_vault_ephemeral(id, token, "Enter a verification code to continue.")
                .await;
            return true;
        }
        // Single-use: remove before invoking the callback so a duplicate submit is refused.
        if self.vault_code_cards().remove(card_token).is_none() {
            self.reply_vault_ephemeral(id, token, "This verification request has ended.")
                .await;
            return true;
        }
        let accepted = (card.submit)(code.clone());
        drop(code);
        let notice = if accepted {
            "Verification code submitted."
        } else {
            "This verification request ended."
        };
        self.reply_vault_ephemeral(id, token, notice).await;
        self.retire_vault_card(&card, notice).await;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modal_submit_extracts_trimmed_code_from_action_rows() {
        let payload = json!({
            "type": 5,
            "data": {
                "custom_id": "hermes_vault_code_submit:tok",
                "components": [{
                    "type": 1,
                    "components": [
                        {"type": 3, "custom_id": "other"},
                        {"type": 4, "custom_id": VAULT_CODE_INPUT_ID, "value": "  123456  "},
                    ],
                }],
            },
        });
        assert_eq!(DiscordPlatform::vault_modal_code(&payload), "123456");
        assert!(expiry_after(0.0) <= Instant::now());
        assert!(truncate_chars("abcdef", 4) == "abc…");
    }
}

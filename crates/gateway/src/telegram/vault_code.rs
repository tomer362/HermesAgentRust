//! Telegram browser-vault one-time-code prompt.
//!
//! Ports `plugins/platforms/telegram/telegram_vault_code.py`: Telegram has no private modal, so
//! the gateway posts a ForceReply card and the author's next reply in that chat (or any reply to
//! the card) is taken off the inbound path before batching or the agent sees it. The bot deletes
//! the reply, hands the trimmed code only to the `submit` callback, retires the card and never
//! includes the code in API payloads, decisions, edits or logs. Late replies to ended cards are
//! still swallowed; other members in a group are ordinary chat.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::TelegramPlatform;
use crate::authz::is_authorized_with_config;
use crate::platform::{SendErrorKind, SendResult};

const HINT_LIMIT: usize = 300;
const PLACEHOLDER_LIMIT: usize = 64;
const RETIRED_MAX: usize = 512;

/// Submit callback receiving the trimmed one-time code.
pub type VaultCodeSubmit = Arc<dyn Fn(String) -> bool + Send + Sync>;

/// Injectable clock for deterministic expiry tests.
pub type VaultCodeClock = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(Clone)]
pub(super) struct CodeReply {
    submit: VaultCodeSubmit,
    user_id: String,
    chat_id: String,
    prompt_message_id: String,
    prompt_text: String,
    expires_at_ms: u64,
    seq: u64,
}

fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn default_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn expiry_ms(timeout_secs: f64, now_ms: u64) -> u64 {
    if !timeout_secs.is_finite() || timeout_secs <= 0.0 {
        return now_ms;
    }
    let secs = timeout_secs.min(24.0 * 3600.0);
    now_ms.saturating_add((secs * 1000.0).round() as u64)
}

fn numeric_id_json(id: &str) -> Value {
    id.parse::<i64>()
        .map_or_else(|_| json!(id), |value| json!(value))
}

impl TelegramPlatform {
    fn vault_replies(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), CodeReply>> {
        self.vault_code_replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn vault_retired(&self) -> std::sync::MutexGuard<'_, VecDeque<((String, String), String)>> {
        self.vault_code_retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn vault_now_ms(&self) -> u64 {
        (self.vault_clock_ms)()
    }

    /// Number of live vault-code prompt cards (test/debug helper).
    pub fn live_vault_code_count(&self) -> usize {
        self.vault_replies().len()
    }

    fn retire_reply(&self, key: &(String, String), user_id: &str) {
        let mut retired = self.vault_retired();
        if retired.iter().any(|(existing, _)| existing == key) {
            return;
        }
        retired.push_back((key.clone(), user_id.to_owned()));
        while retired.len() > RETIRED_MAX {
            retired.pop_front();
        }
    }

    fn pop_live_reply(&self, key: &(String, String)) -> Option<CodeReply> {
        let reply = self.vault_replies().remove(key)?;
        self.retire_reply(key, &reply.user_id);
        Some(reply)
    }

    async fn mark_vault_code_card(&self, reply: &CodeReply, notice: &str) {
        let text = format!("{}\n\n{notice}", reply.prompt_text.trim_end());
        let body = json!({
            "chat_id": reply.chat_id,
            "message_id": numeric_id_json(&reply.prompt_message_id),
            "text": text,
            "parse_mode": "HTML",
            "reply_markup": {"inline_keyboard": []},
        });
        if let Err(error) = self
            .call("editMessageText", &body, Duration::from_secs(15))
            .await
        {
            let description = error.description.to_ascii_lowercase();
            if !description.contains("not modified") {
                eprintln!(
                    "[telegram] vault code card edit failed: {}",
                    super::redact(&error.to_string(), self.token())
                );
            }
        }
    }

    async fn vault_code_notice(&self, chat_id: &str, prompt_message_id: &str, text: &str) {
        let body = json!({
            "chat_id": chat_id,
            "text": text,
            "reply_to_message_id": numeric_id_json(prompt_message_id),
        });
        if let Err(error) = self
            .call("sendMessage", &body, Duration::from_secs(15))
            .await
        {
            eprintln!(
                "[telegram] vault code notice failed: {}",
                super::redact(&error.to_string(), self.token())
            );
        }
    }

    /// Retire expired live cards, moving them to the bounded retired set so a late reply is still
    /// swallowed and never becomes chat text. Returns how many cards were retired.
    pub async fn retire_expired_vault_cards(&self) -> usize {
        let now = self.vault_now_ms();
        let expired: Vec<((String, String), CodeReply)> = {
            let mut replies = self.vault_replies();
            let keys: Vec<(String, String)> = replies
                .iter()
                .filter(|(_, reply)| now >= reply.expires_at_ms)
                .map(|(key, _)| key.clone())
                .collect();
            let mut retired = Vec::new();
            for key in keys {
                if let Some(reply) = replies.remove(&key) {
                    retired.push((key, reply));
                }
            }
            retired
        };
        for (key, reply) in &expired {
            self.retire_reply(key, &reply.user_id);
        }
        for (_, reply) in &expired {
            self.mark_vault_code_card(reply, "This code request has ended; nothing was entered.")
                .await;
        }
        expired.len()
    }

    /// Send the ForceReply one-time-code card bound to `submit`; only the author's reply answers it.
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
        let _ = self.retire_expired_vault_cards().await;
        let site_html = html_escape(site);
        let mut text = format!(
            "<b>🔐 Verification code for {site_html}</b>\nReply to this message with the code. \
             Hermes deletes your reply right away and enters the code into the page; the model \
             never sees it."
        );
        let hint = hint.trim();
        if !hint.is_empty() {
            text.push('\n');
            text.push_str(&html_escape(&truncate_chars(hint, HINT_LIMIT)));
        }
        if chat_id.starts_with('-')
            && let Ok(uid) = user_id.trim().parse::<i64>()
        {
            // ForceReply(selective) opens the reply field only for users the card mentions.
            text = format!("<a href=\"tg://user?id={uid}\">\u{2063}</a>{text}");
        }
        let body_markup = json!({
            "force_reply": true,
            "selective": true,
            "input_field_placeholder": truncate_chars("One-time code", PLACEHOLDER_LIMIT),
        });
        let mut body = json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "HTML",
            "reply_markup": body_markup,
        });
        super::apply_topic_fields_json(&mut body, metadata);
        match self
            .call("sendMessage", &body, Duration::from_secs(30))
            .await
        {
            Ok(message) => {
                let Some(message_id) = super::result_message_id(message) else {
                    return SendResult::failed(
                        "Telegram message response missing id",
                        SendErrorKind::Unknown,
                    );
                };
                let now = self.vault_now_ms();
                let seq = self
                    .next_prompt_id
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let reply = CodeReply {
                    submit,
                    user_id: user_id.to_owned(),
                    chat_id: chat_id.to_owned(),
                    prompt_message_id: message_id.clone(),
                    prompt_text: text,
                    expires_at_ms: expiry_ms(timeout_secs, now),
                    seq,
                };
                self.vault_replies()
                    .insert((chat_id.to_owned(), message_id.clone()), reply);
                SendResult::ok(Some(message_id))
            }
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    fn vault_message_authorized(&self, message: &Value) -> bool {
        let Some(event) = super::message_event(message) else {
            return false;
        };
        let pairing = self.pairing_store();
        is_authorized_with_config(
            &event.source,
            &super::authz_names(),
            pairing.as_ref(),
            &|name| self.env_for_authz(name),
            self.config.as_ref(),
        )
    }

    fn match_vault_code_card(
        &self,
        message: &Value,
        chat_id: &str,
        user_id: &str,
    ) -> (Option<(String, String)>, bool) {
        let now = self.vault_now_ms();
        let replied_to = message
            .get("reply_to_message")
            .and_then(|reply| super::id_text(reply.get("message_id")));
        if let Some(replied_to) = replied_to {
            let key = (chat_id.to_owned(), replied_to);
            if let Some(reply) = self.vault_replies().get(&key)
                && reply.user_id == user_id
            {
                if now < reply.expires_at_ms {
                    return (Some(key), false);
                }
                return (None, true);
            }
            if self
                .vault_retired()
                .iter()
                .any(|(retired_key, owner)| retired_key == &key && owner == user_id)
            {
                return (None, true);
            }
        }
        if message
            .get("chat")
            .and_then(|chat| chat.get("type"))
            .and_then(Value::as_str)
            != Some("private")
        {
            return (None, false);
        }
        let live = self
            .vault_replies()
            .iter()
            .filter(|((card_chat, _), reply)| {
                card_chat == chat_id && reply.user_id == user_id && now < reply.expires_at_ms
            })
            .max_by_key(|(_, reply)| reply.seq)
            .map(|(key, _)| key.clone());
        match live {
            Some(key) => (Some(key), false),
            None => (None, false),
        }
    }

    /// Consume an inbound text that answers a vault-code card (live or ended). The reply is
    /// deleted, the code goes only to the submit callback, and the message never becomes a turn.
    pub async fn consume_vault_code_reply(&self, message: &Value) -> bool {
        let Some(text) = message.get("text").and_then(Value::as_str) else {
            return false;
        };
        if text.is_empty() || text.trim_start().starts_with('/') {
            return false;
        }
        if !self.vault_message_authorized(message) {
            return false;
        }
        let Some(chat_id) = message
            .get("chat")
            .and_then(|chat| super::id_text(chat.get("id")))
        else {
            return false;
        };
        let user_id = message
            .get("from")
            .and_then(|user| super::id_text(user.get("id")))
            .unwrap_or_default();
        let _ = self.retire_expired_vault_cards().await;
        let (key, to_ended_card) = self.match_vault_code_card(message, &chat_id, &user_id);
        let reply = key.as_ref().and_then(|key| self.pop_live_reply(key));
        if reply.is_none() && !to_ended_card {
            return false;
        }
        let message_id = message
            .get("message_id")
            .and_then(|id| super::id_text(Some(id)))
            .unwrap_or_default();
        let deleted = self
            .call(
                "deleteMessage",
                &json!({
                    "chat_id": chat_id,
                    "message_id": numeric_id_json(&message_id),
                }),
                Duration::from_secs(15),
            )
            .await
            .is_ok();
        let mut code = text.trim().to_owned();
        let accepted = reply
            .as_ref()
            .is_some_and(|reply| !code.is_empty() && (reply.submit)(code.clone()));
        code.clear();
        if let Some(reply) = &reply {
            let notice = if accepted {
                "✓ Code submitted"
            } else {
                "This code request has ended; nothing was entered."
            };
            self.mark_vault_code_card(reply, notice).await;
        }
        let prompt_message_id = reply
            .as_ref()
            .map(|reply| reply.prompt_message_id.clone())
            .or_else(|| {
                message
                    .get("reply_to_message")
                    .and_then(|reply| super::id_text(reply.get("message_id")))
            })
            .unwrap_or_default();
        if !deleted {
            self.vault_code_notice(
                &chat_id,
                &prompt_message_id,
                "Couldn't delete your reply here. Please delete it yourself.",
            )
            .await;
        }
        if !accepted {
            self.vault_code_notice(
                &chat_id,
                &prompt_message_id,
                "This code request has ended; nothing was entered.",
            )
            .await;
        }
        true
    }
}

pub(super) fn default_vault_clock() -> VaultCodeClock {
    Arc::new(default_clock_ms)
}

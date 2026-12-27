//! Slack browser-vault one-time verification code card.
//!
//! Ports `plugins/platforms/slack/adapter_vault_code.py`: the card button opens a private modal
//! for the turn's author in the workspace the card was posted to, and the submitted code goes
//! only to the `submit` callback — never posted, echoed, logged or recorded in decisions.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::SlackPlatform;
use crate::platform::{SendErrorKind, SendResult};

pub const VAULT_CODE_OPEN_ACTION: &str = "hermes_vault_code_open";
pub const VAULT_CODE_VIEW_CALLBACK: &str = "hermes_vault_code_submit";
pub const VAULT_CODE_BLOCK_ID: &str = "hermes_vault_code_block";
pub const VAULT_CODE_INPUT_ACTION: &str = "hermes_vault_code_value";
const HINT_LIMIT: usize = 300;
const MODAL_TITLE_LIMIT: usize = 24;
const REQUESTS_MAX: usize = 200;

/// Submit callback receiving the trimmed one-time code.
pub type VaultCodeSubmit = Arc<dyn Fn(String) -> bool + Send + Sync>;

#[derive(Clone)]
pub(super) struct VaultCodeCard {
    pub submit: VaultCodeSubmit,
    pub user_id: String,
    pub team_id: String,
    pub site: String,
    pub channel_id: String,
    pub message_ts: String,
    pub text: String,
    pub expires_at: Instant,
}

fn mrkdwn_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

impl SlackPlatform {
    fn vault_code_cards(&self) -> std::sync::MutexGuard<'_, HashMap<String, VaultCodeCard>> {
        self.vault_code_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Send the "Enter verification code" card bound to `submit`; only the author may open it.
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
        let team_id = self.metadata_team_id(metadata);
        let site_escaped = mrkdwn_escape(site);
        let mut body = format!(
            "Click the button below to enter your one-time verification code for {site_escaped} privately."
        );
        if !hint.trim().is_empty() {
            body.push('\n');
            body.push_str(&mrkdwn_escape(&truncate_chars(hint, HINT_LIMIT)));
        }
        let text = truncate_chars(
            &format!("*Verification code for {site_escaped}*\n{body}"),
            3000,
        );
        let blocks = vec![
            json!({"type": "section", "text": {"type": "mrkdwn", "text": text}}),
            json!({
                "type": "actions",
                "elements": [{
                    "type": "button",
                    "text": {"type": "plain_text", "text": "Enter code", "emoji": true},
                    "style": "primary",
                    "action_id": VAULT_CODE_OPEN_ACTION,
                    "value": token,
                }],
            }),
        ];
        let chat = self.dm_target(chat_id, Some(&team_id)).await;
        let result = self
            .post_interactive_blocks(&chat, "Verification code request", blocks, metadata)
            .await;
        match result {
            Ok(payload) => {
                let Some(message_ts) = super::id_text(payload.get("ts")) else {
                    return SendResult::failed(
                        "No message timestamp returned",
                        SendErrorKind::Unknown,
                    );
                };
                let card = VaultCodeCard {
                    submit,
                    user_id: user_id.to_owned(),
                    team_id: team_id.clone(),
                    site: site.to_owned(),
                    channel_id: payload
                        .get("channel")
                        .and_then(Value::as_str)
                        .filter(|channel| !channel.is_empty())
                        .map_or_else(|| chat.clone(), str::to_owned),
                    message_ts: message_ts.clone(),
                    text,
                    expires_at: Instant::now() + Duration::from_secs_f64(timeout_secs.max(0.0)),
                };
                {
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
                }
                SendResult::ok(Some(message_ts))
            }
            Err(error) => {
                eprintln!(
                    "[slack] send_vault_code_prompt failed: {}",
                    super::redact(&error.to_string(), &self.secrets())
                );
                Self::failure(&error)
            }
        }
    }

    fn live_vault_code_card(&self, token: &str) -> Option<VaultCodeCard> {
        let card = self.vault_code_cards().get(token).cloned()?;
        if Instant::now() >= card.expires_at {
            return None;
        }
        Some(card)
    }

    fn vault_code_author_matches(card: &VaultCodeCard, user_id: &str, team_id: &str) -> bool {
        user_id == card.user_id
            && (card.team_id.is_empty() || team_id.is_empty() || team_id == card.team_id)
    }

    async fn retire_vault_code_card(&self, token: &str, ended: bool) {
        let Some(card) = self.vault_code_cards().remove(token) else {
            return;
        };
        let notice = if ended {
            "Verification code request ended."
        } else {
            "Verification code submitted."
        };
        self.remember_channel_team(&card.channel_id, &card.team_id);
        self.finalize_interactive_message(
            &card.channel_id,
            &card.message_ts,
            &card.text,
            notice,
            "Verification code request",
        )
        .await;
    }

    async fn post_vault_ephemeral(
        &self,
        card: Option<&VaultCodeCard>,
        channel_id: &str,
        user_id: &str,
        team_id: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) {
        let _ = card;
        let resolved_team = if team_id.is_empty() {
            self.resolve_team_id(&Value::Null, &Value::Null)
        } else {
            team_id.to_owned()
        };
        let token = self.token_for_team(Some(&resolved_team));
        let mut body = json!({
            "channel": channel_id,
            "user": user_id,
            "text": text,
        });
        if let Some(thread_ts) = thread_ts.filter(|ts| !ts.is_empty()) {
            body["thread_ts"] = json!(thread_ts);
        }
        let _ = self
            .call_api("chat.postEphemeral", &token, &body, Duration::from_secs(15))
            .await;
    }

    /// Handle the card's "Enter code" button: author only, opens the private modal.
    pub async fn handle_vault_code_open(&self, body: &Value, action: &Value) -> Option<Value> {
        let team_id = self.resolve_team_id(&Value::Null, body);
        let token = action.get("value").and_then(Value::as_str).unwrap_or("");
        let channel_id = body
            .get("channel")
            .and_then(|channel| channel.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let message = body.get("message").cloned().unwrap_or(Value::Null);
        let thread_ts = message.get("thread_ts").and_then(Value::as_str);
        let user_id = body
            .get("user")
            .and_then(|user| user.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let card = self.live_vault_code_card(token);
        let refusal = match card.as_ref() {
            None => Some(("ended", "This verification request has ended.")),
            Some(card) if !Self::vault_code_author_matches(card, user_id, &team_id) => Some((
                "not_author",
                "Only the person who started this verification request can enter the code.",
            )),
            Some(_) => None,
        };
        if let Some((kind, text)) = refusal {
            self.post_vault_ephemeral(
                card.as_ref(),
                channel_id,
                user_id,
                &team_id,
                text,
                thread_ts,
            )
            .await;
            return Some(json!({"kind": "vault_code_open", "refused": kind}));
        }
        let card = card?;
        let effective_team = if card.team_id.is_empty() {
            team_id.clone()
        } else {
            card.team_id.clone()
        };
        let site = mrkdwn_escape(&card.site);
        let view = json!({
            "type": "modal",
            "callback_id": VAULT_CODE_VIEW_CALLBACK,
            "private_metadata": token,
            "title": {
                "type": "plain_text",
                "text": truncate_chars("Verification code", MODAL_TITLE_LIMIT),
            },
            "submit": {
                "type": "plain_text",
                "text": truncate_chars("Submit", MODAL_TITLE_LIMIT),
            },
            "blocks": [{
                "type": "input",
                "block_id": VAULT_CODE_BLOCK_ID,
                "label": {
                    "type": "plain_text",
                    "text": truncate_chars(&format!("Enter the code for {site}"), 2000),
                },
                "element": {
                    "type": "plain_text_input",
                    "action_id": VAULT_CODE_INPUT_ACTION,
                    "max_length": 32,
                },
            }],
        });
        let resolved_team = if effective_team.is_empty() {
            self.resolve_team_id(&Value::Null, body)
        } else {
            effective_team
        };
        let api_token = self.token_for_team(Some(&resolved_team));
        let api_body = json!({
            "trigger_id": body.get("trigger_id").and_then(Value::as_str).unwrap_or(""),
            "view": view,
        });
        if let Err(error) = self
            .call_api("views.open", &api_token, &api_body, Duration::from_secs(15))
            .await
        {
            eprintln!(
                "[slack] Could not open the vault code modal: {}",
                super::redact(&error.to_string(), &self.secrets())
            );
            return Some(json!({"kind": "vault_code_open", "error": "views_open_failed"}));
        }
        Some(json!({"kind": "vault_code_open", "opened": true}))
    }

    /// Handle a `view_submission` payload for the vault-code modal. Returns the Slack ack body
    /// (`{}` on success, `{"response_action":"errors", ...}` on refusal/expiry). The code value is
    /// never returned, logged or stored.
    pub async fn handle_view_submission(&self, payload: &Value) -> Value {
        let view = payload.get("view").cloned().unwrap_or(Value::Null);
        if view.get("callback_id").and_then(Value::as_str) != Some(VAULT_CODE_VIEW_CALLBACK) {
            return json!({});
        }
        let token = view
            .get("private_metadata")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let code = view
            .pointer("/state/values/hermes_vault_code_block/hermes_vault_code_value/value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let user_id = payload
            .get("user")
            .and_then(|user| user.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let team_id = self.resolve_team_id(&Value::Null, payload);
        let card = self.live_vault_code_card(&token);
        let refusal = match card.as_ref() {
            None => Some(("This verification request has ended.", true)),
            Some(card) if !Self::vault_code_author_matches(card, &user_id, &team_id) => Some((
                "Only the person who started this verification request can enter the code.",
                false,
            )),
            Some(_) => None,
        };
        if let Some((message, retire)) = refusal {
            if retire {
                self.retire_vault_code_card(&token, true).await;
            }
            return json!({
                "response_action": "errors",
                "errors": {VAULT_CODE_BLOCK_ID: message},
            });
        }
        let Some(card) = card else {
            return json!({});
        };
        let accepted = !code.is_empty() && (card.submit)(code.clone());
        drop(code);
        if !accepted {
            self.retire_vault_code_card(&token, true).await;
            return json!({
                "response_action": "errors",
                "errors": {VAULT_CODE_BLOCK_ID: "This verification request has ended."},
            });
        }
        self.retire_vault_code_card(&token, false).await;
        json!({})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mrkdwn_escape_and_author_matching() {
        assert_eq!(mrkdwn_escape("a<b>&c"), "a&lt;b&gt;&amp;c");
        let card = VaultCodeCard {
            submit: Arc::new(|_| true),
            user_id: "U1".to_owned(),
            team_id: "T1".to_owned(),
            site: "example.com".to_owned(),
            channel_id: "C1".to_owned(),
            message_ts: "1.2".to_owned(),
            text: String::new(),
            expires_at: Instant::now() + Duration::from_secs(10),
        };
        assert!(SlackPlatform::vault_code_author_matches(&card, "U1", "T1"));
        assert!(!SlackPlatform::vault_code_author_matches(&card, "U2", "T1"));
        assert!(!SlackPlatform::vault_code_author_matches(&card, "U1", "T2"));
    }
}

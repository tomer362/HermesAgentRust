//! Bot-to-bot chains in Bot Mode: runtime-owned hop count, identical-ask dedupe and reply rule.
//!
//! Bounded port of upstream `agent/bot_chain.py`: a human message starts a chain; every
//! `message_agent` call inside a bot-authored turn is another hop (a fan-out is one call); past
//! `gateway.bot_loop_guard.max_hops` a send is refused; the same ask to the same recipient in one
//! chain is refused as a duplicate; and with `bot_replies_expect_reply` false a reply to the bot
//! whose message started the turn is notify-only and ends the exchange. A definite no-send
//! releases its ask and hop so a retry is neither a duplicate nor a new hop.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::author::{TurnAuthor, bot_author_id};
use super::dm::SenderContext;
use super::relay::{RemoteTargetMatch, read_remote_roster, resolve_remote_target};
use super::roster::{BotRoster, NO_REPLY_MARKER};

#[derive(Clone, Debug, PartialEq)]
pub struct BotChainSettings {
    pub enabled: bool,
    pub max_hops: u32,
    pub bot_replies_expect_reply: bool,
    pub cooldown_seconds: f64,
}

impl Default for BotChainSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_hops: 4,
            bot_replies_expect_reply: false,
            cooldown_seconds: 600.0,
        }
    }
}

fn coerce_bool(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        _ => default,
    }
}

fn positive_f64(value: Option<&Value>, default: f64) -> f64 {
    match value {
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(default),
        Some(Value::String(text)) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(default),
        _ => default,
    }
}

fn positive_u32(value: Option<&Value>, default: u32) -> u32 {
    let raw = positive_f64(value, default as f64);
    if raw >= 1.0 && raw == raw.trunc() && raw <= u32::MAX as f64 {
        raw as u32
    } else {
        default
    }
}

impl BotChainSettings {
    pub fn from_config(config: &Value) -> Self {
        let defaults = Self::default();
        let block = config
            .get("gateway")
            .and_then(|gateway| gateway.get("bot_loop_guard"))
            .or_else(|| config.get("bot_loop_guard"));
        let Some(block) = block.and_then(Value::as_object) else {
            return defaults;
        };
        let get = |key: &str| block.get(key);
        Self {
            enabled: coerce_bool(get("enabled"), defaults.enabled),
            max_hops: positive_u32(get("max_hops"), defaults.max_hops),
            bot_replies_expect_reply: coerce_bool(
                get("bot_replies_expect_reply"),
                defaults.bot_replies_expect_reply,
            ),
            cooldown_seconds: positive_f64(get("cooldown_seconds"), defaults.cooldown_seconds),
        }
    }

    /// Read the live profile config (falling back to the install root config when the named
    /// profile has no block so multiplexed installs share the default's bot guard settings).
    pub fn load(profile_home: &Path) -> Self {
        let mut homes = vec![profile_home.to_path_buf()];
        if profile_home
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            == Some("profiles")
            && let Some(root) = profile_home.parent().and_then(Path::parent)
        {
            homes.push(root.to_path_buf());
        }
        for home in homes {
            let Ok(raw) = hermes_config::profile_config::read_config(&home) else {
                continue;
            };
            let Ok(config) = hermes_config::document::parse_document(&raw) else {
                continue;
            };
            if config
                .get("gateway")
                .and_then(|gateway| gateway.get("bot_loop_guard"))
                .is_some()
                || config.get("bot_loop_guard").is_some()
            {
                return Self::from_config(&config);
            }
        }
        Self::default()
    }
}

#[derive(Default)]
struct ChainState {
    hops: u32,
    sent: u32,
    asks: HashSet<(String, String)>,
    no_reply_from: Option<String>,
    updated: f64,
}

/// One `message_agent` call's chain verdict.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChainAdmission {
    pub refusal: Option<String>,
    pub hop: u32,
    pub refused: HashMap<String, String>,
    pub notify_only: HashSet<String>,
    key: String,
    asks: HashMap<String, (String, String)>,
    prior_sent: u32,
}

impl ChainAdmission {
    /// Hop envelope for the delivery author; hop 1 is implicit and omitted.
    pub fn envelope_hops(&self) -> Option<u32> {
        (self.hop > 1).then_some(self.hop)
    }

    pub fn envelope(&self) -> Value {
        match self.envelope_hops() {
            Some(hops) => json!({"hops": hops}),
            None => json!({}),
        }
    }
}

#[derive(Default)]
pub struct BotChain {
    chains: Mutex<HashMap<String, ChainState>>,
}

impl BotChain {
    pub fn new() -> Self {
        Self::default()
    }

    fn sweep(
        &self,
        states: &mut HashMap<String, ChainState>,
        now: f64,
        settings: &BotChainSettings,
    ) {
        states.retain(|_, state| now - state.updated <= settings.cooldown_seconds);
    }

    /// Set the hop this session's turn runs at. A bot-authored turn runs at the hop its envelope
    /// names or one past this side's own count, whichever is higher; a human message resets it.
    pub fn on_turn_start(
        &self,
        session_key: &str,
        author: Option<&TurnAuthor>,
        inbound_text: Option<&str>,
        settings: &BotChainSettings,
        now: f64,
    ) {
        if !settings.enabled {
            return;
        }
        let mut states = self.chains.lock().unwrap_or_else(PoisonError::into_inner);
        self.sweep(&mut states, now, settings);
        match author.filter(|author| author.is_bot) {
            Some(author) => {
                let state = states.entry(session_key.to_owned()).or_default();
                let envelope_hops = author.hops.unwrap_or(0);
                state.hops = (state.hops + 1).max(envelope_hops);
                state.sent = state.sent.max(state.hops);
                state.no_reply_from = inbound_text
                    .filter(|text| text.contains(NO_REPLY_MARKER))
                    .map(|_| author.id.clone());
                state.updated = now;
            }
            None => {
                states.remove(session_key);
            }
        }
    }

    /// Check one `message_agent` call to `recipients` (resolved identities). Admitted recipients
    /// reserve their ask and the call's hop until [`Self::release`].
    pub fn admit_send(
        &self,
        session_key: &str,
        author: Option<&TurnAuthor>,
        recipients: &[String],
        body: &str,
        settings: &BotChainSettings,
        now: f64,
    ) -> ChainAdmission {
        if !settings.enabled {
            return ChainAdmission::default();
        }
        let author = author.filter(|author| author.is_bot);
        let author_id = author.map(|author| author.id.as_str()).unwrap_or("");
        let digest = Sha256::digest(
            body.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .as_bytes(),
        )
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
        let mut states = self.chains.lock().unwrap_or_else(PoisonError::into_inner);
        self.sweep(&mut states, now, settings);
        let state = states.entry(session_key.to_owned()).or_default();
        let bot_turn = state.hops > 0;
        let hop = if bot_turn { state.sent + 1 } else { 1 };
        if hop > settings.max_hops {
            return ChainAdmission {
                refusal: Some(format!(
                    "This bot-to-bot exchange already reached its limit of {} messages (gateway.bot_loop_guard.max_hops), so nothing was sent. Do not retry; finish your turn and tell your user where it stands.",
                    settings.max_hops
                )),
                hop,
                ..ChainAdmission::default()
            };
        }
        let mut admission = ChainAdmission {
            hop,
            key: session_key.to_owned(),
            prior_sent: state.sent,
            ..ChainAdmission::default()
        };
        for recipient in recipients {
            let ask = (recipient.clone(), digest.clone());
            let replying = !author_id.is_empty() && recipient == author_id;
            if replying && state.no_reply_from.as_deref() == Some(author_id) {
                admission.refused.insert(
                    recipient.clone(),
                    "That bot sent you a reply that needs no answer, so this exchange is over. Do not message them again in this turn; tell your user what you learned instead."
                        .to_owned(),
                );
            } else if bot_turn && state.asks.contains(&ask) {
                admission.refused.insert(
                    recipient.clone(),
                    "You already sent this exact message to that bot in this exchange, so it was not sent again. Wait for their answer or say something new."
                        .to_owned(),
                );
            } else {
                state.asks.insert(ask.clone());
                admission.asks.insert(recipient.clone(), ask);
                if replying && !settings.bot_replies_expect_reply {
                    admission.notify_only.insert(recipient.clone());
                }
            }
        }
        if !admission.asks.is_empty() {
            state.sent = state.sent.max(hop);
        }
        state.updated = now;
        admission
    }

    /// Nothing reached `recipient` (a definite no-send): forget its ask, and the call's hop once
    /// no recipient of the call went out.
    pub fn release(
        &self,
        admission: &mut ChainAdmission,
        recipient: &str,
        settings: &BotChainSettings,
        now: f64,
    ) {
        if !settings.enabled {
            return;
        }
        let Some(ask) = admission.asks.remove(recipient) else {
            return;
        };
        let mut states = self.chains.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(state) = states.get_mut(&admission.key) else {
            return;
        };
        state.asks.remove(&ask);
        if admission.asks.is_empty() && state.sent == admission.hop {
            state.sent = admission.prior_sent;
        }
        state.updated = now;
    }

    /// Carry a chain onto a new session id (compression rotation / turn-start recovery).
    pub fn carry_chain(&self, old_session_id: &str, new_session_id: &str) {
        if old_session_id.is_empty()
            || new_session_id.is_empty()
            || old_session_id == new_session_id
        {
            return;
        }
        let mut states = self.chains.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(state) = states.remove(old_session_id)
            && !states.contains_key(new_session_id)
        {
            states.insert(new_session_id.to_owned(), state);
        }
    }

    #[cfg(test)]
    pub fn tracked(&self) -> usize {
        self.chains
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

fn peer_target_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([a-z0-9][a-z0-9_-]{0,63})/([a-zA-Z0-9][a-zA-Z0-9_-]{0,63})$")
            .expect("peer target regex")
    })
}

fn peer_key(
    peer_name: &str,
    peer_profile: &str,
    roster: &BotRoster,
    sender: &SenderContext,
) -> String {
    let author = sender.turn_author.as_ref().filter(|author| author.is_bot);
    if let Some(author) = author {
        let rest = author.id.strip_prefix("bot:").unwrap_or(&author.id);
        if let Some((origin, profile)) = rest.rsplit_once('/')
            && !origin.is_empty()
            && profile.eq_ignore_ascii_case(peer_profile)
            && let Some(peer) = roster.peers.get(&peer_name.to_lowercase())
            && let Ok(url) = reqwest::Url::parse(&peer.url)
            && let Some(host) = url.host_str()
        {
            let host = host.to_ascii_lowercase();
            let origin = origin.to_ascii_lowercase();
            if origin == host || host.split('.').next() == Some(origin.as_str()) {
                return author.id.clone();
            }
        }
    }
    format!("peer:{peer_name}/{peer_profile}").to_ascii_lowercase()
}

fn relay_key(raw_target: &str, sender: &SenderContext) -> Option<String> {
    let remote = read_remote_roster(&sender.profile_home);
    if remote.is_empty() {
        return None;
    }
    match resolve_remote_target(raw_target, &remote) {
        Some(RemoteTargetMatch::Found(row)) => {
            Some(bot_author_id(&row.profile, Some(&row.connection_id)))
        }
        _ => None,
    }
}

/// The author id a turn started by `raw_target` would carry here, resolved in delivery order:
/// a registered peer, then a connection-qualified relay row, then a local bot, then any relay row.
pub fn recipient_key(raw_target: &str, roster: &BotRoster, sender: &SenderContext) -> String {
    let name = raw_target.trim().trim_start_matches('@');
    if let Some(captures) = peer_target_re().captures(name) {
        let peer = captures.get(1).map_or("", |m| m.as_str());
        let profile = captures.get(2).map_or("default", |m| m.as_str());
        return peer_key(peer, profile, roster, sender);
    }
    let lower = name.to_lowercase();
    if roster.peers.contains_key(&lower) {
        return peer_key(&lower, "default", roster, sender);
    }
    if name.contains('@')
        && let Some(key) = relay_key(name, sender)
    {
        return key;
    }
    if let Some(local) = roster.resolve_local_name(name)
        && local != roster.profile_name
    {
        return bot_author_id(&local, None);
    }
    if let Some(key) = relay_key(name, sender) {
        return key;
    }
    format!("unresolved:{}", lower)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::author::parse_turn_author;

    fn settings(overrides: Value) -> BotChainSettings {
        let config = json!({"gateway": {"bot_loop_guard": overrides}});
        BotChainSettings::from_config(&config)
    }

    fn author(value: Value) -> Option<TurnAuthor> {
        parse_turn_author(&value)
    }

    #[test]
    fn settings_parse_defaults_and_overrides() {
        assert_eq!(
            BotChainSettings::from_config(&json!({})),
            BotChainSettings::default()
        );
        let parsed = settings(json!({
            "enabled": "off", "max_hops": 2, "bot_replies_expect_reply": true,
            "cooldown_seconds": "30"
        }));
        assert!(!parsed.enabled);
        assert_eq!(parsed.max_hops, 2);
        assert!(parsed.bot_replies_expect_reply);
        assert_eq!(parsed.cooldown_seconds, 30.0);
        assert_eq!(
            BotChainSettings::from_config(&json!({"gateway": {"bot_loop_guard": {
                "max_hops": 0, "cooldown_seconds": "soon"
            }}})),
            BotChainSettings::default()
        );
    }

    #[test]
    fn hop_cap_applies_to_bot_turns_and_envelope_cannot_lower_it() {
        let chain = BotChain::new();
        let settings = settings(json!({"max_hops": 4, "bot_replies_expect_reply": true}));
        let bot = author(json!({"id": "bot:alpha", "name": "alpha", "is_bot": true}));
        let mut allowed = Vec::new();
        for n in 0..6 {
            chain.on_turn_start("chat", bot.as_ref(), None, &settings, 100.0 + n as f64);
            let admission = chain.admit_send(
                "chat",
                bot.as_ref(),
                &["bot:gamma".to_owned()],
                &format!("msg {n}"),
                &settings,
                100.0 + n as f64,
            );
            allowed.push(admission.refusal.is_none());
        }
        assert_eq!(allowed, vec![true, true, true, false, false, false]);
        // A human message resets the chain.
        chain.on_turn_start("chat", None, None, &settings, 200.0);
        let admission = chain.admit_send(
            "chat",
            None,
            &["bot:gamma".to_owned()],
            "status?",
            &settings,
            200.0,
        );
        assert!(admission.refusal.is_none());
        assert_eq!(admission.envelope(), json!({}));
    }

    #[test]
    fn every_send_in_one_bot_turn_is_another_hop_and_release_refunds_failed_send() {
        let chain = BotChain::new();
        let settings = settings(json!({"max_hops": 2, "bot_replies_expect_reply": true}));
        let bot = author(json!({"id": "bot:alpha", "name": "alpha", "is_bot": true, "hops": 1}));
        chain.on_turn_start("chat", bot.as_ref(), None, &settings, 10.0);
        let mut first = chain.admit_send(
            "chat",
            bot.as_ref(),
            &["bot:gamma".to_owned()],
            "one",
            &settings,
            10.0,
        );
        assert!(first.refusal.is_none());
        assert_eq!(first.envelope(), json!({"hops": 2}));
        let second = chain.admit_send(
            "chat",
            bot.as_ref(),
            &["bot:delta".to_owned()],
            "two",
            &settings,
            10.0,
        );
        assert!(
            second
                .refusal
                .as_deref()
                .is_some_and(|text| text.contains("max_hops"))
        );
        // Release the failed send and retry: still hop 2, not refused as duplicate.
        chain.release(&mut first, "bot:gamma", &settings, 11.0);
        let retry = chain.admit_send(
            "chat",
            bot.as_ref(),
            &["bot:gamma".to_owned()],
            "one",
            &settings,
            11.0,
        );
        assert!(retry.refusal.is_none());
        assert_eq!(retry.hop, 2);
    }

    #[test]
    fn duplicate_ask_and_notify_only_reply_rule() {
        let chain = BotChain::new();
        let settings = settings(json!({"bot_replies_expect_reply": false}));
        let alpha = author(json!({"id": "bot:alpha", "name": "alpha", "is_bot": true}));
        let beta = author(json!({"id": "bot:beta", "name": "beta", "is_bot": true}));
        chain.on_turn_start("alpha", alpha.as_ref(), None, &settings, 1.0);
        assert!(
            chain
                .admit_send(
                    "alpha",
                    alpha.as_ref(),
                    &["bot:gamma".to_owned()],
                    "status?",
                    &settings,
                    1.0
                )
                .refusal
                .is_none()
        );
        let duplicate = chain.admit_send(
            "alpha",
            alpha.as_ref(),
            &["bot:gamma".to_owned()],
            "  status?  ",
            &settings,
            2.0,
        );
        assert!(
            duplicate
                .refused
                .get("bot:gamma")
                .is_some_and(|text| text.contains("already sent"))
        );
        // beta replies to alpha (the message that started beta's turn); reply is notify-only.
        chain.on_turn_start("beta", alpha.as_ref(), Some("hi"), &settings, 3.0);
        let reply = chain.admit_send(
            "beta",
            alpha.as_ref(),
            &["bot:alpha".to_owned()],
            "thanks",
            &settings,
            3.0,
        );
        assert!(reply.refusal.is_none());
        assert!(reply.refused.is_empty());
        assert!(reply.notify_only.contains("bot:alpha"));
        // Alpha received beta's notify-only reply: messaging beta back is refused, another bot is ok.
        let envelope = reply.envelope();
        chain.on_turn_start(
            "alpha",
            beta.as_ref(),
            Some(&format!("{NO_REPLY_MARKER} thanks")),
            &settings,
            4.0,
        );
        let back = chain.admit_send(
            "alpha",
            beta.as_ref(),
            &["bot:beta".to_owned()],
            "one more",
            &settings,
            4.0,
        );
        assert!(
            back.refused
                .get("bot:beta")
                .is_some_and(|text| text.contains("needs no answer"))
        );
        assert_eq!(envelope, json!({"hops": 2}));
        assert!(
            chain
                .admit_send(
                    "alpha",
                    beta.as_ref(),
                    &["bot:gamma".to_owned()],
                    "fyi",
                    &settings,
                    4.0
                )
                .refused
                .is_empty()
        );
    }

    #[test]
    fn carry_chain_moves_state_to_new_session_and_disabled_admits_all() {
        let chain = BotChain::new();
        let settings = settings(json!({"max_hops": 2}));
        let bot = author(json!({"id": "bot:alpha", "name": "alpha", "is_bot": true, "hops": 1}));
        chain.on_turn_start("parent", bot.as_ref(), None, &settings, 1.0);
        assert!(
            chain
                .admit_send(
                    "parent",
                    bot.as_ref(),
                    &["bot:gamma".to_owned()],
                    "x",
                    &settings,
                    1.0
                )
                .refusal
                .is_none()
        );
        chain.carry_chain("parent", "child");
        let blocked = chain.admit_send(
            "child",
            bot.as_ref(),
            &["bot:delta".to_owned()],
            "y",
            &settings,
            2.0,
        );
        assert!(blocked.refusal.is_some());
        assert_eq!(chain.tracked(), 1);
        let disabled = BotChainSettings {
            enabled: false,
            max_hops: 1,
            ..BotChainSettings::default()
        };
        let admission = chain.admit_send(
            "child",
            bot.as_ref(),
            &["bot:delta".to_owned()],
            "same",
            &disabled,
            3.0,
        );
        assert_eq!(admission, ChainAdmission::default());
    }
}

//! Discord bot-tag debounce continuations.
//!
//! Ports `_record_bot_tag_debounce` / `_is_bot_tag_debounce_continuation` from upstream
//! `plugins/platforms/discord/adapter.py`: a bot-authored message that @-mentions this bot opens
//! a short sender-scoped window in which that bot's unmentioned follow-up chunks are admitted.
//! Each admitted continuation re-arms the window so multi-message bot handoffs coalesce, while
//! the gateway's bot-loop guard remains the outer bound.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{is_automated, self_mentioned};

const DEFAULT_TEXT_BATCH_DELAY_SECONDS: f64 = 0.6;
const DEFAULT_TEXT_BATCH_SPLIT_DELAY_SECONDS: f64 = 2.0;

/// Parse a non-negative finite delay knob (`None`/invalid keeps `default`).
pub fn parse_delay_seconds(value: Option<&Value>, default: f64) -> f64 {
    match value {
        None => default,
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .unwrap_or(default),
        Some(Value::String(text)) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .unwrap_or(default),
        _ => default,
    }
}

pub fn default_text_batch_delays() -> (f64, f64) {
    (
        DEFAULT_TEXT_BATCH_DELAY_SECONDS,
        DEFAULT_TEXT_BATCH_SPLIT_DELAY_SECONDS,
    )
}

#[derive(Debug, Clone)]
pub struct BotTagDebounce {
    delay_seconds: f64,
    split_delay_seconds: f64,
    until: HashMap<String, Instant>,
}

impl Default for BotTagDebounce {
    fn default() -> Self {
        let (delay, split) = default_text_batch_delays();
        Self::new(delay, split)
    }
}

impl BotTagDebounce {
    pub fn new(delay_seconds: f64, split_delay_seconds: f64) -> Self {
        Self {
            delay_seconds,
            split_delay_seconds,
            until: HashMap::new(),
        }
    }

    fn window(&self) -> Duration {
        Duration::from_secs_f64(self.delay_seconds.max(self.split_delay_seconds).max(0.0))
    }

    fn key(message: &Value) -> String {
        let channel = message
            .get("channel_id")
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let author = message
            .get("author")
            .and_then(|author| author.get("id"))
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        format!("{channel}:{author}")
    }

    /// Open/re-open the continuation window for a bot-authored tag (`_record_bot_tag_debounce`).
    pub fn record(&mut self, message: &Value, bot_id: &str, now: Instant) {
        if self.delay_seconds <= 0.0 || !is_automated(message) || !self_mentioned(message, bot_id) {
            return;
        }
        if self.until.len() >= 1000 && !self.until.contains_key(&Self::key(message)) {
            let oldest = self
                .until
                .iter()
                .min_by_key(|(_, until)| **until)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                self.until.remove(&oldest);
            }
        }
        self.until.insert(Self::key(message), now + self.window());
    }

    /// Whether an unmentioned bot-authored chunk belongs to a recent tag; a hit re-arms.
    pub fn is_continuation(&mut self, message: &Value, now: Instant) -> bool {
        if self.delay_seconds <= 0.0 || !is_automated(message) {
            return false;
        }
        let key = Self::key(message);
        match self.until.get(&key).copied() {
            Some(until) if until > now => {
                self.until.insert(key, now + self.window());
                true
            }
            Some(_) => {
                self.until.remove(&key);
                false
            }
            None => false,
        }
    }

    pub fn active_until(&self, message: &Value) -> Option<Instant> {
        self.until.get(&Self::key(message)).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bot_message(id: &str, content: &str) -> Value {
        json!({
            "id": id,
            "channel_id": "500",
            "content": content,
            "type": 0,
            "author": {"id": "300", "username": "peer", "bot": true},
        })
    }

    #[test]
    fn tag_opens_window_and_continuations_rearm_until_expiry() {
        let mut debounce = BotTagDebounce::new(1.0, 2.0);
        let now = Instant::now();
        let tagged = bot_message("1", "<@1100> handoff");
        debounce.record(&tagged, "1100", now);
        assert_eq!(
            debounce.active_until(&tagged),
            Some(now + Duration::from_secs(2))
        );

        // An unmentioned chunk from the same bot inside the window is admitted and re-arms.
        let chunk = bot_message("2", "continuation chunk");
        let mid = now + Duration::from_millis(1500);
        assert!(debounce.is_continuation(&chunk, mid));
        assert_eq!(
            debounce.active_until(&chunk),
            Some(mid + Duration::from_secs(2))
        );

        // A different author or channel is isolated by the sender-scoped key.
        let mut other = bot_message("3", "other");
        other["author"]["id"] = json!("301");
        assert!(!debounce.is_continuation(&other, mid));

        // Once the window lapses, no continuation is admitted.
        assert!(!debounce.is_continuation(&chunk, mid + Duration::from_secs(3)));
    }

    #[test]
    fn human_messages_and_zero_delay_do_not_open_a_window() {
        let mut debounce = BotTagDebounce::new(0.6, 2.0);
        let now = Instant::now();
        let human = json!({
            "id": "1", "channel_id": "500", "content": "<@1100> hi",
            "author": {"id": "200", "username": "ann", "bot": false},
        });
        debounce.record(&human, "1100", now);
        assert!(debounce.active_until(&human).is_none());
        assert!(!debounce.is_continuation(&bot_message("2", "chunk"), now));

        let mut disabled = BotTagDebounce::new(0.0, 2.0);
        let tagged = bot_message("3", "<@1100> tag");
        disabled.record(&tagged, "1100", now);
        assert!(disabled.active_until(&tagged).is_none());
        assert!(!disabled.is_continuation(&tagged, now));
    }

    #[test]
    fn delays_parse_from_config_values() {
        assert_eq!(parse_delay_seconds(None, 0.6), 0.6);
        assert_eq!(parse_delay_seconds(Some(&json!(0)), 0.6), 0.0);
        assert_eq!(parse_delay_seconds(Some(&json!("1.5")), 0.6), 1.5);
        assert_eq!(parse_delay_seconds(Some(&json!(-1)), 0.6), 0.6);
        assert_eq!(parse_delay_seconds(Some(&json!("nan")), 0.6), 0.6);
    }
}

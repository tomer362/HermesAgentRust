//! Telegram live gate refresh from the owning profile's `config.yaml`
//! (upstream `plugins/platforms/telegram/telegram_live_gates.py`).
//!
//! The adapter copies its gate lists at connect time. [`TelegramLiveGates`] holds the gate keys
//! reloaded through [`crate::live_config::LiveConfigWatch`] so an edited allowlist or channel
//! prompt reaches the next inbound update without a reconnect. Keys absent from a reloaded
//! platform block are cleared (upstream `extra.pop(key, None)`), matching Discord's live gates.

use std::collections::BTreeMap;

use serde_json::Value;

/// Gate keys refreshed live (upstream `_LIVE_GATE_EXTRA_KEYS` plus the allowlist names the Rust
/// authz layer reads and per-channel prompts).
pub const LIVE_GATE_KEYS: &[&str] = &[
    "allow_from",
    "group_allow_from",
    "allowed_users",
    "group_allowed_users",
    "allow_all_users",
    "allowed_chats",
    "group_allowed_chats",
    "allowed_topics",
    "ignored_threads",
    "free_response_chats",
    "free_response_topics",
    "require_mention",
    "mention_patterns",
    "bots_require_mention",
    "allow_bots",
    "channel_prompts",
];

/// Whether *key* is owned by the live gate snapshot.
pub fn is_live_gate_key(key: &str) -> bool {
    LIVE_GATE_KEYS.contains(&key)
}

/// Reloaded Telegram platform `extra` snapshot backing the live gates.
#[derive(Debug, Clone, Default)]
pub struct TelegramLiveGates {
    extra: BTreeMap<String, Value>,
}

impl TelegramLiveGates {
    pub fn from_extra(extra: &BTreeMap<String, Value>) -> Self {
        Self {
            extra: extra.clone(),
        }
    }

    /// Value of a gate key; `None` means the reloaded config removed the key.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.extra.get(key)
    }

    /// Per-channel prompt from the reloaded config's `channel_prompts`.
    pub fn channel_prompt(&self, channel_id: &str, parent_id: Option<&str>) -> Option<String> {
        crate::channel_config::resolve_channel_prompt(&self.extra, channel_id, parent_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gate_keys_cover_upstream_allowlists_and_prompts() {
        for key in [
            "allow_from",
            "group_allow_from",
            "allowed_chats",
            "group_allowed_chats",
            "allowed_topics",
            "allow_bots",
            "channel_prompts",
        ] {
            assert!(is_live_gate_key(key), "{key}");
        }
        assert!(!is_live_gate_key("token"));
    }

    #[test]
    fn snapshot_exposes_present_and_missing_gate_keys() {
        let extra = BTreeMap::from([
            ("allowed_chats".to_owned(), json!(["-100"])),
            (
                "channel_prompts".to_owned(),
                json!({"-100": "Research mode"}),
            ),
        ]);
        let gates = TelegramLiveGates::from_extra(&extra);
        assert_eq!(gates.get("allowed_chats"), Some(&json!(["-100"])));
        assert_eq!(gates.get("allow_bots"), None);
        assert_eq!(
            gates.channel_prompt("-100", None).as_deref(),
            Some("Research mode")
        );
        assert_eq!(gates.channel_prompt("-200", None), None);
    }
}

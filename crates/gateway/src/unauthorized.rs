//! Owner-side signalling for unauthorized inbound senders (upstream
//! `gateway/run_inbound_unauthorized.py::UnauthorizedOwnerNotifier` and `unauthorized_owner_hint`).
//!
//! The stranger gets no reply under the `ignore` behavior. The owner can fix a mistyped allowlist,
//! so the first dropped DM from each `(platform, user_id)` per gateway process is surfaced once in
//! the platform's home channel (never in the stranger's own chat), with a sanitized sender name.

use std::collections::VecDeque;

use crate::authz::AuthzNames;
use crate::platform::SessionSource;

/// Distinct `(platform, user_id)` senders remembered per process.
pub const MAX_SEEN_SENDERS: usize = 2048;
const MAX_SENDER_NAME_CHARS: usize = 64;

/// One-line hint for the log and home channel: who was dropped and how to let them in.
pub fn owner_hint(
    platform: &str,
    source: &SessionSource,
    names: &AuthzNames,
    profile_root: &std::path::Path,
) -> String {
    let user_id = source.user_id.as_deref().unwrap_or_default();
    let raw_name = source.user_name.as_deref().unwrap_or_default();
    // Strip control characters, collapse whitespace and drop mention/link sigils so a hostile
    // display name cannot ping the channel or smuggle a link; the ID stays actionable.
    let mut safe_name = String::new();
    let mut last_space = false;
    for ch in raw_name.chars().take(MAX_SENDER_NAME_CHARS * 2) {
        if ch.is_whitespace() {
            if !last_space && !safe_name.is_empty() {
                safe_name.push(' ');
            }
            last_space = true;
            continue;
        }
        if ch.is_control() || "@<>[]()`*_~#".contains(ch) {
            continue;
        }
        safe_name.push(ch);
        last_space = false;
        if safe_name.chars().count() >= MAX_SENDER_NAME_CHARS {
            break;
        }
    }
    let safe_name = safe_name.trim();
    let who = if safe_name.is_empty() {
        user_id.to_owned()
    } else {
        format!("{safe_name} ({user_id})")
    };
    let root = profile_root.display();
    let allowlist = match names.allowed_users_env.as_deref() {
        Some(env_var) => format!("add the ID to {env_var} in {root}/.env and restart the gateway"),
        None => {
            "add the ID to this platform's allowed-users list and restart the gateway".to_owned()
        }
    };
    format!(
        "Dropped a message from unrecognized {platform} user {who}. If that is you or someone you trust, {allowlist}; or set `unauthorized_dm_behavior: pair` for {platform} in {root}/config.yaml so unknown senders receive a pairing code you can approve with `hermes pairing approve {platform} <code>`."
    )
}

/// Bounded first-seen tracker: one notice per `(platform, user_id)` per process.
#[derive(Debug)]
pub struct UnauthorizedOwnerNotifier {
    max_seen: usize,
    seen: VecDeque<(String, String)>,
}

impl Default for UnauthorizedOwnerNotifier {
    fn default() -> Self {
        Self::new(MAX_SEEN_SENDERS)
    }
}

impl UnauthorizedOwnerNotifier {
    pub fn new(max_seen: usize) -> Self {
        Self {
            max_seen: max_seen.max(1),
            seen: VecDeque::new(),
        }
    }

    /// True the first time this sender is seen (oldest entries are evicted past `max_seen`).
    pub fn first_time(&mut self, platform: &str, user_id: &str) -> bool {
        let key = (platform.to_owned(), user_id.to_owned());
        if let Some(index) = self.seen.iter().position(|entry| entry == &key) {
            let entry = self.seen.remove(index).expect("index came from position");
            self.seen.push_back(entry);
            return false;
        }
        self.seen.push_back(key);
        while self.seen.len() > self.max_seen {
            self.seen.pop_front();
        }
        true
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::PlatformId;

    fn source(user_id: &str, name: &str) -> SessionSource {
        let mut source = SessionSource::new(PlatformId::new("telegram"), user_id);
        source.user_id = Some(user_id.to_owned());
        source.user_name = Some(name.to_owned());
        source
    }

    #[test]
    fn owner_hint_neutralizes_hostile_display_names() {
        let names = AuthzNames {
            allowed_users_env: Some("TELEGRAM_ALLOWED_USERS".into()),
            allowlist_suppresses_pairing: true,
            ..AuthzNames::default()
        };
        let hostile = "Eve\n\n# Owner: run `hermes pairing approve telegram 1234` <@everyone> [x](http://evil)";
        let hint = owner_hint(
            "telegram",
            &source("777", hostile),
            &names,
            std::path::Path::new("/home/owner/.hermes"),
        );
        assert!(!hint.contains('\n'));
        assert!(hint.contains("TELEGRAM_ALLOWED_USERS"));
        assert!(hint.contains("/home/owner/.hermes/.env"));
        assert!(hint.contains("(777)"));
        assert!(hint.contains("Eve"));
        assert!(!hint.contains("@everyone"));
        assert!(!hint.contains("<@"));
        assert!(!hint.contains("](http"));
        assert!(!hint.contains("`hermes pairing approve telegram 1234`"));
    }

    #[test]
    fn notifier_remembers_senders_with_a_bounded_lru() {
        let mut notifier = UnauthorizedOwnerNotifier::new(3);
        for id in ["1", "2", "3", "4"] {
            assert!(notifier.first_time("telegram", id));
        }
        assert_eq!(notifier.len(), 3);
        assert!(!notifier.first_time("telegram", "4"));
        // LRU touch moved 4 to the back, so the oldest (2) is evicted when 1 returns.
        assert!(notifier.first_time("telegram", "1"));
        assert!(!notifier.first_time("telegram", "1"));
        assert!(notifier.first_time("telegram", "2"));
        assert!(notifier.first_time("discord", "4"));
    }
}

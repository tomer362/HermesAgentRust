//! Send-target syntax parsers and plugin seams (upstream `gateway/platforms/send_targets.py`).
//!
//! Built-in adapters and plugins declare a parser for their native target reference syntax.
//! `parse_target_ref` consults that parser first, then the core explicit-id rules (E.164 phone
//! numbers, numeric ids, Matrix `!`/`@`, XMPP JIDs), and finally the channel directory.

use std::sync::{Arc, LazyLock};

use regex::Regex;

/// Result of one parser attempt on a target reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetSyntax {
    /// Native syntax recognized: `(chat_id, thread_id)`.
    Explicit {
        chat_id: String,
        thread_id: Option<String>,
    },
    /// Stop parsing: the reference is NOT explicit (skip generic id rules and go to the directory).
    NotExplicit,
    /// Parser does not recognize the reference; fall through to generic id rules/directory.
    Unrecognized,
}

/// Plugin target parser: `Err` is a parser failure (diagnosed without leaking plugin details).
pub type TargetRefParser = Arc<dyn Fn(&str) -> Result<TargetSyntax, String> + Send + Sync>;
/// Plugin target validator (`Ok(())` accepts the resolved chat id; `Err(detail)` refuses).
pub type TargetRefValidator = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

fn explicit(chat_id: impl Into<String>, thread_id: Option<String>) -> TargetSyntax {
    TargetSyntax::Explicit {
        chat_id: chat_id.into(),
        thread_id,
    }
}

static SLACK_THREAD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([CGD][A-Z0-9]{8,}):([^\s:]+)\s*$").expect("slack thread"));
static SLACK_CHANNEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([CGD][A-Z0-9]{8,})\s*$").expect("slack channel"));
static SLACK_USER_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(U[A-Z0-9]{8,})\s*$").expect("slack user id"));
static SLACK_MENTION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*<@(U[A-Z0-9]{8,})(?:\|[^>]+)?>\s*$").expect("slack mention"));
static SLACK_USER_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*@([A-Za-z0-9._-]{1,80})\s*$").expect("slack user name"));

/// Slack conversation (`C...`/`G...`/`D...`, with optional `:<thread_ts>`), user id, mention or
/// `@handle` target. Mirrors upstream `plugins/platforms/slack/send_targets.py`.
pub fn parse_slack(ref_text: &str) -> TargetSyntax {
    if let Some(captures) = SLACK_THREAD_RE.captures(ref_text) {
        return explicit(
            captures.get(1).map_or("", |m| m.as_str()),
            captures.get(2).map(|m| m.as_str().to_owned()),
        );
    }
    if let Some(captures) = SLACK_CHANNEL_RE.captures(ref_text) {
        return explicit(captures.get(1).map_or("", |m| m.as_str()), None);
    }
    if let Some(captures) = SLACK_USER_ID_RE.captures(ref_text) {
        let id = captures.get(1).map_or("", |m| m.as_str());
        return explicit(format!("user:{id}"), None);
    }
    if let Some(captures) = SLACK_MENTION_RE.captures(ref_text) {
        let id = captures.get(1).map_or("", |m| m.as_str());
        return explicit(format!("user:{id}"), None);
    }
    if let Some(captures) = SLACK_USER_NAME_RE.captures(ref_text) {
        let handle = captures.get(1).map_or("", |m| m.as_str());
        return explicit(format!("user_name:{handle}"), None);
    }
    TargetSyntax::Unrecognized
}

static TELEGRAM_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(-?\d+)(?::(\d+))?\s*$").expect("telegram id"));
static TELEGRAM_NAMED_TOPIC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(\d+):([^:\s][^:]*?)\s*$").expect("telegram named topic"));
static TELEGRAM_USERNAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*@[A-Za-z0-9_]{4,32}\s*$").expect("telegram username"));

/// Telegram numeric `chat_id[:topic]`, positive-chat named DM topic, or `@username`.
pub fn parse_telegram(ref_text: &str) -> TargetSyntax {
    if let Some(captures) = TELEGRAM_ID_RE.captures(ref_text) {
        return explicit(
            captures.get(1).map_or("", |m| m.as_str()),
            captures.get(2).map(|m| m.as_str().to_owned()),
        );
    }
    if let Some(captures) = TELEGRAM_NAMED_TOPIC_RE.captures(ref_text) {
        return explicit(
            captures.get(1).map_or("", |m| m.as_str()),
            captures.get(2).map(|m| m.as_str().to_owned()),
        );
    }
    if TELEGRAM_USERNAME_RE.is_match(ref_text) {
        return explicit(ref_text.trim(), None);
    }
    TargetSyntax::Unrecognized
}

static DISCORD_TARGET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(-?\d+)(?::(\d+))?\s*$").expect("discord target"));

/// Discord `<channel>[:<thread>]` snowflake target.
pub fn parse_discord(ref_text: &str) -> TargetSyntax {
    match DISCORD_TARGET_RE.captures(ref_text) {
        Some(captures) => explicit(
            captures.get(1).map_or("", |m| m.as_str()),
            captures.get(2).map(|m| m.as_str().to_owned()),
        ),
        None => TargetSyntax::Unrecognized,
    }
}

/// Matrix `<room>:$<event_id>` thread target (`rfind`, room ids contain `:`).
pub fn parse_matrix(ref_text: &str) -> TargetSyntax {
    let trimmed = ref_text.trim();
    if let Some(index) = trimmed.rfind(":$")
        && index > 0
    {
        return explicit(&trimmed[..index], Some(trimmed[index + 1..].to_owned()));
    }
    TargetSyntax::Unrecognized
}

static EMAIL_TARGET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\s*$").expect("email target")
});

/// Email `local@domain.tld` address target.
pub fn parse_email(ref_text: &str) -> TargetSyntax {
    if EMAIL_TARGET_RE.is_match(ref_text) {
        return explicit(ref_text.trim(), None);
    }
    TargetSyntax::Unrecognized
}

static WHATSAPP_JID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*[\w-]+@(?:g\.us|s\.whatsapp\.net|lid|broadcast|newsletter)\s*$")
        .expect("whatsapp jid")
});

/// WhatsApp JID target (`@g.us`, `@s.whatsapp.net`, `@lid`, broadcast/newsletter).
pub fn parse_whatsapp_jid(ref_text: &str) -> TargetSyntax {
    if WHATSAPP_JID_RE.is_match(ref_text) {
        return explicit(ref_text.trim(), None);
    }
    TargetSyntax::Unrecognized
}

static BUZZ_UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\s*$")
        .expect("buzz uuid")
});

/// Buzz UUID target (native group/channel id).
pub fn parse_buzz_uuid(ref_text: &str) -> TargetSyntax {
    if BUZZ_UUID_RE.is_match(ref_text) {
        return explicit(ref_text.trim(), None);
    }
    TargetSyntax::Unrecognized
}

/// Signal `group:<id>` target; empty group id is not explicit.
pub fn parse_signal(ref_text: &str) -> TargetSyntax {
    let stripped = ref_text.trim();
    if let Some(rest) = stripped.strip_prefix("group:") {
        let group_id = rest.trim();
        if group_id.is_empty() {
            return TargetSyntax::NotExplicit;
        }
        return explicit(format!("group:{group_id}"), None);
    }
    TargetSyntax::Unrecognized
}

/// ntfy (and similar topic/id platforms): any non-empty reference is explicit.
pub fn parse_nonempty(ref_text: &str) -> TargetSyntax {
    let stripped = ref_text.trim();
    if stripped.is_empty() {
        TargetSyntax::Unrecognized
    } else {
        explicit(stripped, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(result: TargetSyntax) -> (String, Option<String>) {
        match result {
            TargetSyntax::Explicit { chat_id, thread_id } => (chat_id, thread_id),
            other => panic!("expected explicit, got {other:?}"),
        }
    }

    #[test]
    fn slack_target_forms_normalize_like_upstream() {
        assert_eq!(
            parsed(parse_slack(" C0123ABCDE ")),
            ("C0123ABCDE".to_owned(), None)
        );
        assert_eq!(
            parsed(parse_slack("C0123ABCDE:111.222")),
            ("C0123ABCDE".to_owned(), Some("111.222".to_owned()))
        );
        assert_eq!(
            parsed(parse_slack("U0123ABCDE")),
            ("user:U0123ABCDE".to_owned(), None)
        );
        assert_eq!(
            parsed(parse_slack("<@U0123ABCDE|ann>")),
            ("user:U0123ABCDE".to_owned(), None)
        );
        assert_eq!(
            parsed(parse_slack("@ann.smith")),
            ("user_name:ann.smith".to_owned(), None)
        );
        assert_eq!(parse_slack("#general"), TargetSyntax::Unrecognized);
        assert_eq!(parse_slack("user:U1"), TargetSyntax::Unrecognized);
    }

    #[test]
    fn telegram_target_forms() {
        assert_eq!(
            parsed(parse_telegram("-100123:55")),
            ("-100123".to_owned(), Some("55".to_owned()))
        );
        assert_eq!(
            parsed(parse_telegram("722341991:Debug")),
            ("722341991".to_owned(), Some("Debug".to_owned()))
        );
        assert_eq!(parse_telegram("-100123:Debug"), TargetSyntax::Unrecognized);
        assert_eq!(
            parsed(parse_telegram("@my_channel")),
            ("@my_channel".to_owned(), None)
        );
        assert_eq!(parse_telegram("#room"), TargetSyntax::Unrecognized);
    }

    #[test]
    fn matrix_email_whatsapp_buzz_signal_and_nonempty_forms() {
        assert_eq!(
            parsed(parse_matrix("!room:example.org:$evt")),
            ("!room:example.org".to_owned(), Some("$evt".to_owned()))
        );
        assert_eq!(
            parse_matrix("!room:example.org"),
            TargetSyntax::Unrecognized
        );
        assert_eq!(
            parsed(parse_email(" alice@example.com ")),
            ("alice@example.com".to_owned(), None)
        );
        assert_eq!(parse_email("not-an-email"), TargetSyntax::Unrecognized);
        assert_eq!(
            parsed(parse_whatsapp_jid("120363@g.us")),
            ("120363@g.us".to_owned(), None)
        );
        assert_eq!(
            parsed(parse_buzz_uuid("31b543d5-80d4-4df5-8a5c-cefca1a58fdd")),
            ("31b543d5-80d4-4df5-8a5c-cefca1a58fdd".to_owned(), None)
        );
        assert_eq!(
            parsed(parse_signal("group: abc ")),
            ("group:abc".to_owned(), None)
        );
        assert_eq!(parse_signal("group: "), TargetSyntax::NotExplicit);
        assert_eq!(
            parsed(parse_nonempty(" general ")),
            ("general".to_owned(), None)
        );
        assert_eq!(parse_nonempty("  "), TargetSyntax::Unrecognized);
    }
}

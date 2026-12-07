//! Deterministic session keys, ported from upstream `gateway/session.py::build_session_key`.
//!
//! Layout: `agent:<ns>:<platform>:<chat_type>[:<slack scope_id>][:<chat_id>][:<thread_id>][:<user>]`.
//! DMs are isolated per chat id (falling back to the sender id); groups add the sender only when
//! `group_sessions_per_user` and not in a shared thread. Not ported: WhatsApp identifier
//! canonicalization, Discord prospective auto-threads and detached routes.

use crate::platform::{ChatType, SessionSource};

/// `agent:main` for the default profile, `agent:<name>` otherwise; a profile literally named
/// `main` becomes `agent:main~` so it cannot share the default namespace.
pub fn namespace(profile: Option<&str>) -> String {
    match profile {
        None | Some("" | "default") => "agent:main".to_owned(),
        Some("main") => "agent:main~".to_owned(),
        Some(name) => format!("agent:{name}"),
    }
}

pub fn build_session_key(
    source: &SessionSource,
    group_sessions_per_user: bool,
    thread_sessions_per_user: bool,
    profile: Option<&str>,
) -> String {
    let is_dm = source.chat_type == ChatType::Dm;
    let chat_id = source.chat_id.as_str();
    let thread_id = source.thread_id.as_deref().filter(|id| !id.is_empty());
    let isolate_user = if is_dm {
        chat_id.is_empty()
    } else {
        group_sessions_per_user && !(thread_id.is_some() && !thread_sessions_per_user)
    };
    let participant = source.user_id.as_deref().filter(|id| !id.is_empty());

    let mut parts = vec![
        namespace(profile),
        source.platform.to_string(),
        source.chat_type.as_str().to_owned(),
    ];
    if source.platform.as_str() == "slack"
        && let Some(scope) = source.scope_id.as_deref().filter(|id| !id.is_empty())
    {
        parts.push(scope.to_owned());
    }
    if !chat_id.is_empty() {
        parts.push(chat_id.to_owned());
    }
    let user_part = participant.filter(|_| isolate_user).map(str::to_owned);
    let thread_part = thread_id.map(str::to_owned);
    if is_dm {
        parts.extend(user_part);
        parts.extend(thread_part);
    } else {
        parts.extend(thread_part);
        parts.extend(user_part);
    }
    parts.join(":")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::PlatformId;

    fn source(
        chat_type: ChatType,
        chat: &str,
        user: Option<&str>,
        thread: Option<&str>,
    ) -> SessionSource {
        let mut source = SessionSource::new(PlatformId::new("telegram"), chat);
        source.chat_type = chat_type;
        source.user_id = user.map(str::to_owned);
        source.thread_id = thread.map(str::to_owned);
        source
    }

    #[test]
    fn dm_keys_follow_upstream_layouts() {
        let dm = source(ChatType::Dm, "42", Some("42"), None);
        assert_eq!(
            build_session_key(&dm, true, false, None),
            "agent:main:telegram:dm:42"
        );
        let no_chat = source(ChatType::Dm, "", Some("7"), None);
        assert_eq!(
            build_session_key(&no_chat, true, false, None),
            "agent:main:telegram:dm:7"
        );
        let topic = source(ChatType::Dm, "42", Some("42"), Some("9"));
        assert_eq!(
            build_session_key(&topic, true, false, None),
            "agent:main:telegram:dm:42:9"
        );
    }

    #[test]
    fn group_keys_isolate_users_outside_shared_threads() {
        let group = source(ChatType::Group, "-100", Some("7"), None);
        assert_eq!(
            build_session_key(&group, true, false, None),
            "agent:main:telegram:group:-100:7"
        );
        assert_eq!(
            build_session_key(&group, false, false, None),
            "agent:main:telegram:group:-100"
        );
        let thread = source(ChatType::Group, "-100", Some("7"), Some("5"));
        assert_eq!(
            build_session_key(&thread, true, false, None),
            "agent:main:telegram:group:-100:5"
        );
        assert_eq!(
            build_session_key(&thread, true, true, None),
            "agent:main:telegram:group:-100:5:7"
        );
    }

    #[test]
    fn profiles_namespace_keys() {
        let dm = source(ChatType::Dm, "1", Some("1"), None);
        assert_eq!(
            build_session_key(&dm, true, false, Some("default")),
            "agent:main:telegram:dm:1"
        );
        assert_eq!(
            build_session_key(&dm, true, false, Some("work")),
            "agent:work:telegram:dm:1"
        );
        assert_eq!(
            build_session_key(&dm, true, false, Some("main")),
            "agent:main~:telegram:dm:1"
        );
    }

    #[test]
    fn slack_scope_precedes_the_chat() {
        let mut slack = source(ChatType::Channel, "C1", Some("U1"), None);
        slack.platform = PlatformId::new("slack");
        slack.scope_id = Some("T1".into());
        assert_eq!(
            build_session_key(&slack, true, false, None),
            "agent:main:slack:channel:T1:C1:U1"
        );
    }
}

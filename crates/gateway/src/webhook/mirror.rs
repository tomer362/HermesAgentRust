//! Webhook delivery mirroring: append delivered responses into the target chat's session
//! transcript so follow-up turns there see what the webhook route told the user (upstream
//! `gateway/platforms/webhook.py::_mirror_delivery` + `gateway/mirror.py`).

use std::path::Path;

/// Mirror one delivered webhook response into the target chat's transcript.
///
/// `platform`/`chat_id`/`thread_id` identify the target chat; `route` labels the message as
/// `[Webhook delivery: <route>]`. Callers pass `role = "user"` because the mirrored text is not
/// the target session's agent speaking. Best effort: returns `false` when no unambiguous target
/// session exists or the store cannot be updated, never panics.
pub fn mirror_delivery(
    profile_root: Option<&Path>,
    platform: &str,
    chat_id: &str,
    route: &str,
    content: &str,
    thread_id: Option<&str>,
) -> bool {
    let Some(root) = profile_root else {
        return false;
    };
    let route = if route.trim().is_empty() {
        "webhook"
    } else {
        route.trim()
    };
    let text = format!("[Webhook delivery: {route}]\n{content}");
    mirror_to_session(root, platform, chat_id, &text, "webhook", thread_id, "user")
}

/// Append `message_text` to the active session for the platform origin, if one exists.
pub fn mirror_to_session(
    profile_root: &Path,
    platform: &str,
    chat_id: &str,
    message_text: &str,
    source_label: &str,
    thread_id: Option<&str>,
    role: &str,
) -> bool {
    let _ = source_label;
    let Some(session_id) =
        hermes_sqlite::find_session_for_origin(profile_root, platform, chat_id, thread_id, None)
    else {
        eprintln!(
            "[webhook] mirror: no session found for {platform}:{chat_id} thread={thread_id:?}"
        );
        return false;
    };
    match hermes_sqlite::append_mirror_message(profile_root, &session_id, role, message_text) {
        Ok(()) => true,
        Err(error) => {
            eprintln!(
                "[webhook] mirror failed for {platform}:{chat_id} session={session_id}: {error}"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_appends_to_routed_profile_session_only() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("profiles/work");
        std::fs::create_dir_all(&root).unwrap();
        let seed = hermes_sqlite::NewSession {
            id: Some("dm-work".into()),
            source: "telegram".into(),
            ..Default::default()
        };
        hermes_sqlite::create_session_api(&root, seed).unwrap();
        hermes_sqlite::record_gateway_session_identity(
            &root,
            "dm-work",
            &hermes_sqlite::GatewaySessionIdentity {
                session_key: "agent:work:telegram:dm:42".into(),
                platform: "telegram".into(),
                chat_id: "42".into(),
                chat_type: "dm".into(),
                thread_id: None,
                user_id: Some("42".into()),
                profile: Some("work".into()),
            },
        )
        .unwrap();
        assert!(mirror_delivery(
            Some(&root),
            "telegram",
            "42",
            "ambush-nfl",
            "Henderson OUT Wednesday",
            None
        ));
        let rows = hermes_sqlite::session_mirror_messages(&root, "dm-work");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["role"], "user");
        assert_eq!(
            rows[0]["content"],
            "[Webhook delivery: ambush-nfl]\nHenderson OUT Wednesday"
        );
        assert!(!mirror_delivery(None, "telegram", "42", "r", "x", None));
    }
}

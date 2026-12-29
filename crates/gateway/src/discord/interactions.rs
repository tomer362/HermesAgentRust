//! Discord interaction helpers: slash authorization, component (button) authorization, and
//! approval/clarify component builders, ported from upstream
//! `adapter_component_auth.py`, `adapter_slash_auth.py` and `adapter.py` view builders.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::approval::format_approval_deadline;

/// Optional live authorization probe layered over the connect-time allowlist snapshot.
pub type LiveAuth<'a> = &'a dyn Fn(&str) -> Option<bool>;

/// Owned live authorization callback stored by the adapter (`None`/`Some(false)` denies,
/// `Some(true)` confirms, `None` falls back to role/pairing grants).
pub type LiveAuthCallback = Arc<dyn Fn(&str) -> Option<bool> + Send + Sync>;

/// Snapshot refresh callback invoked before interaction/slash authorization (returns
/// `(allowed_users, allowed_roles)`).
pub type AuthorizationRefresh = Arc<dyn Fn() -> (HashSet<String>, HashSet<String>) + Send + Sync>;

fn truthy(raw: Option<String>) -> bool {
    raw.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn id_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

pub fn interaction_user_id(interaction: &Value) -> Option<String> {
    id_text(interaction.get("user").and_then(|user| user.get("id")))
        .or_else(|| {
            id_text(
                interaction
                    .get("member")
                    .and_then(|m| m.get("user"))
                    .and_then(|u| u.get("id")),
            )
        })
        .or_else(|| id_text(interaction.get("member").and_then(|m| m.get("user_id"))))
}

pub fn interaction_user_name(interaction: &Value) -> String {
    interaction
        .get("member")
        .and_then(|member| member.get("nick"))
        .and_then(Value::as_str)
        .or_else(|| {
            interaction
                .get("user")
                .and_then(|user| user.get("global_name").or_else(|| user.get("username")))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            interaction
                .get("member")
                .and_then(|member| member.get("user"))
                .and_then(|user| user.get("username"))
                .and_then(Value::as_str)
        })
        .unwrap_or("unknown")
        .to_owned()
}

pub fn interaction_role_ids(interaction: &Value) -> Option<HashSet<String>> {
    interaction
        .get("member")
        .and_then(|member| member.get("roles"))
        .and_then(Value::as_array)
        .map(|roles| {
            roles
                .iter()
                .filter_map(|role| {
                    role.as_str()
                        .map(str::to_owned)
                        .or_else(|| id_text(Some(role)))
                })
                .collect()
        })
}

pub fn interaction_channel_id(interaction: &Value) -> Option<String> {
    id_text(interaction.get("channel_id"))
        .or_else(|| id_text(interaction.get("channel").and_then(|c| c.get("id"))))
}

fn csv_set(raw: &str) -> HashSet<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[')
        && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed)
    {
        return items
            .into_iter()
            .map(|item| match item {
                Value::String(text) => text.trim().to_owned(),
                other => other.to_string(),
            })
            .filter(|item| !item.is_empty())
            .collect();
    }
    trimmed
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Upstream `component_chat_context`: `(chat_type, chat_id, thread_id)` for a click.
pub fn component_chat_context(
    interaction: &Value,
) -> (&'static str, Option<String>, Option<String>) {
    let channel_id = interaction_channel_id(interaction);
    let has_guild = interaction
        .get("guild_id")
        .is_some_and(|value| !value.is_null());
    if !has_guild {
        return ("dm", channel_id, None);
    }
    let channel_type = interaction
        .get("channel")
        .and_then(|channel| channel.get("type"))
        .and_then(Value::as_i64);
    if channel_type.is_some_and(|kind| matches!(kind, 10..=12)) {
        return ("thread", channel_id.clone(), channel_id);
    }
    ("group", channel_id, None)
}

#[allow(clippy::too_many_arguments)]
fn user_gate_allows(
    interaction: &Value,
    user_id: &str,
    allowed_users: &HashSet<String>,
    allowed_roles: &HashSet<String>,
    pairing_approved: bool,
    env: &dyn Fn(&str) -> Option<String>,
    live_auth: Option<LiveAuth<'_>>,
    in_dm: bool,
) -> bool {
    if truthy(env("DISCORD_ALLOW_ALL_USERS")) || truthy(env("GATEWAY_ALLOW_ALL_USERS")) {
        return true;
    }
    let mut users: HashSet<String> = allowed_users
        .iter()
        .map(|user| user.trim().to_owned())
        .filter(|user| !user.is_empty())
        .collect();
    if let Some(extra) = env("DISCORD_ALLOWED_USERS") {
        users.extend(csv_set(&extra));
    }
    if let Some(extra) = env("GATEWAY_ALLOWED_USERS") {
        users.extend(csv_set(&extra));
    }
    if !users.is_empty() {
        let matches = users.contains("*") || users.contains(user_id);
        if matches {
            match live_auth {
                Some(check) if check(user_id) == Some(false) => {}
                _ => return true,
            }
        }
    }
    if !allowed_roles.is_empty() {
        if in_dm {
            // Role policy on a DM (no role data) fails closed (upstream #12136).
            return pairing_approved;
        }
        let Some(roles) = interaction_role_ids(interaction) else {
            return false;
        };
        if roles.iter().any(|role| allowed_roles.contains(role)) {
            return true;
        }
    }
    pairing_approved
}

/// Upstream `_component_check_auth`: user-or-role OR authorization for component clicks.
pub fn component_check_auth(
    interaction: &Value,
    allowed_user_ids: &HashSet<String>,
    allowed_role_ids: &HashSet<String>,
    pairing_approved: bool,
    env: &dyn Fn(&str) -> Option<String>,
    live_auth: Option<LiveAuth<'_>>,
) -> bool {
    let Some(user_id) = interaction_user_id(interaction) else {
        return false;
    };
    if truthy(env("DISCORD_ALLOW_ALL_USERS")) || truthy(env("GATEWAY_ALLOW_ALL_USERS")) {
        return true;
    }
    let (chat_type, _, _) = component_chat_context(interaction);
    user_gate_allows(
        interaction,
        &user_id,
        allowed_user_ids,
        allowed_role_ids,
        pairing_approved,
        env,
        live_auth,
        chat_type == "dm",
    )
}

/// Channel keys used by Discord channel gates: id, name, `#name`, parent id/name.
pub fn channel_keys_from_interaction(interaction: &Value) -> (HashSet<String>, bool) {
    let mut keys = HashSet::new();
    let channel = interaction.get("channel");
    let channel_id = id_text(interaction.get("channel_id"))
        .or_else(|| id_text(channel.and_then(|c| c.get("id"))));
    if let Some(id) = channel_id {
        keys.insert(id);
    }
    if let Some(name) = channel
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        keys.insert(name.to_owned());
        keys.insert(format!("#{name}"));
    }
    let parent_id = id_text(interaction.get("parent_id"))
        .or_else(|| id_text(channel.and_then(|c| c.get("parent_id"))));
    if let Some(parent_id) = parent_id {
        keys.insert(parent_id);
    }
    let parent_name = channel
        .and_then(|c| c.get("parent"))
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());
    if let Some(parent_name) = parent_name {
        keys.insert(parent_name.to_owned());
        keys.insert(format!("#{parent_name}"));
    }
    let in_dm = interaction
        .get("guild_id")
        .is_none_or(|value| value.is_null())
        && channel
            .and_then(|c| c.get("type"))
            .and_then(Value::as_i64)
            .is_none_or(|kind| kind == 1);
    (keys, in_dm)
}

/// Upstream `_evaluate_slash_authorization` as a side-effect free helper.
#[allow(clippy::too_many_arguments)]
pub fn slash_authorization(
    interaction: &Value,
    allowed_users: &HashSet<String>,
    allowed_roles: &HashSet<String>,
    allowed_channels: &HashSet<String>,
    ignored_channels: &HashSet<String>,
    pairing_approved: bool,
    env: &dyn Fn(&str) -> Option<String>,
    live_auth: Option<LiveAuth<'_>>,
) -> Result<(), String> {
    let (keys, in_dm) = channel_keys_from_interaction(interaction);
    if !in_dm {
        if !allowed_channels.is_empty() && !allowed_channels.contains("*") {
            let channel_id = interaction_channel_id(interaction);
            if channel_id.is_none()
                && !keys
                    .iter()
                    .any(|key| key.chars().all(|ch| ch.is_ascii_digit()))
            {
                return Err(
                    "channel id missing with DISCORD_ALLOWED_CHANNELS configured".to_owned(),
                );
            }
            if !keys.iter().any(|key| allowed_channels.contains(key)) {
                return Err("channel not in DISCORD_ALLOWED_CHANNELS".to_owned());
            }
        }
        if !ignored_channels.is_empty()
            && (ignored_channels.contains("*")
                || keys.iter().any(|key| ignored_channels.contains(key)))
        {
            return Err("channel in DISCORD_IGNORED_CHANNELS".to_owned());
        }
    }
    let Some(user_id) = interaction_user_id(interaction) else {
        return Err(if allowed_users.is_empty() && allowed_roles.is_empty() {
            "missing interaction.user".to_owned()
        } else {
            "missing interaction.user with allowlist configured".to_owned()
        });
    };
    if !user_gate_allows(
        interaction,
        &user_id,
        allowed_users,
        allowed_roles,
        pairing_approved,
        env,
        live_auth,
        in_dm,
    ) {
        return Err("user not in DISCORD_ALLOWED_USERS / DISCORD_ALLOWED_ROLES".to_owned());
    }
    Ok(())
}

pub(crate) fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Build the Discord exec-approval card `(content, components)`.
pub fn approval_card(
    command: &str,
    description: Option<&str>,
    allow_once: bool,
    allow_session: bool,
    allow_permanent: bool,
    smart_denied: bool,
) -> (String, Vec<Value>) {
    approval_card_with(
        command,
        description,
        allow_once,
        allow_session,
        allow_permanent,
        smart_denied,
        None,
        None,
    )
}

/// Discourse exec-approval card with optional deadline line and owner-mention prefix.
///
/// A command that cannot fit the 2000-char message cap is previewed with an explicit cut
/// notice and the card only offers **Deny**: nobody should approve a command they cannot read.
#[allow(clippy::too_many_arguments)]
pub fn approval_card_with(
    command: &str,
    description: Option<&str>,
    allow_once: bool,
    allow_session: bool,
    allow_permanent: bool,
    smart_denied: bool,
    timeout: Option<Duration>,
    mention_line: Option<&str>,
) -> (String, Vec<Value>) {
    const CARD_CAP: usize = 2000;
    const MIN_PREVIEW: usize = 64;
    let header = "⚠️ **Approval required**\n\n**Command**\n";
    let mention_prefix = mention_line
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| format!("{line}\n"))
        .unwrap_or_default();
    let smart = if smart_denied {
        "\n\n**This approval covers one operation only.**"
    } else {
        ""
    };
    let deadline = timeout
        .filter(|timeout| !timeout.is_zero())
        .map(|timeout| format!("\n\n⏳ {}", format_approval_deadline(timeout)))
        .unwrap_or_default();
    let description_text = description
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.chars().take(300).collect::<String>())
        .unwrap_or_default();
    let compose = |preview: &str, desc: &str, cut_notice: &str| -> String {
        let reason = if desc.is_empty() {
            String::new()
        } else {
            format!("\n\n**Reason:** {desc}")
        };
        format!(
            "{mention_prefix}{header}```bash\n{preview}\n```{reason}{smart}{deadline}{cut_notice}"
        )
    };
    let full = compose(command, &description_text, "");
    let (content, truncated) = if full.chars().count() <= CARD_CAP {
        (full, false)
    } else {
        let total = command.chars().count();
        let cut_notice = format!(
            "\n\n⚠️ Command preview truncated (full command is {total} characters) — only Deny is available."
        );
        let mut desc = description_text;
        loop {
            let fixed = compose("", &desc, &cut_notice).chars().count();
            if CARD_CAP.saturating_sub(fixed) >= MIN_PREVIEW || desc.is_empty() {
                break;
            }
            let keep = desc.chars().count().saturating_sub(MIN_PREVIEW);
            desc = desc.chars().take(keep).collect();
            if keep == 0 {
                desc.clear();
            }
        }
        let fixed = compose("", &desc, &cut_notice).chars().count();
        let room = CARD_CAP.saturating_sub(fixed).max(1);
        let preview = if command.chars().count() <= room {
            command.to_owned()
        } else {
            truncate_chars(command, room)
        };
        let mut content = compose(&preview, &desc, &cut_notice);
        if content.chars().count() > CARD_CAP {
            content = truncate_chars(&content, CARD_CAP);
        }
        (content, true)
    };
    let allow_once = allow_once && !truncated;
    let allow_session = allow_session && !truncated;
    let allow_permanent = allow_permanent && !truncated;
    let mut buttons = Vec::new();
    if allow_once {
        buttons.push(json!({
            "type": 2, "style": 3, "label": "Allow Once",
            "custom_id": "hermes_approve_once",
        }));
    }
    if allow_session && !smart_denied {
        buttons.push(json!({
            "type": 2, "style": 2, "label": "Allow Session",
            "custom_id": "hermes_approve_session",
        }));
    }
    if allow_permanent && allow_session && !smart_denied {
        buttons.push(json!({
            "type": 2, "style": 1, "label": "Always Allow",
            "custom_id": "hermes_approve_always",
        }));
    }
    buttons.push(json!({
        "type": 2, "style": 4, "label": "Deny",
        "custom_id": "hermes_deny",
    }));
    (content, vec![json!({"type": 1, "components": buttons})])
}

/// Build the Discord slash-confirm card `(content, components)`.
pub fn slash_confirm_card(title: &str, message: &str) -> (String, Vec<Value>) {
    let title = if title.trim().is_empty() {
        "Confirm action"
    } else {
        title
    };
    let title = truncate_chars(title, 150);
    let body = truncate_chars(message, 2000usize.saturating_sub(title.chars().count() + 8));
    let content = format!("**{title}**\n\n{body}");
    let components = vec![json!({
        "type": 1,
        "components": [
            {"type": 2, "style": 3, "label": "Approve Once", "custom_id": "hermes_confirm_once"},
            {"type": 2, "style": 1, "label": "Always Approve", "custom_id": "hermes_confirm_always"},
            {"type": 2, "style": 4, "label": "Cancel", "custom_id": "hermes_confirm_cancel"},
        ]
    })];
    (content, components)
}

/// Build a Discord clarify card (numbered choices plus "Other").
pub fn clarify_card(question: &str, choices: &[String]) -> (String, Vec<Value>, bool) {
    let positional = choices.iter().any(|choice| choice.chars().count() > 40);
    let mut lines = vec![question.to_owned()];
    for (index, choice) in choices.iter().enumerate() {
        lines.push(format!("{}. {}", index + 1, choice));
    }
    let mut body = lines.join("\n");
    if body.chars().count() > 2000 {
        // Preserve each numbered line, shortening individual options.
        let head = truncate_chars(question, 500);
        let per = (1500 / choices.len().max(1)).max(20);
        let mut rebuilt = vec![head];
        for (index, choice) in choices.iter().enumerate() {
            rebuilt.push(format!("{}. {}", index + 1, truncate_chars(choice, per)));
        }
        body = rebuilt.join("\n");
        if body.chars().count() > 2000 {
            body = truncate_chars(&body, 2000);
        }
    }
    let mut buttons = Vec::new();
    for (index, choice) in choices.iter().enumerate() {
        let label = if positional {
            format!("{}", index + 1)
        } else {
            truncate_chars(choice, 80)
        };
        buttons.push(json!({
            "type": 2, "style": 2, "label": label,
            "custom_id": format!("hermes_clarify_choice_{index}"),
            "value": format!("{index}"),
        }));
    }
    buttons.push(json!({
        "type": 2, "style": 2, "label": "✏️ Other…",
        "custom_id": "hermes_clarify_other",
    }));
    let rows: Vec<Value> = buttons
        .chunks(5)
        .map(|chunk| json!({"type": 1, "components": chunk.to_vec()}))
        .collect();
    (body, rows, positional)
}

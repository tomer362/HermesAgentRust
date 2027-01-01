use std::io;

use crate::document as doc;
use crate::schema::{Config, Value};

/// Toolsets that exist on a restricted set of platforms, mirroring upstream
/// `hermes_cli/toolset_scope.py::_TOOLSET_PLATFORM_RESTRICTIONS`.
///
/// Toolsets without an entry are available on every platform. Keep the lists sorted so
/// error messages stay deterministic.
pub const TOOLSET_PLATFORM_RESTRICTIONS: [(&str, &[&str]); 2] =
    [("discord", &["discord"]), ("discord_admin", &["discord"])];

/// Toolsets that exist only for certain session platforms, mirroring upstream
/// `tools/toolsets.py::TOOLSET_SESSION_PLATFORMS`. A session on any other platform never
/// receives the tools of these toolsets (`session_platform_tool_drops`).
pub const TOOLSET_SESSION_PLATFORMS: [(&str, &[&str]); 2] =
    [("catalog", &["desktop"]), ("onboarding", &["desktop"])];

/// Toolsets a GUI client adds to its own sessions, never config
/// (`tools/toolsets.py::CLIENT_SURFACE_TOOLSETS`). Sorted for deterministic fold-in order.
pub const CLIENT_SURFACE_TOOLSETS: [&str; 3] = ["catalog", "desktop_ui", "project"];

/// The session platforms a platform-gated toolset exists for, or `None` when unrestricted.
pub fn toolset_session_platforms(name: &str) -> Option<&'static [&'static str]> {
    TOOLSET_SESSION_PLATFORMS
        .iter()
        .find(|(toolset, _)| *toolset == name)
        .map(|(_, platforms)| *platforms)
}

/// Whether a platform-gated toolset is available to a session on `platform`.
pub fn toolset_allowed_for_session_platform(name: &str, platform: &str) -> bool {
    toolset_session_platforms(name).is_none_or(|allowed| allowed.contains(&platform))
}

/// Platform-gated toolsets a session on `platform` does not receive
/// (`tools/toolsets.py::session_platform_tool_drops` at the toolset level).
pub fn session_gated_toolsets(platform: Option<&str>) -> Vec<&'static str> {
    let platform = platform.unwrap_or("");
    TOOLSET_SESSION_PLATFORMS
        .iter()
        .filter(|(_, platforms)| !platforms.contains(&platform))
        .map(|(name, _)| *name)
        .collect()
}

/// Toolsets `_gui_surface_toolsets` folds into a GUI session: the desktop client gets the
/// client surface toolsets, every other GUI surface only `project`.
pub fn gui_surface_toolsets(platform: &str) -> Vec<&'static str> {
    if platform == "desktop" {
        CLIENT_SURFACE_TOOLSETS.to_vec()
    } else {
        vec!["project"]
    }
}

/// Add the client-surface fold-in after config resolution, subtracting
/// `agent.disabled_toolsets` except for `desktop_ui` (the client's own control surface).
/// Mirrors `tui_gateway/agent_factory.py::_with_session_toolsets`.
pub fn fold_gui_surface_toolsets(
    selection: Vec<String>,
    platform: &str,
    disabled: &[String],
) -> Vec<String> {
    let mut out = selection;
    for name in gui_surface_toolsets(platform) {
        if out.iter().any(|existing| existing == name) {
            continue;
        }
        if name != "desktop_ui" && disabled.iter().any(|item| item == name) {
            continue;
        }
        out.push(name.to_owned());
    }
    out
}

/// The platforms a restricted toolset is available on, or `None` when unrestricted.
pub fn toolset_platform_restrictions(name: &str) -> Option<&'static [&'static str]> {
    TOOLSET_PLATFORM_RESTRICTIONS
        .iter()
        .find(|(toolset, _)| *toolset == name)
        .map(|(_, platforms)| *platforms)
}

/// Whether `name` is available on `platform` (`toolset_allowed_for_platform`).
pub fn toolset_allowed_for_platform(name: &str, platform: &str) -> bool {
    toolset_platform_restrictions(name).is_none_or(|allowed| allowed.contains(&platform))
}

/// Drop restricted toolsets that are not available on `platform`, preserving order.
pub fn filter_allowed_toolsets(names: Vec<String>, platform: &str) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| toolset_allowed_for_platform(name, platform))
        .collect()
}

/// Whether `name` is a composite platform-default alias (`hermes`, `hermes-cli` or
/// `hermes-<platform>`). Mirrors upstream's platform bundle names as the port resolves them.
pub fn is_platform_meta_toolset(platform: &str, name: &str) -> bool {
    matches!(name, "hermes" | "hermes-cli")
        || name == format!("hermes-{}", platform.replace('_', "-"))
}

/// Parse a saved list-literal string (`'["web", "terminal"]'`, `['web']`) into names.
///
/// Mirrors upstream `toolset_validation.py::parse_platform_toolsets_value` / `parse_config_string_list`
/// for the list forms older `hermes config set` builds stored as strings. Returns `None` when
/// `text` is not a bracketed list or is malformed; an empty list (`[]`) yields `Some(vec![])`.
pub fn parse_list_literal(text: &str) -> Option<Vec<String>> {
    let trimmed = text.trim();
    let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?;
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote.is_some() {
            escaped = true;
            continue;
        }
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            ',' => {
                let item = current.trim();
                if !item.is_empty() {
                    items.push(item.to_owned());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if quote.is_some() || escaped {
        return None;
    }
    let item = current.trim();
    if !item.is_empty() {
        items.push(item.to_owned());
    }
    Some(items)
}

/// Parse a config value that may be a list or a list-literal string (`parse_config_string_list`).
pub fn parse_string_list(value: &Value) -> Vec<String> {
    match value {
        Value::Seq(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::Str(text) => Some(text.trim().to_owned()),
                Value::Int(number) => Some(number.to_string()),
                _ => None,
            })
            .filter(|name| !name.is_empty())
            .collect(),
        Value::Str(text) => {
            let trimmed = text.trim();
            if trimmed.starts_with('[')
                && let Some(parsed) = parse_list_literal(trimmed)
            {
                return parsed
                    .into_iter()
                    .map(|name| name.trim().to_owned())
                    .filter(|name| !name.is_empty())
                    .collect();
            }
            if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![trimmed.to_owned()]
            }
        }
        _ => Vec::new(),
    }
}

/// Read `platform_toolsets.<platform>` as saved, without platform-scope filtering.
///
/// A saved list-literal string is read as the list it encodes (`#115866`). `None` means the
/// platform default applies: the key is absent or is not a list.
pub fn platform_toolsets_raw(document: &str, platform: &str) -> io::Result<Option<Vec<String>>> {
    let config = Config::parse(document)?;
    let Some(raw) = config.platform_toolsets.get(platform) else {
        return Ok(None);
    };
    let parsed = match raw {
        Value::Seq(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::Str(name) => Some(name.trim().to_owned()),
                Value::Int(number) => Some(number.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        Value::Str(text) => {
            let Some(parsed) = parse_list_literal(text) else {
                return Ok(None);
            };
            parsed
        }
        _ => return Ok(None),
    };
    Ok(Some(parsed))
}

/// Read the effective `platform_toolsets.<platform>` names.
///
/// `None` means the platform default applies: the key is absent or is not a list.
/// Restricted toolsets that are not available on `platform` are dropped here, matching
/// upstream `_get_platform_tools`'s platform-scope guard.
pub fn platform_toolsets(document: &str, platform: &str) -> io::Result<Option<Vec<String>>> {
    Ok(platform_toolsets_raw(document, platform)?
        .map(|names| filter_allowed_toolsets(names, platform)))
}

/// Read `agent.disabled_toolsets` as a list of names, accepting YAML lists and the
/// JSON/Python list-literal string forms written by `hermes config set` (`#86661`).
pub fn disabled_toolsets(document: &str) -> io::Result<Vec<String>> {
    let root =
        doc::parse_document(document).map_err(|error| io::Error::other(error.to_string()))?;
    let Some(value) = doc::get_path(&root, "agent.disabled_toolsets")
        .map_err(|error| io::Error::other(error.to_string()))?
    else {
        return Ok(Vec::new());
    };
    Ok(match value {
        serde_json::Value::Array(_) | serde_json::Value::String(_) => {
            let schema_value = Value::from_json(value);
            parse_string_list(&schema_value)
        }
        _ => Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_lists_are_read_and_other_shapes_use_the_default() {
        let list = "platform_toolsets:\n  api_server: [todo, file]\n";
        assert_eq!(
            platform_toolsets(list, "api_server").unwrap(),
            Some(vec!["todo".to_owned(), "file".to_owned()])
        );
        assert_eq!(
            platform_toolsets("platform_toolsets:\n  api_server: []\n", "api_server").unwrap(),
            Some(Vec::new())
        );
        assert_eq!(platform_toolsets(list, "cli").unwrap(), None);
        assert_eq!(platform_toolsets("model: x\n", "api_server").unwrap(), None);
        assert_eq!(
            platform_toolsets("platform_toolsets:\n  api_server: todo\n", "api_server").unwrap(),
            None
        );
    }

    #[test]
    fn list_literal_strings_parse_as_the_saved_selection() {
        let raw =
            "platform_toolsets:\n  cli: '[\"browser\", \"terminal\"]'\n  telegram: \"['web']\"\n";
        assert_eq!(
            platform_toolsets_raw(raw, "cli").unwrap(),
            Some(vec!["browser".to_owned(), "terminal".to_owned()])
        );
        assert_eq!(
            platform_toolsets_raw(raw, "telegram").unwrap(),
            Some(vec!["web".to_owned()])
        );
        assert_eq!(
            platform_toolsets("platform_toolsets:\n  cli: '[\"unclosed'\n", "cli").unwrap(),
            None
        );
        assert_eq!(parse_list_literal("[]"), Some(Vec::new()));
    }

    #[test]
    fn restricted_toolsets_are_dropped_outside_their_platform() {
        assert!(toolset_allowed_for_platform("discord", "discord"));
        assert!(!toolset_allowed_for_platform("discord", "telegram"));
        assert!(!toolset_allowed_for_platform("discord_admin", "cli"));
        assert!(toolset_allowed_for_platform("todo", "cli"));
        let raw = "platform_toolsets:\n  telegram: [hermes-telegram, discord, todo]\n  discord: [discord, discord_admin]\n";
        assert_eq!(
            platform_toolsets(raw, "telegram").unwrap(),
            Some(vec!["hermes-telegram".to_owned(), "todo".to_owned()])
        );
        assert_eq!(
            platform_toolsets(raw, "discord").unwrap(),
            Some(vec!["discord".to_owned(), "discord_admin".to_owned()])
        );
        assert_eq!(
            filter_allowed_toolsets(vec!["discord".to_owned(), "web".to_owned()], "cli"),
            vec!["web".to_owned()]
        );
    }

    #[test]
    fn disabled_toolsets_accept_lists_and_string_lists() {
        assert_eq!(
            disabled_toolsets("agent:\n  disabled_toolsets: [web, memory]\n").unwrap(),
            vec!["web".to_owned(), "memory".to_owned()]
        );
        assert_eq!(
            disabled_toolsets("agent:\n  disabled_toolsets: '[\"web\", \"memory\"]'\n").unwrap(),
            vec!["web".to_owned(), "memory".to_owned()]
        );
        assert_eq!(
            disabled_toolsets("agent:\n  disabled_toolsets: \"['web']\"\n").unwrap(),
            vec!["web".to_owned()]
        );
        assert_eq!(
            disabled_toolsets("agent:\n  disabled_toolsets: web\n").unwrap(),
            vec!["web".to_owned()]
        );
        assert!(disabled_toolsets("").unwrap().is_empty());
    }

    #[test]
    fn platform_meta_names_include_platform_spelling() {
        assert!(is_platform_meta_toolset("api_server", "hermes-api-server"));
        assert!(is_platform_meta_toolset("cli", "hermes-cli"));
        assert!(is_platform_meta_toolset("cli", "hermes"));
        assert!(!is_platform_meta_toolset("cli", "hermes-telegram"));
    }

    #[test]
    fn session_platform_gates_drop_desktop_only_toolsets() {
        assert!(toolset_allowed_for_session_platform(
            "onboarding",
            "desktop"
        ));
        assert!(toolset_allowed_for_session_platform("catalog", "desktop"));
        assert!(!toolset_allowed_for_session_platform("onboarding", "tui"));
        assert!(!toolset_allowed_for_session_platform("catalog", "cli"));
        assert!(toolset_allowed_for_session_platform("project", "cli"));
        assert_eq!(session_gated_toolsets(Some("desktop")), Vec::<&str>::new());
        let mut gated = session_gated_toolsets(Some("tui"));
        gated.sort_unstable();
        assert_eq!(gated, ["catalog", "onboarding"]);
        let mut none = session_gated_toolsets(None);
        none.sort_unstable();
        assert_eq!(none, ["catalog", "onboarding"]);
    }

    #[test]
    fn gui_surface_folding_adds_client_toolsets_and_respects_disabled() {
        assert_eq!(
            gui_surface_toolsets("desktop"),
            ["catalog", "desktop_ui", "project"]
        );
        assert_eq!(gui_surface_toolsets("tui"), ["project"]);
        assert_eq!(
            fold_gui_surface_toolsets(vec!["coding".to_owned()], "desktop", &[]),
            ["coding", "catalog", "desktop_ui", "project"]
        );
        assert_eq!(
            fold_gui_surface_toolsets(
                vec!["coding".to_owned(), "project".to_owned()],
                "tui",
                &["project".to_owned()]
            ),
            ["coding", "project"]
        );
        // desktop_ui is kept even when named in disabled_toolsets.
        assert_eq!(
            fold_gui_surface_toolsets(
                vec!["web".to_owned()],
                "desktop",
                &[
                    "desktop_ui".to_owned(),
                    "catalog".to_owned(),
                    "project".to_owned()
                ]
            ),
            ["web", "desktop_ui"]
        );
        assert_eq!(
            fold_gui_surface_toolsets(Vec::new(), "tui", &[]),
            ["project"]
        );
    }
}

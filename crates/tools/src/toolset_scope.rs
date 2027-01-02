//! Platform toolset scope and `agent.disabled_toolsets` gating shared by the CLI, RPC, gateway
//! and cron resolvers.
//!
//! Mirrors the selection half of upstream `tools/toolsets.py` (`_select_tool_names`,
//! `_prune_toolsets_stripped_by_disabled`) and `hermes_cli/toolset_scope.py`. Platform
//! restrictions live in [`hermes_config::toolsets`] because config validation and tools
//! commands share them; this module resolves disabled entries against the tool registry so a
//! composite entry (`debugging`) drops the toolsets whose tools it strips.

use std::collections::HashSet;

use hermes_config::toolsets as config_toolsets;

use crate::registry::{self, TOOLSETS, Toolset};

/// Legacy toolsets upstream still accepts in `agent.disabled_toolsets`.
const LEGACY_TOOLSET_TOOLS: [(&str, &[&str]); 8] = [
    ("web_tools", &["web_search", "web_extract"]),
    ("terminal_tools", &["terminal"]),
    ("vision_tools", &["vision_analyze"]),
    ("image_tools", &["image_generate"]),
    (
        "skills_tools",
        &["skills_list", "skill_view", "skill_manage"],
    ),
    ("cronjob_tools", &["cronjob_manage"]),
    (
        "file_tools",
        &["read_file", "write_file", "patch", "search_files"],
    ),
    ("tts_tools", &["text_to_speech"]),
];

/// Composite toolsets upstream ships that this port does not expose as selectable toolsets
/// but still accepts in `agent.disabled_toolsets`.
const LEGACY_COMPOSITES: [(&str, &[&str]); 2] = [
    ("debugging", &["terminal", "file", "web"]),
    ("safe", &["web", "vision", "image_gen"]),
];

/// Registry tools belonging to a toolset name (including legacy names and upstream composites).
pub fn tool_names_for_toolset(name: &str) -> Vec<&'static str> {
    if matches!(name, "all" | "*") {
        return registry::ALL
            .iter()
            .filter(|entry| entry.toolset.is_some())
            .map(|entry| entry.name)
            .collect();
    }
    if let Some(toolset) = registry::Toolset::from_name(name) {
        return registry::ALL
            .iter()
            .filter(|entry| entry.offers(toolset))
            .map(|entry| entry.name)
            .collect();
    }
    if let Some((_, tools)) = LEGACY_TOOLSET_TOOLS.iter().find(|(key, _)| *key == name) {
        return tools
            .iter()
            .copied()
            .filter(|tool| registry::lookup(tool).is_some())
            .collect();
    }
    if let Some((_, members)) = LEGACY_COMPOSITES.iter().find(|(key, _)| *key == name) {
        let mut tools = Vec::new();
        for member in *members {
            for tool in tool_names_for_toolset(member) {
                if !tools.contains(&tool) {
                    tools.push(tool);
                }
            }
        }
        return tools;
    }
    Vec::new()
}

/// Toolsets enabled by a saved `platform_toolsets.<platform>` list naming legacy toolsets or
/// composites (`debugging`, `safe`, `web_tools`): every registry toolset whose static tool
/// membership is contained in the composite's resolved tools (upstream
/// `_explicit_toolsets` / `_configurable_subset_of`). Bundles/meta names and directly
/// named toolsets are handled by the caller.
pub fn expand_saved_composite_toolsets(
    names: &[String],
    platform: &str,
    disabled: &DisabledToolsets,
) -> Vec<Toolset> {
    let mut composite_tools: Vec<&'static str> = Vec::new();
    for name in names {
        if Toolset::from_name(name).is_some()
            || config_toolsets::is_platform_meta_toolset(platform, name)
        {
            continue;
        }
        for tool in tool_names_for_toolset(name) {
            if !composite_tools.contains(&tool) {
                composite_tools.push(tool);
            }
        }
    }
    if composite_tools.is_empty() {
        return Vec::new();
    }
    TOOLSETS
        .iter()
        .copied()
        .filter(|toolset| {
            let tools = tool_names_for_toolset(toolset.name());
            !tools.is_empty()
                && tools.iter().all(|tool| composite_tools.contains(tool))
                && config_toolsets::toolset_allowed_for_platform(toolset.name(), platform)
                && !disabled.is_disabled(toolset.name())
        })
        .collect()
}

/// `agent.disabled_toolsets` resolved against the registry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisabledToolsets {
    entries: Vec<String>,
    covered_tools: HashSet<String>,
}

impl DisabledToolsets {
    /// Parse `agent.disabled_toolsets` from a profile config document.
    pub fn load(document: &str) -> Self {
        let entries = config_toolsets::disabled_toolsets(document).unwrap_or_default();
        Self::from_entries(entries)
    }

    /// Build from already parsed entries.
    pub fn from_entries(entries: Vec<String>) -> Self {
        let mut covered = HashSet::new();
        for entry in &entries {
            covered.extend(tool_names_for_toolset(entry).into_iter().map(str::to_owned));
        }
        Self {
            entries,
            covered_tools: covered,
        }
    }

    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// True when `name` is disabled directly or every tool it offers is stripped by another
    /// disabled entry (upstream `_prune_toolsets_stripped_by_disabled`).
    pub fn is_disabled(&self, name: &str) -> bool {
        if self.entries.iter().any(|entry| entry == name) {
            return true;
        }
        let tools = tool_names_for_toolset(name);
        !tools.is_empty() && tools.iter().all(|tool| self.covered_tools.contains(*tool))
    }

    /// Drop disabled toolset names from a resolved platform list.
    pub fn retain_enabled(&self, names: &mut Vec<String>) {
        if !self.is_empty() {
            names.retain(|name| !self.is_disabled(name));
        }
    }

    /// The `agent.disabled_toolsets` entries that should remain after newly enabling `newly_enabled`:
    /// directly re-enabled names and entries whose tools are entirely covered by them are cleared
    /// (`#49995`, `#134593`). Other entries stay as a cross-platform suppression list.
    pub fn remaining_after_enable(&self, newly_enabled: &[String]) -> Vec<String> {
        if self.entries.is_empty() || newly_enabled.is_empty() {
            return self.entries.clone();
        }
        let newly: HashSet<&str> = newly_enabled.iter().map(String::as_str).collect();
        let mut covered = HashSet::new();
        for name in newly_enabled {
            covered.extend(tool_names_for_toolset(name).into_iter().map(str::to_owned));
        }
        self.entries
            .iter()
            .filter(|entry| {
                if newly.contains(entry.as_str()) {
                    return false;
                }
                let tools = tool_names_for_toolset(entry);
                !(!tools.is_empty() && tools.iter().all(|tool| covered.contains(*tool)))
            })
            .cloned()
            .collect()
    }
}

/// Tools of every platform-gated toolset a session on `platform` does not get
/// (`tools/toolsets.py::session_platform_tool_drops`). Sorted for deterministic checks.
pub fn session_platform_tool_drops(platform: Option<&str>) -> Vec<&'static str> {
    let mut drops: Vec<&'static str> = hermes_config::toolsets::session_gated_toolsets(platform)
        .into_iter()
        .flat_map(tool_names_for_toolset)
        .collect();
    drops.sort_unstable();
    drops.dedup();
    drops
}

/// Drop the platform-gated tools a session on `platform` never carries from `names`.
pub fn retain_session_platform_tools(names: &mut Vec<String>, platform: Option<&str>) {
    let drops = session_platform_tool_drops(platform);
    if !drops.is_empty() {
        names.retain(|name| !drops.iter().any(|dropped| dropped == name));
    }
}

/// Toolsets a finite one-shot session never gets (`agent/oneshot_footprint.py::
/// ONESHOT_DISABLED_TOOLSETS`): nobody is present to answer `clarify`.
pub const ONESHOT_DISABLED_TOOLSETS: &[&str] = &["clarify"];

/// Whether this process is a finite one-shot run (`HERMES_SINGLE_QUERY_SESSION=1`).
pub fn is_single_query_session() -> bool {
    std::env::var("HERMES_SINGLE_QUERY_SESSION")
        .ok()
        .is_some_and(|value| value.trim() == "1")
}

/// `session_disabled_toolsets`: `disabled` plus every platform-gated toolset a session on
/// `platform` does not get, and for a one-shot session `ONESHOT_DISABLED_TOOLSETS`.
pub fn session_disabled_toolsets(
    disabled: Option<Vec<String>>,
    platform: Option<&str>,
    oneshot: bool,
) -> Option<Vec<String>> {
    let mut out = disabled.unwrap_or_default();
    let mut gated = hermes_config::toolsets::session_gated_toolsets(platform);
    if oneshot {
        gated.extend(ONESHOT_DISABLED_TOOLSETS.iter().copied());
    }
    let mut added = false;
    for name in gated {
        if !out.iter().any(|existing| existing == name) {
            out.push(name.to_owned());
            added = true;
        }
    }
    if out.is_empty() && !added {
        None
    } else {
        Some(out)
    }
}

/// Toolsets young enough that absence from a saved `platform_toolsets` list means "never
/// offered", not "declined" (`tools/toolsets.py::_RECENTLY_SHIPPED_TOOLSETS`). Upstream ships an
/// empty set at the pinned commit; this seam lets a release add entries and keeps the decline /
/// composite-subset rules testable.
pub const RECENTLY_SHIPPED_TOOLSETS: &[&str] = &[];

/// Parse `known_builtin_toolsets.<platform>`: the built-in list a picker save offered.
pub fn known_builtin_toolsets(document: &str, platform: &str) -> Option<Vec<String>> {
    let config = hermes_config::document::parse_document(document).ok()?;
    let value =
        hermes_config::document::get_path(&config, &format!("known_builtin_toolsets.{platform}"))
            .ok()
            .flatten()?;
    match value {
        serde_json::Value::Array(items) => Some(
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect(),
        ),
        serde_json::Value::String(text) => hermes_config::toolsets::parse_list_literal(text),
        _ => None,
    }
}

/// Turn on recently shipped toolsets whose tools are a subset of the platform composite and that
/// the user did not decline in `known_builtin_toolsets` (`_enable_recently_shipped_toolsets`).
pub fn enable_recently_shipped_toolsets(
    enabled: &mut Vec<String>,
    config_document: &str,
    platform: &str,
    recently_shipped: &[&str],
    composite_tools: &[&str],
) {
    let declined: HashSet<String> = known_builtin_toolsets(config_document, platform)
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut candidates: Vec<&str> = recently_shipped.to_vec();
    candidates.sort_unstable();
    candidates.dedup();
    for name in candidates {
        if enabled.iter().any(|existing| existing == name)
            || declined.contains(name)
            || !hermes_config::toolsets::toolset_allowed_for_platform(name, platform)
        {
            continue;
        }
        let tools = tool_names_for_toolset(name);
        if tools.is_empty() || !tools.iter().all(|tool| composite_tools.contains(tool)) {
            continue;
        }
        enabled.push(name.to_owned());
    }
}

/// Add `onboarding` to a session's enabled toolset list for a chat whose run record exists
/// (`agent/onboarding_session.py::onboarding_chat_toolsets`). An explicit empty list stays a
/// zero-tool chat; `None` is spelled out to every non-session-gated toolset plus `onboarding`.
pub fn onboarding_chat_toolsets(
    enabled: Option<Vec<String>>,
    has_record: bool,
) -> Option<Vec<String>> {
    if let Some(names) = &enabled
        && (names.is_empty() || names.iter().any(|name| name == "onboarding"))
    {
        return enabled;
    }
    if !has_record {
        return enabled;
    }
    match enabled {
        Some(mut names) => {
            names.push("onboarding".to_owned());
            Some(names)
        }
        None => {
            let mut names: Vec<String> = TOOLSETS
                .iter()
                .map(|toolset| toolset.name().to_owned())
                .filter(|name| hermes_config::toolsets::toolset_session_platforms(name).is_none())
                .collect();
            names.push("onboarding".to_owned());
            Some(names)
        }
    }
}

/// The full session fold-in order: client-surface toolsets for GUI sessions, the onboarding
/// chat fold-in when a run record exists, then platform-gated toolset drops. `disabled` is the
/// profile's `agent.disabled_toolsets`.
pub fn apply_session_toolset_folds(
    names: Vec<String>,
    platform: &str,
    disabled: &DisabledToolsets,
    has_onboarding_record: bool,
) -> Vec<String> {
    let normalized = if platform == "gui" { "tui" } else { platform };
    let mut out = names;
    if matches!(normalized, "desktop" | "tui") {
        out =
            hermes_config::toolsets::fold_gui_surface_toolsets(out, normalized, disabled.entries());
    }
    if let Some(with_onboarding) =
        onboarding_chat_toolsets(Some(out.clone()), has_onboarding_record)
        && !disabled.is_disabled("onboarding")
    {
        out = with_onboarding;
    } else if disabled.is_disabled("onboarding") {
        out.retain(|name| name != "onboarding");
    }
    out.retain(|name| {
        hermes_config::toolsets::toolset_allowed_for_session_platform(name, normalized)
    });
    out
}

/// Registry toolsets whose names a platform exposes (used by tests and listings).
pub fn registry_toolset_names() -> impl Iterator<Item = &'static str> {
    TOOLSETS.iter().map(|toolset| toolset.name())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_is_the_web_search_subset_toolset() {
        assert_eq!(tool_names_for_toolset("search"), ["web_search"]);
        assert_eq!(tool_names_for_toolset("web"), ["web_search", "web_extract"]);
        assert_eq!(
            tool_names_for_toolset("web_tools"),
            ["web_search", "web_extract"]
        );
    }

    #[test]
    fn disabled_names_and_composites_drop_enabled_toolsets() {
        let disabled = DisabledToolsets::from_entries(vec!["web".to_owned()]);
        assert!(disabled.is_disabled("web"));
        assert!(!disabled.is_disabled("memory"));
        let mut names = vec!["web".to_owned(), "memory".to_owned()];
        disabled.retain_enabled(&mut names);
        assert_eq!(names, ["memory"]);

        let disabled = DisabledToolsets::from_entries(vec!["debugging".to_owned()]);
        assert!(disabled.is_disabled("terminal"));
        assert!(disabled.is_disabled("file"));
        assert!(disabled.is_disabled("web"));
        assert!(!disabled.is_disabled("memory"));
    }

    #[test]
    fn string_list_forms_are_parsed() {
        for document in [
            "agent:\n  disabled_toolsets: [web, memory]\n",
            "agent:\n  disabled_toolsets: '[\"web\", \"memory\"]'\n",
            "agent:\n  disabled_toolsets: \"['web', 'memory']\"\n",
        ] {
            let disabled = DisabledToolsets::load(document);
            assert!(disabled.is_disabled("web"), "{document}");
            assert!(disabled.is_disabled("memory"), "{document}");
        }
        assert!(DisabledToolsets::load("").is_empty());
    }

    #[test]
    fn enabling_a_toolset_clears_its_disabled_entry_and_covered_subsets() {
        let disabled = DisabledToolsets::from_entries(vec![
            "web".to_owned(),
            "search".to_owned(),
            "memory".to_owned(),
        ]);
        assert_eq!(
            disabled.remaining_after_enable(&["web".to_owned()]),
            vec!["memory".to_owned()]
        );
        assert_eq!(
            disabled.remaining_after_enable(&["search".to_owned()]),
            vec!["web".to_owned(), "memory".to_owned()]
        );
        // `vision_tools` is not covered by enabling `web`.
        let disabled = DisabledToolsets::from_entries(vec!["vision_tools".to_owned()]);
        assert_eq!(
            disabled.remaining_after_enable(&["web".to_owned()]),
            vec!["vision_tools".to_owned()]
        );
    }

    #[test]
    fn session_platform_drops_target_desktop_only_tools() {
        assert_eq!(
            session_platform_tool_drops(Some("desktop")),
            Vec::<&str>::new()
        );
        assert_eq!(
            session_platform_tool_drops(Some("tui")),
            ["manage_catalog", "setup_beat"]
        );
        assert_eq!(
            session_platform_tool_drops(None),
            ["manage_catalog", "setup_beat"]
        );
        let mut names = vec!["manage_catalog".to_owned(), "todo".to_owned()];
        retain_session_platform_tools(&mut names, Some("cli"));
        assert_eq!(names, ["todo"]);
        assert_eq!(
            session_disabled_toolsets(None, Some("tui"), false),
            Some(vec!["catalog".to_owned(), "onboarding".to_owned()])
        );
        assert_eq!(
            session_disabled_toolsets(Some(vec!["onboarding".to_owned()]), Some("tui"), false),
            Some(vec!["onboarding".to_owned(), "catalog".to_owned()])
        );
        assert_eq!(
            session_disabled_toolsets(None, Some("desktop"), false),
            None
        );
    }

    #[test]
    fn session_toolset_folds_cover_desktop_tui_and_platform_drops() {
        let disabled = DisabledToolsets::from_entries(Vec::new());
        let desktop =
            apply_session_toolset_folds(vec!["web".to_owned()], "desktop", &disabled, false);
        assert_eq!(desktop, ["web", "catalog", "desktop_ui", "project"]);
        let tui = apply_session_toolset_folds(vec!["web".to_owned()], "tui", &disabled, false);
        assert_eq!(tui, ["web", "project"]);
        let cli = apply_session_toolset_folds(
            vec![
                "web".to_owned(),
                "catalog".to_owned(),
                "onboarding".to_owned(),
            ],
            "cli",
            &disabled,
            false,
        );
        assert_eq!(cli, ["web"]);
        let onboarding = apply_session_toolset_folds(
            vec!["web".to_owned(), "catalog".to_owned()],
            "desktop",
            &disabled,
            true,
        );
        assert!(onboarding.contains(&"onboarding".to_owned()));
        assert!(onboarding.contains(&"desktop_ui".to_owned()));
        let disabled_onboarding = DisabledToolsets::from_entries(vec!["onboarding".to_owned()]);
        let off = apply_session_toolset_folds(
            vec!["web".to_owned()],
            "desktop",
            &disabled_onboarding,
            true,
        );
        assert!(!off.contains(&"onboarding".to_owned()));
    }

    #[test]
    fn onboarding_chat_fold_in_respects_existing_selection_shapes() {
        assert_eq!(
            onboarding_chat_toolsets(Some(vec!["web".to_owned()]), true),
            Some(vec!["web".to_owned(), "onboarding".to_owned()])
        );
        assert_eq!(
            onboarding_chat_toolsets(Some(vec!["web".to_owned()]), false),
            Some(vec!["web".to_owned()])
        );
        assert_eq!(
            onboarding_chat_toolsets(Some(Vec::new()), true),
            Some(Vec::new())
        );
        assert_eq!(
            onboarding_chat_toolsets(Some(vec!["onboarding".to_owned()]), true),
            Some(vec!["onboarding".to_owned()])
        );
        let all = onboarding_chat_toolsets(None, true).unwrap();
        assert!(all.contains(&"onboarding".to_owned()));
        assert!(!all.contains(&"catalog".to_owned()));
        assert!(all.contains(&"todo".to_owned()));
        assert_eq!(onboarding_chat_toolsets(None, false), None);
    }

    #[test]
    fn recently_shipped_toolsets_follow_decline_list_and_composite_subset() {
        assert!(RECENTLY_SHIPPED_TOOLSETS.is_empty());
        let mut enabled = vec!["web".to_owned()];
        enable_recently_shipped_toolsets(
            &mut enabled,
            "",
            "cli",
            &["memory", "search"],
            &["web_search"],
        );
        assert_eq!(enabled, ["web", "search"]);

        let declined = "known_builtin_toolsets:\n  cli: [search]\n";
        let mut enabled = Vec::new();
        enable_recently_shipped_toolsets(
            &mut enabled,
            declined,
            "cli",
            &["search", "memory"],
            &["web_search", "web_extract"],
        );
        // `search` was declined by name; `memory` is not within the composite subset.
        assert!(enabled.is_empty(), "{enabled:?}");
        assert_eq!(
            known_builtin_toolsets(declined, "cli"),
            Some(vec!["search".to_owned()])
        );
        assert_eq!(
            known_builtin_toolsets("known_builtin_toolsets:\n  cli: '[\"web\"]'\n", "cli"),
            Some(vec!["web".to_owned()])
        );
        let mut enabled = vec!["search".to_owned()];
        enable_recently_shipped_toolsets(&mut enabled, "", "telegram", &["discord"], &[]);
        assert_eq!(enabled, ["search"]);
    }
}

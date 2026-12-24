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

use crate::registry::{self, TOOLSETS};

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
}

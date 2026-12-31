//! Pure MCP tool-filter selection helpers shared by `hermes mcp configure`, catalog install and
//! the interactive tools UI (`hermes_cli/mcp_config.py::_tool_filters` /
//! `hermes_cli/tools_config_mcp.py::_apply_mcp_checklist`).
//!
//! The runtime matches tool names with exact names or globs (`matches_name_filter`); every
//! checklist path must use the same semantics so a glob exclude never renders as "nothing
//! excluded" and an exclude-mode server stays in exclude mode instead of being frozen into an
//! include list.

use std::collections::BTreeSet;

use hermes_tools::mcp::config::matches_filter;
use serde_json::{Value, json};

/// Parse `tools.include` / `tools.exclude` from an `mcp_servers.<name>` entry.
pub(crate) fn tool_filters(tools: Option<&Value>) -> (Option<Vec<String>>, Vec<String>) {
    let Some(tools) = tools.and_then(Value::as_object) else {
        return (None, Vec::new());
    };
    let include = tools.get("include").and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    });
    let exclude = tools
        .get("exclude")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    (include, exclude)
}

/// Indices of currently enabled tools (`_mcp_preselected`): include mode (including an explicit
/// empty `include: []`), exclude mode, or every tool when unfiltered.
pub(crate) fn preselected_indices(
    tool_names: &[String],
    include: Option<&[String]>,
    exclude: &[String],
) -> BTreeSet<usize> {
    if let Some(include) = include {
        return tool_names
            .iter()
            .enumerate()
            .filter(|(_, name)| matches_filter(name, include))
            .map(|(index, _)| index)
            .collect();
    }
    if !exclude.is_empty() {
        return tool_names
            .iter()
            .enumerate()
            .filter(|(_, name)| !matches_filter(name, exclude))
            .map(|(index, _)| index)
            .collect();
    }
    (0..tool_names.len()).collect()
}

fn python_string_list(items: &[String]) -> String {
    format!(
        "[{}]",
        items
            .iter()
            .map(|item| format!("'{item}'"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Write one checklist result back as `tools.include` / `tools.exclude` (`_apply_mcp_checklist`).
/// All-enabled clears both filters; exclude mode preserves globs and updates literals (returning
/// the glob-shadow warning); include mode writes checked names in tool order and drops exclude.
/// When the resulting filter is empty the `tools` block is removed from `entry`.
pub(crate) fn apply_selection(
    entry: &mut Value,
    server: &str,
    tool_names: &[String],
    chosen: &BTreeSet<usize>,
    include: Option<&[String]>,
    exclude: &[String],
) -> Option<String> {
    if !entry.is_object() {
        *entry = json!({});
    }
    let exclude_mode = !exclude.is_empty() && include.is_none();
    let mut tools = entry
        .get("tools")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    if chosen.len() == tool_names.len() && !exclude_mode {
        tools.remove("exclude");
        tools.remove("include");
    } else if exclude_mode {
        let globs: Vec<String> = exclude
            .iter()
            .filter(|pattern| pattern.contains(['*', '?', '[']))
            .cloned()
            .collect();
        let old_literals: BTreeSet<String> = exclude
            .iter()
            .filter(|pattern| !pattern.contains(['*', '?', '[']))
            .cloned()
            .collect();
        let checked: BTreeSet<String> = chosen
            .iter()
            .filter_map(|index| tool_names.get(*index).cloned())
            .collect();
        let unchecked: Vec<String> = (0..tool_names.len())
            .filter(|index| !chosen.contains(index))
            .filter_map(|index| tool_names.get(index).cloned())
            .collect();
        let mut new_literals: BTreeSet<String> =
            old_literals.difference(&checked).cloned().collect();
        for name in &unchecked {
            if !matches_filter(name, exclude) {
                new_literals.insert(name.clone());
            }
        }
        let glob_shadowed: Vec<String> = checked
            .iter()
            .filter(|name| !globs.is_empty() && matches_filter(name, &globs))
            .cloned()
            .collect();
        let warning = (!glob_shadowed.is_empty()).then(|| {
            format!(
                "  {server}: {} re-enabled tool(s) still match glob exclude pattern(s) {} and stay excluded \u{2014} edit mcp_servers.{server}.tools.exclude in config.yaml to enable them.",
                glob_shadowed.len(),
                python_string_list(&globs)
            )
        });
        let mut new_exclude = globs;
        new_exclude.extend(new_literals);
        tools.remove("include");
        if new_exclude.is_empty() {
            tools.remove("exclude");
        } else {
            tools.insert(
                "exclude".to_owned(),
                Value::Array(new_exclude.into_iter().map(Value::String).collect()),
            );
        }
        let _ = &mut tools;
        if tools.is_empty() {
            entry.as_object_mut().map(|object| object.remove("tools"));
        } else if let Some(object) = entry.as_object_mut() {
            object.insert("tools".to_owned(), Value::Object(tools));
        }
        return warning;
    } else {
        let chosen_names: Vec<String> = chosen
            .iter()
            .filter_map(|index| tool_names.get(*index).cloned())
            .collect();
        tools.remove("exclude");
        tools.insert(
            "include".to_owned(),
            Value::Array(chosen_names.into_iter().map(Value::String).collect()),
        );
    }

    if tools.is_empty() {
        if let Some(object) = entry.as_object_mut() {
            object.remove("tools");
        }
    } else if let Some(object) = entry.as_object_mut() {
        object.insert("tools".to_owned(), Value::Object(tools));
    }
    None
}

/// Pre-selection for a catalog install checklist (`mcp_catalog._apply_tool_selection`): a prior
/// user `include` selection wins, else manifest `default_enabled`, else all tools. An explicit
/// prior `include: []` stays empty.
pub(crate) fn catalog_pre_selection(
    tool_names: &[String],
    prior_include: Option<&[String]>,
    default_enabled: Option<&[String]>,
) -> BTreeSet<usize> {
    if let Some(prior) = prior_include {
        return preselected_indices(tool_names, Some(prior), &[]);
    }
    if let Some(default_enabled) = default_enabled {
        return preselected_indices(tool_names, Some(default_enabled), &[]);
    }
    (0..tool_names.len()).collect()
}

/// Apply a catalog install checklist result to `mcp_servers.<name>`: all tools clears the filter,
/// none writes an explicit block-all `include: []`, otherwise writes `include` in tool order.
/// Returns whether the resulting config is unfiltered (all tools enabled).
pub(crate) fn apply_catalog_selection(
    config: &mut Value,
    tool_names: &[String],
    chosen: &BTreeSet<usize>,
) -> bool {
    if !config.is_object() {
        *config = json!({});
    }
    let chosen_names: Vec<String> = chosen
        .iter()
        .filter_map(|index| tool_names.get(*index).cloned())
        .collect();
    if config.get("tools").is_some_and(Value::is_object) {
        config.as_object_mut().unwrap().remove("tools");
    }
    if chosen.is_empty() {
        config["tools"] = json!({"include": []});
        return false;
    }
    if chosen.len() == tool_names.len() {
        return true;
    }
    config["tools"] = json!({"include": chosen_names});
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn preselected_honors_globs_and_explicit_empty_include() {
        let tools = names(&["create_issue", "delete_repo", "search_repos"]);
        assert_eq!(
            preselected_indices(&tools, None, &[]),
            BTreeSet::from([0, 1, 2])
        );
        assert_eq!(preselected_indices(&tools, Some(&[]), &[]), BTreeSet::new());
        assert_eq!(
            preselected_indices(&tools, None, &["*_repo".to_owned()]),
            BTreeSet::from([0, 2])
        );
        assert_eq!(
            preselected_indices(&tools, Some(&["search_*".to_owned()]), &[]),
            BTreeSet::from([2])
        );
    }

    #[test]
    fn apply_selection_all_enabled_clears_and_include_writes_tool_order() {
        let tools = names(&["a", "b", "c"]);
        let mut entry = json!({"tools": {"exclude": ["old"]}});
        apply_selection(
            &mut entry,
            "srv",
            &tools,
            &BTreeSet::from([0, 1, 2]),
            None,
            &[],
        );
        assert!(entry.get("tools").is_none(), "{entry}");

        let mut entry = json!({});
        apply_selection(
            &mut entry,
            "srv",
            &tools,
            &BTreeSet::from([2, 0]),
            None,
            &[],
        );
        assert_eq!(entry["tools"]["include"], json!(["a", "c"]));
        assert!(entry["tools"].get("exclude").is_none());
    }

    #[test]
    fn exclude_mode_preserves_globs_updates_literals_and_warns_on_shadow() {
        let tools = names(&["get_secret", "remove_me", "keep_me"]);
        let exclude = vec!["*_secret*".to_owned(), "remove_me".to_owned()];
        let mut entry = json!({});
        let warning = apply_selection(
            &mut entry,
            "srv",
            &tools,
            &BTreeSet::from([0, 1, 2]),
            None,
            &exclude,
        );
        let warning = warning.expect("glob shadow warning");
        assert!(
            warning
                .contains("1 re-enabled tool(s) still match glob exclude pattern(s) ['*_secret*']"),
            "{warning}"
        );
        // keep_me was already excluded by glob? No: *_secret* matches secret_tool only, so
        // keep_me stays enabled and is not added as a literal; remove_me is re-enabled and
        // dropped from the literal list.
        assert_eq!(entry["tools"]["exclude"], json!(["*_secret*"]));
        assert!(entry["tools"].get("include").is_none());

        let exclude = vec!["*_secret*".to_owned()];
        let tools2 = names(&["get_secret", "keep_me"]);
        let mut entry = json!({});
        let warning = apply_selection(
            &mut entry,
            "srv",
            &tools2,
            &BTreeSet::from([0, 1]),
            None,
            &exclude,
        );
        let warning = warning.expect("glob shadow warning");
        assert!(
            warning
                .contains("1 re-enabled tool(s) still match glob exclude pattern(s) ['*_secret*']"),
            "{warning}"
        );
        assert_eq!(entry["tools"]["exclude"], json!(["*_secret*"]));
    }

    #[test]
    fn catalog_checklist_pre_selection_and_apply_cover_empty_and_all() {
        let tools = names(&["a", "b", "c"]);
        assert_eq!(
            catalog_pre_selection(&tools, None, None),
            BTreeSet::from([0, 1, 2])
        );
        assert_eq!(
            catalog_pre_selection(&tools, Some(&["b".to_owned()]), Some(&["a".to_owned()])),
            BTreeSet::from([1])
        );
        assert_eq!(
            catalog_pre_selection(&tools, Some(&[]), None),
            BTreeSet::new()
        );
        assert_eq!(
            catalog_pre_selection(&tools, None, Some(&["c".to_owned()])),
            BTreeSet::from([2])
        );

        let mut config = json!({"command": "x", "tools": {"include": ["a"]}});
        assert!(!apply_catalog_selection(
            &mut config,
            &tools,
            &BTreeSet::new()
        ));
        assert_eq!(config["tools"], json!({"include": []}));
        assert!(!apply_catalog_selection(
            &mut config,
            &tools,
            &BTreeSet::from([2, 0])
        ));
        assert_eq!(config["tools"], json!({"include": ["a", "c"]}));
        assert!(apply_catalog_selection(
            &mut config,
            &tools,
            &BTreeSet::from([0, 1, 2])
        ));
        assert!(config.get("tools").is_none(), "{config}");
    }
}

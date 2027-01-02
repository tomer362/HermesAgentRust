//! `/context [all]` category and detail breakdown, mirroring `agent/context_breakdown.py`
//! (`compute_session_context_breakdown`, `render_context_breakdown_lines`, `compute_context_details`).
//! Category estimates and budget calculations live in the shared runtime reliability context
//! module; this file keeps the CLI presentation and per-toolset/per-skill detail rows.

use std::collections::BTreeMap;

use hermes_contracts::Message;
use hermes_runtime::reliability::context::{
    self, ContextFileSource, ContextInputs, compute_context_breakdown, render_category_lines,
    render_context_file_lines, render_grid, render_summary_line,
};
use serde_json::Value;

fn bytes_to_tokens(bytes: usize) -> u64 {
    (bytes as u64).div_ceil(4)
}

fn tool_name(definition: &Value) -> &str {
    definition
        .get("function")
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .or_else(|| definition.get("name").and_then(Value::as_str))
        .unwrap_or("")
}

struct SkillRow {
    name: String,
    index_tokens: u64,
    skill_md_tokens: Option<u64>,
}

struct ToolsetRow {
    toolset: String,
    tool_count: usize,
    schema_tokens: u64,
}

fn skill_rows(skills: &str, root: &std::path::Path) -> Vec<SkillRow> {
    let mut rows = Vec::new();
    if skills.is_empty() {
        return rows;
    }
    let sizes = hermes_tools::skills_list::skill_md_sizes(root);
    for line in skills.lines() {
        if let Some((_, names)) = line
            .trim_start()
            .strip_prefix("  ")
            .and_then(|rest| rest.split_once("[names only]: "))
        {
            let names: Vec<&str> = names
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .collect();
            let line_bytes = line.len();
            let name_bytes: usize = names.iter().map(|name| name.len()).sum();
            let (base, remainder) = if names.is_empty() {
                (0, 0)
            } else {
                (
                    (line_bytes - name_bytes) / names.len(),
                    (line_bytes - name_bytes) % names.len(),
                )
            };
            for (index, name) in names.iter().enumerate() {
                let index_bytes = name.len() + base + usize::from(index < remainder);
                rows.push(SkillRow {
                    name: (*name).to_owned(),
                    index_tokens: bytes_to_tokens(index_bytes),
                    skill_md_tokens: sizes
                        .get(*name)
                        .map(|bytes| bytes_to_tokens(*bytes as usize)),
                });
            }
            continue;
        }
        let trimmed = line.trim_start();
        if let Some(row) = trimmed.strip_prefix("- ") {
            let name = row.split_once(": ").map_or(row, |(name, _)| name).trim();
            if !name.is_empty() {
                rows.push(SkillRow {
                    name: name.to_owned(),
                    index_tokens: bytes_to_tokens(line.len()),
                    skill_md_tokens: sizes
                        .get(name)
                        .map(|bytes| bytes_to_tokens(*bytes as usize)),
                });
            }
        }
    }
    rows.sort_by(|a, b| {
        b.skill_md_tokens
            .unwrap_or(0)
            .cmp(&a.skill_md_tokens.unwrap_or(0))
            .then_with(|| a.name.cmp(&b.name))
    });
    rows
}

fn toolset_rows(definitions: &[Value]) -> Vec<ToolsetRow> {
    let mut groups: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for definition in definitions {
        let name = tool_name(definition);
        let toolset = hermes_tools::registry::toolset_of(name).unwrap_or("(unknown)");
        let bytes = serde_json::to_string(definition).map_or(0, |text| text.len());
        let entry = groups.entry(toolset.to_owned()).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += bytes;
    }
    let mut rows: Vec<ToolsetRow> = groups
        .into_iter()
        .map(|(toolset, (tool_count, bytes))| ToolsetRow {
            toolset,
            tool_count,
            schema_tokens: bytes_to_tokens(bytes),
        })
        .collect();
    rows.sort_by(|a, b| {
        b.schema_tokens
            .cmp(&a.schema_tokens)
            .then_with(|| a.toolset.cmp(&b.toolset))
    });
    rows
}

fn commas(value: u64) -> String {
    crate::slash::thousands(i64::try_from(value).unwrap_or(i64::MAX))
}

/// Render the complete `/context [all]` view as output lines (already indented).
#[allow(clippy::too_many_arguments)]
pub fn render(
    model: Option<&str>,
    prompt: &str,
    memory: Option<&str>,
    definitions: &[Value],
    messages: &[Message],
    limit: u64,
    expanded: bool,
    profile_root: &std::path::Path,
    prompt_cache: Option<&Value>,
    context_files: &[ContextFileSource],
    now: f64,
) -> Vec<String> {
    let skills = context::skills_block(prompt);
    let memory = memory.unwrap_or("");
    let payload = compute_context_breakdown(&ContextInputs {
        model,
        system_prompt: prompt,
        rules: "",
        memory,
        tools: definitions,
        messages,
        context_length: limit,
        ..ContextInputs::default()
    });
    let mut lines = Vec::new();
    if let Some(model) = model.filter(|name| !name.is_empty()) {
        lines.push(format!("  🧠 Context Usage — {model}"));
    }
    lines.push("  Context window estimate".to_owned());
    if limit > 0 {
        lines.extend(
            render_grid(&payload)
                .into_iter()
                .map(|row| format!("  {row}")),
        );
    }
    for row in render_category_lines(&payload) {
        lines.push(format!("  {row}"));
    }
    lines.push(format!("  {}", render_summary_line(&payload)));
    if let Some(cache_line) =
        hermes_providers::prompt_cache_lifecycle::clock::render_prompt_cache_line(prompt_cache, now)
    {
        lines.push(format!("  {cache_line}"));
    }
    if expanded {
        let toolsets = toolset_rows(definitions);
        if !toolsets.is_empty() {
            lines.push(String::new());
            lines.push("  Toolsets by schema cost (largest first)".to_owned());
            for (index, row) in toolsets.iter().take(15).enumerate() {
                if index > 0 {
                    // rows are contiguous in the upstream table
                }
                lines.push(format!(
                    "    {:<24} {:>3} tools ~{:>8} tokens",
                    row.toolset,
                    row.tool_count,
                    commas(row.schema_tokens)
                ));
            }
            if toolsets.len() > 15 {
                lines.push(format!("    … and {} more", toolsets.len() - 15));
            }
        }
        let skills = skill_rows(skills, profile_root);
        if !skills.is_empty() {
            lines.push(String::new());
            lines.push(
                "  Skills by cost (index = always-on; SKILL.md = cost when loaded)".to_owned(),
            );
            for row in skills.iter().take(15) {
                let mut name: String = row.name.chars().take(28).collect();
                if row.name.chars().count() > 28 {
                    name = row.name.chars().take(27).collect::<String>() + "…";
                }
                let md = row
                    .skill_md_tokens
                    .map(|value| format!("~{:>8}", commas(value)))
                    .unwrap_or_else(|| format!("{:>8}", "n/a"));
                lines.push(format!(
                    "    {name:<28} index ~{:>6}  SKILL.md {md} tokens",
                    commas(row.index_tokens)
                ));
            }
            if skills.len() > 15 {
                lines.push(format!("    … and {} more", skills.len() - 15));
            }
        }
    } else {
        lines.push(String::new());
        lines.push("  Use /context all for per-skill and per-toolset costs.".to_owned());
    }
    let file_lines = render_context_file_lines(context_files);
    if !file_lines.is_empty() {
        lines.push(String::new());
        lines.extend(file_lines.into_iter().map(|line| format!("  {line}")));
    }
    lines
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn renders_provider_cache_clock_line_after_the_summary() {
        let now = 10_000.0;
        let cache = json!({
            "confidence": "declared",
            "reason": "openai_spec_30m",
            "tier": "30m",
            "estimated_until": now + 900.0,
            "guaranteed_until": now + 600.0,
        });
        let lines = render(
            Some("model"),
            "<available_skills></available_skills>",
            None,
            &[],
            &[],
            100_000,
            false,
            std::path::Path::new("."),
            Some(&cache),
            &[],
            now,
        );
        let summary = lines
            .iter()
            .position(|line| line.contains("Context window estimate"));
        assert!(summary.is_some());
        let cache_line = lines
            .iter()
            .position(|line| line.contains("Prompt cache: warm until"))
            .expect("cache line rendered");
        assert!(lines[cache_line].starts_with("  Prompt cache: warm until"));
        assert!(cache_line > summary.unwrap());
        let none = render(
            Some("model"),
            "",
            None,
            &[],
            &[],
            100_000,
            false,
            std::path::Path::new("."),
            None,
            &[],
            now,
        );
        assert!(none.iter().all(|line| !line.contains("Prompt cache:")));
    }

    #[test]
    fn expanded_skill_rows_use_scanned_skill_md_sizes_and_context_files_render() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let skill_dir = root.join("skills").join("demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let body = "Use the demo workflow.\n".repeat(40);
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: demo\ndescription: Demo\n---\n{body}"),
        )
        .unwrap();
        let skills = "<available_skills>\n- demo: Demo\n</available_skills>";
        let rows = skill_rows(skills, root);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "demo");
        assert_eq!(
            rows[0].skill_md_tokens,
            Some(bytes_to_tokens(
                std::fs::metadata(skill_dir.join("SKILL.md")).unwrap().len() as usize
            ))
        );

        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("AGENTS.md"), "project rules\n").unwrap();
        let sources = context::list_context_file_sources(
            Some(&workspace),
            Some(root),
            Some(100_000),
            true,
            false,
        );
        let lines = render(
            Some("model"),
            skills,
            None,
            &[],
            &[],
            100_000,
            true,
            root,
            None,
            &sources,
            0.0,
        );
        let text = lines.join("\n");
        assert!(text.contains("SKILL.md ~"), "{text}");
        assert!(!text.contains("SKILL.md       n/a"), "{text}");
        assert!(text.contains("  Context files"), "{text}");
        assert!(text.contains("AGENTS.md"), "{text}");
    }
}

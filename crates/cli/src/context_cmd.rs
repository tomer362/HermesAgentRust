//! `/context [all]` category and detail breakdown, mirroring `agent/context_breakdown.py`
//! (`compute_session_context_breakdown`, `render_context_breakdown_lines`, `compute_context_details`).

use std::collections::BTreeMap;

use hermes_contracts::Message;
use serde_json::{Value, json};

const GLYPHS: [(&str, &str, &str); 8] = [
    ("system_prompt", "System prompt", "■"),
    ("tool_definitions", "Tool definitions", "▣"),
    ("rules", "Rules", "▩"),
    ("skills", "Skills", "▤"),
    ("mcp", "MCP", "▥"),
    ("subagent_definitions", "Subagent definitions", "▦"),
    ("memory", "Memory", "▧"),
    ("conversation", "Conversation", "▨"),
];

struct Category {
    label: &'static str,
    glyph: &'static str,
    tokens: u64,
}

fn tokens(text: &str) -> u64 {
    hermes_runtime::compaction::estimate_tokens_rough(text)
}

fn bytes_to_tokens(bytes: usize) -> u64 {
    (bytes as u64).div_ceil(4)
}

fn json_tokens(values: &[Value]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    tokens(&serde_json::to_string(values).unwrap_or_default())
}

fn skills_block(prompt: &str) -> &str {
    let Some(start) = prompt.find("<available_skills>") else {
        return "";
    };
    let rest = &prompt[start..];
    let Some(end) = rest.find("</available_skills>") else {
        return "";
    };
    &rest[..end + "</available_skills>".len()]
}

fn tool_name(definition: &Value) -> &str {
    definition
        .get("function")
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .or_else(|| definition.get("name").and_then(Value::as_str))
        .unwrap_or("")
}

fn split_tools(definitions: &[Value]) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let mut builtin = Vec::new();
    let mut mcp = Vec::new();
    let mut subagent = Vec::new();
    for definition in definitions {
        let name = tool_name(definition);
        if name.starts_with("mcp_") {
            mcp.push(definition.clone());
        } else if name == "delegate_task" {
            subagent.push(definition.clone());
        } else {
            builtin.push(definition.clone());
        }
    }
    (builtin, mcp, subagent)
}

fn categories(
    prompt: &str,
    skills: &str,
    memory: &str,
    definitions: &[Value],
    messages: &[Message],
) -> Vec<Category> {
    let (builtin, mcp, subagent) = split_tools(definitions);
    let mut system_text = prompt.to_owned();
    if !skills.is_empty() {
        system_text = system_text.replace(skills, "");
    }
    if !memory.is_empty() {
        system_text = system_text.replace(memory, "");
    }
    let values: BTreeMap<&str, u64> = BTreeMap::from([
        ("system_prompt", tokens(system_text.trim())),
        ("tool_definitions", json_tokens(&builtin)),
        ("rules", 0),
        ("skills", tokens(skills)),
        ("mcp", json_tokens(&mcp)),
        ("subagent_definitions", json_tokens(&subagent)),
        ("memory", tokens(memory)),
        (
            "conversation",
            hermes_runtime::compaction::estimate_messages_tokens(messages),
        ),
    ]);
    GLYPHS
        .iter()
        .filter_map(|(id, label, glyph)| {
            let tokens = *values.get(id).unwrap_or(&0);
            (tokens > 0 || *id == "conversation").then_some(Category {
                label,
                glyph,
                tokens,
            })
        })
        .collect()
}

fn render_grid(categories: &[Category], limit: u64) -> Vec<String> {
    let mut cells: Vec<&str> = Vec::new();
    if limit > 0 {
        for category in categories {
            let scaled = (category.tokens as f64 / limit as f64 * 100.0).round() as usize;
            let count = scaled.max(usize::from(category.tokens > 0));
            let room = 100usize.saturating_sub(cells.len());
            cells.extend(std::iter::repeat_n(category.glyph, count.min(room)));
        }
    }
    cells.resize(100, "·");
    cells
        .chunks(20)
        .map(|row| format!("  {}", row.join(" ")))
        .collect()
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
    let tool = hermes_tools::skills_tool::SkillsTool::new(root);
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
                    skill_md_tokens: skill_md_tokens(&tool, name),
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
                    skill_md_tokens: skill_md_tokens(&tool, name),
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

fn skill_md_tokens(tool: &hermes_tools::skills_tool::SkillsTool, name: &str) -> Option<u64> {
    let output = tool.view(&json!({"name": name}));
    let value: Value = serde_json::from_str(&output).ok()?;
    if value.get("success").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let dir = value.get("skill_dir")?.as_str()?;
    let size = std::fs::metadata(std::path::Path::new(dir).join("SKILL.md"))
        .ok()?
        .len() as usize;
    Some(bytes_to_tokens(size))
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
) -> Vec<String> {
    let skills = skills_block(prompt);
    let memory = memory.unwrap_or("");
    let categories = categories(prompt, skills, memory, definitions, messages);
    let total: u64 = categories.iter().map(|category| category.tokens).sum();
    let mut lines = Vec::new();
    if let Some(model) = model.filter(|name| !name.is_empty()) {
        lines.push(format!("  🧠 Context Usage — {model}"));
    }
    lines.push("  Context window estimate".to_owned());
    if limit > 0 {
        lines.extend(render_grid(&categories, limit));
    }
    lines.push("  Estimated usage by category".to_owned());
    let denominator = if limit > 0 { limit } else { total };
    let width = categories
        .iter()
        .map(|category| category.label.chars().count())
        .max()
        .unwrap_or(0)
        .max("Free space".len());
    for category in &categories {
        let percent = if denominator == 0 {
            0.0
        } else {
            category.tokens as f64 * 100.0 / denominator as f64
        };
        lines.push(format!(
            "  {} {:<width$} ~{:>9} tokens ~{percent:>5.1}%",
            category.glyph,
            category.label,
            commas(category.tokens),
            width = width + 1,
        ));
    }
    if limit > 0 {
        let free = limit.saturating_sub(total);
        let percent = free as f64 * 100.0 / limit as f64;
        lines.push(format!(
            "  · {:<width$} ~{:>9} tokens ~{percent:>5.1}%",
            "Free space",
            commas(free),
            width = width + 1,
        ));
    }
    if limit > 0 {
        let used = total.min(limit);
        let percent = u128::from(used) * 100 / u128::from(limit);
        lines.push(format!(
            "  Estimated context: {} / {} (~{}%)",
            commas(used),
            commas(limit),
            percent
        ));
    } else {
        lines.push(format!(
            "  Estimated total: {} tokens (context limit unavailable)",
            commas(total)
        ));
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
    lines
}

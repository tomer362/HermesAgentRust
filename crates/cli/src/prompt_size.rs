//! `hermes prompt-size` — offline byte breakdown of the fixed prompt budget.
//!
//! Ports the offline measurement slice of upstream `hermes_cli/prompt_size.py`: system prompt,
//! skills index and tool-schema bytes, with a per-toolset schema breakdown. The port resolves
//! toolsets with the CLI defaults for every platform; section tiers, per-skill tables and
//! memory/user-profile attribution remain gaps.

use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use hermes_tools::dispatcher::{Tools, platform_default_toolsets};
use hermes_tools::profile_config::read_config;
use hermes_tools::registry;
use regex::Regex;
use serde_json::{Value, json};

fn skills_block() -> &'static Regex {
    static SKILLS: OnceLock<Regex> = OnceLock::new();
    SKILLS.get_or_init(|| {
        Regex::new(r"(?s)<available_skills>.*?</available_skills>")
            .expect("skills block pattern is valid")
    })
}

fn bytes(text: &str) -> usize {
    text.len()
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

fn tool_name(definition: &Value) -> &str {
    definition
        .get("function")
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .or_else(|| definition.get("name").and_then(Value::as_str))
        .unwrap_or("")
}

pub fn run(root: &Path, platform: &str, json_output: bool) -> Result<()> {
    let source = read_config(root)?;
    let toolsets =
        platform_default_toolsets(&source, platform).context("resolve platform toolsets")?;
    let tools = Tools::new(false, &toolsets, None, root);
    let prompt = tools.rebuilt_system_prompt().unwrap_or_default();
    let definitions = tools.definitions().context("serialize tool schemas")?;

    let skills = skills_block()
        .find(&prompt)
        .map(|found| found.as_str().to_owned())
        .unwrap_or_default();
    let mut toolset_groups: std::collections::BTreeMap<&str, (u64, usize)> =
        std::collections::BTreeMap::new();
    let mut tool_bytes = 0usize;
    for definition in &definitions {
        let serialized = serde_json::to_string(definition)?;
        tool_bytes += bytes(&serialized);
        let toolset = registry::toolset_of(tool_name(definition)).unwrap_or("(unknown)");
        let group = toolset_groups.entry(toolset).or_insert((0, 0));
        group.0 += 1;
        group.1 += bytes(&serialized);
    }
    let mut toolset_breakdown = toolset_groups
        .into_iter()
        .map(|(toolset, (count, size))| {
            json!({"toolset": toolset, "tool_count": count, "json_bytes": size})
        })
        .collect::<Vec<_>>();
    toolset_breakdown.sort_by(|left, right| {
        right["json_bytes"]
            .as_u64()
            .cmp(&left["json_bytes"].as_u64())
            .then(left["toolset"].as_str().cmp(&right["toolset"].as_str()))
    });

    let payload = json!({
        "platform": platform,
        "system_prompt": {"chars": chars(&prompt), "bytes": bytes(&prompt)},
        "skills_index": {"chars": chars(&skills), "bytes": bytes(&skills)},
        "tools": {"count": definitions.len(), "json_chars": chars(&serde_json::to_string(&definitions)?), "json_bytes": tool_bytes},
        "toolsets": toolset_breakdown,
        "prompt_without_skills": {"chars": chars(&prompt.replace(&skills, "")), "bytes": bytes(&prompt.replace(&skills, ""))},
    });

    if json_output {
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    println!("Prompt size for platform '{platform}' (offline):");
    println!(
        "  System prompt:  {} bytes ({} chars)",
        bytes(&prompt),
        chars(&prompt)
    );
    println!(
        "  Skills index:   {} bytes ({} chars)",
        bytes(&skills),
        chars(&skills)
    );
    println!(
        "  Tool schemas:   {} bytes across {} tool(s)",
        tool_bytes,
        definitions.len()
    );
    if !toolset_breakdown.is_empty() {
        println!();
        println!("  Toolsets by size:");
        for group in &toolset_breakdown {
            println!(
                "    {:<16} {:>3} tool(s)  {:>8} bytes",
                group["toolset"].as_str().unwrap_or("(unknown)"),
                group["tool_count"].as_u64().unwrap_or_default(),
                group["json_bytes"].as_u64().unwrap_or_default()
            );
        }
    }
    Ok(())
}

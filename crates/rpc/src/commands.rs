//! Bounded slash-command catalog for the RPC gateway.
//!
//! Mirrors the shape of upstream `tui_gateway/command_discovery.py` (`commands.catalog`,
//! `command.resolve`, `complete.slash`) over the subset of slash commands this port can
//! actually execute. Registry commands this port does not run are intentionally absent
//! rather than advertised as `slash_exec: true`.

use serde_json::{Map, Value, json};

pub struct CommandDef {
    pub name: &'static str,
    pub description: &'static str,
    pub category: &'static str,
    pub aliases: &'static [&'static str],
    pub args_hint: &'static str,
}

#[rustfmt::skip]
pub const COMMANDS: &[CommandDef] = &[
    CommandDef { name: "new", description: "Start a new session (fresh session ID + history)", category: "Session", aliases: &["reset"], args_hint: "[name]" },
    CommandDef { name: "clear", description: "Clear screen and start a new session", category: "Session", aliases: &[], args_hint: "" },
    CommandDef { name: "resume", description: "Resume an existing session by exact ID", category: "Session", aliases: &["sessions"], args_hint: "<session-id>" },
    CommandDef { name: "history", description: "Show conversation history", category: "Session", aliases: &[], args_hint: "" },
    CommandDef { name: "undo", description: "Back up one user turn for editing", category: "Session", aliases: &[], args_hint: "" },
    CommandDef { name: "rollback", description: "List or restore filesystem checkpoints (restores keep your hand-edits; --all overrides)", category: "Session", aliases: &[], args_hint: "[number] [--all]" },
    CommandDef { name: "rewind", description: "Rewind to an earlier prompt to edit & resend it, or fork from there", category: "Session", aliases: &[], args_hint: "[N | fork N]" },
    CommandDef { name: "branch", description: "Branch the current session into a new independent copy", category: "Session", aliases: &["fork"], args_hint: "[--here] [name]" },
    CommandDef { name: "compress", description: "Compress conversation context (add 'here [N]' to keep recent N turns; --preview shows what would happen)", category: "Session", aliases: &["compact"], args_hint: "[here [N] | focus topic | --preview|--dry-run]" },
    CommandDef { name: "title", description: "Set a title for the current session", category: "Session", aliases: &[], args_hint: "[name]" },
    CommandDef { name: "stop", description: "Interrupt the running turn", category: "Session", aliases: &["interrupt"], args_hint: "" },
    CommandDef { name: "goal", description: "Set a standing goal Hermes works on across turns", category: "Session", aliases: &[], args_hint: "[text | show | add <criterion> | remove <N|all> | subgoals | pause | resume | clear | status]" },
    CommandDef { name: "loop", description: "Re-run a prompt on a recurring interval in this session", category: "Session", aliases: &[], args_hint: "[interval] <prompt> [--times N] [--forever] [--later] [--until <condition>] | status | pause | resume | stop" },
    CommandDef { name: "heartbeat", description: "Set a recurring session heartbeat instruction", category: "Session", aliases: &["hb"], args_hint: "[every <interval> <prompt> | status | pause | resume | stop]" },
    CommandDef { name: "model", description: "Switch model (session-scoped; --provider name)", category: "Configuration", aliases: &[], args_hint: "[model|reset] [--provider name]" },
    CommandDef { name: "reasoning", description: "Manage reasoning effort", category: "Configuration", aliases: &[], args_hint: "[level]" },
    CommandDef { name: "approvals", description: "Show or set the persistent dangerous-command approval mode", category: "Configuration", aliases: &[], args_hint: "[manual|smart|off]" },
    CommandDef { name: "busy", description: "Control how messages behave while Hermes is working", category: "Configuration", aliases: &[], args_hint: "[queue|steer|interrupt|status]" },
    CommandDef { name: "config", description: "Show current configuration", category: "Configuration", aliases: &[], args_hint: "" },
    CommandDef { name: "profile", description: "Show active profile name and home directory", category: "Info", aliases: &[], args_hint: "" },
    CommandDef { name: "tools", description: "Manage tools: /tools [list|disable|enable] [name...]", category: "Tools & Skills", aliases: &[], args_hint: "[list|disable|enable] [name...]" },
    CommandDef { name: "toolsets", description: "List available toolsets", category: "Tools & Skills", aliases: &[], args_hint: "" },
    CommandDef { name: "skills", description: "Review pending skill writes or list skills", category: "Tools & Skills", aliases: &[], args_hint: "[pending|approve|reject|diff|approval] [id|on|off]" },
    CommandDef { name: "memory", description: "Review pending memory writes / toggle the approval gate", category: "Tools & Skills", aliases: &[], args_hint: "[pending|approve|reject|approval] [id|on|off]" },
    CommandDef { name: "cron", description: "Manage scheduled tasks", category: "Tools & Skills", aliases: &[], args_hint: "[subcommand]" },
    CommandDef { name: "status", description: "Show session, model, token, and context info", category: "Info", aliases: &[], args_hint: "" },
    CommandDef { name: "usage", description: "Show token usage", category: "Info", aliases: &[], args_hint: "" },
    CommandDef { name: "help", description: "Show available commands", category: "Info", aliases: &[], args_hint: "[filter]" },
    CommandDef { name: "quit", description: "Exit Hermes TUI", category: "Exit", aliases: &["exit"], args_hint: "" },
];

pub fn resolve(word: &str) -> Option<&'static CommandDef> {
    let word = word.trim().trim_start_matches('/').to_ascii_lowercase();
    if word.is_empty() {
        return None;
    }
    COMMANDS
        .iter()
        .find(|command| command.name == word || command.aliases.contains(&word.as_str()))
}

pub fn catalog(skills: Vec<(String, String)>, quick_commands: &[(String, String)]) -> Value {
    let mut pairs: Vec<Value> = Vec::new();
    let mut canon: Map<String, Value> = Map::new();
    let mut commands: Map<String, Value> = Map::new();
    let mut categories: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for command in COMMANDS {
        let key = format!("/{}", command.name);
        let row = json!([key, command.description]);
        pairs.push(row.clone());
        canon.insert(key.to_ascii_lowercase(), json!(key));
        commands.insert(
            key.clone(),
            json!({
                "argument_mode": if command.args_hint.is_empty() { Value::Null } else { json!("text") },
                "desktop": null,
                "desktop_subcommands": null,
                "slash_exec": true,
            }),
        );
        for alias in command.aliases {
            let alias_key = format!("/{alias}");
            canon.insert(alias_key.clone(), json!(key));
            commands.insert(
                alias_key,
                json!({
                    "argument_mode": if command.args_hint.is_empty() { Value::Null } else { json!("text") },
                    "desktop": null,
                    "desktop_subcommands": null,
                    "slash_exec": true,
                }),
            );
        }
        if let Some((_, rows)) = categories
            .iter_mut()
            .find(|(name, _)| *name == command.category)
        {
            rows.push(row);
        } else {
            categories.push((command.category, vec![row]));
        }
    }
    let mut skills_map = Map::new();
    let mut skill_rows: Vec<Value> = Vec::new();
    for (name, description) in &skills {
        let key = format!("/{}", name.trim_start_matches('/'));
        if canon.contains_key(&key.to_ascii_lowercase()) {
            continue;
        }
        let row = json!([key, description]);
        pairs.push(row.clone());
        skill_rows.push(row);
        skills_map.insert(key, json!({"usage": 0, "origin": "local"}));
    }
    let skill_count = skills_map.len();
    for (name, description) in quick_commands {
        let key = format!("/{}", name.trim().trim_start_matches('/'));
        if name.trim().is_empty() || canon.contains_key(&key.to_ascii_lowercase()) {
            continue;
        }
        let row = json!([key, description]);
        pairs.push(row.clone());
        canon.insert(key.to_ascii_lowercase(), json!(key));
        if let Some((_, rows)) = categories
            .iter_mut()
            .find(|(name, _)| *name == "User commands")
        {
            rows.push(row);
        } else {
            categories.push(("User commands", vec![row]));
        }
    }
    let categories: Vec<Value> = categories
        .into_iter()
        .map(|(name, rows)| json!({"name": name, "pairs": rows}))
        .collect();
    json!({
        "pairs": pairs,
        "sub": {},
        "canon": canon,
        "commands": commands,
        "categories": categories,
        "skills": skills_map,
        "skill_count": skill_count,
        "warning": "",
        "plugin_discovery_error": "",
        "plugin_commands": {},
        "plugin_busy_commands": [],
        "retired": {},
    })
}

pub fn completions(
    text: &str,
    skills: &[(String, String)],
    quick_commands: &[(String, String)],
) -> Value {
    if !text.starts_with('/') {
        return json!({"items": []});
    }
    const LIMIT: usize = 30;
    let after_slash = &text[1..];
    let token = after_slash.split_whitespace().next().unwrap_or("");
    let token_lower = token.to_ascii_lowercase();
    let mut items: Vec<Value> = Vec::new();
    let mut command_items: Vec<Value> = Vec::new();
    for command in COMMANDS {
        if command.name.starts_with(&token_lower)
            || command
                .aliases
                .iter()
                .any(|alias| alias.starts_with(&token_lower))
        {
            command_items.push(json!({
                "text": format!("/{}", command.name),
                "display": format!("/{}", command.name),
                "meta": command.description,
                "kind": "command",
            }));
        }
    }
    command_items.truncate(LIMIT);
    items.extend(command_items);
    let mut skill_items: Vec<Value> = Vec::new();
    for (name, description) in skills {
        let bare = name.trim_start_matches('/');
        if bare.to_ascii_lowercase().starts_with(&token_lower) {
            skill_items.push(json!({
                "text": format!("/{bare}"),
                "display": format!("/{bare}"),
                "meta": description,
                "kind": "skill",
            }));
        }
    }
    skill_items.truncate(LIMIT);
    items.extend(skill_items);
    let mut quick_items: Vec<Value> = Vec::new();
    for (name, description) in quick_commands {
        let bare = name.trim_start_matches('/');
        if bare.to_ascii_lowercase().starts_with(&token_lower) {
            quick_items.push(json!({
                "text": format!("/{bare}"),
                "display": format!("/{bare}"),
                "meta": description,
                "kind": "command",
            }));
        }
    }
    quick_items.truncate(LIMIT);
    items.extend(quick_items);
    let replace_from = if text.contains(' ') {
        Some(text.rfind(' ').map_or(1, |index| index + 1))
    } else {
        Some(1)
    };
    json!({"items": items, "replace_from": replace_from})
}

pub fn help_text() -> String {
    let mut lines = vec!["Available commands:".to_owned()];
    let mut category = "";
    for command in COMMANDS {
        if command.category != category {
            category = command.category;
            lines.push(String::new());
            lines.push(format!("{category}:"));
        }
        let args = if command.args_hint.is_empty() {
            String::new()
        } else {
            format!(" {}", command.args_hint)
        };
        lines.push(format!(
            "  /{}{args} — {}",
            command.name, command.description
        ));
    }
    lines.join("\n")
}

//! ACP slash-command catalog and parser.
//!
//! Bounded local subset of upstream `acp_adapter/commands.py` and
//! `acp_adapter/gateway_session_meta.py`: only registered commands (not paths or unknown `/words`)
//! are answered in-process; every other command text is submitted to the runner as a prompt.

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug)]
pub struct CommandDef {
    pub name: &'static str,
    pub description: &'static str,
    pub input_hint: Option<&'static str>,
}

pub const COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "help",
        description: "List available commands",
        input_hint: None,
    },
    CommandDef {
        name: "model",
        description: "Show current model and provider, or switch models",
        input_hint: Some("model name to switch to"),
    },
    CommandDef {
        name: "tools",
        description: "List available tools",
        input_hint: None,
    },
    CommandDef {
        name: "context",
        description: "Show conversation context usage",
        input_hint: None,
    },
    CommandDef {
        name: "reset",
        description: "Clear conversation history",
        input_hint: None,
    },
    CommandDef {
        name: "compress",
        description: "Compress conversation context",
        input_hint: None,
    },
    CommandDef {
        name: "steer",
        description: "Inject guidance into the currently running agent turn",
        input_hint: Some("guidance for the active turn"),
    },
    CommandDef {
        name: "queue",
        description: "Queue a prompt to run after the current turn finishes",
        input_hint: Some("prompt to run next"),
    },
    CommandDef {
        name: "usage",
        description: "Show token usage and rate limits",
        input_hint: None,
    },
    CommandDef {
        name: "status",
        description: "Show session, model, token, and context info",
        input_hint: None,
    },
    CommandDef {
        name: "version",
        description: "Show Hermes version",
        input_hint: None,
    },
    CommandDef {
        name: "title",
        description: "Show or set the session title",
        input_hint: Some("new title"),
    },
    CommandDef {
        name: "undo",
        description: "Remove the last N user turns and their replies",
        input_hint: Some("number of turns"),
    },
    CommandDef {
        name: "retry",
        description: "Resend the last user message",
        input_hint: None,
    },
];

pub fn resolve(name: &str) -> Option<&'static CommandDef> {
    let name = name.trim().trim_start_matches('/').to_ascii_lowercase();
    match name.as_str() {
        "new" | "clear" => Some(COMMANDS.iter().find(|command| command.name == "reset")?),
        _ => COMMANDS.iter().find(|command| command.name == name),
    }
}

/// Parsed registered slash command: canonical name, alias spelling and raw argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedCommand {
    pub name: String,
    pub alias_used: String,
    pub argument: String,
}

/// Parse a registered slash command, keeping the alias spelling used by the caller.
///
/// Paths such as `/etc/hosts` and unknown `/words` return `None` so they flow to the model.
pub fn parse_command_full(text: &str) -> Option<ParsedCommand> {
    let stripped = text.trim_start();
    let rest = stripped.strip_prefix('/')?;
    let alias_used = rest
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if alias_used.is_empty() || alias_used.contains('/') {
        return None;
    }
    let command = resolve(&alias_used)?;
    let argument = rest
        .split_once(char::is_whitespace)
        .map(|(_, argument)| argument.trim().to_owned())
        .unwrap_or_default();
    Some(ParsedCommand {
        name: command.name.to_owned(),
        alias_used,
        argument,
    })
}

/// Parse a registered slash command into `(canonical_name, argument)`.
///
/// Paths such as `/etc/hosts` and unknown `/words` return `None` so they flow to the model.
pub fn parse_command(text: &str) -> Option<(String, String)> {
    parse_command_full(text).map(|parsed| (parsed.name, parsed.argument))
}

pub fn available_commands() -> Vec<Value> {
    COMMANDS
        .iter()
        .map(|command| {
            let mut row = json!({
                "name": command.name,
                "description": command.description,
            });
            if let Some(hint) = command.input_hint {
                row["input"] = json!({"hint": hint});
            }
            row
        })
        .collect()
}

pub fn available_commands_update() -> Value {
    json!({
        "sessionUpdate": "available_commands_update",
        "availableCommands": available_commands(),
    })
}

pub fn help_text() -> String {
    let mut lines = vec!["Available commands:".to_owned(), String::new()];
    for command in COMMANDS {
        lines.push(format!("  /{:10}  {}", command.name, command.description));
    }
    lines.push(String::new());
    lines.push("Unrecognized /commands are sent to the model as normal messages.".to_owned());
    lines.join("\n")
}

/// Bounded tool listing from the compiled tool registry plus this session's editor MCP servers.
pub fn tools_text_with_mcp(editor_mcp_names: &[String]) -> String {
    let names: Vec<&str> = hermes_tools::registry::ALL
        .iter()
        .filter(|entry| entry.toolset.is_some())
        .map(|entry| entry.name)
        .collect();
    if names.is_empty() && editor_mcp_names.is_empty() {
        return "No tools available.".to_owned();
    }
    let mut lines = if names.is_empty() {
        vec!["No built-in tools available.".to_owned()]
    } else {
        let mut lines = vec![format!("Available tools ({}):", names.len())];
        for name in names {
            lines.push(format!("  {name}"));
        }
        lines
    };
    if !editor_mcp_names.is_empty() {
        lines.push(format!(
            "Editor MCP servers: {}",
            editor_mcp_names.join(", ")
        ));
    }
    lines.join("\n")
}

/// Bounded tool listing from the compiled tool registry (no per-session toolset expansion here).
pub fn tools_text() -> String {
    tools_text_with_mcp(&[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_registered_commands_and_ignores_paths() {
        assert_eq!(
            parse_command("/model openai:gpt-5"),
            Some(("model".to_owned(), "openai:gpt-5".to_owned()))
        );
        assert_eq!(
            parse_command("  /new hello"),
            Some(("reset".to_owned(), "hello".to_owned()))
        );
        assert_eq!(parse_command("/etc/hosts is wrong"), None);
        assert_eq!(parse_command("/tmp/x"), None);
        assert_eq!(parse_command("/unknown words"), None);
        assert_eq!(parse_command("plain text"), None);
        assert_eq!(
            parse_command_full("  /new hello"),
            Some(ParsedCommand {
                name: "reset".to_owned(),
                alias_used: "new".to_owned(),
                argument: "hello".to_owned(),
            })
        );
        assert_eq!(
            parse_command_full("/CLEAR").map(|parsed| parsed.alias_used),
            Some("clear".to_owned())
        );
        let names: Vec<&str> = COMMANDS.iter().map(|command| command.name).collect();
        for expected in [
            "help", "model", "tools", "context", "reset", "compress", "steer", "queue", "version",
            "status", "usage", "title", "undo", "retry",
        ] {
            assert!(names.contains(&expected), "missing {expected}");
        }
    }
}

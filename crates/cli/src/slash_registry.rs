//! Slash command registry, copied from the pinned upstream `COMMAND_REGISTRY`
//! (`hermes_cli/commands.py`). The table is the full upstream list so unknown-command
//! hints and prefix expansion see the same names; `ported` marks what this port runs.

pub struct CommandDef {
    pub name: &'static str,
    pub description: &'static str,
    pub category: &'static str,
    pub aliases: &'static [&'static str],
    pub args_hint: &'static str,
    pub gateway_only: bool,
}

#[rustfmt::skip]
pub const REGISTRY: &[CommandDef] = &[
    CommandDef { name: "start", description: "Acknowledge platform start pings without a reply", category: "Session", aliases: &[], args_hint: "", gateway_only: true },
    CommandDef { name: "new", description: "Start a new session (fresh session ID + history)", category: "Session", aliases: &["reset"], args_hint: "[name]", gateway_only: false },
    CommandDef { name: "topic", description: "Enable or inspect Telegram DM topic sessions", category: "Session", aliases: &[], args_hint: "[off|help|session-id]", gateway_only: true },
    CommandDef { name: "clear", description: "Clear screen and start a new session", category: "Session", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "redraw", description: "Force a full UI repaint (recovers from terminal drift)", category: "Session", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "history", description: "Show conversation history", category: "Session", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "save", description: "Export the current conversation (bare /save shows usage)", category: "Session", aliases: &[], args_hint: "<json|md|html> [filename] [redact]", gateway_only: false },
    CommandDef { name: "retry", description: "Retry the last message (resend to agent)", category: "Session", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "prompt", description: "Compose your next prompt in $EDITOR (markdown), then send it", category: "Session", aliases: &["compose"], args_hint: "[initial text]", gateway_only: false },
    CommandDef { name: "undo", description: "Back up N user turns and re-prompt (default 1)", category: "Session", aliases: &[], args_hint: "[N]", gateway_only: false },
    CommandDef { name: "rewind", description: "Rewind to an earlier prompt to edit & resend it, or fork from there (Esc Esc)", category: "Session", aliases: &[], args_hint: "[N | fork N]", gateway_only: false },
    CommandDef { name: "title", description: "Set a title for the current session", category: "Session", aliases: &[], args_hint: "[name]", gateway_only: false },
    CommandDef { name: "handoff", description: "Hand off this session to a messaging platform (Telegram, Discord, etc.)", category: "Session", aliases: &[], args_hint: "<platform>", gateway_only: false },
    CommandDef { name: "branch", description: "Branch the current session (new thread on Discord/Telegram/Slack/Matrix; --here stays here)", category: "Session", aliases: &["fork"], args_hint: "[--here] [name]", gateway_only: false },
    CommandDef { name: "worktree", description: "Show, list, create, or prune isolated git worktrees", category: "Session", aliases: &[], args_hint: "[new [name]|list|prune [--dry-run]]", gateway_only: false },
    CommandDef { name: "compress", description: "Compress conversation context (add 'here [N]' to keep recent N turns; --preview shows what would happen)", category: "Session", aliases: &["compact"], args_hint: "[here [N] | focus topic | --preview|--dry-run]", gateway_only: false },
    CommandDef { name: "rollback", description: "List or restore filesystem checkpoints (restores keep your hand-edits; --all overrides)", category: "Session", aliases: &[], args_hint: "[number] [--all]", gateway_only: false },
    CommandDef { name: "backup", description: "State snapshots and shareable profile archives (snapshot, export, import)", category: "Session", aliases: &[], args_hint: "[snapshot [list|create [label]|restore <id>|prune [N]] | export [profile] [-o out.tar.gz] | import <archive.tar.gz> [--name <name>]]", gateway_only: false },
    CommandDef { name: "stop", description: "Interrupt the running turn and stop this session's background subagents and processes", category: "Session", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "discard", description: "Drop a turn lost when Hermes restarted so this chat's queue runs again", category: "Session", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "pause", description: "Pause new work globally (emergency stop); '/pause off' resumes", category: "Session", aliases: &[], args_hint: "[reason | off]", gateway_only: false },
    CommandDef { name: "approve", description: "Approve a pending dangerous command", category: "Session", aliases: &[], args_hint: "[session|always]", gateway_only: true },
    CommandDef { name: "deny", description: "Deny a pending dangerous command (optionally with a reason)", category: "Session", aliases: &[], args_hint: "[all] [reason]", gateway_only: true },
    CommandDef { name: "bg", description: "Run a prompt in a separate background session", category: "Session", aliases: &[], args_hint: "<prompt>", gateway_only: false },
    CommandDef { name: "btw", description: "Ask a side question about the current conversation without interrupting it", category: "Session", aliases: &[], args_hint: "<question>", gateway_only: false },
    CommandDef { name: "agents", description: "Show active agents and running tasks", category: "Session", aliases: &["tasks"], args_hint: "", gateway_only: false },
    CommandDef { name: "journey", description: "Open the learning journey timeline", category: "Session", aliases: &["learning", "memory-graph"], args_hint: "[list|delete <id>|edit <id>]", gateway_only: false },
    CommandDef { name: "queue", description: "Queue a prompt for the next turn, or list/edit/rm/move/clear queued prompts", category: "Session", aliases: &["q"], args_hint: "[<prompt>|list|edit N <prompt>|rm N|move A B|clear]", gateway_only: false },
    CommandDef { name: "steer", description: "Inject a message after the next tool call without interrupting", category: "Session", aliases: &["s"], args_hint: "<prompt>", gateway_only: false },
    CommandDef { name: "goal", description: "Set a standing goal Hermes works on across turns until achieved", category: "Session", aliases: &[], args_hint: "[text | -- <text> | draft <text> | show | add <criterion> | remove <N|all> | subgoals | gate add <cmd> | pause | resume | clear | status | wait <pid> | unwait]", gateway_only: false },
    CommandDef { name: "refine", description: "Review this conversation now and save lessons to memory/skills", category: "Session", aliases: &[], args_hint: "[focus instructions]", gateway_only: false },
    CommandDef { name: "review", description: "Spawn an independent subagent to review the work just discussed (PR, code, docs)", category: "Session", aliases: &[], args_hint: "[review instructions]", gateway_only: false },
    CommandDef { name: "loop", description: "Re-run a prompt on a recurring interval in this session", category: "Session", aliases: &[], args_hint: "[interval] <prompt> [--times N] [--forever] [--later] [--until <condition>] | status | pause | resume | stop", gateway_only: false },
    // Upstream retired `/heartbeat` into `/loop … --later --forever`; this port keeps the direct
    // command over its durable `heartbeat:<session_id>` manager and driver.
    CommandDef { name: "heartbeat", description: "Set a recurring session heartbeat instruction", category: "Session", aliases: &["hb"], args_hint: "[every <interval> <prompt> | status | pause | resume | stop]", gateway_only: false },
    CommandDef { name: "plan", description: "Write a markdown implementation plan to .hermes/plans/ without executing anything", category: "Session", aliases: &[], args_hint: "[task]", gateway_only: false },
    CommandDef { name: "moa", description: "Run one prompt through the default Mixture of Agents preset, then restore your model", category: "Session", aliases: &[], args_hint: "<prompt>", gateway_only: false },
    CommandDef { name: "status", description: "Show session, model, token, and context info", category: "Session", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "context", description: "Show detailed context window view with usage gauge, category breakdown, compression stats, and throughput", category: "Session", aliases: &["ctx"], args_hint: "[all]", gateway_only: false },
    CommandDef { name: "whoami", description: "Show your slash command access (admin / user)", category: "Info", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "profile", description: "Show active profile name and home directory", category: "Info", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "sethome", description: "Set this chat as the home channel", category: "Session", aliases: &[], args_hint: "", gateway_only: true },
    CommandDef { name: "resume", description: "Resume an existing session by exact ID", category: "Session", aliases: &[], args_hint: "<session-id>", gateway_only: false },
    CommandDef { name: "config", description: "Show current configuration", category: "Configuration", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "model", description: "Switch model (session-scoped; --global to persist)", category: "Configuration", aliases: &[], args_hint: "[model|reset] [--provider name] [--reasoning level] [--global|--session] [--refresh] | --runtime [auto|codex_app_server]", gateway_only: false },
    CommandDef { name: "personality", description: "Set a predefined personality", category: "Configuration", aliases: &[], args_hint: "[name]", gateway_only: false },
    CommandDef { name: "statusbar", description: "Toggle the context/model status bar", category: "Configuration", aliases: &["sb"], args_hint: "[battery [on|off|status] | indicator [style]]", gateway_only: false },
    CommandDef { name: "timestamps", description: "Toggle [HH:MM] timestamps on messages and /history", category: "Configuration", aliases: &["ts"], args_hint: "[on|off|status]", gateway_only: false },
    CommandDef { name: "diff", description: "Show git changes in the working directory", category: "Info", aliases: &[], args_hint: "[staged|all|session] [--stat] [path...]", gateway_only: false },
    CommandDef { name: "verbose", description: "Cycle tool progress display: off -> new -> all -> verbose", category: "Configuration", aliases: &[], args_hint: "[off|new|all|verbose]", gateway_only: false },
    CommandDef { name: "footer", description: "Toggle gateway runtime-metadata footer on final replies", category: "Configuration", aliases: &[], args_hint: "[on|off|status]", gateway_only: false },
    CommandDef { name: "mute", description: "Silence this chat (no replies) until you send /mute again", category: "Session", aliases: &[], args_hint: "[duration]", gateway_only: true },
    CommandDef { name: "yolo", description: "Toggle YOLO mode (skip all dangerous command approvals)", category: "Configuration", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "approvals", description: "Show or set the persistent dangerous-command approval mode", category: "Configuration", aliases: &[], args_hint: "[manual|smart|off]", gateway_only: false },
    CommandDef { name: "reasoning", description: "Manage reasoning effort and display", category: "Configuration", aliases: &[], args_hint: "[level|show|hide|full|clamp] [--global]", gateway_only: false },
    CommandDef { name: "fast", description: "Fast mode — OpenAI Priority Processing / Anthropic Fast Mode (normal/fast/auto/cold/ultrafast)", category: "Configuration", aliases: &[], args_hint: "[normal|fast|auto|cold|ultrafast|status] [--global]", gateway_only: false },
    CommandDef { name: "skin", description: "Show or change the display skin/theme", category: "Configuration", aliases: &[], args_hint: "[name]", gateway_only: false },
    CommandDef { name: "voice", description: "Toggle voice mode", category: "Configuration", aliases: &[], args_hint: "[on|off|tts|status]", gateway_only: false },
    CommandDef { name: "wake", description: "Toggle the 'Hey Hermes' wake word listener", category: "Configuration", aliases: &[], args_hint: "[on|off|status]", gateway_only: false },
    CommandDef { name: "busy", description: "Control how messages behave while Hermes is working", category: "Configuration", aliases: &[], args_hint: "[queue|steer|interrupt|status]", gateway_only: false },
    CommandDef { name: "autoprune", description: "Turn automatic pruning of old sessions on or off", category: "Configuration", aliases: &[], args_hint: "[on|off|later|status]", gateway_only: false },
    CommandDef { name: "tools", description: "Manage tools: /tools [list|disable|enable] [name...]", category: "Tools & Skills", aliases: &[], args_hint: "[list|disable|enable] [name...]", gateway_only: false },
    CommandDef { name: "toolsets", description: "List available toolsets", category: "Tools & Skills", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "skills", description: "Search, install, inspect, or manage skills", category: "Tools & Skills", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "memory", description: "Review pending memory writes / toggle the approval gate", category: "Tools & Skills", aliases: &[], args_hint: "[pending|approve|reject|approval] [id|on|off]", gateway_only: false },
    CommandDef { name: "bundles", description: "List skill bundles (aliases /<name> for multiple skills)", category: "Tools & Skills", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "pet", description: "Toggle or adopt a petdex mascot (/pet, /pet list, /pet <slug>)", category: "Tools & Skills", aliases: &[], args_hint: "[toggle|list|scale <n>|hatch <description>|<slug>]", gateway_only: false },
    CommandDef { name: "learn", description: "Learn a reusable skill from anything you describe (dirs, URLs, this chat, notes)", category: "Tools & Skills", aliases: &[], args_hint: "<what to learn from>", gateway_only: false },
    CommandDef { name: "init", description: "Generate or update AGENTS.md project instructions from a repo scan", category: "Tools & Skills", aliases: &[], args_hint: "[notes]", gateway_only: false },
    CommandDef { name: "cron", description: "Manage scheduled tasks", category: "Tools & Skills", aliases: &[], args_hint: "[subcommand]", gateway_only: false },
    CommandDef { name: "suggestions", description: "Review suggested automations (accept/dismiss)", category: "Tools & Skills", aliases: &["suggest"], args_hint: "[accept|dismiss N | catalog]", gateway_only: false },
    CommandDef { name: "blueprint", description: "Set up an automation from a blueprint template", category: "Tools & Skills", aliases: &["bp"], args_hint: "[name] [slot=value ...]", gateway_only: false },
    CommandDef { name: "curator", description: "Background skill maintenance (status, run, pin, archive, list-archived)", category: "Tools & Skills", aliases: &[], args_hint: "[subcommand]", gateway_only: false },
    CommandDef { name: "kanban", description: "Multi-profile collaboration board (tasks, links, comments)", category: "Tools & Skills", aliases: &[], args_hint: "[subcommand]", gateway_only: false },
    CommandDef { name: "reload", description: "Reload .env (terminal), MCP servers (mcp) or the skills list (skills)", category: "Tools & Skills", aliases: &[], args_hint: "[mcp|skills]", gateway_only: false },
    CommandDef { name: "browser", description: "Connect browser tools to your live Chromium-family browser via CDP", category: "Tools & Skills", aliases: &[], args_hint: "[connect|disconnect|status]", gateway_only: false },
    CommandDef { name: "plugins", description: "List installed plugins and their status", category: "Tools & Skills", aliases: &[], args_hint: "[update|auto-update [on|off]]", gateway_only: false },
    CommandDef { name: "help", description: "Show available commands (/help skills lists skill commands, /help <text> filters)", category: "Info", aliases: &[], args_hint: "[<page>|skills|<filter>]", gateway_only: false },
    CommandDef { name: "palette", description: "Open the fuzzy command palette (also Ctrl+P)", category: "Info", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "restart", description: "Gracefully restart the gateway after draining active runs", category: "Session", aliases: &[], args_hint: "", gateway_only: true },
    CommandDef { name: "usage", description: "Show token usage and rate limits; `reset` redeems a banked Codex limit reset", category: "Info", aliases: &[], args_hint: "[reset [--force]]", gateway_only: false },
    CommandDef { name: "login", description: "Sign in with a Nous account (keeps your connectors)", category: "Info", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "billing", description: "Your Nous balance and plan; `topup` adds credits, `upgrade` changes your plan", category: "Info", aliases: &[], args_hint: "[topup|upgrade]", gateway_only: false },
    CommandDef { name: "insights", description: "Show usage insights and analytics", category: "Info", aliases: &[], args_hint: "[days]", gateway_only: false },
    CommandDef { name: "platforms", description: "Show messaging platform status; pause or resume a failing platform's reconnects", category: "Info", aliases: &[], args_hint: "[list|pause <name>|resume <name>]", gateway_only: false },
    CommandDef { name: "copy", description: "Copy the last assistant response to clipboard", category: "Info", aliases: &[], args_hint: "[number]", gateway_only: false },
    CommandDef { name: "paste", description: "Attach clipboard image from your clipboard", category: "Info", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "image", description: "Attach a local image file for your next prompt", category: "Info", aliases: &[], args_hint: "<path>", gateway_only: false },
    CommandDef { name: "update", description: "Update Hermes Agent to the latest version", category: "Info", aliases: &[], args_hint: "", gateway_only: false },
    CommandDef { name: "version", description: "Show Hermes Agent version", category: "Info", aliases: &["v"], args_hint: "", gateway_only: false },
    CommandDef { name: "debug", description: "Debug report (versions, config keys, error counts; no log text): shows the privacy notice; /debug upload shares links", category: "Info", aliases: &[], args_hint: "[upload|nous upload|local]", gateway_only: false },
    CommandDef { name: "quit", description: "Exit the CLI (use --delete to also remove session history)", category: "Exit", aliases: &["exit"], args_hint: "[--delete]", gateway_only: false },
];

/// Canonical `(name, description)` pairs for gateway platform menus (Telegram setMyCommands /
/// inline catalog). First occurrence wins if a legacy duplicate rows in.
pub fn telegram_command_catalog() -> Vec<(String, String)> {
    let mut seen = std::collections::HashSet::new();
    let mut catalog = Vec::new();
    for def in REGISTRY {
        if seen.insert(def.name) {
            catalog.push((def.name.to_owned(), def.description.to_owned()));
        }
    }
    catalog
}

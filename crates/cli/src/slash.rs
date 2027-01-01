//! Slash command parsing, help text and unknown-command hints for the interactive
//! session. Strings come from the pinned upstream `locales/en.yaml`
//! (`cli.help.*`, `cli.command.*`) and `hermes_cli/cli_unknown_command.py`.

use crate::slash_registry::{CommandDef, REGISTRY};

/// Upstream `HELP_SESSION_SUBGROUPS`: names that render under their own `/help` heading.
const SUBGROUPS: &[(&str, &[&str])] = &[
    (
        "Context",
        &["compress", "compact", "context", "ctx", "status"],
    ),
    (
        "Background & Automation",
        &[
            "bg",
            "btw",
            "agents",
            "tasks",
            "queue",
            "q",
            "steer",
            "s",
            "goal",
            "refine",
            "loop",
            "heartbeat",
            "moa",
            "journey",
            "learning",
            "memory-graph",
        ],
    ),
];

/// Canonical names this port runs.
const PORTED: &[&str] = &[
    "backup",
    "help",
    "new",
    "clear",
    "history",
    "usage",
    "context",
    "ctx",
    "compress",
    "model",
    "approvals",
    "yolo",
    "memory",
    "status",
    "version",
    "quit",
    "title",
    "resume",
    "save",
    "retry",
    "undo",
    "rollback",
    "diff",
    "skills",
    "branch",
    "rewind",
    "reasoning",
    "profile",
    "config",
    "tools",
    "toolsets",
    "browser",
    "goal",
    "loop",
    "heartbeat",
    "cron",
    "agents",
    "stop",
    "plugins",
];

pub fn is_ported(def: &CommandDef) -> bool {
    PORTED.contains(&def.name)
}

/// Native identity for this Rust build. The Python banner includes installer and
/// update-channel state; this port reports the package version and build target.
pub fn version_info() -> String {
    format!(
        "Hermes Agent v{} (Rust {}/{})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

/// `resolve_command`: a canonical name or alias, without the slash.
pub fn resolve(word: &str) -> Option<&'static CommandDef> {
    let word = word.trim_start_matches('/').to_lowercase();
    REGISTRY
        .iter()
        .find(|def| def.name == word || def.aliases.contains(&word.as_str()))
}

/// Upstream `COMMANDS`: every non-gateway-only name and alias, with its slash.
fn known() -> Vec<String> {
    REGISTRY
        .iter()
        .filter(|def| !def.gateway_only)
        .flat_map(|def| std::iter::once(def.name).chain(def.aliases.iter().copied()))
        .map(|name| format!("/{name}"))
        .collect()
}

pub enum Resolution {
    /// Run this command with the (possibly expanded) line.
    Run(&'static CommandDef, String),
    /// Print these lines; nothing is sent to the model.
    Notice(Vec<String>),
}

/// `process_command` routing for a line that starts with `/`. Prefix expansion follows
/// `_expand_slash_prefix`: a unique prefix, or the shortest unique match, runs that command.
pub fn route(line: &str) -> Resolution {
    let line = line.trim();
    let lower = line.to_lowercase();
    let typed = lower.split_whitespace().next().unwrap_or("").to_owned();
    if let Some(def) = resolve(&typed) {
        if def.gateway_only {
            return Resolution::Notice(vec![format!(
                "/{} runs in messaging chats (Telegram, Discord, Slack, \u{2026}), not in the CLI \u{2014} nothing was sent.",
                typed.trim_start_matches('/')
            )]);
        }
        return Resolution::Run(def, line.to_owned());
    }
    let known = known();
    let mut matches: Vec<&String> = known
        .iter()
        .filter(|name| name.starts_with(&typed))
        .collect();
    if matches.len() > 1 {
        if matches.iter().any(|name| **name == typed) {
            matches.retain(|name| **name == typed);
        } else {
            let shortest = matches.iter().map(|name| name.len()).min().unwrap_or(0);
            let narrowed: Vec<&String> = matches
                .iter()
                .copied()
                .filter(|name| name.len() == shortest)
                .collect();
            if narrowed.len() == 1 {
                matches = narrowed;
            }
        }
    }
    if matches.len() == 1
        && *matches[0] != typed
        && let Some(def) = resolve(matches[0])
    {
        return Resolution::Run(def, format!("{}{}", matches[0], &line[typed.len()..]));
    }
    if matches.len() > 1 {
        let mut names: Vec<&str> = matches.iter().map(|name| name.as_str()).collect();
        names.sort_unstable();
        return Resolution::Notice(vec![
            format!("Ambiguous command: {lower}"),
            format!("Did you mean: {}?", names.join(", ")),
        ]);
    }
    let (lead, pointer) = unknown_command_lines(&typed, &known);
    Resolution::Notice(vec![lead, pointer])
}

/// `unknown_command_lines`: the lead and pointer for a slash token with no handler.
pub fn unknown_command_lines(typed: &str, known: &[String]) -> (String, String) {
    let hint = close_match(typed, known)
        .map(|name| format!(" Did you mean {name}?"))
        .unwrap_or_default();
    (
        format!("Unknown command {typed} \u{2014} nothing was sent.{hint}"),
        "Type /help for the full list.".to_owned(),
    )
}

/// `difflib.get_close_matches(word, possibilities, n=1, cutoff=0.6)`.
fn close_match<'a>(word: &str, possibilities: &'a [String]) -> Option<&'a str> {
    let word: Vec<char> = word.chars().collect();
    possibilities
        .iter()
        .filter_map(|candidate| {
            let chars: Vec<char> = candidate.chars().collect();
            let ratio = ratio(&word, &chars);
            (ratio >= 0.6).then_some((ratio, candidate.as_str()))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)))
        .map(|(_, name)| name)
}

/// `SequenceMatcher(None, a, b).ratio()` (no junk heuristic; names are short).
fn ratio(a: &[char], b: &[char]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    2.0 * matching(a, b) as f64 / (a.len() + b.len()) as f64
}

fn matching(a: &[char], b: &[char]) -> usize {
    // Longest common block, earliest in `a` then in `b`, as difflib picks it.
    let (mut best, mut best_a, mut best_b) = (0, 0, 0);
    for i in 0..a.len() {
        for j in 0..b.len() {
            let mut k = 0;
            while i + k < a.len() && j + k < b.len() && a[i + k] == b[j + k] {
                k += 1;
            }
            if k > best {
                (best, best_a, best_b) = (k, i, j);
            }
        }
    }
    if best == 0 {
        return 0;
    }
    best + matching(&a[..best_a], &b[..best_b]) + matching(&a[best_a + best..], &b[best_b + best..])
}

fn row(command: &str, description: &str) -> String {
    format!("    {command:<15} - {description}")
}

/// `show_help` for `/help [filter]`, restricted to commands this port runs.
pub fn help(arg: &str) -> Vec<String> {
    let arg = arg.trim();
    if matches!(arg.to_lowercase().as_str(), "skills" | "skill") {
        return vec![
            String::new(),
            "  No skill commands installed.".into(),
            String::new(),
        ];
    }
    let query = arg.to_lowercase();
    let header = "(^_^)? Available Commands";
    let rule = format!("+{}+", "-".repeat(55));
    let mut lines = vec![String::new(), rule.clone(), format!("|{header:^55}|"), rule];
    let mut categories: Vec<&str> = Vec::new();
    for def in REGISTRY.iter().filter(|def| !def.gateway_only) {
        if !categories.contains(&def.category) {
            categories.push(def.category);
        }
    }
    let rows_for = |category: &str| -> Vec<(String, String)> {
        let mut rows = Vec::new();
        for def in REGISTRY
            .iter()
            .filter(|def| !def.gateway_only && def.category == category && is_ported(def))
        {
            let description = if def.args_hint.is_empty() {
                def.description.to_owned()
            } else {
                format!(
                    "{} (usage: /{} {})",
                    def.description, def.name, def.args_hint
                )
            };
            rows.push((format!("/{}", def.name), description));
            for alias in def.aliases {
                rows.push((
                    format!("/{alias}"),
                    format!("{} (alias for /{})", def.description, def.name),
                ));
            }
        }
        rows
    };
    let section = |lines: &mut Vec<String>, title: &str, rows: Vec<(String, String)>| {
        let mut printed = false;
        for (command, description) in rows {
            if !query.is_empty()
                && !command.to_lowercase().contains(&query)
                && !description.to_lowercase().contains(&query)
            {
                continue;
            }
            if !printed {
                lines.push(format!("\n  \u{2500}\u{2500} {title} \u{2500}\u{2500}"));
                printed = true;
            }
            lines.push(row(&command, &description));
        }
    };
    for category in categories {
        if category != "Session" {
            section(&mut lines, category, rows_for(category));
            continue;
        }
        let sub_of = |command: &str| {
            SUBGROUPS
                .iter()
                .find(|(_, names)| names.contains(&command.trim_start_matches('/')))
                .map(|(title, _)| *title)
                .unwrap_or("Session")
        };
        let rows = rows_for("Session");
        for title in ["Session", "Context", "Background & Automation"] {
            let bucket = rows
                .iter()
                .filter(|(command, _)| sub_of(command) == title)
                .cloned()
                .collect();
            section(&mut lines, title, bucket);
        }
    }
    if !query.is_empty() {
        lines.push(format!(
            "\n  Filtered by '{arg}' \u{2014} run /help for the full list.\n"
        ));
    }
    lines
}

/// Python's `str.center` (extra padding goes left when the width and padding are odd).
pub fn center(text: &str, width: usize) -> String {
    let length = text.chars().count();
    if length >= width {
        return text.to_owned();
    }
    let pad = width - length;
    let left = pad / 2 + (pad & width & 1);
    format!("{}{text}{}", " ".repeat(left), " ".repeat(pad - left))
}

/// Python's `format(n, ",")`.
pub fn thousands(value: i64) -> String {
    let digits = value.unsigned_abs().to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    if value < 0 {
        out.insert(0, '-');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_resolve_to_the_canonical_command() {
        assert_eq!(resolve("/reset").unwrap().name, "new");
        assert_eq!(resolve("exit").unwrap().name, "quit");
        assert_eq!(resolve("compact").unwrap().name, "compress");
        assert!(resolve("nope").is_none());
    }

    #[test]
    fn typos_get_a_suggestion_and_prefixes_expand() {
        let Resolution::Notice(lines) = route("/modle") else {
            panic!("typo must not run");
        };
        assert_eq!(
            lines[0],
            "Unknown command /modle \u{2014} nothing was sent. Did you mean /model?"
        );
        assert_eq!(lines[1], "Type /help for the full list.");
        let Resolution::Run(def, line) = route("/qui now") else {
            panic!("unique prefix must expand");
        };
        assert_eq!((def.name, line.as_str()), ("quit", "/quit now"));
    }

    #[test]
    fn python_formatting_helpers() {
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(12), "12");
        assert_eq!(center("(^_^) Conversation History", 50).len(), 50);
        assert_eq!(center("ab", 5), "  ab ");
        assert_eq!(center("ab", 4), " ab ");
    }
}

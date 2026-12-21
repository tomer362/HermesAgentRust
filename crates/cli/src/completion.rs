//! Shell completion script generation for `hermes completion`.
//!
//! Ports upstream `hermes_cli/completion.py`: walks the live parser tree so completion scripts
//! never go stale, then prints a bash, zsh or fish script. Profile-name completion is included
//! for profile actions that take a positional name. The profile directory is derived from the
//! command's state directory (falling back to `~/.hermes`) instead of upstream's hardcoded path.

use clap::{Command, CommandFactory};

use crate::Cli;

/// The shell whose completion script is printed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
}

/// Quote a path as a single shell word for embedding in generated scripts.
fn shell_quote(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

/// Print the completion script for `shell` from the live CLI parser, completing profiles under
/// `profiles_dir`.
pub fn script(shell: Shell, profiles_dir: &std::path::Path) -> String {
    // Building clap's full command tree has a large debug-build stack frame; run it on a
    // dedicated stack so callers on small (e.g. test) thread stacks are not sensitive to it.
    let directory = profiles_dir.to_path_buf();
    match std::thread::Builder::new()
        .name("hermes-completion".to_owned())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || build_script(shell, &directory))
    {
        Ok(handle) => handle
            .join()
            .unwrap_or_else(|_| build_script(shell, profiles_dir)),
        Err(_) => build_script(shell, profiles_dir),
    }
}

fn build_script(shell: Shell, profiles_dir: &std::path::Path) -> String {
    let tree = walk(&Cli::command());
    let directory = shell_quote(&profiles_dir.display().to_string());
    match shell {
        Shell::Bash => generate_bash(&tree, &directory),
        Shell::Zsh => generate_zsh(&tree, &directory),
        Shell::Fish => generate_fish(&tree, &directory),
    }
}

struct Node {
    name: String,
    help: String,
    flags: Vec<String>,
    /// The subcommand takes a positional argument (used for profile names).
    takes_positional: bool,
    subcommands: Vec<Node>,
}

fn walk(command: &Command) -> Node {
    let mut subcommands: Vec<Node> = command
        .get_subcommands()
        .filter(|subcommand| !subcommand.is_hide_set())
        .map(walk)
        .collect();
    subcommands.sort_by(|left, right| left.name.cmp(&right.name));
    let flags = command
        .get_arguments()
        .flat_map(|argument| {
            let mut names = Vec::new();
            if let Some(long) = argument.get_long() {
                names.push(format!("--{long}"));
            }
            if let Some(short) = argument.get_short() {
                names.push(format!("-{short}"));
            }
            names
        })
        .collect();
    Node {
        name: command.get_name().to_owned(),
        help: clean(
            &command
                .get_about()
                .map(|about| about.to_string())
                .unwrap_or_default(),
        ),
        flags,
        takes_positional: command.get_positionals().next().is_some(),
        subcommands,
    }
}

/// Strip shell-unsafe characters and truncate, as upstream `_clean` does.
fn clean(text: &str) -> String {
    text.chars()
        .filter(|character| !matches!(character, '\'' | '"' | '\\'))
        .take(60)
        .collect()
}

/// Profile actions that take a profile name, derived from the live parser.
fn profile_name_actions(tree: &Node) -> Vec<&str> {
    tree.subcommands
        .iter()
        .filter(|subcommand| subcommand.name == "profile")
        .flat_map(|profile| profile.subcommands.iter())
        .filter(|action| action.takes_positional)
        .map(|action| action.name.as_str())
        .collect()
}

fn describe_lines(node: &Node, indent: &str) -> String {
    node.subcommands
        .iter()
        .map(|subcommand| format!("{indent}'{}:{}'", subcommand.name, subcommand.help))
        .collect::<Vec<_>>()
        .join("\n")
}

fn generate_bash(tree: &Node, profiles_dir: &str) -> String {
    let top_commands = tree
        .subcommands
        .iter()
        .map(|subcommand| subcommand.name.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let name_actions = profile_name_actions(tree).join("|");
    let mut cases = Vec::new();
    for subcommand in &tree.subcommands {
        if subcommand.name == "profile" && !subcommand.subcommands.is_empty() {
            let actions = subcommand
                .subcommands
                .iter()
                .map(|action| action.name.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            cases.push(format!(
                "        profile)\n            case \"$prev\" in\n                profile)\n                    COMPREPLY=($(compgen -W \"{actions}\" -- \"$cur\"))\n                    return\n                    ;;\n                {name_actions})\n                    COMPREPLY=($(compgen -W \"$(_hermes_profiles)\" -- \"$cur\"))\n                    return\n                    ;;\n            esac\n            ;;"
            ));
        } else if !subcommand.subcommands.is_empty() || !subcommand.flags.is_empty() {
            let words = if !subcommand.subcommands.is_empty() {
                subcommand
                    .subcommands
                    .iter()
                    .map(|child| child.name.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                subcommand.flags.join(" ")
            };
            cases.push(format!(
                "        {})\n            COMPREPLY=($(compgen -W \"{words}\" -- \"$cur\"))\n            return\n            ;;",
                subcommand.name
            ));
        }
    }
    TEMPLATE_BASH
        .replace("{profiles_dir}", profiles_dir)
        .replace("{CASES}", &cases.join("\n"))
        .replace("{TOP_COMMANDS}", &top_commands)
}

fn generate_zsh(tree: &Node, profiles_dir: &str) -> String {
    let top_lines = describe_lines(tree, "                ");
    let mut cases = Vec::new();
    for subcommand in &tree.subcommands {
        if subcommand.subcommands.is_empty() {
            continue;
        }
        if subcommand.name == "profile" {
            let actions = subcommand
                .subcommands
                .iter()
                .map(|action| action.name.as_str())
                .collect::<Vec<_>>()
                .join("|");
            let sub_lines = describe_lines(subcommand, "                        ");
            cases.push(format!(
                "                profile)\n                    case ${{line[2]}} in\n                        {actions})\n                            _hermes_profiles\n                            ;;\n                        *)\n                            local -a profile_cmds\n                            profile_cmds=(\n{sub_lines}\n                            )\n                            _describe 'profile command' profile_cmds\n                            ;;\n                    esac\n                    ;;"
            ));
        } else {
            let safe = subcommand.name.replace('-', "_");
            let sub_lines = describe_lines(subcommand, "                    ");
            cases.push(format!(
                "                {})\n                    local -a {safe}_cmds\n                    {safe}_cmds=(\n{sub_lines}\n                    )\n                    _describe '{} command' {safe}_cmds\n                    ;;",
                subcommand.name, subcommand.name
            ));
        }
    }
    TEMPLATE_ZSH
        .replace("{profiles_dir}", profiles_dir)
        .replace("{TOP_LINES}", &top_lines)
        .replace("{CASES}", &cases.join("\n"))
}

fn generate_fish(tree: &Node, profiles_dir: &str) -> String {
    let top_commands = tree
        .subcommands
        .iter()
        .map(|subcommand| subcommand.name.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let mut lines = vec![
        "# Hermes Agent fish completion".to_owned(),
        "# Add to your config:".to_owned(),
        "#   hermes completion fish | source".to_owned(),
        String::new(),
        "# Helper: list available profiles".to_owned(),
        "function __hermes_profiles".to_owned(),
        "    echo default".to_owned(),
        format!("    if test -d {profiles_dir}"),
        format!("        for d in {profiles_dir}/*/"),
        "            basename $d".to_owned(),
        "        end".to_owned(),
        "    end".to_owned(),
        "end".to_owned(),
        String::new(),
        "# Disable file completion by default".to_owned(),
        "complete -c hermes -f".to_owned(),
        String::new(),
        "# Complete profile names after -p / --profile".to_owned(),
        "complete -c hermes -f -s p -l profile -d 'Profile name' -xa '(__hermes_profiles)'"
            .to_owned(),
        String::new(),
        "# Top-level subcommands".to_owned(),
    ];
    for subcommand in &tree.subcommands {
        lines.push(format!(
            "complete -c hermes -f -n 'not __fish_seen_subcommand_from {top_commands}' -a {} -d '{}'",
            subcommand.name, subcommand.help
        ));
    }
    lines.push(String::new());
    lines.push("# Subcommand completions".to_owned());
    for subcommand in &tree.subcommands {
        if subcommand.subcommands.is_empty() {
            continue;
        }
        lines.push(format!("# {}", subcommand.name));
        for child in &subcommand.subcommands {
            lines.push(format!(
                "complete -c hermes -f -n '__fish_seen_subcommand_from {}' -a {} -d '{}'",
                subcommand.name, child.name, child.help
            ));
        }
        if subcommand.name == "profile" {
            for action in profile_name_actions(tree) {
                lines.push(format!(
                    "complete -c hermes -f -n '__fish_seen_subcommand_from {action}; and __fish_seen_subcommand_from profile' -a '(__hermes_profiles)' -d 'Profile name'"
                ));
            }
        }
    }
    lines.join("\n")
}

const TEMPLATE_BASH: &str = r#"# Hermes Agent bash completion
# Add to ~/.bashrc:
#   eval "$(hermes completion bash)"

_hermes_profiles() {
    local profiles_dir={profiles_dir}
    local profiles="default"
    if [ -d "$profiles_dir" ]; then
        for f in "$profiles_dir"/*/; do
            [ -d "$f" ] && profiles="$profiles $(basename "$f")"
        done
    fi
    echo "$profiles"
}

_hermes_completion() {
    local cur prev
    COMPREPLY=()
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"

    # Complete profile names after -p / --profile
    if [[ "$prev" == "-p" || "$prev" == "--profile" ]]; then
        COMPREPLY=($(compgen -W "$(_hermes_profiles)" -- "$cur"))
        return
    fi

    if [[ $COMP_CWORD -ge 2 ]]; then
        case "${COMP_WORDS[1]}" in
{CASES}
        esac
    fi

    if [[ $COMP_CWORD -eq 1 ]]; then
        COMPREPLY=($(compgen -W "{TOP_COMMANDS}" -- "$cur"))
    fi
}

complete -F _hermes_completion hermes
"#;

const TEMPLATE_ZSH: &str = r#"#compdef hermes
# Hermes Agent zsh completion
# Add to ~/.zshrc:
#   eval "$(hermes completion zsh)"

_hermes_profiles() {
    local -a profiles
    profiles=(default)
    if [[ -d {profiles_dir} ]]; then
        profiles+=({profiles_dir}/*(N/:t))
    fi
    _describe 'profile' profiles
}

_hermes() {
    local context state line
    typeset -A opt_args

    _arguments -C \
        '(-)'{-h,--help}'[Show help and exit]' \
        '(-)'{-V,--version}'[Show version and exit]' \
        '(-)'{-p,--profile}'[Profile name]:profile:_hermes_profiles' \
        '1:command:->commands' \
        '*::arg:->args'

    case $state in
        commands)
            local -a subcmds
            subcmds=(
{TOP_LINES}
            )
            _describe 'hermes command' subcmds
            ;;
        args)
            case ${line[1]} in
{CASES}
            esac
            ;;
    esac
}

compdef _hermes hermes
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const PROFILES: &str = "/tmp/hermes-profiles";

    #[test]
    fn bash_contains_the_completion_function_and_register() {
        let script = script(Shell::Bash, Path::new(PROFILES));
        assert!(script.contains("_hermes_completion()"));
        assert!(script.contains("complete -F _hermes_completion hermes"));
        assert!(script.contains(&format!("local profiles_dir='{PROFILES}'")));
    }

    #[cfg(unix)]
    #[test]
    fn bash_syntax_is_valid() {
        let script = script(Shell::Bash, Path::new(PROFILES));
        let temporary = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(temporary.path(), &script).unwrap();
        let status = std::process::Command::new("bash")
            .arg("-n")
            .arg(temporary.path())
            .status()
            .expect("bash is available");
        assert!(status.success());
    }

    #[test]
    fn profile_actions_complete_profile_names() {
        let bash = script(Shell::Bash, Path::new(PROFILES));
        assert!(bash.contains("_hermes_profiles"));
        assert!(bash.contains("create"));
        let fish = script(Shell::Fish, Path::new(PROFILES));
        assert!(fish.matches("(__hermes_profiles)").count() >= 2);
        let zsh = script(Shell::Zsh, Path::new(PROFILES));
        assert!(zsh.contains("#compdef hermes"));
        assert!(zsh.contains("_hermes_profiles"));
    }

    #[test]
    fn top_level_commands_and_subcommands_appear() {
        let bash = script(Shell::Bash, Path::new(PROFILES));
        assert!(bash.contains("chat"));
        assert!(bash.contains("compaction"));
        assert!(bash.contains("config"));
        let fish = script(Shell::Fish, Path::new(PROFILES));
        assert!(fish.contains("-a chat"));
        assert!(fish.contains("__fish_seen_subcommand_from compaction"));
    }
}

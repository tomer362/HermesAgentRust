//! Sudo password plumbing and askpass prologue builder (upstream
//! `terminal_backends/sudo_askpass.py` and the command-rewrite half of
//! `terminal_backends/sudo.py`).
//!
//! Pure, deterministic seam: quote-aware shell scanning, rewriting real `sudo` command words to
//! `sudo -S -p ''` (stdin form) or the `SUDO_ASKPASS` prefix/suffix (askpass form), deciding
//! when a counted sudo already carries its own stdin/askpass option, collecting the distinct
//! sudo command words for the `-A -V` capability check, background-sudo detection, the bash 3.2
//! prologue that serves one password line through a FIFO helper, and the timeout-token filler.
//! Hosts wire the resulting command/stdin pair into their backend; secrets never appear in the
//! prologue text or argv.

pub const SUDO_ASKPASS_TIMEOUT_TOKEN: &str = "__HERMES_SUDO_ASKPASS_T__";
pub const SUDO_ASKPASS_PREFIX: &str = "SUDO_ASKPASS=\"$__hermes_sudo_dir/a\" ";
pub const SUDO_ASKPASS_SUFFIX: &str = " \"${__hermes_sudo_o[@]}\"";
const TIMEOUT_SLACK_S: u64 = 30;
const FALLBACK_TIMEOUT_S: u64 = 120;

const PROLOGUE_HEAD: &str = "__hermes_sudo_pw=; __hermes_sudo_o=(-S -p '')\n";

const PROLOGUE_TEMPLATE: &str = r#"__hermes_sudo_pw=; __hermes_sudo_o=(-S -p '')
__hermes_sudo_dir=$(\builtin umask 077 && \command mktemp -d "${TMPDIR:-/tmp}/hermes-sudo.XXXXXXXXXX" 2>/dev/null) || __hermes_sudo_dir=
case $__hermes_sudo_dir in *[\"\\\$\`]*) \command rm -rf -- "$__hermes_sudo_dir" 2>/dev/null; __hermes_sudo_dir= ;; esac
if \builtin test -n "$__hermes_sudo_dir" &&
@SUDO_CHECKS@  \builtin test -x /bin/cat && \builtin test -x /bin/rm && \builtin test -x /bin/sleep &&
  \command mkfifo "$__hermes_sudo_dir/p" "$__hermes_sudo_dir/l" 2>/dev/null &&
  \builtin printf '#!/bin/sh\nexit 0\n' > "$__hermes_sudo_dir/a" 2>/dev/null &&
  \command chmod 700 "$__hermes_sudo_dir/a" 2>/dev/null &&
  "$__hermes_sudo_dir/a" </dev/null >/dev/null 2>&1 &&
  \builtin printf '#!/bin/sh\nd="%s"\nuntil (set -C; : > "$d/k") 2>/dev/null; do [ -d "$d" ] || exit 1; /bin/sleep 0.1 2>/dev/null || /bin/sleep 1; done\n/bin/cat -- "$d/p" 2>/dev/null; r=$?\n/bin/rm -f "$d/k"\nexit $r\n' "$__hermes_sudo_dir" >| "$__hermes_sudo_dir/a" 2>/dev/null && \command chmod 700 "$__hermes_sudo_dir/a" 2>/dev/null &&
  \exec 19<>"$__hermes_sudo_dir/l"; then
  IFS= \builtin read -r __hermes_sudo_pw || \builtin :
  __hermes_sudo_i=1
  while \builtin test "$__hermes_sudo_i" -lt @COUNT@; do
    IFS= \builtin read -r __hermes_sudo_x || \builtin break; __hermes_sudo_i=$((__hermes_sudo_i + 1))
  done
  \builtin unset __hermes_sudo_x __hermes_sudo_i
  __hermes_sudo_o=(-A)
( ( \exec 8<"$__hermes_sudo_dir/l" 19>&- </dev/null >/dev/null 2>&1
    \builtin trap '' HUP PIPE; \builtin trap '\builtin :' TERM
    __hermes_sudo_n=@COUNT@
    { __hermes_sudo_i=0
  while \builtin test "$__hermes_sudo_i" -lt "$__hermes_sudo_n"; do
    __hermes_sudo_i=$((__hermes_sudo_i + 1))
    { if \builtin test "$__hermes_sudo_i" -lt "$__hermes_sudo_n"; then
        ( \command mkfifo "$__hermes_sudo_dir/q" ) && ( \command mv -f "$__hermes_sudo_dir/q" "$__hermes_sudo_dir/p" )
      else ( \command rm -f "$__hermes_sudo_dir/p" ); fi >/dev/null 2>&1
      \builtin printf '%s\n' "$__hermes_sudo_pw"; } > "$__hermes_sudo_dir/p" || \builtin break
  done; } 8<&- &
    __hermes_sudo_w=$!
    \builtin unset __hermes_sudo_pw
    __hermes_sudo_t=@TIMEOUT@; __hermes_sudo_g=0
    while \builtin :; do
      SECONDS=0; \builtin read -r -t 2 __hermes_sudo_x <&8; __hermes_sudo_r=$?
      if \builtin test "$__hermes_sudo_r" -le 128 && \builtin test "$SECONDS" -lt 1; then \builtin break; fi
      if \builtin kill -0 $$ 2>/dev/null; then \builtin continue; fi
      if \builtin test @BG@ -eq 0; then \builtin break; fi
      __hermes_sudo_g=$((__hermes_sudo_g + 2))
      if \builtin test "$__hermes_sudo_g" -ge "$__hermes_sudo_t"; then \builtin break; fi
    done
\builtin kill "$__hermes_sudo_w" 2>/dev/null
\exec 7<>"$__hermes_sudo_dir/p" 2>/dev/null
\command rm -rf "$__hermes_sudo_dir"
\exec 7>&-
  ) & )
else
  \builtin test -z "$__hermes_sudo_dir" || \command rm -rf -- "$__hermes_sudo_dir" 2>/dev/null
  __hermes_sudo_dir=
fi
\builtin unset __hermes_sudo_pw
"#;

/// Shell text that serves the password read from stdin to *count* askpass helper calls.
/// Stdin carries *count* password lines; `timeout_token` is a literal number or
/// [`SUDO_ASKPASS_TIMEOUT_TOKEN`] for [`fill_timeout_token`] to replace later.
pub fn build_prologue(
    count: usize,
    timeout_token: &str,
    background: bool,
    sudo_words: &[String],
) -> String {
    let checks: String = sudo_words
        .iter()
        .map(|word| {
            format!("  ( SUDO_ASKPASS=/bin/false {word} -A -V ) </dev/null >/dev/null 2>&1 &&\n")
        })
        .collect();
    PROLOGUE_TEMPLATE
        .replace("@SUDO_CHECKS@", &checks)
        .replace("@COUNT@", &count.to_string())
        .replace("@TIMEOUT@", timeout_token)
        .replace("@BG@", if background { "1" } else { "0" })
}

/// Replace the prologue's timeout token with `timeout + 30` (fallback 120 for
/// non-numeric timeouts). Only commands starting with the prologue head are touched.
pub fn fill_timeout_token(command: &str, timeout: Option<u64>) -> String {
    if !command.starts_with(PROLOGUE_HEAD) {
        return command.to_owned();
    }
    let seconds = timeout.unwrap_or(FALLBACK_TIMEOUT_S);
    command.replacen(
        SUDO_ASKPASS_TIMEOUT_TOKEN,
        &(seconds + TIMEOUT_SLACK_S).to_string(),
        1,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Ws,
    Comment,
    Op,
    Word,
}

#[derive(Clone, Copy, Debug)]
struct Event {
    kind: Kind,
    start: usize,
    end: usize,
    at_command_start: bool,
}

fn looks_like_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    if token.starts_with('=') {
        return false;
    }
    let mut chars = name.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn read_shell_token(command: &str, start: usize) -> usize {
    let bytes = command.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' => {
                index += 1;
                while index < bytes.len() && bytes[index] != b'\'' {
                    index += 1;
                }
                if index < bytes.len() {
                    index += 1;
                }
            }
            b'"' => {
                index += 1;
                while index < bytes.len() {
                    if bytes[index] == b'\\' && index + 1 < bytes.len() {
                        index += 2;
                    } else if bytes[index] == b'"' {
                        index += 1;
                        break;
                    } else {
                        index += 1;
                    }
                }
            }
            b'\\' => {
                index += if index + 1 < bytes.len() { 2 } else { 1 };
            }
            byte if byte.is_ascii_whitespace() || b";|&()".contains(&byte) => break,
            _ => index += 1,
        }
    }
    index
}

fn scan_shell(command: &str) -> Vec<Event> {
    let bytes = command.as_bytes();
    let mut events = Vec::new();
    let mut index = 0usize;
    let mut at_start = true;
    while index < bytes.len() {
        let ch = bytes[index];
        let was_start = at_start;
        if ch.is_ascii_whitespace() {
            events.push(Event {
                kind: Kind::Ws,
                start: index,
                end: index + 1,
                at_command_start: was_start,
            });
            at_start = at_start || ch == b'\n';
            index += 1;
        } else if ch == b'#' {
            let end = command[index..]
                .find('\n')
                .map(|offset| index + offset)
                .unwrap_or(bytes.len());
            events.push(Event {
                kind: Kind::Comment,
                start: index,
                end,
                at_command_start: was_start,
            });
            index = end;
        } else if command[index..].starts_with("&&")
            || command[index..].starts_with("||")
            || command[index..].starts_with(";;")
        {
            events.push(Event {
                kind: Kind::Op,
                start: index,
                end: index + 2,
                at_command_start: was_start,
            });
            at_start = true;
            index += 2;
        } else if b";|&()".contains(&ch) {
            events.push(Event {
                kind: Kind::Op,
                start: index,
                end: index + 1,
                at_command_start: was_start,
            });
            at_start = ch != b')';
            index += 1;
        } else {
            let end = read_shell_token(command, index).max(index + 1);
            let word = &command[index..end];
            let new_start = was_start && looks_like_env_assignment(word);
            events.push(Event {
                kind: Kind::Word,
                start: index,
                end,
                at_command_start: was_start,
            });
            at_start = new_start;
            index = end;
        }
    }
    events
}

/// Split one shell word (quotes/backslash) into its dequoted value; `None` on unterminated
/// quote. Mirrors Python `shlex.split` for the single-word checks used here.
fn shlex_split(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        match ch {
            '\'' => {
                in_word = true;
                index += 1;
                let mut closed = false;
                while index < chars.len() {
                    if chars[index] == '\'' {
                        closed = true;
                        index += 1;
                        break;
                    }
                    current.push(chars[index]);
                    index += 1;
                }
                if !closed {
                    return None;
                }
            }
            '"' => {
                in_word = true;
                index += 1;
                let mut closed = false;
                while index < chars.len() {
                    if chars[index] == '\\' && index + 1 < chars.len() {
                        current.push(chars[index + 1]);
                        index += 2;
                    } else if chars[index] == '"' {
                        closed = true;
                        index += 1;
                        break;
                    } else {
                        current.push(chars[index]);
                        index += 1;
                    }
                }
                if !closed {
                    return None;
                }
            }
            '\\' => {
                in_word = true;
                if index + 1 < chars.len() {
                    current.push(chars[index + 1]);
                    index += 2;
                } else {
                    current.push('\\');
                    index += 1;
                }
            }
            ch if ch.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
                index += 1;
            }
            _ => {
                in_word = true;
                current.push(ch);
                index += 1;
            }
        }
    }
    if in_word {
        words.push(current);
    }
    Some(words)
}

const ENV_VALUE_OPTIONS: [&str; 6] = ["-u", "--unset", "-C", "--chdir", "-a", "--argv0"];
const ENV_FLAG_OPTIONS: [&str; 6] = [
    "-i",
    "--ignore-environment",
    "-0",
    "--null",
    "-v",
    "--debug",
];

/// Rewrite literal `sudo` executable words, preserving spelling and arguments. Follow ordinary
/// `env` options/assignments, not shell payloads or env split strings. Each counted sudo gets
/// ` -S -p ''` appended (stdin form), or with `askpass=true` the `SUDO_ASKPASS` prefix/suffix
/// around the word. Returns `(rewritten, count)`.
pub fn rewrite_real_sudo_invocations(command: &str, askpass: bool) -> (String, usize) {
    let events = scan_shell(command);
    let mut out = String::with_capacity(command.len());
    let mut sudo_count = 0usize;
    let mut in_env = false;
    let mut env_operand = false;
    let mut env_options = false;
    for event in events {
        let text = &command[event.start..event.end];
        if event.kind == Kind::Op || (event.kind == Kind::Ws && text == "\n") {
            in_env = false;
            env_operand = false;
            env_options = false;
        }
        if event.kind != Kind::Word || !(event.at_command_start || in_env) {
            out.push_str(text);
            continue;
        }
        let Some(words) = shlex_split(text) else {
            in_env = false;
            out.push_str(text);
            continue;
        };
        if words.len() != 1 || text.chars().any(|ch| "$`*?[]~<>{}".contains(ch)) {
            in_env = false;
            out.push_str(text);
            continue;
        }
        let word = &words[0];
        if in_env {
            if env_operand {
                env_operand = false;
                out.push_str(text);
                continue;
            }
            if env_options && (word == "-" || word == "--") {
                env_options = false;
                out.push_str(text);
                continue;
            }
            if env_options && ENV_VALUE_OPTIONS.contains(&word.as_str()) {
                env_operand = true;
                out.push_str(text);
                continue;
            }
            if env_options
                && (ENV_FLAG_OPTIONS.contains(&word.as_str())
                    || ENV_VALUE_OPTIONS
                        .iter()
                        .any(|opt| opt.starts_with("--") && word.starts_with(&format!("{opt}=")))
                    || ["-u", "-C", "-a"]
                        .iter()
                        .any(|opt| word.starts_with(opt) && word.len() > 2))
            {
                out.push_str(text);
                continue;
            }
            if env_options && word.starts_with('-') {
                in_env = false;
                out.push_str(text);
                continue;
            }
            if looks_like_env_assignment(word) {
                env_options = false;
                out.push_str(text);
                continue;
            }
        } else if looks_like_env_assignment(text) {
            out.push_str(text);
            continue;
        }
        let executable = word.rsplit('/').next().unwrap_or(word);
        in_env = executable == "env";
        env_options = in_env;
        if executable == "sudo" {
            if askpass {
                out.push_str(SUDO_ASKPASS_PREFIX);
                out.push_str(text);
                out.push_str(SUDO_ASKPASS_SUFFIX);
            } else {
                out.push_str(text);
                out.push_str(" -S -p ''");
            }
            sudo_count += 1;
        } else {
            out.push_str(text);
        }
    }
    (out, sudo_count)
}

pub fn count_real_sudo_invocations(command: &str) -> usize {
    rewrite_real_sudo_invocations(command, false).1
}

const VALUE_SHORT_OPTIONS: &str = "ugpCDrtUTRhc";
const VALUE_LONG_OPTIONS: [&str; 11] = [
    "--user",
    "--group",
    "--prompt",
    "--close-from",
    "--chdir",
    "--chroot",
    "--role",
    "--type",
    "--other-user",
    "--command-timeout",
    "--host",
];
const VALUE_LONG_OPTION_LOGIN_CLASS: &str = "--login-class";

fn looks_like_redirection(raw: &str) -> bool {
    let trimmed = raw.trim_start_matches(|ch: char| ch.is_ascii_digit());
    trimmed.starts_with('<') || trimmed.starts_with('>') || trimmed.starts_with("&>")
}

fn bare_redirection(raw: &str) -> bool {
    let trimmed = raw.trim_start_matches(|ch: char| ch.is_ascii_digit());
    matches!(
        trimmed,
        "<<<" | "<<-" | "<<" | "<>" | ">>" | ">|" | "<" | ">"
    )
}

fn option_words_carry_own_input(words: &[String]) -> bool {
    let mut skip_value = false;
    for raw in words {
        if skip_value {
            skip_value = false;
            continue;
        }
        if looks_like_redirection(raw) {
            skip_value = bare_redirection(raw);
            continue;
        }
        if raw.contains('$') || raw.contains('`') {
            return true;
        }
        let parsed = match shlex_split(raw) {
            Some(parsed) if parsed.len() == 1 => parsed,
            _ => return true,
        };
        let word = &parsed[0];
        if word == "--stdin" || word == "--askpass" {
            return true;
        }
        if word == "--" || !word.starts_with('-') || word == "-" {
            return false;
        }
        if word.starts_with("--") {
            skip_value = VALUE_LONG_OPTIONS.contains(&word.as_str())
                || word == VALUE_LONG_OPTION_LOGIN_CLASS;
            continue;
        }
        for (index, ch) in word[1..].chars().enumerate() {
            let position = index + 1;
            if ch == 'S' || ch == 'A' {
                return true;
            }
            if VALUE_SHORT_OPTIONS.contains(ch) {
                skip_value = position == word.len() - 1;
                break;
            }
        }
    }
    false
}

fn counted_sudo_words(command: &str) -> (usize, Vec<Vec<String>>) {
    let (marked, count) = rewrite_real_sudo_invocations(command, true);
    if count == 0 {
        return (0, Vec::new());
    }
    let mut lists = Vec::new();
    for chunk in marked.split(SUDO_ASKPASS_PREFIX).skip(1) {
        let events = scan_shell(chunk);
        let mut words = Vec::new();
        for event in events {
            let text = &chunk[event.start..event.end];
            if event.kind == Kind::Op
                && text == "&"
                && (chunk.as_bytes().get(event.start.wrapping_sub(1)) == Some(&b'<')
                    || chunk.as_bytes().get(event.start.wrapping_sub(1)) == Some(&b'>')
                    || chunk.as_bytes().get(event.end) == Some(&b'>'))
            {
                continue;
            }
            if matches!(event.kind, Kind::Op | Kind::Comment)
                || (event.kind == Kind::Ws && text == "\n")
            {
                break;
            }
            if event.kind == Kind::Word {
                words.push(text.to_owned());
            }
        }
        lists.push(words);
    }
    (count, lists)
}

/// True when any counted sudo already carries its own stdin or askpass option (single-letter
/// clusters count: `-nS`; values of value-taking options are skipped: `-u S`, `-pS`).
pub fn has_own_stdin_or_askpass(command: &str) -> bool {
    if command.is_empty() {
        return false;
    }
    let (count, lists) = counted_sudo_words(command);
    if count == 0 {
        return false;
    }
    lists.iter().any(|words| {
        // words[0] is the sudo word, words[1] the added option word.
        if words.len() <= 2 {
            false
        } else {
            option_words_carry_own_input(&words[2..])
        }
    })
}

/// Distinct sudo command words of the counted invocations as written, for the `-A -V` check.
/// `None` when words cannot be collected or a word holds `$`/backquote expansion.
pub fn sudo_command_words(command: &str) -> Option<Vec<String>> {
    if command.is_empty() {
        return None;
    }
    let (count, lists) = counted_sudo_words(command);
    if count == 0 || lists.len() != count || lists.iter().any(Vec::is_empty) {
        return None;
    }
    let mut words: Vec<String> = Vec::new();
    for list in &lists {
        let word = &list[0];
        if word.contains('$') || word.contains('`') {
            return None;
        }
        if !words.contains(word) {
            words.push(word.clone());
        }
    }
    Some(words)
}

/// True when a counted sudo may still ask after the command's shell has exited (backgrounded
/// sudo or one inside a group/subshell/function with a later `&`; `case`/`coproc` conservatively
/// count too).
pub fn has_background_sudo(command: &str) -> bool {
    if command.is_empty() {
        return false;
    }
    let (marked, count) = rewrite_real_sudo_invocations(command, true);
    if count == 0 {
        return false;
    }
    let events = scan_shell(&marked);
    if events.iter().any(|event| {
        event.kind == Kind::Word && matches!(&marked[event.start..event.end], "case" | "coproc")
    }) {
        return true;
    }
    let prefix_word = SUDO_ASKPASS_PREFIX.trim();
    let mut depth = 0i32;
    let mut in_list = false;
    let mut in_group = false;
    for event in &events {
        let text = &marked[event.start..event.end];
        if event.kind == Kind::Op {
            if text == "(" {
                depth += 1;
            } else if text == ")" {
                depth = (depth - 1).max(0);
            } else if text == "&" {
                let before = marked.as_bytes().get(event.start.wrapping_sub(1)).copied();
                let after = marked.as_bytes().get(event.end).copied();
                if before == Some(b'<') || before == Some(b'>') || after == Some(b'>') {
                    continue;
                }
                if in_list || in_group {
                    return true;
                }
            } else if (text == ";" || text == ";;") && depth == 0 {
                in_list = false;
            }
        } else if event.kind == Kind::Ws && text == "\n" && depth == 0 {
            in_list = false;
        } else if event.kind == Kind::Word {
            if text == "{" {
                depth += 1;
            } else if text == "}" {
                depth = (depth - 1).max(0);
            } else if text == prefix_word {
                in_list = true;
                in_group = in_group || depth > 0;
            }
        }
    }
    false
}

/// Transform a command for a configured sudo password: `(command, password_lines)`. The stdin
/// form appends `-S -p ''` to each counted sudo and needs one password line per sudo; the
/// askpass form prepends [`build_prologue`] and uses the askpass prefix/suffix when no counted
/// sudo carries its own stdin/askpass option and all sudo command words are collectable.
pub fn transform_sudo_command(
    command: &str,
    password: &str,
    askpass_supported: bool,
) -> (String, Option<String>) {
    let (rewritten, count) = rewrite_real_sudo_invocations(command, false);
    if count == 0 {
        return (command.to_owned(), None);
    }
    let password_lines = format!("{password}\n").repeat(count);
    if askpass_supported
        && !has_own_stdin_or_askpass(command)
        && let Some(words) = sudo_command_words(command)
    {
        let askpass_command = rewrite_real_sudo_invocations(command, true).0;
        let prologue = build_prologue(
            count,
            SUDO_ASKPASS_TIMEOUT_TOKEN,
            has_background_sudo(command),
            &words,
        );
        return (format!("{prologue}{askpass_command}"), Some(password_lines));
    }
    (rewritten, Some(password_lines))
}

/// Exit 0 only when sudo accepts `-A` (`-V` authenticates nothing) and a 0700 helper in a
/// `mktemp -d` under `${TMPDIR:-/tmp}` runs next to a FIFO the shell can open read+write.
pub const CAPABILITY_PROBE: &str = r#"SUDO_ASKPASS=/bin/false sudo -A -V >/dev/null 2>&1 || exit 1
for t in /bin/cat /bin/rm /bin/sleep; do [ -x "$t" ] || exit 1; done
d=$(umask 077 && mktemp -d "${TMPDIR:-/tmp}/hermes-sudo.XXXXXXXXXX" 2>/dev/null) || exit 1
case $d in *[\"\\\$\`]*) rm -rf -- "$d"; exit 1 ;; esac
r=1
if mkfifo "$d/l" 2>/dev/null && printf '#!/bin/sh\nexec /bin/cat -- /dev/null\n' > "$d/a" && chmod 700 "$d/a"; then
  ( exec 3<>"$d/l" ) 2>/dev/null && "$d/a" </dev/null >/dev/null 2>&1 && r=0
fi
rm -rf -- "$d"
exit $r
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_real_sudo_command_words_but_not_quoted_or_payload_text() {
        let (rewritten, count) = rewrite_real_sudo_invocations("sudo apt-get update", false);
        assert_eq!(count, 1);
        assert_eq!(rewritten, "sudo -S -p '' apt-get update");
        let (rewritten, count) = rewrite_real_sudo_invocations(
            "echo 'sudo id'; env FOO=1 /usr/bin/sudo -u root id && sudo -k true",
            false,
        );
        assert_eq!(count, 2);
        assert_eq!(
            rewritten,
            "echo 'sudo id'; env FOO=1 /usr/bin/sudo -S -p '' -u root id && sudo -S -p '' -k true"
        );
        let (rewritten, count) = rewrite_real_sudo_invocations("bash -c 'sudo id'", false);
        assert_eq!(count, 0);
        assert_eq!(rewritten, "bash -c 'sudo id'");
        let (rewritten, count) = rewrite_real_sudo_invocations("sudo id", true);
        assert_eq!(count, 1);
        assert_eq!(
            rewritten,
            format!("{SUDO_ASKPASS_PREFIX}sudo{SUDO_ASKPASS_SUFFIX} id")
        );
        assert_eq!(count_real_sudo_invocations("env sudo id && echo sudo"), 1);
    }

    #[test]
    fn detects_own_stdin_or_askpass_and_collects_distinct_words() {
        assert!(!has_own_stdin_or_askpass("sudo id"));
        assert!(has_own_stdin_or_askpass("sudo -S id"));
        assert!(has_own_stdin_or_askpass("sudo -nS id"));
        assert!(has_own_stdin_or_askpass("sudo --stdin id"));
        assert!(has_own_stdin_or_askpass("sudo --user=root -A id"));
        assert!(!has_own_stdin_or_askpass("sudo -u root id"));
        assert!(!has_own_stdin_or_askpass("sudo -u S id"));
        assert!(!has_own_stdin_or_askpass("sudo -pS id"));
        assert!(has_own_stdin_or_askpass("sudo -p 'pw:' -S id"));
        assert!(has_own_stdin_or_askpass("sudo -p 'pw:' --stdin id"));
        assert_eq!(
            sudo_command_words("sudo id && /usr/bin/sudo ls && sudo id").unwrap(),
            vec!["sudo".to_owned(), "/usr/bin/sudo".to_owned()]
        );
        assert_eq!(
            sudo_command_words("sudo id && /usr/bin/sudo ls && sudo id").unwrap(),
            vec!["sudo".to_owned(), "/usr/bin/sudo".to_owned()]
        );
        assert!(sudo_command_words("env sudo id && /bin/sudo ls").is_some());
        assert!(sudo_command_words("echo none").is_none());
        // The command word itself must be literal; arguments may still contain expansions.
        assert!(sudo_command_words("sudo $CMD").is_some());
        assert!(sudo_command_words("$SUDO id").is_none());
    }

    #[test]
    fn background_sudo_detection_matches_groups_and_plain_background() {
        assert!(!has_background_sudo("sudo id"));
        assert!(has_background_sudo("sudo id &"));
        assert!(has_background_sudo("true && sudo id &"));
        assert!(has_background_sudo("(sudo id) &"));
        assert!(has_background_sudo("( sudo id ) &"));
        assert!(!has_background_sudo("sudo id 2>&1"));
        assert!(has_background_sudo("sudo true; case x in x) id;; esac"));
        assert!(!has_background_sudo("case x in x) echo sudo;; esac"));
        assert!(!has_background_sudo("echo sudo &"));
    }

    #[test]
    fn prologue_embeds_checks_count_timeout_and_background_flag() {
        let words = vec!["sudo".to_owned(), "/usr/bin/sudo".to_owned()];
        let prologue = build_prologue(2, SUDO_ASKPASS_TIMEOUT_TOKEN, true, &words);
        assert!(prologue.starts_with(PROLOGUE_HEAD));
        assert!(prologue.contains("( SUDO_ASKPASS=/bin/false sudo -A -V )"));
        assert!(prologue.contains("( SUDO_ASKPASS=/bin/false /usr/bin/sudo -A -V )"));
        assert!(prologue.contains("__hermes_sudo_n=2"));
        assert!(prologue.contains("__hermes_sudo_t=__HERMES_SUDO_ASKPASS_T__"));
        assert!(prologue.contains("__hermes_sudo_g=0"));
        assert!(prologue.contains("if \\builtin test 1 -eq 0"));
        let foreground = build_prologue(1, "45", false, &["sudo".to_owned()]);
        assert!(foreground.contains("if \\builtin test 0 -eq 0"));
        let filled = fill_timeout_token(&format!("{prologue}sudo id"), Some(60));
        assert!(!filled.contains(SUDO_ASKPASS_TIMEOUT_TOKEN));
        assert!(filled.contains("__hermes_sudo_t=90"));
        let fallback = fill_timeout_token(&format!("{prologue}sudo id"), None);
        assert!(fallback.contains("__hermes_sudo_t=150"));
        let untouched = fill_timeout_token("echo hi", Some(10));
        assert_eq!(untouched, "echo hi");
    }

    #[test]
    fn transform_switches_between_stdin_and_askpass_forms() {
        let (command, stdin) = transform_sudo_command("sudo id && sudo ls", "hunter2", false);
        assert_eq!(command, "sudo -S -p '' id && sudo -S -p '' ls");
        assert_eq!(stdin.as_deref(), Some("hunter2\nhunter2\n"));
        assert!(!command.contains("hunter2"));

        let (command, stdin) = transform_sudo_command("sudo id", "hunter2", true);
        assert!(command.contains(SUDO_ASKPASS_PREFIX));
        assert!(command.contains("__hermes_sudo_o=(-A)"));
        assert_eq!(stdin.as_deref(), Some("hunter2\n"));
        assert!(!command.contains("hunter2"));

        // A command that already carries -S keeps the stdin form even when askpass is available.
        let (command, stdin) = transform_sudo_command("sudo -S id", "pw", true);
        assert_eq!(command, "sudo -S -p '' -S id");
        assert_eq!(stdin.as_deref(), Some("pw\n"));
        // No sudo: untouched, no stdin.
        let (command, stdin) = transform_sudo_command("echo hi", "pw", true);
        assert_eq!(command, "echo hi");
        assert!(stdin.is_none());
        assert!(CAPABILITY_PROBE.contains("SUDO_ASKPASS=/bin/false sudo -A -V"));
        assert!(CAPABILITY_PROBE.contains("mkfifo"));
    }
}

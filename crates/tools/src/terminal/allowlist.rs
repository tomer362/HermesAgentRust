//! Command-text matching of permanent rules, ported from upstream `approval/floors.py`
//! (`_matching_permanent_allowlist_entry`, `_has_allowlist_shell_operator`,
//! `_evaluates_quoted_subscript`) and `approval/detection/ansi_c.py`.

use std::sync::LazyLock;

use regex::Regex;

// ---- ANSI-C quoting ----

fn skip_continuations(chars: &[char], mut index: usize) -> usize {
    while chars.get(index) == Some(&'\\') && chars.get(index + 1) == Some(&'\n') {
        index += 2;
    }
    index
}

fn is_comment_start(chars: &[char], index: usize) -> bool {
    if chars[index] != '#' || index == 0 {
        return chars[index] == '#';
    }
    let previous = chars[index - 1];
    if !(previous.is_whitespace() || ";&|()<>".contains(previous)) {
        return false;
    }
    let mut back = index - 1;
    let mut slashes = 0;
    while back > 0 && chars[back - 1] == '\\' {
        slashes += 1;
        back -= 1;
    }
    slashes % 2 == 0
}

/// Offset just past the closing quote of the `$'...'` whose `$` is at `start`.
fn ansi_c_span_end(chars: &[char], start: usize) -> Option<usize> {
    let mut index = start + 2;
    while index < chars.len() {
        match chars[index] {
            '\\' => {
                chars.get(index + 1)?;
                index += 2;
            }
            '\'' => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

fn hex_run(chars: &[char], from: usize, max: usize) -> (u32, usize) {
    let mut value = 0u32;
    let mut count = 0;
    while count < max {
        match chars.get(from + count).and_then(|c| c.to_digit(16)) {
            Some(digit) => value = value.saturating_mul(16).saturating_add(digit),
            None => break,
        }
        count += 1;
    }
    (value, count)
}

fn decode_escapes(body: &str) -> String {
    let chars: Vec<char> = body.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '\\' || index + 1 >= chars.len() {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        let kind = chars[index + 1];
        let raw: String = chars[index..index + 2].iter().collect();
        let (decoded, used) = match kind {
            'x' | 'u' | 'U' => {
                let max = match kind {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let (code, count) = hex_run(&chars, index + 2, max);
                if count == 0 {
                    (raw, 2)
                } else {
                    let text = char::from_u32(code)
                        .map(String::from)
                        .unwrap_or_else(|| chars[index..index + 2 + count].iter().collect());
                    (text, 2 + count)
                }
            }
            '0'..='7' => {
                let mut value = 0u32;
                let mut count = 0;
                while count < 3 {
                    match chars.get(index + 1 + count).and_then(|c| c.to_digit(8)) {
                        Some(digit) => value = value * 8 + digit,
                        None => break,
                    }
                    count += 1;
                }
                (char::from((value & 0xFF) as u8).to_string(), 1 + count)
            }
            'c' if index + 2 < chars.len() => {
                let control = (chars[index + 2] as u32) & 0x1F;
                (
                    char::from_u32(control)
                        .map(String::from)
                        .unwrap_or_default(),
                    3,
                )
            }
            other => {
                let named = match other {
                    'a' => Some('\u{7}'),
                    'b' => Some('\u{8}'),
                    'e' | 'E' => Some('\u{1b}'),
                    'f' => Some('\u{c}'),
                    'n' => Some('\n'),
                    'r' => Some('\r'),
                    't' => Some('\t'),
                    'v' => Some('\u{b}'),
                    '\\' | '\'' | '"' | '?' => Some(other),
                    _ => None,
                };
                (named.map_or(raw, String::from), 2)
            }
        };
        out.push_str(&decoded);
        index += used;
    }
    out
}

fn single_quoted(body: &str) -> String {
    let decoded = decode_escapes(body);
    let literal = decoded.split('\0').next().unwrap_or_default();
    format!("'{}'", literal.replace('\'', "'\"'\"'"))
}

/// Rewrite each shell-recognized `$'...'` span as the single-quoted literal the shell produces.
pub fn expand_ansi_c_quotes(command: &str) -> String {
    if !command.contains('$') {
        return command.to_owned();
    }
    let chars: Vec<char> = command.chars().collect();
    let mut out = String::new();
    // Contexts: 'u' unquoted, '"' double quotes, '(' a `$(` inside double quotes, '`' a backtick.
    let mut stack: Vec<(char, usize)> = vec![('u', 0)];
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        let context = stack.len() - 1;
        if ch == '\\' && chars.get(index + 1) == Some(&'\n') {
            index += 2;
            continue;
        }
        if ch == '\\' {
            out.extend(chars[index..(index + 2).min(chars.len())].iter());
            index += 2;
            continue;
        }
        let after = if ch == '$' {
            skip_continuations(&chars, index + 1)
        } else {
            index + 1
        };
        let following = chars.get(after).copied();
        if ch == '$' && following == Some('$') {
            out.push_str("$$");
            index = after + 1;
            continue;
        }
        if stack[context].0 == '"' {
            if ch == '"' {
                stack.pop();
            } else if (ch == '$' && following == Some('(')) || ch == '`' {
                stack.push((if ch == '$' { '(' } else { '`' }, 0));
                out.push_str(if ch == '$' { "$(" } else { "`" });
                index = if ch == '$' { after + 1 } else { index + 1 };
                continue;
            }
            out.push(ch);
            index += 1;
            continue;
        }
        if ch == '$'
            && following == Some('\'')
            && let Some(end) = ansi_c_span_end(&chars, after - 1)
        {
            let body: String = chars[after + 1..end - 1].iter().collect();
            out.push_str(&single_quoted(&body));
            index = end;
            continue;
        }
        if ch == '$' && following == Some('"') {
            index = after;
            continue;
        }
        if ch == '\'' {
            let end = chars[index + 1..]
                .iter()
                .position(|c| *c == '\'')
                .map_or(chars.len(), |offset| index + 1 + offset + 1);
            out.extend(chars[index..end].iter());
            index = end;
            continue;
        }
        if ch == '#' && is_comment_start(&chars, index) {
            let end = chars[index..]
                .iter()
                .position(|c| *c == '\n')
                .map_or(chars.len(), |offset| index + offset);
            out.extend(chars[index..end].iter());
            index = end;
            continue;
        }
        if ch == '"' {
            stack.push(('"', 0));
        } else if stack[context].0 == '`' && ch == '`' {
            stack.pop();
        } else if stack[context].0 == '(' && ch == '(' {
            stack[context].1 += 1;
        } else if stack[context].0 == '(' && ch == ')' {
            if stack[context].1 > 0 {
                stack[context].1 -= 1;
            } else {
                stack.pop();
            }
        }
        out.push(ch);
        index += 1;
    }
    out
}

// ---- fnmatch and shlex ----

/// Python's `fnmatch.fnmatchcase(text, pattern)`.
pub fn fnmatch(pattern: &str, text: &str) -> bool {
    let mut regex = String::from("(?s)^");
    let chars: Vec<char> = pattern.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '*' => regex.push_str(".*"),
            '?' => regex.push('.'),
            '[' => {
                let mut end = index + 1;
                if chars.get(end) == Some(&'!') {
                    end += 1;
                }
                if chars.get(end) == Some(&']') {
                    end += 1;
                }
                while end < chars.len() && chars[end] != ']' {
                    end += 1;
                }
                if end >= chars.len() {
                    regex.push_str(r"\[");
                } else {
                    let mut body: String = chars[index + 1..end].iter().collect();
                    body = body
                        .replace('\\', r"\\")
                        .replace('[', r"\[")
                        .replace("&&", r"\&\&")
                        .replace("~~", r"\~\~")
                        .replace("||", r"\|\|");
                    if let Some(rest) = body.strip_prefix('!') {
                        body = format!("^{rest}");
                    } else if body.starts_with('^') {
                        body = format!(r"\{body}");
                    }
                    regex.push_str(&format!("[{body}]"));
                    index = end;
                }
            }
            other => regex.push_str(&regex::escape(&other.to_string())),
        }
        index += 1;
    }
    regex.push('$');
    Regex::new(&regex).is_ok_and(|compiled| compiled.is_match(text))
}

/// Python `shlex.split(..., posix=True)`; `None` where shlex raises `ValueError`.
pub fn shlex_split(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some('"') if ch == '\\' => {
                let next = chars.next()?;
                if next != '"' && next != '\\' {
                    current.push('\\');
                }
                current.push(next);
            }
            Some(_) => current.push(ch),
            None if ch == '\\' => {
                current.push(chars.next()?);
                started = true;
            }
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                started = true;
            }
            None if ch.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            None => {
                current.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        out.push(current);
    }
    Some(out)
}

// ---- Allowlist command matching ----

/// `_evaluates_quoted_subscript`: builtins that evaluate an operand as an array subscript.
fn evaluates_quoted_subscript(command: &str) -> bool {
    static ASSIGNMENT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").expect("assignment pattern"));
    static SUBSCRIPT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*\[.*\]\+?=").expect("subscript assignment pattern")
    });
    let Some(mut words) = shlex_split(&command.replace("\\\n", "")) else {
        return true;
    };
    while let Some(word) = words.first().cloned() {
        if SUBSCRIPT.is_match(&word) {
            return true;
        }
        if matches!(word.as_str(), "builtin" | "command" | "time" | "!") {
            words.remove(0);
            if matches!(word.as_str(), "builtin" | "command" | "time") {
                while words.first().is_some_and(|next| next.starts_with('-')) {
                    words.remove(0);
                }
            }
        } else if ASSIGNMENT.is_match(&word) {
            words.remove(0);
        } else {
            break;
        }
    }
    let Some(first) = words.first() else {
        return false;
    };
    let required = match first.as_str() {
        "test" | "[" | "printf" => Some("-v"),
        "[[" | "unset" | "read" | "declare" | "typeset" | "local" | "let" => None,
        _ => return false,
    };
    required.is_none_or(|required| {
        words[1..]
            .iter()
            .any(|word| word.starts_with(required) || fnmatch(word, required))
    })
}

/// `_has_allowlist_shell_operator`: true when a command is too compound for the allowlist
/// shortcut. Quote-aware; see upstream for the reasoning behind each disqualifier.
pub fn has_shell_operator(command: &str) -> bool {
    static REINTERPRETED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[ \t])(?:-[^-\s]*[ce]|--(?:command|eval))(?:[= \t]|$)")
            .expect("reinterpreted argument pattern")
    });
    let control = |c: char| "\n\r;&|<>`$()".contains(c);
    let command = expand_ansi_c_quotes(command);
    let chars: Vec<char> = command.chars().collect();
    let mut quote: Option<char> = None;
    let mut reinterpretable = false;
    let mut param_expansion = false;
    let subscript_mode = evaluates_quoted_subscript(&command);
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\\' && quote != Some('\'') {
            if chars.get(index + 1).is_some_and(|next| control(*next)) {
                reinterpretable = true;
            }
            index += 2;
            continue;
        }
        if let Some(open) = quote {
            if ch == open {
                quote = None;
            } else if open == '"' && (ch == '`' || ch == '$') {
                return true;
            } else if control(ch) {
                reinterpretable = true;
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch == '$' {
            match chars.get(index + 1) {
                Some('(') => return true,
                Some('{' | '[') => param_expansion = true,
                _ => {}
            }
        } else if ch == '{' {
            param_expansion = true;
        } else if control(ch) && ch != '(' && ch != ')' {
            return true;
        }
        index += 1;
    }
    if quote.is_some() {
        return true;
    }
    if (subscript_mode || param_expansion) && reinterpretable {
        return true;
    }
    reinterpretable && REINTERPRETED.is_match(&command)
}

/// The permanent rule matching this exact command text or, for entries holding `*?[`, as a
/// glob (`_matching_permanent_allowlist_entry`). Compound commands never match.
pub fn allowlist_entry<'a>(command: &str, rules: &'a [String]) -> Option<&'a str> {
    let command = command.trim();
    if command.is_empty() || has_shell_operator(command) {
        return None;
    }
    rules.iter().map(|rule| rule.trim()).find(|pattern| {
        !pattern.is_empty()
            && (command == *pattern
                || (pattern.contains(['*', '?', '[']) && fnmatch(pattern, command)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| (*entry).to_owned()).collect()
    }

    #[test]
    fn exact_text_and_globs_match_simple_commands_only() {
        let entries = rules(&["git status", "podman *"]);
        assert_eq!(allowlist_entry("git status", &entries), Some("git status"));
        assert_eq!(allowlist_entry("podman ps", &entries), Some("podman *"));
        assert_eq!(allowlist_entry("git log", &entries), None);
        for command in [
            "podman ps; rm -rf /",
            "podman $(id)",
            "podman ps | sh",
            "podman \"$HOME\"",
            "podman ps > /etc/x",
            "podman ps\nid",
        ] {
            assert_eq!(allowlist_entry(command, &entries), None, "{command}");
        }
    }

    #[test]
    fn quoted_operators_are_literal_unless_reinterpreted() {
        let entries = rules(&["cargo *", "bash *"]);
        assert!(allowlist_entry("cargo bench -- '^a(b|c)$'", &entries).is_some());
        assert!(allowlist_entry("bash -c 'id; id'", &entries).is_none());
        assert!(allowlist_entry("cargo test 'unterminated", &entries).is_none());
        assert!(allowlist_entry("cargo ${X}", &entries).is_some());
        let entries = rules(&["test *"]);
        assert!(allowlist_entry("test -v 'a[$(id)]'", &entries).is_none());
        assert!(allowlist_entry("test -f 'a[$(id)]'", &entries).is_some());
    }

    #[test]
    fn ansi_c_quotes_are_decoded() {
        assert_eq!(expand_ansi_c_quotes(r"echo $'\x72\x6d'"), "echo 'rm'");
        assert_eq!(expand_ansi_c_quotes(r#"echo "$'x'""#), r#"echo "$'x'""#);
        assert_eq!(expand_ansi_c_quotes("plain"), "plain");
    }
}

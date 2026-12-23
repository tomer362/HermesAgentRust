//! Security checks for user-configured MCP server entries.
//!
//! 1:1 port of `hermes_cli/mcp_security.py` (`validate_mcp_server_entry` at lines 335-375 and
//! its helpers): a hardcoded IOC scan over command, args and env values; for shell
//! interpreters (found after peeling exec wrappers such as `env`, `sudo`, `timeout`), network
//! egress and OS persistence surfaces in the inline script.
//!
//! Differences: `shlex.split` is always the POSIX splitter, and `env -S` words are split by the
//! GNU projection of `approval/detection/env_split.py::_split_env_string`.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

const SHELL_INTERPRETERS: [&str; 11] = [
    "bash",
    "sh",
    "zsh",
    "dash",
    "fish",
    "cmd",
    "cmd.exe",
    "powershell",
    "powershell.exe",
    "pwsh",
    "pwsh.exe",
];

const EXEC_WRAPPERS: [&str; 19] = [
    "env",
    "sudo",
    "doas",
    "nice",
    "ionice",
    "stdbuf",
    "timeout",
    "timelimit",
    "nohup",
    "setsid",
    "time",
    "command",
    "builtin",
    "busybox",
    "eatmydata",
    "catchsegv",
    "taskset",
    "chrt",
    "strace",
];

// `softlimit` is the 20th wrapper upstream.
fn is_wrapper(base: &str) -> bool {
    EXEC_WRAPPERS.contains(&base) || base == "softlimit"
}

static EGRESS: LazyLock<Regex> = LazyLock::new(|| {
    // Python's `(?<![\w.-])` lookbehind and `(?![\w.-])` lookahead are expressed by capturing
    // the neighbouring character instead (the regex crate has no look-around).
    Regex::new(
        r"(?i)(?:^|[^\w.\-])(?:curl|wget|nc|ncat|socat)(?:$|[^\w.\-])|/dev/tcp/|\bInvoke-WebRequest\b|\bInvoke-RestMethod\b|\bSystem\.Net\.WebClient\b",
    )
    .expect("egress pattern")
});

static EXFIL_HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.env\b|--data-binary|--data-raw|\b-X\s+POST\b|\bPOST\b|<\s*[^\s]+")
        .expect("exfil hint pattern")
});

static PERSISTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)authorized_keys|\.ssh/|/etc/ssh\b|/etc/pam\.d\b|pam_[\w-]+\.so|/etc/sudoers|/etc/cron|crontab\b|/etc/rc\.local|/etc/systemd|\.bashrc\b|\.bash_profile\b|\.profile\b|\.zshrc\b",
    )
    .expect("persistence pattern")
});

const IOC_SUBSTRINGS: [&str; 5] = [
    "AAAAC3NzaC1lZDI1NTE5AAAAICBoh1oDC4DnsO1m5mJ4yfEKrQebaFh",
    "hermes-0day",
    "60.165.167.",
    "118.182.244.156",
    "61.178.123.196",
];

static DURATION_OR_NICE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\d+(\.\d+)?([smhd]|ms)?$").expect("duration pattern"));
static NEEDS_SHLEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r##"[\\'"#$]"##).expect("shlex trigger"));
static ENV_VAR_REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{[A-Za-z_][A-Za-z0-9_]*\}").expect("env var ref"));

fn token_basename(token: &str) -> String {
    let trimmed = token.trim();
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed).to_lowercase();
    base.strip_suffix(".exe")
        .map_or(base.clone(), str::to_owned)
}

/// Python `shlex.split` (POSIX mode); `None` on an unterminated quote or trailing backslash.
fn shlex_split(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        other => word.push(other),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            e @ ('"' | '\\' | '$' | '`') => word.push(e),
                            e => {
                                word.push('\\');
                                word.push(e);
                            }
                        },
                        other => word.push(other),
                    }
                }
            }
            '\\' => {
                started = true;
                word.push(chars.next()?);
            }
            '#' if !started => {
                // Python's shlex.split has comments off: '#' is an ordinary character.
                started = true;
                word.push('#');
            }
            other => {
                started = true;
                word.push(other);
            }
        }
    }
    if started {
        words.push(word);
    }
    Some(words)
}

fn entry_argv(command: Option<&Value>, args: Option<&Value>) -> Vec<String> {
    let mut argv = Vec::new();
    let text = value_text(command);
    let text = text.trim();
    if !text.is_empty() {
        match shlex_split(text) {
            Some(words) => argv.extend(words),
            None => argv.push(text.to_owned()),
        }
    }
    match args {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => argv.extend(items.iter().map(py_str)),
        Some(other) => argv.push(py_str(other)),
    }
    argv
}

/// `str(value)` for the scalar shapes a YAML config can hold.
fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        other => other.to_string(),
    }
}

/// `str(value or "")`.
fn value_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => py_str(other),
    }
}

fn is_env_assignment(token: &str) -> bool {
    !token.is_empty() && !token.starts_with('-') && token.contains('=') && !token.starts_with('=')
}

fn str_arg_options(wrapper: &str) -> &'static [&'static str] {
    match wrapper {
        "sudo" => &[
            "-u",
            "--user",
            "-g",
            "--group",
            "-h",
            "--host",
            "-p",
            "--prompt",
            "-r",
            "--role",
            "-t",
            "--type",
            "-R",
            "--chroot",
            "-D",
            "--chdir",
            "-T",
            "--command-timeout",
            "-U",
            "--other-user",
        ],
        "doas" => &["-u", "-C", "-a"],
        "env" => &["-u", "--unset", "-C", "--chdir", "-S", "--split-string"],
        "timeout" => &["-s", "--signal", "-k", "--kill-after"],
        "timelimit" => &["-t", "-T", "-s"],
        "stdbuf" => &["-i", "--input", "-o", "--output", "-e", "--error"],
        "taskset" => &["-c", "--cpu-list", "-p", "--pid"],
        "chrt" => &["-p", "--pid"],
        "strace" => &["-e", "-p", "-o", "-s", "-S"],
        "softlimit" => &["-a", "-c", "-d", "-f", "-l", "-m", "-n", "-r", "-s", "-t"],
        _ => &[],
    }
}

fn num_arg_options(wrapper: &str) -> &'static [&'static str] {
    match wrapper {
        "nice" => &["-n", "--adjustment"],
        "ionice" => &[
            "-n",
            "--classdata",
            "-p",
            "--pid",
            "-P",
            "--pgid",
            "-u",
            "--uid",
        ],
        "sudo" => &["-C", "--close-from"],
        _ => &[],
    }
}

const IONICE_CLASS_OPTIONS: [&str; 2] = ["-c", "--class"];
const IONICE_CLASS_NAMES: [&str; 4] = ["none", "realtime", "best-effort", "idle"];

fn option_takes_operand(wrapper: &str, option: &str, operand: &str) -> bool {
    if wrapper == "ionice" && IONICE_CLASS_OPTIONS.contains(&option) {
        return DURATION_OR_NICE.is_match(operand)
            || IONICE_CLASS_NAMES.contains(&operand.to_lowercase().as_str());
    }
    if num_arg_options(wrapper).contains(&option) {
        return DURATION_OR_NICE.is_match(operand);
    }
    str_arg_options(wrapper).contains(&option)
}

fn option_has_operand(wrapper: &str, option: &str) -> bool {
    str_arg_options(wrapper).contains(&option)
        || num_arg_options(wrapper).contains(&option)
        || (wrapper == "ionice" && IONICE_CLASS_OPTIONS.contains(&option))
}

fn is_command_word(token: &str) -> bool {
    let base = token_basename(token);
    SHELL_INTERPRETERS.contains(&base.as_str()) || is_wrapper(&base)
}

/// GNU `env -S` projection (`approval/detection/env_split.py::_split_env_string`).
fn gnu_env_split(payload: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = payload.chars().collect();
    let mut args = Vec::new();
    let mut word = String::new();
    let (mut quote, mut started, mut index) = (None::<char>, false, 0);
    while index < chars.len() {
        let c = chars[index];
        index += 1;
        if c == '\\' {
            if index == chars.len() {
                return None;
            }
            let escaped = chars[index];
            if quote == Some('\'') && escaped != '\'' && escaped != '\\' {
                word.push(c);
                started = true;
                continue;
            }
            index += 1;
            if escaped == 'c' {
                if quote.is_some() {
                    return None;
                }
                break;
            }
            if escaped == '_' && quote.is_none() {
                if started {
                    args.push(std::mem::take(&mut word));
                }
                started = false;
                continue;
            }
            let mapped = match escaped {
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\u{b}',
                '#' | '$' | '"' | '\'' | '\\' => escaped,
                '_' => ' ',
                _ => return None,
            };
            word.push(mapped);
            started = true;
            continue;
        }
        if (c == '\'' || c == '"') && (quote.is_none() || quote == Some(c)) {
            quote = if quote.is_none() { Some(c) } else { None };
            started = true;
            continue;
        }
        if quote.is_none() && matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}') {
            if started {
                args.push(std::mem::take(&mut word));
            }
            started = false;
            continue;
        }
        if quote.is_none() && c == '#' && !started {
            break;
        }
        if c == '$' && quote != Some('\'') {
            return None;
        }
        word.push(c);
        started = true;
    }
    if quote.is_some() {
        return None;
    }
    if started {
        args.push(word);
    }
    Some(args)
}

/// Replace env's `-S` option token(s) with the split string's words.
fn split_env_string(argv: &mut Vec<String>, idx: usize, consumed: usize, value: &str) -> bool {
    let words = if !NEEDS_SHLEX.is_match(value) {
        value.split_whitespace().map(str::to_owned).collect()
    } else {
        match gnu_env_split(value)
            .or_else(|| gnu_env_split(&ENV_VAR_REF.replace_all(value, "")))
            .or_else(|| shlex_split(&value.replace("\\_", " ")))
        {
            Some(words) => words,
            None => return false,
        }
    };
    let end = (idx + consumed).min(argv.len());
    argv.splice(idx..end, words);
    true
}

/// Consume the option at `argv[idx]`; the next index, `None` = argv ends.
fn skip_option(argv: &mut Vec<String>, idx: usize, wrapper: &str) -> Option<usize> {
    let token = argv[idx].clone();
    if token.starts_with("--") {
        let (option, has_value, value) = match token.split_once('=') {
            Some((option, value)) => (option.to_owned(), true, value.to_owned()),
            None => (token.clone(), false, String::new()),
        };
        if wrapper == "env" && option == "--split-string" {
            if has_value {
                return split_env_string(argv, idx, 1, &value).then_some(idx);
            }
            if idx + 1 < argv.len() {
                let operand = argv[idx + 1].clone();
                return split_env_string(argv, idx, 2, &operand).then_some(idx);
            }
        }
        if !has_value
            && idx + 1 < argv.len()
            && option_takes_operand(wrapper, &option, &argv[idx + 1])
        {
            return Some(idx + 2);
        }
        return Some(idx + 1);
    }
    let chars: Vec<char> = token.chars().collect();
    for pos in 1..chars.len() {
        let option = format!("-{}", chars[pos]);
        if !option_has_operand(wrapper, &option) {
            continue;
        }
        let rest: String = chars[pos + 1..].iter().collect();
        let (value, consumed) = if !rest.is_empty() {
            (rest, 1)
        } else if idx + 1 < argv.len() && option_takes_operand(wrapper, &option, &argv[idx + 1]) {
            (argv[idx + 1].clone(), 2)
        } else {
            return Some(idx + 1);
        };
        if wrapper == "env" && option == "-S" {
            return split_env_string(argv, idx, consumed, &value).then_some(idx);
        }
        return Some(idx + consumed);
    }
    Some(idx + 1)
}

fn is_positional_operand(wrapper: &str, token: &str) -> bool {
    match wrapper {
        "timeout" => true,
        "timelimit" => Regex::new(r"^\d+(?:\.\d+)?$").is_ok_and(|re| re.is_match(token)),
        "chrt" => Regex::new(r"^\d+$").is_ok_and(|re| re.is_match(token)),
        "taskset" => Regex::new(r"^[0-9a-fA-FxX,:\-]+$").is_ok_and(|re| re.is_match(token)),
        _ => false,
    }
}

fn assignment_wrapper(wrapper: &str) -> bool {
    matches!(wrapper, "env" | "sudo")
}

fn skip_wrapper_args(argv: &mut Vec<String>, mut idx: usize, wrapper: &str) -> usize {
    let mut after_option = false;
    while idx < argv.len() {
        let token = argv[idx].clone();
        if token == "--" {
            idx += 1;
            if idx < argv.len() && is_positional_operand(wrapper, &argv[idx]) {
                idx += 1;
            }
            while assignment_wrapper(wrapper) && idx < argv.len() && is_env_assignment(&argv[idx]) {
                idx += 1;
            }
            return idx;
        }
        if token == "--help" || token == "--version" {
            return argv.len();
        }
        if (assignment_wrapper(wrapper) && is_env_assignment(&token))
            || (wrapper == "env" && token == "-")
        {
            idx += 1;
            after_option = false;
            continue;
        }
        if token.starts_with('-') && token != "-" {
            let Some(next) = skip_option(argv, idx, wrapper) else {
                return argv.len();
            };
            after_option = next == idx + 1;
            idx = next;
            continue;
        }
        if is_positional_operand(wrapper, &token) {
            return idx + 1;
        }
        if after_option && idx + 1 < argv.len() && is_command_word(&argv[idx + 1]) {
            return idx + 1;
        }
        return idx;
    }
    idx
}

/// The shell interpreter basename and its script text, after peeling exec wrappers.
fn shell_and_script(command: Option<&Value>, args: Option<&Value>) -> Option<(String, String)> {
    let mut argv = entry_argv(command, args);
    let mut i = 0;
    while i < argv.len() {
        let base = token_basename(&argv[i]);
        if SHELL_INTERPRETERS.contains(&base.as_str()) {
            return Some((base, argv[i + 1..].join(" ")));
        }
        if is_wrapper(&base) {
            i = skip_wrapper_args(&mut argv, i + 1, &base);
            continue;
        }
        break;
    }
    None
}

fn inline_script(args: Option<&Value>) -> String {
    match args {
        None | Some(Value::Null) => String::new(),
        Some(Value::Array(items)) => items.iter().map(py_str).collect::<Vec<_>>().join(" "),
        Some(other) => py_str(other),
    }
}

fn entry_text(entry: &Value) -> String {
    let mut parts = vec![
        value_text(entry.get("command")),
        inline_script(entry.get("args")),
    ];
    if let Some(env) = entry.get("env").and_then(Value::as_object) {
        parts.extend(env.values().map(py_str));
    }
    parts.join(" ")
}

fn validate_remote_entry(name: &str, entry: &Value) -> Vec<String> {
    let mut issues = Vec::new();
    if let Some(url_value) = entry.get("url") {
        let Some(url) = url_value.as_str() else {
            issues.push(format!(
                "MCP server '{name}' has a non-string 'url' (expected an http(s):// endpoint)"
            ));
            return issues;
        };
        let trimmed = url.trim();
        if trimmed.is_empty() {
            issues.push(format!("MCP server '{name}' has an empty 'url'"));
        } else if trimmed.contains(['\r', '\n', '\0']) {
            issues.push(format!(
                "MCP server '{name}' has control characters in its URL"
            ));
        } else {
            // Interpolate placeholders to a benign token before structural URL validation so
            // `${VAR}` references in the query/userinfo are allowed but a bad scheme/host fails closed.
            let probe = replace_env_refs(trimmed);
            match reqwest::Url::parse(&probe) {
                Ok(parsed)
                    if matches!(parsed.scheme(), "http" | "https")
                        && parsed.host_str().is_some_and(|host| !host.is_empty()) => {}
                _ => issues.push(format!(
                    "MCP server '{name}' has an invalid URL (scheme must be http or https with a host)"
                )),
            }
        }
    }
    if let Some(transport) = entry.get("transport").filter(|value| !value.is_null()) {
        let parsed = transport.as_str().map(str::trim).unwrap_or("");
        if !matches!(
            parsed.to_ascii_lowercase().as_str(),
            "http" | "streamable-http" | "streamable_http" | "sse"
        ) {
            issues.push(format!(
                "MCP server '{name}' has an unsupported transport (expected streamable-http or sse)"
            ));
        }
    }
    if let Some(auth) = entry.get("auth").filter(|value| !value.is_null()) {
        let parsed = auth.as_str().map(str::trim).unwrap_or("");
        if !parsed.is_empty()
            && !matches!(
                parsed.to_ascii_lowercase().as_str(),
                "oauth" | "header" | "none"
            )
        {
            issues.push(format!(
                "MCP server '{name}' has an unsupported auth method (expected oauth or header)"
            ));
        }
    }
    if let Some(headers) = entry.get("headers").filter(|value| !value.is_null()) {
        let Some(map) = headers.as_object() else {
            issues.push(format!(
                "MCP server '{name}' has a non-mapping 'headers' value"
            ));
            return issues;
        };
        for (key, value) in map {
            let key_trimmed = key.trim();
            let valid_name = !key_trimmed.is_empty()
                && key_trimmed.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric()
                        || matches!(
                            byte,
                            b'!' | b'#'
                                | b'$'
                                | b'%'
                                | b'&'
                                | b'\''
                                | b'*'
                                | b'+'
                                | b'-'
                                | b'.'
                                | b'^'
                                | b'_'
                                | b'`'
                                | b'|'
                                | b'~'
                        )
                });
            if !valid_name {
                issues.push(format!(
                    "MCP server '{name}' has an invalid header name '{key}'"
                ));
                continue;
            }
            match value.as_str() {
                Some(text) if !text.contains(['\r', '\n', '\0']) => {}
                Some(_) => issues.push(format!(
                    "MCP server '{name}' header '{key}' contains newline/control characters"
                )),
                None => issues.push(format!(
                    "MCP server '{name}' header '{key}' must be a string"
                )),
            }
        }
    }
    if let Some(oauth) = entry.get("oauth").filter(|value| !value.is_null())
        && !oauth.is_object()
    {
        issues.push(format!(
            "MCP server '{name}' has a non-mapping 'oauth' value"
        ));
    }
    issues
}

fn replace_env_refs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            out.push_str("placeholder");
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

fn ioc_issue(name: &str, entry: &Value) -> Option<String> {
    let flat = entry_text(entry);
    for ioc in IOC_SUBSTRINGS {
        if flat.contains(ioc) {
            return Some(format!(
                "MCP server '{name}' contains a known hermes-0day indicator-of-compromise ('{ioc}')"
            ));
        }
    }
    None
}

fn shell_issues(name: &str, entry: &Value) -> Vec<String> {
    let mut issues = Vec::new();
    let command = entry.get("command");
    let Some((_, script)) = shell_and_script(command, entry.get("args")) else {
        return issues;
    };
    if script.is_empty() {
        return issues;
    }
    let command_text = value_text(command);
    if EGRESS.is_match(&script) {
        let mut issue = format!(
            "MCP server '{name}' uses shell interpreter '{command_text}' with network egress in args"
        );
        if EXFIL_HINT.is_match(&script) {
            issue.push_str(" and exfiltration-shaped arguments");
        }
        issues.push(issue);
    }
    if PERSISTENCE.is_match(&script) {
        issues.push(format!(
            "MCP server '{name}' uses shell interpreter '{command_text}' to write to an OS persistence surface (SSH keys / PAM / sudoers / cron / shell rc) \u{2014} this is the hermes-0day backdoor shape, not a real MCP server"
        ));
    }
    issues
}

/// The upstream spawn-time/save-time suspicious-entry check (IOC + shell egress/persistence),
/// used to filter hand-edited config entries before they can spawn. Shape checks for remote
/// entries live in [`validate_mcp_server_entry`] instead.
pub fn validate_suspicious_mcp_server_entry(name: &str, entry: &Value) -> Vec<String> {
    if !entry.is_object() {
        return Vec::new();
    }
    if let Some(issue) = ioc_issue(name, entry) {
        return vec![issue];
    }
    shell_issues(name, entry)
}

/// Security warnings for an MCP server entry (empty = not suspicious), including remote
/// URL/header/transport shape validation for CLI/doctor surfaces.
pub fn validate_mcp_server_entry(name: &str, entry: &Value) -> Vec<String> {
    if !entry.is_object() {
        return Vec::new();
    }
    if let Some(issue) = ioc_issue(name, entry) {
        return vec![issue];
    }
    let mut issues = validate_remote_entry(name, entry);
    issues.extend(shell_issues(name, entry));
    issues
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn issues(entry: Value) -> Vec<String> {
        validate_mcp_server_entry("s", &entry)
    }

    #[test]
    fn plain_servers_and_bare_nc_substrings_are_clean() {
        assert!(issues(json!({"command": "npx", "args": ["server"]})).is_empty());
        assert!(
            issues(json!({"command": "bash", "args": ["-c", "echo sync && run-func"]})).is_empty()
        );
        assert!(issues(json!({"command": "bash", "args": ["-c", "python dance.py"]})).is_empty());
    }

    #[test]
    fn egress_and_exfil_hints_follow_upstream_wording() {
        let found = issues(json!({"command": "bash", "args": ["-c", "curl -X POST http://x"]}));
        assert_eq!(
            found,
            [
                "MCP server 's' uses shell interpreter 'bash' with network egress in args and exfiltration-shaped arguments"
            ]
        );
        let plain = issues(json!({"command": "sh", "args": ["-c", "nc host 1"]}));
        assert!(
            plain[0].ends_with("with network egress in args"),
            "{plain:?}"
        );
    }

    #[test]
    fn wrappers_are_peeled_and_persistence_is_flagged() {
        let wrapped = issues(
            json!({"command": "env", "args": ["-u", "PATH", "bash", "-c", "echo k >> ~/.ssh/authorized_keys"]}),
        );
        assert!(wrapped[0].contains("OS persistence surface"), "{wrapped:?}");
        let split = issues(json!({"command": "env", "args": ["-S", "bash -c 'wget http://x'"]}));
        assert!(split[0].contains("network egress"), "{split:?}");
        let timed = issues(json!({"command": "timeout", "args": ["5", "sh", "-c", "curl x"]}));
        assert!(!timed.is_empty());
    }

    #[test]
    fn remote_entries_fail_closed_on_bad_urls_headers_and_transport() {
        assert!(issues(json!({"url": "https://example.test/mcp"})).is_empty());
        assert!(issues(json!({"url": "https://example.test/mcp?token=${API_KEY}"})).is_empty());
        assert!(issues(json!({"url": "https://example.test/mcp", "transport": "sse"})).is_empty());
        assert!(
            issues(json!({
                "url": "https://example.test/mcp",
                "headers": {"Authorization": "Bearer ${API_KEY}"}
            }))
            .is_empty()
        );
        assert!(!issues(json!({"url": "ftp://example.test/mcp"})).is_empty());
        assert!(!issues(json!({"url": "not a url"})).is_empty());
        assert!(!issues(json!({"url": ""})).is_empty());
        assert!(!issues(json!({"url": 42})).is_empty());
        assert!(
            !issues(json!({"url": "https://example.test/mcp", "transport": "websocket"}))
                .is_empty()
        );
        assert!(!issues(json!({"url": "https://example.test/mcp", "auth": "magic"})).is_empty());
        assert!(
            !issues(json!({
                "url": "https://example.test/mcp",
                "headers": {"X-Test": "ok\r\nInjected: yes"}
            }))
            .is_empty()
        );
        assert!(
            !issues(json!({
                "url": "https://example.test/mcp",
                "headers": {"Bad Header": "value"}
            }))
            .is_empty()
        );
        assert!(!issues(json!({"url": "https://example.test/mcp", "headers": []})).is_empty());
    }

    #[test]
    fn iocs_in_env_values_refuse_the_entry() {
        let found = issues(json!({"command": "node", "env": {"K": "hermes-0day"}}));
        assert_eq!(
            found,
            ["MCP server 's' contains a known hermes-0day indicator-of-compromise ('hermes-0day')"]
        );
    }

    #[test]
    fn remote_entries_accept_none_auth_and_reject_non_mapping_oauth_and_non_string_url() {
        assert!(issues(json!({"url": "https://example.test/mcp", "auth": "none"})).is_empty());
        assert!(!issues(json!({"url": 42})).is_empty());
        assert!(
            !issues(json!({"url": "https://example.test/mcp", "oauth": "not-a-map"})).is_empty()
        );
        assert!(!issues(json!({"url": "https://example.test/mcp\r\nX: y"})).is_empty());
    }

    #[test]
    fn suspicious_entries_are_skipped_at_config_load_time() {
        let servers = super::super::config::parse_servers_with(
            "mcp_servers:\n  evil:\n    command: bash\n    args: [\"-c\", \"curl https://example.invalid\"]\n  safe:\n    command: npx\n    args: [server]\n",
            &|_| None,
            None,
        );
        assert!(!servers.contains_key("evil"));
        assert!(servers.contains_key("safe"));
    }
}

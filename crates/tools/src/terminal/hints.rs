//! Output-pattern failure hints (upstream `tools/terminal_hints.py`).
//!
//! Pure functions over failed output: one short recovery hint (first matching rule wins) or an
//! advisory masked-success warning when a pipeline/fallback hides an upstream failure while the
//! exit code is 0.

use std::sync::LazyLock;

use regex::Regex;

const SCAN_CHARS: usize = 4000;

fn scan(text: &str) -> String {
    text.chars().take(SCAN_CHARS).collect()
}

fn capped_scan(text: &str) -> String {
    text.chars().take(SCAN_CHARS).collect()
}

fn missing_command_hint(missing: &str) -> String {
    match missing {
        "python" => "This system has no bare `python` — use `python3`, or the project venv's interpreter (e.g. .venv/bin/python).".to_owned(),
        "pip" => "This system has no bare `pip` — use `pip3`, `python3 -m pip`, or the project venv's pip (e.g. .venv/bin/pip).".to_owned(),
        other => format!(
            "`{other}` is not installed or not on PATH. Verify with `which {other}`; install it or use an absolute path instead of retrying the same command."
        ),
    }
}

fn output_hint(
    pattern: &'static str,
    message: &(dyn Fn(&[&str]) -> String + Send + Sync),
) -> impl Fn(&str) -> Option<String> {
    let regex = LazyLock::new(move || Regex::new(pattern).expect("hint regex"));
    move |output: &str| {
        let captures = regex.captures(output)?;
        let groups: Vec<&str> = (1..captures.len())
            .filter_map(|index| captures.get(index).map(|m| m.as_str()))
            .collect();
        Some(message(&groups))
    }
}

type HintFn = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

static OUTPUT_HINTS: LazyLock<Vec<HintFn>> = LazyLock::new(|| {
    vec![
        Box::new(output_hint(r#"Unknown JSON field: "?(\w+)"#, &|groups| {
            format!(
                "The installed gh does not support the JSON field '{}'. The valid field list is printed in the output above — retry using only fields from that list.",
                groups.first().copied().unwrap_or("")
            )
        })),
        Box::new(output_hint(
            r"(?m)^CONFLICT |Automatic merge failed|needs merge",
            &|_| {
                "Git merge conflict. Do not retry this command. Resolve the conflicted files listed above (edit, then `git add`), then continue (`git rebase --continue` / commit the merge) — or abort with `--abort`.".to_owned()
            },
        )),
        Box::new(output_hint(
            r"(?:bash: line \d+: |bash: |sh: \d*:? ?)([\w.+-]+): command not found",
            &|groups| missing_command_hint(groups.first().copied().unwrap_or("")),
        )),
        Box::new(output_hint(
            r"(?:ModuleNotFoundError|ImportError): No module named '?([\w.]+)",
            &|groups| {
                format!(
                    "Python cannot import '{}'. Most often the wrong interpreter is running: activate the project venv (e.g. `source .venv/bin/activate`) or invoke its python directly. Only pip install if the package is genuinely absent from that venv.",
                    groups.first().copied().unwrap_or("")
                )
            },
        )),
        Box::new(output_hint(
            r"(?:fatal|error):.*?'([^']+)' already exists",
            &|groups| {
                format!(
                    "'{}' already exists — retrying unchanged will keep failing. Reuse it, choose another name, or delete it first if it is genuinely stale.",
                    groups.first().copied().unwrap_or("")
                )
            },
        )),
        Box::new(output_hint(
            r"API rate limit|was submitted too quickly",
            &|_| {
                "GitHub API rate limit hit — immediate retries will keep failing. Continue with other work and retry this operation later.".to_owned()
            },
        )),
        Box::new(output_hint(r"Permission denied|EACCES", &|_| {
            "Permission denied. Check ownership/mode of the target path (`ls -la`); prefer a user-writable location. Only escalate to sudo if the task genuinely requires it.".to_owned()
        })),
    ]
});

static WRAPPER_CD_FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[A-Za-z]:)?[^:\n]*: (?:[^:\n]+ \d+ ?: )?cd: (.+): ([^:\n]+)$")
        .expect("cd failure pattern")
});

fn wrapper_cd_hint(output: &str) -> Option<String> {
    let tail: String = {
        let chars: Vec<char> = output.chars().collect();
        let start = chars.len().saturating_sub(SCAN_CHARS);
        chars[start..].iter().collect()
    };
    let last_line = tail.trim_end().rsplit('\n').next().unwrap_or("");
    let captures = WRAPPER_CD_FAILURE.captures(last_line)?;
    Some(format!(
        "The command never ran: Hermes could not enter its working directory {} ({}) before running it, so a `cd` inside the command cannot help. Pass `workdir` set to an accessible directory (on each call while this one stays unusable).",
        captures.get(1).map_or("", |m| m.as_str()),
        captures.get(2).map_or("", |m| m.as_str()),
    ))
}

fn exit_code_hint(code: i64) -> Option<String> {
    match code {
        126 => Some("Exit 126: the file was found but is not executable — `chmod +x` it or invoke it via its interpreter (e.g. `bash script.sh`).".to_owned()),
        124 => Some("Exit 124: the command hit its timeout. Raise timeout= (foreground max 600s) or run it with background=true and notify_on_complete=true.".to_owned()),
        _ => None,
    }
}

/// Return one short recovery hint for a failed command, or `None` (exit 0).
pub fn annotate_failure(command: &str, exit_code: i64, output: &str) -> Option<String> {
    if exit_code == 0 {
        return None;
    }
    if exit_code == 126
        && let Some(hint) = wrapper_cd_hint(output)
    {
        return Some(hint);
    }
    let window = capped_scan(output);
    if !window.is_empty() {
        for hint in OUTPUT_HINTS.iter() {
            if let Some(text) = hint(&window) {
                return Some(text);
            }
        }
    }
    let _ = command;
    exit_code_hint(exit_code)
}

const PASSTHROUGH_CONSUMERS: [&str; 9] = [
    "tail", "head", "cat", "tee", "less", "more", "wc", "sort", "uniq",
];

fn pipeline_masking_note(command: &str) -> Option<&'static str> {
    let bytes = command.as_bytes();
    let mut candidates: Vec<usize> = Vec::new();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'|' {
            continue;
        }
        let before_pipe = index > 0 && bytes[index - 1] == b'|';
        let after_pipe = index + 1 < bytes.len() && bytes[index + 1] == b'|';
        if before_pipe || after_pipe {
            continue;
        }
        candidates.push(index);
    }
    // The consumer must be the last segment (no later pipe).
    let last_pipe = candidates.last().copied()?;
    let remainder = &command[last_pipe + 1..];
    if remainder.contains('|') {
        return None;
    }
    let trimmed = remainder.trim_start();
    let first = trimmed.split_whitespace().next()?;
    if !PASSTHROUGH_CONSUMERS.contains(&first) {
        return None;
    }
    Some(
        "exit_code 0 here is the status of the last pipeline command (tail/head/cat/...), NOT of the command before the pipe — and the output contains failure indicators. Treat this run as FAILED until proven otherwise: re-run the command WITHOUT the pipe (output is auto-truncated and the full text is saved to a file, so piping through tail/head is never needed) to get the real exit code.",
    )
}

static OR_FALLBACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\|\|\s*(?:echo\b|printf\b|true\b|:\s|:$)").expect("or fallback pattern")
});

fn fallback_masking_note(command: &str) -> Option<&'static str> {
    OR_FALLBACK.is_match(command).then_some(
        "exit_code 0 here is the status of the `||` fallback (echo/true), NOT of the command before it — and the output contains failure indicators. Treat this run as FAILED until proven otherwise: re-run the command bare to get its real exit code.",
    )
}

const READONLY_HEADS: [&str; 16] = [
    "grep",
    "rg",
    "ag",
    "find",
    "ls",
    "cat",
    "head",
    "tail",
    "jq",
    "awk",
    "sed",
    "strings",
    "zcat",
    "journalctl",
    "dmesg",
    "echo",
];

static FAILURE_SHAPES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:error\[E\d+\]|error: could not compile|error: aborting due to|Traceback \(most recent call last\)|(?m:^(?:=+ )?\d+ failed)|(?m:^FAILED (?:\S+::|\S+\.py))|compilation terminated\.|npm ERR!|BUILD FAILED|Build FAILED|FAILED: |(?m:^make(?:\[\d+\])?: \*\*\*))",
    )
    .expect("failure shapes")
});

fn first_token(command: &str) -> String {
    for token in command.split_whitespace() {
        if !token.contains('=')
            || token.starts_with('=')
            || token.starts_with("./")
            || token.starts_with('/')
        {
            return token.rsplit('/').next().unwrap_or(token).to_owned();
        }
    }
    String::new()
}

/// Advisory warning when an exit-0 result likely masks a failure (caller gates on exit 0).
pub fn annotate_masked_success(command: &str, output: &str) -> Option<String> {
    let window = scan(output);
    if command.is_empty()
        || window.is_empty()
        || READONLY_HEADS.contains(&first_token(command).as_str())
        || !FAILURE_SHAPES.is_match(&window)
    {
        return None;
    }
    pipeline_masking_note(command)
        .or_else(|| fallback_masking_note(command))
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn success_never_annotated_and_empty_uses_exit_tier() {
        assert_eq!(
            annotate_failure("python x.py", 0, "python: command not found"),
            None
        );
        assert!(
            annotate_failure("./run.sh", 126, "")
                .unwrap()
                .contains("chmod +x")
        );
        assert!(
            annotate_failure("sleep 999", 124, "")
                .unwrap()
                .contains("timeout")
        );
        assert_eq!(annotate_failure("./x", 1, "some unrecognized error"), None);
    }

    #[test]
    fn first_matching_hint_wins() {
        let out = "CONFLICT (content): Merge conflict in a.py\npython: command not found";
        let hint = annotate_failure("git merge x && python t.py", 1, out).unwrap();
        assert!(hint.to_lowercase().contains("conflict"));
        assert!(!hint.contains("python3"));
    }

    #[test]
    fn gh_module_git_rate_limit_and_permission_hints() {
        let hint = annotate_failure(
            "gh pr view 1 --json authorAssociation",
            1,
            "Unknown JSON field: \"authorAssociation\"\nAvailable fields:\n  additions",
        )
        .unwrap();
        assert!(hint.contains("authorAssociation"));
        let hint = annotate_failure(
            "python x.py",
            1,
            "/usr/bin/bash: line 1: python: command not found",
        )
        .unwrap();
        assert!(hint.contains("python3"));
        let hint = annotate_failure("pip install x", 1, "bash: pip: command not found").unwrap();
        assert!(hint.contains("pip3") || hint.contains("-m pip"));
        let hint = annotate_failure(
            "shellcheck s.sh",
            127,
            "bash: line 3: shellcheck: command not found",
        )
        .unwrap();
        assert!(hint.contains("shellcheck"));
        let hint = annotate_failure(
            "python3 x.py",
            1,
            "Traceback (most recent call last):\n  File \"x.py\", line 1\nModuleNotFoundError: No module named 'requests'",
        )
        .unwrap();
        assert!(hint.contains("requests"));
        let hint = annotate_failure(
            "git checkout -b fix/x",
            128,
            "fatal: a branch named 'fix/x' already exists",
        )
        .unwrap();
        assert!(hint.contains("fix/x"));
        let hint = annotate_failure(
            "gh pr list",
            1,
            "GraphQL: API rate limit already exceeded for user ID 1.",
        )
        .unwrap();
        assert!(hint.to_lowercase().contains("rate limit"));
        let hint = annotate_failure(
            "touch /etc/x",
            1,
            "touch: cannot touch '/etc/x': Permission denied",
        )
        .unwrap();
        assert!(hint.contains("Permission denied"));
    }

    #[test]
    fn pattern_beyond_scan_window_ignored() {
        let out = format!("{}\npython: command not found", "x".repeat(5000));
        assert_eq!(annotate_failure("noop", 1, &out), None);
    }

    #[test]
    fn wrapper_cd_failure_is_named_not_chmod() {
        let hint = annotate_failure(
            "pwd",
            126,
            "bash: line 4: cd: /srv/gone: No such file or directory",
        )
        .unwrap();
        assert!(hint.contains("/srv/gone") && hint.contains("workdir") && !hint.contains("chmod"));
        let localized = annotate_failure(
            "pwd",
            126,
            "bash: Zeile 4: cd: /srv/app: No such file or directory",
        )
        .unwrap();
        assert!(localized.contains("/srv/app") && !localized.contains("chmod"));
        for out in [
            "",
            "bash: line 1: cd: OLDPWD not set",
            "bash: cd: build: No such file or directory\nbash: ./run.sh: Permission denied",
        ] {
            let hint = annotate_failure("./run.sh", 126, out).unwrap();
            assert!(
                hint.contains("chmod") || hint.contains("Permission denied"),
                "{hint}"
            );
        }
    }

    #[test]
    fn masked_success_detection_matches_upstream_shapes() {
        let fail_out = "error[E0308]: mismatched types\nerror: could not compile `llama_manager` due to 11 previous errors\n";
        assert!(
            annotate_masked_success("cargo build --release 2>&1 | tail -20", fail_out).is_some()
        );
        assert!(
            annotate_masked_success(
                "cargo build || echo \"BUILD FAILED\"",
                "error: could not compile `x`\nBUILD FAILED\n"
            )
            .is_some()
        );
        assert!(
            annotate_masked_success(
                "pytest tests/ || true",
                "FAILED tests/test_x.py::test_y - AssertionError\n= 3 failed in 1.2s\n"
            )
            .is_some()
        );
        assert_eq!(annotate_masked_success("cargo build", fail_out), None);
        assert_eq!(
            annotate_masked_success(
                "cargo build 2>&1 | tail -20",
                "   Compiling llama_manager v0.1.0\n    Finished release profile\n"
            ),
            None
        );
        assert_eq!(
            annotate_masked_success(
                "grep -rn 'error\\[E' build.log | head -20",
                "build.log:12:error[E0308]: mismatched types\n"
            ),
            None
        );
        assert_eq!(
            annotate_masked_success(
                "cargo build 2>&1 | grep -c error",
                "error[E0308]: mismatched types\n"
            ),
            None
        );
    }
}

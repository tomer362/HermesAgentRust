//! Post-write syntax lint, ported from upstream `tools/file_operations_lint.py`.
//!
//! Upstream's external linters (`node --check`, `npx tsc --noEmit`, `go vet`,
//! `rustfmt --check`) run when the tool exists and report `skipped` texts only
//! when it does not. Python is parsed in-process upstream; here the interpreter
//! found on `PATH` runs `ast.parse`, and the skip text applies when none exists.
//! Not ported: the LSP tiers (redundancy skip, diagnostics), the
//! trusted-workspace skip and the Hermes-managed Node lookup.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(30);

/// Where external linters are looked up. `system` reads `PATH`; tests pass an
/// explicit directory list, which is also handed to the child as its `PATH`.
#[derive(Clone, Default)]
pub struct Toolchain {
    search: Option<OsString>,
}

impl Toolchain {
    pub fn system() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn with_path(path: impl Into<OsString>) -> Self {
        Self {
            search: Some(path.into()),
        }
    }

    fn find(&self, name: &str) -> Option<PathBuf> {
        let search = self.search.clone().or_else(|| std::env::var_os("PATH"))?;
        std::env::split_paths(&search).find_map(|dir| find_in(&dir, name))
    }

    fn command(&self, executable: &Path) -> Command {
        let mut command = Command::new(executable);
        if let Some(search) = &self.search {
            command.env("PATH", search);
        }
        command
    }
}

#[cfg(unix)]
fn find_in(dir: &Path, name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .then_some(path)
}

#[cfg(windows)]
fn find_in(dir: &Path, name: &str) -> Option<PathBuf> {
    ["com", "exe", "bat", "cmd"]
        .into_iter()
        .map(|extension| dir.join(name).with_extension(extension))
        .find(|path| path.is_file())
}

#[cfg(not(any(unix, windows)))]
fn find_in(dir: &Path, name: &str) -> Option<PathBuf> {
    let path = dir.join(name);
    path.is_file().then_some(path)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Lint {
    Ok(String),
    Error { output: String, message: String },
    Skipped(String),
}

impl Lint {
    fn failed(output: String) -> Self {
        Self::Error {
            output,
            message: String::new(),
        }
    }

    /// Upstream `LintResult.to_dict()`.
    pub fn to_value(&self) -> Value {
        match self {
            Self::Skipped(message) => json!({"status": "skipped", "message": message}),
            Self::Ok(output) => json!({"status": "ok", "output": output}),
            Self::Error { output, message } => {
                let mut value = json!({"status": "error", "output": output});
                if !message.is_empty() {
                    value["message"] = json!(message);
                }
                value
            }
        }
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{}", value.to_lowercase()))
        .unwrap_or_default()
}

/// Upstream reads the pre-write content only for in-process linted extensions.
pub fn wants_pre_content(path: &Path) -> bool {
    matches!(
        extension(path).as_str(),
        ".py" | ".json" | ".yaml" | ".yml" | ".toml"
    )
}

/// Upstream `_check_lint_delta`: lint the written file and, when it fails and
/// the pre-write content is known, report only what this edit introduced.
pub fn check_delta(tools: &Toolchain, path: &Path, pre: Option<&str>, post: Option<&str>) -> Lint {
    let after = check(tools, path, post);
    let Some(pre) = pre else { return after };
    let Lint::Error {
        output: post_out, ..
    } = &after
    else {
        return after;
    };
    let before = check(tools, path, Some(pre));
    let Lint::Error {
        output: pre_out, ..
    } = &before
    else {
        return after;
    };
    if pre_out.is_empty() {
        return after;
    }
    let known: Vec<&str> = pre_out
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let fresh: Vec<&str> = post_out
        .lines()
        .filter(|line| !line.trim().is_empty() && !known.contains(&line.trim()))
        .collect();
    if fresh.is_empty() {
        return Lint::Error {
            output: post_out.clone(),
            message: "Pre-existing lint errors — this edit didn't introduce new ones but the file is still broken."
                .to_owned(),
        };
    }
    Lint::failed(format!(
        "New lint errors introduced by this edit (pre-existing errors filtered out):\n{}",
        fresh.join("\n")
    ))
}

/// Upstream `_check_lint`. `content` feeds the in-process (Python) linter;
/// shell linters always read the file on disk, as upstream does.
pub fn check(tools: &Toolchain, path: &Path, content: Option<&str>) -> Lint {
    let ext = extension(path);
    match ext.as_str() {
        // Already parsed by the fail-closed syntax gate before the write.
        ".json" | ".yaml" | ".yml" | ".toml" => return Lint::Ok(String::new()),
        ".py" => return check_python(tools, path, content),
        ".js" | ".ts" | ".go" | ".rs" => {}
        other => return Lint::Skipped(format!("No linter for {other} files")),
    }
    if ext == ".ts" && has_ancestor_tsconfig(path) {
        return Lint::Skipped(
            "Project tsconfig.json detected — per-file tsc skipped (single-file tsc can't resolve project aliases/globals; use the LSP tier or `tsc -p tsconfig.json` for real diagnostics)."
                .to_owned(),
        );
    }
    let (base, args): (&str, &[&str]) = match ext.as_str() {
        ".js" => ("node", &["--check"]),
        ".ts" => ("npx", &["tsc", "--noEmit"]),
        ".go" => ("go", &["vet"]),
        _ => ("rustfmt", &["--check"]),
    };
    let Some(executable) = tools.find(base) else {
        return Lint::Skipped(format!("{base} not available"));
    };
    let mut command = tools.command(&executable);
    command.args(args).arg(path);
    let (code, output) = run(command, None, base);
    if code != 0 && looks_unusable(base, &output) {
        let cleaned = strip_ansi(&output).trim().to_owned();
        let first = cleaned
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map_or_else(|| cleaned.chars().take(120).collect(), str::to_owned);
        let first: String = first.chars().take(200).collect();
        return Lint::Skipped(format!("{base} not usable: {first}"));
    }
    let output = output.trim().to_owned();
    if code == 0 {
        Lint::Ok(output)
    } else {
        Lint::failed(output)
    }
}

const PYTHON_CHECK: &str = r#"import ast, sys
try:
    ast.parse(sys.stdin.buffer.read())
except SyntaxError as e:
    loc = f" (line {e.lineno}, column {e.offset})" if e.lineno else ""
    print(f"{type(e).__name__}: {e.msg}{loc}")
    sys.exit(1)
except Exception as e:
    print(f"{type(e).__name__}: {e}")
    sys.exit(1)
"#;

fn check_python(tools: &Toolchain, path: &Path, content: Option<&str>) -> Lint {
    let skipped = || Lint::Skipped("No linter available for .py (missing dependency)".to_owned());
    let Some(interpreter) = tools.find("python3").or_else(|| tools.find("python")) else {
        return skipped();
    };
    let owned;
    let content = match content {
        Some(content) => content,
        None => match std::fs::read(path) {
            Ok(bytes) => {
                owned = String::from_utf8_lossy(&bytes).into_owned();
                &owned
            }
            Err(_) => {
                return Lint::Skipped(format!("Failed to read {} for lint", path.display()));
            }
        },
    };
    let mut command = tools.command(&interpreter);
    command.args(["-I", "-c", PYTHON_CHECK]);
    let (code, output) = run(command, Some(content.as_bytes().to_vec()), "python");
    match code {
        0 => Lint::Ok(String::new()),
        1 if !output.trim().is_empty() => Lint::failed(output.trim().to_owned()),
        _ => skipped(),
    }
}

fn has_ancestor_tsconfig(path: &Path) -> bool {
    let start = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    start
        .ancestors()
        .skip(1)
        .any(|dir| dir.join("tsconfig.json").is_file())
}

fn looks_unusable(base: &str, output: &str) -> bool {
    let patterns: &[&str] = match base {
        "npx" => &[
            "this is not the tsc command you are looking for",
            "could not determine executable to run",
            "not found in npm registry",
        ],
        "rustfmt" => &["no input filename given", "error: not a workspace"],
        "go" => &["cannot find package", "go: cannot find main module"],
        _ => return false,
    };
    let lower = output.to_lowercase();
    patterns.iter().any(|pattern| lower.contains(pattern))
}

/// Run a linter with stderr merged after stdout. A timeout kills the child and
/// reports exit 124 like upstream's managed-node runner.
fn run(mut command: Command, stdin: Option<Vec<u8>>, name: &str) -> (i32, String) {
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Ok(mut child) = command.spawn() else {
        return (127, format!("{name} could not be started"));
    };
    let writer = stdin.zip(child.stdin.take()).map(|(bytes, mut pipe)| {
        thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        })
    });
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let out = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let err = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let deadline = Instant::now() + TIMEOUT;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return (124, format!("{name} timed out after 30s"));
            }
        }
    };
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let mut text = String::from_utf8_lossy(&out.join().unwrap_or_default()).into_owned();
    text.push_str(&String::from_utf8_lossy(&err.join().unwrap_or_default()));
    (code, text)
}

/// Remove ANSI escape sequences (CSI and OSC).
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(unix)]
    fn stub(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn empty() -> (tempfile::TempDir, Toolchain) {
        let bin = tempfile::tempdir().unwrap();
        let tools = Toolchain::with_path(bin.path());
        (bin, tools)
    }

    #[test]
    fn absent_tools_report_upstream_skip_texts() {
        let (_bin, tools) = empty();
        for (name, message) in [
            ("a.js", "node not available"),
            ("a.ts", "npx not available"),
            ("a.go", "go not available"),
            ("a.rs", "rustfmt not available"),
            ("a.py", "No linter available for .py (missing dependency)"),
            ("a.md", "No linter for .md files"),
            ("a.tsx", "No linter for .tsx files"),
        ] {
            assert_eq!(
                check(&tools, Path::new(name), Some("")),
                Lint::Skipped(message.to_owned()),
                "{name}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn present_tools_run_with_upstream_arguments() {
        let (bin, tools) = empty();
        stub(bin.path(), "node", r#"echo "node $@"; exit 0"#);
        stub(bin.path(), "go", r#"echo "go $@" >&2; exit 2"#);
        let work = tempfile::tempdir().unwrap();
        let js = work.path().join("a.js");
        let go = work.path().join("a.go");
        assert_eq!(
            check(&tools, &js, None),
            Lint::Ok(format!("node --check {}", js.display()))
        );
        assert_eq!(
            check(&tools, &go, None),
            Lint::failed(format!("go vet {}", go.display()))
        );
        assert_eq!(check(&tools, &js, None).to_value()["status"], json!("ok"));
    }

    #[cfg(unix)]
    #[test]
    fn unusable_tool_output_becomes_a_skip() {
        let (bin, tools) = empty();
        stub(
            bin.path(),
            "npx",
            "printf '\\033[31mThis is not the tsc command you are looking for\\033[0m\\nmore\\n'; exit 1",
        );
        let work = tempfile::tempdir().unwrap();
        assert_eq!(
            check(&tools, &work.path().join("a.ts"), None),
            Lint::Skipped("npx not usable: This is not the tsc command you are looking for".into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn project_tsconfig_skips_tsc() {
        let (bin, tools) = empty();
        stub(bin.path(), "npx", "exit 1");
        let work = tempfile::tempdir().unwrap();
        std::fs::write(work.path().join("tsconfig.json"), "{}").unwrap();
        let Lint::Skipped(message) = check(&tools, &work.path().join("a.ts"), None) else {
            panic!("expected skip");
        };
        assert!(message.starts_with("Project tsconfig.json detected"));
    }

    #[cfg(unix)]
    #[test]
    fn python_runs_through_the_found_interpreter() {
        let (bin, tools) = empty();
        stub(
            bin.path(),
            "python3",
            r#"read -r _; echo "SyntaxError: bad (line 1, column 2)"; exit 1"#,
        );
        assert_eq!(
            check(&tools, Path::new("a.py"), Some("x(")),
            Lint::failed("SyntaxError: bad (line 1, column 2)".into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn delta_filters_pre_existing_lines() {
        let (bin, tools) = empty();
        // Fails on the old text with two lines, on the new text with three.
        stub(
            bin.path(),
            "python3",
            r#"read -r in; case "$in" in old) printf 'e1\ne2\n';; *) printf 'e1\ne2\ne3\n';; esac; exit 1"#,
        );
        assert_eq!(
            check_delta(&tools, Path::new("a.py"), Some("old"), Some("new")),
            Lint::failed(
                "New lint errors introduced by this edit (pre-existing errors filtered out):\ne3"
                    .into()
            )
        );
        let same = check_delta(&tools, Path::new("a.py"), Some("old"), Some("old"));
        assert_eq!(
            same.to_value()["message"],
            json!(
                "Pre-existing lint errors — this edit didn't introduce new ones but the file is still broken."
            )
        );
        let fresh = check_delta(&tools, Path::new("a.py"), None, Some("new"));
        assert_eq!(fresh, Lint::failed("e1\ne2\ne3".into()));
    }

    #[test]
    fn structured_formats_report_ok() {
        let (_bin, tools) = empty();
        assert_eq!(
            check(&tools, Path::new("a.JSON"), None).to_value(),
            json!({"status": "ok", "output": ""})
        );
    }
}

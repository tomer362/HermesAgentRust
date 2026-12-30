//! Post-write syntax lint, ported from upstream `tools/file_operations_lint.py`.
//!
//! External linters (`node --check`, `npx tsc --noEmit`, `go vet`,
//! `rustfmt --check`) run when the tool exists; Python is parsed through the
//! found interpreter's `ast.parse`. The LSP-dependent tiers are ported too:
//! `.ts`/`.go`/`.rs` skip shell linters when the LSP tier claims the file,
//! `.ts`/`.rs` skip on an untrusted local workspace, and `.js`/`.ts` run under
//! PM's Hermes-managed Node (never the user's PATH copy).

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::lsp::{self, LspService, managed_node, servers};

const TIMEOUT: Duration = Duration::from_secs(30);

/// Upstream `_SHELL_LINTER_LSP_REDUNDANT`.
const LINTERS_LSP_REDUNDANT: &[&str] = &[".ts", ".go", ".rs"];
/// Upstream `_SHELL_LINTER_RUNS_PROJECT_TOOLCHAIN`.
const LINTERS_RUNS_PROJECT_TOOLCHAIN: &[&str] = &[".ts", ".rs"];

/// Where external linters are looked up. `system` reads `PATH`; tests pass an
/// explicit directory list, which is also handed to the child as its `PATH`
/// (and serves as the managed-Node location for tests).
#[derive(Clone)]
pub struct Toolchain {
    search: Option<OsString>,
    managed_search: Option<OsString>,
    cwd: Option<PathBuf>,
    lsp: Option<Arc<LspService>>,
    local: bool,
}

impl Default for Toolchain {
    fn default() -> Self {
        Self {
            search: None,
            managed_search: None,
            cwd: None,
            lsp: None,
            local: true,
        }
    }
}

impl Toolchain {
    pub fn system() -> Self {
        Self::default()
    }

    pub fn with_path(path: impl Into<OsString>) -> Self {
        let path: OsString = path.into();
        Self {
            search: Some(path.clone()),
            managed_search: Some(path),
            ..Self::default()
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_lsp(mut self, lsp: Arc<LspService>) -> Self {
        self.lsp = Some(lsp);
        self
    }

    pub fn with_local(mut self, local: bool) -> Self {
        self.local = local;
        self
    }

    fn cwd(&self) -> PathBuf {
        self.cwd
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    fn service(&self) -> Arc<LspService> {
        self.lsp.clone().unwrap_or_else(|| lsp::service_for(None))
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

    fn managed_dirs(&self) -> Vec<PathBuf> {
        if let Some(search) = &self.managed_search {
            std::env::split_paths(search).collect()
        } else {
            managed_node::managed_node_dirs()
        }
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

    pub fn is_error(&self) -> bool {
        matches!(self, Self::Error { .. })
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{}", value.to_lowercase()))
        .unwrap_or_default()
}

/// Upstream reads the pre-write content only for in-process linted extensions
/// (plus LSP-handled extensions when a service is available).
pub fn wants_pre_content(path: &Path) -> bool {
    matches!(
        extension(path).as_str(),
        ".py" | ".json" | ".yaml" | ".yml" | ".toml"
    )
}

/// Upstream `want_pre = ext in LINTERS_INPROC or self._lsp_handles_extension(ext)`.
pub fn wants_pre_content_for(path: &Path, lsp: &LspService) -> bool {
    wants_pre_content(path) || lsp.handles_extension(&extension(path))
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

fn lsp_will_handle(tools: &Toolchain, path: &Path) -> bool {
    if !tools.local {
        return false;
    }
    let service = tools.service();
    let cwd = tools.cwd();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        service.enabled_for(path, Some(&cwd))
    }))
    .unwrap_or(false)
}

fn local_workspace_untrusted(tools: &Toolchain, _path: &Path) -> bool {
    if !tools.local {
        return false;
    }
    let service = tools.service();
    let cwd = tools.cwd();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        service.workspace_untrusted(&cwd)
    }))
    .unwrap_or(false)
}

fn has_ancestor_tsconfig(tools: &Toolchain, path: &Path) -> bool {
    if !tools.local {
        return false;
    }
    let start = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    start
        .ancestors()
        .skip(1)
        .any(|dir| dir.join("tsconfig.json").is_file())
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
    if ext == ".ts" && has_ancestor_tsconfig(tools, path) {
        return Lint::Skipped(
            "Project tsconfig.json detected — per-file tsc skipped (single-file tsc can't resolve project aliases/globals; use the LSP tier or `tsc -p tsconfig.json` for real diagnostics)."
                .to_owned(),
        );
    }
    if LINTERS_LSP_REDUNDANT.contains(&ext.as_str()) && lsp_will_handle(tools, path) {
        return Lint::Skipped(format!("LSP server handles {ext} — shell linter skipped"));
    }
    let base_cmd = match ext.as_str() {
        ".js" => "node",
        ".ts" => "npx",
        ".go" => "go",
        _ => "rustfmt",
    };
    if LINTERS_RUNS_PROJECT_TOOLCHAIN.contains(&ext.as_str())
        && local_workspace_untrusted(tools, path)
    {
        return Lint::Skipped(format!(
            "{base_cmd} skipped: untrusted workspace (add it to lsp.trusted_workspaces to lint {ext} here)"
        ));
    }
    let (code, output) = if matches!(ext.as_str(), ".js" | ".ts") && tools.local {
        match run_managed_node_linter(tools, &ext, path) {
            Some(result) => result,
            None => {
                return Lint::Skipped(format!(
                    "{base_cmd} not available (Hermes-managed Node not installed)"
                ));
            }
        }
    } else {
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
        run(command, None, base)
    };
    if code != 0 && looks_unusable(base_cmd, &output) {
        let cleaned = strip_ansi(&output).trim().to_owned();
        let first = cleaned
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map_or_else(|| cleaned.chars().take(120).collect(), str::to_owned);
        let first: String = first.chars().take(200).collect();
        return Lint::Skipped(format!("{base_cmd} not usable: {first}"));
    }
    let output = output.trim().to_owned();
    if code == 0 {
        Lint::Ok(output)
    } else {
        Lint::failed(output)
    }
}

/// Upstream `_run_managed_node_linter`: run the `.js`/`.ts` Node linter on the
/// host under PM's Node; `None` when PM has none.
fn run_managed_node_linter(tools: &Toolchain, ext: &str, path: &Path) -> Option<(i32, String)> {
    let (tool, args): (&str, &[&str]) = match ext {
        ".js" => ("node", &["--check"]),
        ".ts" => ("npx", &["tsc", "--noEmit"]),
        _ => return None,
    };
    let dirs = tools.managed_dirs();
    let executable = servers::find_executable_in(tool, &dirs)?;
    let mut command = Command::new(executable);
    command.args(args).arg(path);
    if let Some(cwd) = &tools.cwd {
        command.current_dir(cwd);
    }
    if let Some(search) = &tools.managed_search {
        command.env("PATH", search);
    } else {
        for (key, value) in managed_node::managed_node_env(&dirs) {
            command.env(key, value);
        }
    }
    Some(run(command, None, tool))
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
    // A concurrently forked child can briefly hold a just-written stub open for writing,
    // making exec fail with ETXTBSY; retry that transient condition.
    let mut busy_retries = 0;
    let mut child = loop {
        match command.spawn() {
            Ok(child) => break child,
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && busy_retries < 5 =>
            {
                busy_retries += 1;
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return (127, format!("{name} could not be started")),
        }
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

    #[cfg(unix)]
    fn git_repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join(".git")).unwrap();
        repo
    }

    #[cfg(unix)]
    fn trusted_tools(bin: &Path, repo: &Path) -> Toolchain {
        let mut tools = Toolchain::with_path(bin).with_cwd(repo);
        let config = lsp::servers::config_from_source("lsp: {enabled: false}");
        tools = tools.with_lsp(Arc::new(LspService::new(config)));
        tools
    }

    #[test]
    fn absent_tools_report_upstream_skip_texts() {
        let (_bin, tools) = empty();
        let config = lsp::servers::config_from_source("lsp: {enabled: false}");
        let tools = tools.with_lsp(Arc::new(LspService::new(config)));
        for (name, message) in [
            (
                "a.js",
                "node not available (Hermes-managed Node not installed)",
            ),
            (
                "a.ts",
                "npx not available (Hermes-managed Node not installed)",
            ),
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
        let (bin, _tools) = empty();
        stub(
            bin.path(),
            "npx",
            "printf '\\033[31mThis is not the tsc command you are looking for\\033[0m\\nmore\\n'; exit 1",
        );
        let work = tempfile::tempdir().unwrap();
        // Disable LSP and use a trusted repo cwd so the managed-node path runs.
        let repo = git_repo();
        let tools = trusted_tools(bin.path(), repo.path());
        let target = repo.path().join("a.ts");
        assert_eq!(
            check(&tools, &target, None),
            Lint::Skipped("npx not usable: This is not the tsc command you are looking for".into())
        );
        let _ = work;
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

    #[cfg(unix)]
    #[test]
    fn lsp_claim_skips_redundant_shell_linters_only() {
        let (bin, _tools) = empty();
        stub(bin.path(), "node", "exit 0");
        let repo = git_repo();
        let custom = "lsp:\n  servers:\n    fake:\n      command: [\"true\"]\n      extensions: [\".ts\", \".go\", \".rs\", \".js\"]\n";
        let config = lsp::servers::config_from_source(custom);
        let tools = Toolchain::with_path(bin.path())
            .with_cwd(repo.path())
            .with_lsp(Arc::new(LspService::new(config)));
        for ext in [".ts", ".go", ".rs"] {
            let target = repo.path().join(format!("a{ext}"));
            let result = check(&tools, &target, None);
            assert_eq!(
                result,
                Lint::Skipped(format!("LSP server handles {ext} — shell linter skipped")),
                "{ext}"
            );
        }
        // `.js` is file-local and always runs under managed Node.
        assert_eq!(
            check(&tools, &repo.path().join("a.js"), None),
            Lint::Ok(String::new())
        );
    }

    #[cfg(unix)]
    #[test]
    fn untrusted_workspace_skips_project_toolchain_linters() {
        let (bin, _) = empty();
        stub(bin.path(), "rustfmt", "exit 0");
        stub(bin.path(), "go", "exit 0");
        let repo = git_repo();
        let outside = tempfile::tempdir().unwrap();
        // Config disabled LSP so the trust tier is reached; cwd outside any
        // operator or trusted workspace.
        let config = lsp::servers::config_from_source("lsp: {enabled: false}");
        let tools = Toolchain::with_path(bin.path())
            .with_cwd(outside.path())
            .with_lsp(Arc::new(LspService::new(config)));
        let target = repo.path().join("a.rs");
        assert_eq!(
            check(&tools, &target, None),
            Lint::Skipped(
                "rustfmt skipped: untrusted workspace (add it to lsp.trusted_workspaces to lint .rs here)"
                    .into()
            )
        );
        let ts = repo.path().join("a.ts");
        assert_eq!(
            check(&tools, &ts, None),
            Lint::Skipped(
                "npx skipped: untrusted workspace (add it to lsp.trusted_workspaces to lint .ts here)"
                    .into()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn managed_node_uses_only_the_managed_path() {
        let bin = tempfile::tempdir().unwrap();
        let tools = Toolchain::with_path(bin.path());
        // `.js` runs under managed Node (the explicit test path); no user PATH fallback.
        stub(bin.path(), "node", r#"echo "managed $@"; exit 0"#);
        assert_eq!(
            check(&tools, Path::new("a.js"), None),
            Lint::Ok("managed --check a.js".into())
        );
    }
}

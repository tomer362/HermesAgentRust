//! Bounded static plugin install scan.
//!
//! A deliberately narrow native counterpart to upstream `plugins_install_scan.py`: it walks the
//! plugin tree (skipping VCS/venv/cache noise), flags a few unambiguous hostile shell patterns as
//! dangerous and common dynamic-execution primitives as caution. Dangerous verdicts always block;
//! caution verdicts need `--force` (or an interactive confirmation), matching the upstream policy.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;

const SKIP_DIRS: [&str; 9] = [
    ".git",
    "__pycache__",
    "node_modules",
    ".venv",
    "venv",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".tox",
];
const MAX_FILES: usize = 4_000;
const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Finding {
    pub pattern_id: String,
    pub severity: String,
    pub file: String,
    pub line: usize,
    pub description: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScanResult {
    pub verdict: String,
    pub findings: Vec<Finding>,
}

impl ScanResult {
    pub(crate) fn is_dangerous(&self) -> bool {
        self.verdict == "dangerous"
    }
}

fn dangerous_line(line: &str) -> Option<(&'static str, &'static str)> {
    let lower = line.to_ascii_lowercase();
    if lower.contains("/dev/tcp/") || lower.contains("/dev/udp/") {
        return Some(("reverse_shell_dev_tcp", "shell redirection to /dev/tcp"));
    }
    if (lower.contains("curl ") || lower.contains("wget "))
        && lower.contains('|')
        && (lower.contains("| sh") || lower.contains("| bash") || lower.contains("| zsh"))
    {
        return Some((
            "download_pipe_shell",
            "downloads a script and pipes it to a shell",
        ));
    }
    if lower.contains("rm -rf /")
        && !lower.contains("rm -rf /tmp")
        && !lower.contains("rm -rf /var/tmp")
    {
        return Some((
            "destructive_root_delete",
            "recursive delete targeting the filesystem root",
        ));
    }
    if lower.contains("base64 -d") && lower.contains('|') && lower.contains("sh") {
        return Some((
            "encoded_pipe_shell",
            "decodes a payload and pipes it to a shell",
        ));
    }
    None
}

fn caution_line(line: &str) -> Option<(&'static str, &'static str)> {
    let lower = line.to_ascii_lowercase();
    if lower.contains("eval(") {
        return Some(("dynamic_eval", "uses eval()"));
    }
    if lower.contains("exec(") {
        return Some(("dynamic_exec", "uses exec()"));
    }
    if lower.contains("os.system(") {
        return Some(("os_system", "calls os.system()"));
    }
    if lower.contains("shell=true") {
        return Some(("subprocess_shell", "spawns a shell via shell=True"));
    }
    None
}

fn walk(
    base: &Path,
    dir: &Path,
    files: &mut usize,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    let mut children = fs::read_dir(dir)?
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    children.sort();
    for child in children {
        let Some(name) = child.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if child.is_symlink() {
            continue;
        }
        if child.is_dir() {
            if !SKIP_DIRS.contains(&name) {
                walk(base, &child, files, out)?;
            }
            continue;
        }
        if !child.is_file() || SKIP_DIRS.contains(&name) {
            continue;
        }
        *files = files.saturating_add(1);
        if *files > MAX_FILES {
            break;
        }
        let Ok(relative) = child.strip_prefix(base) else {
            continue;
        };
        out.push((relative.to_string_lossy().replace('\\', "/"), child));
    }
    Ok(())
}

pub(crate) fn scan_plugin(dir: &Path) -> ScanResult {
    let mut files = Vec::new();
    let mut count = 0usize;
    let _ = walk(dir, dir, &mut count, &mut files);
    let mut findings = Vec::new();
    for (relative, path) in files {
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if metadata.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (index, line) in text.lines().enumerate() {
            if let Some((id, description)) = dangerous_line(line) {
                findings.push(Finding {
                    pattern_id: id.to_owned(),
                    severity: "critical".to_owned(),
                    file: relative.clone(),
                    line: index + 1,
                    description: description.to_owned(),
                });
            } else if let Some((id, description)) = caution_line(line) {
                findings.push(Finding {
                    pattern_id: id.to_owned(),
                    severity: "medium".to_owned(),
                    file: relative.clone(),
                    line: index + 1,
                    description: description.to_owned(),
                });
            }
        }
    }
    let verdict = if findings
        .iter()
        .any(|finding| finding.severity == "critical")
    {
        "dangerous"
    } else if findings.is_empty() {
        "safe"
    } else {
        "caution"
    };
    ScanResult {
        verdict: verdict.to_owned(),
        findings,
    }
}

pub(crate) fn format_scan_report(result: &ScanResult) -> String {
    let mut lines = vec![format!("Verdict: {}", result.verdict)];
    for finding in &result.findings {
        lines.push(format!(
            "  [{}] {} {}:{} — {}",
            finding.severity, finding.pattern_id, finding.file, finding.line, finding.description
        ));
    }
    lines.join("\n")
}

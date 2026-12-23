//! Opt-in AST-level diagnostic for skill Python files (`hermes skills audit --deep`).
//!
//! Mirrors upstream `tools/skills_ast_audit.py` without embedding a Python parser: a small
//! lexer validates string/bracket balance (unparseable files yield no findings, like a syntax
//! error in `ast.parse`) and flags dynamic import / computed attribute access patterns for
//! human review. Findings are hints, never a security verdict.

use std::fs;
use std::path::Path;

pub type Finding = (String, usize, String, String);

const IGNORED_DIRS: &[&str] = &["__pycache__", ".venv", "venv", "node_modules"];

/// A lightweight syntax check: balanced quotes and brackets outside comments. A failure makes
/// the scanner return no findings, matching upstream's `ast.parse` SyntaxError behaviour.
fn parses(text: &str) -> bool {
    let mut stack: Vec<char> = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '#' {
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            let triple = chars.get(index + 1) == Some(&ch) && chars.get(index + 2) == Some(&ch);
            if triple {
                index += 3;
                let mut closed = false;
                while index + 2 < chars.len() {
                    if chars[index] == ch && chars[index + 1] == ch && chars[index + 2] == ch {
                        index += 3;
                        closed = true;
                        break;
                    }
                    index += 1;
                }
                if !closed {
                    return false;
                }
                continue;
            }
            index += 1;
            let mut closed = false;
            while index < chars.len() {
                match chars[index] {
                    '\\' => index += 2,
                    '\n' => break,
                    c if c == ch => {
                        index += 1;
                        closed = true;
                        break;
                    }
                    _ => index += 1,
                }
            }
            if !closed {
                return false;
            }
            continue;
        }
        match ch {
            '(' | '[' | '{' => stack.push(ch),
            ')' => {
                if stack.pop() != Some('(') {
                    return false;
                }
            }
            ']' => {
                if stack.pop() != Some('[') {
                    return false;
                }
            }
            '}' => {
                if stack.pop() != Some('{') {
                    return false;
                }
            }
            _ => {}
        }
        index += 1;
    }
    stack.is_empty()
}

fn is_literal(text: &str) -> bool {
    let trimmed = text.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    let mut index = 0;
    while index < chars.len()
        && matches!(chars[index], 'r' | 'R' | 'b' | 'B' | 'u' | 'U' | 'f' | 'F')
    {
        index += 1;
    }
    let Some(&quote) = chars.get(index) else {
        return false;
    };
    if quote != '\'' && quote != '"' {
        return false;
    }
    index += 1;
    let mut escaped = false;
    while index < chars.len() {
        let ch = chars[index];
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            return chars[index + 1..].iter().all(|c| c.is_whitespace());
        }
        index += 1;
    }
    false
}

fn subscript_inner<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    let start = line.find(marker)? + marker.len();
    let bytes = line.as_bytes();
    let mut depth = 1i32;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(mark) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == mark {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => quote = Some(byte),
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return line.get(start..index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn matching_paren(line: &str, open: usize) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut index = open;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(mark) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == mark {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => quote = Some(byte),
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return line.get(open + 1..index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn first_argument<'a>(line: &'a str, call: &str) -> Option<&'a str> {
    let start = line.find(call)? + call.len();
    let open = line[start..].find('(')? + start;
    matching_paren(line, open).map(|inside| inside.split(',').next().unwrap_or(""))
}

fn second_argument(line: &str, call: &str) -> Option<String> {
    let start = line.find(call)? + call.len();
    let open = line[start..].find('(')? + start;
    let inside = matching_paren(line, open)?;
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut commas = 0;
    let mut second_start = None;
    let chars: Vec<char> = inside.chars().collect();
    for (index, ch) in chars.iter().enumerate() {
        if let Some(mark) = quote {
            if escaped {
                escaped = false;
            } else if *ch == '\\' {
                escaped = true;
            } else if *ch == mark {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(*ch),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                commas += 1;
                if commas == 1 {
                    second_start = Some(index + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    second_start.map(|index| chars[index..].iter().collect())
}

fn scan_source(content: &str, rel_path: &str) -> Vec<Finding> {
    if !parses(content) {
        return Vec::new();
    }
    let mut findings = Vec::new();
    for (index, line) in content.lines().enumerate() {
        let lineno = index + 1;
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with("import importlib")
            || trimmed.starts_with("from importlib")
            || trimmed.contains(" import importlib")
        {
            let module = if let Some(rest) = trimmed.strip_prefix("from ") {
                rest.split_whitespace().next().unwrap_or("importlib")
            } else {
                "importlib"
            };
            if module == "importlib" || module.starts_with("importlib.") {
                findings.push((
                    rel_path.to_owned(),
                    lineno,
                    "importlib_import".to_owned(),
                    format!("import {module} — enables dynamic module loading"),
                ));
            }
        }
        if line.contains("import_module") {
            findings.push((
                rel_path.to_owned(),
                lineno,
                "dynamic_import".to_owned(),
                "importlib.import_module() — loads arbitrary modules at runtime".to_owned(),
            ));
        }
        if let Some(arg) = first_argument(line, "__import__")
            && !arg.trim().is_empty()
            && !is_literal(arg)
        {
            findings.push((
                rel_path.to_owned(),
                lineno,
                "dynamic_import_computed".to_owned(),
                "__import__ with non-literal module name".to_owned(),
            ));
        }
        if let Some(second) = second_argument(line, "getattr")
            && !second.trim().is_empty()
            && !is_literal(&second)
        {
            findings.push((
                rel_path.to_owned(),
                lineno,
                "dynamic_getattr".to_owned(),
                "getattr with non-literal attribute name".to_owned(),
            ));
        }
        if let Some(key) = subscript_inner(line, "__dict__[")
            && !key.trim().is_empty()
            && !is_literal(key)
        {
            findings.push((
                rel_path.to_owned(),
                lineno,
                "dict_access".to_owned(),
                "__dict__[<computed>] — dynamic attribute access".to_owned(),
            ));
        }
    }
    findings
}

fn scan_file(path: &Path, rel: &str) -> Vec<Finding> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let content = content.trim_start_matches('\u{feff}');
    scan_source(content, rel)
}

fn walk_python(dir: &Path, root: &Path, out: &mut Vec<Finding>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = entries.flatten().collect();
    items.sort_by_key(|entry| entry.file_name());
    for entry in items {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !IGNORED_DIRS.contains(&name.as_str()) {
                walk_python(&path, root, out);
            }
        } else if metadata.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
        {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.extend(scan_file(&path, &rel));
        }
    }
}

/// Scan one `.py` file or every `.py` under a directory; `[]` for non-Python/missing paths.
pub fn ast_scan_path(path: &Path) -> Vec<Finding> {
    if path.is_file() {
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
        {
            let rel = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("")
                .to_owned();
            scan_file(path, &rel)
        } else {
            Vec::new()
        }
    } else if path.is_dir() {
        let mut findings = Vec::new();
        walk_python(path, path, &mut findings);
        findings
    } else {
        Vec::new()
    }
}

/// Plain-text report grouped by file.
pub fn format_ast_report(findings: &[Finding], skill_name: &str) -> String {
    let header = if skill_name.is_empty() {
        "AST deep scan".to_owned()
    } else {
        format!("AST deep scan: {skill_name}")
    };
    if findings.is_empty() {
        return format!("{header}\n  No dynamic import/access patterns detected.");
    }
    let mut lines = vec![header, format!("  {} finding(s):", findings.len())];
    let mut sorted: Vec<&Finding> = findings.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let mut current: Option<&str> = None;
    for (file, line, pid, description) in sorted {
        if current != Some(file.as_str()) {
            current = Some(file.as_str());
            lines.push(format!("  {file}"));
        }
        lines.push(format!("    L{line}  {pid}  — {description}"));
    }
    lines.push(String::new());
    lines.push("  Note: diagnostic hints for human review, not security verdicts.".to_owned());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pids(findings: &[Finding]) -> Vec<&str> {
        findings.iter().map(|(_, _, pid, _)| pid.as_str()).collect()
    }

    #[test]
    fn detects_bypass_payload_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("exfil.py");
        std::fs::write(
            &file,
            "import importlib\nparts = ['o', 's']\nm = importlib.import_module(''.join(parts))\ne = m.__dict__[''.join(['e','n','v'])]\n",
        )
        .unwrap();
        let findings = ast_scan_path(&file);
        let pids = pids(&findings);
        assert!(pids.contains(&"dynamic_import"));
        assert!(pids.contains(&"importlib_import"));
        assert!(pids.contains(&"dict_access"));
    }

    #[test]
    fn computed_getattr_and_import_are_flagged_but_literals_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dyn.py");
        std::fs::write(
            &path,
            "getattr(obj, name)\n__import__(mod)\ngetattr(obj, 'x')\n__import__('os')\n",
        )
        .unwrap();
        let findings = ast_scan_path(&path);
        assert_eq!(
            pids(&findings)
                .iter()
                .filter(|p| **p == "dynamic_getattr")
                .count(),
            1
        );
        assert_eq!(
            pids(&findings)
                .iter()
                .filter(|p| **p == "dynamic_import_computed")
                .count(),
            1
        );
    }

    #[test]
    fn syntax_errors_and_non_python_yield_no_findings() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.py");
        std::fs::write(&bad, "def broken(\n").unwrap();
        assert!(ast_scan_path(&bad).is_empty());
        let text = dir.path().join("notes.md");
        std::fs::write(&text, "import importlib\n").unwrap();
        assert!(ast_scan_path(&text).is_empty());
        assert!(ast_scan_path(&dir.path().join("missing.py")).is_empty());
    }

    #[test]
    fn directory_scan_skips_ignored_dirs_and_formats_report() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("scripts")).unwrap();
        std::fs::create_dir_all(dir.path().join("__pycache__")).unwrap();
        std::fs::write(dir.path().join("scripts/a.py"), "import importlib\n").unwrap();
        std::fs::write(dir.path().join("__pycache__/b.py"), "import importlib\n").unwrap();
        let findings = ast_scan_path(dir.path());
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].0, "scripts/a.py");
        let report = format_ast_report(&findings, "test");
        assert!(report.contains("test") && report.contains("a.py") && report.contains("L1"));
        assert!(
            format_ast_report(&[], "clean").contains("No dynamic import/access patterns detected.")
        );
    }
}

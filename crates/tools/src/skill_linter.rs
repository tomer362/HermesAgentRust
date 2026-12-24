//! Advisory authoring linter for SKILL.md files and skill packages.
//!
//! Ports upstream `tools/skill_linter.py`. Hard validation stays in `skill_manage`; findings
//! returned here are advisory (`error` / `warning`) and never block a write on their own.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::skills_tool::yaml_to_json;

pub const ERROR: &str = "error";
pub const WARNING: &str = "warning";
pub const DEFAULT_DESCRIPTION_LIMIT: usize = 60;

const MARKETING_WORDS: &[&str] = &[
    "powerful",
    "comprehensive",
    "seamless",
    "advanced",
    "cutting-edge",
    "state-of-the-art",
    "revolutionary",
    "robust",
];
const SHELL_UTIL_TO_TOOL: &[(&str, &str)] = &[
    ("grep", "search_files"),
    ("rg", "search_files"),
    ("cat", "read_file"),
    ("head", "read_file"),
    ("tail", "read_file"),
    ("sed", "patch"),
    ("awk", "patch"),
    ("find", "search_files (target='files')"),
    ("ls", "search_files (target='files')"),
];
const POSIX_PRIMITIVES: &[&str] = &[
    "fcntl",
    "termios",
    "os.setsid",
    "signal.SIGKILL",
    "osascript",
    "/proc/",
    "apt-get",
    "systemctl",
];
const FORBIDDEN_FILES: &[&str] = &[
    "README.md",
    "CHANGELOG.md",
    "install.sh",
    ".env",
    ".env.example",
    ".gitignore",
];
const EXPECTED_SECTIONS: &[&str] = &["When to Use", "When to use"];
const INCIDENT_REF_MIN: usize = 4;
const INCIDENT_REF_PER_KCHAR: f64 = 0.5;
pub const MAX_REFERENCE_FILES: usize = 60;
pub const BODY_SOFT_BUDGET_CHARS: usize = 24_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LintFinding {
    pub severity: String,
    pub rule: String,
    pub message: String,
}

impl LintFinding {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "severity": self.severity,
            "rule": self.rule,
            "message": self.message,
        })
    }

    fn error(rule: &str, message: impl Into<String>) -> Self {
        Self {
            severity: ERROR.to_owned(),
            rule: rule.to_owned(),
            message: message.into(),
        }
    }

    fn warn(rule: &str, message: impl Into<String>) -> Self {
        Self {
            severity: WARNING.to_owned(),
            rule: rule.to_owned(),
            message: message.into(),
        }
    }
}

fn fenced_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)```.*?```").expect("fence regex"))
}

fn frontmatter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)^---\s*\n(.*?)\n---\s*\n?(.*)$").expect("frontmatter regex"))
}

fn split_frontmatter(content: &str) -> (Map<String, Value>, String) {
    let content = content.trim_start_matches('\u{feff}');
    let Some(captures) = frontmatter_re().captures(content) else {
        return (Map::new(), content.to_owned());
    };
    let yaml = captures.get(1).map_or("", |m| m.as_str());
    let body = captures.get(2).map_or("", |m| m.as_str()).to_owned();
    let map = match yaml_to_json(yaml) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    (map, body)
}

fn string_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn trim_quotes(text: &str) -> String {
    text.trim().trim_matches(['\'', '"']).to_owned()
}

fn valid_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_-]*$").expect("name regex"))
}

fn strip_code_blocks(body: &str) -> String {
    fenced_code_re().replace_all(body, "").into_owned()
}

fn check_frontmatter(
    frontmatter: &Map<String, Value>,
    skill_dir: Option<&Path>,
    desc_limit: usize,
) -> Vec<LintFinding> {
    let mut out = Vec::new();
    let name = frontmatter
        .get("name")
        .map(string_value)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !name.is_empty() && !valid_name_re().is_match(&name) {
        out.push(LintFinding::error(
            "name-format",
            format!(
                "name '{name}' must be lowercase letters, digits, hyphens, and underscores only."
            ),
        ));
    }
    if let Some(dir) = skill_dir
        && !name.is_empty()
        && dir.file_name().and_then(|n| n.to_str()) != Some(name.as_str())
    {
        out.push(LintFinding::error(
            "name-dir-mismatch",
            format!(
                "frontmatter name '{name}' does not match directory '{}'; they must be identical.",
                dir.file_name().and_then(|n| n.to_str()).unwrap_or("")
            ),
        ));
    }
    let desc = frontmatter
        .get("description")
        .map(|value| trim_quotes(&string_value(value)))
        .unwrap_or_default();
    if desc.chars().count() > desc_limit {
        out.push(LintFinding::warn(
            "description-length",
            format!(
                "description is {} chars; the skill index shows {desc_limit} and clips the rest, losing routing signal. Keep it to one sentence.",
                desc.chars().count()
            ),
        ));
    }
    let lowered = desc.to_lowercase();
    let hits: Vec<&str> = MARKETING_WORDS
        .iter()
        .copied()
        .filter(|word| {
            let pattern = format!(r"\b{}\b", regex::escape(word));
            Regex::new(&pattern).is_ok_and(|re| re.is_match(&lowered))
        })
        .collect();
    if !hits.is_empty() {
        out.push(LintFinding::warn(
            "description-marketing",
            format!("description contains marketing words {hits:?}; state the capability, not adjectives."),
        ));
    }
    for key in ["version", "author", "license"] {
        if !frontmatter.contains_key(key) {
            out.push(LintFinding::warn(
                "missing-metadata",
                format!("frontmatter is missing '{key}'; every peer skill has it."),
            ));
        }
    }
    let hermes_meta = frontmatter
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|metadata| metadata.get("hermes"))
        .and_then(Value::as_object);
    match hermes_meta {
        None => out.push(LintFinding::warn(
            "missing-metadata",
            "frontmatter is missing metadata.hermes.{tags, related_skills}.",
        )),
        Some(hermes) if !hermes.contains_key("tags") => out.push(LintFinding::warn(
            "missing-metadata",
            "metadata.hermes.tags is missing.",
        )),
        _ => {}
    }
    let author = frontmatter
        .get("author")
        .map(|value| string_value(value).trim().to_owned())
        .unwrap_or_default();
    if !author.is_empty()
        && matches!(
            author.to_lowercase().as_str(),
            "hermes" | "agent" | "hermes agent"
        )
        && author != "Hermes Agent"
    {
        out.push(LintFinding::warn(
            "author-caps",
            format!("author '{author}' should be 'Hermes Agent' (proper caps) or a real contributor name."),
        ));
    }
    if let Some(platforms) = frontmatter.get("platforms").filter(|value| match value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        _ => true,
    }) {
        let valid = ["linux", "macos", "windows", "darwin"];
        let items: Vec<String> = match platforms {
            Value::Array(items) => items.iter().map(string_value).collect(),
            other => vec![string_value(other)],
        };
        let bad: Vec<String> = items
            .iter()
            .filter(|p| !valid.contains(&p.trim().to_lowercase().as_str()))
            .cloned()
            .collect();
        if !bad.is_empty() {
            out.push(LintFinding::warn(
                "platforms-value",
                format!(
                    "platforms contains unrecognized value(s) {bad:?}; expected a subset of [\"darwin\", \"linux\", \"macos\", \"windows\"]."
                ),
            ));
        }
    }
    out
}

fn check_body(body: &str, skill_dir: Option<&Path>) -> Vec<LintFinding> {
    let mut out = Vec::new();
    let length = body.chars().count();
    if length > BODY_SOFT_BUDGET_CHARS {
        out.push(LintFinding::warn(
            "oversized-body",
            format!(
                "SKILL.md body is {length} chars (~{} tokens); skill_view loads all of it and it stays in context for every later call of the session. Keep the always-on rules here (~200 lines) and move topic depth into references/<topic>.md, linked from the body.",
                length / 4
            ),
        ));
    }
    let prose = strip_code_blocks(body);
    for (util, tool) in SHELL_UTIL_TO_TOOL {
        let needle = format!("`{util}`");
        if prose.contains(&needle) {
            out.push(LintFinding::warn(
                "shell-utility-reference",
                format!("prose references `{util}`; name the native tool `{tool}` instead."),
            ));
        }
    }
    let has_section = EXPECTED_SECTIONS.iter().any(|section| {
        Regex::new(&format!(r"(?m)^#+\s+{}", regex::escape(section)))
            .is_ok_and(|re| re.is_match(body))
    });
    if !has_section {
        out.push(LintFinding::warn(
            "missing-section",
            "no '## When to Use' section found; skills need explicit trigger conditions near the top.",
        ));
    }
    let ref_pattern =
        Regex::new(r"(?:^|[^\w/])#\d{3,6}\b|\b(?:PR|issue)\s*#?\d{3,6}\b").expect("incident regex");
    let refs = ref_pattern.find_iter(&prose).count();
    let density = refs as f64 / (prose.chars().count().max(1) as f64) * 1000.0;
    if refs >= INCIDENT_REF_MIN && density >= INCIDENT_REF_PER_KCHAR {
        out.push(LintFinding::warn(
            "incident-log-shape",
            format!(
                "{refs} PR/issue references in prose; write the generalizable rule + why and drop the incident numbers — the rule must stand without the story."
            ),
        ));
    }
    let Some(dir) = skill_dir else {
        return out;
    };
    let link_re = Regex::new(r"(references|templates|assets)/[\w./-]+").expect("link regex");
    let mut seen = std::collections::BTreeSet::new();
    for mat in link_re.find_iter(body) {
        let rel = mat.as_str();
        if rel.contains('*') || rel.ends_with('/') || !seen.insert(rel.to_owned()) {
            continue;
        }
        if !dir.join(rel).exists() {
            out.push(LintFinding::warn(
                "dangling-reference",
                format!(
                    "body references '{rel}' but that file does not exist in the skill directory."
                ),
            ));
        }
    }
    out
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 16 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            walk_files(&path, out, depth + 1);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

fn check_files(frontmatter: &Map<String, Value>, skill_dir: &Path) -> Vec<LintFinding> {
    let mut out = Vec::new();
    let scripts_dir = skill_dir.join("scripts");
    let has_platforms = frontmatter
        .get("platforms")
        .is_some_and(|value| match value {
            Value::Null => false,
            Value::String(text) => !text.trim().is_empty(),
            Value::Array(items) => !items.is_empty(),
            _ => true,
        });
    if !has_platforms && scripts_dir.is_dir() {
        let mut scripts = Vec::new();
        walk_files(&scripts_dir, &mut scripts, 0);
        let mut offenders: Vec<String> = Vec::new();
        for script in scripts {
            let suffix = script
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !matches!(suffix.as_str(), "py" | "sh" | "bash") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&script) else {
                continue;
            };
            let hit: Vec<&str> = POSIX_PRIMITIVES
                .iter()
                .copied()
                .filter(|primitive| text.contains(primitive))
                .collect();
            if !hit.is_empty() {
                let name = script.file_name().and_then(|n| n.to_str()).unwrap_or("");
                offenders.push(format!("{name}: {hit:?}"));
            }
        }
        if !offenders.is_empty() {
            out.push(LintFinding::warn(
                "platforms-gating",
                format!(
                    "scripts use POSIX-only primitives ({}) but no 'platforms:' frontmatter is declared. Fix cross-platform or gate with platforms: [linux, macos].",
                    offenders.join("; ")
                ),
            ));
        }
    }
    for name in FORBIDDEN_FILES {
        if skill_dir.join(name).exists() {
            out.push(LintFinding::warn(
                "forbidden-file",
                format!(
                    "skill ships '{name}'; skills should not include scaffolding/config files."
                ),
            ));
        }
    }
    let refs_dir = skill_dir.join("references");
    if refs_dir.is_dir() {
        let mut paths = Vec::new();
        walk_files(&refs_dir, &mut paths, 0);
        let count = paths
            .iter()
            .filter(|path| {
                path.extension().and_then(|ext| ext.to_str()) == Some("md")
                    && !path
                        .components()
                        .any(|part| part.as_os_str().to_string_lossy().starts_with('_'))
            })
            .count();
        if count > MAX_REFERENCE_FILES {
            out.push(LintFinding::warn(
                "references-sprawl",
                format!(
                    "{count} files under references/; that is a per-session log, not topical depth. Merge same-topic files into one rule set and drop incident narration."
                ),
            ));
        }
    }
    out
}

/// Lint raw SKILL.md content. `skill_dir` enables on-disk checks (name/dir match, dangling
/// links, POSIX gating, forbidden files); without it only content checks run.
pub fn lint_content(
    content: &str,
    skill_dir: Option<&Path>,
    desc_limit: usize,
) -> Vec<LintFinding> {
    let (frontmatter, body) = split_frontmatter(content);
    let mut findings = check_frontmatter(&frontmatter, skill_dir, desc_limit);
    findings.extend(check_body(&body, skill_dir));
    if let Some(dir) = skill_dir {
        findings.extend(check_files(&frontmatter, dir));
    }
    findings
}

/// Lint a SKILL.md file on disk with all on-disk checks enabled.
pub fn lint_skill(skill_md_path: &Path, desc_limit: usize) -> Vec<LintFinding> {
    let bytes = fs::read(skill_md_path).unwrap_or_default();
    let content = String::from_utf8_lossy(&bytes);
    lint_content(&content, skill_md_path.parent(), desc_limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAN: &str = "---\nname: my-skill\ndescription: Search arXiv papers by keyword, author, or ID.\nversion: 1.0.0\nauthor: Hermes Agent\nlicense: MIT\nmetadata:\n  hermes:\n    tags: [arxiv, research]\n    related_skills: []\n---\n\n# My Skill\n\n## Overview\nDoes a thing.\n\n## When to Use\n- When the user wants X.\n\n## Procedure\n1. Use `read_file` to load it.\n";

    fn rules(findings: &[LintFinding]) -> Vec<&str> {
        findings
            .iter()
            .map(|finding| finding.rule.as_str())
            .collect()
    }

    #[test]
    fn clean_skill_has_no_findings() {
        assert_eq!(
            lint_content(CLEAN, None, DEFAULT_DESCRIPTION_LIMIT),
            Vec::new()
        );
    }

    #[test]
    fn frontmatter_rules_flag_description_metadata_and_author() {
        let long = CLEAN.replace(
            "Search arXiv papers by keyword, author, or ID.",
            &"x".repeat(80),
        );
        let findings = lint_content(&long, None, DEFAULT_DESCRIPTION_LIMIT);
        assert!(rules(&findings).contains(&"description-length"));
        assert!(findings.iter().all(|f| f.severity == WARNING));

        let marketing = CLEAN.replace(
            "Search arXiv papers by keyword, author, or ID.",
            "A powerful comprehensive tool.",
        );
        assert!(rules(&lint_content(&marketing, None, 60)).contains(&"description-marketing"));

        let bare = "---\nname: bare-skill\ndescription: Does a thing briefly.\n---\n\n# Bare\n\n## When to Use\n- now\n";
        assert!(rules(&lint_content(bare, None, 60)).contains(&"missing-metadata"));

        let caps = CLEAN.replace("author: Hermes Agent", "author: hermes agent");
        assert!(rules(&lint_content(&caps, None, 60)).contains(&"author-caps"));

        let bad_platform = CLEAN.replace(
            "version: 1.0.0",
            "version: 1.0.0\nplatforms: [linux, solaris]",
        );
        assert!(rules(&lint_content(&bad_platform, None, 60)).contains(&"platforms-value"));

        let bad_name = CLEAN.replace("name: my-skill", "name: My_Skill!");
        let findings = lint_content(&bad_name, None, 60);
        assert!(
            findings
                .iter()
                .any(|f| f.rule == "name-format" && f.severity == ERROR)
        );
    }

    #[test]
    fn body_rules_skip_fenced_code_and_detect_incident_logs() {
        let grep = CLEAN.replace("Use `read_file` to load it.", "Use `grep` to find it.");
        assert!(rules(&lint_content(&grep, None, 60)).contains(&"shell-utility-reference"));
        let fenced = format!("{CLEAN}\n```bash\ngrep -r foo .\n```\n");
        assert!(!rules(&lint_content(&fenced, None, 60)).contains(&"shell-utility-reference"));
        let missing = CLEAN.replace("## When to Use\n- When the user wants X.\n", "");
        assert!(rules(&lint_content(&missing, None, 60)).contains(&"missing-section"));
        let log = CLEAN.replace(
            "1. Use `read_file` to load it.",
            "In #12345 the watcher died; #23456 was the same; see PR #34567 and issue #45678 for the fix.",
        );
        assert!(rules(&lint_content(&log, None, 60)).contains(&"incident-log-shape"));
        let rule = CLEAN.replace(
            "1. Use `read_file` to load it.",
            "Launch the watcher from a directory that outlives the watch; a deleted cwd reads as a stall.",
        );
        assert!(!rules(&lint_content(&rule, None, 60)).contains(&"incident-log-shape"));
    }

    #[test]
    fn filesystem_checks_cover_dangling_links_posix_forbidden_and_sprawl() {
        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join("my-skill");
        std::fs::create_dir_all(skill.join("references")).unwrap();
        std::fs::create_dir_all(skill.join("scripts")).unwrap();
        std::fs::write(skill.join("README.md"), "# readme").unwrap();
        std::fs::write(skill.join("scripts/run.py"), "import fcntl\n").unwrap();
        let content = format!("{CLEAN}\nSee references/missing.md for detail.\n");
        let findings = lint_content(&content, Some(&skill), 60);
        let names = rules(&findings);
        assert!(names.contains(&"dangling-reference"));
        assert!(names.contains(&"platforms-gating"));
        assert!(names.contains(&"forbidden-file"));
        // Present reference and platforms field clear both.
        std::fs::write(skill.join("references/detail.md"), "x").unwrap();
        let with_platforms = CLEAN.replace(
            "version: 1.0.0",
            "version: 1.0.0\nplatforms: [linux, macos]",
        ) + "\nSee references/detail.md for detail.\n";
        let findings = lint_content(&with_platforms, Some(&skill), 60);
        assert!(!rules(&findings).contains(&"dangling-reference"));
        assert!(!rules(&findings).contains(&"platforms-gating"));

        let mismatch = tempfile::tempdir().unwrap();
        let other = mismatch.path().join("actual-dir");
        std::fs::create_dir_all(&other).unwrap();
        assert!(rules(&lint_content(CLEAN, Some(&other), 60)).contains(&"name-dir-mismatch"));

        let sprawl = tempfile::tempdir().unwrap();
        let refs = sprawl.path().join("references");
        std::fs::create_dir_all(&refs).unwrap();
        for index in 0..=MAX_REFERENCE_FILES {
            std::fs::write(refs.join(format!("note-{index}.md")), "x").unwrap();
        }
        assert!(
            rules(&lint_content(CLEAN, Some(sprawl.path()), 60)).contains(&"references-sprawl")
        );
    }

    #[test]
    fn oversized_body_and_lint_skill_disk_entry() {
        let filler = "- Prefer the native tool; the shell path loses the structured result.\n";
        let over = format!(
            "{CLEAN}{}",
            filler.repeat(BODY_SOFT_BUDGET_CHARS / filler.len() + 1)
        );
        let findings = lint_content(&over, None, 60);
        assert!(
            findings
                .iter()
                .any(|f| f.rule == "oversized-body" && f.severity == WARNING)
        );

        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join("my-skill");
        std::fs::create_dir_all(&skill).unwrap();
        let md = skill.join("SKILL.md");
        std::fs::write(&md, CLEAN).unwrap();
        assert_eq!(lint_skill(&md, 60), Vec::new());
    }
}

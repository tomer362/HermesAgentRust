//! Model-facing `skill_manage` tool.
//!
//! Mirrors upstream `tools/skill_manager_tool.py`, `skill_manager_batch.py` and the skill
//! half of `approval/write_approval.py`: the advertised call is an `operations` array that
//! applies atomically (every touched skill is snapshotted and restored on failure), the
//! legacy flat single-operation shape is still accepted, and `delete` must be the sole op.
//!
//! Every filesystem access goes through `cap-std` directory handles that never follow
//! symlinks, so a poisoned skill tree cannot redirect a write, read or delete outside the
//! skill. Writes land through a temporary file and a rename. Curator guards (user lock,
//! background ownership/pin/external/consolidation delete guards and read-before-write), the
//! advisory linter, the `skills_guard` threat/credential scan, `skills.create_dir`, external
//! skill roots, usage telemetry and the per-mutation audit ledger are wired in here. The
//! `/skills pending|approve|reject|diff` review of staged writes lives in `skill_review`
//! and replays through [`SkillManage::apply_pending`]. Parity notes:
//! `docs/parity/SKILLS_CURATOR_GUARD_PARITY.md`.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::skill_ledger;
use crate::skill_linter;
use crate::skill_lock;
use crate::skill_usage;
use crate::skills_guard;
use crate::skills_tool::{
    J, SkillsTool, clip_description, render, truthy, value_text, yaml_to_json,
};

pub const TOOL: &str = "skill_manage";

const MAX_NAME_LENGTH: usize = 64;
const MAX_DESCRIPTION_LENGTH: usize = 1024;
const MAX_SKILL_CONTENT_CHARS: usize = 100_000;
const MAX_SKILL_FILE_BYTES: usize = 1_048_576;
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
const ALLOWED_SUBDIRS: [&str; 4] = ["assets", "references", "scripts", "templates"];
const BATCH_MAX_OPS: usize = 20;
const BATCH_ACTIONS: [&str; 4] = ["create", "patch", "remove_file", "write_file"];
const NAME_RULE: &str = "Use lowercase letters, numbers, hyphens, dots, and underscores.";
const SYMLINK_ESCAPE: &str = "Path escapes allowed directory: symbolic links are not followed";
const PATCH_NEEDS_OLD_STRING: &str = "old_string is required for 'patch' and must be the EXACT text currently in the file. Read the target file first (read_file on the skill's SKILL.md, or the file named by file_path) and copy the snippet verbatim, then retry 'patch'. Do NOT fall back to action='write_file' — that rewrites the entire file and destroys unrelated content.";
const PATCH_NEEDS_NEW_STRING: &str =
    "new_string is required for 'patch'. Use an empty string to delete matched text.";
const PATCH_EITHER_OR: &str = "Pass EITHER content (full SKILL.md rewrite) OR old_string/new_string (targeted replacement), not both.";
const TRUTHY_STRINGS: [&str; 7] = ["on", "true", "yes", "1", "approve", "enabled", "enable"];

type Pairs = Vec<(String, J)>;
type Reply = Result<Pairs, Pairs>;

fn pair(key: &str, value: J) -> (String, J) {
    (key.to_owned(), value)
}

fn text(value: impl Into<String>) -> J {
    J::S(value.into())
}

/// Upstream `_refusal`: `{"success": false, "error": ...}` plus extras.
fn refusal(message: impl Into<String>) -> Pairs {
    vec![pair("success", J::B(false)), pair("error", text(message))]
}

/// Upstream `tool_error(message, success=False)`: the error key comes first.
fn tool_error(message: impl Into<String>) -> Pairs {
    vec![pair("error", text(message)), pair("success", J::B(false))]
}

fn done(pairs: Pairs) -> String {
    render(J::M(pairs))
}

fn commas(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn clip(source: &str, limit: usize, ellipsis: &str) -> String {
    if source.chars().count() > limit {
        format!(
            "{}{ellipsis}",
            source.chars().take(limit).collect::<String>()
        )
    } else {
        source.to_owned()
    }
}

fn description_text(limit: usize) -> String {
    format!(
        "Create, update or delete skills: your procedural memory for recurring tasks. The operations apply atomically — any failure rolls every touched skill back. Ops: create (lands in the profile's skills directory or configured skills.create_dir; must precede that skill's other ops), patch (targeted old_string/new_string fix — preferred), write_file/remove_file (supporting files), delete (sole op only). Existing skills are modified wherever they live. Description: max {limit} chars, 'Use when <trigger>. <behavior>.', never the category name (the index shows it). Write lessons, not logs: imperative rule + why, no PR numbers/dates/incident narration, one rule per lesson, references/ named by topic (extend before adding). skill_view() shows format conventions."
    )
}

fn op_schema(action: &str, properties: Value, required: &[&str]) -> Value {
    let mut all =
        json!({"name": {"type": "string"}, "action": {"type": "string", "enum": [action]}});
    if let (Some(base), Some(extra)) = (all.as_object_mut(), properties.as_object()) {
        base.extend(extra.clone());
    }
    let mut needed = vec!["name", "action"];
    needed.extend_from_slice(required);
    json!({"type": "object", "additionalProperties": false, "properties": all, "required": needed})
}

/// The pinned `SKILL_MANAGE_SCHEMA`; the description's width follows `skills.index_desc_limit`.
pub fn definition(limit: usize) -> Value {
    let file_path = json!({"type": "string", "description": "Path RELATIVE to the skill's own directory, e.g. 'references/api.md' — no leading slash, never absolute; first segment references/, templates/, scripts/, or assets/."});
    json!({
        "name": TOOL,
        "description": description_text(limit),
        "parameters": {
            "type": "object",
            "properties": {
                "operations": {
                    "type": "array",
                    "description": "Ordered ops (a single edit is a list of one); each names its target skill (lowercase, hyphens/underscores, max 64 chars). Each action is its own shape; another action's text slot is invalid.",
                    "items": {"anyOf": [
                        op_schema("create", json!({
                            "content": {"type": "string", "description": "Full SKILL.md text (YAML frontmatter + markdown body)."},
                            "category": {"type": "string", "description": "Optional category subdir (e.g. 'devops')."}
                        }), &["content"]),
                        op_schema("patch", json!({
                            "old_string": {"type": "string", "description": "Text to find (same matching semantics as the patch tool)."},
                            "new_string": {"type": "string", "description": "Replacement; empty string deletes the match."},
                            "replace_all": {"type": "boolean", "description": "Replace all occurrences.", "default": false},
                            "file_path": {"type": "string", "description": "Optional supporting file (write_file's shape); default SKILL.md."}
                        }), &["old_string", "new_string"]),
                        op_schema("patch", json!({
                            "content": {"type": "string", "description": "Full SKILL.md rewrite (REPLACES the whole file; last resort — read it via skill_view() first)."}
                        }), &["content"]),
                        op_schema("write_file", json!({
                            "file_path": file_path,
                            "file_content": {"type": "string", "description": "Full text of the supporting file."}
                        }), &["file_path", "file_content"]),
                        op_schema("remove_file", json!({
                            "file_path": {"type": "string", "description": "Supporting file (write_file's shape)."}
                        }), &["file_path"]),
                        op_schema("delete", json!({
                            "absorbed_into": {"type": "string", "description": "Curator consolidation only: umbrella skill that absorbed this one (must exist)."}
                        }), &[]),
                    ]}
                }
            },
            "required": ["operations"]
        }
    })
}

/// One operation: the flat call shape, or one element of `operations`.
#[derive(Clone, Default)]
struct Op {
    action: String,
    name: String,
    content: Option<String>,
    category: Option<String>,
    file_path: Option<String>,
    file_content: Option<String>,
    old_string: Option<String>,
    new_string: Option<String>,
    replace_all: bool,
    absorbed_into: Option<String>,
}

impl Op {
    fn from_value(value: &Value, default_name: Option<&str>) -> Self {
        let get = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        Self {
            action: get("action").unwrap_or_default(),
            name: get("name")
                .filter(|n| !n.is_empty())
                .or_else(|| default_name.map(str::to_owned))
                .unwrap_or_default(),
            content: get("content"),
            category: get("category"),
            file_path: get("file_path"),
            file_content: get("file_content"),
            old_string: get("old_string"),
            new_string: get("new_string"),
            replace_all: value.get("replace_all").is_some_and(truthy),
            absorbed_into: get("absorbed_into"),
        }
    }

    fn non_empty(value: &Option<String>) -> bool {
        value.as_deref().is_some_and(|v| !v.is_empty())
    }

    fn payload(&self) -> Value {
        let mut map = Map::new();
        map.insert("action".into(), json!(self.action));
        map.insert("name".into(), json!(self.name));
        for (key, value) in [
            ("content", &self.content),
            ("category", &self.category),
            ("file_path", &self.file_path),
            ("file_content", &self.file_content),
            ("old_string", &self.old_string),
            ("new_string", &self.new_string),
            ("absorbed_into", &self.absorbed_into),
        ] {
            if let Some(value) = value {
                map.insert(key.into(), json!(value));
            }
        }
        if self.replace_all {
            map.insert("replace_all".into(), json!(true));
        }
        Value::Object(map)
    }

    /// Upstream `_misplaced_text_hint`: name the text slot this op filled but never reads.
    fn misplaced_hint(&self) -> String {
        let (reads, destination): (&[&str], &str) = match self.action.as_str() {
            "create" | "edit" => (&["content"], "'content'"),
            "patch" => (
                &["content", "new_string"],
                "old_string/new_string (targeted) or 'content' (full rewrite, last resort)",
            ),
            "write_file" => (&["file_content"], "'file_content'"),
            _ => return String::new(),
        };
        let stray: Vec<String> = [
            (
                "content",
                "create (and a full-rewrite patch)",
                &self.content,
            ),
            (
                "new_string",
                "a targeted patch (with old_string)",
                &self.new_string,
            ),
            ("file_content", "write_file", &self.file_content),
        ]
        .into_iter()
        .filter(|(key, _, value)| !reads.contains(key) && value.is_some())
        .map(|(key, owner, _)| format!("'{key}' (that key is for {owner})"))
        .collect();
        if stray.is_empty() {
            String::new()
        } else {
            format!(
                " Note: this op carries {} — move that text to {destination}.",
                stray.join(" and ")
            )
        }
    }

    /// Upstream `_op_shape_error`.
    fn shape_error(&self) -> Option<String> {
        let missing = |message: &str| Some(format!("{message}{}", self.misplaced_hint()));
        match self.action.as_str() {
            "create" if !Self::non_empty(&self.content) => {
                return missing(
                    "content is required for 'create'. Provide the full SKILL.md text (frontmatter + body).",
                );
            }
            "edit" if !Self::non_empty(&self.content) => {
                return missing(
                    "content is required for a full rewrite. Provide the full updated SKILL.md text.",
                );
            }
            "write_file" => {
                if !Self::non_empty(&self.file_path) {
                    return missing(
                        "file_path is required for 'write_file'. Example: 'references/api-guide.md'",
                    );
                }
                if self.file_content.is_none() {
                    return missing("file_content is required for 'write_file'.");
                }
            }
            "remove_file" if !Self::non_empty(&self.file_path) => {
                return missing("file_path is required for 'remove_file'.");
            }
            "patch" => {
                let content = Self::non_empty(&self.content);
                if content && (Self::non_empty(&self.old_string) || self.new_string.is_some()) {
                    return Some(PATCH_EITHER_OR.to_owned());
                }
                if !Self::non_empty(&self.old_string) && !content {
                    return Some(format!("{PATCH_NEEDS_OLD_STRING}{}", self.misplaced_hint()));
                }
                if !content && self.new_string.is_none() {
                    return Some(PATCH_NEEDS_NEW_STRING.to_owned());
                }
            }
            _ => {}
        }
        None
    }
}

fn valid_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

fn check_identifier(value: &str, label: &str, invalid: String) -> Option<String> {
    if value.chars().count() > MAX_NAME_LENGTH {
        return Some(format!("{label} exceeds {MAX_NAME_LENGTH} characters."));
    }
    (!valid_identifier(value)).then_some(invalid)
}

fn validate_name(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("Skill name is required.".to_owned());
    }
    check_identifier(
        name,
        "Skill name",
        format!("Invalid skill name '{name}'. {NAME_RULE} Must start with a letter or digit."),
    )
}

fn validate_category(category: Option<&str>) -> Option<String> {
    let category = category?.trim();
    if category.is_empty() {
        return None;
    }
    let invalid = format!(
        "Invalid category '{category}'. {NAME_RULE} Categories must be a single directory name."
    );
    if category.contains(['/', '\\']) {
        return Some(invalid);
    }
    check_identifier(category, "Category", invalid)
}

fn frontmatter_end() -> &'static Regex {
    static END: OnceLock<Regex> = OnceLock::new();
    END.get_or_init(|| Regex::new(r"\n---\s*\n").expect("static regex"))
}

/// Upstream `_validate_frontmatter`: the mapping, or the refusal text.
fn validate_frontmatter(content: &str) -> Result<Map<String, Value>, String> {
    if content.trim().is_empty() {
        return Err("Content cannot be empty.".to_owned());
    }
    let content = content.trim_start_matches('\u{feff}');
    if !content.starts_with("---") {
        return Err(
            "SKILL.md must start with YAML frontmatter (---). See existing skills for format."
                .to_owned(),
        );
    }
    let rest = &content[3..];
    let Some(end) = frontmatter_end().find(rest) else {
        return Err(
            "SKILL.md frontmatter is not closed. Ensure you have a closing '---' line.".to_owned(),
        );
    };
    let source = &rest[..end.start()];
    let parsed = if source.trim().is_empty() {
        Value::Null
    } else {
        yaml_to_json(source)
            .ok_or_else(|| "YAML frontmatter parse error: invalid YAML".to_owned())?
    };
    let Value::Object(map) = parsed else {
        return Err("Frontmatter must be a YAML mapping (key: value pairs).".to_owned());
    };
    for field in ["name", "description"] {
        if !map.contains_key(field) {
            return Err(format!("Frontmatter must include '{field}' field."));
        }
    }
    if value_text(&map["description"]).chars().count() > MAX_DESCRIPTION_LENGTH {
        return Err(format!(
            "Description exceeds {MAX_DESCRIPTION_LENGTH} characters."
        ));
    }
    if rest[end.end()..].trim().is_empty() {
        return Err(
            "SKILL.md must have content after the frontmatter (instructions, procedures, etc.)."
                .to_owned(),
        );
    }
    Ok(map)
}

/// Frontmatter of `content` without validation; empty when absent or unparseable.
fn lenient_frontmatter(content: &str) -> Map<String, Value> {
    let content = content.trim_start_matches('\u{feff}');
    let Some(rest) = content.strip_prefix("---") else {
        return Map::new();
    };
    let Some(end) = frontmatter_end().find(rest) else {
        return Map::new();
    };
    match yaml_to_json(&rest[..end.start()]) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn description_of(content: &str) -> Option<String> {
    let map = lenient_frontmatter(content);
    map.get("description").map(|value| {
        value_text(value)
            .trim()
            .trim_matches(['\'', '"'])
            .to_owned()
    })
}

fn description_preview(content: &str) -> String {
    let map = lenient_frontmatter(content);
    let description = map.get("description").map(value_text).unwrap_or_default();
    description.chars().take(120).collect()
}

fn validate_content_size(content: &str, label: &str) -> Option<String> {
    let chars = content.chars().count();
    (chars > MAX_SKILL_CONTENT_CHARS).then(|| {
        format!(
            "{label} content is {} characters (limit: {}). Consider splitting into a smaller SKILL.md with supporting files in references/ or templates/.",
            commas(chars),
            commas(MAX_SKILL_CONTENT_CHARS)
        )
    })
}

/// Upstream `Path(file_path).parts`.
fn path_parts(file_path: &str) -> Vec<String> {
    Path::new(file_path)
        .components()
        .filter_map(|component| match component {
            Component::RootDir => Some("/".to_owned()),
            Component::ParentDir => Some("..".to_owned()),
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            Component::CurDir | Component::Prefix(_) => None,
        })
        .collect()
}

/// Upstream `_validate_file_path`.
fn validate_file_path(file_path: &str) -> Option<String> {
    if file_path.is_empty() {
        return Some("file_path is required.".to_owned());
    }
    let parts = path_parts(file_path);
    if parts.iter().any(|part| part == "..") {
        return Some("Path traversal ('..') is not allowed.".to_owned());
    }
    if parts.last().is_some_and(|last| last == "SKILL.md") && matches!(parts.len(), 1 | 2) {
        return None;
    }
    if parts
        .first()
        .is_none_or(|first| !ALLOWED_SUBDIRS.contains(&first.as_str()))
    {
        return Some(format!(
            "File must be under one of: {}. Got: '{file_path}'",
            ALLOWED_SUBDIRS.join(", ")
        ));
    }
    if parts.len() < 2 {
        return Some(format!(
            "Provide a file path, not just a directory. Example: '{}/myfile.md'",
            parts[0]
        ));
    }
    None
}

/// Python `posixpath.normpath` for the clobber guard.
fn normpath(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|last| *last != "..") {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    if out.is_empty() {
        ".".to_owned()
    } else {
        out.join("/")
    }
}

fn base_name(name: &str) -> String {
    Path::new(name)
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            Component::ParentDir => Some("..".to_owned()),
            _ => None,
        })
        .next_back()
        .unwrap_or_default()
}

fn io_text(error: &std::io::Error) -> String {
    error.to_string()
}

/// Walk `parts` below `dir` without following symlinks, optionally creating directories.
fn walk(dir: &Dir, parts: &[String], create: bool) -> Result<Dir, String> {
    let mut current = dir.try_clone().map_err(|e| io_text(&e))?;
    for part in parts {
        match current.symlink_metadata(OsStr::new(part)) {
            Ok(meta) if meta.is_symlink() => return Err(SYMLINK_ESCAPE.to_owned()),
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(format!("'{part}' exists and is not a directory.")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => {
                current
                    .create_dir(OsStr::new(part))
                    .map_err(|e| io_text(&e))?;
            }
            Err(error) => return Err(io_text(&error)),
        }
        current = current
            .open_dir_nofollow(OsStr::new(part))
            .map_err(|_| SYMLINK_ESCAPE.to_owned())?;
    }
    Ok(current)
}

/// Read a regular file in `dir`; `None` when missing. Symlinks are refused.
fn read_text(dir: &Dir, name: &str) -> Result<Option<String>, String> {
    match dir.symlink_metadata(OsStr::new(name)) {
        Ok(meta) if meta.is_symlink() => return Err(SYMLINK_ESCAPE.to_owned()),
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err(format!("'{name}' is not a regular file.")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_text(&error)),
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = dir
        .open_with(OsStr::new(name), &options)
        .map_err(|e| io_text(&e))?;
    let mut bytes = Vec::new();
    file.take(MAX_READ_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io_text(&e))?;
    if bytes.len() as u64 > MAX_READ_BYTES {
        return Err(format!("'{name}' is too large to edit."));
    }
    let content = String::from_utf8(bytes).map_err(|_| format!("'{name}' is not valid UTF-8."))?;
    Ok(Some(content.trim_start_matches('\u{feff}').to_owned()))
}

fn temp_name(name: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Write `bytes` to `name` through a temporary file and a rename.
fn write_atomic(dir: &Dir, name: &str, bytes: &[u8]) -> Result<(), String> {
    match dir.symlink_metadata(OsStr::new(name)) {
        Ok(meta) if meta.is_symlink() => return Err(SYMLINK_ESCAPE.to_owned()),
        Ok(meta) if meta.is_dir() => return Err(format!("'{name}' is a directory.")),
        _ => {}
    }
    let temp = temp_name(name);
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    let result = (|| {
        let mut file = dir.open_with(OsStr::new(&temp), &options)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        dir.rename(OsStr::new(&temp), dir, OsStr::new(name))
    })();
    if let Err(error) = result {
        let _ = dir.remove_file(OsStr::new(&temp));
        return Err(io_text(&error));
    }
    Ok(())
}

fn is_empty(dir: &Dir) -> bool {
    dir.entries()
        .is_ok_and(|mut entries| entries.next().is_none())
}

/// Remove the immediate directory `parts.last()` of `root` when it is empty and real.
/// Callers must release their handle to the directory first for Windows.
fn rmdir_if_empty(root: &Dir, parts: &[String]) {
    if parts.is_empty() {
        return;
    }
    let Ok(parent) = walk(root, &parts[..parts.len() - 1], false) else {
        return;
    };
    let last = OsStr::new(&parts[parts.len() - 1]);
    if let Ok(dir) = parent.open_dir_nofollow(last)
        && is_empty(&dir)
    {
        drop(dir);
        let _ = parent.remove_dir(last);
    }
}

/// Regular files below `dir` as `prefix`-relative `/` paths; symlinks are skipped.
fn list_files(dir: &Dir, prefix: &str, depth: usize, out: &mut Vec<String>) {
    if depth > 16 {
        return;
    }
    let Ok(entries) = dir.entries() else { return };
    let mut names: Vec<(String, bool)> = entries
        .flatten()
        .filter_map(|entry| {
            let kind = entry.file_type().ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            kind.is_file()
                .then_some((name.clone(), false))
                .or_else(|| kind.is_dir().then_some((name, true)))
        })
        .collect();
    names.sort();
    for (name, is_dir) in names {
        let rel = format!("{prefix}{name}");
        if is_dir {
            if let Ok(sub) = dir.open_dir_nofollow(OsStr::new(&name)) {
                list_files(&sub, &format!("{rel}/"), depth + 1, out);
            }
        } else {
            out.push(rel);
        }
    }
}

type Snapshot = Vec<(String, Option<Vec<u8>>)>;

fn snapshot_dir(dir: &Dir, prefix: &str, out: &mut Snapshot) -> Result<(), String> {
    for entry in dir.entries().map_err(|e| io_text(&e))?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = format!("{prefix}{name}");
        let kind = entry.file_type().map_err(|e| io_text(&e))?;
        if kind.is_symlink() {
            return Err(format!("'{rel}' is a symbolic link"));
        }
        if kind.is_dir() {
            out.push((rel.clone(), None));
            let sub = dir
                .open_dir_nofollow(OsStr::new(&name))
                .map_err(|e| io_text(&e))?;
            snapshot_dir(&sub, &format!("{rel}/"), out)?;
        } else {
            let content = read_bytes(dir, &name)?;
            out.push((rel, Some(content)));
        }
    }
    Ok(())
}

fn read_bytes(dir: &Dir, name: &str) -> Result<Vec<u8>, String> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = dir
        .open_with(OsStr::new(name), &options)
        .map_err(|e| io_text(&e))?;
    let mut bytes = Vec::new();
    file.take(MAX_READ_BYTES * 4)
        .read_to_end(&mut bytes)
        .map_err(|e| io_text(&e))?;
    Ok(bytes)
}

fn empty_dir(dir: &Dir) -> Result<(), String> {
    for entry in dir.entries().map_err(|e| io_text(&e))?.flatten() {
        let name = entry.file_name();
        let kind = entry.file_type().map_err(|e| io_text(&e))?;
        if kind.is_dir() {
            dir.remove_dir_all(&name).map_err(|e| io_text(&e))?;
        } else {
            dir.remove_file(&name).map_err(|e| io_text(&e))?;
        }
    }
    Ok(())
}

fn restore_dir(dir: &Dir, snapshot: &Snapshot) -> Result<(), String> {
    empty_dir(dir)?;
    for (rel, content) in snapshot {
        let parts: Vec<String> = rel.split('/').map(str::to_owned).collect();
        match content {
            None => {
                walk(dir, &parts, true)?;
            }
            Some(bytes) => {
                let parent = walk(dir, &parts[..parts.len() - 1], true)?;
                write_atomic(&parent, &parts[parts.len() - 1], bytes)?;
            }
        }
    }
    Ok(())
}

fn lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Upstream `skill_gist`.
fn gist(op: &Op) -> String {
    let content = op.content.as_deref().unwrap_or("");
    let name = &op.name;
    if matches!(op.action.as_str(), "create" | "edit") && !content.is_empty() {
        let description = Regex::new(r"(?m)^description:[ \t\r\n\x0b\x0c]*(.+)$")
            .ok()
            .and_then(|re| re.captures(content).map(|c| c[1].to_owned()))
            .map(|d| {
                d.trim()
                    .trim_matches(['\'', '"'])
                    .chars()
                    .take(140)
                    .collect::<String>()
            })
            .unwrap_or_default();
        let chars = content.chars().count();
        let size = if chars >= 1024 {
            format!("{} KB", chars / 1024 + 1)
        } else {
            format!("{chars} chars")
        };
        let verb = if op.action == "create" {
            "create"
        } else {
            "rewrite"
        };
        let tail = if description.is_empty() {
            String::new()
        } else {
            format!(" — {description}")
        };
        return format!("{verb} '{name}'{tail} ({size})");
    }
    let file_path = op.file_path.as_deref().unwrap_or("");
    match op.action.as_str() {
        "patch" => {
            let lines = |s: &Option<String>| match s.as_deref() {
                Some(s) if !s.is_empty() => s.matches('\n').count() + 1,
                _ => 0,
            };
            format!(
                "patch '{name}' {} (+{}/-{} lines)",
                if file_path.is_empty() {
                    "SKILL.md"
                } else {
                    file_path
                },
                lines(&op.new_string),
                lines(&op.old_string)
            )
        }
        "write_file" => format!("write {file_path} in '{name}'"),
        "remove_file" => format!("remove {file_path} from '{name}'"),
        "delete" => format!("delete skill '{name}'"),
        other => format!("{other} '{name}'"),
    }
}

type Staged = std::collections::HashMap<String, std::collections::HashMap<String, String>>;

/// Python `repr` of a string, for the diff note on a patch with nothing to patch.
fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn config_truthy(value: Option<&Value>, strings: &[&str]) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => strings.contains(&text.trim().to_lowercase().as_str()),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        _ => false,
    }
}

/// A skill resolved to the root it lives under (profile skills, create_dir, or an external dir)
/// and its relative path inside that root.
#[derive(Clone, Debug)]
pub(crate) struct SkillLocation {
    pub root: PathBuf,
    pub rel: String,
    pub dir_name: String,
}

/// The profile's skills, writable by the model.
pub struct SkillManage {
    profile: PathBuf,
    skills: SkillsTool,
    /// Set while replaying an approved staged write so the gate does not stage it again.
    bypass: bool,
    /// Writes come from the unattended background review fork: they stage with origin
    /// `background_review`, always run the security scan, may not delete a skill, and may only
    /// change a file the fork has loaded this review. `Some` holds the loaded-file marks.
    background: Option<ReadMarks>,
    /// Replaying an approved write the background review staged: the scan still applies.
    replaying_background: bool,
}

/// Skill files the review fork has loaded with `skill_view` (`mark_background_review_skill_read`).
pub type ReadMarks = std::sync::Arc<Mutex<std::collections::HashSet<String>>>;

/// The read-before-write key for a skill file: `file_path` empty or `SKILL.md` names SKILL.md.
pub fn read_key(name: &str, file_path: Option<&str>) -> String {
    let file = file_path
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or("SKILL.md");
    format!("{}\u{0}{file}", base_name(name))
}

impl SkillManage {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            skills: SkillsTool::new(profile),
            bypass: false,
            background: None,
            replaying_background: false,
        }
    }

    /// The `skill_manage` the background review fork writes through.
    #[must_use]
    pub fn for_background_review(mut self, reads: ReadMarks) -> Self {
        self.background = Some(reads);
        self
    }

    /// Replay a staged payload through the normal validated write path with the gate bypassed
    /// (upstream `apply_skill_pending`). Returns the tool's JSON result.
    #[cfg(test)]
    pub fn apply_pending(profile: &Path, payload: &Value) -> String {
        Self::apply_pending_from(profile, payload, false)
    }

    /// `apply_pending` for a record of the given origin: a background-review write is scanned
    /// again on approval (upstream `_replaying_background_write`).
    pub fn apply_pending_from(profile: &Path, payload: &Value, background: bool) -> String {
        let mut manage = Self::new(profile);
        manage.bypass = true;
        manage.replaying_background = background;
        manage.invoke(payload, false)
    }

    fn locked_refusal(_action: &str, message: String) -> Pairs {
        let mut pairs = refusal(message);
        pairs.push(pair("_locked", J::B(true)));
        pairs
    }

    /// Guards that run on the bare action/name before the write gate and before any handler,
    /// for both the single-op and the batch path: the user lock guard (every mutating action)
    /// and the autonomous-delete ownership/pin/consolidation guards.
    fn preflight_guard(
        &self,
        action: &str,
        name: &str,
        absorbed_into: Option<&str>,
    ) -> Option<Pairs> {
        if let Some(refused) = self.locked_guard(action, name) {
            return Some(refused);
        }
        if action == "delete" {
            return self.background_review_delete_guard(name, absorbed_into);
        }
        None
    }

    fn locked_guard(&self, action: &str, name: &str) -> Option<Pairs> {
        if action == "create" || name.is_empty() {
            return None;
        }
        let background = self.background.is_some();
        let mut candidates = vec![name.to_owned(), base_name(name)];
        if let Some(location) = self.skills.find_location(name) {
            candidates.push(location.dir_name);
            candidates.push(location.rel);
        }
        let data = match skill_usage::load_usage_strict(&self.profile) {
            Ok(data) => data,
            Err(_) => {
                if !background {
                    // A corrupt sidecar must not freeze every skill edit in normal turns.
                    return None;
                }
                return Some(Self::locked_refusal(
                    action,
                    format!(
                        "Refusing {action} for skill '{name}': its lock state could not be verified because the skills/.usage.json sidecar is unreadable. Leave the skill alone and tell the user; they can repair the sidecar or move it aside."
                    ),
                ));
            }
        };
        let locked = candidates.into_iter().find(|candidate| {
            data.get(candidate)
                .and_then(Value::as_object)
                .and_then(|record| record.get("locked"))
                .is_some_and(truthy)
        })?;
        Some(Self::locked_refusal(
            action,
            format!("Refusing {action}: {}", skill_lock::skill_refusal(&locked)),
        ))
    }

    fn is_curator_managed_record(record: Option<&Value>) -> bool {
        record.and_then(Value::as_object).is_some_and(|record| {
            record.get("created_by").and_then(Value::as_str) == Some("agent")
                || record.get("agent_created").and_then(Value::as_bool) == Some(true)
        })
    }

    /// Autonomous delete guard: only curator-managed local skills may be archived by the review
    /// fork; pinned, protected, hub-installed, bundled, external and user-owned skills refuse.
    fn background_review_delete_guard(
        &self,
        name: &str,
        absorbed_into: Option<&str>,
    ) -> Option<Pairs> {
        if self.background.is_none() || name.is_empty() {
            return None;
        }
        let location = self.skills.find_location(name)?;
        let refuse = "Refusing background curator delete for";
        if self.is_pinned(name, &location) {
            return Some(refusal(format!(
                "{refuse} pinned skill '{name}': pinned skills are off-limits to autonomous maintenance. Ask the user to run `hermes curator unpin {name}` if they want it changed."
            )));
        }
        if self.is_external_location(&location) {
            return Some(refusal(format!(
                "{refuse} skill '{name}': the skill lives in skills.external_dirs, which are externally owned and read-only to autonomous curation."
            )));
        }
        if skill_usage::is_protected_builtin(name) {
            return Some(refusal(format!(
                "{refuse} protected built-in skill '{name}'."
            )));
        }
        if skill_usage::is_hub_installed(&self.profile, name) {
            return Some(refusal(format!("{refuse} hub-installed skill '{name}'.")));
        }
        if skill_usage::is_bundled(&self.profile, name) {
            return Some(refusal(format!("{refuse} bundled skill '{name}'.")));
        }
        let data = match skill_usage::load_usage_strict(&self.profile) {
            Ok(data) => data,
            Err(_) => {
                return Some(refusal(format!(
                    "{refuse} skill '{name}': agent ownership could not be verified because the provenance record is unavailable or unreadable."
                )));
            }
        };
        let record = data
            .get(name)
            .or_else(|| data.get(&location.dir_name))
            .or_else(|| data.get(&location.rel));
        if !Self::is_curator_managed_record(record) {
            let detail = match record.and_then(Value::as_object) {
                Some(record) => format!(
                    "created_by={}",
                    record
                        .get("created_by")
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "null".to_owned())
                ),
                None => "no usage record".to_owned(),
            };
            return Some(refusal(format!(
                "{refuse} skill '{name}': the skill is not curator-managed ({detail}). Only curator-managed skills may be archived autonomously. Run `hermes curator adopt {name}` to opt it in."
            )));
        }
        // Consolidation pass fail-closed: the fork's only legitimate delete declares an umbrella.
        if absorbed_into.map(str::trim).is_none_or(str::is_empty) {
            return Some(refusal(format!(
                "Refusing background curator delete of skill '{name}': the consolidation pass may only archive a skill it has absorbed into an umbrella. Pass absorbed_into=<umbrella> (the umbrella must already exist) to record a verified consolidation. Pruning a skill with no forwarding target is not permitted here — the deterministic inactivity prune handles staleness archival separately. Keeping '{name}' active."
            )));
        }
        None
    }

    /// Apply a validated write from an authenticated dashboard user: the write-approval gate is
    /// bypassed because the dashboard session already represents the user, while every shape,
    /// frontmatter, size, guard-scan and symlink check still applies.
    pub fn apply_user(profile: &Path, payload: &Value) -> String {
        let mut manage = Self::new(profile);
        manage.bypass = true;
        manage.invoke(payload, false)
    }

    /// Guards of a background-review write that run before the action's own handler
    /// (`_background_review_delete_guard`, `_background_review_read_before_write_guard`).
    fn background_guard(&self, op: &Op) -> Option<Pairs> {
        let reads = self.background.as_ref()?;
        let name = op.name.as_str();
        if op.action == "delete" {
            return None;
        }
        let file_path = match op.action.as_str() {
            "edit" => None,
            "patch" => op.file_path.as_deref(),
            "write_file" | "remove_file" => Some(op.file_path.as_deref().unwrap_or("")),
            _ => return None,
        };
        let location = self.skills.find_location(name)?;
        if op.action == "write_file" {
            // A brand-new supporting file needs no prior read.
            let skill = self.open_location(&location).ok()?;
            let parts =
                Self::supporting_parts(file_path.unwrap_or(""), &location.rel, name).ok()?;
            let (file, parents) = parts.split_last()?;
            let parent = walk(&skill, parents, false).ok()?;
            read_text(&parent, file).ok().flatten()?;
        }
        let marked = reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&read_key(name, file_path));
        if marked {
            return None;
        }
        let label = file_path
            .filter(|path| !path.trim().is_empty())
            .unwrap_or("SKILL.md");
        let mut pairs = refusal(format!(
            "Refusing background curator {} for skill '{name}': the current {label} content has not been loaded in this review turn. Call skill_view(name) for SKILL.md, or skill_view(name, file_path=...) for a supporting file, then retry the write using the content just returned.",
            op.action
        ));
        pairs.push(pair("_read_before_write_required", J::B(true)));
        Some(pairs)
    }

    /// Upstream `skill_pending_diff`: the full content of a create, or a unified diff against
    /// the file an edit, patch or write_file would change.
    pub fn pending_diff(&self, record: &Value) -> String {
        let payload = record.get("payload").unwrap_or(&Value::Null);
        self.diff_op(payload, &mut std::collections::HashMap::new())
    }

    fn diff_op(&self, payload: &Value, staged: &mut Staged) -> String {
        let get = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or("");
        let (action, name) = (get("action"), get("name"));
        if action == "batch" {
            return self.batch_diff(payload);
        }
        if action == "create" {
            return get("content").to_owned();
        }
        if !matches!(action, "edit" | "patch" | "write_file") {
            return match action {
                "remove_file" => {
                    format!("remove file: {} from skill '{name}'", get("file_path"))
                }
                "delete" => format!("delete skill '{name}'"),
                other => format!("({other} on '{name}')"),
            };
        }
        let label = if action == "edit" {
            "SKILL.md".to_owned()
        } else {
            Some(get("file_path"))
                .filter(|p| !p.is_empty())
                .unwrap_or("SKILL.md")
                .to_owned()
        };
        let current = self.staged_base(name, &label, staged);
        let new = if action == "patch" {
            let (old, new) = (get("old_string"), get("new_string"));
            if current.is_empty() {
                format!("(patch {} \u{2192} {})", py_repr(old), py_repr(new))
            } else {
                let all = payload.get("replace_all").is_some_and(truthy);
                match crate::patch::patch_text(&current, old, new, all) {
                    Ok(patched) => patched.text,
                    Err(error) => return format!("(patch would fail: {error})"),
                }
            }
        } else {
            get(if action == "edit" {
                "content"
            } else {
                "file_content"
            })
            .to_owned()
        };
        let text_diff = similar::TextDiff::from_lines(current.as_str(), new.as_str());
        let mut out = String::new();
        for hunk in text_diff.unified_diff().iter_hunks() {
            if out.is_empty() {
                out.push_str(&format!("--- a/{label}\n+++ b/{label}\n"));
            }
            out.push_str(&format!("{}\n", hunk.header()));
            for change in hunk.iter_changes() {
                out.push(match change.tag() {
                    similar::ChangeTag::Equal => ' ',
                    similar::ChangeTag::Delete => '-',
                    similar::ChangeTag::Insert => '+',
                });
                out.push_str(change.value());
            }
        }
        if out.is_empty() {
            "(no textual change)".to_owned()
        } else {
            out
        }
    }

    /// What an op diffs against: content earlier ops of the batch left, else the file on disk.
    fn staged_base(&self, name: &str, label: &str, staged: &Staged) -> String {
        if let Some(content) = staged.get(name).and_then(|files| files.get(label)) {
            return content.clone();
        }
        let parts = Self::rel_parts(label);
        if parts.iter().any(|p| p == "..") || parts.is_empty() {
            return String::new();
        }
        let read = || -> Option<String> {
            let location = self.skills.find_location(name)?;
            let skill = self.open_location(&location).ok()?;
            let parent = walk(&skill, &parts[..parts.len() - 1], false).ok()?;
            read_text(&parent, &parts[parts.len() - 1]).ok()?
        };
        read().unwrap_or_default()
    }

    fn fold_staged(&self, staged: &mut Staged, op: &Value) {
        let get = |key: &str| op.get(key).and_then(Value::as_str).unwrap_or("");
        let (action, name) = (get("action"), get("name"));
        if name.is_empty() {
            return;
        }
        let label = if action == "edit" {
            "SKILL.md"
        } else {
            Some(get("file_path"))
                .filter(|p| !p.is_empty())
                .unwrap_or("SKILL.md")
        };
        match action {
            "delete" => {
                staged.remove(name);
            }
            "create" | "edit" => {
                staged
                    .entry(name.to_owned())
                    .or_default()
                    .insert("SKILL.md".to_owned(), get("content").to_owned());
            }
            "write_file" => {
                staged
                    .entry(name.to_owned())
                    .or_default()
                    .insert(label.to_owned(), get("file_content").to_owned());
            }
            "patch" => {
                let base = self.staged_base(name, label, staged);
                let all = op.get("replace_all").is_some_and(truthy);
                if let Ok(patched) =
                    crate::patch::patch_text(&base, get("old_string"), get("new_string"), all)
                {
                    staged
                        .entry(name.to_owned())
                        .or_default()
                        .insert(label.to_owned(), patched.text);
                }
            }
            "remove_file" => {
                if let Some(files) = staged.get_mut(name) {
                    files.remove(label);
                }
            }
            _ => {}
        }
    }

    fn batch_diff(&self, payload: &Value) -> String {
        let ops: Vec<&Value> = payload
            .get("operations")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter(|op| op.is_object()).collect())
            .unwrap_or_default();
        let mut staged = Staged::new();
        let mut parts = Vec::new();
        for (index, op) in ops.iter().enumerate() {
            let parsed = Op::from_value(op, None);
            let diff = self.diff_op(op, &mut staged);
            parts.push(format!(
                "## op {}/{}: {}\n\n{diff}",
                index + 1,
                ops.len(),
                gist(&parsed)
            ));
            self.fold_staged(&mut staged, op);
        }
        if parts.is_empty() {
            "(empty batch)".to_owned()
        } else {
            parts.join("\n\n")
        }
    }

    pub fn definition(&self) -> Value {
        definition(self.skills.index_desc_limit())
    }

    /// Whether `skills.write_approval` currently gates writes.
    pub fn write_approval_enabled(&self) -> bool {
        config_truthy(self.setting("write_approval").as_ref(), &TRUTHY_STRINGS)
    }

    fn setting(&self, key: &str) -> Option<Value> {
        self.skills.config().get("skills")?.get(key).cloned()
    }

    fn skills_dir(&self) -> PathBuf {
        self.profile.join("skills")
    }

    /// Where a new skill is created: `skills.create_dir` when configured, else profile `skills/`.
    fn create_root(&self) -> PathBuf {
        let config = self.skills.config();
        hermes_config::skills::create_dir(&self.profile, &config)
            .unwrap_or_else(|| self.skills_dir())
    }

    fn open_root(&self, root_path: &Path, create: bool) -> Result<Dir, String> {
        if root_path == self.skills_dir() {
            let profile = Dir::open_ambient_dir(&self.profile, ambient_authority())
                .map_err(|e| io_text(&e))?;
            return walk(&profile, &["skills".to_owned()], create);
        }
        if create {
            std::fs::create_dir_all(root_path).map_err(|e| io_text(&e))?;
        }
        Dir::open_ambient_dir(root_path, ambient_authority()).map_err(|e| io_text(&e))
    }

    fn rel_parts(rel: &str) -> Vec<String> {
        rel.split('/')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect()
    }

    fn open_location(&self, location: &SkillLocation) -> Result<Dir, String> {
        let root = self.open_root(&location.root, false)?;
        walk(&root, &Self::rel_parts(&location.rel), false)
    }

    fn display_path(&self, location: &SkillLocation) -> String {
        location.root.join(&location.rel).display().to_string()
    }

    fn is_external_location(&self, location: &SkillLocation) -> bool {
        let config = self.skills.config();
        let target = std::path::absolute(&location.root).unwrap_or_else(|_| location.root.clone());
        let target = std::fs::canonicalize(&target).unwrap_or(target);
        let mut roots = hermes_config::skills::external_dirs(&self.profile, &config);
        roots.extend(hermes_config::skills::project_skill_dirs_for(
            &self.profile,
            &config,
            self.skills.project_cwd(),
        ));
        roots.iter().any(|root| {
            let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
            target.starts_with(&root)
        })
    }

    fn profile_name(&self) -> String {
        let parent_is_profiles = self
            .profile
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "profiles");
        if parent_is_profiles {
            self.profile
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            "default".to_owned()
        }
    }

    fn not_found(&self, name: &str, suffix: &str) -> Pairs {
        refusal(format!(
            "Skill '{name}' not found in active profile '{}'. Use skills_list() to see available skills.{suffix}",
            self.profile_name()
        ))
    }

    fn locate(&self, name: &str, suffix: &str) -> Result<SkillLocation, Pairs> {
        self.skills
            .find_location(name)
            .ok_or_else(|| self.not_found(name, suffix))
    }

    /// Entry point for one tool call.
    pub fn invoke(&self, arguments: &Value, headless: bool) -> String {
        let default_name = arguments.get("name").and_then(Value::as_str);
        match arguments.get("operations") {
            Some(Value::Null) | None => {
                let op = Op::from_value(arguments, None);
                self.single(&op, headless)
            }
            Some(operations) => self.batch(operations, default_name, headless),
        }
    }

    fn single(&self, op: &Op, headless: bool) -> String {
        if let Some(refused) =
            self.preflight_guard(&op.action, &op.name, op.absorbed_into.as_deref())
        {
            return done(refused);
        }
        if let Some(staged) = self.gate(&json!(op.payload()), &gist(op), op, headless) {
            return staged;
        }
        let _guard = lock();
        let before = self.capture_before(op);
        let reply = self.execute(op);
        if let Ok(pairs) = &reply {
            let archived = pairs
                .iter()
                .any(|(key, value)| key == "_archived" && matches!(value, J::B(true)));
            self.record_success(
                &op.action,
                &op.name,
                before,
                op.file_path.as_deref(),
                op.absorbed_into.as_deref(),
                archived,
            );
        }
        done(match reply {
            Ok(pairs) | Err(pairs) => pairs,
        })
    }

    /// The `skills.write_approval` gate: stage the write instead of applying it.
    fn gate(&self, payload: &Value, gist: &str, op: &Op, headless: bool) -> Option<String> {
        const HANDLED: [&str; 6] = [
            "create",
            "edit",
            "patch",
            "delete",
            "write_file",
            "remove_file",
        ];
        if payload.get("action") != Some(&json!("batch")) && !HANDLED.contains(&op.action.as_str())
        {
            return None;
        }
        if self.bypass || !config_truthy(self.setting("write_approval").as_ref(), &TRUTHY_STRINGS) {
            return None;
        }
        let id = self.stage(payload, gist);
        let directory = self.profile.join("pending").join("skills");
        let place = if headless {
            format!(
                "pending records live in {} (review from an interactive CLI session with /skills pending)",
                directory.display()
            )
        } else {
            "review with /skills pending".to_owned()
        };
        Some(done(vec![
            pair("success", J::B(true)),
            pair("staged", J::B(true)),
            pair("pending_id", text(id)),
            pair("gist", text(gist)),
            pair(
                "message",
                text(format!(
                    "Staged for approval (skills.write_approval is on). Not yet saved — {place}."
                )),
            ),
        ]))
    }

    fn stage(&self, payload: &Value, summary: &str) -> String {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let digest = Sha256::digest(
            format!(
                "{}:{}:{}",
                nanos.as_nanos(),
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            )
            .as_bytes(),
        );
        let id: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
        let record = json!({
            "id": id,
            "subsystem": "skills",
            "action": payload.get("action").cloned().unwrap_or(json!("")),
            "summary": summary.trim(),
            "origin": if self.background.is_some() { "background_review" } else { "foreground" },
            "created_at": nanos.as_secs_f64(),
            "payload": payload,
        });
        let directory = self.profile.join("pending").join("skills");
        // Best effort, like upstream: a failed stage loses the write, which is the safe side.
        if std::fs::create_dir_all(&directory).is_ok() {
            let temp = directory.join(format!(".{id}.tmp"));
            if std::fs::write(&temp, record.to_string()).is_ok() {
                let _ = std::fs::rename(&temp, directory.join(format!("{id}.json")));
            }
        }
        id
    }

    /// One operation with the gate already cleared (upstream `_skill_manage_from` under bypass).
    fn execute(&self, op: &Op) -> Reply {
        if let Some(error) = op.shape_error() {
            return Err(tool_error(error));
        }
        let checked = if op.action == "create" || op.name.is_empty() {
            op.name.clone()
        } else {
            base_name(&op.name)
        };
        if let Some(error) = validate_name(&checked) {
            return Err(refusal(error));
        }
        if let Some(refused) = self.background_guard(op) {
            return Err(refused);
        }
        match op.action.as_str() {
            "create" => self.create(op),
            "edit" => self.edit(&op.name, op.content.as_deref().unwrap_or("")),
            "patch" => {
                if Op::non_empty(&op.content) {
                    self.edit(&op.name, op.content.as_deref().unwrap_or(""))
                } else {
                    self.patch(op)
                }
            }
            "delete" => self.delete(&op.name, op.absorbed_into.as_deref()),
            "write_file" => self.write_file(op),
            "remove_file" => self.remove_file(op),
            other => Err(refusal(format!(
                "Unknown action '{other}'. Use: create, edit, patch, delete, write_file, remove_file"
            ))),
        }
    }

    fn capture_before(&self, op: &Op) -> Option<Vec<Value>> {
        if !skill_ledger::ledger_enabled(&self.profile) {
            return None;
        }
        let location = self.skills.find_location(&op.name)?;
        skill_ledger::capture_before(
            &self.profile,
            Some(&location.root.join(&location.rel)),
            op.action == "delete",
            Some(&op.name),
        )
    }

    /// Best-effort post-mutation side effects (never break the tool): audit ledger and curator
    /// telemetry. Background-review mutations are tagged `curator` and mark creations agent-owned.
    #[allow(clippy::too_many_arguments)]
    fn record_success(
        &self,
        action: &str,
        name: &str,
        before: Option<Vec<Value>>,
        file_path: Option<&str>,
        absorbed_into: Option<&str>,
        archived: bool,
    ) {
        let background = self.background.is_some();
        let actor = if background { "curator" } else { "agent" };
        skill_ledger::with_actor(actor, || {
            let after = self
                .skills
                .find_location(name)
                .map(|location| location.root.join(location.rel));
            let mut evidence = serde_json::Map::new();
            if action == "delete" {
                evidence.insert("absorbed_into".into(), json!(absorbed_into.unwrap_or("")));
                evidence.insert("archived".into(), json!(archived));
            }
            if let Some(file_path) = file_path {
                evidence.insert("file_path".into(), json!(file_path));
            }
            let _ = skill_ledger::record_mutation(
                &self.profile,
                action,
                name,
                before.unwrap_or_default(),
                after.as_deref(),
                Some(Value::Object(evidence)),
            );
        });
        match action {
            "create" => skill_usage::record_created(&self.profile, name, background),
            "patch" | "edit" | "write_file" | "remove_file" => {
                skill_usage::bump_patch_with_action(&self.profile, name, action, None, None);
            }
            "delete" if !archived => skill_usage::forget(&self.profile, name),
            _ => {}
        }
    }

    fn attach_lint(&self, result: &mut Pairs, skill_md: &Path, before: Option<&str>) {
        let limit = self.skills.index_desc_limit();
        let mut findings = skill_linter::lint_skill(skill_md, limit);
        if let Some(before) = before {
            let standing: BTreeSet<String> =
                skill_linter::lint_content(before, skill_md.parent(), limit)
                    .into_iter()
                    .map(|finding| finding.rule)
                    .collect();
            findings.retain(|finding| !standing.contains(&finding.rule));
        }
        if findings.is_empty() {
            return;
        }
        result.push(pair(
            "lint_warnings",
            J::A(
                findings
                    .iter()
                    .map(|finding| J::from_value(&finding.to_json()))
                    .collect(),
            ),
        ));
        result.push(pair(
            "lint_hint",
            text("The write succeeded. These are advisory authoring-convention findings (not blockers) — fix them with skill_manage(action='patch') to match Hermes skill standards."),
        ));
    }

    fn description_budget_error(&self, content: &str, before: Option<&str>) -> Option<String> {
        let description = description_of(content).unwrap_or_default();
        let limit = self.skills.index_desc_limit();
        let length = description.chars().count();
        if length <= limit
            || before.is_some_and(|b| description_of(b).as_deref() == Some(description.as_str()))
        {
            return None;
        }
        Some(format!(
            "Description is {length} chars; a skill description must fit the {limit}-char skill index (one sentence, trigger first, ends with a period, without repeating the category name). The index clips anything longer. Move detail into the skill body."
        ))
    }

    /// Opt-in `skills.guard_agent_created` scan (always on for background-origin writes) of the
    /// text about to be written. Only findings the write introduces count; the agent-created
    /// policy blocks a dangerous verdict while caution is allowed.
    fn scan_error(
        &self,
        name: &str,
        label: &str,
        content: &str,
        before: Option<&str>,
    ) -> Option<String> {
        let background = self.background.is_some() || self.replaying_background;
        if !background
            && !config_truthy(
                self.setting("guard_agent_created").as_ref(),
                &["1", "true", "yes", "on"],
            )
        {
            return None;
        }
        // Findings whose full source line is unchanged must cancel, while a kept prefix with a
        // new tail (same truncated match text) is a new finding. Key on the complete trimmed line,
        // pattern id, severity and file like upstream `_finding_keys`.
        let key = |finding: &skills_guard::Finding, source: &str| {
            let normalized = source.replace("\r\n", "\n").replace('\r', "\n");
            let lines: Vec<&str> = normalized.lines().collect();
            let line_text = finding
                .line
                .checked_sub(1)
                .and_then(|index| lines.get(index))
                .map(|line| line.trim().to_owned())
                .filter(|line| !line.is_empty())
                .unwrap_or_else(|| finding.match_text.clone());
            (
                finding.pattern_id.clone(),
                finding.severity.clone(),
                finding.file.clone(),
                line_text,
            )
        };
        let known: Vec<(String, String, String, String)> = before
            .map(|text| {
                skills_guard::scan_content(text, label, true)
                    .iter()
                    .map(|finding| key(finding, text))
                    .collect()
            })
            .unwrap_or_default();
        let introduced: Vec<skills_guard::Finding> =
            skills_guard::scan_content(content, label, true)
                .into_iter()
                .filter(|finding| !known.contains(&key(finding, content)))
                .collect();
        if introduced.is_empty() {
            return None;
        }
        let mut result = skills_guard::ScanResult::new(
            name.to_owned(),
            "agent-created",
            "agent-created",
            introduced.clone(),
        );
        let (allowed, _reason) = skills_guard::should_allow_install(&result, false);
        if allowed == Some(true) {
            return None;
        }
        let mut labels: Vec<String> = Vec::new();
        for finding in &introduced {
            let label = if finding.pattern_id.starts_with("prompt_injection") {
                "prompt_injection".to_owned()
            } else {
                finding.pattern_id.clone()
            };
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
        result.findings = introduced;
        Some(format!(
            "Security scan blocked this skill (dangerous findings: {}):\n{}",
            labels.join(", "),
            skills_guard::format_scan_report(&result)
        ))
    }

    /// Upstream `_guarded_write`: description budget for SKILL.md, the opt-in scan, then an
    /// atomic write of `parts` below the skill directory.
    fn guarded_write(
        &self,
        name: &str,
        skill: &Dir,
        parts: &[String],
        content: &str,
    ) -> Result<(), Pairs> {
        let (file, parents) = parts
            .split_last()
            .ok_or_else(|| refusal("file_path is required."))?;
        let original = match walk(skill, parents, false) {
            Ok(parent) => read_text(&parent, file).map_err(refusal)?,
            Err(error) if error == SYMLINK_ESCAPE => return Err(refusal(error)),
            Err(_) => None,
        };
        if parts == ["SKILL.md"]
            && let Some(error) = self.description_budget_error(content, original.as_deref())
        {
            return Err(refusal(error));
        }
        let label = parts.join("/");
        if let Some(error) = self.scan_error(name, &label, content, original.as_deref()) {
            return Err(refusal(error));
        }
        let parent = walk(skill, parents, true).map_err(refusal)?;
        write_atomic(&parent, file, content.as_bytes()).map_err(refusal)
    }

    fn preview(&self, content: &str) -> Option<J> {
        let map = lenient_frontmatter(content);
        let limit = self.skills.index_desc_limit();
        let normalized = map
            .get("description")
            .filter(|v| truthy(v))
            .map(|v| value_text(v).trim().trim_matches(['\'', '"']).to_owned())
            .unwrap_or_default();
        (normalized.chars().count() > limit).then(|| {
            text(format!(
                "System prompt will show: \"{}\" — shorten the description to {limit} chars so the index shows all of it.",
                clip_description(&normalized, limit)
            ))
        })
    }

    fn create(&self, op: &Op) -> Reply {
        let (name, content) = (op.name.as_str(), op.content.as_deref().unwrap_or(""));
        let category = op
            .category
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty());
        if let Err(error) = validate_frontmatter(content) {
            return Err(refusal(error));
        }
        if let Some(error) = validate_category(op.category.as_deref())
            .or_else(|| validate_content_size(content, "SKILL.md"))
        {
            return Err(refusal(error));
        }
        if let Some(existing) = self.skills.find_location(name) {
            return Err(refusal(format!(
                "A skill named '{name}' already exists at {}.",
                self.display_path(&existing)
            )));
        }
        let mut parts: Vec<String> = category.map(str::to_owned).into_iter().collect();
        parts.push(name.to_owned());
        let create_root = self.create_root();
        let root = self.open_root(&create_root, true).map_err(refusal)?;
        let parent = walk(&root, &parts[..parts.len() - 1], true).map_err(refusal)?;
        let full_dir = create_root.join(parts.join("/"));
        let blocked = || {
            refusal(format!(
                "Cannot create skill '{name}': {} already exists (not an empty directory, or unreadable). Choose another name, or move/remove that path and retry.",
                full_dir.display()
            ))
        };
        match parent.create_dir(OsStr::new(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let usable = parent
                    .symlink_metadata(OsStr::new(name))
                    .is_ok_and(|meta| meta.is_dir() && !meta.is_symlink())
                    && parent
                        .open_dir_nofollow(OsStr::new(name))
                        .is_ok_and(|dir| is_empty(&dir));
                if !usable {
                    return Err(blocked());
                }
            }
            Err(_) => return Err(blocked()),
        }
        let skill = parent
            .open_dir_nofollow(OsStr::new(name))
            .map_err(|e| refusal(io_text(&e)))?;
        if let Err(error) = self.guarded_write(name, &skill, &["SKILL.md".to_owned()], content) {
            drop(skill);
            let _ = parent.remove_dir(OsStr::new(name));
            return Err(error);
        }
        let rel = parts.join("/");
        let display = if create_root == self.skills_dir() {
            rel.clone()
        } else {
            full_dir.display().to_string()
        };
        let mut result = vec![
            pair("success", J::B(true)),
            pair("message", text(format!("Skill '{name}' created."))),
            pair("path", text(display)),
            pair(
                "skill_md",
                text(full_dir.join("SKILL.md").display().to_string()),
            ),
            pair(
                "_change",
                J::M(vec![pair(
                    "description",
                    text(description_preview(content)),
                )]),
            ),
        ];
        if let Some(category) = category {
            result.push(pair("category", text(category)));
        }
        result.push(pair(
            "hint",
            text(format!(
                "To add reference files, templates, or scripts, use skill_manage(action='write_file', name='{name}', file_path='references/example.md', file_content='...')"
            )),
        ));
        if let Some(preview) = self.preview(content) {
            result.push(pair("system_prompt_preview", preview));
        }
        self.attach_lint(&mut result, &full_dir.join("SKILL.md"), None);
        Ok(result)
    }

    fn edit(&self, name: &str, content: &str) -> Reply {
        if let Err(error) = validate_frontmatter(content) {
            return Err(refusal(error));
        }
        if let Some(error) = validate_content_size(content, "SKILL.md") {
            return Err(refusal(error));
        }
        let location = self.locate(name, "")?;
        let skill = self.open_location(&location).map_err(refusal)?;
        self.guarded_write(name, &skill, &["SKILL.md".to_owned()], content)?;
        let mut result = vec![
            pair("success", J::B(true)),
            pair(
                "message",
                text(format!("Skill '{name}' updated (full rewrite).")),
            ),
            pair("path", text(self.display_path(&location))),
            pair(
                "_change",
                J::M(vec![pair(
                    "description",
                    text(description_preview(content)),
                )]),
            ),
        ];
        if let Some(preview) = self.preview(content) {
            result.push(pair("system_prompt_preview", preview));
        }
        Ok(result)
    }

    /// Validate `file_path` and resolve it to parts below the skill directory.
    fn supporting_parts(file_path: &str, rel: &str, name: &str) -> Result<Vec<String>, Pairs> {
        if let Some(error) = validate_file_path(file_path) {
            return Err(refusal(error));
        }
        let parts = path_parts(file_path);
        if parts.len() == 2 && parts[1] == "SKILL.md" {
            // `<skill>/SKILL.md` names the skill's own manifest; any other directory would
            // create a nested skill.
            let own = rel.rsplit('/').next().unwrap_or("");
            if parts[0] == own || parts[0] == base_name(name) {
                return Ok(vec!["SKILL.md".to_owned()]);
            }
            return Err(refusal(format!(
                "File must be under one of: {}. Got: '{file_path}'",
                ALLOWED_SUBDIRS.join(", ")
            )));
        }
        Ok(parts)
    }

    fn patch(&self, op: &Op) -> Reply {
        let name = op.name.as_str();
        let old = op.old_string.as_deref().unwrap_or("");
        let new = op.new_string.as_deref().unwrap_or("");
        let location = self.locate(name, "")?;
        let skill = self.open_location(&location).map_err(refusal)?;
        let file_path = op.file_path.as_deref().filter(|p| !p.is_empty());
        let label = file_path.unwrap_or("SKILL.md");
        let parts = match file_path {
            Some(path) => Self::supporting_parts(path, &location.rel, name)?,
            None => vec!["SKILL.md".to_owned()],
        };
        let missing = || refusal(format!("File not found: {}", parts.join("/")));
        let parent = walk(&skill, &parts[..parts.len() - 1], false).map_err(|e| {
            if e == SYMLINK_ESCAPE {
                refusal(e)
            } else {
                missing()
            }
        })?;
        let content = read_text(&parent, &parts[parts.len() - 1])
            .map_err(refusal)?
            .ok_or_else(missing)?;
        let patched = match crate::patch::patch_text(&content, old, new, op.replace_all) {
            Ok(patched) => patched,
            Err(error) => {
                let mut pairs = refusal(error);
                pairs.push(pair("file_preview", text(clip(&content, 500, "..."))));
                return Err(pairs);
            }
        };
        if let Some(error) = validate_content_size(&patched.text, label) {
            return Err(refusal(error));
        }
        if file_path.is_none()
            && let Err(error) = validate_frontmatter(&patched.text)
        {
            return Err(refusal(format!(
                "Patch would break SKILL.md structure: {error}"
            )));
        }
        self.guarded_write(name, &skill, &parts, &patched.text)?;
        let plural = if patched.count > 1 { "s" } else { "" };
        let mut result = vec![
            pair("success", J::B(true)),
            pair(
                "message",
                text(format!(
                    "Patched {label} in skill '{name}' ({} replacement{plural}).",
                    patched.count
                )),
            ),
            pair(
                "_change",
                J::M(vec![
                    pair("old", text(clip(old, 200, "…"))),
                    pair("new", text(clip(new, 200, "…"))),
                ]),
            ),
        ];
        if let Some(note) = patched.note {
            result.push(pair("note", text(note)));
        }
        if file_path.is_none() {
            let skill_md = location.root.join(&location.rel).join("SKILL.md");
            self.attach_lint(&mut result, &skill_md, Some(&content));
        }
        Ok(result)
    }

    fn delete(&self, name: &str, absorbed_into: Option<&str>) -> Reply {
        let location = self.locate(name, "")?;
        if name == "hermes-agent" || location.dir_name == "hermes-agent" {
            return Err(refusal(format!(
                "Skill '{name}' is essential to Hermes (the agent's own operating manual referenced by the system prompt) and cannot be deleted. Patches and edits are still allowed."
            )));
        }
        if self.is_pinned(name, &location) {
            return Err(refusal(format!(
                "Skill '{name}' is pinned and cannot be deleted by skill_manage. Ask the user to run `hermes curator unpin {name}` if they want to delete it. Patches and edits are allowed on pinned skills; only deletion is blocked."
            )));
        }
        let absorbed = absorbed_into.map(str::trim).unwrap_or("");
        if !absorbed.is_empty() {
            if absorbed == name {
                return Err(refusal(format!(
                    "absorbed_into='{absorbed}' cannot equal the skill being deleted."
                )));
            }
            if self.skills.find(absorbed).is_none() {
                return Err(refusal(format!(
                    "absorbed_into='{absorbed}' does not exist. Create or patch the umbrella skill first, then retry the delete."
                )));
            }
        }
        let parts = Self::rel_parts(&location.rel);
        if parts.is_empty() {
            return Err(refusal(format!(
                "Refusing to delete '{}': resolves to the skills root itself, which would remove every installed skill.",
                location.root.display()
            )));
        }
        let shown = location.root.join(&location.rel);
        let root = self.open_root(&location.root, false).map_err(refusal)?;
        let parent = walk(&root, &parts[..parts.len() - 1], false).map_err(refusal)?;
        let last = &parts[parts.len() - 1];
        match parent.symlink_metadata(OsStr::new(last)) {
            Ok(meta) if meta.is_symlink() => {
                return Err(refusal(format!(
                    "Refusing to delete '{}': the skill directory is a symlink/junction. Remove the link target manually if intended.",
                    shown.display()
                )));
            }
            Ok(_) => {}
            Err(error) => return Err(refusal(io_text(&error))),
        }
        let note = if absorbed.is_empty() {
            String::new()
        } else {
            format!(" Content absorbed into '{absorbed}'.")
        };
        if self.background.is_some() {
            let (ok, message) = skill_usage::archive_skill(&self.profile, name);
            if !ok {
                return Err(refusal(message));
            }
            return Ok(vec![
                pair("success", J::B(true)),
                pair(
                    "message",
                    text(format!("Skill '{name}' archived ({message}).{note}")),
                ),
                pair("_archived", J::B(true)),
            ]);
        }
        parent
            .remove_dir_all(OsStr::new(last))
            .map_err(|e| refusal(io_text(&e)))?;
        drop(parent);
        rmdir_if_empty(&root, &parts[..parts.len() - 1]);
        Ok(vec![
            pair("success", J::B(true)),
            pair("message", text(format!("Skill '{name}' deleted.{note}"))),
        ])
    }

    /// The usage sidecar's `pinned` flag; unreadable means not pinned, as upstream.
    fn is_pinned(&self, name: &str, location: &SkillLocation) -> bool {
        for candidate in [name, location.dir_name.as_str(), location.rel.as_str()] {
            if !candidate.is_empty()
                && skill_usage::get_record(&self.profile, candidate)
                    .get("pinned")
                    .is_some_and(truthy)
            {
                return true;
            }
        }
        false
    }

    fn write_file(&self, op: &Op) -> Reply {
        let (name, file_path) = (op.name.as_str(), op.file_path.as_deref().unwrap_or(""));
        let file_content = op.file_content.as_deref().unwrap_or("");
        if let Some(error) = validate_file_path(file_path) {
            return Err(refusal(error));
        }
        if file_content.len() > MAX_SKILL_FILE_BYTES {
            return Err(refusal(format!(
                "File content is {} bytes (limit: {} bytes / 1 MiB). Consider splitting into smaller files.",
                commas(file_content.len()),
                commas(MAX_SKILL_FILE_BYTES)
            )));
        }
        if let Some(error) = validate_content_size(file_content, file_path) {
            return Err(refusal(error));
        }
        let location = self.locate(name, " Create it first with action='create'.")?;
        let skill = self.open_location(&location).map_err(refusal)?;
        let parts = Self::supporting_parts(file_path, &location.rel, name)?;
        self.guarded_write(name, &skill, &parts, file_content)?;
        let mut result = vec![
            pair("success", J::B(true)),
            pair(
                "message",
                text(format!("File '{file_path}' written to skill '{name}'.")),
            ),
            pair(
                "path",
                text(
                    location
                        .root
                        .join(&location.rel)
                        .join(parts.join("/"))
                        .display()
                        .to_string(),
                ),
            ),
        ];
        if file_path.starts_with("references/") {
            let skill_md = location.root.join(&location.rel).join("SKILL.md");
            if skill_md.is_file() {
                self.attach_lint(&mut result, &skill_md, None);
            }
        }
        Ok(result)
    }

    fn remove_file(&self, op: &Op) -> Reply {
        let (name, file_path) = (op.name.as_str(), op.file_path.as_deref().unwrap_or(""));
        if let Some(error) = validate_file_path(file_path) {
            return Err(refusal(error));
        }
        let location = self.locate(name, "")?;
        let skill = self.open_location(&location).map_err(refusal)?;
        let parts = Self::supporting_parts(file_path, &location.rel, name)?;
        if parts == ["SKILL.md"] {
            return Err(refusal(
                "Cannot remove SKILL.md; use action='delete' to remove the whole skill.",
            ));
        }
        let parent = match walk(&skill, &parts[..parts.len() - 1], false) {
            Err(error) if error == SYMLINK_ESCAPE => return Err(refusal(error)),
            other => other.ok(),
        };
        let exists = parent.as_ref().is_some_and(|dir| {
            dir.symlink_metadata(OsStr::new(&parts[parts.len() - 1]))
                .is_ok_and(|meta| meta.is_file())
        });
        let Some(parent) = parent.filter(|_| exists) else {
            let mut available = Vec::new();
            for subdir in ALLOWED_SUBDIRS {
                if let Ok(dir) = skill.open_dir_nofollow(OsStr::new(subdir)) {
                    list_files(&dir, &format!("{subdir}/"), 0, &mut available);
                }
            }
            let mut pairs = refusal(format!("File '{file_path}' not found in skill '{name}'."));
            pairs.push(pair(
                "available_files",
                if available.is_empty() {
                    J::Null
                } else {
                    J::strings(&available)
                },
            ));
            return Err(pairs);
        };
        parent
            .remove_file(OsStr::new(&parts[parts.len() - 1]))
            .map_err(|e| refusal(io_text(&e)))?;
        drop(parent);
        rmdir_if_empty(&skill, &parts[..parts.len() - 1]);
        Ok(vec![
            pair("success", J::B(true)),
            pair(
                "message",
                text(format!("File '{file_path}' removed from skill '{name}'.")),
            ),
        ])
    }

    /// Upstream `_skill_manage_batch`.
    fn batch(&self, operations: &Value, default_name: Option<&str>, headless: bool) -> String {
        let Some(list) = operations.as_array().filter(|list| !list.is_empty()) else {
            return done(tool_error("operations must be a non-empty array."));
        };
        if list.len() > BATCH_MAX_OPS {
            return done(tool_error(format!(
                "operations is capped at {BATCH_MAX_OPS} ops per call."
            )));
        }
        let is_delete = |op: &Value| op.get("action").and_then(Value::as_str) == Some("delete");
        if list.iter().any(is_delete) {
            if list.len() != 1 {
                return done(tool_error(
                    "delete must be the SOLE op in its call — it doesn't compose with other ops' rollback.",
                ));
            }
            let op = Op::from_value(&list[0], default_name);
            if op.name.is_empty() {
                return done(tool_error("operations[0] (delete) needs a 'name'."));
            }
            return self.single(&op, headless);
        }
        let ops = match Self::validate_batch(list, default_name) {
            Ok(ops) => ops,
            Err(pairs) => return done(pairs),
        };
        for op in &ops {
            if let Some(refused) =
                self.preflight_guard(&op.action, &op.name, op.absorbed_into.as_deref())
            {
                return done(refused);
            }
        }
        let names: Vec<String> = ops.iter().map(|op| op.name.clone()).collect();
        let actions: Vec<&str> = ops.iter().map(|op| op.action.as_str()).collect();
        let summary = format!(
            "batch({} ops: {}) on {}",
            ops.len(),
            actions.join(", "),
            names
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        );
        let payload = json!({"action": "batch", "operations": operations});
        if let Some(staged) = self.gate(&payload, &summary, &Op::default(), headless) {
            return staged;
        }
        let _guard = lock();
        let snapshots = match self.snapshots(&ops) {
            Ok(snapshots) => snapshots,
            Err(error) => return done(tool_error(error)),
        };
        let mut results: Vec<J> = Vec::new();
        for (index, op) in ops.iter().enumerate() {
            let before = self.capture_before(op);
            match self.execute(op) {
                Ok(pairs) => {
                    let archived = pairs
                        .iter()
                        .any(|(key, value)| key == "_archived" && matches!(value, J::B(true)));
                    let advisory: Vec<(String, J)> = pairs
                        .into_iter()
                        .filter(|(key, _)| matches!(key.as_str(), "lint_warnings" | "lint_hint"))
                        .collect();
                    self.record_success(
                        &op.action,
                        &op.name,
                        before,
                        op.file_path.as_deref(),
                        op.absorbed_into.as_deref(),
                        archived,
                    );
                    let mut row = vec![
                        pair("name", text(&op.name)),
                        pair("action", text(&op.action)),
                        pair("file_path", op.file_path.as_deref().map_or(J::Null, text)),
                        pair("success", J::B(true)),
                    ];
                    row.extend(advisory);
                    results.push(J::M(row));
                }
                Err(parsed) => {
                    let note = self.rollback(&snapshots);
                    let message = parsed
                        .iter()
                        .find_map(|(key, value)| match (key.as_str(), value) {
                            ("error", J::S(message)) => Some(message.clone()),
                            _ => None,
                        })
                        .unwrap_or_else(|| "unknown error".to_owned());
                    let mut fail = vec![
                        pair("success", J::B(false)),
                        pair(
                            "error",
                            text(format!(
                                "operations[{index}] ({} on '{}') failed: {message} — batch aborted, {note}.",
                                op.action, op.name
                            )),
                        ),
                        pair("failed_index", J::N(index.to_string())),
                        pair("completed_before_failure", J::N(index.to_string())),
                    ];
                    fail.extend(parsed.into_iter().filter(|(key, value)| {
                        !matches!(key.as_str(), "success" | "error") && !matches!(value, J::Null)
                    }));
                    return done(fail);
                }
            }
        }
        done(vec![
            pair("success", J::B(true)),
            pair("operations_applied", J::N(results.len().to_string())),
            pair("results", J::A(results)),
        ])
    }

    /// Shape checks with no side effects (upstream `_validate_batch_ops`).
    fn validate_batch(list: &[Value], default_name: Option<&str>) -> Result<Vec<Op>, Pairs> {
        let fail =
            |index: usize, message: String| tool_error(format!("operations[{index}]{message}"));
        let mut ops: Vec<Op> = Vec::new();
        for (index, value) in list.iter().enumerate() {
            let op = Op::from_value(value, default_name);
            if !value.is_object() || op.action.is_empty() {
                return Err(fail(index, " needs an 'action'.".to_owned()));
            }
            if !BATCH_ACTIONS.contains(&op.action.as_str()) {
                return Err(fail(
                    index,
                    format!(
                        ": unknown action '{}'. Batchable: {}; delete must be sole.",
                        op.action,
                        BATCH_ACTIONS.join(", ")
                    ),
                ));
            }
            if op.name.is_empty() {
                return Err(fail(
                    index,
                    " needs a 'name' (the skill it targets).".to_owned(),
                ));
            }
            if let Some(error) = op.shape_error() {
                return Err(fail(
                    index,
                    format!(" ({} on '{}'): {error}", op.action, op.name),
                ));
            }
            if op.action == "create"
                && let Some(error) = validate_category(op.category.as_deref())
            {
                return Err(fail(
                    index,
                    format!(" ({} on '{}'): {error}", op.action, op.name),
                ));
            }
            if op.action == "create" && ops.iter().any(|earlier| earlier.name == op.name) {
                return Err(fail(
                    index,
                    format!(
                        ": create for '{}' must precede that skill's other ops.",
                        op.name
                    ),
                ));
            }
            ops.push(op);
        }
        let mut touched = std::collections::BTreeSet::new();
        for (index, op) in ops.iter().enumerate() {
            let full_rewrite = op.action == "patch" && Op::non_empty(&op.content);
            let file_path = op.file_path.as_deref().unwrap_or("").trim();
            let target = if op.action == "create" || full_rewrite || file_path.is_empty() {
                "SKILL.md".to_owned()
            } else {
                normpath(file_path.trim_start_matches('/'))
            };
            let key = (op.name.clone(), target.clone());
            let destructive = matches!(op.action.as_str(), "create" | "write_file" | "remove_file")
                || full_rewrite;
            if destructive && touched.contains(&key) {
                return Err(fail(
                    index,
                    format!(
                        ": {} on '{target}' of skill '{}' — an earlier op in this batch already touched that file, and this op would silently discard its work. One destructive op (write_file/remove_file/full rewrite) per file per batch; put it first, or fold the change in. Patch chains are fine.",
                        op.action, op.name
                    ),
                ));
            }
            touched.insert(key);
        }
        Ok(ops)
    }

    fn snapshots(&self, ops: &[Op]) -> Result<Vec<Saved>, String> {
        let mut saved: Vec<Saved> = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for op in ops {
            if !seen.insert(op.name.clone()) {
                continue;
            }
            let target = (op.action == "create").then(|| {
                let category = op
                    .category
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty());
                let mut parts: Vec<String> = category.map(str::to_owned).into_iter().collect();
                parts.push(op.name.clone());
                self.create_root().join(parts.join("/"))
            });
            let pre = self.skills.find_location(&op.name);
            let files = match &pre {
                Some(location) => {
                    let dir = self.open_location(location).map_err(|e| {
                        format!("Could not snapshot '{}' for atomic batch: {e}", op.name)
                    })?;
                    let mut files = Vec::new();
                    snapshot_dir(&dir, "", &mut files).map_err(|e| {
                        format!("Could not snapshot '{}' for atomic batch: {e}", op.name)
                    })?;
                    Some(files)
                }
                None => None,
            };
            let adopted = pre.is_none()
                && target
                    .as_ref()
                    .is_some_and(|path| Dir::open_ambient_dir(path, ambient_authority()).is_ok());
            saved.push(Saved {
                name: op.name.clone(),
                pre,
                files,
                target,
                adopted,
            });
        }
        Ok(saved)
    }

    /// Restore every snapshot; the note says whether that worked.
    fn rollback(&self, saved: &[Saved]) -> String {
        let mut notes = Vec::new();
        for item in saved {
            if let Err(error) = self.restore(item) {
                notes.push(format!("ROLLBACK FAILED for '{}' ({error})", item.name));
            }
        }
        if notes.is_empty() {
            "all touched skills rolled back".to_owned()
        } else {
            notes.join("; ")
        }
    }

    fn restore(&self, item: &Saved) -> Result<(), String> {
        if let (Some(location), Some(files)) = (&item.pre, &item.files) {
            let dir = self.open_location(location)?;
            return restore_dir(&dir, files);
        }
        let (root_path, rel) = if let Some(location) = self.skills.find_location(&item.name) {
            (location.root, location.rel)
        } else if let Some(target) = &item.target {
            let create_root = self.create_root();
            let Ok(relative) = target.strip_prefix(&create_root) else {
                return Ok(());
            };
            (create_root, relative.to_string_lossy().replace('\\', "/"))
        } else {
            return Ok(());
        };
        let parts = Self::rel_parts(&rel);
        if parts.is_empty() {
            return Ok(());
        }
        let root = self.open_root(&root_path, false)?;
        let Ok(dir) = walk(&root, &parts, false) else {
            return Ok(());
        };
        if item.adopted {
            return empty_dir(&dir);
        }
        drop(dir);
        let parent = walk(&root, &parts[..parts.len() - 1], false)?;
        parent
            .remove_dir_all(OsStr::new(&parts[parts.len() - 1]))
            .map_err(|e| io_text(&e))?;
        drop(parent);
        rmdir_if_empty(&root, &parts[..parts.len() - 1]);
        Ok(())
    }
}

struct Saved {
    name: String,
    pre: Option<SkillLocation>,
    files: Option<Snapshot>,
    target: Option<PathBuf>,
    adopted: bool,
}

#[cfg(test)]
mod tests;

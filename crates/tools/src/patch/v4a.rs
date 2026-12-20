//! V4A multi-file patches (`*** Begin Patch`), ported from the pinned
//! `tools/patch_parser.py`. Every operation is validated against a simulated
//! overlay before any file is touched; the apply phase then runs in order and
//! reports failures without rolling back, as upstream does.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{
    GUTTER_STRIPPED_NOTE, NO_MATCH, Replacement, boundary_note, diff_between, is_already_applied,
    is_python_whitespace, miss_suffix, no_match_hint, redact, replace_text,
};
use crate::lint::Toolchain;
use crate::lsp::LspService;
use crate::read_file::MAX_FILE_BYTES;
use crate::workspace::{Workspace, WorkspaceRead, WorkspaceWrite};
use crate::write_file;

const EMPTY_ANCHOR: &str = "old_string is empty — nothing to match. Set old_string to the exact existing text the replacement should replace (read the file first if unsure). To create a new file or fully rewrite one, use write_file instead. Do not re-send this call unchanged.";
const BLANK_ANCHOR: &str = "old_string is only whitespace — provide non-blank text to match. Set it to the exact existing text the replacement should replace (read the file first if unsure). Do not re-send this call unchanged.";
const NOT_FOUND_HINT: &str = "old_string not found. Use read_file to verify the current content, or search_files to locate the text.";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Add,
    Update,
    Delete,
    Move,
}

#[derive(Debug, Default)]
struct Hunk {
    hint: Option<String>,
    lines: Vec<(char, String)>,
}

#[derive(Debug)]
struct Op {
    kind: Kind,
    path: String,
    new_path: Option<String>,
    hunks: Vec<Hunk>,
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static V4A pattern")
}

static BEGIN: LazyLock<Regex> = LazyLock::new(|| regex(r"^\*\*\*\s*Begin\s+Patch\s*$"));
static END: LazyLock<Regex> = LazyLock::new(|| regex(r"^\*\*\*\s*End\s+Patch\s*$"));
static UPDATE: LazyLock<Regex> = LazyLock::new(|| regex(r"^\*\*\*\s*Update\s+File:\s*(.+)"));
static ADD: LazyLock<Regex> = LazyLock::new(|| regex(r"^\*\*\*\s*Add\s+File:\s*(.+)"));
static DELETE: LazyLock<Regex> = LazyLock::new(|| regex(r"^\*\*\*\s*Delete\s+File:\s*(.+)"));
static MOVE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^\*\*\*\s*Move\s+File:\s*(.+?)\s*->\s*(.+)"));
static HINT: LazyLock<Regex> = LazyLock::new(|| regex(r"^@@\s*(.+?)\s*@@"));
static SINGLE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?m)^\*\*\*\s*(Update|Add|Delete)\s+File:\s*(.+)$"));
static MOVE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?m)^\*\*\*\s*Move\s+File:\s*(.+?)\s*->\s*(.+)$"));

/// Python's `repr()` for a header path in parse errors.
fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut output = String::from(quote);
    for ch in text.chars() {
        match ch {
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            ch if ch == quote => {
                output.push('\\');
                output.push(ch);
            }
            ch if ch.is_control() => output.push_str(&format!("\\x{:02x}", ch as u32)),
            ch => output.push(ch),
        }
    }
    output.push(quote);
    output
}

fn parse(patch: &str, shown: &dyn Fn(&str) -> String) -> Result<Vec<Op>, String> {
    let lines: Vec<&str> = patch
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let mut start = None;
    let mut end = lines.len();
    for (index, line) in lines.iter().enumerate() {
        if BEGIN.is_match(line) {
            start = Some(index);
        } else if END.is_match(line) {
            end = index;
            break;
        }
    }
    let mut operations: Vec<Op> = Vec::new();
    let mut current: Option<Op> = None;
    let mut hunk: Option<Hunk> = None;

    fn flush_hunk(current: &mut Option<Op>, hunk: &mut Option<Hunk>) {
        if let (Some(op), Some(found)) = (current.as_mut(), hunk.take())
            && !found.lines.is_empty()
        {
            op.hunks.push(found);
        }
    }
    fn flush(operations: &mut Vec<Op>, current: &mut Option<Op>, hunk: &mut Option<Hunk>) {
        if current.is_some() {
            flush_hunk(current, hunk);
            operations.extend(current.take());
        }
    }

    let first = start.map_or(0, |index| index + 1);
    for line in &lines[first..end] {
        let marker = [
            (Kind::Update, &*UPDATE),
            (Kind::Add, &*ADD),
            (Kind::Delete, &*DELETE),
            (Kind::Move, &*MOVE),
        ]
        .into_iter()
        .find_map(|(kind, pattern)| pattern.captures(line).map(|found| (kind, found)));
        if let Some((kind, found)) = marker {
            flush(&mut operations, &mut current, &mut hunk);
            let op = Op {
                kind,
                path: python_strip(&found[1]).to_owned(),
                new_path: (kind == Kind::Move).then(|| python_strip(&found[2]).to_owned()),
                hunks: Vec::new(),
            };
            hunk = (kind == Kind::Add).then(Hunk::default);
            if matches!(kind, Kind::Delete | Kind::Move) {
                operations.push(op);
                hunk = None;
            } else {
                current = Some(op);
            }
        } else if line.starts_with("@@") {
            if current.is_some() {
                flush_hunk(&mut current, &mut hunk);
                hunk = Some(Hunk {
                    hint: HINT.captures(line).map(|found| found[1].to_owned()),
                    lines: Vec::new(),
                });
            }
        } else if current.is_some()
            && let Some(first) = line.chars().next()
        {
            let hunk = hunk.get_or_insert_with(Hunk::default);
            if matches!(first, '+' | '-' | ' ') {
                hunk.lines.push((first, line[1..].to_owned()));
            } else if first != '\\' {
                hunk.lines.push((' ', (*line).to_owned()));
            }
        }
    }
    flush(&mut operations, &mut current, &mut hunk);
    let mut errors = Vec::new();
    for op in &operations {
        if op.path.is_empty() {
            errors.push("Operation with empty file path".to_owned());
        }
        if op.kind == Kind::Update && op.hunks.is_empty() {
            errors.push(format!(
                "UPDATE {}: no hunks found",
                py_repr(&shown(&op.path))
            ));
        }
        if op.kind == Kind::Move && op.new_path.as_deref().is_none_or(str::is_empty) {
            errors.push(format!(
                "MOVE {}: missing destination path (expected 'src -> dst')",
                py_repr(&shown(&op.path))
            ));
        }
    }
    if errors.is_empty() {
        Ok(operations)
    } else {
        Err(format!("Parse error: {}", errors.join("; ")))
    }
}

fn python_strip(text: &str) -> &str {
    text.trim_matches(is_python_whitespace)
}

fn body(arguments: &Value) -> io::Result<&str> {
    arguments
        .get("patch")
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::other("patch requires a V4A patch string"))
}

/// Every path named by a header anywhere in the text, in upstream's order:
/// Update/Add/Delete headers first, then both ends of each Move. The boolean is
/// whether the header writes text content (Update/Add).
fn header_entries(patch: &str) -> io::Result<Vec<(PathBuf, String, bool)>> {
    let mut headers: Vec<(String, bool)> = SINGLE_HEADER
        .captures_iter(patch)
        .map(|found| (found[2].to_owned(), matches!(&found[1], "Update" | "Add")))
        .collect();
    for found in MOVE_HEADER.captures_iter(patch) {
        headers.push((found[1].to_owned(), false));
        headers.push((found[2].to_owned(), false));
    }
    let mut paths = Vec::with_capacity(headers.len());
    for (raw, text_write) in headers {
        let raw = python_strip(&raw);
        if Path::new(raw)
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(io::Error::other(format!(
                "V4A patch header contains '..' traversal: {}. Use the agent's cwd-relative path (no '..') or an absolute path in '*** Update File:' / '*** Add File:' / '*** Delete File:' / '*** Move File:' headers.",
                py_repr(raw)
            )));
        }
        if raw.is_empty() {
            continue; // reported as a parse error with upstream's wording
        }
        paths.push((
            write_file::target_path(raw, text_write)?,
            raw.to_owned(),
            text_write,
        ));
    }
    Ok(paths)
}

fn header_paths(patch: &str) -> io::Result<Vec<(PathBuf, String)>> {
    header_entries(patch).map(|entries| {
        entries
            .into_iter()
            .map(|(path, raw, _)| (path, raw))
            .collect()
    })
}

pub(super) fn preflight(workspace: &Workspace, arguments: &Value) -> io::Result<()> {
    for (path, raw, text_write) in header_entries(body(arguments)?)? {
        write_file::check_write_target(workspace, &path, &raw, text_write)?;
    }
    Ok(())
}

struct Planned {
    kind: Kind,
    rel: PathBuf,
    shown: String,
    new_rel: Option<PathBuf>,
    new_shown: Option<String>,
    hunks: Vec<Hunk>,
}

fn plan(workspace: &Workspace, operations: Vec<Op>) -> io::Result<Vec<Planned>> {
    operations
        .into_iter()
        .map(|op| {
            let text_write = matches!(op.kind, Kind::Add | Kind::Update);
            let rel = write_file::target_path(&op.path, text_write)?;
            if text_write {
                write_file::check_write_target(workspace, &rel, &op.path, true)?;
            }
            let new_rel = op
                .new_path
                .as_deref()
                .map(|path| write_file::target_path(path, false))
                .transpose()?;
            Ok(Planned {
                kind: op.kind,
                shown: workspace.resolved_path(&rel).display().to_string(),
                new_shown: new_rel
                    .as_deref()
                    .map(|path| workspace.resolved_path(path).display().to_string()),
                rel,
                new_rel,
                hunks: op.hunks,
            })
        })
        .collect()
}

enum Disk {
    File(Result<String, String>),
    Missing,
    NotRegular,
    Failed(String),
}

fn read_disk(workspace: &Workspace, rel: &Path) -> Disk {
    match workspace.read(rel, MAX_FILE_BYTES) {
        Ok(WorkspaceRead::File(snapshot)) => Disk::File(
            std::str::from_utf8(&snapshot.bytes)
                .map(|text| text.strip_prefix('\u{feff}').unwrap_or(text).to_owned())
                .map_err(|error| error.to_string()),
        ),
        Ok(WorkspaceRead::Directory { .. }) => Disk::NotRegular,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Disk::Missing,
        Err(error) => Disk::Failed(error.to_string()),
    }
}

fn read_error(disk: &Disk, shown: &str) -> Option<String> {
    match disk {
        Disk::File(Ok(_)) => None,
        Disk::File(Err(error)) | Disk::Failed(error) => Some(error.clone()),
        Disk::Missing => Some(format!("File not found: {shown}")),
        Disk::NotRegular => Some(format!(
            "Cannot read '{shown}': not a regular file (directory, dangling symlink, FIFO, socket, or device). Reading it could block indefinitely."
        )),
    }
}

fn split_hunk(hunk: &Hunk) -> (Vec<&str>, Vec<&str>) {
    let search = hunk
        .lines
        .iter()
        .filter(|(prefix, _)| *prefix != '+')
        .map(|(_, text)| text.as_str())
        .collect();
    let replace = hunk
        .lines
        .iter()
        .filter(|(prefix, _)| *prefix != '-')
        .map(|(_, text)| text.as_str())
        .collect();
    (search, replace)
}

fn added_text(hunks: &[Hunk]) -> Vec<&str> {
    hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .filter(|(prefix, _)| *prefix == '+')
        .map(|(_, text)| text.as_str())
        .collect()
}

/// Occurrences of `needle`, advancing one character per hit so overlaps count.
fn count_occurrences(text: &str, needle: &str) -> usize {
    text.char_indices()
        .filter(|(index, _)| text[*index..].starts_with(needle))
        .count()
}

/// Upstream `fuzzy_find_and_replace` for one non-replace-all hunk: the new
/// text, or the error that upstream attaches to a zero-count result.
fn locate(
    content: &str,
    pattern: &str,
    replacement: &str,
) -> Result<(String, Option<&'static str>, bool), String> {
    if pattern.is_empty() {
        return Err(EMPTY_ANCHOR.to_owned());
    }
    if pattern.chars().all(is_python_whitespace) {
        return Err(BLANK_ANCHOR.to_owned());
    }
    let edit = Replacement {
        path: PathBuf::new(),
        old: pattern,
        new: replacement,
        all: false,
    };
    match replace_text(content, &edit) {
        Ok(Some(replaced)) => Ok((replaced.text, replaced.similarity, replaced.gutter_stripped)),
        Ok(None) => Err(format!("{NO_MATCH}{}", miss_suffix(content, pattern))),
        Err(error) => Err(error.to_string()),
    }
}

#[derive(Default)]
struct Overlay {
    content: HashMap<PathBuf, String>,
    removed: HashSet<PathBuf>,
}

enum Occupancy {
    Free,
    Exists,
    Unknown(String),
}

fn validate(workspace: &Workspace, planned: &[Planned]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut real_changes = 0usize;
    let mut overlay = Overlay::default();

    let read = |overlay: &Overlay, rel: &Path, shown: &str| -> Result<String, String> {
        if let Some(content) = overlay.content.get(rel) {
            return Ok(content.clone());
        }
        if overlay.removed.contains(rel) {
            return Err("file not found".to_owned());
        }
        let disk = read_disk(workspace, rel);
        match read_error(&disk, shown) {
            Some(error) => Err(error),
            None => match disk {
                Disk::File(Ok(content)) => Ok(content),
                _ => Err("unreadable".to_owned()),
            },
        }
    };
    let occupied = |overlay: &Overlay, rel: &Path, shown: &str| -> Occupancy {
        if overlay.content.contains_key(rel) {
            return Occupancy::Exists;
        }
        if overlay.removed.contains(rel) {
            return Occupancy::Free;
        }
        match read_disk(workspace, rel) {
            Disk::File(_) => Occupancy::Exists,
            Disk::Missing => Occupancy::Free,
            other => Occupancy::Unknown(
                read_error(&other, shown).unwrap_or_else(|| "unreadable".to_owned()),
            ),
        }
    };

    for op in planned {
        match op.kind {
            Kind::Update => {
                let mut simulated = match read(&overlay, &op.rel, &op.shown) {
                    Ok(content) => content,
                    Err(error) => {
                        errors.push(format!("{}: {error}", op.shown));
                        continue;
                    }
                };
                for (index, hunk) in op.hunks.iter().enumerate() {
                    let (search, replace) = split_hunk(hunk);
                    if search == replace {
                        real_changes += usize::from(
                            hunk.lines
                                .iter()
                                .any(|(prefix, _)| matches!(prefix, '+' | '-')),
                        );
                        continue;
                    }
                    real_changes += 1;
                    if search.is_empty() {
                        if let Some(hint) = &hunk.hint {
                            let count = count_occurrences(&simulated, hint);
                            if count == 0 {
                                errors.push(format!(
                                    "{}: addition-only hunk context hint '{hint}' not found",
                                    op.shown
                                ));
                            } else if count > 1 {
                                errors.push(format!(
                                    "{}: addition-only hunk context hint '{hint}' is ambiguous ({count} occurrences)",
                                    op.shown
                                ));
                            }
                        }
                        continue;
                    }
                    let (pattern, replacement) = (search.join("\n"), replace.join("\n"));
                    match locate(&simulated, &pattern, &replacement) {
                        Ok((changed, ..)) => simulated = changed,
                        Err(_) if is_already_applied(&simulated, &pattern, &replacement) => {}
                        Err(error) => {
                            let hint = no_match_hint(&error, &pattern, &simulated);
                            let label = hunk
                                .hint
                                .as_ref()
                                .map_or_else(|| "(no hint)".to_owned(), |hint| format!("'{hint}'"));
                            errors.push(format!(
                                "{}: hunk {} {label} not found — {error}{hint}",
                                op.shown,
                                index + 1
                            ));
                        }
                    }
                }
                if let Err(error) = write_file::validate_text(&simulated)
                    .and_then(|()| write_file::validate_syntax(&op.rel, &simulated))
                {
                    errors.push(format!("{}: {error}", op.shown));
                }
                overlay.removed.remove(&op.rel);
                overlay.content.insert(op.rel.clone(), simulated);
            }
            Kind::Delete => {
                real_changes += 1;
                match read(&overlay, &op.rel, &op.shown) {
                    Ok(_) => {
                        overlay.content.remove(&op.rel);
                        overlay.removed.insert(op.rel.clone());
                    }
                    Err(error) if error.starts_with("file exceeds") => {
                        overlay.content.remove(&op.rel);
                        overlay.removed.insert(op.rel.clone());
                    }
                    Err(_) => errors.push(format!("{}: file not found for deletion", op.shown)),
                }
            }
            Kind::Move => {
                real_changes += 1;
                let (Some(new_rel), Some(new_shown)) = (&op.new_rel, &op.new_shown) else {
                    errors.push(format!(
                        "{}: MOVE operation missing destination path",
                        op.shown
                    ));
                    continue;
                };
                let source = read(&overlay, &op.rel, &op.shown);
                if source.is_err() {
                    errors.push(format!("{}: source file not found for move", op.shown));
                }
                match occupied(&overlay, new_rel, new_shown) {
                    Occupancy::Exists => errors.push(format!(
                        "{new_shown}: destination already exists — move would overwrite"
                    )),
                    Occupancy::Unknown(reason) => errors.push(format!(
                        "{new_shown}: could not confirm the path is free — {reason}"
                    )),
                    Occupancy::Free => {
                        if let Ok(content) = source {
                            overlay.removed.remove(new_rel);
                            overlay.content.insert(new_rel.clone(), content);
                            overlay.content.remove(&op.rel);
                            overlay.removed.insert(op.rel.clone());
                        }
                    }
                }
            }
            Kind::Add => {
                real_changes += 1;
                match occupied(&overlay, &op.rel, &op.shown) {
                    Occupancy::Exists => errors.push(format!(
                        "{}: file already exists — use Update File, not Add File",
                        op.shown
                    )),
                    Occupancy::Unknown(reason) => errors.push(format!(
                        "{}: could not confirm the path is free — {reason}",
                        op.shown
                    )),
                    Occupancy::Free => {
                        let content = added_text(&op.hunks).join("\n");
                        if let Err(error) = write_file::validate_text(&content)
                            .and_then(|()| write_file::validate_syntax(&op.rel, &content))
                        {
                            errors.push(format!("{}: {error}", op.shown));
                        }
                        overlay.removed.remove(&op.rel);
                        overlay.content.insert(op.rel.clone(), content);
                    }
                }
            }
        }
    }
    if errors.is_empty() && real_changes == 0 {
        errors.push("Patch contains no changes (only context lines were provided)".to_owned());
    }
    errors
}

fn bullets(errors: &[String]) -> String {
    errors
        .iter()
        .map(|error| format!("  • {error}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn failure(error: String) -> Value {
    let mut value = json!({"success": false, "error": error});
    if value["error"]
        .as_str()
        .is_some_and(|text| text.contains("Could not find"))
    {
        value["_hint"] = json!(NOT_FOUND_HINT);
    }
    value
}

/// Upstream `_insert_addition_only`.
fn insert_addition_only(content: &str, hint: Option<&str>, insert: &str) -> Result<String, String> {
    if let Some(hint) = hint {
        let count = count_occurrences(content, hint);
        if count > 1 {
            return Err(format!(
                "Addition-only hunk: context hint '{hint}' is ambiguous ({count} occurrences) — provide a more unique hint"
            ));
        }
        if count == 1 {
            let at = content.find(hint).unwrap_or(0);
            return Ok(match content[at..].find('\n') {
                None => format!("{content}\n{insert}"),
                Some(offset) => {
                    let eol = at + offset + 1;
                    format!("{}{insert}\n{}", &content[..eol], &content[eol..])
                }
            });
        }
    }
    Ok(format!("{}\n{insert}\n", content.trim_end_matches('\n')))
}

/// Byte offset of the `index`-th character (clamped to the end).
fn byte_of_char(text: &str, index: usize) -> usize {
    text.char_indices()
        .nth(index)
        .map_or(text.len(), |(offset, _)| offset)
}

fn apply_hunks(
    content: &str,
    hunks: &[Hunk],
) -> Result<(String, Vec<&'static str>, Vec<String>), String> {
    let mut current = content.to_owned();
    let mut strategies = Vec::new();
    let mut notes = Vec::new();
    for hunk in hunks {
        let (search, replace) = split_hunk(hunk);
        if !search.is_empty() && search == replace {
            continue;
        }
        let (pattern, replacement) = (search.join("\n"), replace.join("\n"));
        if search.is_empty() {
            current = insert_addition_only(&current, hunk.hint.as_deref(), &replacement)?;
            continue;
        }
        let mut error = match locate(&current, &pattern, &replacement) {
            Ok((changed, strategy, gutter)) => {
                current = changed;
                strategies.extend(strategy);
                if gutter {
                    notes.push(GUTTER_STRIPPED_NOTE.to_owned());
                }
                continue;
            }
            Err(error) => error,
        };
        // Retry inside a window around the context hint, if any.
        if let Some(position) = hunk.hint.as_deref().and_then(|hint| current.find(hint)) {
            let center = current[..position].chars().count();
            let total = current.chars().count();
            let start = byte_of_char(&current, center.saturating_sub(500));
            let end = byte_of_char(&current, (center + 2000).min(total));
            match locate(&current[start..end], &pattern, &replacement) {
                Ok((window, strategy, gutter)) => {
                    current = format!("{}{window}{}", &current[..start], &current[end..]);
                    strategies.extend(strategy);
                    if gutter {
                        notes.push(GUTTER_STRIPPED_NOTE.to_owned());
                    }
                    continue;
                }
                Err(window_error) => error = window_error,
            }
        }
        if is_already_applied(&current, &pattern, &replacement) {
            continue;
        }
        let hint = no_match_hint(&error, &pattern, &current);
        return Err(format!("Could not apply hunk: {error}{hint}"));
    }
    Ok((current, strategies, notes))
}

enum Outcome {
    Applied(String),
    /// An update whose similarity-located span deserves a review note.
    Noted(String, String),
    Failed(String),
}

fn apply_op(
    workspace: &Workspace,
    op: &Planned,
    cancel: &CancellationToken,
) -> io::Result<Outcome> {
    let failed = |message: String| Ok(Outcome::Failed(message));
    match op.kind {
        Kind::Add => {
            let lines = added_text(&op.hunks);
            let content = lines.join("\n");
            match read_disk(workspace, &op.rel) {
                Disk::Missing => {}
                Disk::File(_) => {
                    return failed(format!(
                        "{}: file already exists — use Update File, not Add File",
                        op.shown
                    ));
                }
                other => {
                    let reason = read_error(&other, &op.shown).unwrap_or_default();
                    return failed(format!(
                        "{}: could not confirm the path is free — {reason}",
                        op.shown
                    ));
                }
            }
            match workspace.write_file(&op.rel, content.as_bytes(), MAX_FILE_BYTES, cancel)? {
                WorkspaceWrite::Written { .. } => {}
                _ => {
                    return failed(format!(
                        "{}: file already exists — use Update File, not Add File",
                        op.shown
                    ));
                }
            }
            let shown = if lines.is_empty() {
                String::new()
            } else {
                redact(&content)
                    .split('\n')
                    .map(|line| format!("+{line}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok(Outcome::Applied(format!(
                "--- /dev/null\n+++ b/{}\n{shown}",
                op.shown
            )))
        }
        Kind::Delete => {
            let snapshot = match workspace.read(&op.rel, MAX_FILE_BYTES) {
                Ok(WorkspaceRead::File(snapshot)) => snapshot,
                Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
                    // Delete needs no content: a file past the read limit stays deletable.
                    return match workspace.remove_unread(&op.rel, cancel)? {
                        WorkspaceWrite::Written { .. } => {
                            Ok(Outcome::Applied(format!("# Deleted: {}", op.shown)))
                        }
                        _ => failed(
                            "The file changed during patch. Read the current file and retry the edit."
                                .to_owned(),
                        ),
                    };
                }
                _ => return failed(format!("Cannot delete {}: file not found", op.shown)),
            };
            let before = String::from_utf8_lossy(&snapshot.bytes).into_owned();
            match workspace.remove_snapshot(&op.rel, &snapshot, MAX_FILE_BYTES, cancel)? {
                WorkspaceWrite::Written { .. } => {}
                _ => {
                    return failed(
                        "The file changed during patch. Read the current file and retry the edit."
                            .to_owned(),
                    );
                }
            }
            let diff = diff_between(&before, "", &format!("a/{}", op.shown), "/dev/null");
            Ok(Outcome::Applied(if diff.is_empty() {
                format!("# Deleted: {}", op.shown)
            } else {
                diff
            }))
        }
        Kind::Move => {
            let (Some(new_rel), Some(new_shown)) = (&op.new_rel, &op.new_shown) else {
                return failed("MOVE operation missing destination path".to_owned());
            };
            match read_disk(workspace, new_rel) {
                Disk::Missing => {}
                Disk::File(_) => {
                    return failed(format!(
                        "{new_shown}: destination already exists — move would overwrite"
                    ));
                }
                other => {
                    let reason = read_error(&other, new_shown).unwrap_or_default();
                    return failed(format!(
                        "{new_shown}: could not confirm the destination is free — {reason}"
                    ));
                }
            }
            let WorkspaceRead::File(snapshot) = workspace.read(&op.rel, MAX_FILE_BYTES)? else {
                return failed("source is not a regular file".to_owned());
            };
            match workspace.move_snapshot(&op.rel, &snapshot, new_rel, MAX_FILE_BYTES, cancel) {
                Ok(WorkspaceWrite::Written { .. }) => {}
                Ok(_) => {
                    return failed(
                        "The file changed during patch. Read the current file and retry the edit."
                            .to_owned(),
                    );
                }
                Err(error) => return failed(error.to_string()),
            }
            Ok(Outcome::Applied(format!(
                "# Moved: {} -> {new_shown}",
                op.shown
            )))
        }
        Kind::Update => {
            let disk = workspace.read(&op.rel, MAX_FILE_BYTES);
            let snapshot = match disk {
                Ok(WorkspaceRead::File(snapshot)) => snapshot,
                Ok(WorkspaceRead::Directory { .. }) => {
                    return failed("Cannot read file: not a regular file".to_owned());
                }
                Err(error) => return failed(format!("Cannot read file: {error}")),
            };
            let content = match std::str::from_utf8(&snapshot.bytes) {
                Ok(text) => text.strip_prefix('\u{feff}').unwrap_or(text),
                Err(error) => return failed(format!("Cannot read file: {error}")),
            };
            let (changed, strategies, mut notes) = match apply_hunks(content, &op.hunks) {
                Ok(done) => done,
                Err(error) => return failed(error),
            };
            if changed == content {
                return Ok(Outcome::Applied(String::new()));
            }
            write_file::validate_text(&changed)?;
            write_file::validate_syntax(&op.rel, &changed)?;
            match workspace.replace_snapshot(
                &op.rel,
                &snapshot,
                changed.as_bytes(),
                MAX_FILE_BYTES,
                cancel,
            )? {
                WorkspaceWrite::Written { .. } => {}
                _ => {
                    return failed(
                        "The file changed during patch. Read the current file and retry the edit."
                            .to_owned(),
                    );
                }
            }
            let diff = diff_between(
                content,
                &changed,
                &format!("a/{}", op.shown),
                &format!("b/{}", op.shown),
            );
            notes.extend(boundary_note(
                &strategies,
                "the hunk's",
                &format!(" in {}", op.shown),
            ));
            Ok(if notes.is_empty() {
                Outcome::Applied(diff)
            } else {
                Outcome::Noted(diff, notes.join("\n"))
            })
        }
    }
}

/// Upstream `_edit_warnings` for a V4A patch: one stale warning per header
/// path, joined with ` | `.
pub(super) fn stale_warning(workspace: &Workspace, arguments: &Value) -> Option<String> {
    let headers = header_paths(body(arguments).ok()?).ok()?;
    let warnings: Vec<String> = headers
        .iter()
        .filter_map(|(rel, _)| workspace.stale_warning(rel))
        .collect();
    (!warnings.is_empty()).then(|| warnings.join(" | "))
}

pub(super) fn apply(
    workspace: &Workspace,
    arguments: &Value,
    cancel: &CancellationToken,
    tools: &Toolchain,
    lsp: &std::sync::Arc<LspService>,
) -> io::Result<Value> {
    let patch = body(arguments)?;
    let headers = header_paths(patch)?;
    let shown = |raw: &str| {
        write_file::target_path(raw, false).map_or_else(
            |_| raw.to_owned(),
            |rel| workspace.resolved_path(&rel).display().to_string(),
        )
    };
    let operations = match parse(patch, &shown) {
        Ok(operations) => operations,
        Err(error) => return Ok(failure(format!("Failed to parse patch: {error}"))),
    };
    let planned = plan(workspace, operations)?;
    let errors = validate(workspace, &planned);
    if !errors.is_empty() {
        return Ok(failure(format!(
            "Patch validation failed (no files were modified):\n{}",
            bullets(&errors)
        )));
    }
    let (mut created, mut deleted, mut modified) = (Vec::new(), Vec::new(), Vec::new());
    let mut diffs = Vec::new();
    let mut errors = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut lint = serde_json::Map::new();
    let mut lsp_blocks: Vec<String> = Vec::new();
    for op in &planned {
        let verb = match op.kind {
            Kind::Add => "add",
            Kind::Delete => "delete",
            Kind::Move => "move",
            Kind::Update => "update",
        };
        let pre = match op.kind {
            Kind::Update => write_file::pre_content(workspace, &op.rel, Some(lsp)),
            _ => None,
        };
        match apply_op(workspace, op, cancel) {
            Ok(outcome @ (Outcome::Applied(_) | Outcome::Noted(..))) => {
                let diff = match outcome {
                    Outcome::Applied(diff) => diff,
                    Outcome::Noted(diff, note) => {
                        notes.push(note);
                        diff
                    }
                    Outcome::Failed(_) => unreachable!(),
                };
                if matches!(op.kind, Kind::Add)
                    || (matches!(op.kind, Kind::Update) && !diff.is_empty())
                {
                    let resolved = workspace.resolved_path(&op.rel);
                    let post = std::fs::read(&resolved)
                        .ok()
                        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
                    let lint_result =
                        write_file::lint_with(tools, &resolved, pre.as_deref(), post.as_deref());
                    if let Some(block) = write_file::lsp_diagnostics_for_edit(
                        lsp,
                        workspace,
                        &resolved,
                        &lint_result,
                        pre.as_deref(),
                        post.as_deref(),
                    ) {
                        lsp_blocks.push(block);
                    }
                    lint.insert(op.shown.clone(), lint_result.to_value());
                }
                match op.kind {
                    Kind::Add => created.push(op.shown.clone()),
                    Kind::Delete => deleted.push(op.shown.clone()),
                    Kind::Move => modified.push(format!(
                        "{} -> {}",
                        op.shown,
                        op.new_shown.as_deref().unwrap_or_default()
                    )),
                    Kind::Update => modified.push(op.shown.clone()),
                }
                diffs.push(diff);
            }
            Ok(Outcome::Failed(error)) => {
                errors.push(format!("Failed to {verb} {}: {error}", op.shown));
            }
            Err(error) => errors.push(format!("Error processing {}: {error}", op.shown)),
        }
    }
    let mut result = json!({"success": errors.is_empty()});
    let diff = diffs.join("\n");
    if !diff.is_empty() {
        result["diff"] = json!(diff);
    }
    if errors.is_empty() {
        let resolved: Vec<String> = headers
            .iter()
            .map(|(rel, _)| workspace.resolved_path(rel).display().to_string())
            .collect();
        if resolved.len() == 1 {
            result["resolved_path"] = json!(resolved[0]);
        }
        if !resolved.is_empty() {
            result["files_modified"] = json!(resolved);
        }
    } else if !modified.is_empty() {
        result["files_modified"] = json!(modified);
    }
    notes.dedup();
    if !notes.is_empty() {
        result["note"] = json!(notes.join("\n"));
    }
    if !lint.is_empty() {
        result["lint"] = Value::Object(lint);
    }
    if !lsp_blocks.is_empty() {
        result["lsp_diagnostics"] = json!(lsp_blocks.join("\n\n"));
    }
    if !created.is_empty() {
        result["files_created"] = json!(created);
    }
    if !deleted.is_empty() {
        result["files_deleted"] = json!(deleted);
    }
    if !errors.is_empty() {
        let failed = failure(format!(
            "Apply phase failed (state may be inconsistent — run `git diff` to assess):\n{}",
            bullets(&errors)
        ));
        result["error"] = failed["error"].clone();
        if let Some(hint) = failed.get("_hint") {
            result["_hint"] = hint.clone();
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patch::GUTTER_MISS_SUFFIX;

    fn parsed(text: &str) -> Vec<Op> {
        parse(text, &str::to_owned).unwrap()
    }

    #[test]
    fn parses_every_operation_and_hint() {
        let ops = parsed(
            "*** Begin Patch\r\n*** Update File: a.txt\r\n@@ fn main @@\r\n ctx\r\n-old\r\n+new\r\n\\ No newline at end of file\r\n*** Add File: b.txt\r\n+one\r\n+two\r\n*** Delete File: c.txt\r\n*** Move File: d.txt -> e.txt\r\n*** End Patch\r\n",
        );
        assert_eq!(ops.len(), 4);
        assert_eq!(ops[0].hunks[0].hint.as_deref(), Some("fn main"));
        assert_eq!(
            ops[0].hunks[0].lines,
            [
                (' ', "ctx".to_owned()),
                ('-', "old".to_owned()),
                ('+', "new".to_owned())
            ]
        );
        assert_eq!(added_text(&ops[1].hunks), ["one", "two"]);
        assert_eq!(ops[2].kind, Kind::Delete);
        assert_eq!(ops[3].new_path.as_deref(), Some("e.txt"));
    }

    #[test]
    fn content_lines_cannot_forge_markers_or_blank_context() {
        let ops = parsed(
            "*** Begin Patch\n*** Add File: a.txt\n+*** End Patch\n+x\n\n+y\n*** End Patch\n*** Delete File: ignored\n",
        );
        assert_eq!(added_text(&ops[0].hunks), ["*** End Patch", "x", "y"]);
        assert_eq!(ops.len(), 1);
    }

    #[test]
    fn reports_parse_errors_with_upstream_wording() {
        let error = parse(
            "*** Begin Patch\n*** Update File: a.txt\n*** Move File: b -> \n*** End Patch",
            &str::to_owned,
        )
        .unwrap_err();
        assert_eq!(
            error,
            "Parse error: UPDATE 'a.txt': no hunks found; MOVE 'b': missing destination path (expected 'src -> dst')"
        );
        let error = parse("*** Update File: it's.txt\n", &str::to_owned).unwrap_err();
        assert_eq!(error, "Parse error: UPDATE \"it's.txt\": no hunks found");
    }

    #[test]
    fn header_paths_reject_traversal_and_denylisted_names() {
        let error = header_paths("*** Add File: ../x\n")
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("V4A patch header contains '..' traversal: '../x'."));
        assert!(header_paths("*** Add File: /etc/passwd\n").is_err());
        assert!(header_paths("*** Delete File: .git/config\n").is_err());
        assert!(header_paths("*** Move File: a.txt -> .env\n").is_err());
        assert!(header_paths("*** Add File: report.docx\n").is_err());
        assert!(header_paths("*** Add File: report.pdf\n").is_ok());
        assert!(header_paths("*** Delete File: report.pdf\n").is_ok());
        let paths = header_paths("*** Move File: a -> b\n*** Add File: c\n").unwrap();
        let raw: Vec<_> = paths.iter().map(|(_, raw)| raw.as_str()).collect();
        assert_eq!(raw, ["c", "a", "b"]);
    }

    fn workspace(files: &[(&str, &str)]) -> (tempfile::TempDir, Workspace) {
        let temporary = tempfile::tempdir().unwrap();
        let project = temporary.path().join("project");
        std::fs::create_dir(&project).unwrap();
        for (name, content) in files {
            let path = project.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let workspace = Workspace::open(&project, &temporary.path().join("state")).unwrap();
        (temporary, workspace)
    }

    fn run(workspace: &Workspace, patch: &str) -> Value {
        let tools = Toolchain::system();
        let lsp = crate::lsp::service_for(None);
        apply(
            workspace,
            &json!({"patch": patch}),
            &CancellationToken::new(),
            &tools,
            &lsp,
        )
        .unwrap()
    }

    fn text(temporary: &tempfile::TempDir, name: &str) -> Option<String> {
        std::fs::read_to_string(temporary.path().join("project").join(name)).ok()
    }

    #[test]
    fn applies_add_update_delete_and_move_together() {
        let (temporary, workspace) = workspace(&[
            ("a.txt", "one\ntwo\nthree\n"),
            ("gone.txt", "bye\n"),
            ("old.txt", "keep\n"),
        ]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Update File: a.txt\n@@ one @@\n-two\n+TWO\n*** Add File: sub/new.txt\n+hi\n+there\n*** Delete File: gone.txt\n*** Move File: old.txt -> moved.txt\n*** End Patch",
        );
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(text(&temporary, "a.txt").unwrap(), "one\nTWO\nthree\n");
        assert_eq!(text(&temporary, "sub/new.txt").unwrap(), "hi\nthere");
        assert!(text(&temporary, "gone.txt").is_none());
        assert!(text(&temporary, "old.txt").is_none());
        assert_eq!(text(&temporary, "moved.txt").unwrap(), "keep\n");
        assert_eq!(result["files_modified"].as_array().unwrap().len(), 5);
        assert_eq!(result["files_created"].as_array().unwrap().len(), 1);
        assert_eq!(result["files_deleted"].as_array().unwrap().len(), 1);
        let diff = result["diff"].as_str().unwrap();
        assert!(diff.contains("-two\n+TWO"));
        assert!(diff.contains("+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n"));
        assert!(diff.contains("# Moved: "));
    }

    #[test]
    fn a_failed_validation_modifies_nothing() {
        let (temporary, workspace) = workspace(&[("a.txt", "one\n"), ("b.txt", "two\n")]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Update File: a.txt\n-one\n+ONE\n*** Update File: b.txt\n-missing\n+x\n*** Add File: a.txt\n+boom\n*** Delete File: nope.txt\n*** End Patch",
        );
        assert_eq!(result["success"], false);
        let error = result["error"].as_str().unwrap();
        assert!(error.starts_with("Patch validation failed (no files were modified):\n  • "));
        assert!(error.contains("b.txt: hunk 1 (no hint) not found — Could not find a match"));
        assert!(error.contains("a.txt: file already exists — use Update File, not Add File"));
        assert!(error.contains("nope.txt: file not found for deletion"));
        assert_eq!(result["_hint"], NOT_FOUND_HINT);
        assert_eq!(text(&temporary, "a.txt").unwrap(), "one\n");
        assert_eq!(text(&temporary, "b.txt").unwrap(), "two\n");
    }

    #[test]
    fn later_operations_validate_against_earlier_ones() {
        let (temporary, workspace) = workspace(&[("a.txt", "one\n")]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Move File: a.txt -> b.txt\n*** Update File: b.txt\n-one\n+two\n*** Delete File: b.txt\n*** Add File: b.txt\n+again\n*** End Patch",
        );
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(text(&temporary, "b.txt").unwrap(), "again");
        assert!(text(&temporary, "a.txt").is_none());
    }

    #[test]
    fn move_refuses_to_overwrite_and_context_only_patches_are_rejected() {
        let (temporary, workspace) = workspace(&[("a.txt", "one\n"), ("b.txt", "two\n")]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Move File: a.txt -> b.txt\n*** End Patch",
        );
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("b.txt: destination already exists — move would overwrite")
        );
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Update File: a.txt\n one\n*** End Patch",
        );
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("Patch contains no changes (only context lines were provided)")
        );
        assert_eq!(text(&temporary, "b.txt").unwrap(), "two\n");
    }

    #[test]
    fn invalid_structured_output_is_caught_before_any_write() {
        let (temporary, workspace) = workspace(&[("a.txt", "one\n"), ("d.json", "{\"n\":1}\n")]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Update File: a.txt\n-one\n+two\n*** Update File: d.json\n-1\n+]\n*** End Patch",
        );
        assert_eq!(result["success"], false);
        assert_eq!(text(&temporary, "a.txt").unwrap(), "one\n");
    }

    #[test]
    fn addition_only_hunks_use_the_hint_or_append() {
        let (temporary, workspace) = workspace(&[("a.txt", "head\nbody\n")]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Update File: a.txt\n@@ head @@\n+after head\n*** Update File: a.txt\n+tail\n*** End Patch",
        );
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(
            text(&temporary, "a.txt").unwrap(),
            "head\nafter head\nbody\ntail\n"
        );
    }

    #[test]
    fn crlf_and_bom_layout_survive_updates() {
        let (temporary, workspace) = workspace(&[("a.txt", "\u{feff}one\r\ntwo\r\n")]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Update File: a.txt\n-two\n+TWO\n*** End Patch",
        );
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(text(&temporary, "a.txt").unwrap(), "\u{feff}one\r\nTWO\r\n");
    }

    #[test]
    fn delete_refuses_directories_and_changed_files() {
        let (temporary, workspace) = workspace(&[("dir/x.txt", "x\n")]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Delete File: dir\n*** End Patch",
        );
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("dir: file not found for deletion")
        );
        assert_eq!(text(&temporary, "dir/x.txt").unwrap(), "x\n");
    }

    #[test]
    fn written_files_report_a_lint_entry_per_header_path() {
        let (_temporary, workspace) = workspace(&[("c.json", "{\"a\": 1}\n"), ("n.txt", "x\n")]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Add File: m.py\n+x = 1\n*** Update File: c.json\n-{\"a\": 1}\n+{\"a\": 2}\n*** Update File: n.txt\n-x\n+y\n*** Delete File: n.txt\n*** End Patch",
        );
        assert_eq!(result["success"], true, "{result}");
        let lint = result["lint"].as_object().unwrap();
        assert_eq!(lint.len(), 3, "{lint:?}");
        let by_suffix = |suffix: &str| {
            lint.iter()
                .find(|(key, _)| key.ends_with(suffix))
                .unwrap()
                .1
                .clone()
        };
        assert_eq!(by_suffix("c.json"), json!({"status": "ok", "output": ""}));
        // Whether the Python linter runs depends on the host toolchain.
        assert!(by_suffix("m.py")["status"].is_string());
        assert_eq!(
            by_suffix("n.txt"),
            json!({"status": "skipped", "message": "No linter for .txt files"})
        );
    }

    #[test]
    fn delete_and_move_only_patches_carry_no_lint() {
        let (_temporary, workspace) = workspace(&[("a.txt", "x\n"), ("b.txt", "y\n")]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Delete File: a.txt\n*** Move File: b.txt -> c.txt\n*** End Patch",
        );
        assert_eq!(result["success"], true, "{result}");
        assert!(result.get("lint").is_none());
    }

    #[test]
    fn delete_succeeds_for_a_file_above_the_read_limit() {
        let (temporary, workspace) = workspace(&[]);
        let big = temporary.path().join("project").join("big.bin");
        let file = std::fs::File::create(&big).unwrap();
        file.set_len(MAX_FILE_BYTES + 1).unwrap();
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Delete File: big.bin\n*** End Patch",
        );
        assert_eq!(result["success"], true, "{result}");
        assert!(!big.exists());
        assert!(result["diff"].as_str().unwrap().starts_with("# Deleted: "));
        assert_eq!(result["files_deleted"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn shape_selection_follows_upstream() {
        use super::super::{Shape, shape};
        let both = json!({"patch": "*** Begin Patch\n*** End Patch", "path": "a"});
        assert!(shape(&both).is_none());
        assert!(
            shape(&json!({"patch": "*** Begin Patch", "path": "a", "mode": "patch"}))
                == Some(Shape::V4a)
        );
        assert!(shape(&json!({"patch": " ", "path": "a"})) == Some(Shape::Replace));
        assert!(shape(&json!({"patch": "", "path": "", "old_string": ""})).is_none());
    }

    #[test]
    fn validation_failure_appends_did_you_mean_snippets() {
        let (temporary, workspace) = workspace(&[("a.txt", "alpha\nlet total = 1;\nomega\n")]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Update File: a.txt\n-let sum = 99 + 1;\n+let total = 2;\n*** End Patch",
        );
        let error = result["error"].as_str().unwrap();
        assert!(
            error.contains("hunk 1 (no hint) not found — Could not find a match for old_string in the file\n\nDid you mean one of these sections?\n   1| alpha\n   2| let total = 1;\n   3| omega"),
            "{error}"
        );
        assert_eq!(
            text(&temporary, "a.txt").unwrap(),
            "alpha\nlet total = 1;\nomega\n"
        );
    }

    #[test]
    fn validation_ambiguity_lists_matches_without_a_hint() {
        let (_temporary, workspace) = workspace(&[("a.txt", "x = 1\ny\nx = 1\n")]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Update File: a.txt\n-x = 1\n+x = 2\n*** End Patch",
        );
        let error = result["error"].as_str().unwrap();
        assert!(
            error.contains("not found — Found 2 matches for old_string. Provide more context to make it unique, or use replace_all=True. Matches:\n  L1: x = 1\n  L3: x = 1"),
            "{error}"
        );
        assert!(!error.contains("Did you mean"), "{error}");
    }

    #[test]
    fn similarity_update_reports_one_boundary_note_per_file() {
        let (temporary, workspace) = workspace(&[
            ("a.txt", "alpha one\nbeta two\ngamma three\n"),
            ("b.txt", "p\nq\n"),
        ]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Update File: a.txt\n alpha one\n-beta 2\n+beta TWO\n gamma three\n*** Update File: b.txt\n-q\n+Q\n*** End Patch",
        );
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(
            text(&temporary, "a.txt").unwrap(),
            "alpha one\nbeta TWO\ngamma three\n"
        );
        let note = result["note"].as_str().unwrap();
        assert!(
            note.starts_with("Non-exact match (strategy: block_anchor) in "),
            "{note}"
        );
        assert!(
            note.contains("a.txt. The edit span was located approximately, not matched to the hunk's literal boundaries"),
            "{note}"
        );
        assert!(!note.contains("b.txt"), "{note}");
        assert!(!note.contains('\n'), "{note}");
    }

    #[test]
    fn gutter_hunk_is_stripped_noted_and_misses_get_the_suffix() {
        let (temporary, workspace) = workspace(&[("a.txt", "alpha\nbeta\ngamma\n")]);
        let result = run(
            &workspace,
            "*** Begin Patch\n*** Update File: a.txt\n-1|alpha\n-2|beta\n+1|alpha\n+2|BETA\n*** End Patch",
        );
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(text(&temporary, "a.txt").unwrap(), "alpha\nBETA\ngamma\n");
        assert_eq!(result["note"], GUTTER_STRIPPED_NOTE);

        let result = run(
            &workspace,
            "*** Begin Patch\n*** Update File: a.txt\n-1|nope\n-2|zip\n+x\n*** End Patch",
        );
        assert_eq!(result["success"], false, "{result}");
        let error = result["error"].as_str().unwrap();
        assert!(
            error.contains(&format!("{NO_MATCH}{GUTTER_MISS_SUFFIX}")),
            "{error}"
        );
    }
}

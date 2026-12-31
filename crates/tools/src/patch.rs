use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hermes_runtime::AdapterError;
use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};
use tokio_util::sync::CancellationToken;

use crate::lint::Toolchain;
use crate::lsp::{LspService, service_for};
use crate::read_file::MAX_FILE_BYTES;
use crate::redact::{KeyLine, PRIVATE_KEY_MARKER, PrivateKeyBlocks, file_line};
use crate::workspace::{Workspace, WorkspaceRead, WorkspaceWrite};
use crate::write_file;

mod v4a;

const SHAPE_ERROR: &str = "patch takes one of two shapes: path + old_string + new_string (find-and-replace), or patch alone (a V4A '*** Begin Patch' ... '*** End Patch' body). Send one and leave the other's fields out.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Replace,
    V4a,
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(items)) => !items.is_empty(),
    }
}

/// Upstream `patch_shape`: which edit a call carries. Only non-empty values
/// count, and the unadvertised `mode` only breaks a tie between both shapes.
fn shape(arguments: &Value) -> Option<Shape> {
    let v4a = arguments
        .get("patch")
        .and_then(Value::as_str)
        .is_some_and(|body| !body.chars().all(is_python_whitespace));
    let replace = truthy(arguments.get("path")) || truthy(arguments.get("old_string"));
    if v4a != replace {
        return Some(if v4a { Shape::V4a } else { Shape::Replace });
    }
    if !v4a {
        return None;
    }
    match arguments.get("mode").and_then(Value::as_str) {
        Some("replace") => Some(Shape::Replace),
        Some("patch") => Some(Shape::V4a),
        _ => None,
    }
}

struct Replacement<'a> {
    path: PathBuf,
    old: &'a str,
    new: &'a str,
    all: bool,
}

impl<'a> Replacement<'a> {
    fn from_arguments(arguments: &'a Value) -> io::Result<Self> {
        let path = write_file::target(arguments)?;
        let old = arguments
            .get("old_string")
            .and_then(Value::as_str)
            .filter(|old| !old.trim().is_empty())
            .ok_or_else(|| io::Error::other("patch requires nonblank old_string"))?;
        let new = arguments
            .get("new_string")
            .and_then(Value::as_str)
            .ok_or_else(|| io::Error::other("patch requires new_string"))?;
        if old == new {
            return Err(io::Error::other("old_string and new_string must differ"));
        }
        write_file::validate_text(old)?;
        write_file::validate_text(new)?;
        let all = arguments
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(Self {
            path,
            old,
            new,
            all,
        })
    }
}

pub fn preflight(workspace: &Workspace, arguments: &Value) -> io::Result<()> {
    match shape(arguments) {
        None => Err(io::Error::other(SHAPE_ERROR)),
        Some(Shape::Replace) => {
            let replacement = Replacement::from_arguments(arguments)?;
            let raw = arguments
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default();
            write_file::check_write_target(workspace, &replacement.path, raw, true)
        }
        Some(Shape::V4a) => v4a::preflight(workspace, arguments),
    }
}

pub async fn invoke(workspace: Arc<Workspace>, arguments: &Value) -> Result<String, AdapterError> {
    let lsp = service_for(None);
    invoke_with_lsp(workspace, lsp, arguments).await
}

pub async fn invoke_with_lsp(
    workspace: Arc<Workspace>,
    lsp: Arc<LspService>,
    arguments: &Value,
) -> Result<String, AdapterError> {
    let arguments = arguments.clone();
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let tools = write_file::tools_for(&workspace, &lsp);
    let outcome = tokio::task::spawn_blocking(move || {
        let warning = match shape(&arguments) {
            Some(Shape::Replace) => Replacement::from_arguments(&arguments)
                .ok()
                .and_then(|replacement| workspace.stale_warning(&replacement.path)),
            Some(Shape::V4a) => v4a::stale_warning(&workspace, &arguments),
            None => None,
        };
        let result = match shape(&arguments) {
            None => Err(io::Error::other(SHAPE_ERROR)),
            Some(Shape::V4a) => v4a::apply(&workspace, &arguments, &cancel, &tools, &lsp),
            Some(Shape::Replace) => {
                Replacement::from_arguments(&arguments).and_then(|replacement| {
                    let raw = arguments
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    write_file::check_write_target(&workspace, &replacement.path, raw, true)?;
                    apply(&workspace, replacement, &cancel, &tools, &lsp)
                })
            }
        };
        let mut result = match result {
            Ok(result) => result,
            Err(error) => json!({"success": false, "error": error.to_string()}),
        };
        if let Some(warning) = warning {
            result["_warning"] = json!(warning);
        }
        result
    })
    .await?;
    Ok(outcome.to_string())
}

fn apply(
    workspace: &Workspace,
    edit: Replacement<'_>,
    cancel: &CancellationToken,
    tools: &Toolchain,
    lsp: &Arc<LspService>,
) -> io::Result<Value> {
    let WorkspaceRead::File(snapshot) = workspace.read(&edit.path, MAX_FILE_BYTES)? else {
        return Err(io::Error::other("patch requires a regular file"));
    };
    let content = std::str::from_utf8(&snapshot.bytes).map_err(io::Error::other)?;
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let changed = match replace_text(content, &edit) {
        Ok(Some(replaced)) => replaced,
        Ok(None) => {
            if let Some(result) = already_applied_result(content, &edit) {
                return Ok(result);
            }
            return Err(io::Error::other(format!(
                "{NO_MATCH}{}{}",
                miss_suffix(content, edit.old),
                no_match_hint(NO_MATCH, edit.old, content)
            )));
        }
        Err(error) => {
            // Upstream's already-applied check follows fuzzy failures, including
            // ambiguity and escape-drift errors. Keep the native size refusal
            // authoritative because it follows a successful match plan.
            if !is_file_size_error(&error)
                && let Some(result) = already_applied_result(content, &edit)
            {
                return Ok(result);
            }
            return Err(error);
        }
    };
    let Replaced {
        text: changed,
        similarity,
        gutter_stripped,
    } = changed;
    write_file::validate_text(&changed)?;
    write_file::validate_syntax(&edit.path, &changed)?;
    let pre = write_file::pre_content(workspace, &edit.path, Some(lsp));
    let result = workspace.replace_snapshot(
        &edit.path,
        &snapshot,
        changed.as_bytes(),
        MAX_FILE_BYTES,
        cancel,
    )?;
    let WorkspaceWrite::Written { path, .. } = result else {
        return Err(io::Error::other(
            "The file changed during patch. Read the current file and retry the edit.",
        ));
    };
    let lint = write_file::lint_with(tools, &path, pre.as_deref(), Some(&changed));
    let lsp_diagnostics = write_file::lsp_diagnostics_for_edit(
        lsp,
        workspace,
        &path,
        &lint,
        pre.as_deref(),
        Some(&changed),
    );
    let mut result = json!({
        "success": true,
        "diff": diff(content, &changed, &path),
        "files_modified": [path],
        "resolved_path": path,
        "lint": lint.to_value(),
    });
    if let Some(block) = lsp_diagnostics {
        result["lsp_diagnostics"] = json!(block);
    }
    if let Some(note) = combined_note(
        gutter_stripped,
        boundary_note(
            &similarity.into_iter().collect::<Vec<_>>(),
            "old_string's",
            "",
        ),
    ) {
        result["note"] = json!(note);
    }
    Ok(result)
}

/// The outcome of one find-and-replace over in-memory text, as `skill_manage` needs it.
pub(crate) struct TextPatch {
    pub text: String,
    pub count: usize,
    pub note: Option<String>,
}

/// Preview the in-memory result of a find-and-replace edit (used by ACP edit approval to show
/// the proposed diff before the write executes; never mutates disk).
pub fn preview_replacement(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<String, String> {
    patch_text(content, old, new, replace_all).map(|patch| patch.text)
}

/// `fuzzy_find_and_replace` for text that is not a workspace file: the same
/// strategy chain, error texts and no-match hints as the `patch` tool.
pub(crate) fn patch_text(
    content: &str,
    old: &str,
    new: &str,
    all: bool,
) -> Result<TextPatch, String> {
    if old == new {
        return Err(IDENTICAL_STRINGS_ERROR.to_owned());
    }
    let edit = Replacement {
        path: PathBuf::new(),
        old,
        new,
        all,
    };
    match replace_text(content, &edit) {
        Ok(Some(replaced)) => {
            let exact = content.matches(old).count();
            Ok(TextPatch {
                count: if all && exact > 0 { exact } else { 1 },
                note: combined_note(
                    replaced.gutter_stripped,
                    boundary_note(
                        &replaced.similarity.into_iter().collect::<Vec<_>>(),
                        "old_string's",
                        "",
                    ),
                ),
                text: replaced.text,
            })
        }
        Ok(None) => Err(format!(
            "{NO_MATCH}{}{}",
            miss_suffix(content, old),
            no_match_hint(NO_MATCH, old, content)
        )),
        Err(error) => Err(error.to_string()),
    }
}

const NO_MATCH: &str = "Could not find a match for old_string in the file";

/// Replaced text plus the similarity strategy (`block_anchor` or
/// `context_aware`) that located it, when one did.
#[derive(Debug)]
struct Replaced {
    text: String,
    similarity: Option<&'static str>,
    /// The match came from `old_string` after its pasted `N|` gutter was stripped.
    gutter_stripped: bool,
}

impl Replaced {
    fn exact(text: String) -> Self {
        Self {
            text,
            similarity: None,
            gutter_stripped: false,
        }
    }
}

const IDENTICAL_STRINGS_ERROR: &str = "No edit was applied because old_string and new_string are identical. Provide the existing text to replace in old_string and the changed replacement text in new_string.";
const GUTTER_STRIPPED_NOTE: &str = "old_string carried read_file's line-number prefixes (`N|`); they were stripped before matching. Send file text without the `N|` gutter next time.";
const GUTTER_NEW_STRING_ERROR: &str = "old_string looks like read_file output with its `N|` line-number prefixes, but new_string's `N|` prefixes are not a clean read_file gutter (missing on some non-blank lines, or not numbered consecutively), so the intended replacement text is ambiguous. Resend both strings without any `N|` prefixes.";
const GUTTER_MISS_SUFFIX: &str = " (its read_file `N|` line-number prefixes were stripped first; only an exact or whitespace-tolerant match of the remaining text is accepted)";

/// Suffix for a no-match error: upstream appends `GUTTER_MISS_SUFFIX` when the
/// miss followed a gutter strip.
fn miss_suffix(content: &str, old: &str) -> &'static str {
    if gutter_stripped_old(content, old).is_some() {
        GUTTER_MISS_SUFFIX
    } else {
        ""
    }
}

/// The note for a match that needed the gutter strip, joined with any
/// similarity boundary note as upstream does (`"\n".join(...)`).
fn combined_note(gutter_stripped: bool, boundary: Option<String>) -> Option<String> {
    let notes: Vec<String> = gutter_stripped
        .then(|| GUTTER_STRIPPED_NOTE.to_owned())
        .into_iter()
        .chain(boundary)
        .collect();
    (!notes.is_empty()).then(|| notes.join("\n"))
}

/// Locate `edit.old` in `content` (precise chain, then gutter recovery or the
/// similarity tier) and return the replaced text; `Ok(None)` means no strategy
/// matched.
fn replace_text(content: &str, edit: &Replacement<'_>) -> io::Result<Option<Replaced>> {
    if let Some(replaced) = replace_precise(content, edit, false)? {
        return Ok(Some(replaced));
    }
    // A raw precise match wins (the file may really hold `N|` text). Otherwise a
    // read_file gutter paste is stripped before any similarity strategy sees it.
    match gutter_stripped_old(content, edit.old) {
        Some((stripped_old, whole_line)) => {
            gutter_recovery(content, edit, &stripped_old, whole_line)
        }
        None => build_similarity_result(content, edit.old, edit.new, edit.all),
    }
}

/// Upstream `_PRECISE_STRATEGIES` (or only `line_trimmed` for `whole_line`).
fn replace_precise(
    content: &str,
    edit: &Replacement<'_>,
    whole_line: bool,
) -> io::Result<Option<Replaced>> {
    if !whole_line && let Some(replaced) = replace_exact(content, edit)? {
        return Ok(Some(replaced));
    }
    if let Some(replaced) = replace_line_trimmed(content, edit)? {
        return Ok(Some(replaced));
    }
    if whole_line {
        return Ok(None);
    }
    replace_fuzzy_precise(content, edit)
}

fn replace_exact(content: &str, edit: &Replacement<'_>) -> io::Result<Option<Replaced>> {
    // `match_indices` has Python `re.finditer`'s non-overlapping behavior.
    let mut exact = content.match_indices(edit.old);
    if exact.next().is_none() {
        return Ok(None);
    }
    let count = if edit.all {
        1 + exact.count()
    } else if exact.next().is_some() {
        let starts: Vec<usize> = content.match_indices(edit.old).map(|(at, _)| at).collect();
        return Err(ambiguous_match_error(content, &starts));
    } else {
        1
    };
    let removed = count
        .checked_mul(edit.old.len())
        .and_then(|bytes| content.len().checked_sub(bytes))
        .ok_or_else(file_size_error)?;
    let added = count
        .checked_mul(edit.new.len())
        .and_then(|bytes| removed.checked_add(bytes))
        .ok_or_else(file_size_error)?;
    ensure_file_size(added)?;
    Ok(Some(Replaced::exact(
        content.replacen(edit.old, edit.new, count),
    )))
}

fn replace_line_trimmed(content: &str, edit: &Replacement<'_>) -> io::Result<Option<Replaced>> {
    let spans = line_trimmed_matches(content, edit.old)?;
    if spans.is_empty() {
        return Ok(None);
    }
    if spans_overlap(&spans) {
        return Err(io::Error::other(
            "line_trimmed matches overlap; provide more context to identify a safe edit",
        ));
    }
    if spans.len() > 1 && !edit.all {
        return Err(ambiguous_spans_error(content, &spans));
    }
    build_line_trimmed_result(content, edit.old, edit.new, &spans)
        .map(|text| Some(Replaced::exact(text)))
}

/// The normalizing strategies after `line_trimmed`, up to the hard-wrap one.
fn replace_fuzzy_precise(content: &str, edit: &Replacement<'_>) -> io::Result<Option<Replaced>> {
    if let Some(changed) =
        build_whitespace_normalized_result(content, edit.old, edit.new, edit.all)?
    {
        return Ok(Some(Replaced::exact(changed)));
    }
    if let Some(changed) = build_escape_normalized_result(content, edit.old, edit.new, edit.all)? {
        return Ok(Some(Replaced::exact(changed)));
    }
    if let Some(changed) = build_unicode_normalized_result(content, edit.old, edit.new, edit.all)? {
        return Ok(Some(Replaced::exact(changed)));
    }
    Ok(
        build_whitespace_collapsed_result(content, edit.old, edit.new, edit.all)?
            .map(Replaced::exact),
    )
}

/// Upstream `_gutter_recovery`: match the gutter-stripped `old` with precise
/// strategies only (a similarity match of a guessed anchor lands on the wrong
/// region).
fn gutter_recovery(
    content: &str,
    edit: &Replacement<'_>,
    stripped_old: &str,
    whole_line: bool,
) -> io::Result<Option<Replaced>> {
    // old_string already qualified, so one numbered line is enough for new_string.
    let stripped_new = match strip_line_number_gutter(edit.new, 1) {
        Some(stripped) => stripped,
        None if edit
            .new
            .split('\n')
            .any(|line| gutter_digits(line).is_some()) =>
        {
            return Err(io::Error::other(GUTTER_NEW_STRING_ERROR));
        }
        None => edit.new.to_owned(),
    };
    if stripped_old == stripped_new {
        return Err(io::Error::other(IDENTICAL_STRINGS_ERROR));
    }
    let stripped = Replacement {
        path: PathBuf::new(),
        old: stripped_old,
        new: &stripped_new,
        all: edit.all,
    };
    Ok(
        replace_precise(content, &stripped, whole_line)?.map(|mut replaced| {
            replaced.gutter_stripped = true;
            replaced
        }),
    )
}

/// Upstream `SIMILARITY_STRATEGIES` boundary note, or `None` when no similarity
/// strategy located the span.
fn boundary_note(strategies: &[&str], target: &str, where_: &str) -> Option<String> {
    let mut used: Vec<&str> = Vec::new();
    for strategy in strategies {
        if matches!(*strategy, "block_anchor" | "context_aware") && !used.contains(strategy) {
            used.push(strategy);
        }
    }
    if used.is_empty() {
        return None;
    }
    Some(format!(
        "Non-exact match (strategy: {}){where_}. The edit span was located approximately, not matched to {target} literal boundaries — review the diff below to confirm the change landed exactly where intended (a shifted boundary can duplicate or drop a line just outside the edited region).",
        used.join(", "),
    ))
}

fn is_already_applied(content: &str, old: &str, new: &str) -> bool {
    let target_is_substantial = new.trim().chars().count() >= 8;
    let target_is_present = content.contains(new);
    let old_is_absent = !content.contains(old);
    target_is_substantial && target_is_present && (old == new || old_is_absent)
}

fn already_applied_result(content: &str, edit: &Replacement<'_>) -> Option<Value> {
    if !is_already_applied(content, edit.old, edit.new) {
        return None;
    }
    Some(json!({
        "success": true,
        "no_change": true,
        "note": format!(
            "File already contains the target text — the edit appears to be already applied to {}. No write performed; do not re-send this patch.",
            edit.path.display(),
        ),
    }))
}

/// Return the original-content spans for Python's `line_trimmed` strategy.
/// A span includes the full original lines (and internal line feeds), so
/// indentation, trailing whitespace, and the final line ending remain intact.
const MAX_LINE_TRIMMED_LINES: usize = 262_144;

fn line_trimmed_matches(content: &str, pattern: &str) -> io::Result<Vec<(usize, usize)>> {
    let content_line_count = content.split('\n').count();
    let pattern_line_count = pattern.split('\n').count();
    if pattern_line_count > content_line_count {
        return Ok(Vec::new());
    }
    if content_line_count > MAX_LINE_TRIMMED_LINES || pattern_line_count > MAX_LINE_TRIMMED_LINES {
        return Err(io::Error::other(
            "line_trimmed match exceeds the safe line-count limit",
        ));
    }
    let content_lines = content.split('\n').collect::<Vec<_>>();
    let pattern_lines = pattern.split('\n').collect::<Vec<_>>();
    let width = pattern_lines.len();
    if width == 0 || width > content_lines.len() {
        return Ok(Vec::new());
    }
    let mut starts = Vec::with_capacity(content_lines.len());
    let mut offset = 0;
    for line in &content_lines {
        starts.push(offset);
        offset += line.len() + 1;
    }
    let mut matches = Vec::new();
    for index in 0..=content_lines.len() - width {
        if !content_lines[index..index + width]
            .iter()
            .zip(&pattern_lines)
            .all(|(actual, wanted)| actual.trim() == wanted.trim())
        {
            continue;
        }
        let start = starts[index];
        let end = if index + width < content_lines.len() {
            starts[index + width] - 1
        } else {
            content.len()
        };
        matches.push((start, end));
    }
    Ok(matches)
}

/// Map the next normalized byte boundary back to the original content. Both
/// strings are traversed monotonically, with a collapsed whitespace run mapped
/// to its full original span. No per-character index table is retained.
fn original_boundary_for_normalized(
    content: &str,
    target: usize,
    original: &mut usize,
    normalized: &mut usize,
    is_whitespace: fn(char) -> bool,
) -> io::Result<usize> {
    while *normalized < target {
        let ch = content[*original..]
            .chars()
            .next()
            .ok_or_else(|| io::Error::other("invalid normalized match boundary"))?;
        if is_whitespace(ch) {
            *original += ch.len_utf8();
            while let Some(next) = content[*original..].chars().next() {
                if !is_whitespace(next) {
                    break;
                }
                *original += next.len_utf8();
            }
            *normalized += 1;
        } else {
            *original += ch.len_utf8();
            *normalized += ch.len_utf8();
        }
    }
    if *normalized == target {
        Ok(*original)
    } else {
        Err(io::Error::other("invalid normalized match boundary"))
    }
}

fn visit_collapsed_whitespace_matches(
    content: &str,
    normalized: &str,
    pattern: &str,
    is_whitespace: fn(char) -> bool,
    mut visit: impl FnMut((usize, usize)) -> io::Result<bool>,
) -> io::Result<usize> {
    let mut original = 0;
    let mut normalized_offset = 0;
    let mut count = 0;
    for (start, matched) in normalized.match_indices(pattern) {
        let end = start + matched.len();
        let original_start = original_boundary_for_normalized(
            content,
            start,
            &mut original,
            &mut normalized_offset,
            is_whitespace,
        )?;
        let original_end = original_boundary_for_normalized(
            content,
            end,
            &mut original,
            &mut normalized_offset,
            is_whitespace,
        )?;
        count += 1;
        if !visit((original_start, original_end))? {
            break;
        }
    }
    Ok(count)
}

/// Python's third precise strategy collapses runs of spaces/tabs to one space
/// and then searches literally. Count/size first, then emit from a second
/// monotone scan so even replace_all with a short anchor stores no span vector.
fn build_whitespace_normalized_result(
    content: &str,
    pattern: &str,
    replacement: &str,
    replace_all: bool,
) -> io::Result<Option<String>> {
    let limit = usize::try_from(MAX_FILE_BYTES).unwrap_or(usize::MAX);
    let Some(normalized) = collapse_whitespace(content, limit, is_horizontal_whitespace) else {
        return Ok(None);
    };
    let Some(normalized_pattern) = collapse_whitespace(pattern, limit, is_horizontal_whitespace)
    else {
        return Ok(None);
    };
    let mut removed = 0usize;
    let mut added = 0usize;
    let mut first = None;
    let count = visit_collapsed_whitespace_matches(
        content,
        &normalized,
        &normalized_pattern,
        is_horizontal_whitespace,
        |(start, end)| {
            if !replace_all && first.is_some() {
                return Ok(false);
            }
            removed = removed
                .checked_add(end - start)
                .ok_or_else(file_size_error)?;
            let region = &content[start..end];
            let allow_reindent = !match_starts_mid_line(content, start, end);
            added = added
                .checked_add(replacement_size(
                    region,
                    pattern,
                    replacement,
                    allow_reindent,
                )?)
                .ok_or_else(file_size_error)?;
            first.get_or_insert((start, end));
            Ok(true)
        },
    )?;
    if count == 0 {
        return Ok(None);
    }
    if !replace_all && count > 1 {
        return Err(ambiguous_collapsed_error(
            content,
            &normalized,
            &normalized_pattern,
            is_horizontal_whitespace,
        ));
    }
    let output_size = content
        .len()
        .checked_sub(removed)
        .and_then(|size| size.checked_add(added))
        .ok_or_else(file_size_error)?;
    ensure_file_size(output_size)?;

    let mut output = String::with_capacity(output_size);
    let mut cursor = 0;
    if replace_all {
        visit_collapsed_whitespace_matches(
            content,
            &normalized,
            &normalized_pattern,
            is_horizontal_whitespace,
            |(start, end)| -> io::Result<bool> {
                output.push_str(&content[cursor..start]);
                let region = &content[start..end];
                let allow_reindent = !match_starts_mid_line(content, start, end);
                for_each_replacement_piece(
                    region,
                    pattern,
                    replacement,
                    allow_reindent,
                    |piece| {
                        output.push_str(piece);
                        Ok(())
                    },
                )?;
                cursor = end;
                Ok(true)
            },
        )?;
    } else if let Some((start, end)) = first {
        output.push_str(&content[..start]);
        let region = &content[start..end];
        let allow_reindent = !match_starts_mid_line(content, start, end);
        for_each_replacement_piece(region, pattern, replacement, allow_reindent, |piece| {
            output.push_str(piece);
            Ok(())
        })?;
        cursor = end;
    }
    output.push_str(&content[cursor..]);
    debug_assert_eq!(output.len(), output_size);
    Ok(Some(output))
}

fn is_horizontal_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t')
}

fn collapse_whitespace(
    text: &str,
    limit: usize,
    is_whitespace: fn(char) -> bool,
) -> Option<String> {
    let mut normalized = String::with_capacity(text.len().min(limit));
    let mut in_run = false;
    for ch in text.chars() {
        if is_whitespace(ch) {
            if !in_run {
                if normalized.len() == limit {
                    return None;
                }
                normalized.push(' ');
            }
            in_run = true;
        } else {
            if normalized.len().checked_add(ch.len_utf8())? > limit {
                return None;
            }
            normalized.push(ch);
            in_run = false;
        }
    }
    Some(normalized)
}

/// Python's escape-normalized strategy treats literal `\\n`, `\\t`, and
/// `\\r` in old_string as control characters, in that replacement order.
fn build_escape_normalized_result(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> io::Result<Option<String>> {
    let pattern = old
        .replace("\\n", "\n")
        .replace("\\t", "\t")
        .replace("\\r", "\r");
    if pattern == old {
        return Ok(None);
    }
    let mut count = 0usize;
    let mut removed = 0usize;
    let mut has_matched_tab = false;
    let mut has_matched_cr = false;
    let new_has_newline_literal = new.contains("\\n");
    let old_newline_literals = if new_has_newline_literal {
        old.match_indices("\\n").count()
    } else {
        0
    };
    let mut first = None;
    for (start, matched) in content.match_indices(&pattern) {
        let end = start + matched.len();
        count += 1;
        if !replace_all && count > 1 {
            let starts: Vec<usize> = content.match_indices(&pattern).map(|(at, _)| at).collect();
            return Err(ambiguous_match_error(content, &starts));
        }
        first.get_or_insert((start, end));
        removed = removed
            .checked_add(end - start)
            .ok_or_else(file_size_error)?;
        let region = &content[start..end];
        if newline_literal_drift(new_has_newline_literal, old_newline_literals, region) {
            return Err(newline_literal_drift_error());
        }
        has_matched_tab |= region.contains('\t');
        has_matched_cr |= region.contains('\r');
    }
    if count == 0 {
        return Ok(None);
    }
    let effective_new = maybe_unescape_new_string(new, old, has_matched_tab, has_matched_cr);
    let mut added = 0usize;
    for (start, matched) in content.match_indices(&pattern) {
        let end = start + matched.len();
        let allow_reindent = !match_starts_mid_line(content, start, end);
        added = added
            .checked_add(replacement_size(
                &content[start..end],
                old,
                &effective_new,
                allow_reindent,
            )?)
            .ok_or_else(file_size_error)?;
    }
    let output_size = content
        .len()
        .checked_sub(removed)
        .and_then(|size| size.checked_add(added))
        .ok_or_else(file_size_error)?;
    ensure_file_size(output_size)?;

    let mut output = String::with_capacity(output_size);
    let mut cursor = 0;
    if replace_all {
        for (start, matched) in content.match_indices(&pattern) {
            let end = start + matched.len();
            output.push_str(&content[cursor..start]);
            let allow_reindent = !match_starts_mid_line(content, start, end);
            for_each_replacement_piece(
                &content[start..end],
                old,
                &effective_new,
                allow_reindent,
                |piece| {
                    output.push_str(piece);
                    Ok(())
                },
            )?;
            cursor = end;
        }
    } else if let Some((start, end)) = first {
        output.push_str(&content[..start]);
        let allow_reindent = !match_starts_mid_line(content, start, end);
        for_each_replacement_piece(
            &content[start..end],
            old,
            &effective_new,
            allow_reindent,
            |piece| {
                output.push_str(piece);
                Ok(())
            },
        )?;
        cursor = end;
    }
    output.push_str(&content[cursor..]);
    debug_assert_eq!(output.len(), output_size);
    Ok(Some(output))
}

fn maybe_unescape_new_string(
    new: &str,
    old: &str,
    matched_has_tab: bool,
    matched_has_cr: bool,
) -> String {
    let old_has_typed_cr = old
        .as_bytes()
        .iter()
        .enumerate()
        .any(|(index, byte)| *byte == b'\r' && old.as_bytes().get(index + 1) != Some(&b'\n'));
    let mut output = new.to_owned();
    if output.contains("\\t") && matched_has_tab && (old.contains("\\t") || old.contains('\t')) {
        output = output.replace("\\t", "\t");
    }
    if output.contains("\\r") && matched_has_cr && (old.contains("\\r") || old_has_typed_cr) {
        output = output.replace("\\r", "\r");
    }
    output
}

fn newline_literal_drift(new_has_literal: bool, old_count: usize, region: &str) -> bool {
    new_has_literal && region.contains('\n') && old_count > region.match_indices("\\n").count()
}

fn newline_literal_drift_error() -> io::Error {
    io::Error::other(
        "Escape-drift detected: old_string contains more literal '\\\\n' sequences than the matched region of the file, which has real line breaks there instead. This is almost always a tool-call serialization artifact where a line break got escaped one extra time; new_string would write it as backslash + n. Re-read the file with read_file and pass old_string/new_string with actual line breaks, keeping only the '\\\\n' sequences that appear literally in the file.",
    )
}

fn is_python_whitespace(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\u{001c}'..='\u{001f}')
}

/// Python's hard-wrap strategy: every `\\s+` run (Unicode whitespace included)
/// equals one space and every other character must match exactly.
fn build_whitespace_collapsed_result(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> io::Result<Option<String>> {
    if old.chars().next().is_some_and(is_python_whitespace)
        || old.chars().last().is_some_and(is_python_whitespace)
    {
        return Ok(None);
    }
    let limit = usize::try_from(MAX_FILE_BYTES).unwrap_or(usize::MAX);
    let Some(normalized) = collapse_whitespace(content, limit, is_python_whitespace) else {
        return Ok(None);
    };
    let Some(normalized_pattern) = collapse_whitespace(old, limit, is_python_whitespace) else {
        return Ok(None);
    };
    let new_has_newline_literal = new.contains("\\n");
    let old_newline_literals = if new_has_newline_literal {
        old.match_indices("\\n").count()
    } else {
        0
    };
    let mut removed = 0usize;
    let mut has_matched_tab = false;
    let mut has_matched_cr = false;
    let mut first = None;
    let count = visit_collapsed_whitespace_matches(
        content,
        &normalized,
        &normalized_pattern,
        is_python_whitespace,
        |(start, end)| {
            if !replace_all && first.is_some() {
                return Ok(false);
            }
            let region = &content[start..end];
            if newline_literal_drift(new_has_newline_literal, old_newline_literals, region) {
                return Err(newline_literal_drift_error());
            }
            removed = removed
                .checked_add(end - start)
                .ok_or_else(file_size_error)?;
            has_matched_tab |= region.contains('\t');
            has_matched_cr |= region.contains('\r');
            first.get_or_insert((start, end));
            Ok(true)
        },
    )?;
    if count == 0 {
        return Ok(None);
    }
    if !replace_all && count > 1 {
        return Err(ambiguous_collapsed_error(
            content,
            &normalized,
            &normalized_pattern,
            is_python_whitespace,
        ));
    }
    let effective_new = maybe_unescape_new_string(new, old, has_matched_tab, has_matched_cr);
    let mut added = 0usize;
    visit_collapsed_whitespace_matches(
        content,
        &normalized,
        &normalized_pattern,
        is_python_whitespace,
        |(start, end)| {
            let allow_reindent = !match_starts_mid_line(content, start, end);
            added = added
                .checked_add(replacement_size(
                    &content[start..end],
                    old,
                    &effective_new,
                    allow_reindent,
                )?)
                .ok_or_else(file_size_error)?;
            Ok(true)
        },
    )?;
    let output_size = content
        .len()
        .checked_sub(removed)
        .and_then(|size| size.checked_add(added))
        .ok_or_else(file_size_error)?;
    ensure_file_size(output_size)?;

    let mut output = String::with_capacity(output_size);
    let mut cursor = 0;
    if replace_all {
        visit_collapsed_whitespace_matches(
            content,
            &normalized,
            &normalized_pattern,
            is_python_whitespace,
            |(start, end)| {
                output.push_str(&content[cursor..start]);
                let allow_reindent = !match_starts_mid_line(content, start, end);
                for_each_replacement_piece(
                    &content[start..end],
                    old,
                    &effective_new,
                    allow_reindent,
                    |piece| {
                        output.push_str(piece);
                        Ok(())
                    },
                )?;
                cursor = end;
                Ok(true)
            },
        )?;
    } else if let Some((start, end)) = first {
        output.push_str(&content[..start]);
        let allow_reindent = !match_starts_mid_line(content, start, end);
        for_each_replacement_piece(
            &content[start..end],
            old,
            &effective_new,
            allow_reindent,
            |piece| {
                output.push_str(piece);
                Ok(())
            },
        )?;
        cursor = end;
    }
    output.push_str(&content[cursor..]);
    debug_assert_eq!(output.len(), output_size);
    Ok(Some(output))
}

/// Upstream `UNICODE_MAP`: typographic variants and the Zs space family.
fn unicode_replacement(ch: char) -> Option<&'static str> {
    Some(match ch {
        '\u{201c}' | '\u{201d}' => "\"",
        '\u{2018}' | '\u{2019}' => "'",
        '\u{2014}' => "--",
        '\u{2013}' | '\u{2212}' => "-",
        '\u{2026}' => "...",
        '\u{00a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => " ",
        _ => return None,
    })
}

fn unicode_normalize(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for ch in text.chars() {
        match unicode_replacement(ch) {
            Some(replacement) => output.push_str(replacement),
            None => output.push(ch),
        }
    }
    output
}

/// Python `_strategy_unicode_normalized`: exact, then line-trimmed, matching
/// after Unicode-to-ASCII normalisation of both sides. Spans are mapped back
/// to original byte offsets; matches starting inside an expansion are dropped.
fn unicode_normalized_matches(content: &str, pattern: &str) -> io::Result<Vec<(usize, usize)>> {
    let norm_pattern = unicode_normalize(pattern);
    let norm_content = unicode_normalize(content);
    if norm_content == content && norm_pattern == pattern {
        return Ok(Vec::new());
    }
    let mut matches = norm_content
        .match_indices(&norm_pattern)
        .map(|(start, found)| (start, start + found.len()))
        .collect::<Vec<_>>();
    if matches.is_empty() {
        matches = line_trimmed_matches(&norm_content, &norm_pattern)?;
    }
    if matches.is_empty() {
        return Ok(Vec::new());
    }
    // (original byte, normalized byte) per character plus a sentinel.
    let mut boundaries = Vec::with_capacity(content.len() + 1);
    let mut norm = 0usize;
    for (offset, ch) in content.char_indices() {
        boundaries.push((offset, norm));
        norm += unicode_replacement(ch).map_or(ch.len_utf8(), str::len);
    }
    boundaries.push((content.len(), norm));
    let mut spans = Vec::new();
    for (norm_start, norm_end) in matches {
        let Ok(index) = boundaries.binary_search_by_key(&norm_start, |entry| entry.1) else {
            continue;
        };
        if index + 1 == boundaries.len() {
            continue; // the sentinel is not a character start
        }
        let end_index = index + boundaries[index..].partition_point(|entry| entry.1 < norm_end);
        let end_index = end_index.min(boundaries.len() - 1);
        spans.push((boundaries[index].0, boundaries[end_index].0));
    }
    Ok(spans)
}

type Opcode = (char, usize, usize, usize, usize);

/// Faithful port of `difflib.SequenceMatcher(None, a, b).get_opcodes()` with
/// the default `autojunk=True` and no junk predicate.
fn sequence_opcodes(a: &[char], b: &[char]) -> Vec<Opcode> {
    let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
    for (index, ch) in b.iter().enumerate() {
        b2j.entry(*ch).or_default().push(index);
    }
    if b.len() >= 200 {
        let limit = b.len() / 100 + 1;
        b2j.retain(|_, indexes| indexes.len() <= limit);
    }
    let longest = |alo: usize, ahi: usize, blo: usize, bhi: usize| {
        let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0usize);
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for (i, ch) in a.iter().enumerate().take(ahi).skip(alo) {
            let mut newj2len = HashMap::new();
            if let Some(indexes) = b2j.get(ch) {
                for &j in indexes {
                    if j < blo {
                        continue;
                    }
                    if j >= bhi {
                        break;
                    }
                    let previous = if j > 0 {
                        j2len.get(&(j - 1)).copied().unwrap_or(0)
                    } else {
                        0
                    };
                    let k = previous + 1;
                    newj2len.insert(j, k);
                    if k > bestsize {
                        besti = i + 1 - k;
                        bestj = j + 1 - k;
                        bestsize = k;
                    }
                }
            }
            j2len = newj2len;
        }
        while besti > alo && bestj > blo && a[besti - 1] == b[bestj - 1] {
            besti -= 1;
            bestj -= 1;
            bestsize += 1;
        }
        while besti + bestsize < ahi
            && bestj + bestsize < bhi
            && a[besti + bestsize] == b[bestj + bestsize]
        {
            bestsize += 1;
        }
        (besti, bestj, bestsize)
    };
    let mut queue = vec![(0, a.len(), 0, b.len())];
    let mut blocks = Vec::new();
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = longest(alo, ahi, blo, bhi);
        if k > 0 {
            blocks.push((i, j, k));
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    blocks.sort_unstable();
    let mut merged: Vec<(usize, usize, usize)> = Vec::new();
    for (i, j, k) in blocks {
        if let Some(last) = merged.last_mut()
            && last.0 + last.2 == i
            && last.1 + last.2 == j
        {
            last.2 += k;
        } else {
            merged.push((i, j, k));
        }
    }
    merged.push((a.len(), b.len(), 0));
    let (mut i, mut j) = (0, 0);
    let mut opcodes = Vec::new();
    for (ai, bj, size) in merged {
        let tag = if i < ai && j < bj {
            Some('r')
        } else if i < ai {
            Some('d')
        } else if j < bj {
            Some('i')
        } else {
            None
        };
        if let Some(tag) = tag {
            opcodes.push((tag, i, ai, j, bj));
        }
        i = ai + size;
        j = bj + size;
        if size > 0 {
            opcodes.push(('e', ai, i, bj, j));
        }
    }
    opcodes
}

/// Python `_preserve_unicode_in_replacement`: apply only the old-to-new edits
/// onto the region's original typography.
fn preserve_unicode_in_replacement(
    region: &str,
    new: &[char],
    norm_old: &[char],
    opcodes: &[Opcode],
) -> String {
    if norm_old
        .iter()
        .copied()
        .ne(unicode_normalize(region).chars())
    {
        return new.iter().collect();
    }
    let region_chars = region.chars().collect::<Vec<_>>();
    let mut orig_to_norm = Vec::with_capacity(region_chars.len() + 1);
    let mut norm = 0usize;
    for ch in &region_chars {
        orig_to_norm.push(norm);
        norm += unicode_replacement(*ch).map_or(1, |text| text.chars().count());
    }
    orig_to_norm.push(norm);
    let mut output = String::new();
    for &(tag, i1, i2, j1, j2) in opcodes {
        match tag {
            'e' => {
                let start = orig_to_norm.partition_point(|value| *value <= i1) - 1;
                let mut end = start;
                while end < region_chars.len() && orig_to_norm[end] < i2 {
                    end += 1;
                }
                output.extend(&region_chars[start..end]);
            }
            'd' => {}
            _ => output.extend(&new[j1..j2]),
        }
    }
    output
}

fn build_unicode_normalized_result(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> io::Result<Option<String>> {
    let spans = unicode_normalized_matches(content, old)?;
    if spans.is_empty() {
        return Ok(None);
    }
    if spans_overlap(&spans) {
        return Err(io::Error::other(
            "unicode_normalized matches overlap; provide more context to identify a safe edit",
        ));
    }
    if spans.len() > 1 && !replace_all {
        return Err(ambiguous_spans_error(content, &spans));
    }
    let new_has_newline_literal = new.contains("\\n");
    let old_newline_literals = if new_has_newline_literal {
        old.match_indices("\\n").count()
    } else {
        0
    };
    let mut has_matched_tab = false;
    let mut has_matched_cr = false;
    for &(start, end) in &spans {
        let region = &content[start..end];
        if newline_literal_drift(new_has_newline_literal, old_newline_literals, region) {
            return Err(newline_literal_drift_error());
        }
        has_matched_tab |= region.contains('\t');
        has_matched_cr |= region.contains('\r');
    }
    let effective_new = maybe_unescape_new_string(new, old, has_matched_tab, has_matched_cr);
    let norm_old = unicode_normalize(old).chars().collect::<Vec<_>>();
    let new_chars = effective_new.chars().collect::<Vec<_>>();
    let opcodes = sequence_opcodes(&norm_old, &new_chars);
    let limit = usize::try_from(MAX_FILE_BYTES).unwrap_or(usize::MAX);
    let mut output = String::new();
    let mut cursor = 0usize;
    for &(start, end) in &spans {
        append_bounded(&mut output, &content[cursor..start], limit)?;
        let region = &content[start..end];
        let adjusted = preserve_unicode_in_replacement(region, &new_chars, &norm_old, &opcodes);
        let allow_reindent = !match_starts_mid_line(content, start, end);
        for_each_replacement_piece(region, old, &adjusted, allow_reindent, |piece| {
            append_bounded(&mut output, piece, limit)
        })?;
        cursor = end;
    }
    append_bounded(&mut output, &content[cursor..], limit)?;
    Ok(Some(output))
}

/// Byte offset of each `\n`-separated line of `content`.
fn line_starts(content: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut offset = 0usize;
    for line in content.split('\n') {
        starts.push(offset);
        offset += line.len() + 1;
    }
    starts
}

/// Span covering `width` lines from line `index` (Python `_calculate_line_positions`).
fn window_span(content: &str, starts: &[usize], index: usize, width: usize) -> (usize, usize) {
    let end = starts
        .get(index + width)
        .map_or(content.len(), |next| next - 1);
    (starts[index], end.min(content.len()))
}

/// Python `str.strip()` whitespace.
fn py_strip(text: &str) -> &str {
    text.trim_matches(is_python_whitespace)
}

/// `SequenceMatcher(None, a, b).ratio()`.
fn sequence_ratio(a: &str, b: &str) -> f64 {
    let a = a.chars().collect::<Vec<_>>();
    let b = b.chars().collect::<Vec<_>>();
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }
    let matched = sequence_opcodes(&a, &b)
        .iter()
        .filter(|opcode| opcode.0 == 'e')
        .map(|opcode| opcode.2 - opcode.1)
        .sum::<usize>();
    2.0 * matched as f64 / total as f64
}

/// Python `_strategy_block_anchor`: anchor on the first and last lines, then
/// similarity-score the middle (0.50 for a sole candidate, 0.70 otherwise).
fn block_anchor_matches(content: &str, pattern: &str) -> Vec<(usize, usize)> {
    let norm_pattern = unicode_normalize(pattern);
    let pattern_lines = norm_pattern.split('\n').collect::<Vec<_>>();
    let width = pattern_lines.len();
    if width < 2 {
        return Vec::new();
    }
    let first = py_strip(pattern_lines[0]);
    let last = py_strip(pattern_lines[width - 1]);
    let norm_content = unicode_normalize(content);
    let norm_lines = norm_content.split('\n').collect::<Vec<_>>();
    if width > norm_lines.len() {
        return Vec::new();
    }
    let candidates = (0..=norm_lines.len() - width)
        .filter(|&i| {
            py_strip(norm_lines[i]) == first && py_strip(norm_lines[i + width - 1]) == last
        })
        .collect::<Vec<_>>();
    let threshold = if candidates.len() == 1 { 0.50 } else { 0.70 };
    let pattern_middle = pattern_lines[1..width - 1].join("\n");
    let starts = line_starts(content);
    candidates
        .into_iter()
        .filter(|&i| {
            width <= 2
                || sequence_ratio(
                    &norm_lines[i + 1..i + width - 1].join("\n"),
                    &pattern_middle,
                ) >= threshold
        })
        .map(|i| window_span(content, &starts, i, width))
        .collect()
}

/// Python `_strategy_context_aware`: first and last lines and every non-blank
/// pattern line must be at least 0.80 similar to the window's line.
fn context_aware_matches(content: &str, pattern: &str) -> Vec<(usize, usize)> {
    let pattern_lines = pattern.split('\n').map(py_strip).collect::<Vec<_>>();
    let content_lines = content.split('\n').collect::<Vec<_>>();
    let width = pattern_lines.len();
    if width > content_lines.len() {
        return Vec::new();
    }
    let similar = |wanted: &str, actual: &str| {
        let actual = py_strip(actual);
        wanted == actual || sequence_ratio(wanted, actual) >= 0.80
    };
    let starts = line_starts(content);
    (0..=content_lines.len() - width)
        .filter(|&i| {
            let block = &content_lines[i..i + width];
            similar(pattern_lines[0], block[0])
                && similar(pattern_lines[width - 1], block[width - 1])
                && pattern_lines
                    .iter()
                    .zip(block)
                    .all(|(wanted, actual)| wanted.is_empty() || similar(wanted, actual))
        })
        .map(|i| window_span(content, &starts, i, width))
        .collect()
}

/// Length of a leading `N|` read_file gutter prefix (digits only), if any.
fn gutter_digits(line: &str) -> Option<usize> {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0 && line.as_bytes().get(digits) == Some(&b'|')).then_some(digits)
}

/// Python `_strip_line_number_gutter`: `text` without a verbatim read_file
/// `N|` gutter, or `None` when it is not one.
fn strip_line_number_gutter(text: &str, min_numbered: usize) -> Option<String> {
    let mut stripped = Vec::new();
    let mut expected: Option<u64> = None;
    let mut numbered = 0usize;
    for line in text.split('\n') {
        let mut line = line;
        match gutter_digits(line) {
            None if !py_strip(line).is_empty() => return None,
            Some(digits) => {
                let number = line[..digits].parse::<u64>().ok()?;
                if expected.is_some_and(|wanted| wanted != number) {
                    return None;
                }
                expected = Some(number);
                numbered += 1;
                line = &line[digits + 1..];
            }
            None => {}
        }
        expected = expected.and_then(|value| value.checked_add(1));
        stripped.push(line);
    }
    (numbered >= min_numbered).then(|| stripped.join("\n"))
}

/// Upstream `_gutter_stripped_old`: `old` minus a read_file gutter and whether
/// only whole-line matching is allowed (a single numbered line, so a bare `2|4`
/// stripped to `4` cannot land inside `a = 4`). `None` when `old` has no gutter,
/// strips to whitespace, or the file itself has gutter-shaped lines.
fn gutter_stripped_old(content: &str, old: &str) -> Option<(String, bool)> {
    let stripped = strip_line_number_gutter(old, 1)?;
    if py_strip(&stripped).is_empty()
        || content
            .split('\n')
            .any(|line| gutter_digits(line).is_some())
    {
        return None;
    }
    let whole_line = strip_line_number_gutter(old, 2).is_none();
    Some((stripped, whole_line))
}

type SimilarityFinder = fn(&str, &str) -> Vec<(usize, usize)>;

/// Similarity tier (`block_anchor`, then `context_aware`), run only after every
/// precise strategy missed. A unique approximate match is replaced; several
/// are refused even under `replace_all`.
fn build_similarity_result(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> io::Result<Option<Replaced>> {
    let strategies: [(&str, SimilarityFinder); 2] = [
        ("block_anchor", block_anchor_matches),
        ("context_aware", context_aware_matches),
    ];
    for (name, find) in strategies {
        let spans = find(content, old);
        let Some(&(start, end)) = spans.first() else {
            continue;
        };
        if spans.len() > 1 {
            if !replace_all {
                return Err(ambiguous_spans_error(content, &spans));
            }
            return Err(io::Error::other(format!(
                "Found {} approximate matches via the '{name}' strategy; replace_all only applies to exact matches. Provide the precise text (whitespace included) so an exact/line-trimmed match can be made.",
                spans.len(),
            )));
        }
        let region = &content[start..end];
        let new_has_newline_literal = new.contains("\\n");
        let old_newline_literals = if new_has_newline_literal {
            old.match_indices("\\n").count()
        } else {
            0
        };
        if newline_literal_drift(new_has_newline_literal, old_newline_literals, region) {
            return Err(newline_literal_drift_error());
        }
        let effective_new =
            maybe_unescape_new_string(new, old, region.contains('\t'), region.contains('\r'));
        let limit = usize::try_from(MAX_FILE_BYTES).unwrap_or(usize::MAX);
        let mut output = String::new();
        append_bounded(&mut output, &content[..start], limit)?;
        let allow_reindent = !match_starts_mid_line(content, start, end);
        for_each_replacement_piece(region, old, &effective_new, allow_reindent, |piece| {
            append_bounded(&mut output, piece, limit)
        })?;
        append_bounded(&mut output, &content[end..], limit)?;
        return Ok(Some(Replaced {
            text: output,
            similarity: Some(name),
            gutter_stripped: false,
        }));
    }
    Ok(None)
}

fn spans_overlap(spans: &[(usize, usize)]) -> bool {
    spans.windows(2).any(|pair| pair[0].1 > pair[1].0)
}

/// Upstream `_format_match_locations`: up to five `L<line>: <snippet>` rows.
fn format_match_locations(content: &str, starts: &[usize]) -> String {
    const CAP: usize = 5;
    let mut rows = Vec::new();
    for &start in starts.iter().take(CAP) {
        let line_no = content[..start].matches('\n').count() + 1;
        let line_start = content[..start].rfind('\n').map_or(0, |at| at + 1);
        let line_end = content[line_start..]
            .find('\n')
            .map_or(content.len(), |at| line_start + at);
        let snippet = py_strip(&content[line_start..line_end]);
        let snippet = if snippet.chars().count() > 80 {
            let head: String = snippet.chars().take(77).collect();
            format!("{head}...")
        } else {
            snippet.to_owned()
        };
        rows.push(format!("  L{line_no}: {snippet}"));
    }
    if starts.len() > CAP {
        rows.push(format!("  ... and {} more", starts.len() - CAP));
    }
    rows.join("\n")
}

/// Upstream's `Found N matches` error with the matching lines listed.
fn ambiguous_match_error(content: &str, starts: &[usize]) -> io::Error {
    io::Error::other(format!(
        "Found {} matches for old_string. Provide more context to make it unique, or use replace_all=True. Matches:\n{}",
        starts.len(),
        format_match_locations(content, starts),
    ))
}

fn ambiguous_spans_error(content: &str, spans: &[(usize, usize)]) -> io::Error {
    let starts: Vec<usize> = spans.iter().map(|&(start, _)| start).collect();
    ambiguous_match_error(content, &starts)
}

/// Ambiguity for the whitespace-collapsing strategies: re-walk every match
/// (error path only) so the listing and count cover all of them.
fn ambiguous_collapsed_error(
    content: &str,
    normalized: &str,
    pattern: &str,
    is_whitespace: fn(char) -> bool,
) -> io::Error {
    let mut starts = Vec::new();
    let walked = visit_collapsed_whitespace_matches(
        content,
        normalized,
        pattern,
        is_whitespace,
        |(start, _)| {
            starts.push(start);
            Ok(true)
        },
    );
    match walked {
        Ok(_) => ambiguous_match_error(content, &starts),
        Err(error) => error,
    }
}

/// Upstream `find_closest_lines`: numbered snippets of the lines most similar
/// to `old`'s anchor line, or an empty string.
fn find_closest_lines(old: &str, content: &str) -> String {
    const CONTEXT: usize = 2;
    const MAX_RESULTS: usize = 3;
    let old_lines: Vec<&str> = py_splitlines(old);
    let content_lines: Vec<&str> = py_splitlines(content);
    if old_lines.is_empty() || content_lines.is_empty() {
        return String::new();
    }
    let first = py_strip(old_lines[0]);
    let anchor = if first.is_empty() {
        old_lines
            .iter()
            .map(|line| py_strip(line))
            .find(|line| !line.is_empty())
            .unwrap_or("")
    } else {
        first
    };
    if anchor.is_empty() {
        return String::new();
    }
    let mut scored: Vec<(f64, usize)> = content_lines
        .iter()
        .enumerate()
        .filter(|(_, line)| !py_strip(line).is_empty())
        .map(|(index, line)| (sequence_ratio(anchor, py_strip(line)), index))
        .collect();
    // Stable sort by descending score, as Python's `sorted(key=-ratio)`.
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    let top: Vec<(f64, usize)> = scored
        .into_iter()
        .filter(|(score, _)| *score > 0.3)
        .take(MAX_RESULTS)
        .collect();
    if top.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    let mut seen = Vec::new();
    for &(_, index) in &top {
        let start = index.saturating_sub(CONTEXT);
        let end = content_lines.len().min(index + old_lines.len() + CONTEXT);
        if seen.contains(&(start, end)) {
            continue;
        }
        seen.push((start, end));
        parts.push(
            (start..end)
                .map(|at| format!("{:4}| {}", at + 1, content_lines[at]))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    let mut result = parts.join("\n---\n");
    let best = content_lines[top[0].1];
    if py_strip(best) == anchor && best != old_lines[0] {
        result.push_str(&format!(
            "\n\nWhitespace difference detected (→ = tab, · = space):\n  file has: {}\n  you sent: {}\nUse the exact whitespace shown in 'file has'.",
            visualize_whitespace(best),
            visualize_whitespace(old_lines[0]),
        ));
    }
    result
}

fn visualize_whitespace(line: &str) -> String {
    let stripped = line.trim_start_matches([' ', '\t']);
    let prefix = &line[..line.len() - stripped.len()];
    let mut shown: String = prefix
        .chars()
        .map(|ch| if ch == '\t' { '→' } else { '·' })
        .collect();
    shown.push_str(stripped);
    shown
}

/// Python `str.splitlines()`: splits on the full set of line boundaries.
fn py_splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        let boundary = matches!(
            ch,
            '\n' | '\r'
                | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !boundary {
            continue;
        }
        let mut next = at + ch.len_utf8();
        if ch == '\r'
            && let Some(&(_, '\n')) = chars.peek()
        {
            chars.next();
            next += 1;
        }
        lines.push(&text[start..at]);
        start = next;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Upstream `format_no_match_hint` for a plain no-match error.
fn no_match_hint(error: &str, old: &str, content: &str) -> String {
    if !error.starts_with("Could not find") {
        return String::new();
    }
    let hint = find_closest_lines(old, content);
    if hint.is_empty() {
        String::new()
    } else {
        format!("\n\nDid you mean one of these sections?\n{hint}")
    }
}

#[derive(Debug)]
struct FileSizeLimitError;

impl fmt::Display for FileSizeLimitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("patch would exceed the workspace file size limit")
    }
}

impl Error for FileSizeLimitError {}

fn file_size_error() -> io::Error {
    io::Error::other(FileSizeLimitError)
}

fn is_file_size_error(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.downcast_ref::<FileSizeLimitError>().is_some())
}

fn ensure_file_size(size: usize) -> io::Result<()> {
    if u64::try_from(size).unwrap_or(u64::MAX) > MAX_FILE_BYTES {
        return Err(file_size_error());
    }
    Ok(())
}

struct Indentation<'old, 'file> {
    old: &'old str,
    file: &'file str,
}

fn indentation<'old, 'file>(
    region: &'file str,
    old: &'old str,
) -> Option<Indentation<'old, 'file>> {
    let old_line = old.split('\n').find(|line| !line.trim().is_empty())?;
    let file_line = region.split('\n').find(|line| !line.trim().is_empty())?;
    let old_indent = old_line.len() - old_line.trim_start_matches([' ', '\t']).len();
    let file_indent = file_line.len() - file_line.trim_start_matches([' ', '\t']).len();
    let old_prefix = &old_line[..old_indent];
    let file_prefix = &file_line[..file_indent];
    if old_prefix == file_prefix {
        None
    } else {
        Some(Indentation {
            old: old_prefix,
            file: file_prefix,
        })
    }
}

fn match_starts_mid_line(content: &str, start: usize, end: usize) -> bool {
    let mut first_line_start = start;
    for line in content[start..end].split('\n') {
        if !line.trim().is_empty() {
            let line_start = content[..first_line_start]
                .rfind('\n')
                .map_or(0, |index| index + 1);
            return !content[line_start..first_line_start]
                .trim_matches([' ', '\t', '\r'])
                .is_empty();
        }
        first_line_start += line.len() + 1;
    }
    false
}

fn for_each_replacement_piece(
    region: &str,
    old: &str,
    new: &str,
    allow_reindent: bool,
    mut visit: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    let plan = allow_reindent.then(|| indentation(region, old)).flatten();
    for (index, line) in new.split('\n').enumerate() {
        if index > 0 {
            visit("\n")?;
        }
        if let Some(plan) = &plan
            && !line.trim().is_empty()
        {
            visit(plan.file)?;
            let rest = line
                .strip_prefix(plan.old)
                .unwrap_or_else(|| line.trim_start_matches([' ', '\t']));
            visit(rest)?;
        } else {
            visit(line)?;
        }
    }
    Ok(())
}

fn replacement_size(region: &str, old: &str, new: &str, allow_reindent: bool) -> io::Result<usize> {
    let mut length = 0usize;
    for_each_replacement_piece(region, old, new, allow_reindent, |piece| {
        length = length
            .checked_add(piece.len())
            .ok_or_else(file_size_error)?;
        ensure_file_size(length)
    })?;
    Ok(length)
}

fn build_line_trimmed_result(
    content: &str,
    old: &str,
    new: &str,
    spans: &[(usize, usize)],
) -> io::Result<String> {
    let mut output_size = 0usize;
    let mut cursor = 0usize;
    for &(start, end) in spans {
        output_size = output_size
            .checked_add(start - cursor)
            .ok_or_else(file_size_error)?;
        ensure_file_size(output_size)?;
        let replacement = replacement_size(&content[start..end], old, new, true)?;
        output_size = output_size
            .checked_add(replacement)
            .ok_or_else(file_size_error)?;
        ensure_file_size(output_size)?;
        cursor = end;
    }
    output_size = output_size
        .checked_add(content.len() - cursor)
        .ok_or_else(file_size_error)?;
    ensure_file_size(output_size)?;

    let limit = usize::try_from(MAX_FILE_BYTES).unwrap_or(usize::MAX);
    let mut output = String::with_capacity(output_size);
    cursor = 0;
    for &(start, end) in spans {
        append_bounded(&mut output, &content[cursor..start], limit)?;
        for_each_replacement_piece(&content[start..end], old, new, true, |piece| {
            append_bounded(&mut output, piece, limit)
        })?;
        cursor = end;
    }
    append_bounded(&mut output, &content[cursor..], limit)?;
    debug_assert_eq!(output.len(), output_size);
    Ok(output)
}

fn append_bounded(output: &mut String, piece: &str, limit: usize) -> io::Result<()> {
    let length = output
        .len()
        .checked_add(piece.len())
        .filter(|length| *length <= limit)
        .ok_or_else(file_size_error)?;
    output.push_str(piece);
    debug_assert_eq!(output.len(), length);
    Ok(())
}

fn diff(before: &str, after: &str, path: &Path) -> String {
    diff_between(
        before,
        after,
        &format!("a/{}", path.display()),
        &format!("b/{}", path.display()),
    )
}

fn diff_between(before: &str, after: &str, from: &str, to: &str) -> String {
    let before = redact(before);
    let after = redact(after);
    // Like `difflib.unified_diff`, emit each line verbatim: a final line
    // without a line feed gets no "\ No newline" marker.
    let text_diff = TextDiff::configure()
        .timeout(Duration::from_millis(250))
        .diff_lines(&before, &after);
    let unified = text_diff.unified_diff();
    let mut diff = String::new();
    for hunk in unified.iter_hunks() {
        if diff.is_empty() {
            diff.push_str(&format!("--- {from}\n+++ {to}\n"));
        }
        diff.push_str(&format!("{}\n", hunk.header()));
        for change in hunk.iter_changes() {
            diff.push_str(match change.tag() {
                ChangeTag::Equal => " ",
                ChangeTag::Delete => "-",
                ChangeTag::Insert => "+",
            });
            diff.push_str(change.value());
        }
    }
    const MAX_DIFF_BYTES: usize = 100_000;
    if diff.len() > MAX_DIFF_BYTES {
        let mut end = MAX_DIFF_BYTES;
        while !diff.is_char_boundary(end) {
            end -= 1;
        }
        diff.truncate(end);
        diff.push_str("\n... [truncated]");
    }
    diff
}

fn redact(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut keys = PrivateKeyBlocks::default();
    for line in text.split_inclusive('\n') {
        let plain = line.strip_suffix('\n').unwrap_or(line);
        match keys.observe(plain) {
            KeyLine::Ordinary => output.push_str(&file_line(plain)),
            KeyLine::Beginning => output.push_str(PRIVATE_KEY_MARKER),
            KeyLine::Covered => continue,
        }
        if plain.len() < line.len() {
            output.push('\n');
        }
    }
    output
}

/// The tool's model-facing schema.
pub fn definition() -> serde_json::Value {
    serde_json::json!({
        "name": "patch",
        "description": "Replace text in an existing UTF-8 workspace file, matching exact text first, then line-trimmed, collapsed spaces/tabs, escaped control sequences, or hard-wrapped ASCII whitespace. Returns a unified diff. Use replace_all to edit every matching location. For multi-file or bulk edits, send only `patch` instead: a V4A patch that can update, add, delete and move files, validated in full before any file changes. Requires approval.",
        "parameters": {
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path relative to the workspace"},
                "old_string": {"type": "string", "description": "Exact existing text to replace"},
                "new_string": {"type": "string", "description": "Replacement text. An empty string deletes the match."},
                "replace_all": {"type": "boolean", "default": false},
                "patch": {"type": "string", "description": "V4A patch, sent instead of path, old_string and new_string. Format:\n*** Begin Patch\n*** Update File: path/to/file\n@@ context hint @@\n context line\n-removed line\n+added line\n*** End Patch"}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::io;

    use std::path::PathBuf;

    use super::{
        GUTTER_MISS_SUFFIX, GUTTER_NEW_STRING_ERROR, GUTTER_STRIPPED_NOTE, IDENTICAL_STRINGS_ERROR,
        NO_MATCH, Replaced, Replacement, build_escape_normalized_result, build_line_trimmed_result,
        build_unicode_normalized_result, build_whitespace_collapsed_result,
        build_whitespace_normalized_result, collapse_whitespace, file_size_error,
        gutter_stripped_old, is_file_size_error, is_python_whitespace, line_trimmed_matches,
        maybe_unescape_new_string, miss_suffix, replace_text, sequence_opcodes, sequence_ratio,
        spans_overlap, unicode_normalized_matches,
    };
    use crate::read_file::MAX_FILE_BYTES;

    #[test]
    fn line_trimmed_spans_cover_original_layout() {
        let content = "  fn greet() {\n    return 1;   \n}\n";
        let pattern = "fn greet() {\n  return 1;\n}";
        let spans = line_trimmed_matches(content, pattern).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(
            &content[spans[0].0..spans[0].1],
            "  fn greet() {\n    return 1;   \n}"
        );
        assert_eq!(
            build_line_trimmed_result(content, pattern, "fn greet() {\n  return 2;\n}", &spans)
                .unwrap(),
            "  fn greet() {\n    return 2;\n  }\n"
        );
    }

    #[test]
    fn long_whitespace_anchor_uses_the_original_span_size() {
        let content = "x";
        let old = format!("{}x", " ".repeat(128));
        assert!(old.len() > content.len());
        let spans = line_trimmed_matches(content, &old).unwrap();
        assert_eq!(spans, [(0, 1)]);
        assert_eq!(
            build_line_trimmed_result(content, &old, "y", &spans).unwrap(),
            "y"
        );
    }

    #[test]
    fn overlapping_line_windows_are_rejected() {
        let spans = line_trimmed_matches(" x \n x \n x \n", "x\nx").unwrap();
        assert_eq!(spans.len(), 2);
        assert!(spans_overlap(&spans));
        assert!(!spans_overlap(&[(0, 2), (2, 4)]));
    }

    #[test]
    fn whitespace_normalized_match_replaces_the_original_whitespace_span() {
        let content = "let\tvalue  =\t1;\n";
        let pattern = "let value = 1;";
        assert_eq!(
            build_whitespace_normalized_result(content, pattern, "let value = 2;", false).unwrap(),
            Some("let value = 2;\n".to_owned())
        );
    }

    #[test]
    fn whitespace_normalized_mapping_keeps_unicode_offsets_valid() {
        let content = "π =\t1";
        assert_eq!(
            build_whitespace_normalized_result(content, "π = 1", "π = 2", false).unwrap(),
            Some("π = 2".to_owned())
        );
    }

    #[test]
    fn whitespace_normalized_match_maps_full_runs_at_both_boundaries() {
        let content = "a\t  b";
        assert_eq!(
            build_whitespace_normalized_result(content, "a b", "x", false).unwrap(),
            Some("x".to_owned())
        );
        let content = "prefix foo \t  suffix";
        assert_eq!(
            build_whitespace_normalized_result(content, "foo ", "bar", false).unwrap(),
            Some("prefix barsuffix".to_owned())
        );
    }

    #[test]
    fn whitespace_normalized_replacement_reanchors_indent_and_preserves_midline_indent() {
        assert_eq!(
            build_whitespace_normalized_result("    a  b\n", " a b", " a c", false).unwrap(),
            Some("    a c\n".to_owned())
        );
        assert_eq!(
            build_whitespace_normalized_result("    a  b\n  a   b\n", " a b", " a c", true)
                .unwrap(),
            Some("    a c\n  a c\n".to_owned())
        );
        assert_eq!(
            build_whitespace_normalized_result("prefix  a  b\n", " a b", " a c", false).unwrap(),
            Some("prefix a c\n".to_owned())
        );
    }

    #[test]
    fn escape_normalized_strategy_replaces_control_escape_spelling() {
        assert_eq!(
            build_escape_normalized_result("call(\t1)\n", "call(\\t1)", "call(2)", false).unwrap(),
            Some("call(2)\n".to_owned())
        );
        assert_eq!(
            build_escape_normalized_result("value = call(\t1)\n", "call(\\t1)", "call(2)", false)
                .unwrap(),
            Some("value = call(2)\n".to_owned())
        );
        assert_eq!(
            build_escape_normalized_result(
                "call(\t1)\ncall(\t1)\n",
                "call(\\t1)",
                "call(2)",
                true,
            )
            .unwrap(),
            Some("call(2)\ncall(2)\n".to_owned())
        );
    }

    #[test]
    fn whitespace_collapsed_matches_hard_wraps_and_preserves_unmatched_layout() {
        let content = "prefix\r\n  soft-\r\n  wrap\tline  \r\nsuffix\r\n";
        assert_eq!(
            build_whitespace_collapsed_result(content, "soft- wrap line", "folded", false).unwrap(),
            Some("prefix\r\n  folded  \r\nsuffix\r\n".to_owned())
        );
        assert_eq!(
            build_whitespace_collapsed_result("hard\u{000b}wrap", "hard wrap", "joined", false)
                .unwrap(),
            Some("joined".to_owned())
        );
    }

    #[test]
    fn whitespace_collapsed_declines_boundary_whitespace_and_supports_replace_all() {
        assert_eq!(
            build_whitespace_collapsed_result("hard\nwrap", " hard wrap", "x", false).unwrap(),
            None
        );
        assert_eq!(
            build_whitespace_collapsed_result(
                "wrap\ntext | wrap\ttext",
                "wrap text",
                "finished",
                true,
            )
            .unwrap(),
            Some("finished | finished".to_owned())
        );
        assert_eq!(
            build_whitespace_collapsed_result("hard\nwrap", "\u{001c}hard wrap", "x", false)
                .unwrap(),
            None
        );
        assert_eq!(
            build_whitespace_collapsed_result("hard\nwrap", "hard wrap\u{2003}", "x", false)
                .unwrap(),
            None
        );
    }

    #[test]
    fn whitespace_collapsed_treats_unicode_whitespace_as_one_run() {
        assert_eq!(
            build_whitespace_collapsed_result("soft\u{00a0}wrap", "soft wrap", "joined", false)
                .unwrap(),
            Some("joined".to_owned())
        );
        // A mixed run (newline, NBSP, ideographic space, U+0085) collapses whole.
        assert_eq!(
            build_whitespace_collapsed_result(
                "pre\nhard\n\u{00a0}\u{3000}\u{0085}wrap\npost",
                "hard wrap",
                "joined",
                false,
            )
            .unwrap(),
            Some("pre\njoined\npost".to_owned())
        );
        // The pattern may carry Unicode whitespace too.
        assert_eq!(
            build_whitespace_collapsed_result("hard\n  wrap", "hard\u{2009}wrap", "x", false)
                .unwrap(),
            Some("x".to_owned())
        );
        // Multi-byte whitespace and text keep original byte offsets valid.
        assert_eq!(
            build_whitespace_collapsed_result("\u{e9}a\u{2003}\u{2003}b\u{e9}", "a b", "-", false,)
                .unwrap(),
            Some("\u{e9}-\u{e9}".to_owned())
        );
        // Unicode-whitespace occurrences now count toward ambiguity.
        assert!(
            build_whitespace_collapsed_result(
                "hard\nwrap | hard\n\u{00a0}wrap",
                "hard wrap",
                "joined",
                false,
            )
            .is_err()
        );
        assert_eq!(
            build_whitespace_collapsed_result(
                "hard\nwrap | hard\n\u{00a0}wrap",
                "hard wrap",
                "joined",
                true,
            )
            .unwrap(),
            Some("joined | joined".to_owned())
        );
    }

    #[test]
    fn whitespace_collapse_bounds_normalized_working_text() {
        assert_eq!(
            collapse_whitespace("a  \n b", 3, is_python_whitespace),
            Some("a b".to_owned())
        );
        assert_eq!(collapse_whitespace("abc", 2, is_python_whitespace), None);
    }

    #[test]
    fn crlf_alone_does_not_trigger_new_cr_unescaping() {
        assert_eq!(
            maybe_unescape_new_string("path\\rname", "path\r\nname", false, true),
            "path\\rname"
        );
    }

    #[test]
    fn replace_all_indentation_expansion_is_bounded_before_building() {
        let indent = " ".repeat((MAX_FILE_BYTES as usize / 4) + 16);
        let content = format!("{indent}x\n{indent}x");
        assert!(content.len() < MAX_FILE_BYTES as usize);
        let spans = line_trimmed_matches(&content, "x ").unwrap();
        assert_eq!(spans.len(), 2);
        let error = build_line_trimmed_result(&content, "x ", "x\nx", &spans).unwrap_err();
        assert!(error.to_string().contains("file size limit"));
        assert!(is_file_size_error(&error));
    }

    #[test]
    fn size_guard_uses_a_typed_error_detail() {
        assert!(is_file_size_error(&file_size_error()));
        assert!(!is_file_size_error(&io::Error::other("file size limit")));
    }

    #[test]
    fn unicode_normalized_preserves_file_typography_outside_the_edit() {
        let content = "say \u{201c}hi\u{201d} \u{2014} now\n";
        let changed = build_unicode_normalized_result(
            content,
            "say \"hi\" -- now",
            "say \"bye\" -- now",
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(changed, "say \u{201c}bye\u{201d} \u{2014} now\n");
    }

    #[test]
    fn unicode_normalized_keeps_each_occurrence_and_refuses_ambiguity() {
        let content = "a\u{2019}b 1\na\u{2018}b 2\n";
        let error = build_unicode_normalized_result(content, "a'b", "a'cc", false).unwrap_err();
        assert!(error.to_string().contains("Found 2 matches for old_string"));
        let changed = build_unicode_normalized_result(content, "a'b", "a'cc", true)
            .unwrap()
            .unwrap();
        assert_eq!(changed, "a\u{2019}cc 1\na\u{2018}cc 2\n");
    }

    #[test]
    fn unicode_normalized_drops_matches_inside_an_expansion() {
        assert!(
            unicode_normalized_matches("x\u{2014}y", "-y")
                .unwrap()
                .is_empty()
        );
        assert!(
            unicode_normalized_matches("plain", "plain")
                .unwrap()
                .is_empty()
        );
        let content = "  \u{201c}a\u{201d}\n  \u{201c}b\u{201d}\n";
        let spans = unicode_normalized_matches(content, "\"a\"\n\"b\"").unwrap();
        assert_eq!(spans, vec![(0, content.len() - 1)]);
    }

    #[test]
    fn sequence_opcodes_match_difflib() {
        let a = "qabxcd".chars().collect::<Vec<_>>();
        let b = "abycdf".chars().collect::<Vec<_>>();
        assert_eq!(
            sequence_opcodes(&a, &b),
            vec![
                ('d', 0, 1, 0, 0),
                ('e', 1, 3, 0, 2),
                ('r', 3, 4, 2, 3),
                ('e', 4, 6, 3, 5),
                ('i', 6, 6, 5, 6),
            ]
        );
    }

    fn edit<'a>(old: &'a str, new: &'a str, all: bool) -> Replacement<'a> {
        Replacement {
            path: PathBuf::from("f.txt"),
            old,
            new,
            all,
        }
    }

    #[test]
    fn sequence_ratio_matches_difflib() {
        assert!((sequence_ratio("abcd", "bcde") - 0.75).abs() < 1e-12);
        assert!((sequence_ratio("", "") - 1.0).abs() < 1e-12);
        assert!(sequence_ratio("abc", "xyz").abs() < 1e-12);
    }

    #[test]
    fn block_anchor_matches_similar_middle() {
        let content = "def foo():\n    x = 1\n    y = 2\n    return x + y\n";
        let old = "def foo():\n    x = 1\n    y = 9\n    return x + y";
        let changed = replace_text(content, &edit(old, "def foo():\n    return 0", false))
            .unwrap()
            .unwrap();
        assert_eq!(changed.text, "def foo():\n    return 0\n");
    }

    #[test]
    fn block_anchor_rejects_unrelated_middle() {
        let content = "class Foo:\n    completely = 'unrelated'\n    content = 'here'\n    nothing = 'in common'\n    pass\n";
        let old = "class Foo:\n    x = 1\n    y = 2\n    z = 3\n    pass";
        assert!(
            replace_text(content, &edit(old, "replaced", false))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn block_anchor_uses_the_stricter_threshold_for_rival_anchors() {
        let block = "start\nalpha beta gamma\nend\n";
        let content = format!("{block}{block}");
        // Middle ratio is above 0.50 but below 0.70, so rivals are not accepted.
        let old = "start\nalpha beta xxxxx\nend";
        assert!(
            replace_text(&content, &edit(old, "new", false))
                .unwrap()
                .is_none()
        );
        // A sole candidate accepts the same middle.
        let sole = format!("{block}other\n");
        let changed = replace_text(&sole, &edit(old, "new", false))
            .unwrap()
            .unwrap();
        assert_eq!(changed.text, "new\nother\n");
    }

    #[test]
    fn block_anchor_with_two_lines_accepts_every_anchored_pair() {
        let content = "a\nzzz\nb\n";
        assert!(
            replace_text(content, &edit("a\nb", "c", false))
                .unwrap()
                .is_none()
        );
        let content = "if x:\n  go()\n";
        let changed = replace_text(content, &edit("if x:\n  go()", "z", false)).unwrap();
        assert_eq!(changed.map(|r| r.text).as_deref(), Some("z\n"));
    }

    #[test]
    fn block_anchor_normalizes_unicode_and_keeps_original_offsets() {
        let content = "\u{2014} head\nmiddle line one\nmiddle line twp\ntail\n";
        let old = "-- head\nmiddle line one\nmiddle line two\ntail";
        let changed = replace_text(content, &edit(old, "replaced", false))
            .unwrap()
            .unwrap();
        assert_eq!(changed.text, "replaced\n");
    }

    #[test]
    fn context_aware_replaces_when_every_line_is_close() {
        let content = "alpha one\nbeta two\ngamma three\n";
        let old = "alpha one\nbeta 2\ngamma three";
        let changed = replace_text(
            content,
            &edit(old, "alpha one\nbeta TWO\ngamma three", false),
        )
        .unwrap()
        .unwrap();
        assert_eq!(changed.text, "alpha one\nbeta TWO\ngamma three\n");
    }

    #[test]
    fn context_aware_rejects_a_half_garbage_block() {
        let content = "config_value = 100\nthreshold = 200\n";
        let old = "config_value = 999\ntotally_unrelated_line_here";
        assert!(
            replace_text(content, &edit(old, "config_value = 42\nx", false))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn similarity_matches_never_apply_to_replace_all() {
        let content = "alpha one\nbeta two\nalpha one\nbeta two\n";
        let error =
            replace_text(content, &edit("alpha one\nbeta twp", "QQ\nRR", true)).unwrap_err();
        assert!(error.to_string().contains("approximate matches"));
        let error =
            replace_text(content, &edit("alpha one\nbeta twp", "QQ\nRR", false)).unwrap_err();
        assert!(error.to_string().contains("Found 2 matches for old_string"));
    }

    fn recover(content: &str, old: &str, new: &str, all: bool) -> io::Result<Option<Replaced>> {
        replace_text(content, &edit(old, new, all))
    }

    #[test]
    fn gutter_paste_is_stripped_and_noted_instead_of_similarity_matched() {
        let content = "alpha one\nbeta two\ngamma three\n";
        let replaced = recover(
            content,
            "1|alpha one\n2|beta two\n3|gamma three",
            "1|alpha one\n2|beta TWO\n3|gamma three",
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(replaced.text, "alpha one\nbeta TWO\ngamma three\n");
        assert!(replaced.gutter_stripped);
        assert_eq!(replaced.similarity, None);
        // new_string without any gutter is also accepted as-is.
        let replaced = recover(content, "1|alpha one\n2|beta two", "x\ny", false)
            .unwrap()
            .unwrap();
        assert_eq!(replaced.text, "x\ny\ngamma three\n");
    }

    #[test]
    fn gutter_miss_gets_no_similarity_match_and_the_suffix() {
        let content = "alpha one\nbeta two\ngamma three\n";
        let old = "1|alpha one\n2|beta 2\n3|gamma three";
        assert!(recover(content, old, "x", false).unwrap().is_none());
        assert_eq!(miss_suffix(content, old), GUTTER_MISS_SUFFIX);
        assert_eq!(miss_suffix(content, "alpha one\nbeta 2"), "");
        let error = patch_error(content, old, "x", false);
        assert!(
            error.starts_with(&format!("{NO_MATCH}{GUTTER_MISS_SUFFIX}")),
            "{error}"
        );
    }

    #[test]
    fn single_numbered_line_only_matches_whole_lines() {
        let content = "a = 4\n4\n";
        let replaced = recover(content, "2|4", "5", false).unwrap().unwrap();
        assert_eq!(replaced.text, "a = 4\n5\n");
        assert!(replaced.gutter_stripped);
        let content = "a = 4\n";
        assert!(recover(content, "2|4", "5", false).unwrap().is_none());
    }

    #[test]
    fn raw_precise_match_wins_and_gutter_in_file_disables_recovery() {
        let content = "1|alpha\n2|beta\n";
        let replaced = recover(content, "1|alpha\n2|beta", "x", false)
            .unwrap()
            .unwrap();
        assert_eq!(replaced.text, "x\n");
        assert!(!replaced.gutter_stripped);
        // The file holds gutter-shaped lines, so a miss is not a gutter miss.
        assert_eq!(miss_suffix(content, "7|nope\n8|zip"), "");
    }

    #[test]
    fn unclean_new_string_gutter_is_refused() {
        let content = "alpha\nbeta\ngamma\n";
        let error = recover(content, "1|alpha\n2|beta", "1|alpha\nbeta", false).unwrap_err();
        assert_eq!(error.to_string(), GUTTER_NEW_STRING_ERROR);
        let error = recover(content, "1|alpha\n2|beta", "1|a\n5|b", false).unwrap_err();
        assert_eq!(error.to_string(), GUTTER_NEW_STRING_ERROR);
    }

    #[test]
    fn identical_stripped_strings_are_refused() {
        let content = "alpha\nbeta\n";
        let error = recover(content, "1|alpha\n2|beta", "alpha\nbeta", false).unwrap_err();
        assert_eq!(error.to_string(), IDENTICAL_STRINGS_ERROR);
    }

    #[test]
    fn gutter_blank_lines_may_lose_their_prefix() {
        let content = "alpha\n\nbeta\n";
        let replaced = recover(content, "1|alpha\n\n3|beta", "1|alpha\n\n3|BETA", false)
            .unwrap()
            .unwrap();
        assert_eq!(replaced.text, "alpha\n\nBETA\n");
        // Non-consecutive numbers are not a gutter.
        assert!(gutter_stripped_old(content, "1|alpha\n\n9|beta").is_none());
    }

    #[test]
    fn gutter_recovery_respects_ambiguity_and_replace_all() {
        let content = "x = 1\ny\nx = 1\ny\n";
        let error = recover(content, "1|x = 1\n2|y", "z", false).unwrap_err();
        assert!(error.to_string().contains("Found 2 matches"), "{error}");
        let replaced = recover(content, "1|x = 1\n2|y", "z", true)
            .unwrap()
            .unwrap();
        assert_eq!(replaced.text, "z\nz\n");
    }

    #[test]
    fn gutter_note_is_reported_by_the_patch_result() {
        let result = run_patch("alpha\nbeta\n", "1|alpha\n2|beta", "gamma", false).unwrap();
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["note"], GUTTER_STRIPPED_NOTE);
    }

    #[test]
    fn context_aware_no_match_on_a_large_file_is_bounded() {
        let big = (0..10_000)
            .map(|i| format!("line {i} content here"))
            .collect::<Vec<_>>()
            .join("\n");
        let old = (0..40)
            .map(|i| format!("nomatch xyzzy {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            replace_text(&big, &edit(&old, "x", false))
                .unwrap()
                .is_none()
        );
    }

    fn workspace(files: &[(&str, &str)]) -> (tempfile::TempDir, crate::workspace::Workspace) {
        let temporary = tempfile::tempdir().unwrap();
        let project = temporary.path().join("project");
        std::fs::create_dir(&project).unwrap();
        for (name, content) in files {
            std::fs::write(project.join(name), content).unwrap();
        }
        let workspace =
            crate::workspace::Workspace::open(&project, &temporary.path().join("state")).unwrap();
        (temporary, workspace)
    }

    fn run_patch(content: &str, old: &str, new: &str, all: bool) -> io::Result<serde_json::Value> {
        let (_temporary, workspace) = workspace(&[("f.txt", content)]);
        let arguments = serde_json::json!({
            "path": "f.txt", "old_string": old, "new_string": new, "replace_all": all,
        });
        let edit = Replacement::from_arguments(&arguments).unwrap();
        let tools = crate::lint::Toolchain::system();
        let lsp = crate::lsp::service_for(None);
        super::apply(
            &workspace,
            edit,
            &tokio_util::sync::CancellationToken::new(),
            &tools,
            &lsp,
        )
    }

    fn patch_error(content: &str, old: &str, new: &str, all: bool) -> String {
        run_patch(content, old, new, all).unwrap_err().to_string()
    }

    #[test]
    fn exact_ambiguity_lists_the_matching_lines() {
        let content = "first foo\nmiddle\nsecond foo\n";
        assert_eq!(
            patch_error(content, "foo", "bar", false),
            "Found 2 matches for old_string. Provide more context to make it unique, or use replace_all=True. Matches:\n  L1: first foo\n  L3: second foo"
        );
    }

    #[test]
    fn ambiguity_listing_caps_rows_and_truncates_snippets() {
        let long = format!("  foo {}  ", "x".repeat(100));
        let content = format!("{long}\n{}", "foo\n".repeat(6));
        let error = patch_error(&content, "foo", "bar", false);
        assert!(
            error.starts_with("Found 7 matches for old_string."),
            "{error}"
        );
        let truncated = format!("foo {}...", "x".repeat(73));
        assert!(
            error.contains(&format!("\n  L1: {truncated}\n  L2: foo\n")),
            "{error}"
        );
        assert!(error.ends_with("\n  L5: foo\n  ... and 2 more"), "{error}");
    }

    #[test]
    fn line_trimmed_and_normalized_ambiguity_also_list_matches() {
        let error = patch_error("  a = 1\nz\n\ta = 1\n", "a = 1", "b", false);
        assert!(
            error.starts_with("Found 2 matches for old_string."),
            "{error}"
        );
        assert!(
            error.ends_with("Matches:\n  L1: a = 1\n  L3: a = 1"),
            "{error}"
        );
        let error = patch_error("let  x = 1;\nlet\tx = 1;\n", "let x = 1;", "y", false);
        assert!(
            error.ends_with("Matches:\n  L1: let  x = 1;\n  L2: let\tx = 1;"),
            "{error}"
        );
    }

    #[test]
    fn no_match_appends_did_you_mean_snippets() {
        let content = "alpha\nfn compute(value: i32) -> i32 {\n    value + 1\n}\nomega\n";
        let error = patch_error(content, "fn compute(a: u64, b: u64) -> bool {", "x", false);
        assert_eq!(
            error,
            "Could not find a match for old_string in the file\n\nDid you mean one of these sections?\n   1| alpha\n   2| fn compute(value: i32) -> i32 {\n   3|     value + 1\n   4| }"
        );
    }

    #[test]
    fn no_match_without_similar_lines_has_no_hint() {
        let error = patch_error("aaaa\nbbbb\n", "zzzzzzzz qqqqqqq", "x", false);
        assert_eq!(error, "Could not find a match for old_string in the file");
    }

    #[test]
    fn whitespace_difference_is_visualized_in_the_hint() {
        let hint = super::find_closest_lines("\tfoo(1)\n\tbar(2)", "    foo(1)\n    bar(3)\n");
        assert!(
            hint.ends_with("\n\nWhitespace difference detected (→ = tab, · = space):\n  file has: ····foo(1)\n  you sent: →foo(1)\nUse the exact whitespace shown in 'file has'."),
            "{hint}"
        );
        assert!(
            hint.starts_with("   1|     foo(1)\n   2|     bar(3)"),
            "{hint}"
        );
    }

    #[test]
    fn only_plain_no_match_errors_get_a_hint() {
        assert_eq!(super::no_match_hint("Found 2 matches", "foo", "foo\n"), "");
        assert_eq!(
            super::no_match_hint("Could not find x", "foo", "foo\n"),
            "\n\nDid you mean one of these sections?\n   1| foo"
        );
    }

    #[test]
    fn boundary_note_names_similarity_strategies_only() {
        assert_eq!(
            super::boundary_note(&["exact", "line_trimmed"], "old_string's", ""),
            None
        );
        assert_eq!(
            super::boundary_note(
                &["block_anchor", "context_aware", "block_anchor"],
                "old_string's",
                ""
            )
            .unwrap(),
            "Non-exact match (strategy: block_anchor, context_aware). The edit span was located approximately, not matched to old_string's literal boundaries — review the diff below to confirm the change landed exactly where intended (a shifted boundary can duplicate or drop a line just outside the edited region)."
        );
        assert!(
            super::boundary_note(&["context_aware"], "the hunk's", " in a.txt")
                .unwrap()
                .starts_with("Non-exact match (strategy: context_aware) in a.txt. The edit span was located approximately, not matched to the hunk's literal")
        );
    }

    #[test]
    fn similarity_patch_reports_the_boundary_note() {
        let result = run_patch(
            "alpha one\nbeta two\ngamma three\n",
            "alpha one\nbeta 2\ngamma three",
            "alpha one\nbeta TWO\ngamma three",
            false,
        )
        .unwrap();
        assert_eq!(result["success"], true, "{result}");
        assert!(
            result["note"]
                .as_str()
                .unwrap()
                .starts_with("Non-exact match (strategy: block_anchor). The edit span"),
            "{result}"
        );
        let result = run_patch("one\ntwo\n", "two", "2", false).unwrap();
        assert!(result.get("note").is_none());
    }

    #[tokio::test]
    async fn patches_carry_the_stale_edit_warning() {
        use super::{Arc, MAX_FILE_BYTES, Value, Workspace, WorkspaceRead, invoke, json};
        use std::path::Path;
        let temporary = tempfile::tempdir().unwrap();
        let project = temporary.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let file = project.join("a.txt");
        std::fs::write(&file, "alpha\nbeta\n").unwrap();
        let workspace =
            Arc::new(Workspace::open(&project, &temporary.path().join("state")).unwrap());
        let edit =
            |old: &str, new: &str| json!({"path": "a.txt", "old_string": old, "new_string": new});
        // Never read: no warning.
        let out: Value = serde_json::from_str(
            &invoke(workspace.clone(), &edit("alpha", "gamma"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(out["success"], true);
        assert!(out.get("_warning").is_none());
        // Fresh read, then an external edit: warning, on a targeted patch.
        let WorkspaceRead::File(snapshot) =
            workspace.read(Path::new("a.txt"), MAX_FILE_BYTES).unwrap()
        else {
            panic!("file");
        };
        workspace.record_read(Path::new("a.txt"), snapshot.version().unwrap(), 0..2, 2);
        let out: Value = serde_json::from_str(
            &invoke(workspace.clone(), &edit("gamma", "delta"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(out.get("_warning").is_none());
        std::fs::write(&file, "delta\nbeta\n").unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(later)
            .unwrap();
        let out: Value = serde_json::from_str(
            &invoke(workspace.clone(), &edit("beta", "eps"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            out["_warning"]
                .as_str()
                .unwrap()
                .contains("was modified since you last read it")
        );
        // The successful patch refreshed the stamp.
        let out: Value = serde_json::from_str(
            &invoke(workspace.clone(), &edit("eps", "zeta"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(out.get("_warning").is_none());
        // V4A: external edit again, warning on the header path.
        std::fs::write(&file, "delta\nzeta\n").unwrap();
        let later = later + std::time::Duration::from_secs(5);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(later)
            .unwrap();
        let v4a = json!({"patch": "*** Begin Patch\n*** Update File: a.txt\n@@\n-zeta\n+eta\n*** End Patch"});
        let out: Value = serde_json::from_str(&invoke(workspace, &v4a).await.unwrap()).unwrap();
        assert!(
            out["_warning"]
                .as_str()
                .unwrap()
                .contains("was modified since you last read it")
        );
    }
}

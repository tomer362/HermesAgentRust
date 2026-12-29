use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use hermes_runtime::AdapterError;
use serde::Serialize;
use serde_json::{Value, json};

use crate::binary_extensions::{extension, has_binary_extension};
use crate::directory;
use crate::documents::{self, MAX_DOCUMENT_BYTES};
use crate::redact::{KeyLine, PRIVATE_KEY_MARKER, PrivateKeyBlocks, is_secret_file_path};
use crate::workspace::{Workspace, WorkspaceRead};

pub(crate) const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const UTF16_MAX_BYTES: u64 = 10 * 1024 * 1024;
const UTF16_SAMPLE_BYTES: usize = 512;
const MAX_LINES: usize = 2_000;
const MAX_LINE_CHARS: usize = 2_000;
const MAX_OUTPUT_CHARS: usize = 100_000;
const LARGE_FILE_HINT_BYTES: usize = 512_000;
pub(crate) const UNCHANGED_MESSAGE: &str = concat!(
    "File unchanged since last read. The content from ",
    "the earlier read_file result in this conversation is ",
    "still current — refer to that instead of re-reading."
);

#[derive(Default, Serialize)]
struct Page {
    #[serde(skip)]
    coverage: Option<Range<usize>>,
    #[serde(skip)]
    effective_offset: i64,
    #[serde(skip)]
    effective_limit: usize,
    #[serde(skip)]
    redacted: bool,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    total_lines: usize,
    file_size: usize,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated_lines: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
    is_binary: bool,
    is_image: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    not_found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    similar_files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated_by: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conflict_blocks: Option<usize>,
    #[serde(rename = "_hint", skip_serializing_if = "Option::is_none")]
    advisory: Option<String>,
    #[serde(rename = "_warning", skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

impl Page {
    fn add_advisories(&mut self, limit: usize) {
        let mut opens = 0;
        let mut closes = 0;
        for (_, line) in self.content.lines().filter_map(|line| line.split_once('|')) {
            opens += usize::from(line.starts_with("<<<<<<< "));
            closes += usize::from(line.starts_with(">>>>>>> "));
        }
        let conflicts = opens.min(closes);
        if conflicts > 0 {
            self.conflict_blocks = Some(conflicts);
            self.advisory = Some(format!(
                "{conflicts} unresolved git merge-conflict block(s) (<<<<<<< / ======= / >>>>>>>) in this range. Resolve them (keep one side or combine, delete the markers) before editing around them."
            ));
        } else if self.file_size > LARGE_FILE_HINT_BYTES && limit > 200 && self.truncated {
            let bytes = self.file_size;
            let thousands = (bytes / 1_000) % 1_000;
            let remainder = bytes % 1_000;
            let size = if bytes >= 1_000_000 {
                format!("{},{thousands:03},{remainder:03}", bytes / 1_000_000)
            } else {
                format!("{thousands},{remainder:03}")
            };
            self.advisory = Some(format!(
                "This file is large ({size} bytes). Consider reading only the section you need with offset and limit to keep context usage efficient."
            ));
        }
    }
}

pub fn path(arguments: &Value) -> std::io::Result<PathBuf> {
    let path = arguments
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(error) = crate::redact::project_env_refusal(path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            error,
        ));
    }
    crate::workspace::reject_nt_namespace(path, "Read")?;
    Workspace::relative_path(path)
}

fn integer_argument(arguments: &Value, name: &str, default: i64) -> i64 {
    match arguments.get(name) {
        Some(Value::Number(number)) => number.as_i64().unwrap_or(default),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(default),
        _ => default,
    }
}

pub async fn invoke(workspace: Arc<Workspace>, arguments: &Value) -> Result<String, AdapterError> {
    invoke_with_mode(workspace, arguments, false).await
}

/// `programmatic` is set for `execute_code` cell tool calls: results carry the
/// gutter-free `text` field, skip the model-facing character budget, and do
/// not consume/trigger model read-dedup state.
pub async fn invoke_with_mode(
    workspace: Arc<Workspace>,
    arguments: &Value,
    programmatic: bool,
) -> Result<String, AdapterError> {
    let raw_path = arguments["path"].as_str().unwrap_or_default().to_owned();
    let blocked_path = workspace.root_path().join(&raw_path);
    if let Some(error) = crate::redact::read_block_error(&raw_path, &blocked_path) {
        return Ok(json!({"error": error}).to_string());
    }
    let path = path(arguments)?;
    let (raw_offset, limit) = requested_range(arguments);
    Ok(tokio::task::spawn_blocking(move || {
        read_sync(
            &workspace,
            &path,
            &raw_path,
            raw_offset,
            limit,
            programmatic,
        )
    })
    .await??)
}

/// The validated `(offset, limit)` pair for a `read_file` call.
pub fn requested_range(arguments: &Value) -> (i64, usize) {
    let offset = integer_argument(arguments, "offset", 1);
    let limit =
        integer_argument(arguments, "limit", MAX_LINES as i64).clamp(1, MAX_LINES as i64) as usize;
    (offset, limit)
}

/// Render bytes from a profile skill file outside the workspace in the same bounded page shape
/// `read_file` returns (line-numbered content, truncation hints, `next_offset`).
pub fn render_profile_skill_read(bytes: &[u8], offset: i64, limit: usize) -> String {
    let page = render_with_budget(bytes, offset, limit, false, Some(MAX_OUTPUT_CHARS));
    serde_json::to_string(&page).unwrap_or_default()
}

fn read_sync(
    workspace: &Workspace,
    path: &std::path::Path,
    raw_path: &str,
    raw_offset: i64,
    limit: usize,
    programmatic: bool,
) -> std::io::Result<String> {
    if let Some(cached) = workspace.cached_not_found("read", path) {
        return Ok(cached);
    }
    if let Ok(Some(kind)) = workspace.special_file_kind(path) {
        return Ok(json!({
            "success": false,
            "note": format!(
                "'{raw_path}' is {kind}, not a regular file — reading it would block indefinitely, so no read was attempted. Use terminal utilities if you need to interact with it."
            )
        })
        .to_string());
    }
    let secret = is_secret_file_path(raw_path)
        || is_secret_file_path(&workspace.resolved_path(path).to_string_lossy());
    if documents::is_convertible_document(raw_path) {
        match workspace.read(path, MAX_DOCUMENT_BYTES as u64) {
            Ok(WorkspaceRead::File(snapshot)) => {
                let display_path = workspace.resolved_path(path).display().to_string();
                match documents::extract_document(&snapshot.bytes, &display_path, None) {
                    Ok(extracted) => {
                        return render_extracted(
                            workspace,
                            path,
                            raw_path,
                            &extracted,
                            snapshot.bytes.len(),
                            &snapshot,
                            raw_offset,
                            limit,
                            secret,
                            None,
                            programmatic,
                        );
                    }
                    Err(error)
                        if documents::is_binary_document_path(raw_path)
                            || documents::is_converter_only_document(raw_path) =>
                    {
                        let ext = extension(raw_path);
                        return Ok(json!({
                            "error": format!(
                                "Cannot read '{raw_path}' ({ext}): document extraction failed — {error}. Use terminal utilities to inspect or convert the file."
                            ),
                            "conversion": unavailable_conversion(&ext, "Offline document extraction failed; no network conversion was attempted.")
                        })
                        .to_string());
                    }
                    Err(_) => {
                        // `.ipynb` parse errors fall through to the ordinary text read.
                    }
                }
            }
            Ok(WorkspaceRead::Directory { .. }) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Fall through to the shared not-found / suggestion path.
            }
            Err(error) if error.kind() == std::io::ErrorKind::FileTooLarge => {
                if documents::is_binary_document_path(raw_path)
                    || documents::is_converter_only_document(raw_path)
                {
                    let ext = extension(raw_path);
                    return Ok(json!({
                        "error": format!(
                            "Cannot read '{raw_path}' ({ext}): document extraction failed — File is too large (limit is {} bytes). Use terminal utilities to inspect or convert the file.",
                            crate::documents::comma_number(MAX_DOCUMENT_BYTES)
                        ),
                        "conversion": unavailable_conversion(&ext, "Document exceeds the bounded extraction size limit; no conversion was attempted.")
                    })
                    .to_string());
                }
            }
            Err(_) => {}
        }
    }
    if has_binary_extension(raw_path) {
        return Ok(json!({
            "error": format!(
                "Cannot read binary file '{raw_path}' ({}). Use vision_analyze for images, or terminal to inspect binary files.",
                extension(raw_path)
            )
        })
        .to_string());
    }
    match workspace.read(path, MAX_FILE_BYTES) {
        Ok(WorkspaceRead::File(snapshot)) => read_file_snapshot(
            workspace,
            path,
            raw_path,
            snapshot,
            raw_offset,
            limit,
            secret,
            None,
            programmatic,
        ),
        Ok(WorkspaceRead::Directory { path: dir, handle }) => {
            match directory::list(
                &dir,
                &handle,
                (!programmatic).then_some(MAX_OUTPUT_CHARS),
                programmatic,
            ) {
                Ok(listing) => Ok(serde_json::to_string(&listing)?),
                Err(error) => missing_or_error(
                    workspace,
                    path,
                    raw_path,
                    error,
                    raw_offset,
                    limit,
                    secret,
                    programmatic,
                ),
            }
        }
        Err(error) => missing_or_error(
            workspace,
            path,
            raw_path,
            error,
            raw_offset,
            limit,
            secret,
            programmatic,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn read_file_snapshot(
    workspace: &Workspace,
    path: &std::path::Path,
    raw_path: &str,
    snapshot: crate::workspace::FileSnapshot,
    raw_offset: i64,
    limit: usize,
    secret: bool,
    note: Option<String>,
    programmatic: bool,
) -> std::io::Result<String> {
    let version = snapshot.version();
    let mut page = render_with_budget(
        &snapshot.bytes,
        raw_offset,
        limit,
        secret,
        (!programmatic).then_some(MAX_OUTPUT_CHARS),
    );
    if let Some(note) = note {
        page.hint = Some(match page.hint.take() {
            Some(hint) => format!("{note} {hint}"),
            None => note,
        });
    }
    if !programmatic
        && let Some(version) = &version
        && page.error.is_none()
        && !page.is_binary
        && let Some(hits) =
            workspace.repeated_read(path, page.effective_offset, page.effective_limit, version)
    {
        let result = if hits == 1 {
            json!({
                "status": "unchanged",
                "message": UNCHANGED_MESSAGE,
                "path": raw_path,
                "dedup": true,
                "content_returned": false,
            })
        } else {
            let calls = hits.saturating_add(1);
            json!({
                "error": format!("BLOCKED: You have called read_file on this exact region {calls} times and the file has NOT changed. STOP calling read_file for this path — the content from your earlier read_file result in this conversation is still current. Proceed with your task using the information you already have."),
                "path": raw_path,
                "already_read": calls,
                "guardrail_refusal": true,
            })
        };
        return Ok(result.to_string());
    }
    page.add_advisories(limit);
    if let Some(version) = &version
        && page.error.is_none()
        && !page.is_binary
    {
        if !programmatic {
            let key = format!(
                "read|{}|{}|{}",
                path.display(),
                page.effective_offset,
                page.effective_limit
            );
            let count = workspace.bump_action(&key);
            if count >= 4 {
                return Ok(json!({
                    "error": format!(
                        "BLOCKED: You have read this exact file region {count} times in a row. The content has NOT changed. You already have this information. STOP re-reading and proceed with your task."
                    ),
                    "path": raw_path,
                    "already_read": count,
                    "guardrail_refusal": true,
                })
                .to_string());
            }
            if count >= 3 {
                page.warning = Some(format!(
                    "You have read this exact file region {count} times consecutively. The content has not changed since your last read. Use the information you already have. If you are stuck in a loop, stop reading and proceed with writing or responding."
                ));
            }
        }
        if let Some(coverage) = page.coverage.clone() {
            workspace.record_read(path, version.clone(), coverage, page.total_lines);
        } else {
            workspace.record_partial_read(path, version);
        }
        if !programmatic {
            workspace.remember_read(
                path,
                page.effective_offset,
                page.effective_limit,
                version.clone(),
            );
        }
    }
    if programmatic {
        page.text = Some(strip_read_gutter(&page.content));
    }
    Ok(serde_json::to_string(&page)?)
}

#[allow(clippy::too_many_arguments)]
fn missing_or_error(
    workspace: &Workspace,
    path: &std::path::Path,
    raw_path: &str,
    error: std::io::Error,
    raw_offset: i64,
    limit: usize,
    secret: bool,
    programmatic: bool,
) -> std::io::Result<String> {
    let not_found = error.kind() == std::io::ErrorKind::NotFound;
    if not_found && let Ok(Some(variant)) = workspace.unicode_variant(path) {
        let variant_raw = variant.to_string_lossy().into_owned();
        let document = documents::is_convertible_document(&variant_raw);
        let max_bytes = if document {
            MAX_DOCUMENT_BYTES as u64
        } else {
            MAX_FILE_BYTES
        };
        if let Ok(WorkspaceRead::File(snapshot)) = workspace.read(&variant, max_bytes) {
            let secret = secret
                || is_secret_file_path(raw_path)
                || is_secret_file_path(&workspace.resolved_path(&variant).to_string_lossy());
            let note = format!(
                "Note: '{raw_path}' not found byte-for-byte; resolved to the unicode-equivalent file '{variant_raw}' (invisible encoding difference: NFC/NFD or special space/quote characters)."
            );
            if document {
                let display_path = workspace.resolved_path(&variant).display().to_string();
                match documents::extract_document(&snapshot.bytes, &display_path, None) {
                    Ok(extracted) => {
                        return render_extracted(
                            workspace,
                            &variant,
                            &variant_raw,
                            &extracted,
                            snapshot.bytes.len(),
                            &snapshot,
                            raw_offset,
                            limit,
                            secret,
                            Some(note),
                            programmatic,
                        );
                    }
                    Err(extraction)
                        if documents::is_binary_document_path(&variant_raw)
                            || documents::is_converter_only_document(&variant_raw) =>
                    {
                        let ext = extension(&variant_raw);
                        return Ok(json!({
                            "error": format!(
                                "Cannot read '{variant_raw}' ({ext}): document extraction failed — {extraction}. Use terminal utilities to inspect or convert the file."
                            ),
                            "hint": note,
                            "conversion": unavailable_conversion(&ext, "Offline document extraction failed; no network conversion was attempted.")
                        })
                        .to_string());
                    }
                    Err(_) => {}
                }
            }
            return read_file_snapshot(
                workspace,
                &variant,
                &variant_raw,
                snapshot,
                raw_offset,
                limit,
                secret,
                Some(note),
                programmatic,
            );
        }
    }
    let page = if not_found {
        let similar: Vec<String> = workspace
            .similar_files(path)
            .into_iter()
            .map(|candidate| candidate.display().to_string())
            .collect();
        Page {
            error: Some(format!("File not found: {}", path.display())),
            not_found: true,
            similar_files: (!similar.is_empty()).then_some(similar),
            ..Page::default()
        }
    } else {
        Page {
            error: Some(format!("Cannot read workspace path: {error}")),
            ..Page::default()
        }
    };
    let output = serde_json::to_string(&page)?;
    if not_found {
        workspace.record_not_found("read", path, output.clone());
    }
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
fn render_extracted(
    workspace: &Workspace,
    path: &std::path::Path,
    _raw_path: &str,
    extracted: &documents::ExtractedDocument,
    file_size: usize,
    snapshot: &crate::workspace::FileSnapshot,
    raw_offset: i64,
    limit: usize,
    secret: bool,
    note: Option<String>,
    programmatic: bool,
) -> std::io::Result<String> {
    let version = snapshot.version();
    let mut page = render_text(
        &extracted.text,
        raw_offset,
        limit,
        secret,
        (!programmatic).then_some(MAX_OUTPUT_CHARS),
    );
    page.file_size = file_size;
    if let Some(note) = note {
        page.hint = Some(match page.hint.take() {
            Some(hint) => format!("{note} {hint}"),
            None => note,
        });
    }
    let complete =
        raw_offset == 1 && !page.truncated && !page.redacted && page.truncated_lines != Some(true);
    let mut result = json!({
        "content": page.content,
        "total_lines": page.total_lines,
        "file_size": file_size,
        "truncated": page.truncated,
        "extracted_document": true,
        "conversion": extracted.metadata,
    });
    if programmatic {
        result["text"] = json!(strip_read_gutter(&page.content));
    }
    if page.truncated_lines == Some(true) {
        result["truncated_lines"] = json!(true);
    }
    if let Some(hint) = page.hint {
        result["hint"] = json!(hint);
    }
    if let Some(version) = version
        && let Ok(WorkspaceRead::File(current)) = workspace.read(path, MAX_FILE_BYTES)
        && current.version().as_ref() == Some(&version)
    {
        if complete {
            workspace.record_read(path, version, 0..page.total_lines, page.total_lines);
        } else {
            workspace.record_partial_read(path, &version);
        }
    }
    Ok(result.to_string())
}

fn unavailable_conversion(ext: &str, notice: &str) -> serde_json::Value {
    json!({
        "format": ext.trim_start_matches('.'),
        "converter": "unavailable",
        "offline": true,
        "notices": [notice],
    })
}

fn strip_read_gutter(content: &str) -> String {
    content
        .split('\n')
        .map(|line| {
            let bytes = line.as_bytes();
            let mut index = 0usize;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            if index > 0 && bytes.get(index) == Some(&b'|') {
                &line[index + 1..]
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
fn render(bytes: &[u8], offset: i64, limit: usize) -> Page {
    render_with(bytes, offset, limit, false)
}

#[cfg(test)]
fn render_with(bytes: &[u8], offset: i64, limit: usize, secret_file: bool) -> Page {
    render_with_budget(bytes, offset, limit, secret_file, Some(MAX_OUTPUT_CHARS))
}

fn render_with_budget(
    bytes: &[u8],
    offset: i64,
    limit: usize,
    secret_file: bool,
    budget: Option<usize>,
) -> Page {
    if bytes.is_empty() {
        let mut page = Page {
            file_size: 0,
            ..Page::default()
        };
        page.hint = Some("File is empty (0 bytes).".into());
        page.coverage = Some(0..0);
        page.effective_offset = 1;
        page.effective_limit = limit;
        return page;
    }
    if let Some((text, encoding)) = decode_utf16(bytes) {
        let mut page = render_text(&text, offset, limit, secret_file, budget);
        page.file_size = bytes.len();
        let note = format!(
            "Transcoded from {encoding} to UTF-8 for display. Text edits via patch/write_file would re-encode as UTF-8."
        );
        page.hint = Some(match page.hint.take() {
            Some(hint) => format!("{note} {hint}"),
            None => note,
        });
        return page;
    }
    if std::str::from_utf8(bytes).is_err() || bytes.contains(&0) {
        return binary(
            Page {
                file_size: bytes.len(),
                ..Page::default()
            },
            bytes,
        );
    }
    let text = std::str::from_utf8(bytes).unwrap_or_default();
    render_text(text, offset, limit, secret_file, budget)
}

fn decode_utf16(bytes: &[u8]) -> Option<(String, &'static str)> {
    if bytes.len() as u64 > UTF16_MAX_BYTES || bytes.len() < 2 {
        return None;
    }
    let sample_len = bytes.len().min(UTF16_SAMPLE_BYTES);
    let sample = &bytes[..sample_len];
    let (little, encoding) = if sample.starts_with(&[0xff, 0xfe]) {
        (true, "UTF-16-LE")
    } else if sample.starts_with(&[0xfe, 0xff]) {
        (false, "UTF-16-BE")
    } else {
        let odd = (1..sample.len())
            .step_by(2)
            .filter(|index| sample[*index] == 0)
            .count();
        let even = (0..sample.len())
            .step_by(2)
            .filter(|index| sample[*index] == 0)
            .count();
        if even == 0 && odd >= 2 {
            (true, "UTF-16-LE")
        } else if odd == 0 && even >= 2 {
            (false, "UTF-16-BE")
        } else {
            return None;
        }
    };
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for index in (0..bytes.len()).step_by(2) {
        let pair = [bytes[index], bytes[index + 1]];
        units.push(if little {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        });
    }
    let mut text: String = char::decode_utf16(units)
        .map(|character| character.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    if let Some(stripped) = text.strip_prefix('\u{feff}') {
        text = stripped.to_owned();
    }
    text = text.replace("\r\n", "\n");
    Some((text, encoding))
}

fn render_text(
    text: &str,
    offset: i64,
    limit: usize,
    secret_file: bool,
    budget: Option<usize>,
) -> Page {
    let mut page = Page {
        file_size: text.len(),
        ..Page::default()
    };
    let lines = text.split_terminator('\n');
    page.total_lines = lines.clone().count();
    let mut limit = limit;
    let start = if offset < 0 {
        let tail = usize::try_from(offset.unsigned_abs()).unwrap_or(usize::MAX);
        limit = limit.min(tail);
        page.total_lines.saturating_sub(tail)
    } else {
        usize::try_from(offset.saturating_sub(1).max(0)).unwrap_or(usize::MAX)
    };
    page.effective_offset = usize_to_i64(start.saturating_add(1));
    page.effective_limit = limit;
    if start >= page.total_lines {
        let lines = page.total_lines;
        let offset = offset.max(1);
        page.hint = Some(format!(
            "Note: offset {offset} is beyond the end of the file ({lines} lines total). Retry with offset <= {lines}."
        ));
        return page;
    }

    let mut chars = 0;
    let mut keys = PrivateKeyBlocks::default();
    page.coverage = Some(start..start);
    for (index, mut line) in lines.enumerate().take(start + limit) {
        let classification = keys.observe(line);
        if index < start {
            continue;
        }
        match classification {
            KeyLine::Ordinary => {}
            KeyLine::Beginning | KeyLine::Covered => {
                page.coverage = None;
                if matches!(classification, KeyLine::Covered) && index != start {
                    continue;
                }
                line = PRIVATE_KEY_MARKER;
            }
        }
        if index == 0 {
            line = line.strip_prefix('\u{feff}').unwrap_or(line);
        }
        let redacted = crate::redact::redact_file_text(line, secret_file);
        if redacted != line {
            page.coverage = None;
            page.redacted = true;
        }
        let line = redacted.as_str();
        let gutter = format!("{}|", index + 1);
        let (text, suffix) = match line.char_indices().nth(MAX_LINE_CHARS) {
            Some((cut, _)) => {
                page.coverage = None;
                page.redacted = true;
                page.truncated_lines = Some(true);
                (&line[..cut], "... [truncated]")
            }
            None => (line, ""),
        };
        let separator = usize::from(!page.content.is_empty());
        chars += gutter.len() + text.chars().count() + suffix.len() + separator;
        if let Some(max_chars) = budget
            && chars > max_chars
        {
            page.truncated = true;
            page.truncated_by = Some("bytes");
            page.next_offset = Some(index + 1);
            page.hint = Some(format!(
                "Output truncated at the {}-char read budget after {} line(s) (showing lines {}-{index} of {}). Use offset={} to continue.",
                crate::documents::comma_number(max_chars),
                index - start,
                start + 1,
                page.total_lines,
                index + 1,
            ));
            return page;
        }
        if separator != 0 {
            page.content.push('\n');
        }
        page.content.push_str(&gutter);
        page.content.push_str(text);
        page.content.push_str(suffix);
        if let Some(coverage) = page.coverage.as_mut() {
            coverage.end = index + 1;
        }
    }
    let end = start + limit;
    page.truncated = end < page.total_lines;
    if page.truncated {
        page.hint = Some(format!(
            "Use offset={} to continue reading (showing {}-{end} of {} lines)",
            end + 1,
            start + 1,
            page.total_lines
        ));
    }
    page
}

fn usize_to_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn identify_binary_bytes(sample: &[u8]) -> &'static str {
    const SIGNATURES: &[(&[u8], &str)] = &[
        (b"\x89PNG\r\n\x1a\n", "PNG image data"),
        (b"\xff\xd8\xff", "JPEG image data"),
        (b"GIF87a", "GIF image data"),
        (b"GIF89a", "GIF image data"),
        (b"RIFF", "RIFF container (WAV/AVI/WebP family)"),
        (b"%PDF-", "PDF document"),
        (b"PK\x03\x04", "ZIP archive (also docx/xlsx/jar/apk)"),
        (b"PK\x05\x06", "ZIP archive (empty)"),
        (b"\x1f\x8b", "gzip compressed data"),
        (b"BZh", "bzip2 compressed data"),
        (b"\xfd7zXZ\x00", "xz compressed data"),
        (b"7z\xbc\xaf\x27\x1c", "7-Zip archive"),
        (b"\x7fELF", "ELF executable"),
        (b"MZ", "Windows PE executable"),
        (b"\xcf\xfa\xed\xfe", "Mach-O executable (64-bit)"),
        (b"\xca\xfe\xba\xbe", "Mach-O universal binary / Java class"),
        (b"SQLite format 3\0", "SQLite database"),
        (b"OggS", "Ogg container"),
        (b"fLaC", "FLAC audio"),
        (b"ID3", "MP3 audio (ID3 tag)"),
        (b"BM", "BMP image data"),
        (b"II*\x00", "TIFF image data (little-endian)"),
        (b"MM\x00*", "TIFF image data (big-endian)"),
    ];
    for (prefix, name) in SIGNATURES {
        if sample.starts_with(prefix) {
            return name;
        }
    }
    if sample.starts_with(b"\x00\x00\x00") && sample.get(4..8) == Some(b"ftyp") {
        return "ISO media container (MP4/MOV family)";
    }
    "unknown binary"
}

fn describe_binary_file(sample: &[u8], file_size: usize) -> String {
    let kind = identify_binary_bytes(sample);
    let size = if file_size >= 1024 * 1024 {
        format!("{:.1} MB", file_size as f64 / (1024.0 * 1024.0))
    } else if file_size >= 1024 {
        format!("{:.1} KB", file_size as f64 / 1024.0)
    } else {
        format!("{file_size} bytes")
    };
    format!("Binary file ({kind}, {size}) — cannot display as text.")
}

fn binary(mut page: Page, bytes: &[u8]) -> Page {
    page.is_binary = true;
    let sample = &bytes[..bytes.len().min(1000)];
    page.error = Some(describe_binary_file(sample, bytes.len()));
    page
}

/// The tool's model-facing schema.
pub fn definition() -> serde_json::Value {
    serde_json::json!({
        "name": "read_file",
        "description": "Read a text file with line numbers and pagination, or list a directory. Use this instead of cat/head/tail/ls in terminal. Output format: 'LINE_NUM|CONTENT'. Reads exceeding ~100K characters are truncated on a line boundary and return a next_offset; continue with offset to read the rest. Documents auto-extract offline to readable text: .ipynb, Office (.docx/.docm/.xlsx/.xlsm/.pptx/.pptm/.ppsx/.ppsm and legacy .doc/.xls/.ppt/.pps/.pot), PDF (text layer with layout/table reconstruction and image placeholders), OpenDocument (.odt/.ods/.odp), RTF, EPUB, SQLite (.db/.sqlite/.sqlite3: schema, row counts, first rows). Extraction results include a conversion metadata object with format, converter, offline flag, bounds, and notices. Cannot read images/binary — use vision_analyze for images.",
        "parameters": {
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File to read, or a directory to list with each entry's type and size"},
                "offset": {"type": "integer", "description": "Line to start at (1-indexed); negative reads from the last N lines", "default": 1},
                "limit": {"type": "integer", "description": "Maximum number of lines to read", "default": 2000, "maximum": 2000}
            },
            "required": ["path"]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::render;

    #[test]
    fn protects_private_key_fragments_across_read_pages() {
        let file = b"before\n-----BEGIN OPENSSH PRIVATE KEY-----\nsynthetic-private-key\n-----END OPENSSH PRIVATE KEY-----\nafter\n";
        assert_eq!(
            render(file, 1, 10).content,
            "1|before\n2|[REDACTED PRIVATE KEY]\n5|after"
        );
        assert_eq!(
            render(file, 3, 3).content,
            "3|[REDACTED PRIVATE KEY]\n5|after"
        );
        assert_eq!(render(file, 3, 1).content, "3|[REDACTED PRIVATE KEY]");
        assert_eq!(
            render(b"-----BEGIN PRIVATE KEY-----\nsynthetic-partial\n", 1, 10).content,
            "1|[REDACTED PRIVATE KEY]"
        );
    }
}

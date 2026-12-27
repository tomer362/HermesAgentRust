use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::{Regex, RegexBuilder};
use serde::Serialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Entry, check_cancelled, result_page, walk};
use crate::read_file::MAX_FILE_BYTES;
use crate::redact::{KeyLine, PrivateKeyBlocks};
use crate::workspace::{Workspace, read_regular};

#[derive(Clone, Copy)]
enum ContentMode {
    Lines,
    FilesOnly,
    Count,
}

#[derive(Clone, Copy, Default)]
struct DocumentStats {
    searched: usize,
    skipped: usize,
}

pub(super) struct ContentQuery {
    pattern: String,
    regex: Regex,
    file_glob: Option<GlobSet>,
    mode: ContentMode,
    context: usize,
    multiline: bool,
}

fn pattern_has_regex_newline(pattern: &str) -> bool {
    if pattern.contains('\n') {
        return true;
    }
    let bytes = pattern.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            let start = index;
            while index < bytes.len() && bytes[index] == b'\\' {
                index += 1;
            }
            if index < bytes.len() && bytes[index] == b'n' && (index - start) % 2 == 1 {
                return true;
            }
            continue;
        }
        index += 1;
    }
    false
}

impl ContentQuery {
    pub(super) fn parse(arguments: &Value, pattern: &str) -> Result<Self, &'static str> {
        if pattern.is_empty() {
            return Err("Content search requires a nonempty pattern.");
        }
        let multiline = pattern_has_regex_newline(pattern);
        let mode = match arguments.get("output_mode").and_then(Value::as_str) {
            Some("files_only") => ContentMode::FilesOnly,
            Some("count") => ContentMode::Count,
            Some("content") | None => ContentMode::Lines,
            _ => return Err("Unknown content search output mode."),
        };
        let context = arguments
            .get("context")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .clamp(0, 1000) as usize;
        let regex = RegexBuilder::new(pattern)
            .size_limit(10 * 1024 * 1024)
            .build()
            .map_err(|_| "Invalid content regex.")?;
        let file_glob_raw = arguments
            .get("file_glob")
            .and_then(Value::as_str)
            .filter(|glob| !glob.is_empty())
            .map(str::to_owned);
        let file_glob = file_glob_raw
            .as_deref()
            .map(|glob| {
                let glob = GlobBuilder::new(glob)
                    .backslash_escape(true)
                    .literal_separator(true)
                    .build()?;
                GlobSetBuilder::new().add(glob).build()
            })
            .transpose()
            .map_err(|_| "Invalid content file glob.")?;
        Ok(Self {
            pattern: pattern.to_owned(),
            regex,
            file_glob,
            mode,
            context,
            multiline,
        })
    }

    pub(super) fn search(
        &self,
        workspace: &Workspace,
        root: &Path,
        offset: u64,
        limit: u64,
        cancel: &CancellationToken,
        programmatic: bool,
    ) -> io::Result<Value> {
        let last = offset + limit;
        let mut matched_files = 0;
        let mut matched_lines = 0;
        let mut files = Vec::new();
        let mut counts = BTreeMap::new();
        let mut rows = Vec::new();
        let mut stats = DocumentStats::default();
        let skipped_files = self.walk_text(workspace, root, cancel, &mut stats, |path, text| {
            if matches!(self.mode, ContentMode::Lines) {
                if self.multiline {
                    let blocked = private_key_lines(text);
                    let matches = self.multiline_matches(text, path, &blocked, cancel)?;
                    let observation_limit = last + if self.context == 0 { 1 } else { 201 };
                    for (line, contents) in matches {
                        matched_lines += 1;
                        if matched_lines > offset && matched_lines <= last {
                            rows.push(MatchRow {
                                path: path.to_owned(),
                                line,
                                content: contents.chars().take(500).collect(),
                            });
                        }
                        if matched_lines >= observation_limit {
                            return Ok(false);
                        }
                    }
                    return Ok(true);
                }
                let observation_limit = last + if self.context == 0 { 1 } else { 201 };
                return self.visit_rows(text, cancel, |line, contents| {
                    matched_lines += 1;
                    if matched_lines > offset && matched_lines <= last {
                        let safe = crate::redact::redact_file_text(
                            contents,
                            crate::redact::is_secret_file_path(&path.to_string_lossy()),
                        );
                        rows.push(MatchRow {
                            path: path.to_owned(),
                            line,
                            content: safe.chars().take(500).collect(),
                        });
                    }
                    matched_lines < observation_limit
                });
            }
            let mut count = 0;
            if self.multiline {
                let blocked = private_key_lines(text);
                for found in self.regex.find_iter(text) {
                    check_cancelled(cancel)?;
                    let line = text[..found.start()].matches('\n').count();
                    if !blocked.get(line).copied().unwrap_or(false) {
                        count += 1;
                    }
                }
            } else {
                let mut keys = PrivateKeyBlocks::default();
                for line in text.lines() {
                    check_cancelled(cancel)?;
                    if matches!(keys.observe(line), KeyLine::Ordinary) && self.regex.is_match(line)
                    {
                        count += 1;
                    }
                }
            }
            if count == 0 {
                return Ok(true);
            }
            if matches!(self.mode, ContentMode::FilesOnly) {
                count = 1;
            }

            matched_files += 1;
            if matched_files > last {
                return Ok(false);
            }
            matched_lines += count;
            if matched_files > offset {
                if matches!(self.mode, ContentMode::Count) {
                    counts.insert(path.to_owned(), count);
                } else {
                    files.push(path.to_owned());
                }
            }
            Ok(true)
        })?;
        let total = match self.mode {
            ContentMode::FilesOnly => matched_files,
            ContentMode::Count | ContentMode::Lines => matched_lines,
        };
        let rows_seen = if matches!(self.mode, ContentMode::Lines) {
            matched_lines
        } else {
            matched_files
        };
        let mut result = result_page(total, rows_seen > last, last);
        let visible_paths: std::collections::BTreeSet<PathBuf> = match self.mode {
            ContentMode::Lines => rows.iter().map(|row| row.path.clone()).collect(),
            ContentMode::Count => counts.keys().cloned().collect(),
            ContentMode::FilesOnly => files.iter().cloned().collect(),
        };
        render_rows(&mut result, rows, programmatic);
        if !files.is_empty() {
            result["files"] = json!(files);
        }
        if matches!(self.mode, ContentMode::Count) {
            let sorted: std::collections::BTreeMap<_, _> = counts
                .iter()
                .map(|(path, count)| (path.clone(), *count))
                .collect();
            let mut ordered: Vec<(PathBuf, u64)> = sorted.into_iter().collect();
            ordered.sort_by(|(left_path, left), (right_path, right)| {
                right.cmp(left).then_with(|| left_path.cmp(right_path))
            });
            if programmatic || !ordered.is_empty() || offset == 0 && !skipped_files {
                let ordered: serde_json::Map<String, Value> = ordered
                    .into_iter()
                    .map(|(path, count)| (path.to_string_lossy().into_owned(), json!(count)))
                    .collect();
                result["counts"] = Value::Object(ordered);
            }
        }
        let mut warnings = Vec::new();
        if self.multiline {
            warnings.push(
                "Pattern contains \\n — multiline mode (-U) was enabled automatically so the regex can match across line boundaries."
                    .to_owned(),
            );
        }
        if skipped_files {
            warnings.push("Some files were too large or unavailable in this workspace.".to_owned());
        }
        if stats.searched > 0 {
            result["documents_searched"] = json!(stats.searched);
        }
        if stats.skipped > 0 {
            result["documents_skipped"] = json!(stats.skipped);
            warnings.push(format!(
                "{} recognized document(s) could not be extracted offline and were skipped (encrypted, malformed, or converter-only); no network conversion was attempted.",
                stats.skipped
            ));
        }
        if !warnings.is_empty() {
            result["warning"] = json!(warnings.join(" "));
        }
        if total == 0
            && !skipped_files
            && offset == 0
            && result.get("warning").is_none()
            && let Some(hint) = self.zero_match_hint(workspace, root, cancel)
        {
            result["warning"] = json!(hint);
        }
        if offset == 0
            && !programmatic
            && result.get("truncated").is_none()
            && result.get("warning").is_none()
        {
            self.add_complete_note(workspace, root, &mut result, visible_paths, cancel);
        }
        Ok(result)
    }

    fn multiline_matches(
        &self,
        text: &str,
        path: &Path,
        blocked: &[bool],
        cancel: &CancellationToken,
    ) -> io::Result<Vec<(usize, String)>> {
        let mut out = Vec::new();
        let lines: Vec<&str> = text.lines().collect();
        for found in self.regex.find_iter(text) {
            check_cancelled(cancel)?;
            let start_line = text[..found.start()].matches('\n').count();
            if blocked.get(start_line).copied().unwrap_or(false) {
                continue;
            }
            let contents = lines.get(start_line).copied().unwrap_or("");
            let safe = crate::redact::redact_file_text(
                contents,
                crate::redact::is_secret_file_path(&path.to_string_lossy()),
            );
            out.push((start_line + 1, safe));
        }
        Ok(out)
    }

    fn zero_match_hint(
        &self,
        workspace: &Workspace,
        root: &Path,
        cancel: &CancellationToken,
    ) -> Option<String> {
        let case = RegexBuilder::new(&self.pattern)
            .case_insensitive(true)
            .size_limit(10 * 1024 * 1024)
            .build()
            .ok();
        if let Some(regex) = case {
            let (total, files) = self.probe(workspace, root, &regex, false, cancel);
            if total > 0 {
                let (paths, more) = display_probe_paths(&files);
                return Some(format!(
                    "0 exact matches, but {total} case-insensitive match(es) in {} file(s): {paths}{more} — the pattern's casing may be wrong.",
                    files.len()
                ));
            }
        }
        let (total, files) = self.probe(workspace, root, &self.regex, true, cancel);
        if total > 0 {
            let (paths, more) = display_probe_paths(&files);
            return Some(format!(
                "0 matches in visible files, but {total} match(es) in {} hidden or gitignored file(s): {paths}{more} — these are excluded by default.",
                files.len()
            ));
        }
        if self.pattern.chars().any(|character| {
            matches!(
                character,
                '.' | '[' | ']' | '(' | ')' | '{' | '}' | '?' | '*' | '+' | '^' | '$' | '\\' | '|'
            )
        }) && let Ok(literal) = RegexBuilder::new(&regex::escape(&self.pattern))
            .size_limit(10 * 1024 * 1024)
            .build()
        {
            let (total, files) = self.probe(workspace, root, &literal, false, cancel);
            if total > 0 {
                let (paths, more) = display_probe_paths(&files);
                return Some(format!(
                    "0 regex matches, but {total} literal match(es) in {} file(s): {paths}{more} — the pattern contains regex metacharacters that likely need escaping (or pass a simpler substring).",
                    files.len()
                ));
            }
        }
        None
    }

    fn probe(
        &self,
        workspace: &Workspace,
        root: &Path,
        regex: &Regex,
        hidden: bool,
        cancel: &CancellationToken,
    ) -> (usize, Vec<PathBuf>) {
        let mut total = 0usize;
        let mut files = Vec::new();
        let mut stats = DocumentStats::default();
        let _ = self.walk_text_including_hidden(
            workspace,
            root,
            hidden,
            cancel,
            &mut stats,
            |path, text| {
                let count = regex.find_iter(text).count();
                if count > 0 {
                    total += count;
                    files.push(path.to_owned());
                }
                Ok(true)
            },
        );
        (total, files)
    }

    fn add_complete_note(
        &self,
        workspace: &Workspace,
        root: &Path,
        result: &mut Value,
        visible: std::collections::BTreeSet<PathBuf>,
        cancel: &CancellationToken,
    ) {
        let shown = match self.mode {
            ContentMode::Count => format!("{} matching lines in ", result["total_count"]),
            ContentMode::Lines => format!("{} result rows in ", result["total_count"]),
            ContentMode::FilesOnly => String::new(),
        };
        let display_root = if root.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            root.display().to_string()
        };
        let mut note = format!(
            "Complete: {shown}{} files in the requested search scope under {display_root}",
            visible.len()
        );
        let mut everywhere: BTreeMap<PathBuf, usize> = BTreeMap::new();
        let mut stats = DocumentStats::default();
        let _ = self.walk_text_including_hidden(
            workspace,
            root,
            true,
            cancel,
            &mut stats,
            |path, text| {
                let count = self.regex.find_iter(text).count();
                if count > 0 {
                    everywhere.insert(path.to_owned(), count);
                }
                Ok(true)
            },
        );
        let skipped: Vec<PathBuf> = everywhere
            .keys()
            .filter(|path| !visible.contains(*path))
            .cloned()
            .collect();
        if skipped.is_empty() {
            note.push_str(" (hidden and gitignored files checked too, except dependency/build trees such as .git, node_modules, .venv, build, dist, vendor): none match among the additional files checked.");
        } else {
            let names: Vec<String> = skipped
                .iter()
                .take(5)
                .map(|path| path.display().to_string())
                .collect();
            let more = if skipped.len() > 5 { " (+more)" } else { "" };
            note.push_str(&format!(
                " (hidden and gitignored files checked too, except dependency/build trees such as .git, node_modules, .venv, build, dist, vendor): {} more file(s) match there, not shown: {}{more}",
                skipped.len(),
                names.join(", ")
            ));
        }
        result["complete"] = json!(note);
    }

    fn walk_text_including_hidden(
        &self,
        workspace: &Workspace,
        root: &Path,
        include_hidden: bool,
        cancel: &CancellationToken,
        stats: &mut DocumentStats,
        mut visit: impl FnMut(&Path, &str) -> io::Result<bool>,
    ) -> io::Result<()> {
        use cap_fs_ext::DirExt;
        if include_hidden {
            let display = if root.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                root.to_path_buf()
            };
            match workspace.search_root(root)? {
                crate::workspace::SearchRoot::File { parent, name } => {
                    if self.accepts_hidden(&name.to_string_lossy(), &display) {
                        self.visit_file(&parent, &name, &display, cancel, stats, &mut visit)?;
                    }
                }
                crate::workspace::SearchRoot::Directory(directory) => {
                    let mut frames = vec![(directory, display)];
                    while let Some((handle, path)) = frames.pop() {
                        check_cancelled(cancel)?;
                        let entries = handle.entries()?;
                        for entry in entries {
                            let entry = entry?;
                            let name = entry.file_name();
                            if !crate::workspace::permitted_component(&name) {
                                continue;
                            }
                            let name_text = name.to_string_lossy();
                            if matches!(
                                name_text.as_ref(),
                                ".git" | "node_modules" | ".venv" | "build" | "dist" | "vendor"
                            ) {
                                continue;
                            }
                            let entry_type = match entry.file_type() {
                                Ok(entry_type) => entry_type,
                                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                                Err(error) => return Err(error),
                            };
                            let child_path = path.join(&name);
                            if entry_type.is_dir() {
                                if let Ok(child) = handle.open_dir_nofollow(&name) {
                                    frames.push((child, child_path));
                                }
                            } else if entry_type.is_file()
                                && self.accepts_hidden(&name_text, &child_path)
                            {
                                self.visit_file(
                                    &handle,
                                    &name,
                                    &child_path,
                                    cancel,
                                    stats,
                                    &mut visit,
                                )?;
                            }
                        }
                    }
                }
            }
            return Ok(());
        }
        // Visible-only probe walks the normal search space (hidden entries skipped).
        let mut skipped = false;
        super::walk(workspace, root, cancel, |entry| {
            if entry.is_directory || !self.accepts(&entry) {
                return Ok(true);
            }
            let mut local_skipped = false;
            if let Some(text) = read_searchable_text(
                entry.parent,
                entry.name,
                entry.path,
                &mut local_skipped,
                stats,
            )? {
                visit(entry.path, &text)?;
            }
            skipped |= local_skipped;
            Ok(true)
        })?;
        let _ = skipped;
        Ok(())
    }

    fn visit_file(
        &self,
        parent: &cap_std::fs::Dir,
        name: &std::ffi::OsStr,
        path: &Path,
        cancel: &CancellationToken,
        stats: &mut DocumentStats,
        visit: &mut impl FnMut(&Path, &str) -> io::Result<bool>,
    ) -> io::Result<()> {
        check_cancelled(cancel)?;
        let mut skipped = false;
        if let Some(text) = read_searchable_text(parent, name, path, &mut skipped, stats)? {
            visit(path, &text)?;
        }
        Ok(())
    }

    fn accepts_hidden(&self, name: &str, path: &Path) -> bool {
        if let Some(glob) = &self.file_glob {
            return glob.is_match(name) || glob.is_match(path);
        }
        true
    }

    fn visit_rows(
        &self,
        text: &str,
        cancel: &CancellationToken,
        mut show: impl FnMut(usize, &str) -> bool,
    ) -> io::Result<bool> {
        let mut pending: VecDeque<(usize, &str)> = VecDeque::new();
        let mut show_through = 0;
        let mut keys = PrivateKeyBlocks::default();
        for (index, contents) in text.lines().enumerate() {
            check_cancelled(cancel)?;
            let line = index + 1;
            if !matches!(keys.observe(contents), KeyLine::Ordinary) {
                continue;
            }
            while pending
                .front()
                .is_some_and(|(previous, _)| line - previous > self.context)
            {
                pending.pop_front();
            }
            if self.regex.is_match(contents) {
                for (previous, context) in pending.drain(..) {
                    if !show(previous, context) {
                        return Ok(false);
                    }
                }
                show_through = line.saturating_add(self.context);
            }
            if line <= show_through {
                if !show(line, contents) {
                    return Ok(false);
                }
            } else if self.context > 0 {
                pending.push_back((line, contents));
            }
        }
        Ok(true)
    }

    fn walk_text(
        &self,
        workspace: &Workspace,
        root: &Path,
        cancel: &CancellationToken,
        stats: &mut DocumentStats,
        mut visit: impl FnMut(&Path, &str) -> io::Result<bool>,
    ) -> io::Result<bool> {
        let mut skipped_files = false;
        walk(workspace, root, cancel, |entry| {
            if entry.is_directory || !self.accepts(&entry) {
                return Ok(true);
            }
            if let Some(text) = read_searchable_text(
                entry.parent,
                entry.name,
                entry.path,
                &mut skipped_files,
                stats,
            )? {
                visit(entry.path, &text)?;
            }
            Ok(true)
        })?;
        Ok(skipped_files)
    }

    fn accepts(&self, entry: &Entry<'_>) -> bool {
        if entry.explicit {
            return true;
        }
        if let Some(glob) = &self.file_glob {
            return glob.is_match(entry.name) || glob.is_match(entry.path);
        }
        !entry.name.to_string_lossy().starts_with('.')
    }
}

/// Plain UTF-8 files are searched directly; recognized documents are
/// extracted through the same bounded offline converters as `read_file`.
fn read_searchable_text(
    parent: &cap_std::fs::Dir,
    name: &std::ffi::OsStr,
    path: &Path,
    skipped: &mut bool,
    stats: &mut DocumentStats,
) -> io::Result<Option<String>> {
    let path_text = path.to_string_lossy();
    let is_document = crate::documents::is_convertible_document(&path_text);
    let limit = if is_document {
        crate::documents::MAX_DOCUMENT_BYTES as u64
    } else {
        MAX_FILE_BYTES
    };
    let bytes = match read_regular(parent, name, limit) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::FileTooLarge
            ) =>
        {
            *skipped = true;
            if is_document && error.kind() == io::ErrorKind::FileTooLarge {
                stats.skipped += 1;
            }
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if is_document {
        return match crate::documents::extract_document_bytes(&bytes, &path_text) {
            Ok(text) => {
                stats.searched += 1;
                Ok(Some(text))
            }
            Err(_) => {
                stats.skipped += 1;
                Ok(None)
            }
        };
    }
    if bytes.contains(&0) {
        return Ok(None);
    }
    Ok(std::str::from_utf8(&bytes).ok().map(str::to_owned))
}

fn private_key_lines(text: &str) -> Vec<bool> {
    let mut blocks = PrivateKeyBlocks::default();
    text.lines()
        .map(|line| !matches!(blocks.observe(line), KeyLine::Ordinary))
        .collect()
}

fn display_probe_paths(paths: &[PathBuf]) -> (String, String) {
    let shown: Vec<String> = paths
        .iter()
        .take(5)
        .map(|path| path.display().to_string())
        .collect();
    let more = if paths.len() > 5 {
        format!(" (+{} more)", paths.len() - 5)
    } else {
        String::new()
    };
    (shown.join(", "), more)
}

#[derive(Serialize)]
struct MatchRow {
    path: PathBuf,
    line: usize,
    content: String,
}

fn render_rows(result: &mut Value, matches: Vec<MatchRow>, programmatic: bool) {
    if matches.is_empty() {
        if programmatic {
            result["matches"] = json!([]);
        }
        return;
    }
    let dense = matches.len() >= 5
        && !matches
            .iter()
            .any(|row| row.path.to_string_lossy().contains(['\n', '\r']));
    if dense {
        use std::fmt::Write as _;

        let mut text = String::new();
        let mut previous = None::<&Path>;
        for row in &matches {
            if previous != Some(row.path.as_path()) {
                writeln!(text, "{}", row.path.display()).expect("write to a string");
                previous = Some(&row.path);
            }
            writeln!(text, "  {}: {}", row.line, row.content.trim_end())
                .expect("write to a string");
        }
        text.pop();
        result["matches_format"] = json!(
            "path-grouped: each file path on its own line, followed by indented '<line>: <content>' rows for matches in that file"
        );
        result["matches_text"] = json!(text);
    }
    if !dense || programmatic {
        result["matches"] = json!(matches);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_pages_matching_lines_with_shared_workspace_redaction() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        for (name, contents) in [
            (
                "match.txt",
                "two tokens: example example\nEXAMPLE ghp_Ab1cAb1cAb1cAb1cAb1c\nother\n",
            ),
            ("ignored.md", "example"),
            (".env", "example"),
        ] {
            std::fs::write(project.join(name), contents).unwrap();
        }
        let workspace = Workspace::open(&project, &root.path().join("state")).unwrap();
        let query = ContentQuery::parse(
            &json!({"output_mode": "count", "file_glob": "*.txt"}),
            "(?i)example",
        )
        .unwrap();
        let result = query
            .search(
                &workspace,
                Path::new(""),
                0,
                20,
                &CancellationToken::new(),
                false,
            )
            .unwrap();
        assert_eq!(result["total_count"], 2);
        assert_eq!(result["counts"].as_object().unwrap().len(), 1);
        let file = Path::new(".").join("match.txt");
        assert_eq!(result["counts"][file.to_str().unwrap()], 2);
        assert!(result.get("matches").is_none());

        let query = ContentQuery::parse(&json!({"file_glob": "*.txt"}), "(?i)example").unwrap();
        let cancellation = CancellationToken::new();
        let first = query
            .search(&workspace, Path::new(""), 0, 1, &cancellation, false)
            .unwrap();
        assert_eq!(first["truncated"], true);
        assert_eq!(first["total_count"], 2);
        assert_eq!(first["matches"][0]["line"], 1);
        let second = query
            .search(&workspace, Path::new(""), 1, 1, &cancellation, false)
            .unwrap();
        assert_eq!(second["matches"][0]["line"], 2);
        assert_eq!(second["matches"][0]["content"], "EXAMPLE «redacted:ghp_…»");

        let context =
            ContentQuery::parse(&json!({"file_glob": "*.txt", "context": 1}), "(?i)example")
                .unwrap();
        let page = context
            .search(&workspace, Path::new(""), 1, 1, &cancellation, false)
            .unwrap();
        assert_eq!(page["total_count"], 3);
        assert_eq!(page["matches"][0]["line"], 2);
        assert_eq!(page["matches"][0]["content"], "EXAMPLE «redacted:ghp_…»");
    }

    #[test]
    fn excludes_private_key_lines_from_search_modes() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(
            project.join("mixed.txt"),
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\nneedle in a private key\n-----END PGP PRIVATE KEY BLOCK-----\nneedle in ordinary text\n",
        ).unwrap();
        let workspace = Workspace::open(&project, &root.path().join("state")).unwrap();
        let cancellation = CancellationToken::new();
        let search = |mode| {
            ContentQuery::parse(&json!({"output_mode":mode}), "needle")
                .unwrap()
                .search(&workspace, Path::new(""), 0, 20, &cancellation, false)
                .unwrap()
        };
        assert_eq!(search("content")["matches"][0]["line"], 4);
        assert_eq!(search("content")["total_count"], 1);
        assert_eq!(search("count")["total_count"], 1);
    }
}

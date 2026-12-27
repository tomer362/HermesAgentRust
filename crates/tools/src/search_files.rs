mod content;

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cap_fs_ext::DirExt;
use cap_std::fs::{Dir, ReadDir};
use content::ContentQuery;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use hermes_runtime::AdapterError;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::workspace::{SearchRoot, Workspace, permitted_component};

const MAX_PAGE: u64 = 1_000;

pub fn path(arguments: &Value) -> io::Result<PathBuf> {
    let raw = match arguments.get("path") {
        None | Some(Value::Null) => ".",
        Some(Value::String(raw)) if raw.trim().is_empty() => ".",
        Some(Value::String(raw)) => raw,
        _ => return Err(io::Error::other("expected one workspace search path")),
    };
    crate::workspace::reject_nt_namespace(raw, "Search")?;
    Workspace::relative_path(raw)
}

pub async fn invoke(workspace: Arc<Workspace>, arguments: &Value) -> Result<String, AdapterError> {
    invoke_with_mode(workspace, arguments, false).await
}

/// `programmatic` is set for `execute_code` cell tool calls: content
/// searches always include ready-to-use match dicts (even empty), files
/// searches always include `files`, and loop guards/completeness notes are
/// model-facing only.
pub async fn invoke_with_mode(
    workspace: Arc<Workspace>,
    arguments: &Value,
    programmatic: bool,
) -> Result<String, AdapterError> {
    let order = arguments
        .get("order")
        .and_then(Value::as_str)
        .unwrap_or("discovery")
        .to_owned();
    if !matches!(order.as_str(), "discovery" | "modified") {
        return Ok(json!({"error": "Workspace search supports discovery order."}).to_string());
    }
    let raw_path = match arguments.get("path") {
        None | Some(Value::Null) => ".".to_owned(),
        Some(Value::String(raw)) if raw.trim().is_empty() => ".".to_owned(),
        Some(Value::String(raw)) => raw.clone(),
        _ => return Err(io::Error::other("expected one workspace search path").into()),
    };
    let pattern = arguments
        .get("pattern")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let target_raw = arguments
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("content")
        .to_owned();
    let query = match target_raw.as_str() {
        "files" | "find" => filename_glob(&pattern)
            .map(Query::Names)
            .map_err(|_| "Invalid filename glob."),
        "content" | "grep" => ContentQuery::parse(arguments, &pattern).map(Query::Content),
        _ => Err("Unsupported search target."),
    };
    let query = match query {
        Ok(query) => query,
        Err(error) => return Ok(json!({"error": error}).to_string()),
    };
    let offset = arguments
        .get("offset")
        .and_then(Value::as_i64)
        .unwrap_or_default()
        .max(0) as u64;
    let limit = (arguments
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(50)
        .max(1) as u64)
        .min(MAX_PAGE);
    let root = path(arguments)?;
    let file_glob = arguments
        .get("file_glob")
        .and_then(Value::as_str)
        .unwrap_or("");
    let key =
        format!("search|{pattern}|{target_raw}|{raw_path}|{file_glob}|{limit}|{offset}|{order}");
    let count = if programmatic {
        1
    } else {
        workspace.bump_action(&key)
    };
    if count >= 4 {
        return Ok(json!({
            "error": format!(
                "BLOCKED: You have run this exact search {count} times in a row. The results have NOT changed. You already have this information. STOP re-searching and proceed with your task."
            ),
            "pattern": pattern,
            "already_searched": count,
            "guardrail_refusal": true,
        })
        .to_string());
    }
    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let cache_workspace = Arc::clone(&workspace);
    let cache_root = root.clone();
    let result = tokio::task::spawn_blocking(move || {
        if let Some(cached) = workspace.cached_not_found("search", &root) {
            return Ok::<Value, io::Error>(json!({"cached": cached}));
        }
        let _ = &target_raw;
        let query = query;
        let outcome = match query {
            Query::Names(matcher) => search(
                &workspace,
                &root,
                &raw_path,
                &matcher,
                offset,
                limit,
                order == "modified",
                &cancellation,
                programmatic,
            ),
            Query::Content(query) => {
                match query.search(
                    &workspace,
                    &root,
                    offset,
                    limit,
                    &cancellation,
                    programmatic,
                ) {
                    Ok(value) => Ok(value),
                    Err(error) => path_error_or_error(&workspace, &root, &raw_path, error),
                }
            }
        };
        Ok(match outcome {
            Ok(value) => value,
            Err(error) => json!({"total_count": 0, "error": error.to_string()}),
        })
    })
    .await??;
    let mut result = match result {
        value if value.get("cached").is_some() => {
            return Ok(value["cached"].as_str().unwrap_or_default().to_owned());
        }
        value => value,
    };
    if result
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|error| error.starts_with("Path not found:"))
    {
        cache_workspace.record_not_found("search", &cache_root, result.to_string());
    }
    if count >= 3 && result.is_object() {
        result["_warning"] = json!(format!(
            "You have run this exact search {count} times consecutively. The results have not changed. Use the information you already have."
        ));
    }
    Ok(result.to_string())
}

fn path_error_or_error(
    workspace: &Workspace,
    root: &Path,
    raw_path: &str,
    error: io::Error,
) -> io::Result<Value> {
    if error.kind() == io::ErrorKind::NotFound {
        let suggestions: Vec<String> = workspace
            .path_suggestions(root)
            .into_iter()
            .map(|path| path.display().to_string())
            .collect();
        let mut message = format!("Path not found: {raw_path}");
        if !suggestions.is_empty() {
            message.push_str(". Similar paths: ");
            message.push_str(&suggestions.join(", "));
        }
        return Ok(json!({"total_count": 0, "error": message}));
    }
    Err(error)
}

fn filename_glob(pattern: &str) -> Result<GlobSet, globset::Error> {
    let basename = pattern.rsplit('/').next().unwrap_or_default();
    let glob = if basename.starts_with('*') {
        basename.to_owned()
    } else {
        format!("*{basename}")
    };
    let glob = GlobBuilder::new(&glob).backslash_escape(true).build()?;
    GlobSetBuilder::new().add(glob).build()
}

#[allow(clippy::too_many_arguments)]
fn search(
    workspace: &Workspace,
    root: &Path,
    raw_path: &str,
    matcher: &GlobSet,
    offset: u64,
    limit: u64,
    modified: bool,
    cancel: &CancellationToken,
    programmatic: bool,
) -> io::Result<Value> {
    if !modified {
        let last = offset + limit;
        let mut count = 0;
        let mut files = Vec::new();
        let walked = walk(workspace, root, cancel, |entry| {
            if entry.explicit || matcher.is_match(entry.name) {
                count += 1;
                if count > last {
                    return Ok(false);
                }
                if count > offset {
                    files.push(entry.path.to_owned());
                }
            }
            Ok(true)
        });
        if let Err(error) = walked {
            return path_error_or_error(workspace, root, raw_path, error);
        }
        let mut result = result_page(count, count > last, last);
        if !files.is_empty() || programmatic {
            result["files"] = json!(files);
        }
        return Ok(result);
    }
    let mut matched: Vec<(Option<std::time::SystemTime>, PathBuf)> = Vec::new();
    if let Err(error) = walk(workspace, root, cancel, |entry| {
        if entry.explicit || matcher.is_match(entry.name) {
            matched.push((entry.mtime, entry.path.to_owned()));
        }
        Ok(true)
    }) {
        return path_error_or_error(workspace, root, raw_path, error);
    }
    matched.sort_by_key(|left| std::cmp::Reverse(left.0));
    let total = matched.len() as u64;
    let files: Vec<PathBuf> = matched
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .map(|(_, path)| path)
        .collect();
    let truncated = total > offset + limit;
    let mut result = result_page(total, truncated, offset + limit);
    if !files.is_empty() || programmatic {
        result["files"] = json!(files);
    }
    Ok(result)
}

fn result_page(total: u64, truncated: bool, next_offset: u64) -> Value {
    let mut result = json!({"total_count": total});
    if truncated {
        result["truncated"] = json!(true);
        result["total_count_is_lower_bound"] = json!(true);
        result["_hint"] = json!(format!(
            "Results truncated. Use offset={next_offset} to see more, or narrow with a more specific pattern or file_glob."
        ));
    }
    result
}

enum Query {
    Names(GlobSet),
    Content(ContentQuery),
}

struct Entry<'a> {
    parent: &'a Dir,
    name: &'a OsStr,
    path: &'a Path,
    is_directory: bool,
    explicit: bool,
    mtime: Option<std::time::SystemTime>,
}

fn walk(
    workspace: &Workspace,
    root: &Path,
    cancel: &CancellationToken,
    mut visit: impl FnMut(Entry<'_>) -> io::Result<bool>,
) -> io::Result<()> {
    check_cancelled(cancel)?;
    let display = if root.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        root.to_path_buf()
    };
    match workspace.search_root(root)? {
        SearchRoot::File { parent, name } => {
            let resolved = workspace.root_path().join(&display);
            if crate::redact::read_block_error(&display.to_string_lossy(), &resolved).is_some() {
                return Ok(());
            }
            let mtime = parent
                .metadata(&name)
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .map(|time| time.into_std());
            visit(Entry {
                parent: &parent,
                name: &name,
                path: &display,
                is_directory: false,
                explicit: true,
                mtime,
            })?;
        }
        SearchRoot::Directory(directory) => {
            let mut frames = vec![Directory::new(directory, display)?];
            while let Some(frame) = frames.last_mut() {
                check_cancelled(cancel)?;
                let Some(entry) = frame.entries.next() else {
                    frames.pop();
                    continue;
                };
                let entry = entry?;
                let name = entry.file_name();
                if !permitted_component(&name) {
                    continue;
                }
                let is_hidden = name.to_string_lossy().starts_with('.');
                let entry_type = match entry.file_type() {
                    Ok(entry_type) => entry_type,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                if is_hidden {
                    continue;
                }
                let is_directory = entry_type.is_dir();
                if !is_directory && !entry_type.is_file() {
                    continue;
                }
                let mtime = entry
                    .metadata()
                    .ok()
                    .and_then(|metadata| metadata.modified().ok())
                    .map(|time| time.into_std());
                let path = frame.path.join(&name);
                let resolved = workspace.root_path().join(&path);
                if crate::redact::read_block_error(&path.to_string_lossy(), &resolved).is_some() {
                    continue;
                }
                if !visit(Entry {
                    parent: &frame.handle,
                    name: &name,
                    path: &path,
                    is_directory,
                    explicit: false,
                    mtime,
                })? {
                    break;
                }
                if is_directory {
                    match frame.handle.open_dir_nofollow(&name) {
                        Ok(handle) => frames.push(Directory::new(handle, path)?),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }
    }
    Ok(())
}

fn check_cancelled(cancel: &CancellationToken) -> io::Result<()> {
    if cancel.is_cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "search cancelled",
        ))
    } else {
        Ok(())
    }
}

struct Directory {
    handle: Dir,
    path: PathBuf,
    entries: ReadDir,
}

impl Directory {
    fn new(handle: Dir, path: PathBuf) -> io::Result<Self> {
        let entries = handle.entries()?;
        Ok(Self {
            handle,
            path,
            entries,
        })
    }
}

/// The tool's model-facing schema.
pub fn definition() -> serde_json::Value {
    serde_json::json!({
        "name": "search_files",
        "description": "Find workspace paths by filename glob or search file contents with a line regex. Recognized documents (.pdf, Office, OpenDocument, RTF, EPUB, notebooks, SQLite) are extracted offline through the same bounded converters as read_file before matching; extracted matches are redacted and results report documents_searched/documents_skipped with an offline notice for skipped documents.",
        "parameters": {
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Filename glob for files mode, or line regex for content mode"},
                "target": {"type": "string", "enum": ["files", "content"]},
                "path": {"type": "string", "description": "Workspace-relative search root", "default": "."},
                "output_mode": {"type": "string", "enum": ["content", "files_only", "count"], "default": "content"},
                "file_glob": {"type": "string", "description": "Restrict content search by filename glob"},
                "context": {"type": "integer", "description": "Lines to show before and after each content match", "default": 0, "maximum": 1000},
                "limit": {"type": "integer", "default": 50, "maximum": 1000},
                "offset": {"type": "integer", "default": 0}
            },
            "required": ["pattern"]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_a_workspace_without_entering_linked_or_protected_directories() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(project.join("nested")).unwrap();
        std::fs::create_dir_all(project.join(".hermes")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        for file in ["a.rs", "nested/b.rs", ".hermes/secret.rs", ".env"] {
            std::fs::write(project.join(file), "").unwrap();
        }
        std::fs::write(outside.join("external.rs"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside, project.join("escape")).unwrap();
        let workspace = Workspace::open(&project, &root.path().join("state")).unwrap();
        let matcher = filename_glob("*.rs").unwrap();
        let cancel = CancellationToken::new();
        let first = search(
            &workspace,
            Path::new(""),
            "",
            &matcher,
            0,
            1,
            false,
            &cancel,
            false,
        )
        .unwrap();
        let second = search(
            &workspace,
            Path::new(""),
            "",
            &matcher,
            1,
            1,
            false,
            &cancel,
            false,
        )
        .unwrap();
        assert_eq!(first["truncated"], true);
        assert_eq!(first["total_count"], 2);
        assert_eq!(second["total_count"], 2);
        let mut found = [&first["files"][0], &second["files"][0]].map(|path| {
            Path::new(path.as_str().unwrap())
                .components()
                .filter(|component| !matches!(component, std::path::Component::CurDir))
                .collect::<PathBuf>()
        });
        found.sort();
        assert_eq!(
            found,
            [PathBuf::from("a.rs"), PathBuf::from("nested").join("b.rs")]
        );
        cancel.cancel();
        assert_eq!(
            search(
                &workspace,
                Path::new(""),
                "",
                &matcher,
                0,
                1,
                false,
                &cancel,
                false
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::Interrupted
        );
    }
}

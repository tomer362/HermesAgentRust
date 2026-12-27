//! Bounded path / `@`-reference completions for `complete.path`.
//!
//! Mirrors the local-filesystem subset of upstream `tui_gateway/methods_complete.py`:
//! directory listings resolved against the session/client cwd, `~`/`./`/absolute
//! prefixes, `@file:` / `@folder:` context listings and the static `@` directive
//! hints. The upstream git/fuzzy workspace walk, plugin reference providers and
//! remote terminal-backend listings are intentionally out of scope.

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

pub const MAX_COMPLETION_ITEMS: usize = 30;
const MAX_DIR_ENTRIES: usize = 2000;

const AT_DIRECTIVE_HINTS: &[(&str, &str)] = &[
    ("@diff", "git diff"),
    ("@staged", "staged diff"),
    ("@file:", "attach file"),
    ("@folder:", "attach folder"),
    ("@url:", "fetch url"),
    ("@git:", "git log"),
];

fn home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(home));
    }
    if let Some(home) = std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(home));
    }
    let drive = std::env::var_os("HOMEDRIVE")?;
    let path = std::env::var_os("HOMEPATH")?;
    if drive.is_empty() || path.is_empty() {
        return None;
    }
    let mut combined = drive;
    combined.push(path);
    Some(PathBuf::from(combined))
}

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn relative_slash(path: &Path, root: &Path) -> String {
    let path = lexical_normalize(path);
    let root = lexical_normalize(root);
    match path.strip_prefix(&root) {
        Ok(relative) => slash_path(relative),
        Err(_) => slash_path(&path),
    }
}

fn is_absolute_word(path_part: &str) -> bool {
    if path_part.starts_with('/') || path_part.starts_with('~') {
        return true;
    }
    let bytes = path_part.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

/// Split a path-like word into the directory prefix (including its trailing
/// separator) and the final partial segment being completed.
fn split_dir_prefix(path_part: &str) -> (&str, &str) {
    match path_part.rfind(['/', '\\']) {
        Some(index) => (&path_part[..=index], &path_part[index + 1..]),
        None => ("", path_part),
    }
}

fn directive_items() -> Vec<Value> {
    AT_DIRECTIVE_HINTS
        .iter()
        .map(|(text, meta)| {
            json!({
                "text": text,
                "display": text,
                "meta": meta,
            })
        })
        .collect()
}

fn resolve_search_dir(root: &Path, dir_part: &str) -> PathBuf {
    if dir_part.is_empty() {
        return root.to_path_buf();
    }
    if let Some(rest) = dir_part
        .strip_prefix("~/")
        .or_else(|| dir_part.strip_prefix("~\\"))
    {
        if let Some(home) = home_dir() {
            return lexical_normalize(&home.join(rest));
        }
    }
    if dir_part == "~" || dir_part == "~/" || dir_part == "~\\" {
        if let Some(home) = home_dir() {
            return home;
        }
    }
    let candidate = Path::new(dir_part);
    if candidate.is_absolute() {
        lexical_normalize(candidate)
    } else {
        lexical_normalize(&root.join(candidate))
    }
}

struct DirEntry {
    name: String,
    is_dir: bool,
    full: PathBuf,
}

fn list_entries(
    root: &Path,
    dir_part: &str,
    match_prefix: &str,
    want: Option<bool>,
) -> Vec<DirEntry> {
    let search_dir = resolve_search_dir(root, dir_part);
    let Ok(read) = std::fs::read_dir(&search_dir) else {
        return Vec::new();
    };
    let needle = match_prefix.to_ascii_lowercase();
    let mut entries = Vec::new();
    let mut scanned = 0usize;
    for entry in read.flatten() {
        scanned += 1;
        if scanned > MAX_DIR_ENTRIES {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() {
            continue;
        }
        if !needle.is_empty() && !name.to_ascii_lowercase().starts_with(&needle) {
            continue;
        }
        let full = entry.path();
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        if let Some(want_dir) = want
            && want_dir != is_dir
        {
            continue;
        }
        entries.push(DirEntry { name, is_dir, full });
    }
    entries.sort_by(|left, right| {
        left.name
            .to_ascii_lowercase()
            .cmp(&right.name.to_ascii_lowercase())
            .then_with(|| left.name.cmp(&right.name))
    });
    entries.truncate(MAX_COMPLETION_ITEMS);
    entries
}

/// Complete a composer path/`@` token against `root`.
pub fn complete_path_items(word: &str, root: &Path) -> Vec<Value> {
    if word.is_empty() {
        return Vec::new();
    }
    if word == "@" {
        return directive_items();
    }
    let context = word.starts_with('@');
    let (prefix_tag, path_part): (&str, &str) = if context {
        let rest = &word[1..];
        if rest.is_empty() {
            return directive_items();
        }
        if let Some(after) = rest.strip_prefix("file:") {
            ("file", after)
        } else if let Some(after) = rest.strip_prefix("folder:") {
            ("folder", after)
        } else if rest.contains(':') {
            // Unknown plugin/directive provider: bounded port offers nothing.
            return Vec::new();
        } else {
            ("", rest)
        }
    } else {
        ("", word)
    };
    let want_dir = match prefix_tag {
        "file" => Some(false),
        "folder" => Some(true),
        _ => None,
    };
    let (dir_part, match_prefix) = if path_part.is_empty() {
        ("", "")
    } else {
        split_dir_prefix(path_part)
    };
    let root = if root.is_absolute() {
        lexical_normalize(root)
    } else {
        std::env::current_dir()
            .map(|cwd| lexical_normalize(&cwd.join(root)))
            .unwrap_or_else(|_| root.to_path_buf())
    };
    let entries = list_entries(&root, dir_part, match_prefix, want_dir);
    let home = home_dir();
    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        let suffix = if entry.is_dir { "/" } else { "" };
        let display = format!("{}{suffix}", entry.name);
        let meta = if entry.is_dir {
            "dir".to_owned()
        } else {
            String::new()
        };
        let text = if context {
            let rel = relative_slash(&entry.full, &root);
            let tag = match prefix_tag {
                "file" => "file",
                "folder" => "folder",
                _ if entry.is_dir => "folder",
                _ => "file",
            };
            format!("@{tag}:{rel}{suffix}")
        } else if path_part.starts_with("~/") || path_part.starts_with("~\\") {
            let rel = home
                .as_deref()
                .map(|home| relative_slash(&entry.full, home))
                .unwrap_or_else(|| relative_slash(&entry.full, &root));
            format!("~/{rel}{suffix}")
        } else if path_part.starts_with("./") {
            let rel = relative_slash(&entry.full, &root);
            format!("./{rel}{suffix}")
        } else if is_absolute_word(path_part) {
            format!("{}{suffix}", slash_path(&entry.full))
        } else {
            let rel = relative_slash(&entry.full, &root);
            format!("{rel}{suffix}")
        };
        items.push(json!({
            "text": text,
            "display": display,
            "meta": meta,
        }));
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(items: &[Value]) -> Vec<String> {
        items
            .iter()
            .filter_map(|item| item["text"].as_str().map(str::to_owned))
            .collect()
    }

    #[test]
    fn completes_relative_prefixes_directories_and_context_tags() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("src/notes.txt"), "notes").unwrap();
        std::fs::write(root.join("readme.md"), "hi").unwrap();

        let all = complete_path_items("./", root);
        let texts = names(&all);
        assert!(texts.contains(&"./readme.md".to_owned()), "{texts:?}");
        assert!(texts.contains(&"./src/".to_owned()), "{texts:?}");

        let nested = names(&complete_path_items("src/", root));
        assert_eq!(nested.first().map(String::as_str), Some("src/main.rs"));
        assert!(nested.contains(&"src/nested/".to_owned()), "{nested:?}");

        let files_only = names(&complete_path_items("@file:src/", root));
        assert!(files_only.iter().all(|item| item.starts_with("@file:")));
        assert!(!files_only.iter().any(|item| item.ends_with('/')));
        let folders_only = names(&complete_path_items("@folder:", root));
        assert_eq!(folders_only, vec!["@folder:src/".to_owned()]);

        let directives = names(&complete_path_items("@", root));
        assert!(directives.contains(&"@file:".to_owned()));
        assert!(directives.contains(&"@folder:".to_owned()));
        assert!(complete_path_items("", root).is_empty());
        assert!(complete_path_items("@plugin:q", root).is_empty());
    }

    #[test]
    fn completes_absolute_paths_and_caps_items() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for index in 0..40 {
            std::fs::write(root.join(format!("file-{index:02}.txt")), "x").unwrap();
        }
        let absolute = names(&complete_path_items(
            &format!("{}/file-", root.to_string_lossy().replace('\\', "/")),
            root,
        ));
        assert_eq!(absolute.len(), MAX_COMPLETION_ITEMS);
        assert!(absolute[0].ends_with("file-00.txt"), "{absolute:?}");

        let relative = names(&complete_path_items("file-0", root));
        assert!(relative.contains(&"file-00.txt".to_owned()), "{relative:?}");
        assert!(relative.len() <= MAX_COMPLETION_ITEMS);
    }
}

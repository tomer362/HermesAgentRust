use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::Path;

use cap_std::fs::{Dir, Metadata};
use chrono::{DateTime, Local};
use serde::Serialize;

use crate::workspace::STAGING;

const MAX_ENTRIES: usize = 500;

#[derive(Serialize)]
pub struct Entry {
    name: String,
    #[serde(rename = "type")]
    kind: &'static str,
    size: u64,
    mtime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
}

#[derive(Serialize)]
pub struct Listing {
    path: String,
    is_directory: bool,
    total_entries: usize,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    entries: Option<Vec<Entry>>,
}

pub fn list(
    path: &Path,
    dir: &Dir,
    max_chars: Option<usize>,
    structured: bool,
) -> io::Result<Listing> {
    let mut selected = BTreeMap::<(bool, OsString), Metadata>::new();
    let mut entries = 0;
    let mut directories = 0;
    for entry in dir.entries()? {
        let entry = entry?;
        if entry.file_name().eq_ignore_ascii_case(STAGING) {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        entries += 1;
        let directory = metadata.is_dir();
        directories += usize::from(directory);
        selected.insert((!directory, entry.file_name()), metadata);
        if selected.len() > MAX_ENTRIES {
            selected.pop_last();
        }
    }

    let path = path.to_string_lossy().into_owned();
    let shown_path = printable(&path);
    let mut content = format!(
        "{shown_path}: {entries} entries ({directories} dirs, {} other). size  mtime  name",
        entries - directories
    );
    let mut used = content.chars().count();
    let mut shown = 0;
    let mut structured_entries = Vec::new();
    for ((other, name), metadata) in selected {
        let raw_name = name.to_string_lossy().into_owned();
        let mut display = raw_name.clone();
        if !other {
            display.push('/');
        }
        let mut target = None;
        if metadata.is_symlink() {
            let resolved = dir.read_link_contents(&name)?;
            target = Some(resolved.to_string_lossy().into_owned());
            display.push_str(" -> ");
            display.push_str(target.as_deref().unwrap_or_default());
        }
        let stamp: DateTime<Local> = metadata.modified()?.into_std().into();
        let stamp_text = stamp.format("%Y-%m-%d %H:%M").to_string();
        let row = format!(
            "{:>10}  {}  {}",
            metadata.len(),
            stamp_text,
            printable(&display),
        );
        used += 1 + row.chars().count();
        if max_chars.is_some_and(|limit| used > limit) {
            break;
        }
        content.push('\n');
        content.push_str(&row);
        shown += 1;
        if structured {
            let kind = if metadata.is_dir() {
                "dir"
            } else if metadata.is_symlink() {
                "link"
            } else if metadata.is_file() {
                "file"
            } else {
                "other"
            };
            structured_entries.push(Entry {
                name: raw_name,
                kind,
                size: metadata.len(),
                mtime: stamp_text,
                target,
            });
        }
    }
    let truncated = shown < entries;
    Ok(Listing {
        path,
        is_directory: true,
        total_entries: entries,
        content,
        truncated: truncated.then_some(true),
        hint: truncated.then(|| format!(
            "Showing {shown} of {entries} entries. Use search_files with target='files' and a glob to narrow it."
        )),
        entries: structured.then_some(structured_entries),
    })
}

fn printable(value: &str) -> String {
    if value
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() && c != ' ')
    {
        let quote = if value.contains('\'') && !value.contains('"') {
            '"'
        } else {
            '\''
        };
        let mut rendered = String::from(quote);
        for c in value.chars() {
            match c {
                '\n' => rendered.push_str("\\n"),
                '\r' => rendered.push_str("\\r"),
                '\t' => rendered.push_str("\\t"),
                c if c == quote || c == '\\' => {
                    rendered.push('\\');
                    rendered.push(c);
                }
                c if c.is_control() || c.is_whitespace() && c != ' ' => {
                    rendered.extend(c.escape_default())
                }
                c => rendered.push(c),
            }
        }
        rendered.push(quote);
        rendered
    } else {
        value.to_owned()
    }
}

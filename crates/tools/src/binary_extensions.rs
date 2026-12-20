//! Binary-extension helpers shared by the file tools, ported from
//! upstream `tools/binary_extensions.py`.

/// Images, media, archives, executables, documents, fonts, databases and other
/// formats that are never text-readable. PDF is deliberately absent: raw PDF
/// syntax is text-authorable and only overwriting an existing one is guarded.
pub const BINARY_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".bmp", ".ico", ".webp", ".tiff", ".tif", ".mp4", ".mov",
    ".avi", ".mkv", ".webm", ".wmv", ".flv", ".m4v", ".mpeg", ".mpg", ".mp3", ".wav", ".ogg",
    ".flac", ".aac", ".m4a", ".wma", ".aiff", ".opus", ".zip", ".tar", ".gz", ".bz2", ".7z",
    ".rar", ".xz", ".z", ".tgz", ".iso", ".exe", ".dll", ".so", ".dylib", ".bin", ".o", ".a",
    ".obj", ".lib", ".app", ".msi", ".deb", ".rpm", ".doc", ".docx", ".xls", ".xlsx", ".ppt",
    ".pptx", ".odt", ".ods", ".odp", ".ttf", ".otf", ".woff", ".woff2", ".eot", ".pyc", ".pyo",
    ".class", ".jar", ".war", ".ear", ".node", ".wasm", ".rlib", ".sqlite", ".sqlite3", ".db",
    ".mdb", ".idx", ".psd", ".ai", ".eps", ".sketch", ".fig", ".xd", ".blend", ".3ds", ".max",
    ".swf", ".fla", ".lockb", ".dat", ".data",
];

/// Container documents a plain-text write can never produce validly: read_file
/// auto-extracts them, so writing text back would destroy the container.
pub const OPAQUE_DOCUMENT_EXTENSIONS: &[&str] = &[
    ".doc", ".docx", ".docm", ".xls", ".xlsx", ".xlsm", ".xlsb", ".ppt", ".pps", ".pot", ".pptx",
    ".pptm", ".ppsx", ".ppsm", ".odt", ".ods", ".odp", ".rtf", ".epub",
];

const SQLITE_EXTENSIONS: &[&str] = &[".db", ".sqlite", ".sqlite3"];
const SQLITE_SIDECAR_MARKERS: &[&str] = &["-wal", "-shm", "-journal"];

pub fn extension(path: &str) -> String {
    match path.rfind('.') {
        Some(index) => path[index..].to_ascii_lowercase(),
        None => String::new(),
    }
}

fn sidecar_base(suffix: &str) -> Option<&'static str> {
    for marker in SQLITE_SIDECAR_MARKERS {
        if let Some(base) = suffix.strip_suffix(marker)
            && let Some(found) = SQLITE_EXTENSIONS
                .iter()
                .find(|candidate| **candidate == base)
        {
            return Some(found);
        }
    }
    None
}

fn has_extension_in(path: &str, extensions: &[&str]) -> bool {
    let suffix = extension(path);
    let effective = sidecar_base(&suffix).unwrap_or(suffix.as_str());
    extensions.contains(&effective)
}

pub fn is_sqlite_sidecar(path: &str) -> bool {
    sidecar_base(&extension(path)).is_some()
}

pub fn has_binary_extension(path: &str) -> bool {
    has_extension_in(path, BINARY_EXTENSIONS)
}

pub fn has_opaque_document_extension(path: &str) -> bool {
    has_extension_in(path, OPAQUE_DOCUMENT_EXTENSIONS)
}

pub fn is_pdf_path(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".pdf")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_documents_sidecars_and_pdf() {
        for path in [
            "a.docx", "b.XLSX", "c.pptx", "d.doc", "e.odt", "f.epub", "g.rtf",
        ] {
            assert!(has_opaque_document_extension(path), "{path}");
        }
        for path in ["a.txt", "b.py", "c.pdf", "d.md", "noext", "e.csv"] {
            assert!(!has_opaque_document_extension(path), "{path}");
        }
        for path in ["state.db-wal", "state.sqlite3-shm", "state.db-journal"] {
            assert!(is_sqlite_sidecar(path), "{path}");
            assert!(has_binary_extension(path), "{path}");
        }
        assert!(!is_sqlite_sidecar("report.docx-wal"));
        assert!(is_pdf_path("report.PDF"));
        assert!(!is_pdf_path("report.txt"));
    }
}

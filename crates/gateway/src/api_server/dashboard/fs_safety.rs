//! Shared filesystem safety helpers for the dashboard file browser and desktop-plugin reader.
//!
//! Mirrors the read/write denial shapes of upstream `hermes_cli/web_routers/files.py` and
//! `agent/file_safety.py` for the local host: credential basenames (`.env*`, `auth.json`,
//! `config.yaml`, shell/netrc keys, ...), home credential directories (`.ssh`, `.aws`, `.gnupg`,
//! `.kube`, `.config/gh`, ...), `file:` URL decoding with encoded-separator refusal, lexical
//! path resolution with `~` expansion and a bounded binary heuristic.

use std::path::{Component, Path, PathBuf};

const SENSITIVE_BASENAMES: [&str; 32] = [
    "auth.json",
    "auth.lock",
    "credentials",
    "config.yaml",
    ".anthropic_oauth.json",
    "google_token.json",
    "google_client_secret.json",
    "google_oauth_pending.json",
    "google_oauth.json",
    "webhook_subscriptions.json",
    "vault.key",
    "vault.json.enc",
    "shell-hooks-allowlist.json",
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".git-credentials",
    ".pypirc",
    ".dockerconfigjson",
    ".op.env",
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
    "backend_migration.json",
    ".claude.json",
    ".codex",
    "credentials.json",
    "client_secret.json",
    "oauth_tokens.json",
    "mcp-tokens",
];

const SENSITIVE_DIRS: [&[&str]; 15] = [
    &[".ssh"],
    &[".aws"],
    &[".gnupg"],
    &[".kube"],
    &[".docker"],
    &[".azure"],
    &[".config", "gh"],
    &[".config", "gcloud"],
    &["mcp-tokens"],
    &["pairing"],
    &["platforms", "pairing"],
    &["whatsapp", "session"],
    &["platforms", "whatsapp", "session"],
    &["matrix", "store"],
    &["platforms", "matrix", "store"],
];

/// Home-root single-file credential stores mirrored from upstream `HOME_CREDENTIAL_FILES`.
const HOME_CREDENTIAL_FILES: [&str; 7] = [
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".dockerconfigjson",
];

/// Home-relative credential directories mirrored from upstream `HOME_CREDENTIAL_DIRS`.
const HOME_CREDENTIAL_DIRS: [&[&str]; 8] = [
    &[".ssh"],
    &[".aws"],
    &[".gnupg"],
    &[".kube"],
    &[".docker"],
    &[".azure"],
    &[".config", "gh"],
    &[".config", "gcloud"],
];

const MAX_LINK_HOPS: usize = 40;

/// Basename denylist: `.env` / `.env.<suffix>` / `.envrc` plus credential-store basenames.
pub(super) fn is_sensitive_filename(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    if lowered == ".env" || lowered.starts_with(".env.") || lowered == ".envrc" {
        return true;
    }
    SENSITIVE_BASENAMES.contains(&lowered.as_str())
}

/// True when the basename is sensitive OR any consecutive path components match a credential
/// directory (case-insensitive, so a case-insensitive mount cannot slip past).
pub(super) fn is_sensitive_path(path: &Path) -> bool {
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_sensitive_filename)
    {
        return true;
    }
    let parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    SENSITIVE_DIRS.iter().any(|sequence| {
        parts
            .windows(sequence.len())
            .any(|window| window == *sequence)
    })
}

/// Windows NT namespace paths (`\\?\...`, `\\.\...`, `//?/...`, `//./...`) can initiate
/// SMB/device probes during resolution; write routes refuse them before touching the filesystem.
pub(super) fn is_nt_namespace_path(raw: &str) -> bool {
    let trimmed = raw.trim_start();
    let lowered = trimmed.to_ascii_lowercase();
    lowered.starts_with("\\\\?\\")
        || lowered.starts_with("\\\\.\\")
        || lowered.starts_with("//?/")
        || lowered.starts_with("//./")
}

fn resolved_home_store_hit(real: &Path, home: &Path) -> bool {
    for parts in HOME_CREDENTIAL_DIRS {
        let mut dir = home.to_path_buf();
        for part in parts {
            dir.push(part);
        }
        if let Ok(canonical) = std::fs::canonicalize(&dir)
            && (real == canonical || real.starts_with(&canonical))
        {
            return true;
        }
    }
    for file in HOME_CREDENTIAL_FILES {
        let candidate = home.join(file);
        if let Ok(canonical) = std::fs::canonicalize(&candidate)
            && real == canonical
        {
            return true;
        }
    }
    false
}

/// Resolve *path* (following symlinks) and deny both credential names and paths that resolve into
/// a home credential store symlinked to an innocuous-looking location.
pub(super) fn is_resolved_sensitive_path(path: &Path) -> bool {
    if is_sensitive_path(path) {
        return true;
    }
    match std::fs::canonicalize(path) {
        Ok(real) => {
            if is_sensitive_path(&real) {
                return true;
            }
            home_dir().is_some_and(|home| resolved_home_store_hit(&real, &home))
        }
        Err(_) => false,
    }
}

/// True when the path or any intermediate symlink hop in its leaf chain names a sensitive path.
/// Bounded to 40 hops (kernel loop limit); loops and overlong chains fail closed.
pub(super) fn has_sensitive_link_chain(start: &Path) -> bool {
    let mut current = start.to_path_buf();
    for hop in 0..=MAX_LINK_HOPS {
        if is_sensitive_path(&current) || is_resolved_sensitive_path(&current) {
            return true;
        }
        match std::fs::read_link(&current) {
            Ok(target) => {
                if hop == MAX_LINK_HOPS {
                    return true;
                }
                current = if target.is_absolute() {
                    target
                } else {
                    current
                        .parent()
                        .map(|parent| parent.join(&target))
                        .unwrap_or(target)
                };
            }
            Err(_) => return false,
        }
    }
    true
}

/// Decode a `file:` URL once, refusing encoded path separators (which could add a segment after
/// HTTP decoding, e.g. `..%2f`).
pub(super) fn file_url_path(raw: &str) -> Result<String, String> {
    let remainder = raw
        .strip_prefix("file:")
        .or_else(|| raw.strip_prefix("FILE:"))
        .or_else(|| raw.strip_prefix("File:"))
        .ok_or_else(|| "not a file URL".to_owned())?;
    let (authority, rest) = if let Some(rest) = remainder.strip_prefix("//") {
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        (host, format!("/{path}"))
    } else {
        ("", remainder.to_owned())
    };
    let lowered_rest = rest.to_ascii_lowercase();
    if lowered_rest.contains("%2f") || lowered_rest.contains("%5c") {
        return Err("file: URL encodes a path separator".to_owned());
    }
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return Err("file: URL names another host".to_owned());
    }
    let decoded = percent_decode(&rest)?;
    if decoded.contains('\0') {
        return Err("Invalid path".to_owned());
    }
    Ok(decoded)
}

fn percent_decode(text: &str) -> Result<String, String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err("Invalid percent escape".to_owned());
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3])
                .map_err(|_| "Invalid percent escape".to_owned())?;
            let byte =
                u8::from_str_radix(hex, 16).map_err(|_| "Invalid percent escape".to_owned())?;
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "Invalid path".to_owned())
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn expand_user(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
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

/// Resolve a dashboard path parameter: trims, rejects NUL/empty, decodes `file:` URLs, expands
/// `~`, joins relative paths against `cwd`, and folds `.`/`..` lexically.
pub(super) fn resolve_fs_path(raw: &str, cwd: &Path) -> Result<PathBuf, String> {
    let mut raw = raw.trim().to_owned();
    if raw.is_empty() {
        return Err("Path is required".to_owned());
    }
    if raw.contains('\0') {
        return Err("Invalid path".to_owned());
    }
    if raw.to_ascii_lowercase().starts_with("file:") {
        raw = file_url_path(&raw)?;
    }
    let expanded = expand_user(&raw);
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    Ok(lexical_normalize(&joined))
}

/// Upstream `_fs_looks_binary`: NUL byte or >12% suspicious control bytes.
pub(super) fn looks_binary(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    if data.contains(&0) {
        return true;
    }
    let suspicious = data
        .iter()
        .filter(|byte| **byte < 32 && !matches!(**byte, 9 | 10 | 13))
        .count();
    suspicious as f64 / data.len() as f64 > 0.12
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_names_and_directories_are_denied() {
        assert!(is_sensitive_filename(".env"));
        assert!(is_sensitive_filename(".ENV.local"));
        assert!(is_sensitive_filename("Auth.JSON"));
        assert!(is_sensitive_filename("config.yaml"));
        assert!(is_sensitive_filename(".netrc"));
        assert!(!is_sensitive_filename("notes.txt"));
        assert!(is_sensitive_path(Path::new("/home/me/.ssh/id_rsa")));
        assert!(is_sensitive_path(Path::new(
            "/home/me/.config/gh/hosts.yml"
        )));
        assert!(!is_sensitive_path(Path::new("/home/me/project/notes.txt")));
    }

    #[test]
    fn file_urls_decode_once_and_refuse_encoded_separators() {
        assert_eq!(
            file_url_path("file:///tmp/a%20b.txt").unwrap(),
            "/tmp/a b.txt"
        );
        assert_eq!(file_url_path("file://localhost/tmp/x").unwrap(), "/tmp/x");
        assert!(file_url_path("file://remote/tmp/x").is_err());
        assert!(file_url_path("file:///tmp/..%2fsecret").is_err());
    }

    #[test]
    fn resolves_relative_and_parent_segments() {
        let cwd = Path::new("/tmp/work");
        assert_eq!(
            resolve_fs_path("../notes.txt", cwd).unwrap(),
            PathBuf::from("/tmp/notes.txt")
        );
        assert_eq!(
            resolve_fs_path("sub/file.txt", cwd).unwrap(),
            PathBuf::from("/tmp/work/sub/file.txt")
        );
        assert!(resolve_fs_path("", cwd).is_err());
        assert!(resolve_fs_path("bad\0path", cwd).is_err());
    }

    #[test]
    fn binary_heuristic_flags_nul_and_control_bytes() {
        assert!(looks_binary(b"abc\0def"));
        assert!(!looks_binary(b"plain text\n"));
        assert!(looks_binary(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]));
    }

    #[test]
    fn expanded_credential_stores_and_nt_namespaces_are_denied() {
        assert!(is_sensitive_filename(".op.env"));
        assert!(is_sensitive_filename("_netrc"));
        assert!(is_sensitive_filename(".pgpass"));
        assert!(is_sensitive_filename("photon-sidecar.json"));
        assert!(is_sensitive_path(Path::new(
            "/home/me/.azure/accessTokens.json"
        )));
        assert!(is_sensitive_path(Path::new(
            "/home/me/.config/gcloud/creds.db"
        )));
        assert!(is_sensitive_path(Path::new(
            "/home/me/project/platforms/pairing/code.json"
        )));
        assert!(is_sensitive_path(Path::new(
            "/home/me/matrix/store/device.json"
        )));
        assert!(is_nt_namespace_path(r"\\?\C:\secret"));
        assert!(is_nt_namespace_path(r"\\.\pipe\x"));
        assert!(is_nt_namespace_path("//?/C:/secret"));
        assert!(!is_nt_namespace_path("/tmp/notes.txt"));
    }

    #[test]
    fn resolved_home_store_paths_and_symlink_targets_are_denied() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".aws")).unwrap();
        std::fs::write(home.join(".aws/credentials"), b"secret").unwrap();
        let direct = std::fs::canonicalize(home.join(".aws/credentials")).unwrap();
        assert!(resolved_home_store_hit(&direct, &home));

        #[cfg(unix)]
        {
            let keys = dir.path().join("innocent-keys");
            std::fs::create_dir_all(&keys).unwrap();
            std::fs::write(keys.join("id_rsa"), b"secret").unwrap();
            std::os::unix::fs::symlink(&keys, home.join(".ssh")).unwrap();
            let resolved = std::fs::canonicalize(keys.join("id_rsa")).unwrap();
            assert!(resolved_home_store_hit(&resolved, &home));
            assert!(!is_sensitive_path(&resolved));
        }
    }
}

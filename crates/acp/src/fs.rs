//! ACP `fs/read_text_file` / `fs/write_text_file` capability seam.
//!
//! Both the server-side capability abstraction and the client-side request handler use
//! [`FsBridge`]: paths must be absolute and stay inside the session `cwd` (including through
//! symlinks), reads redact credentials, and writes fail closed for secret files, paths outside
//! `HERMES_WRITE_SAFE_ROOT`, and writes that require an unavailable interactive approval.

use std::io;
use std::path::{Component, Path, PathBuf};

use hermes_tools::redact::{is_secret_file_path, redact_sensitive_text};
use serde_json::{Value, json};

use crate::protocol::{RpcError, acp_invalid_params};

const MAX_FS_WRITE_BYTES: usize = 16 * 1024 * 1024;

const PROTECTED_WRITE_NAMES: &[&str] = &[
    "agents.md",
    "claude.md",
    "soul.md",
    ".cursorrules",
    ".bashrc",
    ".bash_profile",
    ".profile",
    ".zshenv",
    ".zprofile",
    ".zshrc",
    ".zlogin",
    ".netrc",
    "_netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    ".git-credentials",
];

#[derive(Clone, Debug)]
pub struct FsBridge {
    cwd: PathBuf,
    write_safe_root: Option<PathBuf>,
    write_approval_required: bool,
}

impl FsBridge {
    /// Open a bridge rooted at the canonical session `cwd` (honoring `HERMES_WRITE_SAFE_ROOT`).
    pub fn new(cwd: &Path) -> io::Result<Self> {
        let cwd = cwd.canonicalize()?;
        if !cwd.is_dir() {
            return Err(io::Error::other("session cwd is not a directory"));
        }
        let write_safe_root = std::env::var_os("HERMES_WRITE_SAFE_ROOT")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty());
        Ok(Self {
            cwd,
            write_safe_root,
            write_approval_required: false,
        })
    }

    pub fn with_write_safe_root(mut self, root: Option<PathBuf>) -> Self {
        self.write_safe_root = root;
        self
    }

    /// Fail closed for every write (simulates a missing interactive approval channel).
    pub fn require_write_approval(mut self, required: bool) -> Self {
        self.write_approval_required = required;
        self
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    fn absolute_path(
        &self,
        params: &serde_json::Map<String, Value>,
        verb: &str,
    ) -> io::Result<PathBuf> {
        let raw = params
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path must be a string"))?;
        hermes_tools::workspace::reject_nt_namespace(raw, verb)?;
        if raw.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path must not be empty",
            ));
        }
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "ACP file-system paths must be absolute.",
            ));
        }
        Ok(path)
    }

    fn read_path(&self, params: &serde_json::Map<String, Value>) -> io::Result<Option<PathBuf>> {
        let path = self.absolute_path(params, "Read")?;
        let resolved = match path.canonicalize() {
            Ok(resolved) => resolved,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.confined_missing_ancestor(&path)?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if !resolved.starts_with(&self.cwd) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Path '{}' is outside the session cwd.", path.display()),
            ));
        }
        if resolved.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is a directory, not a file",
            ));
        }
        Ok(Some(resolved))
    }

    /// `fs/read_text_file` result `{content}` with line/limit slicing and credential redaction.
    pub fn read_text_file(&self, params: &serde_json::Map<String, Value>) -> io::Result<Value> {
        let line = params
            .get("line")
            .and_then(Value::as_i64)
            .filter(|line| *line > 0);
        let limit = params
            .get("limit")
            .and_then(Value::as_i64)
            .filter(|limit| *limit > 0);
        let content = match self.read_path(params)? {
            Some(path) => {
                let bytes = std::fs::read(&path)?;
                let text = String::from_utf8(bytes).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "file is not valid UTF-8")
                })?;
                let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned();
                let content = if let Some(line) = line.filter(|line| *line > 1) {
                    slice_lines(&text, line as usize, limit.map(|limit| limit as usize))
                } else {
                    text
                };
                if content.is_empty() {
                    content
                } else {
                    redact_sensitive_text(&content, true)
                }
            }
            None => String::new(),
        };
        Ok(json!({ "content": content }))
    }

    /// Decide containment for a read target that does not exist yet: its nearest existing
    /// ancestor must canonicalize inside the session cwd and the missing tail may only contain
    /// normal components (no `..` / root escapes). Prevents `/outside/missing` leaking an empty
    /// success instead of a confinement error.
    fn confined_missing_ancestor(&self, raw: &Path) -> io::Result<()> {
        let mut ancestor = raw.to_path_buf();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        loop {
            if ancestor.exists() {
                break;
            }
            let Some(name) = ancestor.file_name() else {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("Path '{}' is outside the session cwd.", raw.display()),
                ));
            };
            tail.push(name.to_os_string());
            if !ancestor.pop() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("Path '{}' is outside the session cwd.", raw.display()),
                ));
            }
        }
        let canonical_ancestor = ancestor.canonicalize()?;
        if !canonical_ancestor.starts_with(&self.cwd) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Path '{}' is outside the session cwd.", raw.display()),
            ));
        }
        if !canonical_ancestor.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "read target ancestor is not a directory",
            ));
        }
        for component in tail.into_iter().rev() {
            let path = Path::new(&component);
            let mut parts = path.components();
            match (parts.next(), parts.next()) {
                (Some(Component::Normal(_)), None) => {}
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("Path '{}' escapes the session cwd.", raw.display()),
                    ));
                }
            }
        }
        Ok(())
    }

    fn resolve_write_path(&self, raw: &Path) -> io::Result<PathBuf> {
        if let Ok(resolved) = raw.canonicalize() {
            if !resolved.starts_with(&self.cwd) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("Path '{}' is outside the session cwd.", raw.display()),
                ));
            }
            if resolved.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path is a directory, not a file",
                ));
            }
            return Ok(resolved);
        }
        // Target does not exist yet: resolve the nearest existing ancestor and rebuild the tail
        // without accepting `..`/root components in the unresolved suffix.
        let mut ancestor = raw.to_path_buf();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        loop {
            if ancestor.exists() {
                break;
            }
            let Some(name) = ancestor.file_name() else {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "write target cannot be resolved",
                ));
            };
            tail.push(name.to_os_string());
            if !ancestor.pop() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "write target has no existing ancestor",
                ));
            }
        }
        let canonical_ancestor = ancestor.canonicalize()?;
        if !canonical_ancestor.starts_with(&self.cwd) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Path '{}' is outside the session cwd.", raw.display()),
            ));
        }
        if !canonical_ancestor.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "write target ancestor is not a directory",
            ));
        }
        let mut resolved = canonical_ancestor;
        for component in tail.into_iter().rev() {
            let path = Path::new(&component);
            let mut parts = path.components();
            match (parts.next(), parts.next()) {
                (Some(Component::Normal(part)), None) => resolved.push(part),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "write target escapes the session cwd",
                    ));
                }
            }
        }
        if !resolved.starts_with(&self.cwd) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Path '{}' is outside the session cwd.", raw.display()),
            ));
        }
        Ok(resolved)
    }

    fn denied_write(raw: &str, resolved: &Path) -> Option<String> {
        let normalized = resolved.to_string_lossy().to_ascii_lowercase();
        let secret = is_secret_file_path(raw)
            || is_secret_file_path(&resolved.to_string_lossy())
            || normalized
                .split(['/', '\\'])
                .any(|part| matches!(part, ".git" | ".ssh"));
        if secret {
            return Some(format!(
                "Write denied: '{}' is a protected credential or repository file.",
                resolved.display()
            ));
        }
        let name = resolved
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_ascii_lowercase);
        if name
            .as_deref()
            .is_some_and(|name| PROTECTED_WRITE_NAMES.contains(&name))
        {
            return Some(format!(
                "Write denied: '{}' requires interactive approval and cannot be written through the ACP file bridge.",
                resolved.display()
            ));
        }
        None
    }

    /// `fs/write_text_file` (result `null`).
    pub fn write_text_file(&self, params: &serde_json::Map<String, Value>) -> io::Result<Value> {
        let raw = self.absolute_path(params, "Write")?;
        let content = params
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "content must be a string")
            })?;
        if content.len() > MAX_FS_WRITE_BYTES || content.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "write content must be UTF-8 text within the file size limit",
            ));
        }
        if self.write_approval_required {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "Write denied: '{}' requires interactive approval and cannot be written through the ACP file bridge.",
                    raw.display()
                ),
            ));
        }
        let resolved = self.resolve_write_path(&raw)?;
        if let Some(denied) = Self::denied_write(raw.to_string_lossy().as_ref(), &resolved) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, denied));
        }
        if let Some(root) = &self.write_safe_root {
            let root = root.canonicalize().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "Write denied: HERMES_WRITE_SAFE_ROOT '{}' is not accessible.",
                        root.display()
                    ),
                )
            })?;
            if !resolved.starts_with(&root) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "Write denied: '{}' is outside HERMES_WRITE_SAFE_ROOT '{}'.",
                        resolved.display(),
                        root.display()
                    ),
                ));
            }
        }
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)?;
            let canonical_parent = parent.canonicalize()?;
            if !canonical_parent.starts_with(&self.cwd) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("Path '{}' is outside the session cwd.", raw.display()),
                ));
            }
        }
        std::fs::write(&resolved, content.as_bytes())?;
        Ok(Value::Null)
    }
}

fn slice_lines(content: &str, line: usize, limit: Option<usize>) -> String {
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    let start = line.saturating_sub(1).min(lines.len());
    let end = match limit {
        Some(limit) if limit > 0 => start.saturating_add(limit).min(lines.len()),
        _ => lines.len(),
    };
    lines[start..end].concat()
}

/// Outcome of a client-side fs request: JSON result or JSON-RPC invalid-params error.
pub fn handle_fs_request(
    method: &str,
    params: &Value,
    cwd: &Path,
    allow_file_requests: bool,
) -> Result<Value, RpcError> {
    if !allow_file_requests {
        return Err(RpcError::new(
            -32601,
            "File access is unavailable during model discovery.",
        ));
    }
    let Some(params) = params.as_object() else {
        return Err(acp_invalid_params("invalid params: expected an object"));
    };
    let bridge = FsBridge::new(cwd)
        .map_err(|error| acp_invalid_params(format!("cannot open session cwd: {error}")))?;
    let result = match method {
        "fs/read_text_file" => bridge.read_text_file(params),
        "fs/write_text_file" => bridge.write_text_file(params),
        other => {
            return Err(RpcError::new(-32601, format!("method not found: {other}")));
        }
    };
    result.map_err(|error| acp_invalid_params(error.to_string()))
}

/// Server-side injectable file capability seam. The default implementation uses [`FsBridge`]
/// rooted at the session `cwd`; hosts/tests may substitute another policy.
pub trait FsCapability: Send + Sync {
    fn read_text_file(
        &self,
        cwd: &Path,
        session_id: &str,
        params: &serde_json::Map<String, Value>,
    ) -> Result<Value, RpcError>;

    fn write_text_file(
        &self,
        cwd: &Path,
        session_id: &str,
        params: &serde_json::Map<String, Value>,
    ) -> Result<Value, RpcError>;
}

/// Default confined capability backed by [`FsBridge`].
#[derive(Default)]
pub struct LocalFsCapability;

impl FsCapability for LocalFsCapability {
    fn read_text_file(
        &self,
        cwd: &Path,
        _session_id: &str,
        params: &serde_json::Map<String, Value>,
    ) -> Result<Value, RpcError> {
        let bridge = FsBridge::new(cwd)
            .map_err(|error| acp_invalid_params(format!("cannot open session cwd: {error}")))?;
        bridge
            .read_text_file(params)
            .map_err(|error| acp_invalid_params(error.to_string()))
    }

    fn write_text_file(
        &self,
        cwd: &Path,
        _session_id: &str,
        params: &serde_json::Map<String, Value>,
    ) -> Result<Value, RpcError> {
        let bridge = FsBridge::new(cwd)
            .map_err(|error| acp_invalid_params(format!("cannot open session cwd: {error}")))?;
        bridge
            .write_text_file(params)
            .map_err(|error| acp_invalid_params(error.to_string()))
    }
}

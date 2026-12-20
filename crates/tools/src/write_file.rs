use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hermes_config::approval::{ApprovalMode, ApprovalPolicy, UnattendedMode};
use hermes_runtime::{AdapterError, ApprovalDecision};
use saphyr_parser::Parser;
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::lint::{Lint, Toolchain};
use crate::lsp::{LspService, service_for};
use crate::profile_config;
use crate::read_file::{MAX_FILE_BYTES, UNCHANGED_MESSAGE};
use crate::workspace::{Workspace, WorkspaceRead, WorkspaceWrite};

pub fn preflight(arguments: &Value) -> io::Result<()> {
    let (path, content) = validate(arguments)?;
    if is_read_display(content) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Refusing to write internal read_file display text as file content. Strip read_file line-number prefixes or reconstruct the intended file contents before writing.",
        ));
    }
    validate_syntax(&path, content)
}

fn is_read_display(content: &str) -> bool {
    let content = content.trim();
    if content.contains(UNCHANGED_MESSAGE)
        && content.chars().count() <= 2 * UNCHANGED_MESSAGE.chars().count()
    {
        return true;
    }

    let mut lines = 0;
    let mut numbered = 0;
    let mut previous: Option<u64> = None;
    for line in content
        .lines()
        .map(str::trim_start)
        .filter(|line| !line.is_empty())
    {
        lines += 1;
        let Some((prefix, _)) = line.split_once('|') else {
            continue;
        };
        if prefix.is_empty() || !prefix.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(current) = prefix.parse::<u64>() else {
            return false;
        };
        if previous.is_some_and(|prior| prior.checked_add(1) != Some(current)) {
            return false;
        }
        previous = Some(current);
        numbered += 1;
    }
    numbered >= 2 && numbered * 5 >= lines * 3
}

pub fn target(arguments: &Value) -> io::Result<PathBuf> {
    let raw = arguments
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    target_path(raw, true)
}

/// Resolve a workspace-relative file path through the shared denylists.
/// `text_write` also applies the binary-document extension refusal, which
/// upstream skips for entry-level Delete and Move.
pub fn target_path(raw: &str, text_write: bool) -> io::Result<PathBuf> {
    let path = Workspace::relative_path(raw)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("expected a workspace file path"))?;
    let name = name.to_lowercase().replace('ſ', "s");
    if matches!(
        name.as_str(),
        "agents.md"
            | "claude.md"
            | "soul.md"
            | ".cursorrules"
            | ".bashrc"
            | ".bash_profile"
            | ".profile"
            | ".zshenv"
            | ".zprofile"
            | ".zshrc"
            | ".zlogin"
            | ".netrc"
            | "_netrc"
            | ".npmrc"
            | ".pypirc"
            | ".pgpass"
            | ".git-credentials"
    ) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "workspace writes to this filename require additional authorization",
        ));
    }
    if text_write
        && Path::new(raw)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "docx"
                        | "xlsx"
                        | "pptx"
                        | "pdf"
                        | "odt"
                        | "ods"
                        | "epub"
                        | "db"
                        | "sqlite"
                        | "sqlite3"
                )
            })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "workspace writes support UTF-8 text files",
        ));
    }
    Ok(path)
}

fn validate(arguments: &Value) -> io::Result<(PathBuf, &str)> {
    let path = target(arguments)?;
    let content = arguments
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::other("write_file requires text content"))?;
    validate_text(content)?;
    Ok((path, content))
}

pub fn validate_text(content: &str) -> io::Result<()> {
    if content.len() as u64 > MAX_FILE_BYTES || content.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "write_file requires UTF-8 text within the file size limit",
        ));
    }
    Ok(())
}

pub fn validate_syntax(path: &Path, content: &str) -> io::Result<()> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let (format, valid) = match extension.to_ascii_lowercase().as_str() {
        "json" => ("JSON", serde_json::from_str::<IgnoredAny>(content).is_ok()),
        "yaml" | "yml" => (
            "YAML",
            Parser::new_from_str(content)
                .try_for_each(|event| event.map(drop))
                .is_ok(),
        ),
        "toml" => ("TOML", content.parse::<toml::Table>().is_ok()),
        _ => return Ok(()),
    };
    if !valid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("candidate content fails {format} syntax validation"),
        ));
    }
    Ok(())
}

/// Upstream's pre-write capture decision: the union of in-process linters and
/// extensions an active LSP server handles.
pub fn pre_content(workspace: &Workspace, rel: &Path, lsp: Option<&LspService>) -> Option<String> {
    let wanted = crate::lint::wants_pre_content(rel)
        || lsp.is_some_and(|lsp| crate::lint::wants_pre_content_for(rel, lsp));
    if !wanted {
        return None;
    }
    match workspace.read(rel, MAX_FILE_BYTES) {
        Ok(WorkspaceRead::File(snapshot)) => String::from_utf8(snapshot.bytes).ok(),
        _ => None,
    }
}

/// The file's current text when upstream would capture it before a write
/// (`want_pre`: only in-process linted extensions), for the lint delta.
pub fn lint_pre_content(workspace: &Workspace, rel: &Path) -> Option<String> {
    if !crate::lint::wants_pre_content(rel) {
        return None;
    }
    match workspace.read(rel, MAX_FILE_BYTES) {
        Ok(WorkspaceRead::File(snapshot)) => String::from_utf8(snapshot.bytes).ok(),
        _ => None,
    }
}

/// Upstream's post-write `LintResult.to_dict()` (`_check_lint_delta`) for the
/// file now at `resolved`, run through the installed linters.
pub fn lint_result(resolved: &Path, pre: Option<&str>, post: Option<&str>) -> Value {
    crate::lint::check_delta(&crate::lint::Toolchain::system(), resolved, pre, post).to_value()
}

pub fn lint_with(
    tools: &Toolchain,
    resolved: &Path,
    pre: Option<&str>,
    post: Option<&str>,
) -> Lint {
    crate::lint::check_delta(tools, resolved, pre, post)
}

pub fn tools_for(workspace: &Workspace, lsp: &Arc<LspService>) -> Toolchain {
    Toolchain::system()
        .with_cwd(workspace.root_path().to_path_buf())
        .with_lsp(Arc::clone(lsp))
}

pub fn lsp_diagnostics_for_edit(
    lsp: &LspService,
    workspace: &Workspace,
    resolved: &Path,
    lint: &Lint,
    pre: Option<&str>,
    post: Option<&str>,
) -> Option<String> {
    if lint.is_error() {
        return None;
    }
    let block = lsp.diagnostics_for_edit(resolved, pre, post, Some(workspace.root_path()));
    (!block.is_empty()).then_some(block)
}

/// `HERMES_YOLO_MODE` through the profile `.env` and process environment.
pub fn process_yolo() -> bool {
    hermes_config::credentials::get("HERMES_YOLO_MODE").is_some_and(|value| {
        matches!(
            value.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// The approval settings that approve without asking: `HERMES_YOLO_MODE` or
/// `approvals.mode: off`, the first checks of upstream's `_run_approval_gate`.
pub async fn bypasses_prompt(profile: PathBuf) -> bool {
    process_yolo()
        || policy(profile)
            .await
            .is_some_and(|policy| policy.mode == ApprovalMode::Off)
}

async fn policy(profile: PathBuf) -> Option<ApprovalPolicy> {
    tokio::task::spawn_blocking(move || {
        profile_config::read_config(&profile)
            .ok()
            .and_then(|source| ApprovalPolicy::parse(&source).ok())
    })
    .await
    .ok()
    .flatten()
}

/// The `approvals.timeout` of the profile, with upstream's default when unreadable.
pub async fn prompt_timeout(profile: PathBuf) -> std::time::Duration {
    std::time::Duration::from_secs(policy(profile).await.map_or(300, |policy| policy.timeout))
}

/// The non-interactive surface a tool call runs on, which picks the
/// `approvals.*_mode` setting that answers for the absent user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalContext {
    /// `chat -q`: `approvals.single_query_mode`.
    SingleQuery,
    /// api_server, webhook and msgraph_webhook: `approvals.unattended_mode`.
    UnattendedPlatform,
    /// An explicit cron run: `approvals.cron_mode`. Upstream evaluates cron
    /// ahead of a platform marker, so cron wins over an unattended platform.
    Cron,
}

impl ApprovalContext {
    fn mode(self, policy: &ApprovalPolicy) -> UnattendedMode {
        match self {
            Self::SingleQuery => policy.single_query_mode,
            Self::UnattendedPlatform => policy.unattended_mode,
            Self::Cron => policy.cron_mode,
        }
    }
}

/// Resolve a workspace write with the settings upstream's `_run_approval_gate`
/// applies where nobody can answer: `HERMES_YOLO_MODE` or `approvals.mode: off`
/// approve, then the context's mode: `approvals.single_query_mode` (`chat -q`),
/// `approvals.unattended_mode` on an unattended platform such as the API
/// server, or `approvals.cron_mode` for an explicit cron run. Upstream does
/// not gate ordinary workspace writes at all, so this stays fail-closed when
/// none of them applies.
pub async fn approval(profile: PathBuf, context: ApprovalContext) -> ApprovalDecision {
    if bypasses_prompt(profile.clone()).await {
        return ApprovalDecision::Approved;
    }
    match policy(profile).await {
        Some(policy) if context.mode(&policy) == UnattendedMode::Approve => {
            ApprovalDecision::Approved
        }
        _ => ApprovalDecision::Unavailable,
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
    let (path, content) = validate(arguments)?;
    let content = content.to_owned();
    let raw = arguments["path"].as_str().unwrap_or_default().to_owned();
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let tools = tools_for(&workspace, &lsp);
    let started = std::time::Instant::now();
    let result = tokio::task::spawn_blocking(move || {
        let pre = pre_content(&workspace, &path, Some(&lsp));
        match workspace.write_file(&path, content.as_bytes(), MAX_FILE_BYTES, &cancel) {
            Ok(WorkspaceWrite::Written {
                path: resolved,
                bytes_written,
            }) => {
                let _ = started;
                let lint = lint_with(&tools, &resolved, pre.as_deref(), Some(&content));
                let lsp_diagnostics = lsp_diagnostics_for_edit(
                    &lsp,
                    &workspace,
                    &resolved,
                    &lint,
                    pre.as_deref(),
                    Some(&content),
                );
                let mut value = json!({
                    "bytes_written": bytes_written,
                    "dirs_created": true,
                    "verified": true,
                    "resolved_path": resolved,
                    "files_modified": [resolved],
                    "lint": lint.to_value(),
                });
                if let Some(block) = lsp_diagnostics {
                    value["lsp_diagnostics"] = json!(block);
                }
                value
            }
            Ok(WorkspaceWrite::NeedsRead(resolved)) => {
                stale_refusal(&raw, &resolved, "the full current file has not been read")
            }
            Ok(WorkspaceWrite::Stale(resolved)) => stale_refusal(
                &raw,
                &resolved,
                "the file changed since it was read or written",
            ),
            Err(error) => json!({"error": error.to_string()}),
        }
    })
    .await?;
    Ok(result.to_string())
}

fn stale_refusal(raw: &str, resolved: &Path, reason: &str) -> Value {
    json!({
        "error": format!("Refusing to overwrite {raw} because {reason}. Read the complete current file with read_file, merge your change, and retry."),
        "stale_write_blocked": true,
        "path": raw,
        "resolved_path": resolved,
    })
}

/// The tool's model-facing schema.
pub fn definition() -> serde_json::Value {
    serde_json::json!({
        "name": "write_file",
        "description": "Create or replace a UTF-8 text file inside the workspace, including missing parent directories. Replacing an existing file requires a current, complete read or prior write in this task. Workspace writes require approval.",
        "parameters": {
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path relative to the workspace"},
                "content": {"type": "string", "description": "Complete text to write"}
            },
            "required": ["path", "content"]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_structured_syntax_without_interpreting_yaml_tags() {
        for (name, valid, invalid) in [
            ("example.JSON", r#"{"rows":[1,2]}"#, r#"{"rows":NaN}"#),
            (
                "example.yaml",
                "---\nvalue: !Sub 'sample'\n---\nvalue: !Ref Key\n",
                "value: [broken\n",
            ),
            (
                "example.toml",
                "[section]\nvalue = 1\n",
                "[section\nvalue = 1\n",
            ),
        ] {
            assert!(validate_syntax(Path::new(name), valid).is_ok());
            assert!(validate_syntax(Path::new(name), invalid).is_err());
        }
    }

    #[tokio::test]
    async fn write_and_patch_results_carry_a_lint_entry() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let workspace = Arc::new(Workspace::open(&project, &dir.path().join("state")).unwrap());
        let written = invoke(
            workspace.clone(),
            &json!({"path": "a.md", "content": "one\n"}),
        )
        .await
        .unwrap();
        let written: Value = serde_json::from_str(&written).unwrap();
        let expected = json!({"status": "skipped", "message": "No linter for .md files"});
        assert_eq!(written["lint"], expected);
        let patched = crate::patch::invoke(
            workspace,
            &json!({"path": "a.md", "old_string": "one", "new_string": "two"}),
        )
        .await
        .unwrap();
        let patched: Value = serde_json::from_str(&patched).unwrap();
        assert_eq!(patched["lint"], expected, "{patched}");
    }

    #[tokio::test]
    async fn each_context_reads_its_own_mode() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "approvals: {cron_mode: approve}",
        )
        .unwrap();
        let decide = |context| approval(dir.path().to_owned(), context);
        assert_eq!(
            decide(ApprovalContext::Cron).await,
            ApprovalDecision::Approved
        );
        for other in [
            ApprovalContext::SingleQuery,
            ApprovalContext::UnattendedPlatform,
        ] {
            assert_eq!(decide(other).await, ApprovalDecision::Unavailable);
        }
        std::fs::write(
            dir.path().join("config.yaml"),
            "approvals: {single_query_mode: approve, unattended_mode: approve}",
        )
        .unwrap();
        assert_eq!(
            decide(ApprovalContext::Cron).await,
            ApprovalDecision::Unavailable
        );
    }
}

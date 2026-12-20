//! The `lsp_diagnostics` read-only tool: bounded semantic diagnostics for a
//! workspace file through the configured language server over stdio JSON-RPC.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use hermes_runtime::AdapterError;
use serde_json::{Value, json};

use crate::lsp::LspService;
use crate::workspace::Workspace;

pub const TOOL: &str = "lsp_diagnostics";

pub fn path(arguments: &Value) -> io::Result<PathBuf> {
    let path = arguments
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Workspace::relative_path(path)
}

pub fn definition() -> Value {
    json!({
        "name": TOOL,
        "description": "Return language-server semantic diagnostics for a workspace file, bounded by the configured LSP timeout. Reports an empty diagnostic set when the file is clean and a skipped status when no server is available.",
        "parameters": {
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path relative to the workspace"}
            },
            "required": ["path"],
            "additionalProperties": false
        }
    })
}

pub async fn invoke(
    workspace: Arc<Workspace>,
    lsp: Arc<LspService>,
    arguments: &Value,
) -> Result<String, AdapterError> {
    let rel = path(arguments)?;
    let raw = arguments
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let resolved = workspace.resolved_path(&rel);
    let cwd = workspace.root_path().to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        match lsp.diagnostics_for_file(&resolved, Some(&cwd)) {
            Ok(outcome) => {
                let mut value = json!({
                    "status": "ok",
                    "path": raw,
                    "resolved_path": resolved,
                    "diagnostics": outcome.diagnostics,
                });
                if !outcome.report.is_empty() {
                    value["lsp_diagnostics"] = json!(outcome.report);
                    value["report"] = json!(outcome.report);
                }
                value
            }
            Err(error) => {
                let status = if error.to_lowercase().contains("timed out") {
                    "timeout"
                } else if error.starts_with("LSP diagnostics failed") {
                    "error"
                } else {
                    "skipped"
                };
                json!({
                    "status": status,
                    "path": raw,
                    "resolved_path": resolved,
                    "diagnostics": [],
                    "message": error,
                })
            }
        }
    })
    .await?;
    Ok(result.to_string())
}

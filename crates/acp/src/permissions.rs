//! ACP permission bridging: option menus, unique permission cards and outcome mapping.
//!
//! Mirrors upstream `acp_adapter/permissions.py` while keeping the approval prompt injectable for
//! hosts/tests without a live editor connection.

use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use hermes_runtime::approval::PromptChoice;
use serde_json::{Value, json};

static PERMISSION_REQUEST_IDS: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionOption {
    pub option_id: String,
    pub kind: String,
    pub name: String,
}

impl PermissionOption {
    pub fn to_json(&self) -> Value {
        json!({
            "optionId": self.option_id,
            "kind": self.kind,
            "name": self.name,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditApprovalDisplay {
    pub tool_name: String,
    pub path: String,
    pub old_text: Option<String>,
    pub new_text: String,
    /// Original tool arguments serialized as JSON (kept as a string so this struct remains `Eq`).
    pub arguments_json: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionRequest {
    pub session_id: String,
    pub tool_name: Option<String>,
    pub description: String,
    pub command: Option<String>,
    pub allow_permanent: bool,
    pub allow_session: bool,
    pub smart_denied: bool,
    pub edit: Option<EditApprovalDisplay>,
}

impl PermissionRequest {
    pub fn new(session_id: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            tool_name: None,
            description: description.into(),
            command: None,
            allow_permanent: true,
            allow_session: true,
            smart_denied: false,
            edit: None,
        }
    }

    /// Pre-execution file-edit approval request (upstream `build_acp_edit_tool_call`): always the
    /// stable two-option `allow_once` / `deny` menu with `kind: edit` and diff content.
    pub fn edit(
        session_id: impl Into<String>,
        proposal: &hermes_tools::edit_approval::EditProposal,
    ) -> Self {
        let title_path = proposal.path.clone();
        Self {
            session_id: session_id.into(),
            tool_name: Some(proposal.tool_name.clone()),
            description: format!("Approve edit: {title_path}"),
            command: None,
            allow_permanent: false,
            allow_session: false,
            smart_denied: false,
            edit: Some(EditApprovalDisplay {
                tool_name: proposal.tool_name.clone(),
                path: proposal.path.clone(),
                old_text: proposal.old_text.clone(),
                new_text: proposal.new_text.clone(),
                arguments_json: serde_json::to_string(&proposal.arguments)
                    .unwrap_or_else(|_| "{}".to_owned()),
            }),
        }
    }

    pub fn tool_name(mut self, tool_name: impl Into<String>) -> Self {
        self.tool_name = Some(tool_name.into());
        self
    }

    pub fn command(mut self, command: impl Into<String>) -> Self {
        self.command = Some(command.into());
        self
    }

    pub fn allow_permanent(mut self, allow: bool) -> Self {
        self.allow_permanent = allow;
        self
    }

    pub fn allow_session(mut self, allow: bool) -> Self {
        self.allow_session = allow;
        self
    }

    pub fn smart_denied(mut self, denied: bool) -> Self {
        self.smart_denied = denied;
        self
    }

    pub fn once_only(&self) -> bool {
        self.smart_denied || !self.allow_session
    }

    pub fn options(&self) -> Vec<PermissionOption> {
        if self.edit.is_some() {
            return vec![
                PermissionOption {
                    option_id: "allow_once".to_owned(),
                    kind: "allow_once".to_owned(),
                    name: "Allow edit".to_owned(),
                },
                PermissionOption {
                    option_id: "deny".to_owned(),
                    kind: "reject_once".to_owned(),
                    name: "Deny".to_owned(),
                },
            ];
        }
        permission_options(self.allow_permanent, self.allow_session, self.smart_denied)
    }
}

/// Stable option ids, matching upstream `_build_permission_options`.
pub fn permission_options(
    allow_permanent: bool,
    allow_session: bool,
    smart_denied: bool,
) -> Vec<PermissionOption> {
    let once_only = smart_denied || !allow_session;
    let mut options = vec![PermissionOption {
        option_id: "allow_once".to_owned(),
        kind: "allow_once".to_owned(),
        name: "Allow once".to_owned(),
    }];
    if !once_only {
        options.push(PermissionOption {
            option_id: "allow_session".to_owned(),
            kind: "allow_always".to_owned(),
            name: "Allow for session".to_owned(),
        });
        if allow_permanent {
            options.push(PermissionOption {
                option_id: "allow_always".to_owned(),
                kind: "allow_always".to_owned(),
                name: "Allow always".to_owned(),
            });
        }
    }
    options.push(PermissionOption {
        option_id: "deny".to_owned(),
        kind: "reject_once".to_owned(),
        name: "Deny".to_owned(),
    });
    if !once_only {
        options.push(PermissionOption {
            option_id: "deny_always".to_owned(),
            kind: "reject_always".to_owned(),
            name: "Deny always".to_owned(),
        });
    }
    options
}

pub fn next_permission_tool_call_id() -> String {
    format!(
        "perm-check-{}",
        PERMISSION_REQUEST_IDS.fetch_add(1, Ordering::Relaxed)
    )
}

pub fn build_permission_tool_call(request: &PermissionRequest, tool_call_id: &str) -> Value {
    if let Some(edit) = &request.edit {
        let mut raw_input = serde_json::Map::new();
        raw_input.insert("tool".to_owned(), json!(edit.tool_name));
        raw_input.insert(
            "arguments".to_owned(),
            serde_json::from_str(&edit.arguments_json).unwrap_or(Value::Null),
        );
        let mut diff = serde_json::Map::new();
        diff.insert("type".to_owned(), json!("diff"));
        diff.insert("path".to_owned(), json!(edit.path));
        if let Some(old_text) = &edit.old_text {
            diff.insert("oldText".to_owned(), json!(old_text));
        } else {
            diff.insert("oldText".to_owned(), Value::Null);
        }
        diff.insert("newText".to_owned(), json!(edit.new_text));
        return json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": tool_call_id,
            "title": request.description,
            "kind": "edit",
            "status": "pending",
            "content": [Value::Object(diff)],
            "rawInput": Value::Object(raw_input),
        });
    }
    let title = match &request.command {
        Some(command) if !request.description.trim().is_empty() => {
            format!("{}: {command}", request.description)
        }
        Some(command) => command.clone(),
        None if !request.description.trim().is_empty() => request.description.clone(),
        None => request
            .tool_name
            .clone()
            .unwrap_or_else(|| "permission request".to_owned()),
    };
    let content_text = match &request.command {
        Some(command) if !request.description.trim().is_empty() => {
            format!("{}\n$ {command}", request.description)
        }
        Some(command) => format!("$ {command}"),
        None => request.description.clone(),
    };
    let mut raw_input = serde_json::Map::new();
    if let Some(command) = &request.command {
        raw_input.insert("command".to_owned(), json!(command));
        raw_input.insert("description".to_owned(), json!(request.description));
    } else {
        if let Some(tool_name) = &request.tool_name {
            raw_input.insert("tool".to_owned(), json!(tool_name));
        }
        raw_input.insert("description".to_owned(), json!(request.description));
    }
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": tool_call_id,
        "title": title,
        "kind": "execute",
        "status": "pending",
        "content": [{
            "type": "content",
            "content": { "type": "text", "text": content_text },
        }],
        "rawInput": Value::Object(raw_input),
    })
}

/// Params for a server -> client `session/request_permission` request.
pub fn build_request_permission_params(
    request: &PermissionRequest,
    _tool_call_id: &str,
    tool_call: &Value,
) -> Value {
    let options: Vec<Value> = request
        .options()
        .iter()
        .map(PermissionOption::to_json)
        .collect();
    json!({
        "sessionId": request.session_id,
        "toolCall": tool_call,
        "options": options,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionOutcome {
    Selected { option_id: String, kind: String },
    Cancelled,
}

impl PermissionOutcome {
    pub fn selected(option_id: impl Into<String>, kind: impl Into<String>) -> Self {
        Self::Selected {
            option_id: option_id.into(),
            kind: kind.into(),
        }
    }

    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Selected { kind, .. } if kind.starts_with("allow"))
    }
}

/// Parse the JSON-RPC response result of `session/request_permission`.
pub fn parse_permission_response(result: &Value) -> PermissionOutcome {
    let Some(outcome) = result.get("outcome") else {
        return PermissionOutcome::Cancelled;
    };
    let kind = outcome
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if kind != "selected" {
        return PermissionOutcome::Cancelled;
    }
    let option_id = outcome
        .get("optionId")
        .or_else(|| outcome.get("option_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(option_id) = option_id else {
        return PermissionOutcome::Cancelled;
    };
    let kind = match option_id {
        "allow_once" => "allow_once",
        "allow_session" | "allow_always" => "allow_always",
        "deny" => "reject_once",
        "deny_always" => "reject_always",
        _ => "reject_once",
    };
    PermissionOutcome::selected(option_id, kind)
}

/// Map an outcome to the runtime approval choice, enforcing the offered option set.
pub fn map_outcome_to_choice(
    outcome: &PermissionOutcome,
    allowed_option_ids: &[String],
) -> PromptChoice {
    match outcome {
        PermissionOutcome::Cancelled => PromptChoice::Deny,
        PermissionOutcome::Selected { option_id, .. } => {
            if !allowed_option_ids
                .iter()
                .any(|allowed| allowed == option_id)
            {
                return PromptChoice::Deny;
            }
            match option_id.as_str() {
                "allow_once" => PromptChoice::Once,
                "allow_session" => PromptChoice::Session,
                "allow_always" => PromptChoice::Always,
                "deny" | "deny_always" => PromptChoice::Deny,
                _ => PromptChoice::Deny,
            }
        }
    }
}

pub fn close_permission_tool_call(tool_call_id: &str, allowed: bool) -> Value {
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": tool_call_id,
        "status": if allowed { "completed" } else { "failed" },
    })
}

/// Injectable approval prompt used by permission requests when no editor request is used.
#[async_trait]
pub trait ApprovalPrompt: Send + Sync {
    async fn request_permission(&self, request: &PermissionRequest) -> PermissionOutcome;
}

/// Closure-backed approval prompt useful for hosts and deterministic tests.
pub struct FnApprovalPrompt<F>(pub F);

#[async_trait]
impl<F> ApprovalPrompt for FnApprovalPrompt<F>
where
    F: Fn(&PermissionRequest) -> PermissionOutcome + Send + Sync,
{
    async fn request_permission(&self, request: &PermissionRequest) -> PermissionOutcome {
        (self.0)(request)
    }
}

/// Always-cancel prompt (fail-closed default for clients with no human channel).
pub struct CancelApprovalPrompt;

#[async_trait]
impl ApprovalPrompt for CancelApprovalPrompt {
    async fn request_permission(&self, _request: &PermissionRequest) -> PermissionOutcome {
        PermissionOutcome::Cancelled
    }
}

//! The `kanban` toolset: structured model-facing access to the durable Kanban board.
//!
//! Mirrors upstream `tools/kanban_tools.py` + `tools/kanban_tools_schemas.py` with a bounded
//! SQLite store (`hermes_sqlite::kanban`). Lifecycle tools honour the dispatcher worker scope
//! (`HERMES_KANBAN_TASK`/`HERMES_KANBAN_RUN_ID`); `kanban_list` and `kanban_unblock` are
//! orchestrator-only. Every mutation is board-scoped, tenant-scoped, state-machine validated
//! and audited as an event. Attachment blobs are stored under `kanban/attachments/`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use hermes_sqlite::{
    CompleteInput, KanbanActor, KanbanError, KanbanResult, KanbanStore, MAX_ATTACHMENT_BYTES,
    NewTask, ReviewInput, TaskQuery,
};

use crate::kanban_goal::{GoalJudge, UnavailableGoalJudge, enforce_goal_gate_async};
use crate::redact::redact_sensitive_text;

pub const CREATE_TOOL: &str = "kanban_create";
pub const LIST_TOOL: &str = "kanban_list";
pub const SHOW_TOOL: &str = "kanban_show";
pub const COMPLETE_TOOL: &str = "kanban_complete";
pub const BLOCK_TOOL: &str = "kanban_block";
pub const SCHEDULE_TOOL: &str = "kanban_schedule";
pub const REQUEST_REVIEW_TOOL: &str = "kanban_request_review";
pub const REQUEST_CHANGES_TOOL: &str = "kanban_request_changes";
pub const HEARTBEAT_TOOL: &str = "kanban_heartbeat";
pub const COMMENT_TOOL: &str = "kanban_comment";
pub const ATTACH_TOOL: &str = "kanban_attach";
pub const ATTACH_URL_TOOL: &str = "kanban_attach_url";
pub const ATTACHMENTS_TOOL: &str = "kanban_attachments";
pub const UNBLOCK_TOOL: &str = "kanban_unblock";
pub const LINK_TOOL: &str = "kanban_link";

pub const ALL_TOOLS: &[&str] = &[
    SHOW_TOOL,
    LIST_TOOL,
    COMPLETE_TOOL,
    BLOCK_TOOL,
    SCHEDULE_TOOL,
    REQUEST_REVIEW_TOOL,
    REQUEST_CHANGES_TOOL,
    HEARTBEAT_TOOL,
    COMMENT_TOOL,
    ATTACH_TOOL,
    ATTACH_URL_TOOL,
    ATTACHMENTS_TOOL,
    CREATE_TOOL,
    UNBLOCK_TOOL,
    LINK_TOOL,
];

pub const ORCHESTRATOR_TOOLS: &[&str] = &[LIST_TOOL, UNBLOCK_TOOL];
pub const READ_ONLY_TOOLS: &[&str] = &[SHOW_TOOL, LIST_TOOL, ATTACHMENTS_TOOL];

pub const LIST_DEFAULT_LIMIT: usize = 50;
pub const LIST_MAX_LIMIT: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KanbanContext {
    pub board: Option<String>,
    pub actor: KanbanActor,
    pub db_path: Option<PathBuf>,
    pub attachments_root: Option<PathBuf>,
}

impl KanbanContext {
    pub fn from_env(profile: &Path) -> Self {
        let truthy = |variable: &str| {
            std::env::var(variable).ok().is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
        };
        let worker_task = std::env::var("HERMES_KANBAN_TASK")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let tenant = std::env::var("HERMES_TENANT")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let name = std::env::var("HERMES_PROFILE")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                profile
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "worker".to_owned());
        let mut actor = match worker_task {
            Some(task_id) => {
                let run_id = std::env::var("HERMES_KANBAN_RUN_ID")
                    .ok()
                    .and_then(|value| value.trim().parse::<i64>().ok());
                KanbanActor::worker(name, task_id, run_id, tenant)
            }
            None => KanbanActor::operator(name).with_tenant(tenant),
        };
        actor.delegated_child = truthy("HERMES_DELEGATED_CHILD_CONTEXT")
            || truthy("HERMES_DELEGATED_CHILD_PROCESS_CONTEXT");
        let board = std::env::var("HERMES_KANBAN_BOARD")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let db_path = std::env::var("HERMES_KANBAN_DB")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let attachments_root = std::env::var("HERMES_KANBAN_ATTACHMENTS_ROOT")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        Self {
            board,
            actor,
            db_path,
            attachments_root,
        }
    }

    pub fn as_delegated_child(mut self) -> Self {
        self.actor.delegated_child = true;
        self
    }

    pub fn worker_name(&self) -> &str {
        &self.actor.name
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KanbanKind {
    Show,
    List,
    Complete,
    Block,
    Schedule,
    RequestReview,
    RequestChanges,
    Heartbeat,
    Comment,
    Attach,
    AttachUrl,
    Attachments,
    Create,
    Unblock,
    Link,
}

impl KanbanKind {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            SHOW_TOOL => Self::Show,
            LIST_TOOL => Self::List,
            COMPLETE_TOOL => Self::Complete,
            BLOCK_TOOL => Self::Block,
            SCHEDULE_TOOL => Self::Schedule,
            REQUEST_REVIEW_TOOL => Self::RequestReview,
            REQUEST_CHANGES_TOOL => Self::RequestChanges,
            HEARTBEAT_TOOL => Self::Heartbeat,
            COMMENT_TOOL => Self::Comment,
            ATTACH_TOOL => Self::Attach,
            ATTACH_URL_TOOL => Self::AttachUrl,
            ATTACHMENTS_TOOL => Self::Attachments,
            CREATE_TOOL => Self::Create,
            UNBLOCK_TOOL => Self::Unblock,
            LINK_TOOL => Self::Link,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Show => SHOW_TOOL,
            Self::List => LIST_TOOL,
            Self::Complete => COMPLETE_TOOL,
            Self::Block => BLOCK_TOOL,
            Self::Schedule => SCHEDULE_TOOL,
            Self::RequestReview => REQUEST_REVIEW_TOOL,
            Self::RequestChanges => REQUEST_CHANGES_TOOL,
            Self::Heartbeat => HEARTBEAT_TOOL,
            Self::Comment => COMMENT_TOOL,
            Self::Attach => ATTACH_TOOL,
            Self::AttachUrl => ATTACH_URL_TOOL,
            Self::Attachments => ATTACHMENTS_TOOL,
            Self::Create => CREATE_TOOL,
            Self::Unblock => UNBLOCK_TOOL,
            Self::Link => LINK_TOOL,
        }
    }

    pub fn is_read_only(self) -> bool {
        READ_ONLY_TOOLS.contains(&self.name())
    }

    pub fn is_orchestrator_only(self) -> bool {
        ORCHESTRATOR_TOOLS.contains(&self.name())
    }
}

#[derive(Clone)]
pub struct KanbanTool {
    pub kind: KanbanKind,
    pub profile: PathBuf,
    pub context: KanbanContext,
    pub goal_judge: std::sync::Arc<dyn GoalJudge>,
}

impl KanbanTool {
    pub fn new(kind: KanbanKind, profile: PathBuf, context: KanbanContext) -> Self {
        Self {
            kind,
            profile,
            context,
            goal_judge: std::sync::Arc::new(UnavailableGoalJudge),
        }
    }

    pub fn with_goal_judge(mut self, judge: std::sync::Arc<dyn GoalJudge>) -> Self {
        self.goal_judge = judge;
        self
    }

    pub fn definition(&self) -> Value {
        definition(self.kind)
    }

    pub async fn invoke(&self, args: &Value) -> String {
        match self.invoke_inner(args).await {
            Ok(value) => value.to_string(),
            Err(message) => {
                json!({"error": format!("{}: {message}", self.kind.name())}).to_string()
            }
        }
    }

    fn store(&self) -> KanbanResult<KanbanStore> {
        match &self.context.db_path {
            Some(path) => KanbanStore::open_at(path),
            None => KanbanStore::open(&self.profile),
        }
    }

    fn board(&self, args: &Value) -> String {
        args.get("board")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| self.context.board.clone())
            .unwrap_or_else(|| hermes_sqlite::DEFAULT_BOARD.to_owned())
    }

    fn reject_unknown(&self, args: &Value) -> Result<(), String> {
        let object = args
            .as_object()
            .ok_or_else(|| "arguments must be an object".to_owned())?;
        let mut allowed = schema_property_names(self.kind);
        match self.kind {
            KanbanKind::Create => {
                allowed.push("session_id");
                allowed.push("project_id");
            }
            KanbanKind::AttachUrl => allowed.push("title"),
            _ => {}
        }
        let mut unknown: Vec<&str> = object
            .keys()
            .map(String::as_str)
            .filter(|key| !allowed.iter().any(|name| name == key))
            .collect();
        unknown.sort_unstable();
        if !unknown.is_empty() {
            return Err(format!(
                "unknown parameter(s): {}. Valid parameters: {}. Nothing changed.",
                unknown.join(", "),
                {
                    let mut names: Vec<&str> =
                        schema_property_names(self.kind).into_iter().collect();
                    names.sort_unstable();
                    names.join(", ")
                }
            ));
        }
        Ok(())
    }

    fn require_orchestrator(&self, operation: &str) -> Result<(), String> {
        self.context
            .actor
            .deny_delegated(operation)
            .map_err(|error| error.to_string())?;
        if let Some(task_id) = self.context.actor.worker_task.as_deref() {
            return Err(format!(
                "{operation} is orchestrator-only; dispatcher-spawned worker for {task_id} must use the task lifecycle tools on its own card"
            ));
        }
        Ok(())
    }

    fn default_task_id(&self, args: &Value) -> Option<String> {
        if let Some(value) = args
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_owned());
        }
        if self.context.actor.delegated_child {
            return None;
        }
        self.context.actor.worker_task.clone()
    }

    fn require_task_id(&self, args: &Value) -> Result<String, String> {
        if let Some(task_id) = self.default_task_id(args) {
            return Ok(task_id);
        }
        if self.context.actor.worker_task.is_some() || self.context.actor.delegated_child {
            return Err("task_id is required: this session does not own the inherited Kanban task, so it is not a valid default. Pass an explicit task_id.".to_owned());
        }
        Err("task_id is required: this session has no dispatcher-assigned task to default to. Pass an explicit task_id; discover task ids with kanban_list.".to_owned())
    }

    fn expected_run_id(&self) -> Option<i64> {
        if self.context.actor.worker_task.is_some() {
            self.context.actor.worker_run_id
        } else {
            None
        }
    }

    async fn invoke_inner(&self, args: &Value) -> Result<Value, String> {
        self.reject_unknown(args)?;
        if self.kind.is_orchestrator_only() {
            self.require_orchestrator(self.kind.name())?;
        }
        if self.context.actor.delegated_child && !self.kind.is_read_only() {
            return Err(delegated_child_message(self.kind.name()));
        }
        match self.kind {
            KanbanKind::Show => self.show(args),
            KanbanKind::List => self.list(args),
            KanbanKind::Complete => self.complete(args).await,
            KanbanKind::Block => self.block(args),
            KanbanKind::Schedule => self.schedule(args),
            KanbanKind::RequestReview => self.request_review(args).await,
            KanbanKind::RequestChanges => self.request_changes(args),
            KanbanKind::Heartbeat => self.heartbeat(args),
            KanbanKind::Comment => self.comment(args),
            KanbanKind::Attach => self.attach(args),
            KanbanKind::AttachUrl => self.attach_url(args).await,
            KanbanKind::Attachments => self.attachments(args),
            KanbanKind::Create => self.create(args),
            KanbanKind::Unblock => self.unblock(args),
            KanbanKind::Link => self.link(args),
        }
    }

    fn show(&self, args: &Value) -> Result<Value, String> {
        let board = self.board(args);
        let store = self.store().map_err(stringify)?;
        let Some(task_id) = self.default_task_id(args) else {
            return Ok(json!({
                "current_task": null,
                "hint": "No dispatcher-assigned task in this session, so there is no task to show by default. Call kanban_list to see task ids on the board, then kanban_show(task_id=<id>) for full state."
            }));
        };
        let task = store
            .get_task(&board, &self.context.actor, &task_id)
            .map_err(stringify)?;
        let parents = store.parent_ids(&board, &task_id).map_err(stringify)?;
        let unsatisfied = store
            .unsatisfied_parents(&board, &task_id)
            .map_err(stringify)?
            .into_iter()
            .map(|(id, status)| json!({"id": id, "status": status}))
            .collect::<Vec<_>>();
        let children = store.child_ids(&board, &task_id).map_err(stringify)?;
        let comments = store.list_comments(&board, &task_id).map_err(stringify)?;
        let mut events = store.list_events(&board, &task_id).map_err(stringify)?;
        if events.len() > 50 {
            events = events.split_off(events.len() - 50);
        }
        let runs = store.list_runs(&board, &task_id).map_err(stringify)?;
        let attachments = store
            .list_attachments(&board, &self.context.actor, &task_id)
            .map_err(stringify)?;
        let worker_context = store
            .build_worker_context(&board, &self.context.actor, &task_id)
            .map_err(stringify)?;
        Ok(json!({
            "task": task,
            "parents": parents,
            "unsatisfied_parents": unsatisfied,
            "children": children,
            "comments": comments,
            "events": events,
            "runs": runs,
            "attachments": attachments,
            "worker_context": worker_context,
        }))
    }

    fn list(&self, args: &Value) -> Result<Value, String> {
        let board = self.board(args);
        let include_archived = parse_bool(args, "include_archived")?;
        let limit = match args.get("limit") {
            None | Some(Value::Null) => LIST_DEFAULT_LIMIT,
            Some(value) => value
                .as_u64()
                .map(|value| value as usize)
                .or_else(|| {
                    value
                        .as_i64()
                        .filter(|value| *value >= 0)
                        .map(|value| value as usize)
                })
                .ok_or_else(|| "limit must be an integer".to_owned())?,
        };
        if !(1..=LIST_MAX_LIMIT).contains(&limit) {
            return Err(format!("limit must be between 1 and {LIST_MAX_LIMIT}"));
        }
        let status = string_arg(args, "status");
        if let Some(status) = status.as_deref()
            && !hermes_sqlite::VALID_STATUSES.contains(&status)
        {
            return Err(format!(
                "status must be one of {:?}",
                hermes_sqlite::VALID_STATUSES
            ));
        }
        let store = self.store().map_err(stringify)?;
        let promoted = store.recompute_ready(&board).map_err(stringify)?;
        let query = TaskQuery {
            assignee: string_arg(args, "assignee"),
            status,
            tenant: string_arg(args, "tenant"),
            include_archived,
            limit: Some(limit + 1),
        };
        let rows = store
            .list_tasks(&board, &self.context.actor, &query)
            .map_err(stringify)?;
        let truncated = rows.len() > limit;
        let mut tasks = Vec::new();
        for task in rows.into_iter().take(limit) {
            let parents = store.parent_ids(&board, &task.id).map_err(stringify)?;
            let children = store.child_ids(&board, &task.id).map_err(stringify)?;
            let mut value = serde_json::to_value(&task).map_err(|error| error.to_string())?;
            if let Some(object) = value.as_object_mut() {
                object.insert("parents".into(), json!(parents));
                object.insert("children".into(), json!(children));
                object.insert("parent_count".into(), json!(parents.len()));
                object.insert("child_count".into(), json!(children.len()));
            }
            tasks.push(value);
        }
        Ok(json!({
            "tasks": tasks,
            "count": tasks.len(),
            "limit": limit,
            "truncated": truncated,
            "next_limit": if truncated && limit < LIST_MAX_LIMIT { Some((limit * 2).min(LIST_MAX_LIMIT)) } else { None },
            "promoted": promoted,
        }))
    }

    async fn complete(&self, args: &Value) -> Result<Value, String> {
        let task_id = self.require_task_id(args)?;
        let board = self.board(args);
        let summary = redact_opt(string_arg(args, "summary"));
        let result = redact_opt(string_arg(args, "result"));
        if summary.is_none() && result.is_none() {
            return Err("provide at least one of: summary (preferred), result".to_owned());
        }
        let mut metadata = args.get("metadata").cloned();
        if let Some(value) = metadata.as_ref()
            && !value.is_object()
        {
            return Err("metadata must be an object/dict".to_owned());
        }
        let artifacts = string_list(args.get("artifacts"), "artifacts")?;
        if !artifacts.is_empty() {
            metadata = Some(merge_artifacts(metadata, artifacts));
        }
        let metadata = metadata.map(redact_json);
        let created_cards = string_list(args.get("created_cards"), "created_cards")?;
        let store = self.store().map_err(stringify)?;
        let task = store
            .get_task(&board, &self.context.actor, &task_id)
            .map_err(stringify)?;
        let evidence = [summary.as_deref(), result.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n\n");
        enforce_goal_gate_async(&task, self.goal_judge.as_ref(), "completion", &evidence).await?;
        let outcome = store
            .complete_task(
                &board,
                &self.context.actor,
                &task_id,
                CompleteInput {
                    summary,
                    result,
                    metadata,
                    created_cards,
                },
                self.expected_run_id(),
            )
            .map_err(stringify)?;
        Ok(json!({
            "ok": true,
            "task_id": task_id,
            "run_id": outcome.run_id,
            "status": outcome.task.status,
            "attachments": outcome.attachments,
        }))
    }

    fn block(&self, args: &Value) -> Result<Value, String> {
        let task_id = self.require_task_id(args)?;
        let board = self.board(args);
        let reason = require_text(
            args,
            "reason",
            "reason is required — explain what input you need",
        )?;
        let reason = redact_sensitive_text(reason, true);
        let kind = string_arg(args, "kind");
        if let Some(kind) = kind.as_deref()
            && !hermes_sqlite::VALID_BLOCK_KINDS.contains(&kind)
        {
            return Err(format!(
                "kind must be one of {:?} (or omit it)",
                hermes_sqlite::VALID_BLOCK_KINDS
            ));
        }
        let store = self.store().map_err(stringify)?;
        let task = store
            .get_task(&board, &self.context.actor, &task_id)
            .map_err(stringify)?;
        if task.goal_mode && !matches!(kind.as_deref(), Some("dependency" | "needs_input")) {
            return Err(format!(
                "goal_mode tasks can only block with kind in ['dependency', 'needs_input'] (got {:?}). If the task is actually finished or cannot proceed for another reason, call kanban_complete instead.",
                kind
            ));
        }
        let updated = store
            .block_task(
                &board,
                &self.context.actor,
                &task_id,
                Some(&reason),
                kind.as_deref(),
                self.expected_run_id(),
            )
            .map_err(stringify)?;
        let mut payload = json!({
            "ok": true,
            "task_id": task_id,
            "status": updated.status,
            "block_kind": updated.block_kind,
        });
        if kind.as_deref() == Some("dependency")
            && updated.block_kind.as_deref() != Some("dependency")
        {
            payload["requested_kind"] = json!("dependency");
            payload["note"] = json!(
                "kind='dependency' only waits on an incomplete parent; no parent is open, so this was recorded as needs_input (sticky until a human unblocks) instead of parking in todo where the dispatcher would respawn it."
            );
        }
        if let Some(run) = store.latest_run(&board, &task_id).map_err(stringify)? {
            payload["run_id"] = json!(run.id);
        }
        Ok(payload)
    }

    fn schedule(&self, args: &Value) -> Result<Value, String> {
        let task_id = self.require_task_id(args)?;
        let board = self.board(args);
        let reason = match args.get("reason") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => {
                let text = redact_sensitive_text(text.trim(), true);
                (!text.is_empty()).then_some(text)
            }
            Some(_) => return Err("reason must be a string".to_owned()),
        };
        let store = self.store().map_err(stringify)?;
        let task = store
            .get_task(&board, &self.context.actor, &task_id)
            .map_err(stringify)?;
        if task.goal_mode {
            return Err("goal_mode tasks cannot be scheduled: use kanban_block with kind in ['dependency', 'needs_input'] for a genuine external blocker, or kanban_complete so the completion judge can evaluate it.".to_owned());
        }
        let updated = store
            .schedule_task(
                &board,
                &self.context.actor,
                &task_id,
                reason.as_deref(),
                self.expected_run_id(),
            )
            .map_err(stringify)?;
        Ok(json!({
            "ok": true,
            "task_id": task_id,
            "status": updated.status,
            "reason": reason,
        }))
    }

    async fn request_review(&self, args: &Value) -> Result<Value, String> {
        let task_id = self.require_task_id(args)?;
        let board = self.board(args);
        let summary = redact_sensitive_text(
            require_text(
                args,
                "summary",
                "summary is required — describe what was implemented and how it was verified so the reviewer has context",
            )?,
            true,
        );
        let reviewer =
            string_arg(args, "reviewer").map(|value| redact_sensitive_text(&value, true));
        let mut metadata = args.get("metadata").cloned();
        if let Some(value) = metadata.as_ref()
            && !value.is_object()
        {
            return Err("metadata must be an object/dict".to_owned());
        }
        let artifacts = string_list(args.get("artifacts"), "artifacts")?;
        if !artifacts.is_empty() {
            metadata = Some(merge_artifacts(metadata, artifacts));
        }
        let metadata = metadata.map(redact_json);
        let store = self.store().map_err(stringify)?;
        let task = store
            .get_task(&board, &self.context.actor, &task_id)
            .map_err(stringify)?;
        enforce_goal_gate_async(&task, self.goal_judge.as_ref(), "review handoff", &summary)
            .await?;
        let updated = store
            .request_review(
                &board,
                &self.context.actor,
                &task_id,
                ReviewInput {
                    summary,
                    metadata,
                    reviewer,
                },
                self.expected_run_id(),
            )
            .map_err(stringify)?;
        Ok(json!({
            "ok": true,
            "task_id": task_id,
            "status": updated.status,
        }))
    }

    fn request_changes(&self, args: &Value) -> Result<Value, String> {
        let task_id = self.require_task_id(args)?;
        let board = self.board(args);
        let reason = redact_sensitive_text(
            require_text(
                args,
                "reason",
                "reason is required — describe the changes needed",
            )?,
            true,
        );
        let store = self.store().map_err(stringify)?;
        let outcome = store
            .request_changes(
                &board,
                &self.context.actor,
                &task_id,
                &reason,
                self.expected_run_id(),
            )
            .map_err(stringify)?;
        Ok(json!({
            "ok": true,
            "task_id": task_id,
            "status": outcome.task.status,
            "implementer": outcome.implementer,
        }))
    }

    fn heartbeat(&self, args: &Value) -> Result<Value, String> {
        let task_id = self.require_task_id(args)?;
        let board = self.board(args);
        let note = string_arg(args, "note").map(|value| redact_sensitive_text(&value, true));
        let store = self.store().map_err(stringify)?;
        store
            .heartbeat(
                &board,
                &self.context.actor,
                &task_id,
                note.as_deref(),
                self.expected_run_id(),
            )
            .map_err(stringify)?;
        Ok(json!({"ok": true, "task_id": task_id}))
    }

    fn comment(&self, args: &Value) -> Result<Value, String> {
        let Some(task_id) = args
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
        else {
            return Err("task_id is required: comments are per-task and this session has no dispatcher-assigned task to default to. Discover task ids with kanban_list, or pass the task id you mean.".to_owned());
        };
        let board = self.board(args);
        let body = redact_sensitive_text(require_text(args, "body", "body is required")?, true);
        let store = self.store().map_err(stringify)?;
        let comment_id = store
            .add_comment(&board, &self.context.actor, &task_id, &body)
            .map_err(stringify)?;
        Ok(json!({"ok": true, "task_id": task_id, "comment_id": comment_id}))
    }

    fn attach(&self, args: &Value) -> Result<Value, String> {
        let task_id = self.require_task_id(args)?;
        let board = self.board(args);
        let filename = require_text(args, "filename", "filename is required")?;
        let content = require_text(args, "content_base64", "content_base64 is required")?;
        let encoded_len = content
            .bytes()
            .filter(|byte| !byte.is_ascii_whitespace())
            .count();
        if encoded_len > MAX_ATTACHMENT_BYTES.saturating_div(3).saturating_add(1) * 4 {
            return Err(format!(
                "attachment exceeds {} MB limit",
                MAX_ATTACHMENT_BYTES / (1024 * 1024)
            ));
        }
        let data = decode_base64(content)?;
        let content_type = string_arg(args, "content_type");
        let store = self.store().map_err(stringify)?;
        let attachment = store
            .store_attachment_bytes(
                &board,
                &self.context.actor,
                &task_id,
                filename,
                &data,
                content_type.as_deref(),
                self.context.attachments_root.as_deref(),
            )
            .map_err(stringify)?;
        Ok(json!({
            "ok": true,
            "task_id": task_id,
            "attachment_id": attachment.id,
            "size": data.len(),
        }))
    }

    async fn attach_url(&self, args: &Value) -> Result<Value, String> {
        let task_id = self.require_task_id(args)?;
        let board = self.board(args);
        let url = require_text(args, "url", "url is required")?
            .trim()
            .to_owned();
        let filename = string_arg(args, "filename")
            .or_else(|| string_arg(args, "title"))
            .or_else(|| {
                reqwest::Url::parse(&url).ok().map(|parsed| {
                    parsed
                        .path_segments()
                        .and_then(|mut segments| segments.next_back())
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .unwrap_or("download")
                        .to_owned()
                })
            })
            .unwrap_or_else(|| "download".to_owned());
        let content_type_override = string_arg(args, "content_type");
        let (data, fetched_type) = download_url_with_cap(&url, MAX_ATTACHMENT_BYTES)
            .await
            .map_err(|error| error.to_string())?;
        let store = self.store().map_err(stringify)?;
        let attachment = store
            .store_attachment_bytes(
                &board,
                &self.context.actor,
                &task_id,
                &filename,
                &data,
                content_type_override.as_deref().or(fetched_type.as_deref()),
                self.context.attachments_root.as_deref(),
            )
            .map_err(stringify)?;
        Ok(json!({
            "ok": true,
            "task_id": task_id,
            "attachment_id": attachment.id,
            "size": data.len(),
        }))
    }

    fn attachments(&self, args: &Value) -> Result<Value, String> {
        let task_id = self.require_task_id(args)?;
        let board = self.board(args);
        let store = self.store().map_err(stringify)?;
        store
            .get_task(&board, &self.context.actor, &task_id)
            .map_err(stringify)?;
        let attachments = store
            .list_attachments(&board, &self.context.actor, &task_id)
            .map_err(stringify)?;
        Ok(json!({"ok": true, "task_id": task_id, "attachments": attachments}))
    }

    fn create(&self, args: &Value) -> Result<Value, String> {
        let board = self.board(args);
        let title = redact_sensitive_text(require_text(args, "title", "title is required")?, true);
        let assignee = string_arg(args, "assignee").ok_or_else(|| {
            "assignee is required — name the profile that should execute this task".to_owned()
        })?;
        let body = string_arg(args, "body").map(|value| redact_sensitive_text(&value, true));
        let parents = string_list(args.get("parents"), "parents")?;
        let skills = string_list(args.get("skills"), "skills")?;
        let triage = parse_bool(args, "triage")?;
        let goal_mode = parse_bool(args, "goal_mode")?;
        let tenant = string_arg(args, "tenant");
        let priority = match args.get("priority") {
            None | Some(Value::Null) => 0,
            Some(value) => value
                .as_i64()
                .ok_or_else(|| "priority must be an integer".to_owned())?,
        };
        let max_runtime_seconds = optional_i64(args, "max_runtime_seconds")?;
        let goal_max_turns = optional_i64(args, "goal_max_turns")?;
        let model = string_arg(args, "model");
        let provider = string_arg(args, "provider");
        if provider.is_some() && model.is_none() {
            return Err("'provider' requires 'model' to be set as well".to_owned());
        }
        let initial_status =
            string_arg(args, "initial_status").unwrap_or_else(|| "running".to_owned());
        if !matches!(initial_status.as_str(), "running" | "blocked") {
            return Err("initial_status must be one of ['blocked', 'running']".to_owned());
        }
        let workspace_kind = string_arg(args, "workspace_kind");
        let workspace_path = string_arg(args, "workspace_path");
        let project = string_arg(args, "project").or_else(|| string_arg(args, "project_id"));
        let store = self.store().map_err(stringify)?;
        let outcome = store
            .create_task(
                &board,
                &self.context.actor,
                NewTask {
                    title,
                    body,
                    assignee,
                    parents,
                    tenant,
                    priority,
                    workspace_kind,
                    workspace_path,
                    idempotency_key: string_arg(args, "idempotency_key"),
                    initial_status: Some(initial_status),
                    triage,
                    skills,
                    model_override: model,
                    provider_override: provider,
                    goal_mode,
                    goal_max_turns,
                    completion_contract: string_arg(args, "completion_contract"),
                    session_id: string_arg(args, "session_id"),
                    creator_task_id: self.context.actor.worker_task.clone(),
                    project_id: project,
                    max_runtime_seconds,
                },
            )
            .map_err(stringify)?;
        let task = outcome.task;
        Ok(json!({
            "ok": true,
            "task_id": task.id,
            "status": task.status,
            "workspace_kind": task.workspace_kind,
            "workspace_path": task.workspace_path,
            "project_id": task.project_id,
            "gated": outcome.gated_by.is_some(),
            "gated_by": outcome.gated_by,
            "subscribed": false,
            "created": outcome.created,
        }))
    }

    fn unblock(&self, args: &Value) -> Result<Value, String> {
        let board = self.board(args);
        let task_id = require_text(args, "task_id", "task_id is required")?
            .trim()
            .to_owned();
        let store = self.store().map_err(stringify)?;
        let task = store
            .unblock_task(&board, &self.context.actor, &task_id)
            .map_err(stringify)?;
        Ok(json!({"ok": true, "task_id": task_id, "status": task.status}))
    }

    fn link(&self, args: &Value) -> Result<Value, String> {
        let board = self.board(args);
        let parent_id = require_text(
            args,
            "parent_id",
            "both parent_id and child_id are required",
        )?
        .trim()
        .to_owned();
        let child_id = require_text(args, "child_id", "both parent_id and child_id are required")?
            .trim()
            .to_owned();
        let store = self.store().map_err(stringify)?;
        let gated = store
            .link_tasks(&board, &self.context.actor, &parent_id, &child_id)
            .map_err(stringify)?;
        let mut payload = json!({
            "ok": true,
            "parent_id": parent_id,
            "child_id": child_id,
            "gated": gated,
        });
        if gated {
            payload["gated_by"] = json!(parent_id);
        }
        Ok(payload)
    }
}

fn delegated_child_message(operation: &str) -> String {
    format!(
        "{operation} refused: delegate_task child agents are not Kanban run owners. Return findings to the parent agent; the dispatcher worker or an explicitly configured Kanban orchestrator must perform board mutations."
    )
}

fn stringify(error: KanbanError) -> String {
    error.to_string()
}

fn schema_property_names(kind: KanbanKind) -> Vec<&'static str> {
    match kind {
        KanbanKind::Show => vec!["task_id", "board"],
        KanbanKind::List => vec![
            "assignee",
            "status",
            "tenant",
            "include_archived",
            "limit",
            "board",
        ],
        KanbanKind::Complete => vec![
            "task_id",
            "summary",
            "metadata",
            "result",
            "created_cards",
            "artifacts",
            "board",
        ],
        KanbanKind::Block => vec!["task_id", "reason", "kind", "board"],
        KanbanKind::Schedule => vec!["task_id", "reason", "board"],
        KanbanKind::RequestReview => vec![
            "task_id",
            "summary",
            "reviewer",
            "metadata",
            "artifacts",
            "board",
        ],
        KanbanKind::RequestChanges => vec!["task_id", "reason", "board"],
        KanbanKind::Heartbeat => vec!["task_id", "note", "board"],
        KanbanKind::Comment => vec!["task_id", "body", "board"],
        KanbanKind::Attach => vec![
            "task_id",
            "filename",
            "content_base64",
            "content_type",
            "board",
        ],
        KanbanKind::AttachUrl => vec!["task_id", "url", "filename", "content_type", "board"],
        KanbanKind::Attachments => vec!["task_id", "board"],
        KanbanKind::Create => vec![
            "title",
            "assignee",
            "body",
            "parents",
            "tenant",
            "priority",
            "workspace_kind",
            "workspace_path",
            "project",
            "triage",
            "idempotency_key",
            "max_runtime_seconds",
            "initial_status",
            "skills",
            "goal_mode",
            "completion_contract",
            "goal_max_turns",
            "model",
            "provider",
            "board",
        ],
        KanbanKind::Unblock => vec!["task_id", "board"],
        KanbanKind::Link => vec!["parent_id", "child_id", "board"],
    }
}

pub fn definition(kind: KanbanKind) -> Value {
    let task_desc = "Task id. If omitted, defaults to HERMES_KANBAN_TASK from the env — the task the dispatcher spawned you to work on. That default only exists for a dispatcher-spawned worker; any other caller has no default and must pass an explicit task_id (use kanban_list to discover ids).";
    fn build(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
        let mut props = properties;
        if let Some(object) = props.as_object_mut() {
            object.insert(
                "board".to_owned(),
                json!({"type": "string", "description": "Kanban board slug to target. When omitted, uses HERMES_KANBAN_BOARD or the 'default' board."}),
            );
        }
        json!({
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": props,
                "required": required,
            }
        })
    }
    match kind {
        KanbanKind::Show => build(
            SHOW_TOOL,
            "Read a task's full state: body, assignee, parent handoffs, attempts, comments, attachments, recent events and a pre-formatted worker_context. Use this to (re)orient before starting work, especially on retries. Outside a dispatcher-spawned worker there is no default task: a bare call returns a pointer to kanban_list instead of task state.",
            json!({
                "task_id": {"type": "string", "description": task_desc},
            }),
            &[],
        ),
        KanbanKind::List => build(
            LIST_TOOL,
            "List Kanban task summaries so an orchestrator can discover work to route. Supports assignee, status, tenant, include_archived and limit filters. Bounded with truncation metadata. Recomputes ready tasks before listing. Orchestrator-only — dispatcher-spawned task workers never see this tool.",
            json!({
                "assignee": {"type": "string", "description": "Optional assignee/profile filter."},
                "status": {"type": "string", "enum": hermes_sqlite::VALID_STATUSES, "description": "Optional task status filter."},
                "tenant": {"type": "string", "description": "Optional tenant namespace filter."},
                "include_archived": {"type": "boolean", "description": "Include archived tasks.", "default": false},
                "limit": {"type": "integer", "description": "Maximum rows to return.", "default": LIST_DEFAULT_LIMIT, "maximum": LIST_MAX_LIMIT},
            }),
            &[],
        ),
        KanbanKind::Complete => build(
            COMPLETE_TOOL,
            "Mark your current task done with a structured handoff for others. Prefer summary; put machine-readable facts in metadata. At least one of summary or result is required. List created task ids in created_cards (verified against this worker's cards) and deliverable absolute paths in artifacts (registered as durable task attachments).",
            json!({
                "task_id": {"type": "string", "description": task_desc},
                "summary": {"type": "string", "description": "Human-readable handoff, 1-3 sentences."},
                "metadata": {"type": "object", "description": "Free-form structured facts about this attempt."},
                "result": {"type": "string", "description": "Short result log line (legacy field, maps to task.result)."},
                "created_cards": {"type": "array", "items": {"type": "string"}, "description": "Task ids created via kanban_create during this run."},
                "artifacts": {"type": "array", "items": {"type": "string"}, "description": "Absolute paths to deliverable files produced during this run."},
            }),
            &[],
        ),
        KanbanKind::Block => build(
            BLOCK_TOOL,
            "Stop work on this task and route it according to WHY you're stuck: 'dependency' waits for an incomplete parent, 'needs_input' needs a human, 'capability' is a hard wall, or 'transient' may clear. reason is shown to the human on the board.",
            json!({
                "task_id": {"type": "string", "description": task_desc},
                "reason": {"type": "string", "description": "What you need answered or what stopped you, in one or two sentences."},
                "kind": {"type": "string", "enum": hermes_sqlite::VALID_BLOCK_KINDS, "description": "Why you're blocked."},
            }),
            &["reason"],
        ),
        KanbanKind::Schedule => build(
            SCHEDULE_TOOL,
            "Park your task as 'scheduled' while it waits for a time or external event. Ends the current run and makes the task non-dispatchable until an orchestrator unblocks it. Put any wake-up marker such as SCHEDULED_UNTIL=<ISO8601> in reason.",
            json!({
                "task_id": {"type": "string", "description": task_desc},
                "reason": {"type": "string", "description": "Optional reason or machine-readable wake-up marker."},
            }),
            &[],
        ),
        KanbanKind::RequestReview => build(
            REQUEST_REVIEW_TOOL,
            "Hand a finished, self-verified task to a human or reviewer before it is done. Moves the task to 'review'. Use this instead of blocking with a free-form review-required reason.",
            json!({
                "task_id": {"type": "string", "description": task_desc},
                "summary": {"type": "string", "description": "What was implemented and how it was verified."},
                "reviewer": {"type": "string", "description": "Optional reviewer profile to reassign the task to."},
                "metadata": {"type": "object", "description": "Optional structured handoff facts."},
                "artifacts": {"type": "array", "items": {"type": "string"}, "description": "Absolute paths to deliverable files this handoff names."},
            }),
            &["summary"],
        ),
        KanbanKind::RequestChanges => build(
            REQUEST_CHANGES_TOOL,
            "Reviewer verdict: send a review-claimed task back to its implementer with required changes. Closes the review run, reapplies parent gating and requeues the task.",
            json!({
                "task_id": {"type": "string", "description": task_desc},
                "reason": {"type": "string", "description": "Specific, actionable changes the implementer must make."},
            }),
            &["reason"],
        ),
        KanbanKind::Heartbeat => build(
            HEARTBEAT_TOOL,
            "Signal you're still alive during a long operation. Extends the claim and records a heartbeat event. Pure side effect — no work changes.",
            json!({
                "task_id": {"type": "string", "description": task_desc},
                "note": {"type": "string", "description": "Optional short note describing current progress."},
            }),
            &[],
        ),
        KanbanKind::Comment => build(
            COMMENT_TOOL,
            "Append a comment to a task's thread. Use for durable notes that outlive this run. The author is derived from runtime identity, never caller arguments.",
            json!({
                "task_id": {"type": "string", "description": "Task id. Required (may be your own task or another's — comment threads are per-task)."},
                "body": {"type": "string", "description": "Markdown-supported comment body."},
            }),
            &["task_id", "body"],
        ),
        KanbanKind::Attach => build(
            ATTACH_TOOL,
            "Attach a file to a task by passing its bytes inline (base64). Capped at 25 MB. Prefer kanban_attach_url when you only have a URL.",
            json!({
                "task_id": {"type": "string", "description": task_desc},
                "filename": {"type": "string", "description": "File name to store it under (directory components are stripped)."},
                "content_base64": {"type": "string", "description": "The file contents, base64-encoded. Max 25 MB decoded."},
                "content_type": {"type": "string", "description": "Optional MIME type."},
            }),
            &["filename", "content_base64"],
        ),
        KanbanKind::AttachUrl => build(
            ATTACH_URL_TOOL,
            "Attach a file to a task by URL (downloaded server-side, max 25 MB). Only http/https URLs are accepted; private/loopback targets are blocked by SSRF protection.",
            json!({
                "task_id": {"type": "string", "description": task_desc},
                "url": {"type": "string", "description": "http(s) URL to fetch and store."},
                "filename": {"type": "string", "description": "Optional name to store it under. Defaults to the URL path's leaf component."},
                "content_type": {"type": "string", "description": "Optional MIME type override."},
            }),
            &["url"],
        ),
        KanbanKind::Attachments => build(
            ATTACHMENTS_TOOL,
            "List a task's attached files with the absolute on-disk path you can read. Rows carry id, filename, content_type, size and uploader.",
            json!({
                "task_id": {"type": "string", "description": task_desc},
            }),
            &[],
        ),
        KanbanKind::Create => build(
            CREATE_TOOL,
            "Create a kanban task, optionally a child of existing tasks via parents. Used by orchestrator workers to fan out work. The new task stays in todo until every parent is done, then promotes to ready.",
            json!({
                "title": {"type": "string", "description": "Short task title (required)."},
                "assignee": {"type": "string", "description": "Profile name that should execute this task. Required."},
                "body": {"type": "string", "description": "Opening post: full spec, acceptance criteria, links."},
                "parents": {"type": "array", "items": {"type": "string"}, "description": "Parent task ids. The new task stays in todo until every parent reaches done/archived."},
                "tenant": {"type": "string", "description": "Optional namespace for multi-project isolation. Defaults to HERMES_TENANT."},
                "priority": {"type": "integer", "description": "Dispatcher tiebreaker. Higher = picked sooner."},
                "workspace_kind": {"type": "string", "enum": ["scratch", "dir", "worktree"], "description": "Workspace flavor."},
                "workspace_path": {"type": "string", "description": "Absolute path for dir or worktree workspace."},
                "project": {"type": "string", "description": "Optional project id or slug to link the task to."},
                "triage": {"type": "boolean", "description": "If true, task lands in triage instead of todo."},
                "idempotency_key": {"type": "string", "description": "Return an existing non-archived task with this key instead of creating a duplicate."},
                "max_runtime_seconds": {"type": "integer", "description": "Per-task runtime cap."},
                "initial_status": {"type": "string", "enum": ["running", "blocked"], "description": "Initial card status.", "default": "running"},
                "skills": {"type": "array", "items": {"type": "string"}, "description": "Skill names to force-load into the dispatched worker."},
                "goal_mode": {"type": "boolean", "description": "Run the worker in a goal loop.", "default": false},
                "completion_contract": {"type": "string", "description": "Completion contract for the card.", "default": "local-only"},
                "goal_max_turns": {"type": "integer", "description": "Turn budget for goal_mode workers."},
                "model": {"type": "string", "description": "Pin the dispatched worker to this model."},
                "provider": {"type": "string", "description": "Provider the model belongs to. Requires model."},
            }),
            &["title", "assignee"],
        ),
        KanbanKind::Unblock => build(
            UNBLOCK_TOOL,
            "Unblock a Kanban task. It moves to ready when all parents are done, or todo while any parent remains open. Orchestrator-only — dispatcher-spawned task workers never see this tool.",
            json!({
                "task_id": {"type": "string", "description": "Blocked task id to move to ready or parent-gated todo."},
            }),
            &["task_id"],
        ),
        KanbanKind::Link => build(
            LINK_TOOL,
            "Add a parent→child dependency edge after both tasks already exist. The child won't promote to ready until all parents are done. Cycles and self-links are rejected. A running child is rejected unless its own active worker links its card using its run proof.",
            json!({
                "parent_id": {"type": "string", "description": "Parent task id."},
                "child_id": {"type": "string", "description": "Child task id."},
            }),
            &["parent_id", "child_id"],
        ),
    }
}

fn string_arg(args: &Value, name: &str) -> Option<String> {
    args.get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn require_text<'a>(args: &'a Value, name: &str, message: &str) -> Result<&'a str, String> {
    match args.get(name).and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => Ok(value),
        _ => Err(message.to_owned()),
    }
}

fn parse_bool(args: &Value, name: &str) -> Result<bool, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(true),
            "false" | "0" | "no" => Ok(false),
            _ => Err(format!("{name} must be a boolean or 'true'/'false'")),
        },
        Some(Value::Number(number)) => Ok(number.as_i64().is_some_and(|value| value != 0)),
        Some(_) => Err(format!("{name} must be a boolean or 'true'/'false'")),
    }
}

fn optional_i64(args: &Value, name: &str) -> Result<Option<i64>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("{name} must be an integer")),
    }
}

fn string_list(value: Option<&Value>, name: &str) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let values = match value {
        Value::String(text) => vec![text.clone()],
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{name} must be a list of strings"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(format!("{name} must be a list of strings")),
    };
    let mut cleaned = Vec::new();
    for item in values {
        let item = item.trim();
        if !item.is_empty() && !cleaned.iter().any(|existing| existing == item) {
            cleaned.push(item.to_owned());
        }
    }
    Ok(cleaned)
}

fn redact_opt(value: Option<String>) -> Option<String> {
    value
        .map(|value| redact_sensitive_text(&value, true))
        .filter(|value| !value.trim().is_empty())
}

fn redact_json(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact_sensitive_text(&text, true)),
        Value::Array(items) => Value::Array(items.into_iter().map(redact_json).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, redact_json(value)))
                .collect(),
        ),
        other => other,
    }
}

fn merge_artifacts(mut metadata: Option<Value>, artifacts: Vec<String>) -> Value {
    let object = metadata
        .get_or_insert_with(|| json!({}))
        .as_object_mut()
        .expect("metadata validated as an object");
    let mut merged = object
        .get("artifacts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    for artifact in artifacts {
        if !merged.iter().any(|existing| existing == &artifact) {
            merged.push(artifact);
        }
    }
    object.insert("artifacts".into(), json!(merged));
    metadata.expect("metadata initialized")
}

#[allow(clippy::chunks_exact_to_as_chunks)]
fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let filtered: Vec<u8> = input
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if !filtered.len().is_multiple_of(4) {
        return Err("content_base64 is not valid base64: invalid length".to_owned());
    }
    let value = |byte: u8| -> Option<u8> {
        Some(match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let mut output = Vec::with_capacity(filtered.len() / 4 * 3);
    for (index, chunk) in filtered.chunks_exact(4).enumerate() {
        let last = index + 1 == filtered.len() / 4;
        let pad = chunk.iter().filter(|byte| **byte == b'=').count();
        if pad > 2 || (!last && pad > 0) || chunk[..4 - pad].contains(&b'=') {
            return Err("content_base64 is not valid base64: misplaced padding".to_owned());
        }
        let a = value(chunk[0]).ok_or_else(|| "content_base64 is not valid base64".to_owned())?;
        let b = value(chunk[1]).ok_or_else(|| "content_base64 is not valid base64".to_owned())?;
        let c = if pad < 2 {
            value(chunk[2]).ok_or_else(|| "content_base64 is not valid base64".to_owned())?
        } else {
            0
        };
        let d = if pad < 1 {
            value(chunk[3]).ok_or_else(|| "content_base64 is not valid base64".to_owned())?
        } else {
            0
        };
        output.push((a << 2) | (b >> 4));
        if pad < 2 {
            output.push((b << 4) | (c >> 2));
        }
        if pad < 1 {
            output.push((c << 6) | d);
        }
    }
    Ok(output)
}

const MAX_ATTACH_URL_REDIRECTS: usize = 5;

async fn download_url_with_cap(
    url: &str,
    max_bytes: usize,
) -> Result<(Vec<u8>, Option<String>), String> {
    let client = crate::web::safety::pinned_client_builder(false, &[])
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("failed to build HTTP client: {error}"))?;
    let mut current = reqwest::Url::parse(url).map_err(|error| format!("invalid URL: {error}"))?;
    for _ in 0..=MAX_ATTACH_URL_REDIRECTS {
        let scheme = current.scheme().to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(format!(
                "unsupported URL scheme {scheme:?}; only http/https are allowed"
            ));
        }
        let href = current.as_str();
        if !crate::web::safety::is_safe_url(href, false, &[]).await {
            return Err(format!(
                "URL blocked by SSRF protection (private/internal address): {href}"
            ));
        }
        let response = client
            .get(current.clone())
            .header(reqwest::header::USER_AGENT, "hermes-kanban/attach")
            .send()
            .await
            .map_err(|error| format!("failed to fetch {href}: {error}"))?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| format!("redirect without Location header from {href}"))?;
            current = current
                .join(location)
                .map_err(|error| format!("invalid redirect from {href}: {error}"))?;
            continue;
        }
        if !response.status().is_success() {
            return Err(format!(
                "fetch {href} failed with status {}",
                response.status()
            ));
        }
        if let Some(length) = response.content_length()
            && length as usize > max_bytes
        {
            return Err(format!(
                "attachment exceeds {} MB limit",
                max_bytes / (1024 * 1024)
            ));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let mut response = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| format!("failed to read {href}: {error}"))?
        {
            if bytes.len().saturating_add(chunk.len()) > max_bytes {
                return Err(format!(
                    "attachment exceeds {} MB limit",
                    max_bytes / (1024 * 1024)
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok((bytes, content_type));
    }
    Err(format!("too many redirects fetching {url}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decodes_and_rejects_invalid() {
        assert_eq!(decode_base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(decode_base64("").unwrap(), b"");
        assert!(decode_base64("abc").is_err());
        assert!(decode_base64("!!!!").is_err());
    }

    #[test]
    fn definitions_include_board_on_every_tool() {
        for name in ALL_TOOLS {
            let kind = KanbanKind::from_name(name).unwrap();
            let definition = definition(kind);
            assert_eq!(definition["name"], *name);
            assert!(
                definition["parameters"]["properties"]
                    .get("board")
                    .is_some()
            );
        }
    }

    #[test]
    fn tool_classification_matches_readonly_and_orchestrator_lists() {
        assert!(KanbanKind::Show.is_read_only());
        assert!(KanbanKind::List.is_read_only());
        assert!(!KanbanKind::Create.is_read_only());
        assert!(KanbanKind::List.is_orchestrator_only());
        assert!(KanbanKind::Unblock.is_orchestrator_only());
        assert!(!KanbanKind::Complete.is_orchestrator_only());
    }
}

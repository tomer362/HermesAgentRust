//! Shared `delegate_task` host: constructs bounded children on the inherited or pinned
//! provider/model route, with scoped toolsets, a fresh workspace view, a durable child
//! session carrying lineage markers, and summary spill files.
//!
//! The CLI and gateway both install [`DelegationHost`] into [`crate::Tools`], so the
//! runtime in `hermes-runtime::subagent` stays independent of provider/tool construction.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_config::delegation::DelegationConfig;
use hermes_config::model::ModelConfig;
use hermes_contracts::SessionId;
use hermes_providers::delegation::ParentRoute;
use hermes_providers::{ApiMode, ChatModel, FixtureDelegation, FixtureModel, resolve_child_model};
use hermes_runtime::AdapterError;
use hermes_runtime::compaction::CompactionPolicy;
use hermes_runtime::subagent::{
    ChildAgent, ChildRequest, DelegationLimits, SubagentHost, SubagentRole,
};
use hermes_sqlite::SqliteSession;
use serde_json::{Value, json};

use crate::dispatcher::Tools;
use crate::profile_config::read_config;
use crate::registry::Toolset;
use crate::terminal::background::Registry as BackgroundRegistry;
use crate::workspace::Workspace;
use crate::write_file::ApprovalContext;

pub mod worktree;
use worktree::{GitWorktreeIsolator, WorktreeIsolator, WorktreeStore, build_worktree_context_note};

/// Everything the host needs from the calling surface (CLI, gateway, cron).
pub struct DelegationHostOptions {
    pub profile: PathBuf,
    pub workspace_root: Option<PathBuf>,
    pub workspace_state: PathBuf,
    pub toolsets: Vec<Toolset>,
    /// The parent's connected MCP tools; children share the same servers.
    pub mcp_tools: Vec<crate::mcp::McpTool>,
    pub depth: u32,
    pub parent_session_id: Option<String>,
    pub parent_model: String,
    pub parent_provider: Option<String>,
    pub parent_base_url: String,
    pub parent_mode: ApiMode,
    pub parent_api_key: Option<String>,
    /// Present in fixture-scripted sessions: child models draw from this schedule.
    pub fixture: Option<FixtureDelegation>,
    pub compaction: Option<CompactionPolicy>,
    /// Parent approval context inherited by children (non-interactive: deny unless the
    /// inherited mode approves or `delegation.subagent_auto_approve` is enabled).
    pub approval_context: ApprovalContext,
    /// Shared parent process registry view so child background processes can be handed off
    /// to the parent and teardown can account orphans.
    pub process_registry: Option<BackgroundRegistry>,
    /// Lifecycle hooks for `subagent_start` / `subagent_stop` (the profile's shared hook chain).
    pub hooks: Option<Arc<dyn hermes_runtime::TurnHooks>>,
}

pub struct DelegationHost {
    profile: PathBuf,
    workspace_root: Option<PathBuf>,
    workspace_state: PathBuf,
    toolsets: Vec<Toolset>,
    mcp_tools: Vec<crate::mcp::McpTool>,
    depth: u32,
    parent_session_id: Mutex<Option<String>>,
    parent_model: String,
    parent_provider: Option<String>,
    parent_base_url: String,
    parent_mode: ApiMode,
    parent_api_key: Option<String>,
    fixture: Option<FixtureDelegation>,
    compaction: Option<CompactionPolicy>,
    approval_context: ApprovalContext,
    process_registry: Option<BackgroundRegistry>,
    process_parent: Mutex<(String, String)>,
    setup_lock: tokio::sync::Mutex<()>,
    background_enabled: AtomicBool,
    worktree_isolator: Option<Arc<dyn WorktreeIsolator>>,
    worktrees: WorktreeStore,
    hooks: Option<Arc<dyn hermes_runtime::TurnHooks>>,
    parent_turn_id: String,
    parent_subagent_id: String,
}

impl DelegationHost {
    pub fn new(options: DelegationHostOptions) -> Self {
        Self {
            profile: options.profile,
            workspace_root: options.workspace_root,
            workspace_state: options.workspace_state,
            toolsets: options.toolsets,
            mcp_tools: options.mcp_tools,
            depth: options.depth,
            parent_session_id: Mutex::new(options.parent_session_id),
            parent_model: options.parent_model,
            parent_provider: options.parent_provider,
            parent_base_url: options.parent_base_url,
            parent_mode: options.parent_mode,
            parent_api_key: options.parent_api_key,
            fixture: options.fixture,
            compaction: options.compaction,
            approval_context: options.approval_context,
            process_registry: options.process_registry,
            process_parent: Mutex::new((String::new(), String::new())),
            setup_lock: tokio::sync::Mutex::new(()),
            background_enabled: AtomicBool::new(false),
            worktree_isolator: None,
            worktrees: WorktreeStore::default(),
            hooks: options.hooks,
            parent_turn_id: String::new(),
            parent_subagent_id: String::new(),
        }
    }

    /// Inject an alternate worktree isolation backend (tests/embedders).
    pub fn with_worktree_isolator(mut self, isolator: Arc<dyn WorktreeIsolator>) -> Self {
        self.worktree_isolator = Some(isolator);
        self
    }
}

/// Force-redact plugin-facing `subagent_stop` content (`child_summary` and tool-input targets)
/// because plugin callbacks leave the Hermes process.
fn redact_subagent_hook_payload(name: &str, payload: Value) -> Value {
    if name != "subagent_stop" {
        return payload;
    }
    fn redact(value: &Value) -> Value {
        match value {
            Value::String(text) => json!(crate::redact::redact_sensitive_text(text, true)),
            Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
            Value::Object(object) => Value::Object(
                object
                    .iter()
                    .map(|(key, item)| {
                        let key = crate::redact::redact_sensitive_text(key, true);
                        (key, redact(item))
                    })
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    match payload {
        Value::Object(mut object) => {
            if let Some(summary) = object.get("child_summary") {
                object.insert("child_summary".to_owned(), redact(summary));
            }
            if let Some(history) = object.get("tool_call_history") {
                object.insert("tool_call_history".to_owned(), redact(history));
            }
            Value::Object(object)
        }
        other => other,
    }
}

pub fn limits_from_config(config: &DelegationConfig) -> DelegationLimits {
    DelegationLimits {
        max_iterations: config.max_iterations,
        max_concurrent_children: config.max_concurrent_children,
        max_spawn_depth: config.max_spawn_depth,
        orchestrator_enabled: config.orchestrator_enabled,
        child_timeout: config.child_timeout_seconds.map(Duration::from_secs_f64),
        max_summary_chars: config.max_summary_chars,
        independent_completions: config.independent_completions,
    }
}

fn load_config(profile: &Path) -> DelegationConfig {
    read_config(profile)
        .ok()
        .and_then(|source| DelegationConfig::parse_for_profile(profile, &source).ok())
        .unwrap_or_default()
}

/// Child toolsets: inherits the parent's selection minus blocked toolsets; an
/// orchestrator child gets `delegation` back while depth remains.
pub fn child_toolsets(parent: &[Toolset], role: SubagentRole) -> Vec<Toolset> {
    let blocked = [
        Toolset::DELEGATION,
        Toolset::CLARIFY,
        Toolset::MEMORY,
        Toolset::CRONJOB,
        Toolset::KANBAN,
        Toolset::MESSAGING,
        Toolset::PROJECT,
    ];
    let mut selected: Vec<Toolset> = parent
        .iter()
        .copied()
        .filter(|toolset| !blocked.contains(toolset))
        .collect();
    if role == SubagentRole::Orchestrator {
        selected.push(Toolset::DELEGATION);
    }
    selected.dedup();
    selected
}

#[async_trait]
impl SubagentHost for DelegationHost {
    fn limits(&self) -> DelegationLimits {
        limits_from_config(&load_config(&self.profile))
    }

    fn depth(&self) -> u32 {
        self.depth
    }

    fn parent_session_id(&self) -> Option<String> {
        self.parent_session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn parent_model(&self) -> Option<String> {
        Some(self.parent_model.clone())
    }

    fn workspace_path(&self) -> Option<String> {
        self.workspace_root
            .as_ref()
            .map(|root| root.to_string_lossy().into_owned())
    }

    fn child_compaction(&self) -> Option<CompactionPolicy> {
        self.compaction.clone()
    }

    fn set_parent_session_id(&self, session_id: &str) {
        *self
            .parent_session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session_id.to_owned());
    }

    fn set_process_parent(&self, parent_owner: &str, parent_session_key: &str) {
        *self
            .process_parent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            (parent_owner.to_owned(), parent_session_key.to_owned());
    }

    fn background_session_key(&self) -> Option<String> {
        let stored = self
            .process_parent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !stored.1.is_empty() {
            Some(stored.1)
        } else {
            self.parent_session_id()
        }
    }

    fn set_background_enabled(&self, enabled: bool) {
        self.background_enabled.store(enabled, Ordering::Relaxed);
    }

    fn background_enabled(&self) -> bool {
        self.background_enabled.load(Ordering::Relaxed)
    }

    fn child_worktree_report(&self, subagent_id: &str) -> Value {
        self.worktrees.report(subagent_id)
    }

    fn release_child_worktree(&self, subagent_id: &str) {
        self.worktrees.release(subagent_id);
    }

    fn child_process_report(&self, subagent_id: &str) -> Value {
        let Some(registry) = &self.process_registry else {
            return json!({});
        };
        let mut report = serde_json::Map::new();
        let handed = registry.handed_off_processes(subagent_id);
        if !handed.is_empty() {
            report.insert("handed_off_processes".to_owned(), json!(handed));
        }
        let leftover = registry.running_owned_by(subagent_id);
        if !leftover.is_empty() {
            report.insert("orphaned_processes".to_owned(), json!(leftover));
        }
        let unread = registry.unread_completions_owned_by(subagent_id);
        if !unread.is_empty() {
            report.insert("unread_completions".to_owned(), json!(unread));
        }
        Value::Object(report)
    }

    fn release_child_processes(&self, subagent_id: &str) {
        if let Some(registry) = &self.process_registry {
            registry.kill_owned_by(subagent_id, "agent_close");
        }
    }

    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        let Some(hooks) = &self.hooks else {
            return Vec::new();
        };
        let payload = redact_subagent_hook_payload(name, payload);
        hooks.invoke_hook(name, payload).await
    }

    fn parent_turn_id(&self) -> String {
        self.parent_turn_id.clone()
    }

    fn parent_subagent_id(&self) -> String {
        self.parent_subagent_id.clone()
    }

    fn spill_summary(&self, task_index: usize, summary: &str) -> Option<String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = self.profile.join("cache").join("delegation");
        std::fs::create_dir_all(&directory).ok()?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let path = directory.join(format!(
            "subagent-summary-{task_index}-{nanos}-{}.txt",
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .ok()?;
        // Spill files leave the process/persist, so apply forced secret redaction.
        let redacted = crate::redact::redact_sensitive_text(summary, true);
        file.write_all(redacted.as_bytes()).ok()?;
        Some(path.to_string_lossy().into_owned())
    }

    async fn spawn(&self, request: ChildRequest) -> Result<ChildAgent, AdapterError> {
        let delegation = load_config(&self.profile);
        let resuming = request.resume_session_id.is_some();
        let mut effective_workspace_root = self.workspace_root.clone();
        let mut child_system_prompt = request.system_prompt.clone();
        if delegation.worktree_isolation && !resuming {
            let isolator: Arc<dyn WorktreeIsolator> = self
                .worktree_isolator
                .clone()
                .unwrap_or_else(|| Arc::new(GitWorktreeIsolator));
            if let Some(root) = self.workspace_root.as_deref()
                && let Some(info) = isolator.create(root, &request.subagent_id)
            {
                effective_workspace_root = Some(PathBuf::from(&info.path));
                child_system_prompt.push_str(&build_worktree_context_note(&info));
                self.worktrees.insert(&request.subagent_id, isolator, info);
            }
        }
        let selected = child_toolsets(&self.toolsets, request.role);
        let workspace = effective_workspace_root
            .as_ref()
            .and_then(|root| Workspace::open(root, &self.workspace_state).ok());
        let mut child_tools = Tools::new(false, &selected, workspace, &self.profile)
            .with_mcp_tools(self.mcp_tools.iter().cloned())
            .with_approval_context(self.approval_context)
            .as_delegated_child();
        let (parent_owner, parent_session_key) = {
            let stored = self
                .process_parent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let fallback = self.parent_session_id().unwrap_or_default();
            if stored.0.is_empty() && stored.1.is_empty() {
                (fallback.clone(), fallback)
            } else {
                (
                    if stored.0.is_empty() {
                        fallback.clone()
                    } else {
                        stored.0
                    },
                    if stored.1.is_empty() {
                        fallback
                    } else {
                        stored.1
                    },
                )
            }
        };
        let child_process_view = self.process_registry.as_ref().map(|registry| {
            registry.child_view_for(&request.subagent_id, &parent_owner, &parent_session_key)
        });
        if let Some(view) = child_process_view.clone() {
            child_tools = child_tools.with_process_registry(view);
        }
        let child_tools = if delegation.subagent_auto_approve {
            child_tools.auto_approve_external()
        } else {
            child_tools
        };

        let child_session_id = match request.resume_session_id.as_deref() {
            Some(raw) => SessionId::try_from(raw.to_owned()).map_err(|_| {
                AdapterError::from(std::io::Error::other(format!(
                    "invalid subagent session id '{raw}'"
                )))
            })?,
            None => SessionId::new_interactive(),
        };
        let model_config = read_config(&self.profile)
            .ok()
            .and_then(|source| ModelConfig::parse_for_profile(&self.profile, &source).ok())
            .unwrap_or_default();
        let definitions = child_tools
            .definitions()
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let parent_route = ParentRoute {
            provider: self.parent_provider.clone(),
            model: request
                .parent_model
                .clone()
                .unwrap_or_else(|| self.parent_model.clone()),
            base_url: self.parent_base_url.clone(),
            mode: self.parent_mode,
            api_key: self.parent_api_key.clone(),
        };
        let (model, resolved) = if let Some(schedule) = &self.fixture {
            let fixture = FixtureModel::child_for_task(schedule, request.task_index)
                .map_err(std::io::Error::other)?;
            let model_name = delegation
                .route
                .model
                .clone()
                .unwrap_or_else(|| parent_route.model.clone());
            let provider = delegation.route.provider.clone().or_else(|| {
                if delegation.route.base_url.is_some() {
                    Some("custom".to_owned())
                } else {
                    parent_route.provider.clone()
                }
            });
            (
                ChatModel::Fixture(fixture),
                hermes_providers::ResolvedChildRoute {
                    model: model_name,
                    provider,
                    base_url: delegation
                        .route
                        .base_url
                        .clone()
                        .unwrap_or_else(|| parent_route.base_url.clone()),
                    mode: parent_route.mode,
                },
            )
        } else {
            resolve_child_model(
                &parent_route,
                &delegation.route,
                &model_config,
                &self.profile,
                Some(child_session_id.as_str()),
                definitions,
                Some(child_system_prompt.clone()),
            )
            .map_err(|error| -> AdapterError { std::io::Error::other(error).into() })?
        };
        // Parallel children write the same profile SQLite store during setup. Serialize
        // their short schema/session initialization transactions so Windows SQLite locking
        // cannot turn a burst of concurrent child spawns into a setup failure.
        let session = {
            let _setup = self.setup_lock.lock().await;
            if !resuming {
                hermes_sqlite::pin_system_prompt(
                    self.profile.clone(),
                    child_session_id.clone(),
                    child_system_prompt.clone(),
                )
                .await?;
            }
            let session =
                SqliteSession::open(self.profile.clone(), child_session_id.clone(), resuming)
                    .await?;
            hermes_sqlite::set_delegation_lineage(
                self.profile.clone(),
                child_session_id.clone(),
                request.parent_session_id.as_deref().unwrap_or(""),
                &request.subagent_id,
                Some(&resolved.model),
                resolved.provider.as_deref(),
            )
            .await?;
            session
        };

        let mut child_host = DelegationHost::new(DelegationHostOptions {
            profile: self.profile.clone(),
            workspace_root: effective_workspace_root,
            workspace_state: self.workspace_state.clone(),
            toolsets: selected,
            mcp_tools: self.mcp_tools.clone(),
            depth: request.depth,
            parent_session_id: Some(child_session_id.to_string()),
            parent_model: resolved.model.clone(),
            parent_provider: resolved.provider.clone(),
            parent_base_url: resolved.base_url.clone(),
            parent_mode: resolved.mode,
            parent_api_key: if resolved.base_url == self.parent_base_url
                && resolved.provider == self.parent_provider
            {
                self.parent_api_key.clone()
            } else {
                None
            },
            fixture: self.fixture.clone(),
            compaction: self.compaction.clone(),
            approval_context: self.approval_context,
            process_registry: child_process_view,
            hooks: self.hooks.clone(),
        });
        child_host.parent_subagent_id = request.subagent_id.clone();
        child_host.parent_turn_id = self.parent_turn_id.clone();
        let child_host = std::sync::Arc::new(child_host);
        child_host.set_process_parent(&request.subagent_id, &parent_session_key);
        let child_tools = child_tools.with_delegation_host(child_host);
        let mut model = model;
        if let Ok(definitions) = child_tools.definitions() {
            model.set_tool_definitions(definitions);
        }
        Ok(ChildAgent {
            model: Box::new(model),
            tools: Box::new(child_tools),
            session: Box::new(session),
            model_name: Some(resolved.model),
            provider: resolved.provider,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_toolsets_drop_blocked_and_restore_delegation_for_orchestrators() {
        let parent = [
            Toolset::TODO,
            Toolset::CLARIFY,
            Toolset::FILE,
            Toolset::MEMORY,
            Toolset::TERMINAL,
            Toolset::WEB,
            Toolset::SKILLS,
            Toolset::CRONJOB,
            Toolset::DELEGATION,
        ];
        assert_eq!(
            child_toolsets(&parent, SubagentRole::Leaf),
            vec![
                Toolset::TODO,
                Toolset::FILE,
                Toolset::TERMINAL,
                Toolset::WEB,
                Toolset::SKILLS,
            ]
        );
        let orchestrator = child_toolsets(&parent, SubagentRole::Orchestrator);
        assert!(orchestrator.contains(&Toolset::DELEGATION));
        assert!(!orchestrator.contains(&Toolset::MEMORY));
        assert!(!orchestrator.contains(&Toolset::CLARIFY));
        assert!(!orchestrator.contains(&Toolset::CRONJOB));
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn child_process_report_covers_orphans_handoffs_and_unread_completions() {
        use crate::terminal::background::Registry as ProcessRegistry;
        use hermes_exec::{ExecBackend, LocalBackend, SpawnOptions};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let registry = ProcessRegistry::default();
        registry.set_async_notifications(true);
        let parent = registry.scoped_with_session("parent-1", "chat-1");
        let host = DelegationHost::new(DelegationHostOptions {
            profile: dir.path().to_path_buf(),
            workspace_root: Some(dir.path().to_path_buf()),
            workspace_state: dir.path().to_path_buf(),
            toolsets: Vec::new(),
            mcp_tools: Vec::new(),
            depth: 0,
            parent_session_id: Some("parent-1".to_owned()),
            parent_model: "mock".to_owned(),
            parent_provider: None,
            parent_base_url: String::new(),
            parent_mode: ApiMode::ChatCompletions,
            parent_api_key: None,
            fixture: None,
            compaction: None,
            approval_context: ApprovalContext::SingleQuery,
            process_registry: Some(parent.clone()),
            hooks: None,
        });
        host.set_process_parent("parent-1", "chat-1");
        let backend: Arc<dyn ExecBackend> = Arc::new(LocalBackend);

        let child = parent.child_view_for("sa-child-1", "parent-1", "chat-1");
        let running = child
            .spawn_with_options(
                &backend,
                "sleep 30",
                dir.path(),
                false,
                SpawnOptions {
                    notify_on_complete: true,
                    session_key: "chat-1".to_owned(),
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        let orphaned = host.child_process_report("sa-child-1");
        assert_eq!(
            orphaned["orphaned_processes"][0]["session_id"],
            running.id()
        );
        let handed = child.handoff(running.id(), "CI watcher for PR 1");
        assert_eq!(handed["status"], "handed_off", "{handed}");
        let report = host.child_process_report("sa-child-1");
        assert_eq!(
            report["handed_off_processes"][0]["session_id"],
            running.id()
        );
        assert!(report.get("orphaned_processes").is_none(), "{report}");
        let killed = parent.kill(running.id()).await;
        assert_eq!(killed["status"], "killed", "{killed}");
        host.release_child_processes("sa-child-1");

        let unread_view = parent.child_view_for("sa-unread", "parent-1", "chat-1");
        let unread = unread_view
            .spawn_with_options(
                &backend,
                "echo UNREAD_RESULT",
                dir.path(),
                false,
                SpawnOptions {
                    notify_on_complete: true,
                    session_key: "chat-1".to_owned(),
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let listing = unread_view.list();
            let exited = listing["processes"].as_array().is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry["session_id"] == unread.id() && entry["status"] == "exited")
            });
            if exited {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "process did not exit"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let unread_report = host.child_process_report("sa-unread");
        assert_eq!(
            unread_report["unread_completions"][0]["session_id"],
            unread.id()
        );
        assert!(
            unread_report["unread_completions"][0]["output_tail"]
                .as_str()
                .unwrap()
                .contains("UNREAD_RESULT"),
            "{unread_report}"
        );
        host.release_child_processes("sa-unread");
    }
}

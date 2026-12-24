//! Shared `delegate_task` host: constructs bounded children on the inherited or pinned
//! provider/model route, with scoped toolsets, a fresh workspace view, a durable child
//! session carrying lineage markers, and summary spill files.
//!
//! The CLI and gateway both install [`DelegationHost`] into [`crate::Tools`], so the
//! runtime in `hermes-runtime::subagent` stays independent of provider/tool construction.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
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

use crate::dispatcher::Tools;
use crate::profile_config::read_config;
use crate::registry::Toolset;
use crate::workspace::Workspace;
use crate::write_file::ApprovalContext;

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
    setup_lock: tokio::sync::Mutex<()>,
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
            setup_lock: tokio::sync::Mutex::new(()),
        }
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
        let selected = child_toolsets(&self.toolsets, request.role);
        let workspace = self
            .workspace_root
            .as_ref()
            .and_then(|root| Workspace::open(root, &self.workspace_state).ok());
        let child_tools = Tools::new(false, &selected, workspace, &self.profile)
            .with_mcp_tools(self.mcp_tools.iter().cloned())
            .with_approval_context(self.approval_context)
            .as_delegated_child();
        let child_tools = if delegation.subagent_auto_approve {
            child_tools.auto_approve_external()
        } else {
            child_tools
        };

        let resuming = request.resume_session_id.is_some();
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
                Some(request.system_prompt.clone()),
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
                    request.system_prompt.clone(),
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

        let child_host = std::sync::Arc::new(DelegationHost::new(DelegationHostOptions {
            profile: self.profile.clone(),
            workspace_root: self.workspace_root.clone(),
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
        }));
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
}

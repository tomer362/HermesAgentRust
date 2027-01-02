//! Injectable native-turn runner seam and the profile-backed production adapter.
//!
//! The ACP server never constructs a model or tool set directly: hosts inject an [`AcpRunner`]
//! (tests use scripted fakes; `hermes acp` wires [`ProfileTurnRunner`] over the existing
//! `hermes-rpc` `ProfileBackend`, which drives the native `run_turn_steered_with_policy` loop and
//! the profile's SQLite session store).

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use hermes_contracts::{SessionId, TurnEvent};
pub use hermes_rpc::backend::{
    CompressOutcome as AcpCompressOutcome, CompressRunRequest as AcpCompressRequest,
};
use hermes_rpc::backend::{
    CompressOutcome, CompressRunRequest, ProfileBackend, PromptClient, RouteInfo, TurnFailure,
    TurnOutcome, TurnRunRequest, TurnRunner,
};
use hermes_runtime::SteerQueue;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::editor_mcp::EditorMcpServer;
use hermes_tools::edit_approval::EditApprovalPolicy;

/// One ACP prompt handed to a runner.
pub struct AcpTurnRequest {
    pub session_id: SessionId,
    pub cwd: String,
    pub text: String,
    /// Stable submission identity; a retry of an un-acked prompt reuses it.
    pub input_id: String,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub reasoning_effort: Option<String>,
    /// Session-scoped service-tier word (`normal`/`fast`/`auto`/`cold`/`ultrafast`).
    pub service_tier: Option<String>,
    pub title: Option<String>,
    pub steer: SteerQueue,
    /// Host prompt bridge (ACP permissions/clarify) for the native tool loop.
    pub prompts: Option<Arc<dyn PromptClient>>,
    /// Validated editor MCP server specs attached to this session (credential-redacted Debug).
    pub mcp_servers: Vec<EditorMcpServer>,
    /// Images staged into the profile image cache from editor prompt blocks.
    pub attachments: Vec<crate::staging::StagedAttachment>,
    /// Editor edit-approval policy (`ask` / workspace-session / session) enforced before writes.
    pub edit_approval: Option<EditApprovalPolicy>,
}

#[async_trait]
pub trait AcpRunner: Send + Sync {
    async fn run(
        &self,
        request: AcpTurnRequest,
        events: mpsc::Sender<TurnEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure>;

    /// Default model/provider shown before a turn runs.
    fn route_info(&self) -> RouteInfo {
        RouteInfo::default()
    }

    /// Invoke one plugin/shell lifecycle hook (`on_session_open`, `pre_command`,
    /// `on_session_finalize`, ...). Default hosts have no hook runtime.
    async fn invoke_hook(&self, _name: &str, _payload: Value) -> Vec<Value> {
        Vec::new()
    }

    /// Run one bounded manual context compression (`/compress`). Default runners do not support it.
    async fn compress(&self, _request: CompressRunRequest) -> Result<CompressOutcome, String> {
        Err("session compression is not supported by this runner".to_owned())
    }
}

/// Production adapter over `hermes-rpc`'s profile-backed native turn runner.
pub struct ProfileTurnRunner {
    backend: Arc<ProfileBackend>,
    profile_root: PathBuf,
    accept_hooks: bool,
}

impl ProfileTurnRunner {
    pub fn new(profile_root: PathBuf) -> Self {
        Self {
            backend: Arc::new(
                ProfileBackend::new(profile_root.clone())
                    .with_platform("acp")
                    .with_accept_hooks(false),
            ),
            profile_root,
            accept_hooks: false,
        }
    }

    /// Thread `hermes acp --accept-hooks` into the profile's runtime shell-hook layer.
    pub fn with_accept_hooks(mut self, accept_hooks: bool) -> Self {
        self.accept_hooks = accept_hooks;
        if let Some(backend) = Arc::get_mut(&mut self.backend) {
            backend.set_accept_hooks(accept_hooks);
        } else {
            self.rebuild_backend();
        }
        self
    }

    pub fn with_fixture(mut self, fixture: PathBuf) -> Self {
        self.backend = Arc::new(
            ProfileBackend::new(self.profile_root.clone())
                .with_platform("acp")
                .with_fixture(fixture)
                .with_accept_hooks(self.accept_hooks),
        );
        self
    }

    fn rebuild_backend(&mut self) {
        self.backend = Arc::new(
            ProfileBackend::new(self.profile_root.clone())
                .with_platform("acp")
                .with_accept_hooks(self.accept_hooks),
        );
    }

    pub fn profile_root(&self) -> &std::path::Path {
        &self.profile_root
    }
}

#[async_trait]
impl AcpRunner for ProfileTurnRunner {
    fn route_info(&self) -> RouteInfo {
        self.backend.route_info()
    }

    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.backend.invoke_hook(name, payload).await
    }

    async fn compress(&self, request: CompressRunRequest) -> Result<CompressOutcome, String> {
        self.backend.compress(request).await
    }

    async fn run(
        &self,
        request: AcpTurnRequest,
        events: mpsc::Sender<TurnEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        let mcp_servers = request
            .mcp_servers
            .iter()
            .filter_map(|server| {
                hermes_tools::mcp::parse_entry_config(
                    &self.profile_root,
                    &server.name,
                    &server.to_config_entry(),
                    None,
                )
                .ok()
                .map(|config| (server.name.clone(), config))
            })
            .collect();
        let rpc_request = TurnRunRequest {
            session_id: request.session_id,
            cwd: request.cwd,
            source: "acp".to_owned(),
            text: request.text,
            model: request.model,
            provider: request.provider,
            reasoning_effort: request.reasoning_effort,
            service_tier: request.service_tier,
            title: request.title,
            steer: request.steer,
            prompts: request.prompts,
            mcp_servers,
            attachments: request
                .attachments
                .iter()
                .map(|attachment| hermes_rpc::backend::TurnAttachment {
                    path: attachment.path.to_string_lossy().into_owned(),
                    mime_type: attachment.mime_type.clone(),
                    bytes: attachment.bytes,
                })
                .collect(),
            edit_approval: request.edit_approval,
            onboarding_card_waiting: false,
        };
        self.backend.run(rpc_request, events, cancel).await
    }
}

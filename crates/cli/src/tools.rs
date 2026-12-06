use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use clap::ValueEnum;
use hermes_contracts::{Message, SessionId, ToolCall};
use hermes_runtime::{AdapterError, ApprovalDecision, ToolDispatcher, ToolEffect, ToolPreparation};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::memory_tool::{self, MemoryStore, Target};
use crate::skill_manage::{self, SkillManage};
use crate::skills_tool::{self, SkillsTool};
use crate::terminal::{self, Terminal, background::Registry, process};
use crate::web::{self, Web};
use crate::write_file::ApprovalContext;
use crate::{patch, profiles, read_file, search_files, todo, workspace::Workspace, write_file};
use hermes_config::memory::MemoryConfig;

#[derive(Clone, Copy, PartialEq, ValueEnum)]
pub enum Toolset {
    Todo,
    File,
    Terminal,
    Memory,
    Web,
    Skills,
}

/// Toolsets the interactive `chat` CLI offers when no `--toolset` flag is given. Upstream
/// resolves `platform_toolsets.cli` and falls back to `hermes-cli`; the workspace-bound `file`
/// and `terminal` toolsets and `web` stay behind their explicit flags in this port.
pub fn cli_default_toolsets(source: &str) -> io::Result<Vec<Toolset>> {
    let selected = hermes_config::toolsets::platform_toolsets(source, "cli")?;
    let enabled = |name: &str| {
        selected.as_ref().is_none_or(|names| {
            names.iter().any(|candidate| {
                candidate == name || matches!(candidate.as_str(), "hermes-cli" | "hermes")
            })
        })
    };
    Ok([
        ("todo", Toolset::Todo),
        ("memory", Toolset::Memory),
        ("skills", Toolset::Skills),
    ]
    .into_iter()
    .filter(|(name, _)| enabled(name))
    .map(|(_, toolset)| toolset)
    .collect())
}

enum Tool {
    FixtureEcho,
    TodoList,
    Memory(Arc<Mutex<MemoryStore>>),
    ReadFile(Arc<Workspace>),
    SearchFiles(Arc<Workspace>),
    WriteFile {
        workspace: Arc<Workspace>,
        profile: PathBuf,
    },
    Patch {
        workspace: Arc<Workspace>,
        profile: PathBuf,
    },
    Terminal(Terminal),
    Process(Arc<Registry>),
    WebSearch(Arc<Web>),
    WebExtract(Arc<Web>),
    SkillsList(Arc<SkillsTool>),
    SkillView(Arc<SkillsTool>),
    SkillManage(Arc<SkillManage>),
}

impl Tool {
    fn name(&self) -> &'static str {
        match self {
            Self::FixtureEcho => "fixture_echo",
            Self::TodoList => "todo_list",
            Self::Memory(_) => "memory",
            Self::ReadFile(_) => "read_file",
            Self::SearchFiles(_) => "search_files",
            Self::WriteFile { .. } => "write_file",
            Self::Patch { .. } => "patch",
            Self::Terminal(_) => "terminal",
            Self::Process(_) => process::TOOL,
            Self::WebSearch(_) => web::SEARCH_TOOL,
            Self::WebExtract(_) => web::EXTRACT_TOOL,
            Self::SkillsList(_) => skills_tool::LIST_TOOL,
            Self::SkillView(_) => skills_tool::VIEW_TOOL,
            Self::SkillManage(_) => skill_manage::TOOL,
        }
    }

    fn definition(&self) -> Result<Value, serde_json::Error> {
        let function = match self {
            Self::Terminal(_) => terminal::definition(),
            Self::Process(_) => process::definition(),
            Self::WebSearch(_) => web::search_definition(),
            Self::WebExtract(_) => web::extract_definition(),
            Self::SkillsList(_) => skills_tool::list_definition(),
            Self::SkillView(_) => skills_tool::view_definition(),
            Self::SkillManage(manage) => manage.definition(),
            Self::FixtureEcho => json!({
                "name": self.name(),
                "description": "Return the supplied text unchanged.",
                "parameters": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                    "additionalProperties": false
                }
            }),
            Self::TodoList => serde_json::from_str(include_str!("todo_schema.json"))?,
            Self::Memory(store) => memory_tool::schema(&lock(store).config()),
            Self::ReadFile(_) => json!({
                "name": self.name(),
                "description": "Read a UTF-8 text file inside the workspace with line numbers and pagination, or list a directory. File output format: 'LINE_NUM|CONTENT'.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File or directory path relative to the workspace"},
                        "offset": {"type": "integer", "description": "Line to start at (1-indexed); negative reads from the last N lines", "default": 1},
                        "limit": {"type": "integer", "description": "Maximum number of lines to read", "default": 2000, "maximum": 2000}
                    },
                    "required": ["path"]
                }
            }),
            Self::SearchFiles(_) => json!({
                "name": self.name(),
                "description": "Find workspace paths by filename glob or search file contents with a line regex.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string", "description": "Filename glob for files mode, or line regex for content mode"},
                        "target": {"type": "string", "enum": ["files", "content"]},
                        "path": {"type": "string", "description": "Workspace-relative search root", "default": "."},
                        "output_mode": {"type": "string", "enum": ["content", "files_only", "count"], "default": "content"},
                        "file_glob": {"type": "string", "description": "Restrict content search by filename glob"},
                        "context": {"type": "integer", "description": "Lines to show before and after each content match", "default": 0, "maximum": 1000},
                        "limit": {"type": "integer", "default": 50, "maximum": 1000},
                        "offset": {"type": "integer", "default": 0}
                    },
                    "required": ["pattern"]
                }
            }),
            Self::WriteFile { .. } => json!({
                "name": self.name(),
                "description": "Create or replace a UTF-8 text file inside the workspace, including missing parent directories. Replacing an existing file requires a current, complete read or prior write in this task. Workspace writes require approval.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File path relative to the workspace"},
                        "content": {"type": "string", "description": "Complete text to write"}
                    },
                    "required": ["path", "content"]
                }
            }),
            Self::Patch { .. } => json!({
                "name": self.name(),
                "description": "Replace text in an existing UTF-8 workspace file, matching exact text first, then line-trimmed, collapsed spaces/tabs, escaped control sequences, or hard-wrapped ASCII whitespace. Returns a unified diff. Use replace_all to edit every matching location. For multi-file or bulk edits, send only `patch` instead: a V4A patch that can update, add, delete and move files, validated in full before any file changes. Requires approval.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File path relative to the workspace"},
                        "old_string": {"type": "string", "description": "Exact existing text to replace"},
                        "new_string": {"type": "string", "description": "Replacement text. An empty string deletes the match."},
                        "replace_all": {"type": "boolean", "default": false},
                        "patch": {"type": "string", "description": "V4A patch, sent instead of path, old_string and new_string. Format:\n*** Begin Patch\n*** Update File: path/to/file\n@@ context hint @@\n context line\n-removed line\n+added line\n*** End Patch"}
                    }
                }
            }),
        };
        Ok(json!({"type": "function", "function": function}))
    }
}

/// Upstream `SKILLS_GUIDANCE`, offered with `skill_manage`.
const SKILLS_GUIDANCE: &str =
    "When you work out a non-trivial workflow, record it with skill_manage for future reuse.";

pub struct Tools {
    tools: Vec<Tool>,
    /// CLI-owned root. Session-scoped views prevent one REPL session from managing another's
    /// process IDs while keeping the root alive until the REPL exits.
    process_registry_root: Option<Arc<Registry>>,
    memory: Option<Arc<Mutex<MemoryStore>>>,
    /// The session's pinned memory blocks, overriding the freshly loaded ones.
    frozen_memory: Option<String>,
    context: ApprovalContext,
    profile: PathBuf,
}

/// What a trusted prompt shows for one external call, and its grant identity.
pub struct ExternalRequest {
    pub tool: String,
    pub description: String,
    pub rule: String,
}

impl Tools {
    pub fn new(
        fixture_echo: bool,
        toolsets: &[Toolset],
        workspace: Option<Workspace>,
        profile: &Path,
    ) -> Self {
        let mut tools = Vec::new();
        let mut process_registry_root = None;
        let memory = load_memory(profile);
        if fixture_echo {
            tools.push(Tool::FixtureEcho);
        }
        if toolsets.contains(&Toolset::Todo) {
            tools.push(Tool::TodoList);
        }
        if toolsets.contains(&Toolset::Memory)
            && let Some(store) = &memory
        {
            tools.push(Tool::Memory(Arc::clone(store)));
        }
        if toolsets.contains(&Toolset::Skills) {
            let skills = Arc::new(SkillsTool::new(profile));
            tools.push(Tool::SkillsList(Arc::clone(&skills)));
            tools.push(Tool::SkillView(skills));
            tools.push(Tool::SkillManage(Arc::new(SkillManage::new(profile))));
        }
        if toolsets.contains(&Toolset::Web) {
            let web = Arc::new(Web::new(profile));
            tools.push(Tool::WebSearch(Arc::clone(&web)));
            tools.push(Tool::WebExtract(web));
        }
        if let Some(workspace) = workspace {
            let workspace = Arc::new(workspace);
            if toolsets.contains(&Toolset::File) {
                tools.push(Tool::ReadFile(Arc::clone(&workspace)));
                tools.push(Tool::SearchFiles(Arc::clone(&workspace)));
                tools.push(Tool::WriteFile {
                    workspace: Arc::clone(&workspace),
                    profile: profile.to_owned(),
                });
                tools.push(Tool::Patch {
                    workspace: Arc::clone(&workspace),
                    profile: profile.to_owned(),
                });
            }
            if toolsets.contains(&Toolset::Terminal) {
                let terminal = Terminal::new(workspace.root_path().to_owned(), profile.to_owned());
                let registry = terminal.registry();
                process_registry_root = Some(Arc::clone(&registry));
                tools.push(Tool::Terminal(terminal));
                tools.push(Tool::Process(registry));
            }
        }
        Self {
            tools,
            process_registry_root,
            memory,
            frozen_memory: None,
            context: ApprovalContext::SingleQuery,
            profile: profile.to_owned(),
        }
    }

    /// Run background processes in `registry` (a view scoped to the calling session) instead of
    /// registries owned by this tool set, so they outlive it.
    pub fn with_process_registry(mut self, registry: Registry) -> Self {
        let registry = Arc::new(registry);
        self.process_registry_root = None;
        for tool in &mut self.tools {
            match tool {
                Tool::Terminal(terminal) => terminal.use_registry(Arc::clone(&registry)),
                Tool::Process(process) => *process = Arc::clone(&registry),
                _ => {}
            }
        }
        self
    }

    /// Let the terminal guard honor the interactive session's `/yolo` flag.
    pub fn use_session_yolo(&mut self, flag: Arc<std::sync::atomic::AtomicBool>) {
        for tool in &mut self.tools {
            if let Tool::Terminal(terminal) = tool {
                terminal.use_session_yolo(Arc::clone(&flag));
            }
        }
    }

    /// Resolve unanswerable approvals from `approvals.unattended_mode`, as upstream
    /// does on the API server, instead of `approvals.single_query_mode`.
    pub fn on_unattended_platform(mut self) -> Self {
        self.context = ApprovalContext::UnattendedPlatform;
        self
    }

    /// Resolve unanswerable approvals from `approvals.cron_mode`, as upstream
    /// does for a cron job, instead of `approvals.single_query_mode`.
    pub fn in_cron(mut self) -> Self {
        self.context = ApprovalContext::Cron;
        self
    }

    /// Tools that enforce their own write policy, including staging for review.
    pub fn uses_native_write_policy(&self, call: &ToolCall) -> bool {
        matches!(
            self.selected(&call.name),
            Some(Tool::Memory(_) | Tool::SkillManage(_))
        )
    }

    /// The profile whose approval settings govern a workspace write.
    pub fn profile_for_approval(&self, call: &ToolCall) -> Option<PathBuf> {
        match self.selected(&call.name) {
            Some(Tool::WriteFile { profile, .. } | Tool::Patch { profile, .. }) => {
                Some(profile.clone())
            }
            Some(Tool::Terminal(terminal)) => Some(terminal.profile.clone()),
            _ => None,
        }
    }

    /// Describe an approval-gated workspace write for a prompt. Content never
    /// appears: only the path, or the digest of a multi-file patch.
    pub fn external_request(&self, call: &ToolCall) -> Option<ExternalRequest> {
        let tool = self.selected(&call.name)?;
        let path = call
            .arguments
            .get("path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty());
        let (name, description, rule) = match (tool, path) {
            (Tool::WriteFile { .. }, Some(path)) => (
                "write_file",
                format!("Write workspace file {path}"),
                format!("path:{path}"),
            ),
            (Tool::Patch { .. }, Some(path)) => (
                "patch",
                format!("Edit workspace file {path}"),
                format!("path:{path}"),
            ),
            (Tool::Patch { .. }, None) => {
                let patch = call.arguments.get("patch").and_then(Value::as_str)?;
                let digest = Sha256::digest(patch.as_bytes());
                (
                    "patch",
                    format!("Apply a {}-byte multi-file patch", patch.len()),
                    format!(
                        "sha256:{}",
                        digest
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>()
                    ),
                )
            }
            _ => return None,
        };
        Some(ExternalRequest {
            tool: name.to_owned(),
            description,
            rule,
        })
    }

    /// Whether the call is a `terminal` call, which resolves its own approval.
    pub fn is_terminal(&self, call: &ToolCall) -> bool {
        matches!(self.selected(&call.name), Some(Tool::Terminal(_)))
    }

    /// Run the terminal guard, prompting through `prompt` when the surface can ask.
    pub async fn approve_terminal(
        &self,
        session: &SessionId,
        call: &ToolCall,
        prompt: Option<(
            &hermes_runtime::approval::SessionApprovals<'_>,
            &dyn hermes_runtime::approval::ApprovalPrompt,
        )>,
    ) -> ApprovalDecision {
        match self.selected(&call.name) {
            Some(Tool::Terminal(terminal)) => {
                terminal.approve(session, call, self.context, prompt).await
            }
            _ => ApprovalDecision::Unavailable,
        }
    }

    /// Tool guidance for the system prompt: memory guidance when `memory` is offered, then
    /// `SKILLS_GUIDANCE` when `skill_manage` is.
    pub fn memory_guidance(&self) -> Option<String> {
        let skill_manage = self.selected(skill_manage::TOOL).is_some();
        let memory = match self.selected("memory") {
            Some(Tool::Memory(store)) => memory_tool::guidance(&lock(store).config(), skill_manage),
            _ => None,
        };
        let skills = skill_manage.then(|| SKILLS_GUIDANCE.to_owned());
        match (memory, skills) {
            (Some(a), Some(b)) => Some(format!("{a} {b}")),
            (a, b) => a.or(b),
        }
    }

    /// Replace the loaded blocks with a snapshot an older build pinned to the session.
    pub fn pin_memory_snapshot(&mut self, snapshot: String) {
        self.frozen_memory = Some(snapshot);
    }

    pub fn frozen_memory_snapshot(&self) -> Option<String> {
        self.frozen_memory.clone()
    }

    pub fn clear_frozen_memory(&mut self) {
        self.frozen_memory = None;
    }

    /// Drop state that belongs to one live conversation before switching sessions.
    pub fn reset_session_state(&mut self) -> io::Result<()> {
        if let Some(workspace) = self.tools.iter().find_map(|tool| match tool {
            Tool::ReadFile(workspace) | Tool::SearchFiles(workspace) => Some(workspace),
            Tool::WriteFile { workspace, .. } | Tool::Patch { workspace, .. } => Some(workspace),
            _ => None,
        }) {
            workspace.reset_session_state()?;
        }
        self.frozen_memory = None;
        self.context = ApprovalContext::SingleQuery;
        Ok(())
    }

    /// Scope the terminal and process tools to the selected chat session.
    pub fn scope_process_registry(&mut self, session: &SessionId) {
        let Some(root) = &self.process_registry_root else {
            return;
        };
        let registry = Arc::new(root.scoped(session.as_str()));
        for tool in &mut self.tools {
            match tool {
                Tool::Terminal(terminal) => terminal.use_registry(Arc::clone(&registry)),
                Tool::Process(current) => *current = Arc::clone(&registry),
                _ => {}
            }
        }
    }

    /// The frozen MEMORY.md and USER.md blocks captured when this tool set was built.
    /// Later writes never change them.
    pub fn memory_blocks(&self) -> Option<String> {
        if let Some(frozen) = &self.frozen_memory {
            return (!frozen.is_empty()).then(|| frozen.clone());
        }
        let store = lock(self.memory.as_ref()?);
        let blocks: Vec<String> = [Target::Memory, Target::User]
            .into_iter()
            .filter_map(|target| store.format_for_system_prompt(target))
            .collect();
        (!blocks.is_empty()).then(|| blocks.join("\n\n"))
    }

    /// The system prompt for a turn without request-level system text: persona, memory
    /// guidance, then the frozen memory blocks.
    pub fn system_prompt(&self, soul: Option<String>) -> Option<String> {
        join_prompt(
            join_prompt(
                join_prompt(soul, self.memory_guidance()),
                self.skills_index(),
            ),
            self.memory_blocks(),
        )
    }

    /// The `## Skills` index, offered only with a skills tool. Upstream places it before
    /// the memory blocks and uses a shorter variant for a single-query (`chat -q`) session.
    pub fn skills_index(&self) -> Option<String> {
        let skills = self.tools.iter().find_map(|tool| match tool {
            Tool::SkillsList(skills) | Tool::SkillView(skills) => Some(skills),
            _ => None,
        })?;
        let names: Vec<&str> = self.tools.iter().map(Tool::name).collect();
        skills.index_prompt(&names, self.context == ApprovalContext::SingleQuery)
    }

    /// The system prompt rebuilt at a compaction boundary: the persona is read again and the
    /// memory blocks are reloaded from disk, replacing any snapshot pinned from an older build.
    pub fn rebuilt_system_prompt(&self) -> Option<String> {
        let blocks = self.memory.as_ref().and_then(|store| {
            let mut store = lock(store);
            store.reload();
            let blocks: Vec<String> = [Target::Memory, Target::User]
                .into_iter()
                .filter_map(|target| store.format_for_system_prompt(target))
                .collect();
            (!blocks.is_empty()).then(|| blocks.join("\n\n"))
        });
        let soul = profiles::read_soul(&self.profile).ok().flatten();
        join_prompt(
            join_prompt(
                join_prompt(soul, self.memory_guidance()),
                self.skills_index(),
            ),
            blocks,
        )
        .filter(|prompt| !prompt.is_empty())
    }

    pub fn definitions(&self) -> Result<Vec<Value>, serde_json::Error> {
        self.tools.iter().map(|tool| tool.definition()).collect()
    }

    fn selected(&self, name: &str) -> Option<&Tool> {
        self.tools
            .iter()
            .find(|tool| tool.name() == name || matches!(tool, Tool::TodoList) && name == "todo")
    }
}

#[async_trait]
impl ToolDispatcher for Tools {
    fn rebuild_system_prompt(&self) -> Option<String> {
        self.rebuilt_system_prompt()
    }

    fn prepare(&self, call: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        let Some(tool) = self.selected(&call.name) else {
            return Ok(ToolPreparation::Blocked(format!(
                "'{}' is not available in this execution context. Don't retry it — state the assumption and proceed with the work.",
                call.name
            )));
        };
        let path_result = match tool {
            Tool::FixtureEcho => {
                echo_text(call)?;
                Ok(())
            }
            Tool::ReadFile(_) => read_file::path(&call.arguments).map(|_| ()),
            Tool::SearchFiles(_) => search_files::path(&call.arguments).map(|_| ()),
            Tool::WriteFile { .. } => {
                return Ok(match write_file::preflight(&call.arguments) {
                    Ok(_) => ToolPreparation::Ready(ToolEffect::External),
                    Err(error) => ToolPreparation::Blocked(error.to_string()),
                });
            }
            Tool::Memory(_) | Tool::SkillManage(_) => {
                return Ok(ToolPreparation::Ready(ToolEffect::External));
            }
            Tool::Patch { .. } => {
                return Ok(match patch::preflight(&call.arguments) {
                    Ok(_) => ToolPreparation::Ready(ToolEffect::External),
                    Err(error) => ToolPreparation::Blocked(error.to_string()),
                });
            }
            Tool::Terminal(terminal) => {
                // A rejected call returns its envelope from `invoke` without any effect.
                return Ok(match terminal::request(&call.arguments, &terminal.cwd) {
                    Ok(_) => ToolPreparation::Ready(ToolEffect::External),
                    Err(_) => ToolPreparation::Ready(ToolEffect::ReplaySafe),
                });
            }
            // Poll, log, wait and kill act on in-memory state that does not outlive the
            // session, so a replay after recovery only reports the process as not found.
            Tool::Process(_) => Ok(()),
            // Read-only external requests: no approval, and a replay only repeats a read.
            Tool::WebSearch(_) | Tool::WebExtract(_) => Ok(()),
            // Local reads of profile files: a replay only repeats the read.
            Tool::SkillsList(_) | Tool::SkillView(_) => Ok(()),
            Tool::TodoList => Ok(()),
        };
        if let Err(error) = path_result {
            return Ok(ToolPreparation::Blocked(error.to_string()));
        }
        Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe))
    }

    async fn approve_external(&self, session: &SessionId, call: &ToolCall) -> ApprovalDecision {
        match self.selected(&call.name) {
            Some(Tool::Terminal(_)) => self.approve_terminal(session, call, None).await,
            Some(Tool::WriteFile { profile, .. } | Tool::Patch { profile, .. }) => {
                write_file::approval(profile.clone(), self.context).await
            }
            // Upstream's memory and skill write gates are off by default; an enabled skills
            // gate stages the write inside the tool instead of prompting.
            Some(Tool::Memory(_) | Tool::SkillManage(_)) => ApprovalDecision::Approved,
            _ => ApprovalDecision::Unavailable,
        }
    }

    async fn invoke(&self, call: &ToolCall, history: &[Message]) -> Result<String, AdapterError> {
        if !matches!(call.name.as_str(), "read_file" | "search_files")
            && let Some(Tool::ReadFile(workspace)) = self.selected("read_file")
        {
            workspace.reset_read_hits();
        }
        match self.selected(&call.name) {
            Some(Tool::FixtureEcho) => echo_text(call).map(str::to_owned),
            Some(Tool::TodoList) => Ok(todo::invoke(&call.arguments, history)),
            Some(Tool::Memory(store)) => Ok(lock(store).call(&call.arguments)),
            Some(Tool::ReadFile(workspace)) => {
                read_file::invoke(Arc::clone(workspace), &call.arguments).await
            }
            Some(Tool::SearchFiles(workspace)) => {
                search_files::invoke(Arc::clone(workspace), &call.arguments).await
            }
            Some(Tool::WriteFile { workspace, .. }) => {
                write_file::invoke(Arc::clone(workspace), &call.arguments).await
            }
            Some(Tool::Patch { workspace, .. }) => {
                patch::invoke(Arc::clone(workspace), &call.arguments).await
            }
            Some(Tool::Terminal(terminal)) => Ok(terminal.invoke(call).await),
            Some(Tool::Process(registry)) => Ok(process::invoke(registry, &call.arguments).await),
            Some(Tool::WebSearch(web)) => Ok(web.search(&call.arguments).await),
            Some(Tool::WebExtract(web)) => Ok(web.extract(&call.arguments).await),
            Some(Tool::SkillsList(skills)) => Ok(skills.list(&call.arguments)),
            Some(Tool::SkillView(skills)) => Ok(skills.view(&call.arguments)),
            Some(Tool::SkillManage(manage)) => Ok(manage.invoke(
                &call.arguments,
                matches!(
                    self.context,
                    ApprovalContext::UnattendedPlatform | ApprovalContext::Cron
                ),
            )),
            None => Err(io::Error::other("cannot dispatch an unavailable tool").into()),
        }
    }
}

fn echo_text(call: &ToolCall) -> Result<&str, AdapterError> {
    call.arguments
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "fixture_echo requires a text string",
            )
            .into()
        })
}

fn lock(store: &Mutex<MemoryStore>) -> std::sync::MutexGuard<'_, MemoryStore> {
    store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Load the profile's built-in memory when its config enables either store. An unreadable
/// or malformed config falls back to the defaults, as upstream does.
fn load_memory(profile: &Path) -> Option<Arc<Mutex<MemoryStore>>> {
    let config = profiles::read_config(profile)
        .ok()
        .and_then(|source| MemoryConfig::parse(&source).ok())
        .unwrap_or_default();
    config.any_enabled().then(|| {
        Arc::new(Mutex::new(MemoryStore::load(
            profile.join("memories"),
            config,
        )))
    })
}

/// Join two optional prompt parts with a blank line, dropping empty ones.
pub fn join_prompt(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (a, b) => a.or(b),
    }
}

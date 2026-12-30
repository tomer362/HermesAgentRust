//! The tool registry, modelled on upstream `tools/registry.py` + `toolsets.py`.
//!
//! Every model-facing tool is one [`ToolEntry`] in [`ALL`]: its name, toolset membership, effect
//! class, availability check and constructor. Toolsets are named groups ([`TOOLSETS`]) resolved
//! against the registry, so adding a tool means adding a module and one table entry rather than
//! editing a central `match`. The order of [`ALL`] is the order tools are offered in a request.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hermes_runtime::ToolEffect;

use crate::browser::{self, Browser};
use crate::catalog::{self, CatalogTool};
use crate::clarify::{self, Clarify};
use crate::computer_use::{self, ComputerUse};
use crate::connections::{self, ConnectionsTool};
use crate::cronjob_manage;
use crate::delegate_task;
use crate::desktop_project::{self, DesktopProjectTool};
use crate::desktop_ui::{self, DesktopKind, DesktopTool, NoDesktop};
use crate::dispatcher::Tool;
use crate::execute_code::{self, ExecuteCode};
use crate::image_generate::ImageGenerate;
use crate::kanban::{KanbanContext, KanbanKind, KanbanTool};
use crate::kanban_goal::{GoalJudge, ProductionGoalJudge};
use crate::lsp::LspService;
use crate::lsp_diagnostics;
use crate::memory_tool::MemoryStore;
use crate::messaging::{
    self, MessageAgentTool, MessagingContext, PlatformMessenger, ReactToMessageTool,
};
use crate::session_search::{self, SessionSearch};
use crate::setup_beat::{self, SetupBeatTool};
use crate::skill_manage::{self, SkillManage};
use crate::skills_tool::{self, SkillsTool};
use crate::speech::{TextToSpeech, TranscribeAudio};
use crate::terminal::{Terminal, background::Registry, process};
use crate::video_generate::VideoGenerate;
use crate::video_xai::{self, XaiVideoAction, XaiVideoTool};
use crate::vision_analyze::VisionAnalyze;
use crate::web::{self, Web};
use crate::workspace::Workspace;
use crate::x_search::XSearch;

/// A named group of tools (upstream `TOOLSETS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Toolset(&'static str);

impl Toolset {
    pub const TODO: Self = Self("todo");
    pub const CLARIFY: Self = Self("clarify");
    pub const FILE: Self = Self("file");
    pub const TERMINAL: Self = Self("terminal");
    pub const CODE_EXECUTION: Self = Self("code_execution");
    pub const MEMORY: Self = Self("memory");
    pub const WEB: Self = Self("web");
    pub const SEARCH: Self = Self("search");
    pub const VISION: Self = Self("vision");
    pub const VIDEO: Self = Self("video");
    pub const IMAGE_GEN: Self = Self("image_gen");
    pub const VIDEO_GEN: Self = Self("video_gen");
    pub const TTS: Self = Self("tts");
    pub const STT: Self = Self("stt");
    pub const SESSION_SEARCH: Self = Self("session_search");
    pub const SKILLS: Self = Self("skills");
    pub const CRONJOB: Self = Self("cronjob");
    pub const DELEGATION: Self = Self("delegation");
    pub const BROWSER: Self = Self("browser");
    pub const BROWSER_CDP: Self = Self("browser-cdp");
    pub const BROWSER_USE: Self = Self("browser-use");
    pub const COMPUTER_USE: Self = Self("computer_use");
    pub const KANBAN: Self = Self("kanban");
    pub const MESSAGING: Self = Self("messaging");
    pub const X_SEARCH: Self = Self("x_search");
    pub const DESKTOP_UI: Self = Self("desktop_ui");
    pub const PROJECT: Self = Self("project");
    pub const CATALOG: Self = Self("catalog");
    pub const CONNECTIONS: Self = Self("connections");
    pub const ONBOARDING: Self = Self("onboarding");

    pub fn name(self) -> &'static str {
        self.0
    }

    /// The toolset spelled exactly `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        TOOLSETS.iter().find(|toolset| toolset.0 == name).copied()
    }
}

/// Every toolset this port implements, in the order `--toolset` lists them.
pub const TOOLSETS: &[Toolset] = &[
    Toolset::TODO,
    Toolset::CLARIFY,
    Toolset::FILE,
    Toolset::TERMINAL,
    Toolset::CODE_EXECUTION,
    Toolset::MEMORY,
    Toolset::WEB,
    Toolset::SEARCH,
    Toolset::VISION,
    Toolset::VIDEO,
    Toolset::IMAGE_GEN,
    Toolset::VIDEO_GEN,
    Toolset::TTS,
    Toolset::STT,
    Toolset::SESSION_SEARCH,
    Toolset::SKILLS,
    Toolset::CRONJOB,
    Toolset::DELEGATION,
    Toolset::BROWSER,
    Toolset::BROWSER_CDP,
    Toolset::BROWSER_USE,
    Toolset::COMPUTER_USE,
    Toolset::KANBAN,
    Toolset::MESSAGING,
    Toolset::X_SEARCH,
    Toolset::DESKTOP_UI,
    Toolset::PROJECT,
    Toolset::CATALOG,
    Toolset::CONNECTIONS,
    Toolset::ONBOARDING,
];

/// The names of [`TOOLSETS`].
pub fn toolset_names() -> impl Iterator<Item = &'static str> {
    TOOLSETS.iter().map(|toolset| toolset.0)
}

/// What a tool may do, which decides how a call is approved and replayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectClass {
    /// Reads only; a replay after recovery just repeats the read.
    ReadOnly,
    /// Changes workspace files; needs approval.
    WorkspaceWrite,
    /// Acts outside a replay-safe boundary (processes, profile stores).
    External,
}

impl EffectClass {
    pub fn runtime_effect(self) -> ToolEffect {
        match self {
            Self::ReadOnly => ToolEffect::ReplaySafe,
            Self::WorkspaceWrite | Self::External => ToolEffect::External,
        }
    }

    pub fn is_read_only(self) -> bool {
        self == Self::ReadOnly
    }
}

/// How a call's approval is decided (model-facing tool metadata).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalPolicy {
    /// No human approval prompt; read-only or an ordinary registered tool.
    Auto,
    /// The tool enforces its own authorization/scope checks and fails closed.
    SelfChecked,
    /// The runtime prompts through the trusted approval channel.
    Prompt,
    /// Unavailable without a trusted prompt surface; fail closed.
    FailClosed,
}

/// Metadata surfaced for a registered tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolMetadata {
    pub name: &'static str,
    pub toolset: Option<&'static str>,
    pub effect: EffectClass,
    pub approval: ApprovalPolicy,
    pub read_only: bool,
}

/// What a tool's availability check and constructor read while a tool set is assembled.
pub struct BuildEnv {
    pub profile: PathBuf,
    pub workspace: Option<Arc<Workspace>>,
    pub memory: Option<Arc<Mutex<MemoryStore>>>,
    skills: Option<Arc<SkillsTool>>,
    web: Option<Arc<Web>>,
    browser: Option<Arc<Browser>>,
    pub(crate) lsp: Arc<LspService>,
    pub(crate) process_registry: Option<Arc<Registry>>,
    pub kanban: KanbanContext,
    pub kanban_goal_judge: Option<Arc<dyn GoalJudge>>,
    pub messaging: MessagingContext,
    pub platform_messenger: Option<Arc<dyn PlatformMessenger>>,
}

impl BuildEnv {
    pub fn new(
        profile: &Path,
        workspace: Option<Arc<Workspace>>,
        memory: Option<Arc<Mutex<MemoryStore>>>,
    ) -> Self {
        Self {
            profile: profile.to_owned(),
            workspace,
            memory,
            skills: None,
            web: None,
            browser: None,
            lsp: LspService::for_profile(Some(profile)),
            process_registry: None,
            kanban: KanbanContext::from_env(profile),
            kanban_goal_judge: None,
            messaging: MessagingContext::from_env(profile),
            platform_messenger: None,
        }
    }

    fn skills(&mut self) -> Arc<SkillsTool> {
        let profile = &self.profile;
        Arc::clone(
            self.skills
                .get_or_insert_with(|| Arc::new(SkillsTool::new(profile))),
        )
    }

    fn web(&mut self) -> Arc<Web> {
        let profile = &self.profile;
        Arc::clone(self.web.get_or_insert_with(|| Arc::new(Web::new(profile))))
    }

    fn browser(&mut self) -> Arc<Browser> {
        let profile = &self.profile;
        Arc::clone(
            self.browser
                .get_or_insert_with(|| Arc::new(Browser::new(profile))),
        )
    }

    fn workspace(&self) -> Arc<Workspace> {
        Arc::clone(
            self.workspace
                .as_ref()
                .expect("a workspace tool is built only when its check passed"),
        )
    }
}

/// One registered tool (upstream `ToolEntry`).
pub struct ToolEntry {
    pub name: &'static str,
    /// Extra names that select this tool.
    pub aliases: &'static [&'static str],
    /// The toolset offering it; `None` for the test-only fixture tool.
    pub toolset: Option<Toolset>,
    /// Extra toolsets that also offer this tool (e.g. `search` is the `web_search` subset).
    pub extra_toolsets: &'static [Toolset],
    pub effect: EffectClass,
    /// The tool enforces its own write policy (staging, gates) instead of the shared approval.
    pub native_write_policy: bool,
    /// How approval is resolved for this tool (metadata for the model/runtime).
    pub approval: ApprovalPolicy,
    /// Availability (upstream `check_fn`).
    pub check: fn(&BuildEnv) -> bool,
    pub build: fn(&mut BuildEnv) -> Tool,
    /// Legacy call-shape keys a handler still accepts even though the schema does not list them.
    pub compat_args: &'static [&'static str],
    /// Required keys the handler validates itself (not refused by the generic missing-arg check).
    pub self_checked_args: &'static [&'static str],
}

fn always(_: &BuildEnv) -> bool {
    true
}

fn has_memory(env: &BuildEnv) -> bool {
    env.memory.is_some()
}

fn has_workspace(env: &BuildEnv) -> bool {
    env.workspace.is_some()
}

const fn entry(
    name: &'static str,
    toolset: Option<Toolset>,
    effect: EffectClass,
    check: fn(&BuildEnv) -> bool,
    build: fn(&mut BuildEnv) -> Tool,
) -> ToolEntry {
    ToolEntry {
        name,
        aliases: &[],
        toolset,
        extra_toolsets: &[],
        effect,
        native_write_policy: false,
        approval: ApprovalPolicy::Auto,
        check,
        build,
        compat_args: &[],
        self_checked_args: &[],
    }
}

fn kanban_visible(env: &BuildEnv) -> bool {
    !env.kanban.actor.delegated_child
}

fn kanban_orchestrator(env: &BuildEnv) -> bool {
    !env.kanban.actor.delegated_child && env.kanban.actor.worker_task.is_none()
}

fn messaging_visible(env: &BuildEnv) -> bool {
    !env.kanban.actor.delegated_child
}

fn connections_visible(env: &BuildEnv) -> bool {
    crate::connections::check_enabled(&env.profile)
}

fn build_desktop_tool(env: &mut BuildEnv, kind: DesktopKind) -> Tool {
    let _ = env;
    Tool::Desktop(Arc::new(DesktopTool::new(kind, Arc::new(NoDesktop))))
}

fn build_kanban(env: &mut BuildEnv, kind: KanbanKind) -> Tool {
    let tool = KanbanTool::new(kind, env.profile.clone(), env.kanban.clone());
    let judge = env
        .kanban_goal_judge
        .clone()
        .unwrap_or_else(|| Arc::new(ProductionGoalJudge::new(&env.profile, None)));
    Tool::Kanban(Arc::new(tool.with_goal_judge(judge)))
}

fn build_message_agent(env: &mut BuildEnv) -> Tool {
    let mut tool = MessageAgentTool::new(env.messaging.clone());
    tool.messenger = env.platform_messenger.clone();
    Tool::MessageAgent(Arc::new(tool))
}

fn build_react_to_message(env: &mut BuildEnv) -> Tool {
    let mut tool = ReactToMessageTool::new(env.messaging.clone());
    tool.messenger = env.platform_messenger.clone();
    Tool::ReactToMessage(Arc::new(tool))
}

/// Every tool, in the order a request offers them.
pub static ALL: &[ToolEntry] = &[
    entry("fixture_echo", None, EffectClass::ReadOnly, always, |_| {
        Tool::FixtureEcho
    }),
    ToolEntry {
        aliases: &["todo"],
        ..entry(
            "todo_list",
            Some(Toolset::TODO),
            EffectClass::ReadOnly,
            always,
            |_| Tool::TodoList,
        )
    },
    entry(
        session_search::TOOL,
        Some(Toolset::SESSION_SEARCH),
        EffectClass::ReadOnly,
        always,
        |env| Tool::SessionSearch(Arc::new(SessionSearch::new(&env.profile))),
    ),
    ToolEntry {
        self_checked_args: &["questions"],
        ..entry(
            clarify::TOOL,
            Some(Toolset::CLARIFY),
            EffectClass::ReadOnly,
            always,
            |_| Tool::Clarify(Arc::new(Clarify::new(None))),
        )
    },
    ToolEntry {
        native_write_policy: true,
        compat_args: &["action", "content", "old_text", "new_text"],
        self_checked_args: &["target", "operations"],
        ..entry(
            "memory",
            Some(Toolset::MEMORY),
            EffectClass::External,
            has_memory,
            |env| Tool::Memory(Arc::clone(env.memory.as_ref().expect("memory checked"))),
        )
    },
    entry(
        skills_tool::LIST_TOOL,
        Some(Toolset::SKILLS),
        EffectClass::ReadOnly,
        always,
        |env| Tool::SkillsList(env.skills()),
    ),
    entry(
        skills_tool::VIEW_TOOL,
        Some(Toolset::SKILLS),
        EffectClass::ReadOnly,
        always,
        |env| Tool::SkillView(env.skills()),
    ),
    ToolEntry {
        native_write_policy: true,
        compat_args: &[
            "action",
            "name",
            "content",
            "category",
            "file_path",
            "file_content",
            "old_string",
            "new_string",
            "replace_all",
        ],
        ..entry(
            skill_manage::TOOL,
            Some(Toolset::SKILLS),
            EffectClass::External,
            always,
            |env| Tool::SkillManage(Arc::new(SkillManage::new(&env.profile))),
        )
    },
    ToolEntry {
        extra_toolsets: &[Toolset::SEARCH],
        ..entry(
            web::SEARCH_TOOL,
            Some(Toolset::WEB),
            EffectClass::ReadOnly,
            always,
            |env| Tool::WebSearch(env.web()),
        )
    },
    entry(
        web::EXTRACT_TOOL,
        Some(Toolset::WEB),
        EffectClass::ReadOnly,
        always,
        |env| Tool::WebExtract(env.web()),
    ),
    ToolEntry {
        self_checked_args: &["question"],
        ..entry(
            crate::vision_analyze::VISION_TOOL,
            Some(Toolset::VISION),
            EffectClass::ReadOnly,
            |env| VisionAnalyze::available(&env.profile),
            |env| Tool::VisionAnalyze(Arc::new(VisionAnalyze::new(&env.profile))),
        )
    },
    ToolEntry {
        self_checked_args: &["question"],
        ..entry(
            crate::vision_analyze::VIDEO_TOOL,
            Some(Toolset::VIDEO),
            EffectClass::ReadOnly,
            |env| VisionAnalyze::available(&env.profile),
            |env| Tool::VideoAnalyze(Arc::new(VisionAnalyze::new(&env.profile))),
        )
    },
    ToolEntry {
        native_write_policy: true,
        ..entry(
            crate::image_generate::TOOL,
            Some(Toolset::IMAGE_GEN),
            EffectClass::External,
            |env| ImageGenerate::available(&env.profile),
            |env| Tool::ImageGenerate(Arc::new(ImageGenerate::new(&env.profile))),
        )
    },
    ToolEntry {
        native_write_policy: true,
        ..entry(
            crate::video_generate::TOOL,
            Some(Toolset::VIDEO_GEN),
            EffectClass::External,
            |env| VideoGenerate::available(&env.profile),
            |env| Tool::VideoGenerate(Arc::new(VideoGenerate::new(&env.profile))),
        )
    },
    ToolEntry {
        native_write_policy: true,
        ..entry(
            video_xai::EDIT_TOOL,
            Some(Toolset::VIDEO_GEN),
            EffectClass::External,
            |env| XaiVideoTool::available(&env.profile),
            |env| {
                Tool::VideoXai(Arc::new(XaiVideoTool::new(
                    &env.profile,
                    XaiVideoAction::Edit,
                )))
            },
        )
    },
    ToolEntry {
        native_write_policy: true,
        ..entry(
            video_xai::EXTEND_TOOL,
            Some(Toolset::VIDEO_GEN),
            EffectClass::External,
            |env| XaiVideoTool::available(&env.profile),
            |env| {
                Tool::VideoXai(Arc::new(XaiVideoTool::new(
                    &env.profile,
                    XaiVideoAction::Extend,
                )))
            },
        )
    },
    ToolEntry {
        native_write_policy: true,
        compat_args: &["voice_id", "find_voices"],
        ..entry(
            crate::speech::TTS_TOOL,
            Some(Toolset::TTS),
            EffectClass::WorkspaceWrite,
            |env| TextToSpeech::available(&env.profile),
            |env| Tool::TextToSpeech(Arc::new(TextToSpeech::new(&env.profile))),
        )
    },
    ToolEntry {
        aliases: &["transcription", "transcribe"],
        ..entry(
            crate::speech::TRANSCRIBE_TOOL,
            Some(Toolset::STT),
            EffectClass::ReadOnly,
            |env| TranscribeAudio::available(&env.profile),
            |env| Tool::TranscribeAudio(Arc::new(TranscribeAudio::new(&env.profile))),
        )
    },
    entry(
        "read_file",
        Some(Toolset::FILE),
        EffectClass::ReadOnly,
        has_workspace,
        |env| Tool::ReadFile(env.workspace()),
    ),
    ToolEntry {
        compat_args: &["mode", "patch", "cross_profile"],
        self_checked_args: &["pattern"],
        ..entry(
            "search_files",
            Some(Toolset::FILE),
            EffectClass::ReadOnly,
            has_workspace,
            |env| Tool::SearchFiles(env.workspace()),
        )
    },
    entry(
        lsp_diagnostics::TOOL,
        Some(Toolset::FILE),
        EffectClass::ReadOnly,
        has_workspace,
        |env| Tool::LspDiagnostics {
            workspace: env.workspace(),
            lsp: Arc::clone(&env.lsp),
        },
    ),
    ToolEntry {
        compat_args: &["cross_profile"],
        ..entry(
            "write_file",
            Some(Toolset::FILE),
            EffectClass::WorkspaceWrite,
            has_workspace,
            |env| Tool::WriteFile {
                workspace: env.workspace(),
                profile: env.profile.clone(),
                lsp: Arc::clone(&env.lsp),
            },
        )
    },
    ToolEntry {
        compat_args: &["mode", "patch", "cross_profile"],
        ..entry(
            "patch",
            Some(Toolset::FILE),
            EffectClass::WorkspaceWrite,
            has_workspace,
            |env| Tool::Patch {
                workspace: env.workspace(),
                profile: env.profile.clone(),
                lsp: Arc::clone(&env.lsp),
            },
        )
    },
    ToolEntry {
        compat_args: &["code", "notify_on_complete", "watch_patterns"],
        ..entry(
            "terminal",
            Some(Toolset::TERMINAL),
            EffectClass::External,
            has_workspace,
            |env| {
                let terminal =
                    Terminal::new(env.workspace().root_path().to_owned(), env.profile.clone());
                env.process_registry = Some(terminal.registry());
                Tool::Terminal(Box::new(terminal))
            },
        )
    },
    ToolEntry {
        native_write_policy: true,
        ..entry(
            cronjob_manage::TOOL,
            Some(Toolset::CRONJOB),
            EffectClass::External,
            always,
            |env| Tool::CronjobManage(Arc::new(cronjob_manage::CronjobManage::new(&env.profile))),
        )
    },
    entry(
        process::TOOL,
        Some(Toolset::TERMINAL),
        EffectClass::ReadOnly,
        has_workspace,
        |env| {
            Tool::Process(Arc::clone(
                env.process_registry
                    .as_ref()
                    .expect("process is built after terminal"),
            ))
        },
    ),
    ToolEntry {
        compat_args: &["command"],
        self_checked_args: &["code"],
        ..entry(
            execute_code::TOOL,
            Some(Toolset::CODE_EXECUTION),
            EffectClass::External,
            has_workspace,
            |env| {
                Tool::ExecuteCode(ExecuteCode::new(
                    env.profile.clone(),
                    env.workspace().root_path().to_owned(),
                ))
            },
        )
    },
    entry(
        browser::BROWSER_CDP_TOOL,
        Some(Toolset::BROWSER_CDP),
        EffectClass::External,
        |env| browser::cdp_available(&env.profile),
        |env| Tool::BrowserCdp(env.browser()),
    ),
    entry(
        browser::BROWSER_DIALOG_TOOL,
        Some(Toolset::BROWSER_CDP),
        EffectClass::External,
        |env| browser::cdp_available(&env.profile),
        |env| Tool::BrowserDialog(env.browser()),
    ),
    entry(
        browser::BROWSER_EXEC_TOOL,
        Some(Toolset::BROWSER_USE),
        EffectClass::External,
        always,
        |env| Tool::BrowserExec(env.browser()),
    ),
    entry(
        browser::BROWSER_VAULT_TOOL,
        Some(Toolset::BROWSER),
        EffectClass::External,
        |env| browser::vault_available(&env.profile),
        |env| Tool::BrowserVault(env.browser()),
    ),
    entry(
        computer_use::TOOL,
        Some(Toolset::COMPUTER_USE),
        EffectClass::External,
        |env| ComputerUse::available(&env.profile),
        |env| Tool::ComputerUse(Arc::new(ComputerUse::new(&env.profile))),
    ),
    ToolEntry {
        compat_args: &[
            "goal",
            "context",
            "images",
            "max_iterations",
            "output_schema",
            "role",
        ],
        ..entry(
            delegate_task::TOOL,
            Some(Toolset::DELEGATION),
            EffectClass::External,
            always,
            |_| Tool::DelegateTask(Arc::new(delegate_task::DelegateTask::new())),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::Auto,
        ..entry(
            "kanban_show",
            Some(Toolset::KANBAN),
            EffectClass::ReadOnly,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::Show),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::Auto,
        ..entry(
            "kanban_list",
            Some(Toolset::KANBAN),
            EffectClass::ReadOnly,
            kanban_orchestrator,
            |env| build_kanban(env, KanbanKind::List),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            "kanban_complete",
            Some(Toolset::KANBAN),
            EffectClass::External,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::Complete),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            "kanban_block",
            Some(Toolset::KANBAN),
            EffectClass::External,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::Block),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            "kanban_schedule",
            Some(Toolset::KANBAN),
            EffectClass::External,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::Schedule),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            "kanban_request_review",
            Some(Toolset::KANBAN),
            EffectClass::External,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::RequestReview),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            "kanban_request_changes",
            Some(Toolset::KANBAN),
            EffectClass::External,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::RequestChanges),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            "kanban_heartbeat",
            Some(Toolset::KANBAN),
            EffectClass::External,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::Heartbeat),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            "kanban_comment",
            Some(Toolset::KANBAN),
            EffectClass::External,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::Comment),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            "kanban_attach",
            Some(Toolset::KANBAN),
            EffectClass::External,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::Attach),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            "kanban_attach_url",
            Some(Toolset::KANBAN),
            EffectClass::External,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::AttachUrl),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::Auto,
        ..entry(
            "kanban_attachments",
            Some(Toolset::KANBAN),
            EffectClass::ReadOnly,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::Attachments),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            "kanban_create",
            Some(Toolset::KANBAN),
            EffectClass::External,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::Create),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            "kanban_unblock",
            Some(Toolset::KANBAN),
            EffectClass::External,
            kanban_orchestrator,
            |env| build_kanban(env, KanbanKind::Unblock),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            "kanban_link",
            Some(Toolset::KANBAN),
            EffectClass::External,
            kanban_visible,
            |env| build_kanban(env, KanbanKind::Link),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            messaging::MESSAGE_AGENT_TOOL,
            Some(Toolset::MESSAGING),
            EffectClass::External,
            messaging_visible,
            build_message_agent,
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        self_checked_args: &["emoji"],
        ..entry(
            messaging::REACT_TO_MESSAGE_TOOL,
            Some(Toolset::MESSAGING),
            EffectClass::External,
            messaging_visible,
            build_react_to_message,
        )
    },
    entry(
        crate::x_search::TOOL,
        Some(Toolset::X_SEARCH),
        EffectClass::ReadOnly,
        |env| XSearch::available(&env.profile),
        |env| Tool::XSearch(Arc::new(XSearch::new(&env.profile))),
    ),
    ToolEntry {
        approval: ApprovalPolicy::Auto,
        ..entry(
            desktop_ui::READ_TERMINAL_TOOL,
            Some(Toolset::DESKTOP_UI),
            EffectClass::ReadOnly,
            always,
            |env| build_desktop_tool(env, DesktopKind::ReadTerminal),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            desktop_ui::CLOSE_TERMINAL_TOOL,
            Some(Toolset::DESKTOP_UI),
            EffectClass::External,
            always,
            |env| build_desktop_tool(env, DesktopKind::CloseTerminal),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            desktop_ui::DESKTOP_PREVIEW_TOOL,
            Some(Toolset::DESKTOP_UI),
            EffectClass::External,
            always,
            |env| build_desktop_tool(env, DesktopKind::DesktopPreview),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            desktop_ui::DRIVE_PREVIEW_TOOL,
            Some(Toolset::DESKTOP_UI),
            EffectClass::External,
            always,
            |env| build_desktop_tool(env, DesktopKind::DrivePreview),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            desktop_ui::ANNOTATE_PREVIEW_TOOL,
            Some(Toolset::DESKTOP_UI),
            EffectClass::External,
            always,
            |env| build_desktop_tool(env, DesktopKind::AnnotatePreview),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            desktop_ui::FOCUS_PANE_TOOL,
            Some(Toolset::DESKTOP_UI),
            EffectClass::External,
            always,
            |env| build_desktop_tool(env, DesktopKind::FocusPane),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::Auto,
        ..entry(
            desktop_ui::READ_WINDOW_BELOW_TOOL,
            Some(Toolset::DESKTOP_UI),
            EffectClass::ReadOnly,
            always,
            |env| build_desktop_tool(env, DesktopKind::ReadWindowBelow),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            desktop_ui::GUI_TOUR_TOOL,
            Some(Toolset::DESKTOP_UI),
            EffectClass::External,
            |env| desktop_ui::tours_enabled(&env.profile),
            |env| build_desktop_tool(env, DesktopKind::GuiTour),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            desktop_ui::SET_THEME_TOOL,
            Some(Toolset::DESKTOP_UI),
            EffectClass::External,
            always,
            |env| build_desktop_tool(env, DesktopKind::SetTheme),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            desktop_ui::SHOW_TIP_TOOL,
            Some(Toolset::DESKTOP_UI),
            EffectClass::External,
            |env| desktop_ui::tips_enabled(&env.profile),
            |env| build_desktop_tool(env, DesktopKind::ShowTip),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            desktop_project::TOOL,
            Some(Toolset::PROJECT),
            EffectClass::External,
            always,
            |env| Tool::DesktopProject(Arc::new(DesktopProjectTool::new(&env.profile))),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            catalog::TOOL,
            Some(Toolset::CATALOG),
            EffectClass::External,
            always,
            |env| Tool::ManageCatalog(Arc::new(CatalogTool::new(&env.profile))),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            connections::TOOL,
            Some(Toolset::CONNECTIONS),
            EffectClass::External,
            connections_visible,
            |env| Tool::ManageConnections(Arc::new(ConnectionsTool::new(&env.profile))),
        )
    },
    ToolEntry {
        approval: ApprovalPolicy::SelfChecked,
        ..entry(
            setup_beat::TOOL,
            Some(Toolset::ONBOARDING),
            EffectClass::External,
            always,
            |env| Tool::SetupBeat(Arc::new(SetupBeatTool::new(&env.profile))),
        )
    },
];

/// The tools `toolsets` offer in `env`, in registry order. `fixture_echo` adds the test tool.
pub fn resolve(fixture_echo: bool, toolsets: &[Toolset], env: &mut BuildEnv) -> Vec<Tool> {
    let mut tools = Vec::new();
    for entry in ALL {
        let selected = match entry.toolset {
            None => fixture_echo,
            Some(_) => toolsets.iter().any(|toolset| entry.offers(*toolset)),
        };
        if selected && (entry.check)(env) {
            tools.push((entry.build)(env));
        }
    }
    let enabled: Vec<String> = tools.iter().map(|tool| tool.name().to_owned()).collect();
    for tool in &mut tools {
        if let Tool::ExecuteCode(execute) = tool {
            execute.set_enabled_tools(enabled.iter().cloned());
        }
    }
    tools
}

/// The registered tool named `name` (or one of its aliases).
pub fn lookup(name: &str) -> Option<&'static ToolEntry> {
    ALL.iter()
        .find(|entry| entry.name == name || entry.aliases.contains(&name))
}

impl ToolEntry {
    /// Whether `toolset` offers this tool (primary toolset or a subset membership).
    pub fn offers(&self, toolset: Toolset) -> bool {
        self.toolset == Some(toolset) || self.extra_toolsets.contains(&toolset)
    }
}

/// The toolset a native tool belongs to, for `fallback_for_toolsets` / `requires_toolsets`.
pub fn toolset_of(name: &str) -> Option<&'static str> {
    lookup(name)?.toolset.map(Toolset::name)
}

/// Model-facing metadata for a registered tool: toolset, effect class, approval policy and
/// whether it is read-only.
pub fn metadata(name: &str) -> Option<ToolMetadata> {
    let entry = lookup(name)?;
    Some(ToolMetadata {
        name: entry.name,
        toolset: entry.toolset.map(Toolset::name),
        effect: entry.effect,
        approval: entry.approval,
        read_only: entry.effect.is_read_only(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn session_search_is_offered_in_its_toolset() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        let mut env = BuildEnv::new(&profile, None, None);
        let tools = resolve(false, &[Toolset::SESSION_SEARCH], &mut env);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "session_search");
    }
}

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hermes_contracts::{Message, SessionId, ToolCall};
use hermes_runtime::subagent::{BackgroundSubagentRegistry, SubagentHost};
use hermes_runtime::{
    AdapterError, ApprovalDecision, ToolDispatcher, ToolEffect, ToolPreparation, TurnHooks,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::arg_coercion::coerce_args_with_schema;
use crate::arg_validation::{check_tool_args, flag_unknown_args, parameters_from_definition};
use hermes_runtime::compaction::marker::compression_artifact_argument_paths;

const PRUNED_TOOL_ARGUMENTS_ERROR: &str = "suspected_pruned_tool_arguments";
const PRUNED_TOOL_ARGUMENTS_MESSAGE: &str = concat!(
    "Tool was not executed because effect-capable arguments contain a Hermes context-compression artifact. ",
    "Recover the exact content from its durable source or re-read it, then issue a complete new call; ",
    "do not retry these arguments. To remove a marker that already landed in a file, match it by its ",
    "HERMES-CONTEXT-COMPRESSION prefix (e.g. a terminal sed on that line) instead of quoting the full marker."
);

fn pruned_argument_error(tool_name: &str, arguments: &Value) -> Option<String> {
    let effect_capable =
        registry::lookup(tool_name).is_none_or(|entry| !entry.effect.is_read_only());
    let paths = compression_artifact_argument_paths(arguments, effect_capable);
    if paths.is_empty() {
        return None;
    }
    Some(
        json!({
            "error": PRUNED_TOOL_ARGUMENTS_ERROR,
            "message": PRUNED_TOOL_ARGUMENTS_MESSAGE,
            "argument_paths": paths,
        })
        .to_string(),
    )
}
use crate::browser::{self, Browser};
use crate::catalog::CatalogTool;
use crate::clarify::{Clarify, ClarifyPrompt};
use crate::command_runner::{CommandRunner, ProcessCommandRunner};
use crate::computer_use::{self, ComputerUse};
use crate::connections::{ConnectionsTool, HostedConnectors, NoHostedConnectors};
use crate::connector_search::{CONNECTOR_BATCH_SENTINEL, is_connector_name, parse_connector_name};
use crate::cronjob_manage::CronjobManage;
use crate::deferral::{
    self, TOOL_CALL_NAME, TOOL_DESCRIBE_NAME, TOOL_SEARCH_NAME, ToolCatalog, ToolSearchConfig,
    ToolSpec,
};
use crate::delegate_task::DelegateTask;
use crate::desktop_project::DesktopProjectTool;
use crate::desktop_ui::{DesktopBackend, DesktopTool, NoDesktop};
use crate::execute_code::ExecuteCode;
use crate::image_generate::ImageGenerate;
use crate::kanban::{KanbanContext, KanbanKind, KanbanTool};
use crate::kanban_goal::{GoalJudge, ProductionGoalJudge};
use crate::lsp::LspService;
use crate::media_providers::{EnvManagedGateway, ManagedGateway, MediaProviderRegistry};
use crate::memory_provider::{
    MemoryManager, PRE_COMPRESS_CHECKPOINT_API_VERSION, ProviderToolContext,
    memory_provider_tools_enabled, normalize_tool_schema, with_manager,
};
use crate::memory_tool::{self, MemoryStore, Target};
use crate::messaging::{
    BotModeRuntime, MessageAgentTool, MessagingContext, PlatformMessenger, ReactToMessageTool,
};
use crate::registry::{self, BuildEnv, Toolset};
use crate::session_search::SessionSearch;
use crate::setup_beat::SetupBeatTool;
use crate::skill_manage::{self, SkillManage};
use crate::skills_tool::{self, SkillsTool};
use crate::speech::{TextToSpeech, TranscribeAudio};
use crate::terminal::{self, Terminal, background::Registry, process};
use crate::tool_names::invalid_tool_name_error;
use crate::video_generate::VideoGenerate;
use crate::video_xai::XaiVideoTool;
use crate::vision_analyze::VisionAnalyze;
use crate::web::{self, Web};
use crate::write_file::ApprovalContext;
use crate::x_search::XSearch;
use crate::{
    lsp_diagnostics, patch, profile_config, read_file, search_files, todo, workspace::Workspace,
    write_file,
};
use hermes_config::memory::MemoryConfig;
use hermes_exec::ToolBridge;

/// Toolsets the interactive `chat` CLI offers when no `--toolset` flag is given. Upstream
/// resolves `platform_toolsets.cli` and falls back to `hermes-cli`; the workspace-bound `file`
/// and `terminal` toolsets and `web` stay behind their explicit flags in this port.
pub fn cli_default_toolsets(source: &str) -> io::Result<Vec<Toolset>> {
    platform_default_toolsets(source, "cli")
}

/// Toolsets a session offers only when `platform_toolsets.<platform>` names them. Upstream's
/// bundles include some of these; in this port defaults and bundles never turn them on.
pub const OPT_IN_TOOLSETS: &[Toolset] = &[
    Toolset::X_SEARCH,
    Toolset::DESKTOP_UI,
    Toolset::PROJECT,
    Toolset::CATALOG,
    Toolset::CONNECTIONS,
    Toolset::ONBOARDING,
    Toolset::SESSION_SEARCH,
    Toolset::VISION,
    Toolset::VIDEO,
    Toolset::IMAGE_GEN,
    Toolset::VIDEO_GEN,
    Toolset::TTS,
    Toolset::STT,
    Toolset::BROWSER,
    Toolset::BROWSER_CDP,
    Toolset::BROWSER_USE,
    Toolset::COMPUTER_USE,
];

/// Same defaults as [`cli_default_toolsets`], resolved for an arbitrary platform key.
///
/// Platform-scoped toolset restrictions (`hermes_config::toolsets`) and the global
/// `agent.disabled_toolsets` suppression list run last, matching upstream `_get_platform_tools`.
/// Uses the process's activated profile root (if any) for credential-gated defaults.
pub fn platform_default_toolsets(source: &str, platform: &str) -> io::Result<Vec<Toolset>> {
    let profile = hermes_config::credentials::active_root();
    platform_default_toolsets_for_profile(profile.as_deref(), source, platform)
}

/// Profile-aware default resolution: like [`platform_default_toolsets`], and folds in upstream's
/// credential-gated defaults when the selected platform list is implicit (absent or names a
/// `hermes-*` composite):
///
/// * `x_search` when xAI OAuth/API-key credentials resolve
///   (`tools/toolsets.py::_composite_toolsets`);
/// * `connections` when connectors are enabled and a Nous gateway bearer exists
///   (`_HERMES_CORE_TOOLS` + `connectors_available`, without guest identity minting).
pub fn platform_default_toolsets_for_profile(
    profile: Option<&std::path::Path>,
    source: &str,
    platform: &str,
) -> io::Result<Vec<Toolset>> {
    let selected = hermes_config::toolsets::platform_toolsets(source, platform)?;
    let allowed =
        |name: &str| hermes_config::toolsets::toolset_allowed_for_platform(name, platform);
    let enabled = |name: &str| {
        allowed(name)
            && selected.as_ref().is_none_or(|names| {
                names.iter().any(|candidate| {
                    candidate == name
                        || hermes_config::toolsets::is_platform_meta_toolset(platform, candidate)
                })
            })
    };
    let mut toolsets: Vec<Toolset> = [
        ("todo", Toolset::TODO),
        ("clarify", Toolset::CLARIFY),
        ("memory", Toolset::MEMORY),
        ("skills", Toolset::SKILLS),
        ("cronjob", Toolset::CRONJOB),
        ("delegation", Toolset::DELEGATION),
    ]
    .into_iter()
    .filter(|(name, _)| enabled(name))
    .map(|(_, toolset)| toolset)
    .collect();
    // Kanban and the gateway messaging bridge are explicit workflow opt-ins, matching
    // upstream's `scoped_kanban_toolset_selection` (a default/bundle selection is not one).
    let explicitly = |name: &str| {
        allowed(name)
            && selected
                .as_ref()
                .is_some_and(|names| names.iter().any(|candidate| candidate == name))
    };
    if explicitly("kanban") && !toolsets.contains(&Toolset::KANBAN) {
        toolsets.push(Toolset::KANBAN);
    }
    if explicitly("messaging") && !toolsets.contains(&Toolset::MESSAGING) {
        toolsets.push(Toolset::MESSAGING);
    }
    let disabled = crate::toolset_scope::DisabledToolsets::load(source);
    if platform == "cli" {
        for (name, toolset) in configured_media_defaults(source) {
            if enabled(name) && !toolsets.contains(&toolset) {
                toolsets.push(toolset);
            }
        }
    }
    toolsets.extend(
        OPT_IN_TOOLSETS
            .iter()
            .filter(|toolset| explicitly(toolset.name())),
    );
    // Saved legacy toolsets/composites (`debugging`, `safe`, `web_tools`) reverse-map by tool
    // membership (`_explicit_toolsets` / `_configurable_subset_of`).
    if let Some(names) = selected.as_ref() {
        for toolset in
            crate::toolset_scope::expand_saved_composite_toolsets(names, platform, &disabled)
        {
            if !toolsets.contains(&toolset) {
                toolsets.push(toolset);
            }
        }
    }
    let implicit_bundle = selected.as_ref().is_none_or(|names| {
        names
            .iter()
            .any(|candidate| hermes_config::toolsets::is_platform_meta_toolset(platform, candidate))
    });
    if implicit_bundle && let Some(profile) = profile {
        if allowed("x_search")
            && !disabled.is_disabled("x_search")
            && !toolsets.contains(&Toolset::X_SEARCH)
            && XSearch::credentials_present(profile)
        {
            toolsets.push(Toolset::X_SEARCH);
        }
        if allowed("connections")
            && !disabled.is_disabled("connections")
            && !toolsets.contains(&Toolset::CONNECTIONS)
            && crate::hosted_connectors::connections_available(profile)
        {
            toolsets.push(Toolset::CONNECTIONS);
        }
    }
    if selected.is_some() {
        let mut enabled_names: Vec<String> = toolsets
            .iter()
            .map(|toolset| toolset.name().to_owned())
            .collect();
        let composite_tools: Vec<&'static str> = toolsets
            .iter()
            .flat_map(|toolset| crate::toolset_scope::tool_names_for_toolset(toolset.name()))
            .collect();
        crate::toolset_scope::enable_recently_shipped_toolsets(
            &mut enabled_names,
            source,
            platform,
            crate::toolset_scope::RECENTLY_SHIPPED_TOOLSETS,
            &composite_tools,
        );
        for name in enabled_names {
            if let Some(toolset) = Toolset::from_name(&name)
                && !toolsets.contains(&toolset)
            {
                toolsets.push(toolset);
            }
        }
    }
    toolsets.retain(|toolset| !disabled.is_disabled(toolset.name()));
    Ok(toolsets)
}

/// Media toolsets upstream's `hermes-cli` core includes by default once configured
/// (`vision_analyze`, `image_generate`, `text_to_speech`). The port keeps them out of the
/// built-in default list for an unconfigured profile so existing unconfigured tool snapshots
/// stay identical.
fn configured_media_defaults(source: &str) -> Vec<(&'static str, Toolset)> {
    let Ok(config) = hermes_config::media::MediaConfig::parse(source) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let vision = &config.vision;
    let vision_configured = vision.provider != "auto"
        || !vision.model.is_empty()
        || !vision.base_url.is_empty()
        || !vision.api_key.is_empty()
        || !vision.key_env.is_empty();
    if vision_configured {
        out.push(("vision", Toolset::VISION));
    }
    let image = &config.image_gen;
    let image_configured = image.use_gateway
        || !image.provider.is_empty()
        || !image.model.is_empty()
        || !image.openai.base_url.is_empty()
        || !image.openai.api_key.is_empty()
        || !image.openai.key_env.is_empty()
        || !image.openai.model.is_empty()
        || !image.fal.base_url.is_empty()
        || !image.fal.model.is_empty();
    if image_configured {
        out.push(("image_gen", Toolset::IMAGE_GEN));
    }
    let tts = &config.tts;
    let tts_configured = tts.use_gateway
        || tts.provider != "edge"
        || !tts.openai.base_url.is_empty()
        || !tts.openai.api_key.is_empty()
        || !tts.openai.key_env.is_empty()
        || !tts.edge.command.is_empty()
        || !tts.elevenlabs.base_url.is_empty()
        || !tts.xai.base_url.is_empty()
        || !tts.gemini.base_url.is_empty()
        || !tts.minimax.base_url.is_empty()
        || !tts.mistral.base_url.is_empty()
        || !tts.deepinfra.base_url.is_empty()
        || !tts.providers.is_empty();
    if tts_configured {
        out.push(("tts", Toolset::TTS));
    }
    out
}

pub enum Tool {
    FixtureEcho,
    TodoList,
    Clarify(Arc<Clarify>),
    CronjobManage(Arc<CronjobManage>),
    SessionSearch(Arc<SessionSearch>),
    Memory(Arc<Mutex<MemoryStore>>),
    MemoryProvider(MemoryProviderTool),
    ReadFile(Arc<Workspace>),
    SearchFiles(Arc<Workspace>),
    LspDiagnostics {
        workspace: Arc<Workspace>,
        lsp: Arc<LspService>,
    },
    WriteFile {
        workspace: Arc<Workspace>,
        profile: PathBuf,
        lsp: Arc<LspService>,
    },
    Patch {
        workspace: Arc<Workspace>,
        profile: PathBuf,
        lsp: Arc<LspService>,
    },
    Terminal(Box<Terminal>),
    Process(Arc<Registry>),
    ExecuteCode(ExecuteCode),
    WebSearch(Arc<Web>),
    WebExtract(Arc<Web>),
    VisionAnalyze(Arc<VisionAnalyze>),
    VideoAnalyze(Arc<VisionAnalyze>),
    ImageGenerate(Arc<ImageGenerate>),
    VideoGenerate(Arc<VideoGenerate>),
    VideoXai(Arc<XaiVideoTool>),
    TextToSpeech(Arc<TextToSpeech>),
    TranscribeAudio(Arc<TranscribeAudio>),
    SkillsList(Arc<SkillsTool>),
    SkillView(Arc<SkillsTool>),
    SkillManage(Arc<SkillManage>),
    DelegateTask(Arc<DelegateTask>),
    BrowserCdp(Arc<Browser>),
    BrowserExec(Arc<Browser>),
    BrowserDialog(Arc<Browser>),
    BrowserVault(Arc<Browser>),
    ComputerUse(Arc<ComputerUse>),
    Mcp(Arc<crate::mcp::McpTool>),
    Plugin(Arc<crate::plugins::PluginTool>),
    Kanban(Arc<KanbanTool>),
    MessageAgent(Arc<MessageAgentTool>),
    ReactToMessage(Arc<ReactToMessageTool>),
    XSearch(Arc<XSearch>),
    Desktop(Arc<DesktopTool>),
    DesktopProject(Arc<DesktopProjectTool>),
    ManageCatalog(Arc<CatalogTool>),
    ManageConnections(Arc<ConnectionsTool>),
    SetupBeat(Arc<SetupBeatTool>),
}

impl Tool {
    pub fn name(&self) -> &str {
        match self {
            Self::FixtureEcho => "fixture_echo",
            Self::TodoList => "todo_list",
            Self::Clarify(_) => crate::clarify::TOOL,
            Self::CronjobManage(_) => crate::cronjob_manage::TOOL,
            Self::SessionSearch(_) => crate::session_search::TOOL,
            Self::Memory(_) => "memory",
            Self::MemoryProvider(tool) => tool.name.as_str(),
            Self::ReadFile(_) => "read_file",
            Self::SearchFiles(_) => "search_files",
            Self::LspDiagnostics { .. } => lsp_diagnostics::TOOL,
            Self::WriteFile { .. } => "write_file",
            Self::Patch { .. } => "patch",
            Self::Terminal(_) => "terminal",
            Self::Process(_) => process::TOOL,
            Self::ExecuteCode(_) => crate::execute_code::TOOL,
            Self::WebSearch(_) => web::SEARCH_TOOL,
            Self::WebExtract(_) => web::EXTRACT_TOOL,
            Self::VisionAnalyze(_) => crate::vision_analyze::VISION_TOOL,
            Self::VideoAnalyze(_) => crate::vision_analyze::VIDEO_TOOL,
            Self::ImageGenerate(_) => crate::image_generate::TOOL,
            Self::VideoGenerate(_) => crate::video_generate::TOOL,
            Self::VideoXai(tool) => tool.action.name(),
            Self::TextToSpeech(_) => crate::speech::TTS_TOOL,
            Self::TranscribeAudio(_) => crate::speech::TRANSCRIBE_TOOL,
            Self::SkillsList(_) => skills_tool::LIST_TOOL,
            Self::SkillView(_) => skills_tool::VIEW_TOOL,
            Self::SkillManage(_) => skill_manage::TOOL,
            Self::DelegateTask(_) => crate::delegate_task::TOOL,
            Self::BrowserCdp(_) => browser::BROWSER_CDP_TOOL,
            Self::BrowserExec(_) => browser::BROWSER_EXEC_TOOL,
            Self::BrowserDialog(_) => browser::BROWSER_DIALOG_TOOL,
            Self::BrowserVault(_) => browser::BROWSER_VAULT_TOOL,
            Self::ComputerUse(_) => computer_use::TOOL,
            Self::Mcp(tool) => tool.name(),
            Self::Plugin(tool) => tool.name(),
            Self::Kanban(tool) => tool.kind.name(),
            Self::MessageAgent(_) => crate::messaging::MESSAGE_AGENT_TOOL,
            Self::ReactToMessage(_) => crate::messaging::REACT_TO_MESSAGE_TOOL,
            Self::XSearch(_) => crate::x_search::TOOL,
            Self::Desktop(tool) => tool.name(),
            Self::DesktopProject(_) => crate::desktop_project::TOOL,
            Self::ManageCatalog(_) => crate::catalog::TOOL,
            Self::ManageConnections(_) => crate::connections::TOOL,
            Self::SetupBeat(_) => crate::setup_beat::TOOL,
        }
    }

    fn definition(&self) -> Result<Value, serde_json::Error> {
        let function = match self {
            Self::Terminal(_) => terminal::definition(),
            Self::Process(_) => process::definition(),
            Self::ExecuteCode(execute) => execute.definition(),
            Self::WebSearch(_) => web::search_definition(),
            Self::WebExtract(_) => web::extract_definition(),
            Self::VisionAnalyze(_) => VisionAnalyze::vision_definition(),
            Self::VideoAnalyze(_) => VisionAnalyze::video_definition(),
            Self::ImageGenerate(image) => image.definition(),
            Self::VideoGenerate(video) => video.definition(),
            Self::VideoXai(tool) => tool.definition(),
            Self::TextToSpeech(tts) => tts.definition(),
            Self::TranscribeAudio(_) => TranscribeAudio::definition(),
            Self::SkillsList(_) => skills_tool::list_definition(),
            Self::SkillView(_) => skills_tool::view_definition(),
            Self::SkillManage(manage) => manage.definition(),
            Self::DelegateTask(task) => task.definition(),
            Self::BrowserCdp(_) => browser::cdp_definition(),
            Self::BrowserExec(_) => browser::exec_definition(),
            Self::BrowserDialog(_) => browser::dialog_definition(),
            Self::BrowserVault(_) => browser::vault_definition(),
            Self::ComputerUse(_) => computer_use::definition(),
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
            Self::Clarify(_) => crate::clarify::definition(),
            Self::CronjobManage(manage) => manage.definition(),
            Self::SessionSearch(_) => crate::session_search::definition(),
            Self::Memory(store) => memory_tool::schema(&lock(store).config()),
            Self::MemoryProvider(tool) => tool.schema.clone(),
            Self::ReadFile(_) => read_file::definition(),
            Self::SearchFiles(_) => search_files::definition(),
            Self::LspDiagnostics { .. } => lsp_diagnostics::definition(),
            Self::WriteFile { .. } => write_file::definition(),
            Self::Patch { .. } => patch::definition(),
            Self::Mcp(tool) => tool.schema(),
            Self::Plugin(tool) => tool.schema(),
            Self::Kanban(tool) => tool.definition(),
            Self::MessageAgent(_) => crate::messaging::message_agent_definition(),
            Self::ReactToMessage(_) => crate::messaging::react_to_message_definition(),
            Self::XSearch(_) => crate::x_search::definition(),
            Self::Desktop(tool) => tool.definition(),
            Self::DesktopProject(tool) => tool.definition(),
            Self::ManageCatalog(tool) => tool.definition(),
            Self::ManageConnections(tool) => tool.definition(),
            Self::SetupBeat(tool) => tool.definition(),
        };
        Ok(json!({"type": "function", "function": function}))
    }
}

/// Upstream `SKILLS_GUIDANCE`, offered with `skill_manage`.
pub const SKILLS_GUIDANCE: &str =
    "When you work out a non-trivial workflow, record it with skill_manage for future reuse.";

/// Upstream `HERMES_AGENT_HELP_GUIDANCE`: injected only when `skill_view` exists and the
/// `hermes-agent` skill is present in the rendered index.
pub const HERMES_AGENT_HELP_GUIDANCE: &str = "For help with Hermes Agent itself — configuring, setting up, using, extending, or troubleshooting it — or to understand your own features, tools, or capabilities, the documentation at https://hermes-agent.nousresearch.com/docs is your authoritative reference and always holds the latest, most up-to-date information. The `hermes-agent` skill has the actual commands and proven workflows — load it with skill_view(name='hermes-agent') before configuring, modifying, or troubleshooting Hermes so you don't guess or invent workarounds.";

/// Upstream `HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS`: no dangling `skill_view()` pointer when
/// skills are unavailable or `hermes-agent` is not installed.
pub const HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS: &str = "For help with Hermes Agent itself — configuring, setting up, using, extending, or troubleshooting it — or to understand your own features, tools, or capabilities, the documentation at https://hermes-agent.nousresearch.com/docs is the authoritative reference and always holds the latest, most up-to-date information. Point the user there (or read it yourself if you have a way to fetch web content).";

/// Code identity stored with a `tools[]` pin, like upstream `tool_snapshot.tool_pin_version`.
/// A pin written by the same code keeps its per-tool definition bytes; another code identity
/// (an update or imported legacy pin) takes the current definitions instead.
pub const TOOL_PIN_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Runtime identity trailer embedded in the persisted system prompt. Upstream persists
/// `Model:`, `Provider:` and `Platform:` lines so a stored prompt is reused until the runtime
/// identity changes; `Session ID` is checked when present in a stored prompt but not emitted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptIdentity {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub platform: Option<String>,
    pub session_id: Option<String>,
}

impl PromptIdentity {
    pub fn new(model: Option<String>, provider: Option<String>, platform: &str) -> Self {
        let clean = |value: Option<String>| {
            value
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
        };
        Self {
            model: clean(model),
            provider: clean(provider),
            platform: clean(Some(platform.to_owned())),
            session_id: None,
        }
    }

    /// The trailer paragraph appended to the volatile end of the prompt, as upstream
    /// `_timestamp_line`'s trailer lines.
    pub fn trailer(&self) -> Option<String> {
        let mut lines = Vec::new();
        if let Some(model) = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            lines.push(format!("Model: {model}"));
        }
        if let Some(provider) = self
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            lines.push(format!("Provider: {provider}"));
        }
        if let Some(platform) = self
            .platform
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            lines.push(format!("Platform: {platform}"));
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

/// Result of folding a session's persisted `tools[]` pin onto the freshly built tool set.
pub struct ToolPinOutcome {
    /// The wire definitions changed away from this build's natural array.
    pub changed: bool,
    /// The pin to persist, or `None` when the existing pin already matches byte-for-byte.
    pub persist: Option<Value>,
}

/// The definition object `{"type":"function","function":{"name":...}}` or legacy name string.
fn tool_definition_name(definition: &Value) -> Option<&str> {
    match definition {
        Value::String(name) => Some(name.as_str()).filter(|name| !name.is_empty()),
        _ => definition
            .get("function")
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty()),
    }
}

struct NormalizedCall {
    call: ToolCall,
    canonical: String,
    unknown: Vec<String>,
    valid: String,
}

/// Resolve raw write/patch paths against the workspace root for the skill-lock path guard.
fn lock_paths(workspace: &Workspace, raws: &[String]) -> Vec<PathBuf> {
    raws.iter()
        .filter(|raw| !raw.trim().is_empty())
        .map(|raw| {
            let path = PathBuf::from(raw.trim());
            if path.is_absolute() {
                path
            } else {
                workspace.root_path().join(path)
            }
        })
        .collect()
}

fn skill_lock_write_refusal(
    profile: &Path,
    workspace: &Workspace,
    raws: &[String],
) -> Option<String> {
    let paths = lock_paths(workspace, raws);
    let reason = crate::skill_lock::path_refusal(profile, &paths)?;
    let display = raws
        .iter()
        .find(|raw| !raw.trim().is_empty())
        .map(|raw| raw.trim())
        .unwrap_or("");
    Some(format!("Refusing to write to {display}: {reason}"))
}

/// Every path a `patch` call can touch: the replace-form `path`, or all V4A headers including
/// both sides of a `Move File: old -> new` line.
fn patch_target_paths(arguments: &Value) -> Vec<String> {
    if let Some(raw) = arguments.get("path").and_then(Value::as_str) {
        return vec![raw.to_owned()];
    }
    let Some(patch_text) = arguments.get("patch").and_then(Value::as_str) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for line in patch_text.lines() {
        if let Some(rest) = line.strip_prefix("*** Move File: ") {
            if let Some((from, to)) = rest.split_once(" -> ") {
                paths.push(from.trim().to_owned());
                paths.push(to.trim().to_owned());
            }
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("*** Update File: ")
            .or_else(|| line.strip_prefix("*** Add File: "))
            .or_else(|| line.strip_prefix("*** Delete File: "))
            .or_else(|| line.strip_prefix("*** Move to: "))
        {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                paths.push(trimmed.to_owned());
            }
        }
    }
    paths
}

fn error_result(error: &str) -> String {
    if serde_json::from_str::<Value>(error)
        .ok()
        .is_some_and(|value| value.is_object())
    {
        error.to_owned()
    } else {
        json!({"error": error}).to_string()
    }
}

fn error_message(error: &str) -> String {
    serde_json::from_str::<Value>(error)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| error.to_owned())
}

pub struct Tools {
    tools: Vec<Tool>,
    /// CLI-owned root. Session-scoped views prevent one REPL session from managing another's
    /// process IDs while keeping the root alive until the REPL exits.
    process_registry_root: Option<Arc<Registry>>,
    memory: Option<Arc<Mutex<MemoryStore>>>,
    memory_manager: Option<Arc<Mutex<MemoryManager>>>,
    /// The session's pinned memory blocks, overriding the freshly loaded ones.
    frozen_memory: Option<String>,
    context: ApprovalContext,
    /// Delegated children run without a human prompt: `delegation.subagent_auto_approve` opts
    /// into approving external calls; otherwise the inherited [`ApprovalContext`] mode decides.
    child_auto_approve: bool,
    profile: PathBuf,
    identity: PromptIdentity,
    /// Restored `tools[]` wire array (pinned order and bytes); `None` uses the fresh build.
    wire_definitions: Option<Vec<Value>>,
    /// Toolsets this tool set was built from (children inherit their scoped subset).
    toolsets: Vec<Toolset>,
    workspace_root: Option<PathBuf>,
    delegation_host: Option<Arc<dyn SubagentHost>>,
    /// Live turn cancellation token, attached by `run_turn`.
    cancel: Arc<Mutex<CancellationToken>>,
    kanban_context: KanbanContext,
    kanban_goal_judge: Option<Arc<dyn GoalJudge>>,
    messaging_context: MessagingContext,
    platform_messenger: Option<Arc<dyn PlatformMessenger>>,
    bot_mode_runtime: Option<Arc<BotModeRuntime>>,
    desktop_backend: Arc<dyn DesktopBackend>,
    hosted_connectors: Arc<dyn HostedConnectors>,
    media_providers: Arc<MediaProviderRegistry>,
    managed_gateway: Arc<dyn ManagedGateway>,
    media_command_runner: Arc<dyn CommandRunner>,
    session_id: Option<String>,
    /// Opt-in tool-search deferral config. `None` keeps the eager tool list (existing behavior).
    tool_search: Option<ToolSearchConfig>,
    /// Optional lifecycle hooks wired into the native turn loop (plugin host).
    turn_hooks: Option<Arc<dyn TurnHooks>>,
    /// Transparent filesystem checkpoint manager (not a model-facing tool).
    checkpoint_manager: Option<Arc<crate::checkpoints::CheckpointManager>>,
    /// Session/workspace project root pinned for project-local skill discovery.
    project_cwd: Option<PathBuf>,
    /// Secret-prompt callback attached to the skills tools (interactive surfaces only).
    skill_secret_capture: Option<crate::skills_readiness::SecretCapture>,
    /// Paths of successful file-tool writes in the current turn (upstream
    /// `_turn_file_mutation_paths`), consumed by the verify-on-stop guard.
    turn_mutated_paths: Mutex<Vec<String>>,
    /// Finite one-shot footprint: drop interactive-only tools and swap `delegate_task` for its
    /// joined schema variant (`agent/oneshot_footprint.py`).
    oneshot: bool,
}

/// What a trusted prompt shows for one external call, and its grant identity.
pub struct ExternalRequest {
    pub tool: String,
    pub description: String,
    pub rule: String,
}

/// One model-facing tool declared by an external memory provider.
pub struct MemoryProviderTool {
    pub name: String,
    pub schema: Value,
    pub manager: Arc<Mutex<MemoryManager>>,
}

impl Tools {
    pub fn new(
        fixture_echo: bool,
        toolsets: &[Toolset],
        workspace: Option<Workspace>,
        profile: &Path,
    ) -> Self {
        let memory = load_memory(profile);
        let workspace_root = workspace
            .as_ref()
            .map(|workspace| workspace.root_path().to_path_buf());
        let mut env = BuildEnv::new(profile, workspace.map(Arc::new), memory.clone());
        let selected_toolsets = if env.kanban.actor.worker_task.is_some()
            && !env.kanban.actor.delegated_child
            && !toolsets.contains(&Toolset::KANBAN)
        {
            let mut selected = toolsets.to_vec();
            selected.push(Toolset::KANBAN);
            selected
        } else {
            toolsets.to_vec()
        };
        let kanban_context = env.kanban.clone();
        let kanban_goal_judge = env.kanban_goal_judge.take();
        let messaging_context = env.messaging.clone();
        let tools = registry::resolve(fixture_echo, &selected_toolsets, &mut env);
        let process_registry_root = env.process_registry.take();
        let mut tools = Self {
            tools,
            process_registry_root,
            memory,
            memory_manager: None,
            frozen_memory: None,
            context: ApprovalContext::SingleQuery,
            child_auto_approve: false,
            profile: profile.to_owned(),
            identity: PromptIdentity::default(),
            wire_definitions: None,
            toolsets: selected_toolsets,
            workspace_root,
            delegation_host: None,
            cancel: Arc::new(Mutex::new(CancellationToken::new())),
            kanban_context,
            kanban_goal_judge,
            messaging_context,
            platform_messenger: None,
            bot_mode_runtime: None,
            desktop_backend: Arc::new(NoDesktop),
            hosted_connectors: Arc::new(NoHostedConnectors),
            media_providers: Arc::new(MediaProviderRegistry::new()),
            managed_gateway: Arc::new(EnvManagedGateway),
            media_command_runner: Arc::new(ProcessCommandRunner),
            session_id: None,
            tool_search: None,
            turn_hooks: None,
            checkpoint_manager: None,
            project_cwd: None,
            skill_secret_capture: None,
            turn_mutated_paths: Mutex::new(Vec::new()),
            oneshot: false,
        };
        tools.refresh_media_seams();
        tools
    }

    /// Enable Tool Search deferral (load schemas on demand through the three bridge tools).
    pub fn with_tool_search(mut self, config: ToolSearchConfig) -> Self {
        self.tool_search = Some(config);
        self
    }

    /// Apply the finite one-shot footprint (`agent/oneshot_footprint.py`): drop the `clarify`
    /// toolset (nobody can answer) and serve the joined `delegate_task` schema without live
    /// control parameters.
    pub fn with_oneshot_footprint(mut self) -> Self {
        if self.oneshot {
            return self;
        }
        self.oneshot = true;
        self.tools
            .retain(|tool| tool.name() != crate::clarify::TOOL);
        for name in crate::toolset_scope::ONESHOT_DISABLED_TOOLSETS {
            self.toolsets.retain(|toolset| toolset.name() != *name);
        }
        let enabled: Vec<String> = self
            .tools
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        for tool in &mut self.tools {
            if let Tool::ExecuteCode(execute) = tool {
                execute.set_enabled_tools(enabled.clone());
            }
        }
        self
    }

    /// Mutating form of [`Self::with_tool_search`].
    pub fn set_tool_search(&mut self, config: ToolSearchConfig) {
        self.tool_search = Some(config);
    }

    fn toolset_label(&self, tool: &Tool) -> Option<String> {
        match tool {
            Tool::Mcp(tool) => Some(format!("mcp-{}", tool.server_name())),
            Tool::Plugin(tool) => {
                let toolset = tool.toolset();
                if toolset.starts_with("mcp-") {
                    Some(toolset.to_owned())
                } else {
                    Some("plugin".to_owned())
                }
            }
            _ => registry::lookup(tool.name())
                .and_then(|entry| entry.toolset)
                .map(|toolset| toolset.name().to_owned()),
        }
    }

    fn tool_specs(&self) -> Result<Vec<ToolSpec>, serde_json::Error> {
        self.tools
            .iter()
            .map(|tool| {
                Ok(ToolSpec {
                    name: tool.name().to_owned(),
                    toolset: self.toolset_label(tool),
                    definition: tool.definition()?,
                })
            })
            .collect()
    }

    fn tool_catalog(&self) -> Option<ToolCatalog> {
        let config = self.tool_search.clone()?;
        let specs = self.tool_specs().ok()?;
        Some(
            ToolCatalog::new(specs, config)
                .with_hosted_connectors(Arc::clone(&self.hosted_connectors)),
        )
    }

    fn connectors_in_scope(&self) -> bool {
        self.selected(crate::connections::TOOL).is_some()
    }

    fn invoke_connector_batch(&self, arguments: &Value) -> String {
        let calls = arguments
            .get("calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        match self.hosted_connectors.execute_connector_calls(&calls) {
            Ok(payload) => payload.to_string(),
            Err(error) => error_result(&error),
        }
    }

    fn invoke_connector_call(&self, call: &ToolCall) -> String {
        let calls = vec![json!({
            "name": call.name,
            "arguments": call.arguments,
        })];
        match self.hosted_connectors.execute_connector_calls(&calls) {
            Ok(payload) => {
                let entry = payload
                    .get("results")
                    .and_then(Value::as_array)
                    .and_then(|entries| entries.first())
                    .cloned()
                    .unwrap_or_else(|| {
                        json!({"error": {"code": "PROVIDER_ERROR", "message": "The gateway returned no result for this call."}})
                    });
                if let Some(error) = entry.get("error") {
                    json!({"error": error.clone()}).to_string()
                } else {
                    let mut out = serde_json::Map::new();
                    out.insert(
                        "response".to_owned(),
                        entry.get("response").cloned().unwrap_or(Value::Null),
                    );
                    if let Some(account) = entry.get("account") {
                        out.insert("account".to_owned(), account.clone());
                    }
                    Value::Object(out).to_string()
                }
            }
            Err(error) => error_result(&error),
        }
    }

    fn active_catalog(&self) -> Option<ToolCatalog> {
        self.tool_catalog().filter(ToolCatalog::active)
    }

    /// The toolsets this tool set was assembled from.
    pub fn selected_toolsets(&self) -> Vec<Toolset> {
        self.toolsets.clone()
    }

    /// Attach an external memory provider manager: inject its normalized tool schemas (gated
    /// on the `memory` toolset, matching upstream `inject_memory_provider_tools`) and its
    /// static system-prompt block. Built-in MEMORY.md/USER.md behavior is unchanged.
    pub fn with_memory_manager(mut self, manager: Arc<Mutex<MemoryManager>>) -> Self {
        self.memory_manager = Some(Arc::clone(&manager));
        let exposed = memory_provider_tools_enabled(
            Some(
                &self
                    .toolsets
                    .iter()
                    .map(|toolset| toolset.name().to_owned())
                    .collect::<Vec<_>>(),
            ),
            None,
            self.selected("memory").is_some(),
        );
        if !exposed || !self.toolsets.contains(&Toolset::MEMORY) {
            return self;
        }
        let schemas = with_manager(&manager, |manager| manager.get_all_tool_schemas());
        let mut existing: HashSet<String> = self
            .tools
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        for raw in schemas {
            let Some(schema) = normalize_tool_schema(&raw) else {
                continue;
            };
            let Some(name) = schema
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            if existing.contains(&name) {
                continue;
            }
            existing.insert(name.clone());
            self.tools.push(Tool::MemoryProvider(MemoryProviderTool {
                name,
                schema,
                manager: Arc::clone(&manager),
            }));
        }
        self
    }

    /// The attached external memory manager, when a host configured one.
    pub fn memory_manager(&self) -> Option<Arc<Mutex<MemoryManager>>> {
        self.memory_manager.clone()
    }

    /// Static system-prompt block from the attached external provider, gated on the same
    /// `memory` toolset check that exposes provider tools.
    pub fn memory_provider_prompt_block(&self) -> Option<String> {
        if !self.toolsets.contains(&Toolset::MEMORY) {
            return None;
        }
        let manager = self.memory_manager.as_ref()?;
        let block = with_manager(manager, MemoryManager::build_system_prompt);
        (!block.trim().is_empty()).then_some(block)
    }

    /// Replace the Kanban actor/board/worker scope and rebuild the context-bearing tools.
    pub fn with_kanban_context(mut self, context: KanbanContext) -> Self {
        if context.actor.worker_task.is_some()
            && !context.actor.delegated_child
            && !self.toolsets.contains(&Toolset::KANBAN)
        {
            self.toolsets.push(Toolset::KANBAN);
        }
        self.kanban_context = context;
        self.sync_context_visibility();
        self.refresh_context_tools();
        self
    }

    /// Mark this tool set as a delegated child's (Kanban mutations refuse, matching
    /// upstream's delegate-child fence).
    pub fn as_delegated_child(mut self) -> Self {
        self.kanban_context.actor.delegated_child = true;
        self.sync_context_visibility();
        self.refresh_context_tools();
        self
    }

    /// Attach an injectable goal-mode judge used by `kanban_complete` and
    /// `kanban_request_review` (fail-closed when absent or erroring).
    pub fn with_kanban_goal_judge(mut self, judge: Arc<dyn GoalJudge>) -> Self {
        self.kanban_goal_judge = Some(judge);
        self.refresh_context_tools();
        self
    }

    /// Mutating form of [`Self::with_kanban_goal_judge`].
    pub fn set_kanban_goal_judge(&mut self, judge: Arc<dyn GoalJudge>) {
        self.kanban_goal_judge = Some(judge);
        self.refresh_context_tools();
    }

    /// Hide orchestrator-only Kanban tools from workers and hide both Kanban and messaging
    /// tools from delegate children, adding the worker surface when a context first makes
    /// this tool set a dispatcher worker.
    fn sync_context_visibility(&mut self) {
        let delegated = self.kanban_context.actor.delegated_child;
        let worker = self.kanban_context.actor.worker_task.is_some();
        let wants_kanban = self.toolsets.contains(&Toolset::KANBAN) && !delegated;
        let wants_messaging = self.toolsets.contains(&Toolset::MESSAGING) && !delegated;
        self.tools.retain(|tool| match tool {
            Tool::Kanban(tool) => wants_kanban && !(worker && tool.kind.is_orchestrator_only()),
            Tool::MessageAgent(_) | Tool::ReactToMessage(_) => wants_messaging,
            _ => true,
        });
        if delegated {
            self.toolsets
                .retain(|toolset| !matches!(*toolset, Toolset::KANBAN | Toolset::MESSAGING));
            return;
        }
        if wants_kanban {
            for kind in [
                KanbanKind::Show,
                KanbanKind::List,
                KanbanKind::Complete,
                KanbanKind::Block,
                KanbanKind::Schedule,
                KanbanKind::RequestReview,
                KanbanKind::RequestChanges,
                KanbanKind::Heartbeat,
                KanbanKind::Comment,
                KanbanKind::Attach,
                KanbanKind::AttachUrl,
                KanbanKind::Attachments,
                KanbanKind::Create,
                KanbanKind::Unblock,
                KanbanKind::Link,
            ] {
                if worker && kind.is_orchestrator_only() {
                    continue;
                }
                if !self
                    .tools
                    .iter()
                    .any(|tool| matches!(tool, Tool::Kanban(existing) if existing.kind == kind))
                {
                    let mut tool =
                        KanbanTool::new(kind, self.profile.clone(), self.kanban_context.clone());
                    tool.goal_judge = self.kanban_goal_judge.clone().unwrap_or_else(|| {
                        Arc::new(ProductionGoalJudge::new(
                            &self.profile,
                            self.session_id.clone(),
                        ))
                    });
                    self.tools.push(Tool::Kanban(Arc::new(tool)));
                }
            }
        }
        if wants_messaging {
            if !self
                .tools
                .iter()
                .any(|tool| matches!(tool, Tool::MessageAgent(_)))
            {
                let mut tool = MessageAgentTool::new(self.messaging_context.clone());
                tool.messenger = self.platform_messenger.clone();
                tool.bot_mode = self.bot_mode_runtime.clone();
                self.tools.push(Tool::MessageAgent(Arc::new(tool)));
            }
            if !self
                .tools
                .iter()
                .any(|tool| matches!(tool, Tool::ReactToMessage(_)))
            {
                let mut tool = ReactToMessageTool::new(self.messaging_context.clone());
                tool.messenger = self.platform_messenger.clone();
                tool.desktop_backend = Some(Arc::clone(&self.desktop_backend));
                self.tools.push(Tool::ReactToMessage(Arc::new(tool)));
            }
        }
    }

    /// Attach the gateway platform bridge and turn-scoped messaging context.
    pub fn with_platform_messaging(
        mut self,
        messenger: Arc<dyn PlatformMessenger>,
        context: MessagingContext,
    ) -> Self {
        self.platform_messenger = Some(messenger);
        self.messaging_context = context;
        self.refresh_context_tools();
        self
    }

    /// Replace only the turn-scoped messaging context (bridge unchanged).
    pub fn with_messaging_context(mut self, context: MessagingContext) -> Self {
        self.messaging_context = context;
        self.refresh_context_tools();
        self
    }

    /// Mutating form of [`Self::with_platform_messaging`] for an already-prepared turn.
    pub fn set_platform_messaging(
        &mut self,
        messenger: Arc<dyn PlatformMessenger>,
        context: MessagingContext,
    ) {
        self.platform_messenger = Some(messenger);
        self.messaging_context = context;
        self.refresh_context_tools();
    }

    /// Mutating form of [`Self::with_messaging_context`].
    pub fn set_messaging_context(&mut self, context: MessagingContext) {
        self.messaging_context = context;
        self.refresh_context_tools();
    }

    /// Attach or replace the Bot Mode roster/peer/relay/local DM runtime.
    pub fn with_bot_mode_runtime(mut self, runtime: Arc<BotModeRuntime>) -> Self {
        self.bot_mode_runtime = Some(runtime);
        self.refresh_context_tools();
        self
    }

    /// Mutating form of [`Self::with_bot_mode_runtime`].
    pub fn set_bot_mode_runtime(&mut self, runtime: Arc<BotModeRuntime>) {
        self.bot_mode_runtime = Some(runtime);
        self.refresh_context_tools();
    }

    pub fn bot_mode_runtime(&self) -> Option<Arc<BotModeRuntime>> {
        self.bot_mode_runtime.clone()
    }

    fn refresh_context_tools(&mut self) {
        let desktop_backend = Arc::clone(&self.desktop_backend);
        let hosted_connectors = Arc::clone(&self.hosted_connectors);
        let session_id = self.session_id.clone();
        for tool in &mut self.tools {
            match tool {
                Tool::Kanban(current) => {
                    let mut next = (**current).clone();
                    next.context = self.kanban_context.clone();
                    if let Some(judge) = self.kanban_goal_judge.clone() {
                        next.goal_judge = judge;
                    }
                    *current = Arc::new(next);
                }
                Tool::MessageAgent(current) => {
                    let mut next = (**current).clone();
                    next.context = self.messaging_context.clone();
                    next.messenger = self.platform_messenger.clone();
                    next.bot_mode = self.bot_mode_runtime.clone();
                    *current = Arc::new(next);
                }
                Tool::ReactToMessage(current) => {
                    let mut next = (**current).clone();
                    next.context = self.messaging_context.clone();
                    next.messenger = self.platform_messenger.clone();
                    next.desktop_backend = Some(Arc::clone(&desktop_backend));
                    *current = Arc::new(next);
                }
                Tool::SkillsList(current) | Tool::SkillView(current) => {
                    *current = Arc::new(current.as_ref().clone().with_task_id(session_id.clone()));
                }
                Tool::Desktop(current) => {
                    *current = Arc::new(current.with_backend(Arc::clone(&desktop_backend)));
                }
                Tool::DesktopProject(current) => {
                    *current = Arc::new(
                        current
                            .with_backend(Arc::clone(&desktop_backend))
                            .with_session_id(session_id.clone()),
                    );
                }
                Tool::ManageCatalog(current) => {
                    *current = Arc::new(current.with_backend(Arc::clone(&desktop_backend)));
                }
                Tool::ManageConnections(current) => {
                    *current = Arc::new(
                        current
                            .with_backend(Arc::clone(&desktop_backend))
                            .with_hosted(Arc::clone(&hosted_connectors)),
                    );
                }
                Tool::SetupBeat(current) => {
                    *current = Arc::new(
                        current
                            .with_backend(Arc::clone(&desktop_backend))
                            .with_hosted(Arc::clone(&hosted_connectors))
                            .with_session_id(session_id.clone()),
                    );
                }
                Tool::VisionAnalyze(current) | Tool::VideoAnalyze(current) => {
                    *current =
                        Arc::new(current.as_ref().clone().with_session_id(session_id.clone()));
                }
                _ => {}
            }
        }
    }

    /// Attach the desktop renderer bridge used by the GUI/desktop tools.
    pub fn with_desktop_backend(mut self, backend: Arc<dyn DesktopBackend>) -> Self {
        self.desktop_backend = backend;
        self.refresh_context_tools();
        self
    }

    /// Mutating form of [`Self::with_desktop_backend`].
    pub fn set_desktop_backend(&mut self, backend: Arc<dyn DesktopBackend>) {
        self.desktop_backend = backend;
        self.refresh_context_tools();
    }

    /// Attach the hosted-connector gateway client used by `manage_connections`/`setup_beat`.
    pub fn with_hosted_connectors(mut self, hosted: Arc<dyn HostedConnectors>) -> Self {
        self.hosted_connectors = hosted;
        self.refresh_context_tools();
        self
    }

    /// Mutating form of [`Self::with_hosted_connectors`].
    pub fn set_hosted_connectors(&mut self, hosted: Arc<dyn HostedConnectors>) {
        self.hosted_connectors = hosted;
        self.refresh_context_tools();
    }

    /// The workspace root the file/terminal tools are scoped to, when built with one.
    pub fn workspace_root(&self) -> Option<&Path> {
        self.workspace_root.as_deref()
    }

    /// Attach the transparent filesystem checkpoint manager (upstream
    /// `AIAgent._checkpoint_mgr`). Pre-tool snapshots and agent-write ledger updates happen in
    /// the dispatcher, so every CLI/RPC/gateway turn that builds `Tools` gets them.
    pub fn with_checkpoint_manager(
        mut self,
        manager: Arc<crate::checkpoints::CheckpointManager>,
    ) -> Self {
        self.checkpoint_manager = Some(manager);
        self
    }

    pub fn checkpoint_manager(&self) -> Option<Arc<crate::checkpoints::CheckpointManager>> {
        self.checkpoint_manager.clone()
    }

    /// Reset per-turn checkpoint dedup and advance the session/turn metadata counter.
    pub fn begin_turn(&self) {
        if let Some(manager) = &self.checkpoint_manager {
            manager.begin_turn();
        }
        self.turn_mutated_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn checkpoint_before_tool(&self, call: &ToolCall) {
        let Some(manager) = &self.checkpoint_manager else {
            return;
        };
        if !manager.enabled() {
            return;
        }
        match self.selected(&call.name) {
            Some(Tool::WriteFile { workspace, .. }) => {
                let dir = manager.get_working_dir_for_path(workspace.root_path());
                let _ = manager.ensure_checkpoint(&dir.to_string_lossy(), "before write_file");
            }
            Some(Tool::Patch { workspace, .. }) => {
                let dir = manager.get_working_dir_for_path(workspace.root_path());
                let _ = manager.ensure_checkpoint(&dir.to_string_lossy(), "before patch");
            }
            Some(Tool::Terminal(terminal)) => {
                let command = call
                    .arguments
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !crate::checkpoints::is_destructive_command(command) {
                    return;
                }
                let cwd = call
                    .arguments
                    .get("workdir")
                    .and_then(Value::as_str)
                    .filter(|cwd| !cwd.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| terminal.session_cwd());
                let dir = manager.get_working_dir_for_path(&cwd);
                let preview: String = command.chars().take(60).collect();
                let _ = manager.ensure_checkpoint(
                    &dir.to_string_lossy(),
                    &format!("before terminal: {preview}"),
                );
            }
            _ => {}
        }
    }

    fn record_checkpoint_writes(&self, call: &ToolCall, output: &str) {
        let Some(manager) = &self.checkpoint_manager else {
            return;
        };
        if !manager.enabled() {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(output) else {
            return;
        };
        if value.get("error").is_some() {
            return;
        }
        match self.selected(&call.name) {
            Some(Tool::WriteFile { .. }) => {
                if let Some(path) = value.get("resolved_path").and_then(Value::as_str) {
                    manager.record_agent_write(Path::new(path));
                }
            }
            Some(Tool::Patch { .. }) => {
                if value.get("success").and_then(Value::as_bool) == Some(false) {
                    return;
                }
                for key in ["files_modified", "files_created"] {
                    if let Some(paths) = value.get(key).and_then(Value::as_array) {
                        for path in paths.iter().filter_map(Value::as_str) {
                            manager.record_agent_write(Path::new(path));
                        }
                    }
                }
                if let Some(path) = value.get("resolved_path").and_then(Value::as_str) {
                    manager.record_agent_write(Path::new(path));
                }
            }
            _ => {}
        }
    }

    /// Record the paths of a successful `write_file`/`patch` call and mark the workspace's
    /// verification evidence stale (upstream `_record_file_mutation_result` +
    /// `_mark_verification_stale`). Runs even without a checkpoint manager.
    fn record_tool_mutations(&self, call: &ToolCall, output: &str) {
        let Ok(value) = serde_json::from_str::<Value>(output) else {
            return;
        };
        if value.get("error").is_some() {
            return;
        }
        let (mut paths, profile, workspace_root) = match self.selected(&call.name) {
            Some(Tool::WriteFile {
                workspace, profile, ..
            }) => {
                let mut paths = Vec::new();
                if let Some(path) = value.get("resolved_path").and_then(Value::as_str) {
                    paths.push(path.to_owned());
                }
                if let Some(items) = value.get("files_modified").and_then(Value::as_array) {
                    paths.extend(items.iter().filter_map(Value::as_str).map(str::to_owned));
                }
                (paths, profile.clone(), workspace.root_path().to_path_buf())
            }
            Some(Tool::Patch {
                workspace, profile, ..
            }) => {
                if value.get("success").and_then(Value::as_bool) == Some(false) {
                    return;
                }
                let mut paths = Vec::new();
                for key in ["files_modified", "files_created"] {
                    if let Some(items) = value.get(key).and_then(Value::as_array) {
                        paths.extend(items.iter().filter_map(Value::as_str).map(str::to_owned));
                    }
                }
                if let Some(path) = value.get("resolved_path").and_then(Value::as_str) {
                    paths.push(path.to_owned());
                }
                (paths, profile.clone(), workspace.root_path().to_path_buf())
            }
            _ => return,
        };
        paths.retain(|path| !path.is_empty());
        if paths.is_empty() {
            return;
        }
        {
            let mut recorded = self
                .turn_mutated_paths
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for path in &paths {
                if !recorded.contains(path) {
                    recorded.push(path.clone());
                }
            }
        }
        // cwd: the first edited path's recognized project parent, else the workspace root,
        // else the first parent (upstream `_mark_verification_stale`).
        let cwd = paths
            .iter()
            .filter_map(|path| Path::new(path).parent())
            .find(|parent| hermes_sqlite::verification_evidence::project_facts(parent).is_some())
            .map(Path::to_path_buf)
            .or_else(|| {
                (hermes_sqlite::verification_evidence::project_facts(&workspace_root).is_some())
                    .then_some(workspace_root)
            })
            .or_else(|| {
                paths
                    .first()
                    .and_then(|path| Path::new(path).parent())
                    .map(Path::to_path_buf)
            });
        if let Some(cwd) = cwd {
            let session_id = self
                .session_id
                .clone()
                .unwrap_or_else(|| "default".to_owned());
            let _ = hermes_sqlite::verification_evidence::mark_workspace_edited(
                &profile,
                &session_id,
                &cwd,
                &paths,
            );
        }
    }

    /// Inject the media provider registry (plugin/fake image, video, TTS and STT providers)
    /// into the media tools.
    pub fn with_media_providers(mut self, providers: Arc<MediaProviderRegistry>) -> Self {
        self.media_providers = providers;
        self.refresh_media_seams();
        self
    }

    /// Mutating form of [`Self::with_media_providers`].
    pub fn set_media_providers(&mut self, providers: Arc<MediaProviderRegistry>) {
        self.media_providers = providers;
        self.refresh_media_seams();
    }

    /// Inject the managed Nous Tool Gateway resolver/error translator into the media tools.
    pub fn with_managed_gateway(mut self, gateway: Arc<dyn ManagedGateway>) -> Self {
        self.managed_gateway = gateway;
        self.refresh_media_seams();
        self
    }

    /// Inject the command runner used by command TTS/STT providers, Edge command TTS and
    /// video frame extraction.
    pub fn with_media_command_runner(mut self, runner: Arc<dyn CommandRunner>) -> Self {
        self.media_command_runner = runner;
        self.refresh_media_seams();
        self
    }

    fn refresh_media_seams(&mut self) {
        let providers = Arc::clone(&self.media_providers);
        let gateway = Arc::clone(&self.managed_gateway);
        let runner = Arc::clone(&self.media_command_runner);
        for tool in &mut self.tools {
            match tool {
                Tool::ImageGenerate(image) => {
                    *image =
                        Arc::new(image.with_seams(Arc::clone(&providers), Arc::clone(&gateway)));
                }
                Tool::VideoGenerate(video) => {
                    *video =
                        Arc::new(video.with_seams(Arc::clone(&providers), Arc::clone(&gateway)));
                }
                Tool::TextToSpeech(tts) => {
                    *tts = Arc::new(tts.with_seams(
                        Arc::clone(&providers),
                        Arc::clone(&gateway),
                        Arc::clone(&runner),
                    ));
                }
                Tool::TranscribeAudio(stt) => {
                    *stt = Arc::new(stt.with_seams(
                        Arc::clone(&providers),
                        Arc::clone(&gateway),
                        Arc::clone(&runner),
                    ));
                }
                Tool::VisionAnalyze(vision) | Tool::VideoAnalyze(vision) => {
                    *vision = Arc::new(vision.with_command_runner(Arc::clone(&runner)));
                }
                _ => {}
            }
        }
    }

    /// Install the shared delegation host into the `delegate_task` tool (and remember it
    /// so session-scoped views update the host's parent session id).
    pub fn with_delegation_host(mut self, host: Arc<dyn SubagentHost>) -> Self {
        for tool in &self.tools {
            if let Tool::DelegateTask(task) = tool {
                task.set_host(Arc::clone(&host));
            }
        }
        if let Some(registry) = self.active_process_registry() {
            host.set_process_parent(registry.owner_key(), registry.session_key());
        }
        self.delegation_host = Some(host);
        self
    }

    /// Attach the live background subagent registry to `delegate_task` (control actions and
    /// opt-in background dispatch). Without one, `delegate_task` keeps the synchronous joined path.
    pub fn with_subagent_registry(self, registry: Arc<BackgroundSubagentRegistry>) -> Self {
        if let Some(host) = &self.delegation_host {
            host.set_background_enabled(true);
        }
        for tool in &self.tools {
            if let Tool::DelegateTask(task) = tool {
                task.set_registry(registry.clone());
            }
        }
        self
    }

    /// Set the runtime identity lines appended to the persisted system prompt and used by
    /// compaction rebuilds.
    pub fn set_prompt_identity(&mut self, identity: PromptIdentity) {
        self.identity = identity;
    }

    pub fn prompt_identity(&self) -> &PromptIdentity {
        &self.identity
    }

    /// Run background processes in `registry` (a view scoped to the calling session) instead of
    /// registries owned by this tool set, so they outlive it.
    pub fn with_process_registry(mut self, registry: Registry) -> Self {
        let registry = Arc::new(registry);
        if !registry.owner_key().is_empty() {
            self.session_id = Some(registry.owner_key().to_owned());
        }
        self.process_registry_root = Some(Arc::clone(&registry));
        for tool in &mut self.tools {
            match tool {
                Tool::Terminal(terminal) => {
                    if !registry.owner_key().is_empty() {
                        terminal.use_session_scope(registry.owner_key());
                    }
                    terminal.use_registry(Arc::clone(&registry));
                }
                Tool::Process(process) => *process = Arc::clone(&registry),
                Tool::ExecuteCode(execute) if !registry.owner_key().is_empty() => {
                    execute.scope_owner(registry.owner_key());
                }
                _ => {}
            }
        }
        if let Some(host) = &self.delegation_host {
            host.set_process_parent(registry.owner_key(), registry.session_key());
        }
        self
    }

    /// The active process registry view (scoped to the current session when scoped).
    pub fn active_process_registry(&self) -> Option<Arc<Registry>> {
        self.tools.iter().find_map(|tool| match tool {
            Tool::Process(registry) => Some(Arc::clone(registry)),
            _ => None,
        })
    }

    /// The process registry installed for this tool set (root or injected view).
    pub fn process_registry_root(&self) -> Option<Arc<Registry>> {
        self.process_registry_root
            .clone()
            .or_else(|| self.active_process_registry())
    }

    /// Enable async background-process notifications for loop hosts that can receive them
    /// (interactive CLI, RPC, gateway). One-shot finite sessions leave this off.
    pub fn enable_process_notifications(&mut self) {
        if let Some(registry) = self.process_registry_root() {
            registry.set_async_notifications(true);
        } else if let Some(registry) = self.active_process_registry() {
            registry.set_async_notifications(true);
        }
    }

    /// Drain process completion notices for the current session turn admission/drain loop.
    pub fn drain_process_notifications(
        &self,
        session_key: Option<&str>,
        skip_poll_observed: bool,
    ) -> Vec<(Value, String)> {
        let Some(registry) = self.active_process_registry() else {
            return Vec::new();
        };
        let key = session_key
            .filter(|key| !key.is_empty())
            .unwrap_or_else(|| registry.session_key());
        registry.drain_for_turn(key, skip_poll_observed)
    }

    /// Refresh detached processes and emit due watch/heartbeat/recovery ticks.
    pub fn tick_process_background(&self) -> usize {
        let Some(registry) = self.active_process_registry() else {
            return 0;
        };
        registry.refresh_detached();
        registry.heartbeat_tick()
    }

    /// Bounded one-shot exit linger for pending notify-on-complete background processes.
    /// Reads `terminal.oneshot_completion_wait_seconds` from the profile-bound registry.
    pub async fn wait_for_pending_completions(&self) -> Value {
        if let Some(registry) = self.process_registry_root() {
            return registry.wait_for_pending_completions(None, None).await;
        }
        if let Some(registry) = self.active_process_registry() {
            return registry.wait_for_pending_completions(None, None).await;
        }
        json!({"waited": [], "completed": [], "timed_out": []})
    }

    /// Give `clarify` the interactive surface's prompt. Without one it reports the
    /// upstream unavailable-context error.
    pub fn with_clarify_prompt(mut self, prompt: Arc<dyn ClarifyPrompt>) -> Self {
        for tool in &mut self.tools {
            if let Tool::Clarify(clarify) = tool {
                *clarify = Arc::new(Clarify::new(Some(Arc::clone(&prompt))));
            }
        }
        self
    }

    /// Attach connected MCP tools to this tool set. Names are already prefixed and filtered by
    /// [`crate::mcp::McpToolSet`]; they participate in `definitions`, `has_tool`, `prepare` and
    /// `invoke` like built-in tools.
    pub fn with_mcp_tools(mut self, tools: impl IntoIterator<Item = crate::mcp::McpTool>) -> Self {
        for tool in tools {
            if self
                .tools
                .iter()
                .any(|existing| existing.name() == tool.name())
            {
                continue;
            }
            self.tools.push(Tool::Mcp(Arc::new(tool)));
        }
        self
    }

    /// Atomically replace all attached MCP tools after a live `list_changed` refresh while
    /// preserving built-in/plugin tools and their name ownership. Returns whether the MCP tool
    /// set (names or schemas/definitions) changed so callers can refresh model tool arrays.
    pub fn replace_mcp_tools(
        &mut self,
        tools: impl IntoIterator<Item = crate::mcp::McpTool>,
    ) -> bool {
        let before: Vec<Value> = self
            .tools
            .iter()
            .filter_map(|tool| match tool {
                Tool::Mcp(mcp) => Some(mcp.schema()),
                _ => None,
            })
            .collect();
        let old_names: HashSet<String> = self
            .tools
            .iter()
            .filter_map(|tool| match tool {
                Tool::Mcp(mcp) => Some(mcp.name().to_owned()),
                _ => None,
            })
            .collect();
        self.tools.retain(|tool| !matches!(tool, Tool::Mcp(_)));
        let mut taken: HashSet<String> = self
            .tools
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        let mut added = Vec::new();
        for tool in tools {
            if !taken.insert(tool.name().to_owned()) {
                continue;
            }
            added.push(Tool::Mcp(Arc::new(tool)));
        }
        self.tools.extend(added);
        let after: Vec<Value> = self
            .tools
            .iter()
            .filter_map(|tool| match tool {
                Tool::Mcp(mcp) => Some(mcp.schema()),
                _ => None,
            })
            .collect();
        let changed = before != after;
        if changed && let Some(wire) = self.wire_definitions.take() {
            let mut merged: Vec<Value> = wire
                .into_iter()
                .filter(|definition| {
                    tool_definition_name(definition).is_none_or(|name| !old_names.contains(name))
                })
                .collect();
            for tool in &self.tools {
                if matches!(tool, Tool::Mcp(_))
                    && let Ok(definition) = tool.definition()
                {
                    merged.push(definition);
                }
            }
            self.wire_definitions = Some(merged);
        }
        changed
    }

    /// The attached MCP tools, for handing to delegated children.
    pub fn mcp_tools(&self) -> Vec<crate::mcp::McpTool> {
        self.tools
            .iter()
            .filter_map(|tool| match tool {
                Tool::Mcp(tool) => Some(tool.as_ref().clone()),
                _ => None,
            })
            .collect()
    }

    /// Attach every registered tool from an [`crate::mcp::McpToolSet`].
    pub fn with_mcp_toolset(self, toolset: crate::mcp::McpToolSet) -> Self {
        self.with_mcp_tools(toolset.into_tools())
    }

    /// Attach plugin tools registered by [`crate::plugins::PluginHost`]. Colliding names are
    /// skipped unless the hosted registration was explicitly granted override authority by the
    /// plugin host's capability/allowlist policy; in that case the built-in slot is replaced in
    /// place so description and schema stay stable.
    pub fn with_plugin_tools(
        mut self,
        tools: impl IntoIterator<Item = crate::plugins::PluginTool>,
    ) -> Self {
        for tool in tools {
            let name = tool.name().to_owned();
            if let Some(existing) = self
                .tools
                .iter()
                .position(|candidate| candidate.name() == name)
            {
                if tool.overrides_builtin() {
                    self.tools[existing] = Tool::Plugin(Arc::new(tool));
                }
                continue;
            }
            self.tools.push(Tool::Plugin(Arc::new(tool)));
        }
        self
    }

    /// Pin the working directory used for trusted project-local skill discovery (session
    /// workspace for gateway/RPC/CLI turns). Rebuilds the skills tools in place.
    pub fn with_project_cwd(mut self, cwd: Option<PathBuf>) -> Self {
        let cwd = cwd.filter(|path| !path.as_os_str().is_empty());
        for tool in &mut self.tools {
            match tool {
                Tool::SkillsList(current) | Tool::SkillView(current) => {
                    let updated = current.as_ref().clone().with_project_cwd(cwd.clone());
                    *current = Arc::new(updated);
                }
                _ => {}
            }
        }
        self.project_cwd = cwd;
        self
    }

    /// Current project-local skill discovery working directory, when pinned.
    pub fn project_cwd(&self) -> Option<&Path> {
        self.project_cwd.as_deref()
    }

    /// Attach a secret-prompt callback to the skills tools (`skill_view` readiness). Headless
    /// surfaces leave this unset so missing secrets stay fail-closed (`setup_needed`).
    pub fn with_skill_secret_capture(
        mut self,
        capture: crate::skills_readiness::SecretCapture,
    ) -> Self {
        for tool in &mut self.tools {
            match tool {
                Tool::SkillsList(current) | Tool::SkillView(current) => {
                    let updated = current
                        .as_ref()
                        .clone()
                        .with_secret_capture(Arc::clone(&capture));
                    *current = Arc::new(updated);
                }
                _ => {}
            }
        }
        self.skill_secret_capture = Some(capture);
        self
    }

    /// The attached secret-prompt callback, if any (propagated to delegated children).
    pub fn skill_secret_capture(&self) -> Option<crate::skills_readiness::SecretCapture> {
        self.skill_secret_capture.clone()
    }

    /// Attach read-only skills registered by the plugin host to the skills tools.
    pub fn with_plugin_skills(
        mut self,
        skills: impl IntoIterator<Item = crate::skills_tool::PluginSkill>,
    ) -> Self {
        let skills: Vec<_> = skills.into_iter().collect();
        if skills.is_empty() {
            return self;
        }
        for tool in &mut self.tools {
            match tool {
                Tool::SkillsList(current) | Tool::SkillView(current) => {
                    let updated = current.as_ref().clone().with_plugin_skills(skills.clone());
                    *current = Arc::new(updated);
                }
                Tool::SetupBeat(current) => {
                    let updated = current.with_plugin_skills(skills.clone());
                    *current = Arc::new(updated);
                }
                _ => {}
            }
        }
        self
    }

    /// Inject a computer-use backend (tests/hosts without the cua-driver transport).
    pub fn with_computer_use_backend(
        mut self,
        backend: Arc<dyn computer_use::ComputerUseBackend>,
    ) -> Self {
        for tool in &mut self.tools {
            if let Tool::ComputerUse(current) = tool {
                let profile = current.profile().to_path_buf();
                *current = Arc::new(ComputerUse::with_backend(&profile, Arc::clone(&backend)));
            }
        }
        self
    }

    /// Attach lifecycle hooks (typically the plugin host) to the native turn loop.
    pub fn with_turn_hooks(mut self, hooks: Arc<dyn TurnHooks>) -> Self {
        for tool in &mut self.tools {
            if let Tool::TranscribeAudio(stt) = tool {
                *stt = Arc::new(stt.with_hook_runtime(Arc::clone(&hooks)));
            }
            if let Tool::Terminal(terminal) = tool {
                terminal.use_session_hooks(Arc::clone(&hooks));
            }
            if let Tool::ExecuteCode(execute) = tool {
                execute.use_session_hooks(Arc::clone(&hooks));
            }
        }
        self.turn_hooks = Some(hooks);
        self
    }

    /// Shared handle to the attached lifecycle-hook chain (auxiliary-call observers, hosts).
    pub fn turn_hook_handle(&self) -> Option<Arc<dyn TurnHooks>> {
        self.turn_hooks.clone()
    }

    /// Let the terminal guard honor the interactive session's `/yolo` flag.
    pub fn use_session_yolo(&mut self, flag: Arc<std::sync::atomic::AtomicBool>) {
        for tool in &mut self.tools {
            if let Tool::Terminal(terminal) = tool {
                terminal.use_session_yolo(Arc::clone(&flag));
            }
        }
    }

    /// The non-interactive approval surface this tool set resolves against.
    pub fn approval_context(&self) -> ApprovalContext {
        self.context
    }

    /// Build a child tool set with the parent's approval context (approval inheritance).
    pub fn with_approval_context(mut self, context: ApprovalContext) -> Self {
        self.context = context;
        self
    }

    /// Opt into approving child external calls (`delegation.subagent_auto_approve`).
    pub fn auto_approve_external(mut self) -> Self {
        self.child_auto_approve = true;
        self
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
        let Ok(call) = self.resolved_for_effect(call) else {
            return false;
        };
        self.selected(&call.name).is_some()
            && registry::lookup(&call.name).is_some_and(|entry| entry.native_write_policy)
    }

    /// The profile whose approval settings govern a workspace write.
    pub fn profile_for_approval(&self, call: &ToolCall) -> Option<PathBuf> {
        let call = self.resolved_for_effect(call).ok()?;
        match self.selected(&call.name) {
            Some(Tool::WriteFile { profile, .. } | Tool::Patch { profile, .. }) => {
                Some(profile.clone())
            }
            Some(Tool::Terminal(terminal)) => Some(terminal.profile.clone()),
            Some(Tool::ExecuteCode(execute)) => Some(execute.profile.clone()),
            Some(Tool::ComputerUse(tool)) => Some(tool.profile().to_path_buf()),
            _ => None,
        }
    }

    /// Describe an approval-gated workspace write for a prompt. Content never
    /// appears: only the path, or the digest of a multi-file patch.
    pub fn external_request(&self, call: &ToolCall) -> Option<ExternalRequest> {
        let call = self.resolved_for_effect(call).ok()?;
        let tool = self.selected(&call.name)?;
        if let Tool::ExecuteCode(_) = tool {
            let (description, rule) = ExecuteCode::approval_request(&call.arguments)?;
            return Some(ExternalRequest {
                tool: crate::execute_code::TOOL.to_owned(),
                description,
                rule,
            });
        }
        if let Tool::ComputerUse(tool) = tool
            && let Some((description, rule)) = computer_use::approval_request(&call.arguments)
        {
            let _ = tool;
            return Some(ExternalRequest {
                tool: computer_use::TOOL.to_owned(),
                description,
                rule,
            });
        }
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
            (Tool::Plugin(tool), _) if tool.requires_approval() => (
                "plugin",
                format!("Run plugin tool {} from {}", tool.name(), tool.plugin_key()),
                format!("tool:{}:{}", tool.plugin_key(), tool.name()),
            ),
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
        let Ok(call) = self.resolved_for_effect(call) else {
            return false;
        };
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
        let Ok(call) = self.resolved_for_effect(call) else {
            return ApprovalDecision::Unavailable;
        };
        if call.name == CONNECTOR_BATCH_SENTINEL || is_connector_name(&call.name) {
            return if self.connectors_in_scope() {
                ApprovalDecision::Approved
            } else {
                ApprovalDecision::Unavailable
            };
        }
        match self.selected(&call.name) {
            Some(Tool::Terminal(terminal)) => {
                terminal.approve(session, &call, self.context, prompt).await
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
        for tool in &self.tools {
            if let Tool::ExecuteCode(execute) = tool {
                execute.shutdown();
            }
        }
        self.frozen_memory = None;
        self.context = ApprovalContext::SingleQuery;
        crate::skill_view_dedup::reset_skill_view_dedup(self.session_id.as_deref());
        Ok(())
    }

    /// Scope the terminal and process tools to the selected chat session.
    pub fn scope_process_registry(&mut self, session: &SessionId) {
        self.session_id = Some(session.as_str().to_owned());
        let Some(root) = &self.process_registry_root else {
            if let Some(host) = &self.delegation_host {
                host.set_parent_session_id(session.as_str());
                host.set_process_parent(session.as_str(), session.as_str());
            }
            self.refresh_context_tools();
            return;
        };
        let registry = Arc::new(root.scoped(session.as_str()));
        for tool in &mut self.tools {
            match tool {
                Tool::Terminal(terminal) => {
                    terminal.use_session_scope(session.as_str());
                    terminal.use_registry(Arc::clone(&registry));
                }
                Tool::Process(current) => *current = Arc::clone(&registry),
                Tool::ExecuteCode(execute) => execute.scope_owner(session.as_str()),
                _ => {}
            }
        }
        if let Some(host) = &self.delegation_host {
            host.set_parent_session_id(session.as_str());
            host.set_process_parent(registry.owner_key(), registry.session_key());
        }
        self.refresh_context_tools();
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
    /// guidance, skills index, frozen memory blocks and the runtime identity trailer.
    pub fn system_prompt(&self, soul: Option<String>) -> Option<String> {
        self.assemble_system_prompt(soul, self.memory_blocks())
    }

    fn hermes_help_guidance(&self, skills_prompt: Option<&str>) -> &'static str {
        let has_skill_view = self.selected(skills_tool::VIEW_TOOL).is_some();
        let has_hermes_agent =
            skills_prompt.is_some_and(|prompt| prompt.contains("- hermes-agent:"));
        if has_skill_view && has_hermes_agent {
            HERMES_AGENT_HELP_GUIDANCE
        } else {
            HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS
        }
    }

    fn assemble_system_prompt(
        &self,
        soul: Option<String>,
        memory_blocks: Option<String>,
    ) -> Option<String> {
        let skills_prompt = self.skills_index();
        let help_guidance = self.hermes_help_guidance(skills_prompt.as_deref());
        let memory_blocks = join_prompt(memory_blocks, self.memory_provider_prompt_block());
        let base = join_prompt(
            join_prompt(
                join_prompt(
                    join_prompt(soul, Some(help_guidance.to_owned())),
                    self.memory_guidance(),
                ),
                skills_prompt,
            ),
            memory_blocks,
        );
        join_prompt(base, self.identity.trailer()).filter(|prompt| !prompt.is_empty())
    }

    /// The stable prefix of [`Self::system_prompt`] (persona, help guidance and tool guidance,
    /// ahead of the volatile skills index and memory blocks) used for an early prompt-cache
    /// breakpoint.
    pub fn static_system_prefix(&self, soul: Option<&str>) -> Option<String> {
        let skills_prompt = self.skills_index();
        let help_guidance = self.hermes_help_guidance(skills_prompt.as_deref());
        join_prompt(
            join_prompt(soul.map(str::to_owned), Some(help_guidance.to_owned())),
            self.memory_guidance(),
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
        for tool in &self.tools {
            if let Tool::ReadFile(workspace)
            | Tool::SearchFiles(workspace)
            | Tool::WriteFile { workspace, .. }
            | Tool::Patch { workspace, .. } = tool
            {
                workspace.reset_read_generation();
                break;
            }
        }
        let soul = profile_config::read_soul(&self.profile).ok().flatten();
        self.rebuilt_system_prompt_with_soul(soul)
    }

    /// Rebuild from an already-read persona while reloading memory from disk, as the prompt
    /// refresh epoch path does.
    pub fn rebuilt_system_prompt_with_soul(&self, soul: Option<String>) -> Option<String> {
        let blocks = self.reload_memory_blocks();
        self.assemble_system_prompt(soul, blocks)
    }

    fn reload_memory_blocks(&self) -> Option<String> {
        let store = self.memory.as_ref()?;
        let mut store = lock(store);
        store.reload();
        let blocks: Vec<String> = [Target::Memory, Target::User]
            .into_iter()
            .filter_map(|target| store.format_for_system_prompt(target))
            .collect();
        (!blocks.is_empty()).then(|| blocks.join("\n\n"))
    }

    fn raw_definitions(&self) -> Result<Vec<Value>, serde_json::Error> {
        self.tools.iter().map(|tool| tool.definition()).collect()
    }

    pub fn definitions(&self) -> Result<Vec<Value>, serde_json::Error> {
        let mut base = match &self.wire_definitions {
            Some(definitions) => definitions.clone(),
            None => self.raw_definitions()?,
        };
        if self.oneshot {
            base = crate::delegate_task::oneshot_tool_schemas(base);
        }
        match self.active_catalog() {
            Some(catalog) => Ok(catalog.assemble(&base, None)),
            None => Ok(base),
        }
    }

    /// Model-visible tool names for fuzzy unknown-name suggestions.
    fn valid_tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .tools
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        if let Some(catalog) = self.active_catalog() {
            names.retain(|name| !catalog.is_deferred(name));
            names.extend(
                deferral::BRIDGE_TOOL_NAMES
                    .iter()
                    .map(|name| (*name).to_owned()),
            );
        }
        names
    }

    fn registered_tool_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for entry in registry::ALL {
            names.push(entry.name.to_owned());
            names.extend(entry.aliases.iter().map(|alias| (*alias).to_owned()));
        }
        for name in self.tools.iter().map(|tool| tool.name().to_owned()) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    fn unknown_tool_message(&self, name: &str) -> String {
        invalid_tool_name_error(
            name,
            &self.valid_tool_names(),
            &self.registered_tool_names(),
        )
    }

    fn resolved_for_effect<'a>(&self, call: &'a ToolCall) -> Result<Cow<'a, ToolCall>, String> {
        let Some(catalog) = self.active_catalog() else {
            return Ok(Cow::Borrowed(call));
        };
        if call.name == TOOL_CALL_NAME {
            let (name, arguments) = catalog.resolve_tool_call(&call.arguments)?;
            Ok(Cow::Owned(ToolCall {
                id: call.id.clone(),
                name,
                arguments,
            }))
        } else {
            Ok(Cow::Borrowed(call))
        }
    }

    fn validate_and_coerce(&self, call: &ToolCall) -> Result<NormalizedCall, String> {
        let Some(tool) = self.selected(&call.name) else {
            return Err(self.unknown_tool_message(&call.name));
        };
        let canonical = registry::lookup(&call.name)
            .map_or(call.name.as_str(), |entry| entry.name)
            .to_owned();
        let entry = if canonical == "fixture_echo" {
            None
        } else {
            registry::lookup(&canonical)
        };
        let definition = tool.definition().map_err(|error| error.to_string())?;
        let parameters = parameters_from_definition(&definition)
            .cloned()
            .unwrap_or_else(|| json!({}));
        let coerced = coerce_args_with_schema(&call.arguments, &parameters);
        let outcome = check_tool_args(&canonical, entry, &parameters, &coerced);
        if let Some(refusal) = outcome.refusal {
            return Err(refusal);
        }
        Ok(NormalizedCall {
            call: ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: coerced,
            },
            canonical,
            unknown: outcome.unknown,
            valid: outcome.valid,
        })
    }

    /// Fold the session's persisted `tools[]` pin onto this build, as upstream
    /// `agent.tool_snapshot.restore_agent_tool_prefix` does: existing tools keep their pinned
    /// slot and bytes (when the pin has the same code identity), tools this process did not
    /// build or configure drop, and new tools append at the tail. A missing, swept or legacy
    /// pin is re-pinned from what this turn sends.
    pub fn apply_tool_pin(
        &mut self,
        pin: Option<&Value>,
    ) -> Result<ToolPinOutcome, serde_json::Error> {
        let fresh = self.raw_definitions()?;
        let fresh_by_name: HashMap<String, Value> = fresh
            .iter()
            .filter_map(|definition| {
                tool_definition_name(definition).map(|name| (name.to_owned(), definition.clone()))
            })
            .collect();
        let (pinned_items, same_code): (Option<&[Value]>, bool) = match pin {
            Some(Value::Object(object)) => {
                let tools = object.get("tools").and_then(Value::as_array);
                let version = object.get("version").and_then(Value::as_str);
                (tools.map(Vec::as_slice), version == Some(TOOL_PIN_VERSION))
            }
            Some(Value::Array(items)) => (Some(items.as_slice()), false),
            _ => (None, false),
        };
        let Some(pinned_items) = pinned_items.filter(|items| !items.is_empty()) else {
            let pin = json!({"version": TOOL_PIN_VERSION, "tools": fresh});
            self.wire_definitions = None;
            return Ok(ToolPinOutcome {
                changed: false,
                persist: Some(pin),
            });
        };
        let mut merged = Vec::new();
        let mut used = HashSet::new();
        for item in pinned_items {
            let Some(name) = tool_definition_name(item) else {
                continue;
            };
            if !used.insert(name.to_owned()) {
                continue;
            }
            if same_code && item.is_object() && fresh_by_name.contains_key(name) {
                merged.push(item.clone());
            } else if let Some(current) = fresh_by_name.get(name) {
                merged.push(current.clone());
            } else {
                used.remove(name);
            }
        }
        for definition in &fresh {
            let Some(name) = tool_definition_name(definition) else {
                merged.push(definition.clone());
                continue;
            };
            if used.insert(name.to_owned()) {
                merged.push(definition.clone());
            }
        }
        let changed = merged != fresh;
        let persist =
            if !same_code || Value::Array(merged.clone()) != Value::Array(pinned_items.to_vec()) {
                Some(json!({"version": TOOL_PIN_VERSION, "tools": merged}))
            } else {
                None
            };
        self.wire_definitions = changed.then_some(merged);
        Ok(ToolPinOutcome { changed, persist })
    }

    /// The workspace directory and the schemas of the read-only file tools this set offers
    /// (`read_file`, `search_files`), for the background review fork's dispatch whitelist.
    pub fn read_only_file_tools(&self) -> Option<(PathBuf, Vec<Value>)> {
        let mut root = None;
        let mut definitions = Vec::new();
        for tool in &self.tools {
            if let Tool::ReadFile(workspace) | Tool::SearchFiles(workspace) = tool
                && let Ok(definition) = tool.definition()
            {
                root = Some(workspace.root_path().to_path_buf());
                definitions.push(definition);
            }
        }
        root.map(|root| (root, definitions))
    }

    fn cancel_token(&self) -> Option<CancellationToken> {
        let token = self
            .cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        (!token.is_cancelled()).then_some(token)
    }

    /// The live turn token whether or not it has already been cancelled, so tools that report
    /// an explicit `Interrupted` result can observe a pre-cancelled turn too.
    fn cancel_signal(&self) -> CancellationToken {
        self.cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whether this tool set offers the tool `name`.
    pub fn has_tool(&self, name: &str) -> bool {
        if deferral::is_bridge_tool(name)
            && self
                .active_catalog()
                .is_some_and(|catalog| catalog.active())
        {
            return true;
        }
        if let Some(catalog) = self.active_catalog()
            && catalog.is_deferred(name)
        {
            return false;
        }
        self.selected(name).is_some()
    }

    fn selected(&self, name: &str) -> Option<&Tool> {
        // Resolve registry aliases (e.g. `todo` -> `todo_list`, `transcription` ->
        // `transcribe_audio`) before matching built-in tools; MCP tools are not in ALL.
        let canonical = registry::lookup(name).map_or(name, |entry| entry.name);
        self.tools.iter().find(|tool| tool.name() == canonical)
    }
}

#[async_trait]
impl ToolDispatcher for Tools {
    fn rebuild_system_prompt(&self) -> Option<String> {
        self.rebuilt_system_prompt()
    }

    fn turn_hooks(&self) -> Option<&dyn TurnHooks> {
        self.turn_hooks.as_deref()
    }

    fn stream_reasoning_deltas(&self) -> bool {
        self.turn_hooks
            .as_ref()
            .is_some_and(|hooks| hooks.stream_reasoning_deltas())
    }

    fn supports_memory_pre_compress_checkpoint(&self) -> bool {
        let Some(manager) = &self.memory_manager else {
            return false;
        };
        with_manager(manager, |manager| {
            manager.supports_pre_compress_checkpoint(PRE_COMPRESS_CHECKPOINT_API_VERSION)
        })
    }

    fn memory_pre_compress(
        &self,
        messages: &[Value],
        evidence: &[Value],
        require_checkpoint: bool,
    ) -> Result<String, String> {
        let Some(manager) = &self.memory_manager else {
            return if require_checkpoint {
                Err("no active provider implements checkpoint API v2".to_owned())
            } else {
                Ok(String::new())
            };
        };
        with_manager(manager, |manager| {
            if require_checkpoint
                && !manager.supports_pre_compress_checkpoint(PRE_COMPRESS_CHECKPOINT_API_VERSION)
            {
                return Err("active provider does not implement checkpoint API v2".to_owned());
            }
            match manager.on_pre_compress(
                messages,
                Some(evidence),
                require_checkpoint,
                PRE_COMPRESS_CHECKPOINT_API_VERSION,
            ) {
                Ok(context) => Ok(crate::memory_provider::sanitize_memory_context(&context)),
                Err(error) if require_checkpoint => Err(error),
                Err(_) => Ok(String::new()),
            }
        })
    }

    fn set_cancel(&self, cancel: CancellationToken) {
        *self
            .cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cancel;
    }

    fn verification_stop_nudge(&self, session_id: &str, attempts: usize) -> Option<String> {
        let paths = self
            .turn_mutated_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if paths.is_empty() {
            return None;
        }
        let session_id = if session_id.is_empty() {
            self.session_id.as_deref().unwrap_or("default")
        } else {
            session_id
        };
        hermes_sqlite::verification_stop::build_verify_on_stop_nudge(
            &self.profile,
            Some(session_id),
            &paths,
            attempts,
            hermes_sqlite::verification_stop::MAX_VERIFY_ON_STOP_NUDGES,
        )
    }

    fn turn_changed_paths(&self) -> Vec<String> {
        self.turn_mutated_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn max_verify_nudges(&self) -> usize {
        let fallback = hermes_runtime::native_hooks::DEFAULT_MAX_VERIFY_NUDGES;
        let Ok(text) = hermes_config::profile_config::read_config(&self.profile) else {
            return fallback;
        };
        if text.trim().is_empty() {
            return fallback;
        }
        let Ok(config) = hermes_config::document::parse_document(&text) else {
            return fallback;
        };
        let Some(value) = hermes_config::document::get_path(&config, "agent.max_verify_nudges")
            .ok()
            .flatten()
        else {
            return fallback;
        };
        value
            .as_i64()
            .and_then(|configured| usize::try_from(configured.max(0)).ok())
            .unwrap_or(fallback)
    }

    fn verify_coding_context(&self) -> bool {
        let config = hermes_config::profile_config::read_config(&self.profile)
            .ok()
            .filter(|text| !text.trim().is_empty())
            .and_then(|text| hermes_config::document::parse_document(&text).ok());
        let cwd = self
            .workspace_root
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let platform = self.identity.platform.as_deref().unwrap_or("");
        hermes_runtime::coding_context::is_coding_context(platform, &cwd, config.as_ref())
    }

    fn hook_platform(&self) -> String {
        self.identity
            .platform
            .clone()
            .filter(|platform| !platform.trim().is_empty())
            .unwrap_or_else(|| "native".to_owned())
    }

    fn approval_hook_details(
        &self,
        call: &ToolCall,
    ) -> Option<hermes_runtime::native_hooks::ApprovalHookDetails> {
        if let Some(request) = self.external_request(call) {
            return Some(hermes_runtime::native_hooks::ApprovalHookDetails {
                tool: request.tool,
                description: request.description,
                pattern_key: request.rule,
            });
        }
        let call = self.resolved_for_effect(call).ok()?;
        if call.name == CONNECTOR_BATCH_SENTINEL || is_connector_name(&call.name) {
            return Some(hermes_runtime::native_hooks::ApprovalHookDetails {
                tool: call.name.clone(),
                description: format!("Invoke connector call {}", call.name),
                pattern_key: format!("tool:{}", call.name),
            });
        }
        let _tool = self.selected(&call.name)?;
        if call.name == "terminal" {
            let command = call
                .arguments
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            let description = if command.is_empty() {
                "Run a terminal command".to_owned()
            } else {
                format!(
                    "Run terminal command {}",
                    hermes_runtime::native_hooks::bounded_text(command, 200)
                )
            };
            return Some(hermes_runtime::native_hooks::ApprovalHookDetails {
                tool: "terminal".to_owned(),
                description,
                pattern_key: "terminal".to_owned(),
            });
        }
        Some(hermes_runtime::native_hooks::ApprovalHookDetails {
            tool: call.name.clone(),
            description: format!("Approve tool call {}", call.name),
            pattern_key: format!("tool:{}", call.name),
        })
    }

    fn approval_hook_surface(&self) -> String {
        match self.identity.platform.as_deref().map(str::trim) {
            Some("cli" | "tui" | "acp" | "desktop") => "cli".to_owned(),
            _ => "gateway".to_owned(),
        }
    }

    fn prepare(&self, call: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        let mut owned_call: Option<ToolCall> = None;
        if let Some(catalog) = self.active_catalog() {
            match call.name.as_str() {
                TOOL_SEARCH_NAME | TOOL_DESCRIBE_NAME => {
                    return Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe));
                }
                TOOL_CALL_NAME => match catalog.resolve_tool_call(&call.arguments) {
                    Ok((name, arguments)) => {
                        owned_call = Some(ToolCall {
                            id: call.id.clone(),
                            name,
                            arguments,
                        });
                    }
                    Err(error) => {
                        return Ok(ToolPreparation::Blocked(error_message(&error)));
                    }
                },
                _ => {}
            }
        }
        let raw_call = owned_call.as_ref().unwrap_or(call);
        if raw_call.name == CONNECTOR_BATCH_SENTINEL {
            if !self.connectors_in_scope() {
                return Ok(ToolPreparation::Blocked(error_message(
                    "Connectors are not available in this session.",
                )));
            }
            return Ok(ToolPreparation::Ready(ToolEffect::External));
        }
        if is_connector_name(&raw_call.name) {
            if !self.connectors_in_scope() {
                return Ok(ToolPreparation::Blocked(error_message(
                    "Connectors are not available in this session.",
                )));
            }
            if parse_connector_name(&raw_call.name).is_none() {
                return Ok(ToolPreparation::Blocked(error_message(
                    "Malformed connector tool name; expected connectors__<connector>__{tool}.",
                )));
            }
            return Ok(ToolPreparation::Ready(ToolEffect::External));
        }
        let normalized = match self.validate_and_coerce(raw_call) {
            Ok(normalized) => normalized,
            Err(refusal) => return Ok(ToolPreparation::Blocked(error_message(&refusal))),
        };
        let call = &normalized.call;
        let Some(tool) = self.selected(&call.name) else {
            return Ok(ToolPreparation::Blocked(
                self.unknown_tool_message(&call.name),
            ));
        };
        if let Some(payload) = pruned_argument_error(&call.name, &call.arguments) {
            return Ok(ToolPreparation::Blocked(payload));
        }
        let path_result = match tool {
            Tool::FixtureEcho => {
                echo_text(call)?;
                Ok(())
            }
            Tool::ReadFile(_) => read_file::path(&call.arguments).map(|_| ()),
            Tool::SearchFiles(_) => search_files::path(&call.arguments).map(|_| ()),
            Tool::LspDiagnostics { .. } => lsp_diagnostics::path(&call.arguments).map(|_| ()),
            Tool::WriteFile {
                workspace, profile, ..
            } => {
                let raws: Vec<String> = call
                    .arguments
                    .get("path")
                    .and_then(Value::as_str)
                    .map(|raw| vec![raw.to_owned()])
                    .unwrap_or_default();
                if let Some(refusal) = skill_lock_write_refusal(profile, workspace, &raws) {
                    return Ok(ToolPreparation::Blocked(refusal));
                }
                if let Some(raw) = call.arguments.get("path").and_then(Value::as_str)
                    && let Some(refusal) = write_file::protected_instruction_refusal(profile, raw)
                {
                    return Ok(ToolPreparation::Blocked(refusal));
                }
                return Ok(
                    match write_file::preflight_with_workspace(workspace, &call.arguments) {
                        Ok(_) => ToolPreparation::Ready(ToolEffect::External),
                        Err(error) => ToolPreparation::Blocked(error.to_string()),
                    },
                );
            }
            Tool::Memory(_)
            | Tool::MemoryProvider(_)
            | Tool::SkillManage(_)
            | Tool::CronjobManage(_) => {
                return Ok(ToolPreparation::Ready(ToolEffect::External));
            }
            Tool::Clarify(_) => {
                return Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe));
            }
            // Read-only over the profile store: no approval, and a replay repeats the read.
            Tool::SessionSearch(_) => Ok(()),
            Tool::Patch {
                workspace, profile, ..
            } => {
                let paths = patch_target_paths(&call.arguments);
                if let Some(refusal) = skill_lock_write_refusal(profile, workspace, &paths) {
                    return Ok(ToolPreparation::Blocked(refusal));
                }
                for raw in paths {
                    if let Some(refusal) = write_file::protected_instruction_refusal(profile, &raw)
                    {
                        return Ok(ToolPreparation::Blocked(refusal));
                    }
                }
                return Ok(match patch::preflight(workspace, &call.arguments) {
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
            Tool::ExecuteCode(_) => {
                // Invalid/empty calls return an ordinary error without approval or effects;
                // every accepted script is arbitrary code and gets an external checkpoint.
                return Ok(if ExecuteCode::requests_effect(&call.arguments) {
                    ToolPreparation::Ready(ToolEffect::External)
                } else {
                    ToolPreparation::Ready(ToolEffect::ReplaySafe)
                });
            }
            // Poll, log, wait and kill act on in-memory state that does not outlive the
            // session, so a replay after recovery only reports the process as not found.
            Tool::Process(_) => Ok(()),
            // Sandboxed delegation mutates child sessions/tools; checkpoint it as external
            // so a crash mid-batch is reported as an unknown effect instead of replayed.
            Tool::DelegateTask(_) => return Ok(ToolPreparation::Ready(ToolEffect::External)),
            // Read-only external requests: no approval, and a replay only repeats a read.
            Tool::WebSearch(_)
            | Tool::WebExtract(_)
            | Tool::VisionAnalyze(_)
            | Tool::VideoAnalyze(_)
            | Tool::TranscribeAudio(_) => Ok(()),
            // Paid generation calls and local audio writes own their side-effect policy;
            // checkpoint them as external so a crash mid-call is reported as unknown, not
            // replayed into a duplicate paid job.
            Tool::ImageGenerate(_)
            | Tool::VideoGenerate(_)
            | Tool::VideoXai(_)
            | Tool::TextToSpeech(_) => {
                return Ok(ToolPreparation::Ready(ToolEffect::External));
            }
            // Local reads of profile files: a replay only repeats the read.
            Tool::SkillsList(_) | Tool::SkillView(_) => Ok(()),
            Tool::TodoList => Ok(()),
            // MCP calls can have side effects; always ask the approval layer (which grants
            // trust: full servers immediately and blocks untrusted write tools).
            Tool::Mcp(_) => return Ok(ToolPreparation::Ready(ToolEffect::External)),
            Tool::Plugin(tool) => {
                return Ok(ToolPreparation::Ready(tool.effect().runtime_effect()));
            }
            Tool::ComputerUse(_) => {
                let action = call
                    .arguments
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                return Ok(ToolPreparation::Ready(
                    if computer_use::is_destructive_action(&action) {
                        ToolEffect::External
                    } else {
                        ToolEffect::ReplaySafe
                    },
                ));
            }
            // Browser actions own their URL/origin/vault/dialog guards inside the tool; checkpoint
            // them as external so a crash mid-call is not replayed blindly.
            Tool::BrowserCdp(_)
            | Tool::BrowserExec(_)
            | Tool::BrowserDialog(_)
            | Tool::BrowserVault(_) => {
                return Ok(ToolPreparation::Ready(ToolEffect::External));
            }
            Tool::Kanban(tool) => {
                return Ok(ToolPreparation::Ready(if tool.kind.is_read_only() {
                    ToolEffect::ReplaySafe
                } else {
                    ToolEffect::External
                }));
            }
            Tool::MessageAgent(_) | Tool::ReactToMessage(_) => {
                return Ok(ToolPreparation::Ready(ToolEffect::External));
            }
            // x_search is a read-only network query like web_search.
            Tool::XSearch(_) => Ok(()),
            Tool::Desktop(tool) => {
                return Ok(ToolPreparation::Ready(
                    if tool.kind.requests_effect(&call.arguments) {
                        ToolEffect::External
                    } else {
                        ToolEffect::ReplaySafe
                    },
                ));
            }
            Tool::DesktopProject(_) => {
                let action = call
                    .arguments
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                return Ok(ToolPreparation::Ready(if action == "list" {
                    ToolEffect::ReplaySafe
                } else {
                    ToolEffect::External
                }));
            }
            Tool::ManageCatalog(tool) => {
                return Ok(ToolPreparation::Ready(
                    if tool.requests_effect(&call.arguments) {
                        ToolEffect::External
                    } else {
                        ToolEffect::ReplaySafe
                    },
                ));
            }
            Tool::ManageConnections(tool) => {
                return Ok(ToolPreparation::Ready(
                    if tool.requests_effect(&call.arguments) {
                        ToolEffect::External
                    } else {
                        ToolEffect::ReplaySafe
                    },
                ));
            }
            Tool::SetupBeat(_) => {
                return Ok(ToolPreparation::Ready(ToolEffect::External));
            }
        };
        if let Err(error) = path_result {
            return Ok(ToolPreparation::Blocked(error.to_string()));
        }
        Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe))
    }

    async fn approve_external(&self, session: &SessionId, call: &ToolCall) -> ApprovalDecision {
        if self.child_auto_approve {
            return ApprovalDecision::Approved;
        }
        let Ok(call) = self.resolved_for_effect(call) else {
            return ApprovalDecision::Unavailable;
        };
        match self.selected(&call.name) {
            Some(Tool::Terminal(_)) => self.approve_terminal(session, &call, None).await,
            Some(Tool::WriteFile { profile, .. } | Tool::Patch { profile, .. }) => {
                write_file::approval(profile.clone(), self.context).await
            }
            Some(Tool::ExecuteCode(execute)) => {
                if ExecuteCode::requests_effect(&call.arguments) {
                    write_file::approval(execute.profile.clone(), self.context).await
                } else {
                    ApprovalDecision::Approved
                }
            }
            // Upstream's memory and skill write gates are off by default; an enabled skills
            // gate stages the write inside the tool instead of prompting.
            Some(
                Tool::Memory(_)
                | Tool::MemoryProvider(_)
                | Tool::SkillManage(_)
                | Tool::CronjobManage(_)
                | Tool::DelegateTask(_)
                | Tool::ImageGenerate(_)
                | Tool::VideoGenerate(_)
                | Tool::VideoXai(_)
                | Tool::TextToSpeech(_),
            ) => ApprovalDecision::Approved,
            Some(Tool::Clarify(_) | Tool::SessionSearch(_)) => ApprovalDecision::Unavailable,
            Some(Tool::Mcp(tool)) => {
                if tool.requires_approval() {
                    // Upstream prompts for write-capable tools on `trust: untrusted`
                    // servers; the MCP trust prompt surface is not ported yet, so fail closed.
                    ApprovalDecision::Unavailable
                } else {
                    ApprovalDecision::Approved
                }
            }
            Some(Tool::Plugin(tool)) => {
                if tool.requires_approval() {
                    // Approval-required plugin tools fail closed until a trusted prompt
                    // surface for them is ported.
                    ApprovalDecision::Unavailable
                } else {
                    ApprovalDecision::Approved
                }
            }
            Some(
                Tool::BrowserCdp(_)
                | Tool::BrowserExec(_)
                | Tool::BrowserDialog(_)
                | Tool::BrowserVault(_),
            ) => ApprovalDecision::Approved,
            Some(Tool::ComputerUse(tool)) => {
                let action = call
                    .arguments
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if computer_use::is_destructive_action(&action) {
                    // Destructive desktop input shares the workspace approval bypass /
                    // unattended-mode resolution and fails closed when nobody can approve.
                    write_file::approval(tool.profile().to_path_buf(), self.context).await
                } else {
                    ApprovalDecision::Approved
                }
            }
            // Kanban writes enforce their own board/tenant/worker/run authorization in the
            // store and fail closed; they do not need a human prompt.
            Some(Tool::Kanban(_)) => ApprovalDecision::Approved,
            // Messaging tools fail closed until a platform bridge or Bot Mode runtime is attached.
            Some(Tool::MessageAgent(_)) => {
                if self.platform_messenger.is_some() || self.bot_mode_runtime.is_some() {
                    ApprovalDecision::Approved
                } else {
                    ApprovalDecision::Unavailable
                }
            }
            Some(Tool::ReactToMessage(_)) => {
                if self.platform_messenger.is_some() || self.bot_mode_runtime.is_some() {
                    ApprovalDecision::Approved
                } else {
                    ApprovalDecision::Unavailable
                }
            }
            // Desktop GUI, connector, catalog and onboarding tools enforce their own desktop /
            // backend / input gates and fail closed inside the handler; no human approval prompt.
            Some(
                Tool::Desktop(_)
                | Tool::DesktopProject(_)
                | Tool::ManageCatalog(_)
                | Tool::ManageConnections(_)
                | Tool::SetupBeat(_),
            ) => ApprovalDecision::Approved,
            _ => ApprovalDecision::Unavailable,
        }
    }

    async fn invoke(&self, call: &ToolCall, history: &[Message]) -> Result<String, AdapterError> {
        self.invoke_internal(call, history, false).await
    }
}

struct ToolsBridge<'a> {
    tools: &'a Tools,
    history: &'a [Message],
}

#[async_trait]
impl ToolBridge for ToolsBridge<'_> {
    async fn dispatch(&self, tool: &str, args: Value) -> String {
        let call = ToolCall {
            id: format!("rpc-{}", uuid::Uuid::new_v4().simple()),
            name: tool.to_owned(),
            arguments: args,
        };
        match self.tools.invoke_internal(&call, self.history, true).await {
            Ok(result) => result,
            Err(error) => json!({"error": error.to_string()}).to_string(),
        }
    }
}

impl Tools {
    async fn invoke_internal(
        &self,
        call: &ToolCall,
        history: &[Message],
        programmatic: bool,
    ) -> Result<String, AdapterError> {
        if let Some(catalog) = self.active_catalog() {
            match call.name.as_str() {
                TOOL_SEARCH_NAME => return Ok(catalog.dispatch_search(&call.arguments)),
                TOOL_DESCRIBE_NAME => return Ok(catalog.dispatch_describe(&call.arguments)),
                TOOL_CALL_NAME => {
                    let (name, arguments) = match catalog.resolve_tool_call(&call.arguments) {
                        Ok(resolved) => resolved,
                        Err(error) => return Ok(error_result(&error)),
                    };
                    if name == CONNECTOR_BATCH_SENTINEL {
                        return Ok(self.invoke_connector_batch(&arguments));
                    }
                    let underlying = ToolCall {
                        id: call.id.clone(),
                        name,
                        arguments,
                    };
                    return Box::pin(self.invoke_internal(&underlying, history, programmatic))
                        .await;
                }
                _ => {}
            }
        }
        if is_connector_name(&call.name) {
            if call.name == CONNECTOR_BATCH_SENTINEL {
                return Ok(error_result(
                    "Malformed connector tool name; expected connectors__<connector>__{tool}.",
                ));
            }
            if !self.connectors_in_scope() {
                return Ok(error_result(
                    "Connectors are not available in this session.",
                ));
            }
            if parse_connector_name(&call.name).is_none() {
                return Ok(error_result(
                    "Malformed connector tool name; expected connectors__<connector>__{tool}.",
                ));
            }
            return Ok(self.invoke_connector_call(call));
        }
        if !matches!(call.name.as_str(), "read_file" | "search_files")
            && let Some(Tool::ReadFile(workspace)) = self.selected("read_file")
        {
            workspace.reset_read_hits();
        }
        let normalized = match self.validate_and_coerce(call) {
            Ok(normalized) => normalized,
            Err(refusal) => return Ok(error_result(&refusal)),
        };
        let call = &normalized.call;
        if let Some(payload) = pruned_argument_error(&call.name, &call.arguments) {
            return Ok(payload);
        }
        let write_lock_refusal = match self.selected(&call.name) {
            Some(Tool::WriteFile {
                workspace, profile, ..
            }) => call
                .arguments
                .get("path")
                .and_then(Value::as_str)
                .map(|raw| vec![raw.to_owned()])
                .and_then(|raws| skill_lock_write_refusal(profile, workspace, &raws)),
            Some(Tool::Patch {
                workspace, profile, ..
            }) => {
                skill_lock_write_refusal(profile, workspace, &patch_target_paths(&call.arguments))
            }
            _ => None,
        };
        if let Some(refusal) = write_lock_refusal {
            return Ok(error_result(&refusal));
        }
        self.checkpoint_before_tool(call);
        let result = match self.selected(&call.name) {
            Some(Tool::FixtureEcho) => echo_text(call).map(str::to_owned),
            Some(Tool::TodoList) => Ok(todo::invoke(&call.arguments, history)),
            Some(Tool::Clarify(clarify)) => Ok(clarify.invoke(&call.arguments).await),
            Some(Tool::SessionSearch(search)) => {
                Ok(search.invoke_with_current_session(&call.arguments, self.session_id.as_deref()))
            }
            Some(Tool::Memory(store)) => {
                let reply = lock(store).call(&call.arguments);
                if let Some(manager) = &self.memory_manager
                    && let Ok(result) = serde_json::from_str::<Value>(&reply)
                {
                    let metadata = json!({
                        "session_id": self.session_id.clone().unwrap_or_default(),
                        "tool_name": "memory",
                    });
                    with_manager(manager, |manager| {
                        manager.notify_memory_tool_write(&result, &call.arguments, &metadata);
                    });
                }
                Ok(reply)
            }
            Some(Tool::MemoryProvider(tool)) => Ok(with_manager(&tool.manager, |manager| {
                manager.handle_tool_call(
                    &call.name,
                    &call.arguments,
                    &ProviderToolContext {
                        session_id: self.session_id.clone(),
                        hermes_home: Some(self.profile.clone()),
                        agent_identity: None,
                    },
                )
            })),
            Some(Tool::CronjobManage(manage)) => Ok(manage.invoke(&call.arguments).await),
            Some(Tool::ReadFile(workspace)) => {
                read_file::invoke_with_mode(Arc::clone(workspace), &call.arguments, programmatic)
                    .await
            }
            Some(Tool::SearchFiles(workspace)) => {
                search_files::invoke_with_mode(Arc::clone(workspace), &call.arguments, programmatic)
                    .await
            }
            Some(Tool::LspDiagnostics { workspace, lsp }) => {
                lsp_diagnostics::invoke(Arc::clone(workspace), Arc::clone(lsp), &call.arguments)
                    .await
            }
            Some(Tool::WriteFile { workspace, lsp, .. }) => {
                write_file::invoke_with_lsp(Arc::clone(workspace), Arc::clone(lsp), &call.arguments)
                    .await
            }
            Some(Tool::Patch { workspace, lsp, .. }) => {
                patch::invoke_with_lsp(Arc::clone(workspace), Arc::clone(lsp), &call.arguments)
                    .await
            }
            Some(Tool::Terminal(terminal)) => Ok(if programmatic {
                terminal.invoke_programmatic(call).await
            } else {
                terminal.invoke(call).await
            }),
            Some(Tool::Process(registry)) => Ok(process::invoke(registry, &call.arguments).await),
            Some(Tool::ExecuteCode(execute)) => {
                let bridge = ToolsBridge {
                    tools: self,
                    history,
                };
                let cancel = self
                    .cancel
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                Ok(execute
                    .invoke_with_cancel(&call.arguments, Some(&bridge), Some(cancel))
                    .await)
            }
            Some(Tool::WebSearch(web)) => {
                let cancel = self.cancel_signal();
                Ok(web.search_cancelled(&call.arguments, Some(&cancel)).await)
            }
            Some(Tool::WebExtract(web)) => {
                let cancel = self.cancel_signal();
                Ok(web.extract_cancelled(&call.arguments, Some(&cancel)).await)
            }
            Some(Tool::VisionAnalyze(vision)) => Ok(vision.invoke_vision(&call.arguments).await),
            Some(Tool::VideoAnalyze(vision)) => Ok(vision.invoke_video(&call.arguments).await),
            Some(Tool::ImageGenerate(image)) => Ok(image.invoke(&call.arguments).await),
            Some(Tool::VideoGenerate(video)) => Ok(video.invoke(&call.arguments).await),
            Some(Tool::VideoXai(tool)) => Ok(tool.invoke(&call.arguments).await),
            Some(Tool::TextToSpeech(tts)) => Ok(tts.invoke(&call.arguments).await),
            Some(Tool::TranscribeAudio(transcribe)) => Ok(transcribe.invoke(&call.arguments).await),
            Some(Tool::SkillsList(skills)) => Ok(skills.list(&call.arguments)),
            Some(Tool::SkillView(skills)) => Ok(skills.view(&call.arguments)),
            Some(Tool::SkillManage(manage)) => Ok(manage.invoke(
                &call.arguments,
                matches!(
                    self.context,
                    ApprovalContext::UnattendedPlatform | ApprovalContext::Cron
                ),
            )),
            Some(Tool::DelegateTask(task)) => {
                let cancel = self
                    .cancel
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                Ok(task.invoke(&call.arguments, cancel).await)
            }
            Some(Tool::BrowserCdp(browser)) => {
                let cancel = self.cancel_token();
                Ok(browser.browser_cdp(&call.arguments, cancel.as_ref()).await)
            }
            Some(Tool::BrowserExec(browser)) => {
                let cancel = self.cancel_token();
                Ok(browser.browser_exec(&call.arguments, cancel.as_ref()).await)
            }
            Some(Tool::BrowserDialog(browser)) => Ok(browser.browser_dialog(&call.arguments).await),
            Some(Tool::BrowserVault(browser)) => Ok(browser.browser_vault(&call.arguments).await),
            Some(Tool::ComputerUse(tool)) => Ok(tool.invoke(&call.arguments)),
            Some(Tool::Mcp(tool)) => {
                let cancel = self.cancel_signal();
                Ok(tool
                    .call_for_model_with_cancel(&call.arguments, Some(cancel))
                    .await)
            }
            Some(Tool::Plugin(tool)) => Ok(tool.call_for_model(&call.arguments).await),
            Some(Tool::Kanban(tool)) => Ok(tool.invoke(&call.arguments).await),
            Some(Tool::MessageAgent(tool)) => Ok(tool.invoke(&call.arguments).await),
            Some(Tool::ReactToMessage(tool)) => Ok(tool.invoke(&call.arguments).await),
            Some(Tool::XSearch(tool)) => Ok(tool.invoke(&call.arguments).await),
            Some(Tool::Desktop(tool)) => Ok(tool.invoke(&call.arguments)),
            Some(Tool::DesktopProject(tool)) => Ok(tool.invoke(&call.arguments)),
            Some(Tool::ManageCatalog(tool)) => Ok(tool.invoke(&call.arguments)),
            Some(Tool::ManageConnections(tool)) => Ok(tool.invoke(&call.arguments)),
            Some(Tool::SetupBeat(tool)) => Ok(tool.invoke(&call.arguments)),
            None => Err(io::Error::other("cannot dispatch an unavailable tool").into()),
        };
        match result {
            Ok(mut output) => {
                self.record_tool_mutations(call, &output);
                if call.name == "terminal" {
                    output =
                        transform_terminal_output(self.turn_hooks.as_deref(), call, output).await;
                }
                self.record_checkpoint_writes(call, &output);
                if self.selected_toolsets().contains(&Toolset::ONBOARDING)
                    && crate::setup_beat::applies_to(&call.name)
                    && let Some(session_id) = self.session_id.as_deref()
                {
                    output = crate::setup_beat::observe_tool_result(
                        &self.profile,
                        session_id,
                        &call.name,
                        &call.arguments,
                        &output,
                    );
                }
                Ok(flag_unknown_args(
                    output,
                    &normalized.canonical,
                    &normalized.unknown,
                    &normalized.valid,
                ))
            }
            Err(error) => Err(error),
        }
    }
}

/// Upstream `_apply_output_transform_hook`: `transform_terminal_output` sees the raw command
/// output (with exit code/command/tool call identity) and the first string result replaces it.
/// Fail-open: a host failure leaves the original output unchanged.
async fn transform_terminal_output(
    hooks: Option<&dyn TurnHooks>,
    call: &ToolCall,
    output: String,
) -> String {
    let Some(hooks) = hooks else {
        return output;
    };
    let Ok(mut value) = serde_json::from_str::<Value>(&output) else {
        return output;
    };
    let Some(object) = value.as_object_mut() else {
        return output;
    };
    let Some(raw_output) = object.get("output").and_then(Value::as_str) else {
        return output;
    };
    let command = call
        .arguments
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let returncode = object
        .get("exit_code")
        .and_then(Value::as_i64)
        .unwrap_or_default();
    let payload = json!({
        "command": command,
        "output": raw_output,
        "returncode": returncode,
        "task_id": "",
        "env_type": "local",
        "tool_call_id": call.id,
        "platform": "native",
    });
    let results = hooks
        .invoke_hook("transform_terminal_output", payload)
        .await;
    if let Some(rewrite) = results.iter().find_map(Value::as_str) {
        object.insert("output".to_owned(), Value::String(rewrite.to_owned()));
        return value.to_string();
    }
    output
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
    let config = profile_config::read_config(profile)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(toolsets: &[Toolset]) -> (tempfile::TempDir, Tools) {
        let temporary = tempfile::tempdir().unwrap();
        let tools = Tools::new(false, toolsets, None, temporary.path());
        (temporary, tools)
    }

    #[test]
    fn prompt_identity_trailer_omits_empty_lines() {
        let identity = PromptIdentity::new(Some(" model-x ".to_owned()), None, "cli");
        assert_eq!(
            identity.trailer().as_deref(),
            Some("Model: model-x\nPlatform: cli")
        );
        let identity = PromptIdentity::new(
            Some("model-x".to_owned()),
            Some("provider-y".to_owned()),
            "api_server",
        );
        assert_eq!(
            identity.trailer().as_deref(),
            Some("Model: model-x\nProvider: provider-y\nPlatform: api_server")
        );
    }

    #[test]
    fn opt_in_toolsets_need_an_explicit_name() {
        for toolset in OPT_IN_TOOLSETS {
            let source = format!("platform_toolsets:\n  cli: [{}]\n", toolset.name());
            assert_eq!(cli_default_toolsets(&source).unwrap(), [*toolset]);
        }
        for source in ["", "platform_toolsets:\n  cli: [hermes-cli]\n"] {
            let defaults = cli_default_toolsets(source).unwrap();
            assert!(OPT_IN_TOOLSETS.iter().all(|item| !defaults.contains(item)));
        }
    }

    #[test]
    fn same_code_pin_keeps_existing_bytes_and_drops_unavailable_tools() {
        let (_temporary, mut tools) = tools(&[Toolset::TODO, Toolset::CLARIFY]);
        let fresh = tools.definitions().unwrap();
        assert_eq!(
            fresh
                .iter()
                .filter_map(tool_definition_name)
                .collect::<Vec<_>>(),
            ["todo_list", "clarify"]
        );
        let mut pinned_todo = fresh[0].clone();
        pinned_todo["function"]["description"] = json!("PINNED TODO");
        let pin = json!({
            "version": TOOL_PIN_VERSION,
            "tools": [
                pinned_todo,
                {"type":"function","function":{"name":"not_available","description":"x","parameters":{}}}
            ]
        });
        let outcome = tools.apply_tool_pin(Some(&pin)).unwrap();
        let definitions = tools.definitions().unwrap();
        let names: Vec<_> = definitions
            .iter()
            .filter_map(tool_definition_name)
            .collect();
        // The pinned tool keeps its slot and bytes; the unavailable one drops; a new tool
        // this build offers appends at the tail.
        assert_eq!(names, ["todo_list", "clarify"]);
        assert_eq!(definitions[0]["function"]["description"], "PINNED TODO");
        assert_eq!(definitions[1], fresh[1]);
        assert!(outcome.changed);
        // The available tool this process built is appended: the updated merged array is
        // re-pinned.
        assert!(outcome.persist.is_some());
    }

    #[test]
    fn compression_marker_artifacts_block_effectful_calls_but_not_read_only_quotes() {
        let marker = hermes_runtime::compaction::marker::elision_marker(1_800, 2_000);
        let blocked = pruned_argument_error(
            "write_file",
            &json!({"path": "a.txt", "content": format!("prefix {marker} suffix")}),
        )
        .expect("effectful call blocked");
        let payload: Value = serde_json::from_str(&blocked).unwrap();
        assert_eq!(payload["error"], "suspected_pruned_tool_arguments");
        assert_eq!(payload["argument_paths"], json!(["$.content"]));
        assert!(
            payload["message"]
                .as_str()
                .unwrap()
                .contains("Recover the exact content")
        );
        // Read-only registered tools may inspect or quote compressed history.
        assert!(
            pruned_argument_error("web_search", &json!({"query": format!("see {marker}")}))
                .is_none()
        );
        // Legacy "...[truncated]" tails, bare prefixes and template placeholders are ordinary content.
        for text in [
            format!("x{}...[truncated]", "y".repeat(200)),
            "see \u{27ea}HERMES-CONTEXT-COMPRESSION: docs".to_owned(),
            "template \u{27ea}HERMES-CONTEXT-COMPRESSION: {omitted} of {total}".to_owned(),
        ] {
            assert!(pruned_argument_error("write_file", &json!({"content": text})).is_none());
        }
        // A marker cut short after its first rendered count is still an artifact.
        for suffix in [" 1,800", " 1,800 of", " 1,800 of 2,000 chars omitted"] {
            let payload = pruned_argument_error(
                "write_file",
                &json!({"body": format!("\u{27ea}HERMES-CONTEXT-COMPRESSION:{suffix}")}),
            )
            .unwrap();
            assert!(payload.contains("\"$.body\""), "{payload}");
        }
    }

    #[test]
    fn a_changed_pin_version_takes_current_definitions_and_re_pins() {
        let (_temporary, mut tools) = tools(&[Toolset::TODO]);
        let fresh = tools.definitions().unwrap();
        let mut stale = fresh[0].clone();
        stale["function"]["description"] = json!("OLD CODE SCHEMA");
        let pin = json!({"version": "older-build", "tools": [stale]});
        let outcome = tools.apply_tool_pin(Some(&pin)).unwrap();
        assert_eq!(tools.definitions().unwrap(), fresh);
        assert!(!outcome.changed);
        let persisted = outcome.persist.expect("different code re-pins");
        assert_eq!(persisted["version"], TOOL_PIN_VERSION);
        assert_eq!(persisted["tools"], json!(fresh));
    }

    #[test]
    fn a_legacy_name_list_maps_to_current_definitions() {
        let (_temporary, mut tools) = tools(&[Toolset::TODO, Toolset::CLARIFY]);
        let fresh = tools.definitions().unwrap();
        let outcome = tools.apply_tool_pin(Some(&json!(["clarify"]))).unwrap();
        let names: Vec<_> = tools
            .definitions()
            .unwrap()
            .iter()
            .filter_map(tool_definition_name)
            .map(str::to_owned)
            .collect();
        assert_eq!(names, ["clarify", "todo_list"]);
        assert!(outcome.changed);
        let persisted = outcome.persist.expect("legacy pin upgrades");
        assert_eq!(persisted["version"], TOOL_PIN_VERSION);
        assert_eq!(persisted["tools"][0], fresh[1]);
    }

    #[test]
    fn hermes_agent_help_guidance_selects_skill_pointer_only_when_installed_and_offered() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        std::fs::create_dir_all(profile.join("skills/hermes-agent")).unwrap();
        std::fs::write(
            profile.join("skills/hermes-agent/SKILL.md"),
            "---\nname: hermes-agent\ndescription: Hermes operating manual.\n---\nGuide.\n",
        )
        .unwrap();
        let tools = Tools::new(false, &[Toolset::SKILLS], None, profile);
        let prompt = tools.system_prompt(None).unwrap();
        assert!(prompt.contains(HERMES_AGENT_HELP_GUIDANCE), "{prompt}");
        assert!(
            prompt.contains("skill_view(name='hermes-agent')"),
            "{prompt}"
        );
        let prefix = tools.static_system_prefix(None).unwrap();
        assert!(prefix.contains(HERMES_AGENT_HELP_GUIDANCE), "{prefix}");

        // Missing hermes-agent skill -> no dangling skill_view pointer.
        let empty = tempfile::tempdir().unwrap();
        let without_skill = Tools::new(false, &[Toolset::SKILLS], None, empty.path())
            .system_prompt(None)
            .unwrap();
        assert!(
            without_skill.contains(HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS),
            "{without_skill}"
        );
        assert!(
            !without_skill.contains("skill_view(name='hermes-agent')"),
            "{without_skill}"
        );
        // No skills toolset -> no-skills variant even in a profile that has the manual.
        let without_tools = Tools::new(false, &[Toolset::TODO], None, profile)
            .system_prompt(None)
            .unwrap();
        assert!(
            without_tools.contains(HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS),
            "{without_tools}"
        );
        assert!(
            !without_tools.contains("load it with skill_view(name='hermes-agent')"),
            "{without_tools}"
        );
    }

    #[test]
    fn a_missing_pin_pins_the_current_array() {
        let (_temporary, mut tools) = tools(&[Toolset::TODO]);
        let fresh = tools.definitions().unwrap();
        let outcome = tools.apply_tool_pin(None).unwrap();
        assert!(!outcome.changed);
        let persisted = outcome.persist.expect("missing pin persists");
        assert_eq!(persisted["version"], TOOL_PIN_VERSION);
        assert_eq!(persisted["tools"], json!(fresh));
    }

    #[tokio::test]
    async fn tools_pin_project_cwd_and_forward_secret_capture_to_skill_views() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path().join("profile");
        let repo = temporary.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(profile.join("skills/demo")).unwrap();
        std::fs::write(
            profile.join("skills/demo/SKILL.md"),
            "---\nname: demo\ndescription: profile\n---\nProfile body.\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo.join(".hermes/skills/demo")).unwrap();
        std::fs::write(
            repo.join(".hermes/skills/demo/SKILL.md"),
            "---\nname: demo\ndescription: project\n---\nProject body.\n",
        )
        .unwrap();
        std::fs::write(
            profile.join("config.yaml"),
            format!(
                "skills:\n  trusted_project_dirs:\n    - {}\n",
                repo.display()
            ),
        )
        .unwrap();
        let view_call = |name: &str| hermes_contracts::ToolCall {
            id: "view".to_owned(),
            name: "skill_view".to_owned(),
            arguments: json!({"name": name}),
        };
        let tools = Tools::new(false, &[Toolset::SKILLS], None, &profile)
            .with_project_cwd(Some(repo.clone()));
        assert_eq!(tools.project_cwd(), Some(repo.as_path()));
        let rendered = tools.invoke(&view_call("demo"), &[]).await.unwrap();
        let parsed: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["description"], "project", "{rendered}");
        assert!(
            parsed["content"]
                .as_str()
                .unwrap()
                .contains("Project body."),
            "{rendered}"
        );

        // Headless tools have no capture callback: missing secrets stay fail-closed.
        std::fs::create_dir_all(profile.join("skills/setup-demo")).unwrap();
        std::fs::write(
            profile.join("skills/setup-demo/SKILL.md"),
            "---\nname: setup-demo\ndescription: setup\nrequired_environment_variables:\n  - name: RDM_TOOLS_CWD_SECRET\n    prompt: Setup key\n---\nBody.\n",
        )
        .unwrap();
        let headless = Tools::new(false, &[Toolset::SKILLS], None, &profile);
        let missing: Value = serde_json::from_str(
            &headless
                .invoke(&view_call("setup-demo"), &[])
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(missing["setup_needed"], true);
        assert_eq!(
            missing["missing_required_environment_variables"],
            json!(["RDM_TOOLS_CWD_SECRET"])
        );

        let prompts = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&prompts);
        let capture =
            crate::skills_readiness::secret_capture_with_prompt(&profile, move |request| {
                sink.lock().unwrap().push(request.name.clone());
                Some("captured-secret".to_owned())
            });
        let interactive = Tools::new(false, &[Toolset::SKILLS], None, &profile)
            .with_skill_secret_capture(capture);
        assert!(interactive.skill_secret_capture().is_some());
        let ready: Value = serde_json::from_str(
            &interactive
                .invoke(&view_call("setup-demo"), &[])
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ready["setup_needed"], false, "{ready}");
        assert_eq!(ready["readiness_status"], "available");
        assert_eq!(
            *prompts.lock().unwrap(),
            vec!["RDM_TOOLS_CWD_SECRET".to_owned()]
        );
        let env_text = std::fs::read_to_string(profile.join(".env")).unwrap();
        assert!(
            env_text.contains("RDM_TOOLS_CWD_SECRET=captured-secret"),
            "{env_text}"
        );
    }
}

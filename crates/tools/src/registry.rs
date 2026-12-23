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
use crate::clarify::{self, Clarify};
use crate::computer_use::{self, ComputerUse};
use crate::cronjob_manage;
use crate::delegate_task;
use crate::dispatcher::Tool;
use crate::execute_code::{self, ExecuteCode};
use crate::image_generate::ImageGenerate;
use crate::lsp::LspService;
use crate::lsp_diagnostics;
use crate::memory_tool::MemoryStore;
use crate::session_search::{self, SessionSearch};
use crate::skill_manage::{self, SkillManage};
use crate::skills_tool::{self, SkillsTool};
use crate::speech::{TextToSpeech, TranscribeAudio};
use crate::terminal::{Terminal, background::Registry, process};
use crate::video_generate::VideoGenerate;
use crate::vision_analyze::VisionAnalyze;
use crate::web::{self, Web};
use crate::workspace::Workspace;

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
    pub effect: EffectClass,
    /// The tool enforces its own write policy (staging, gates) instead of the shared approval.
    pub native_write_policy: bool,
    /// Availability (upstream `check_fn`).
    pub check: fn(&BuildEnv) -> bool,
    pub build: fn(&mut BuildEnv) -> Tool,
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
        effect,
        native_write_policy: false,
        check,
        build,
    }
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
    entry(
        clarify::TOOL,
        Some(Toolset::CLARIFY),
        EffectClass::ReadOnly,
        always,
        |_| Tool::Clarify(Arc::new(Clarify::new(None))),
    ),
    ToolEntry {
        native_write_policy: true,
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
        ..entry(
            skill_manage::TOOL,
            Some(Toolset::SKILLS),
            EffectClass::External,
            always,
            |env| Tool::SkillManage(Arc::new(SkillManage::new(&env.profile))),
        )
    },
    entry(
        web::SEARCH_TOOL,
        Some(Toolset::WEB),
        EffectClass::ReadOnly,
        always,
        |env| Tool::WebSearch(env.web()),
    ),
    entry(
        web::EXTRACT_TOOL,
        Some(Toolset::WEB),
        EffectClass::ReadOnly,
        always,
        |env| Tool::WebExtract(env.web()),
    ),
    entry(
        crate::vision_analyze::VISION_TOOL,
        Some(Toolset::VISION),
        EffectClass::ReadOnly,
        |env| VisionAnalyze::available(&env.profile),
        |env| Tool::VisionAnalyze(Arc::new(VisionAnalyze::new(&env.profile))),
    ),
    entry(
        crate::vision_analyze::VIDEO_TOOL,
        Some(Toolset::VIDEO),
        EffectClass::ReadOnly,
        |env| VisionAnalyze::available(&env.profile),
        |env| Tool::VideoAnalyze(Arc::new(VisionAnalyze::new(&env.profile))),
    ),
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
    entry(
        "search_files",
        Some(Toolset::FILE),
        EffectClass::ReadOnly,
        has_workspace,
        |env| Tool::SearchFiles(env.workspace()),
    ),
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
    entry(
        "write_file",
        Some(Toolset::FILE),
        EffectClass::WorkspaceWrite,
        has_workspace,
        |env| Tool::WriteFile {
            workspace: env.workspace(),
            profile: env.profile.clone(),
            lsp: Arc::clone(&env.lsp),
        },
    ),
    entry(
        "patch",
        Some(Toolset::FILE),
        EffectClass::WorkspaceWrite,
        has_workspace,
        |env| Tool::Patch {
            workspace: env.workspace(),
            profile: env.profile.clone(),
            lsp: Arc::clone(&env.lsp),
        },
    ),
    entry(
        "terminal",
        Some(Toolset::TERMINAL),
        EffectClass::External,
        has_workspace,
        |env| {
            let terminal =
                Terminal::new(env.workspace().root_path().to_owned(), env.profile.clone());
            env.process_registry = Some(terminal.registry());
            Tool::Terminal(terminal)
        },
    ),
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
    entry(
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
    ),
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
    entry(
        delegate_task::TOOL,
        Some(Toolset::DELEGATION),
        EffectClass::External,
        always,
        |_| Tool::DelegateTask(Arc::new(delegate_task::DelegateTask::new())),
    ),
];

/// The tools `toolsets` offer in `env`, in registry order. `fixture_echo` adds the test tool.
pub fn resolve(fixture_echo: bool, toolsets: &[Toolset], env: &mut BuildEnv) -> Vec<Tool> {
    let mut tools = Vec::new();
    for entry in ALL {
        let selected = match entry.toolset {
            None => fixture_echo,
            Some(toolset) => toolsets.contains(&toolset),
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

/// The toolset a native tool belongs to, for `fallback_for_toolsets` / `requires_toolsets`.
pub fn toolset_of(name: &str) -> Option<&'static str> {
    lookup(name)?.toolset.map(Toolset::name)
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

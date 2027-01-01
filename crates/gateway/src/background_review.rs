//! Post-turn background review (`agent/background_review.py`): after enough user turns
//! (`memory.nudge_interval`) or tool-calling iterations (`skills.creation_nudge_interval`) a
//! reviewer replays the conversation with a review prompt and may write memory and skills.
//!
//! The reviewer runs detached on the main route, or on `auxiliary.background_review` when that
//! names a provider and model (then it replays a compact digest, as upstream does for a cold
//! cache). Its tool surface is only `memory`, `skill_manage`, `skills_list` and `skill_view`;
//! every write carries origin `background_review`: staged with `memory.write_approval` /
//! `skills.write_approval`, memory patch and remove always staged (the unattended delete gate),
//! skill deletes refused, a skill file changed only after it was loaded this review, and every
//! skill write scanned (again when its approval replays it).
//!
//! The review is `auxiliary.background_review.enabled` (upstream default on). Interactive chat
//! and the API gateway spawn it after a committed turn; one-shot runs do not (their exit takes
//! the review thread with it) and cron does not (`skip_background_review=True`).
//!
//! One review runs per session at a time; a review that comes due meanwhile is dropped, as
//! upstream's `prepare_background_review_run` does. The reviewer reads its main route when it starts, so a `/model` switch
//! moves it ([`Reviewer::set_main`]). Its calls are recorded on the parent session under the
//! `background_review` task, and `read_file` / `search_files` are dispatched when the parent
//! offers them. Complete `read_file` reads of profile skill files register with the
//! read-before-write guard. `auxiliary.background_review.max_input_tokens` bounds the aggregate
//! input across the fork's tool loop, `extra_tools` admits named parent tools, routed forks honor
//! `reasoning_effort` (same-model forks keep the parent's cache-parity reasoning config with a
//! one-time warning), and `display.memory_notifications` (`off|on|verbose`, per-platform
//! overridable) controls the summary. The summary goes to stderr plus any injected notifier
//! (gateway chat delivery).

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::review_idle_queue::{IdleProbe, QueueClock, ReviewIdleQueue, defer_review};
use async_trait::async_trait;
use futures_util::FutureExt;
use hermes_config::auxiliary_config::{AuxiliaryTaskSettings, task_settings_for_profile};
use hermes_config::memory::MemoryConfig;
use hermes_config::model::{CacheTtl, CacheTtlCeilings, ReasoningConfig};
use hermes_config::providers::CustomProviders;
use hermes_config::review::{MemoryNotificationMode, ReviewConfig};
use hermes_contracts::{Message, SessionId, ToolCall};
use hermes_runtime::{
    AdapterError, ApprovalDecision, Model as _, Session, ToolDispatcher, ToolEffect,
    ToolPreparation, TurnError, TurnInput, TurnLimits, pricing::UsageRecord, run_turn_with_policy,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use hermes_providers::ChatModel;
use hermes_providers::{ApiMode, auxiliary, custom as providers};
use hermes_tools::memory_provider::{
    MemoryManager, PRE_COMPRESS_CHECKPOINT_API_VERSION, ProviderToolContext, normalize_tool_schema,
    sanitize_memory_context, with_manager,
};
use hermes_tools::memory_tool::MemoryStore;
use hermes_tools::profile_config as profiles;
use hermes_tools::skill_manage::{self, ReadMarks, SkillManage};
use hermes_tools::skills_tool::{self, SkillsTool};
use hermes_tools::workspace::Workspace;
use hermes_tools::{memory_tool, read_file, search_files};

/// `_REVIEW_MAX_ITERATIONS`.
const MAX_MODEL_CALLS: usize = 16;
const REVIEW_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a finishing session waits for a review still in flight.
const FINISH_WAIT: Duration = Duration::from_secs(60);
const DIGEST_TAIL: usize = 24;
/// The `task` the fork's usage is recorded under on the parent session.
const TASK: &str = "background_review";

const MEMORY_ROUTING_BLOCK: &str = concat!(
    "TWO distinct stores \u{2014} pick the right one for each fact:\n",
    "  \u{2022} USER.md (memory tool, target='user'): who the user is \u{2014} persona, preferences, ",
    "communication and work style, personal details they revealed, and expectations about how you ",
    "should behave.\n",
    "  \u{2022} MEMORY.md (memory tool, target='memory'): facts about the ENVIRONMENT you operate in \u{2014} ",
    "tool quirks, project conventions, config gotchas, paths and endpoints that matter.\n\n",
    "One fact goes to ONE store, never both \u{2014} writing it to both bloats both files until they hit ",
    "their size limits and crowds out the facts that matter; misrouting it puts it where the next ",
    "session won't look. If the tool schema lists only one ",
    "target, that store is the only one enabled \u{2014} use it and skip the other.\n\n",
    "Save only facts GROUNDED in this conversation \u{2014} a user message or tool result you can point ",
    "to. Never infer the user's traits, skill level, role, mood or preferences from topic, tone or ",
    "tools used, and never turn a one-off request into a standing preference (in either store) ",
    "unless the user marked it general ('always', 'from now on', 'remember') or stated a standing ",
    "like/dislike ('I hate X', 'stop doing Y'). If unsure, leave it ",
    "out \u{2014} a wrong fact misleads every future session.\n\n",
);

const LESSON_LAYER_BLOCK: &str = concat!(
    "What a skill IS: the instructions for doing a class of task the most efficient and correct ",
    "way, to THIS user's specifications \u{2014} the procedure, the tools and commands that work, the ",
    "order, the user's preferences for how the result should look, and the pitfalls that cost time. ",
    "A future session should be able to follow it and produce what the user wants on the first ",
    "try. Everything below is about writing that well:\n",
    "  \u{2022} Procedure first: the steps in the order they are done, with the concrete commands, tool ",
    "calls, and decision points. Lessons and pitfalls attach to the step they affect.\n",
    "  \u{2022} A pitfall is a generalizable rule + one clause of WHY (the mechanism), imperative. 'Grep the ",
    "test tree for the SYMBOL before widening a helper signature \u{2014} hand-rolled mocks reimplement the ",
    "old shape and fail on a shard you did not run.' Not a narrative of what happened this session.\n",
    "  \u{2022} No PR/issue numbers, dates, ticket IDs, or quoted user text as content \u{2014} the rule must stand ",
    "without the incident behind it. Keep a short quote ONLY when the quote itself is the clearest ",
    "statement of the rule.\n",
    "  \u{2022} The same lesson learned twice is ONE rule. Before adding, search the skill (and its ",
    "references/) for the rule already stated; strengthen or clarify it rather than appending a ",
    "second copy.\n",
    "  \u{2022} Not a duplicate of what the environment already teaches: repo AGENTS.md files, tool schema ",
    "descriptions, and other always-loaded context. A skill carries the WORKFLOW and the pitfalls; ",
    "it does not restate the codebase map or a tool's parameter list.\n",
    "  \u{2022} Always-on rules (standing user preferences, gates that apply to every instance of the ",
    "task) live in SKILL.md itself, whole. references/ is for depth that is only needed sometimes: ",
    "a decision table, a recipe, a domain note \u{2014} each file topical and reusable, never ",
    "'<date>-<incident>.md'. Prefer extending an existing references/ file over creating one; ",
    "a skill with dozens of one-off references is the failure shape, not the goal.\n",
    "  \u{2022} Fix the skill in place when it is wrong: edit the sentence that misled, do not append ",
    "'UPDATE: actually...' underneath it.\n\n",
);

const DO_NOT_CAPTURE_BLOCK: &str = concat!(
    " (these become persistent self-imposed constraints that bite you later when the environment ",
    "changes):\n",
    "  \u{2022} Environment-dependent failures: missing binaries, fresh-install errors, post-migration ",
    "path mismatches, 'command not found', unconfigured credentials, uninstalled packages. The ",
    "user can fix these \u{2014} they are not durable rules.\n",
    "  \u{2022} Negative claims about tools or features ('browser tools do not work', 'X tool is broken', ",
    "'cannot use Y from execute_code'). These harden into refusals the agent cites against itself ",
    "for months after the actual problem was fixed.\n",
    "  \u{2022} Session-specific transient errors that resolved before the conversation ended. If ",
    "retrying worked, the lesson is the retry pattern, not the original failure.\n",
    "  \u{2022} One-off task narratives. A user asking 'summarize today's market' or 'analyze this PR' is ",
    "not a class of work that warrants a skill.\n\n",
    "  \u{2022} Unresolved failures: if the session ended WITHOUT actually finding a working method \u{2014} you ",
    "tried several things, none worked, and told the user to check manually \u{2014} do NOT write those ",
    "attempts up as a 'reliable workflow' or 'recommended approach'. That presents an untested ",
    "sequence of failures as validated guidance a future session will trust and repeat. Either say ",
    "'Nothing to save', or, only if you are independently confident of a real working alternative ",
    "(not something you are merely guessing might work), capture ONLY that alternative \u{2014} never the ",
    "dead ends, and never dressed up as best practice.\n\n",
    "If a tool failed because of setup state, capture the FIX (install command, config step, env ",
    "var to set) under an existing setup or troubleshooting skill \u{2014} never 'this tool does not ",
    "work' as a standalone constraint.\n\n",
);

/// `_MEMORY_REVIEW_PROMPT`.
fn memory_prompt() -> String {
    [
        "Review the conversation above and consider saving to memory if appropriate.\n\nMemory has ",
        MEMORY_ROUTING_BLOCK,
        "If something stands out, save it once, in the right store, using the memory tool with the matching target. If nothing is worth saving, just say 'Nothing to save.' and stop.",
    ]
    .concat()
}

/// `_SKILL_REVIEW_PROMPT`.
fn skill_prompt() -> String {
    [
        concat!(
            "Review the conversation above and update the skill library. Be ACTIVE \u{2014} most sessions produce ",
            "at least one skill update, even if small. A pass that does nothing is a missed learning ",
            "opportunity, not a neutral outcome.\n\n",
            "Target shape of the library: CLASS-LEVEL skills, each with a SKILL.md of always-on rules and a ",
            "small `references/` set of topical depth. Not a flat list of narrow one-session skills, and ",
            "not an umbrella hoarding a references/ file per session. This shapes HOW you update, not ",
            "WHETHER you update.\n\n",
        ),
        LESSON_LAYER_BLOCK,
        concat!(
            "Signals to look for (any one of these warrants action):\n",
            "  \u{2022} User corrected your style, tone, format, legibility, or verbosity. Frustration signals ",
            "like 'stop doing X', 'this is too verbose', 'don't format like this', 'why are you ",
            "explaining', 'just give me the answer', 'you always do Y and I hate it', or an explicit ",
            "'remember this' are FIRST-CLASS skill signals, not just memory signals. Update the relevant ",
            "skill(s) to embed the preference so the next session starts already knowing.\n",
            "  \u{2022} User corrected your workflow, approach, or sequence of steps. Encode the correction as a ",
            "pitfall or explicit step in the skill that governs that class of task.\n",
            "  \u{2022} Non-trivial technique, fix, workaround, debugging path, or tool-usage pattern emerged ",
            "that a future session would benefit from. Capture it.\n",
            "  \u{2022} A skill that got loaded or consulted this session turned out to be wrong, missing a step, ",
            "or outdated. Patch it NOW.\n\n",
            "Preference order \u{2014} prefer the earliest action that fits, but do pick one when a signal above ",
            "fired:\n",
            "  1. UPDATE A CURRENTLY-LOADED SKILL. Look back through the conversation for skills the user ",
            "loaded via /skill-name or you read via skill_view. If any of them covers the territory of the ",
            "new learning, PATCH that one first (re-load it with skill_view during this review \u{2014} see ",
            "Read-before-write below). It is the skill that was in play, so it's the right one to extend \u{2014} ",
            "whoever wrote it: hand-written, installed, bundled, and pinned skills are all yours to ",
            "improve. The one exception is a skill the user LOCKED (`hermes curator lock`): skill_manage ",
            "refuses it \u{2014} do not retry and do not recreate it under another name; put the suggested ",
            "change in your summary instead.\n",
            "  2. UPDATE AN EXISTING UMBRELLA (via skills_list + skill_view). If no loaded skill fits but ",
            "an existing class-level skill does, patch it. Add a subsection, a pitfall, or broaden a ",
            "trigger.\n",
            "  3. ADD A SUPPORT FILE under an existing umbrella. Skills can be packaged with three kinds ",
            "of support files \u{2014} use the right directory per kind:\n",
            "     \u{2022} `references/<topic>.md` \u{2014} topical depth needed only sometimes: a decision table, a ",
            "reproduction recipe, provider quirks, condensed domain notes or API excerpts. Name it by ",
            "TOPIC and extend an existing file when one covers the topic; do not create a per-session or ",
            "per-incident file, and do not paste error transcripts \u{2014} distill them to the rule.\n",
            "     \u{2022} `templates/<name>.<ext>` \u{2014} starter files meant to be copied and modified (boilerplate ",
            "configs, scaffolding, a known-good example the agent can `reproduce with modifications`).\n",
            "     \u{2022} `scripts/<name>.<ext>` \u{2014} statically re-runnable actions the skill can invoke directly ",
            "(verification scripts, fixture generators, deterministic probes, anything the agent should ",
            "run rather than hand-type each time).\n",
            "     Add support files via skill_manage action=write_file with file_path starting ",
            "'references/', 'templates/', or 'scripts/'. The umbrella's SKILL.md should gain a one-line ",
            "pointer to any new support file so future agents know it exists.\n",
            "  4. CREATE A NEW CLASS-LEVEL UMBRELLA SKILL when no existing skill covers the class. The ",
            "name MUST be at the class level. The name MUST NOT be a specific PR number, error string, ",
            "feature codename, library-alone name, or 'fix-X / debug-Y / audit-Z-today' session artifact. ",
            "If the proposed name only makes sense for today's task, it's wrong \u{2014} fall back to (1), (2), ",
            "or (3).\n\n",
            "Read-before-write (ENFORCED \u{2014} skill_manage refuses otherwise): before you patch or edit an ",
            "existing skill's SKILL.md, call skill_view(name) for that skill during this review. Before ",
            "you overwrite or remove an EXISTING supporting file, call skill_view(name, file_path=...) for ",
            "that exact file. Content quoted earlier in the conversation transcript does NOT count \u{2014} the ",
            "guard requires a fresh load within this review, and your write must be based on what ",
            "skill_view just returned. Creating a brand-new skill or adding a NEW supporting file needs no ",
            "prior read. If a write is refused with a read-before-write error, call skill_view for the ",
            "named target once and retry the write once; do not loop.\n\n",
            "User-preference embedding (important): when the user expressed a style/format/workflow ",
            "preference, the update belongs in the SKILL.md body, not just in memory. Memory captures 'who ",
            "the user is and what the current situation and state of your operations are'; skills capture ",
            "'how to do this class of task for this user'. When they complain about how you handled a ",
            "task, the skill that governs that task needs to carry the lesson.\n\n",
            "If you notice two existing skills that overlap, note it in your reply \u{2014} the background ",
            "curator handles consolidation at scale. Never delete a skill here.\n\n",
            "Do NOT capture",
        ),
        DO_NOT_CAPTURE_BLOCK,
        concat!(
            "'Nothing to save.' is a real option but should NOT be the default. If the session ran ",
            "smoothly with no corrections and produced no new technique, just say 'Nothing to save.' and ",
            "stop. Otherwise, act.",
        ),
    ]
    .concat()
}

/// `_COMBINED_REVIEW_PROMPT`.
fn combined_prompt() -> String {
    [
        "Review the conversation above and update two things:\n\n**Memory**: ",
        MEMORY_ROUTING_BLOCK,
        concat!(
            "**Skills**: how to do this class of task. Be ACTIVE \u{2014} most sessions produce at least one ",
            "skill update. A pass that does nothing is a missed learning opportunity, not a neutral ",
            "outcome.\n\n",
            "Target shape of the skill library: CLASS-LEVEL skills with a SKILL.md of always-on rules and a ",
            "small `references/` set of topical depth \u{2014} not narrow one-session skills, and not an umbrella ",
            "hoarding a references/ file per session.\n\n",
        ),
        LESSON_LAYER_BLOCK,
        concat!(
            "Signals that warrant a skill update (any one is enough):\n",
            "  \u{2022} User corrected your style, tone, format, legibility, verbosity, or approach. Frustration ",
            "is a FIRST-CLASS skill signal, not just a memory signal. 'stop doing X', 'don't format like ",
            "this', 'I hate when you Y' \u{2014} embed the lesson in the skill that governs that task so the next ",
            "session starts fixed.\n",
            "  \u{2022} Non-trivial technique, fix, workaround, or debugging path emerged.\n",
            "  \u{2022} A skill that was loaded or consulted turned out wrong, missing, or outdated \u{2014} patch it ",
            "now.\n\n",
            "Preference order for skills \u{2014} pick the earliest that fits:\n",
            "  1. UPDATE A CURRENTLY-LOADED SKILL. Check what skills were loaded via /skill-name or ",
            "skill_view in the conversation. If one of them covers the learning, PATCH it first (re-load ",
            "it with skill_view during this review \u{2014} see Read-before-write below). It was in play; it's ",
            "the right place, whoever wrote it.\n",
            "  2. UPDATE AN EXISTING UMBRELLA (skills_list + skill_view to find the right one). Patch it.\n",
            "  3. ADD A SUPPORT FILE under an existing umbrella via skill_manage action=write_file. Three ",
            "kinds: `references/<topic>.md` for topical depth (decision tables, recipes, quirks, condensed ",
            "domain notes) \u{2014} extend an existing topical file before creating one, never a per-session file; ",
            "`templates/<name>.<ext>` for starter files meant to be copied and modified; ",
            "`scripts/<name>.<ext>` for statically re-runnable actions (verification, fixture generators, ",
            "probes). Add a one-line pointer in SKILL.md so future agents find them.\n",
            "  4. CREATE A NEW CLASS-LEVEL UMBRELLA when nothing exists. Name at the class level \u{2014} NOT a ",
            "PR number, error string, codename, library-alone name, or 'fix-X / debug-Y' session artifact. ",
            "If the name only fits today's task, fall back to (1), (2), or (3).\n\n",
            "Read-before-write (ENFORCED \u{2014} skill_manage refuses otherwise): before patching or editing an ",
            "existing skill's SKILL.md, call skill_view(name) during this review; before overwriting or ",
            "removing an EXISTING supporting file, call skill_view(name, file_path=...) for that exact ",
            "file. Content quoted earlier in the transcript does NOT count \u{2014} base the write on what ",
            "skill_view just returned. New skills and NEW supporting files need no prior read. On a ",
            "read-before-write refusal: view the named target once, retry the write once, do not loop.\n\n",
            "User-preference embedding: when the user complains about how you handled a task, update the ",
            "skill that governs that task rather than memory. Memory says 'who the user is and ",
            "what the current situation and state of your operations are'; skills say 'how to do this ",
            "class of task for this user'. A user-preference lesson lives in exactly ONE place: the skill ",
            "that governs the task when one exists, USER.md only for cross-cutting preferences no skill ",
            "owns \u{2014} never both. Duplicating it is how a memory file ends up restating SKILL.md until both ",
            "hit their size limits.\n\n",
            "If you notice overlapping existing skills, mention it \u{2014} the background curator handles ",
            "consolidation. Never delete a skill here.\n\n",
            "Do NOT capture as skills",
        ),
        DO_NOT_CAPTURE_BLOCK,
        concat!(
            "Act on whichever of the two dimensions has real signal. If genuinely nothing stands out on ",
            "either, say 'Nothing to save.' and stop \u{2014} but don't reach for that conclusion as a default.",
        ),
    ]
    .concat()
}

/// The prompt for `(review_memory, review_skills)` (`_PROMPT_NAME_BY_SCOPE`); skills-only is
/// also the default.
fn prompt_for(review_memory: bool, review_skills: bool) -> String {
    match (review_memory, review_skills) {
        (true, true) => combined_prompt(),
        (true, false) => memory_prompt(),
        _ => skill_prompt(),
    }
}

/// The main route a review that has no route of its own uses: the parent's endpoint, model and
/// credentials.
#[derive(Clone)]
pub struct MainRoute {
    pub base_url: String,
    pub model: String,
    pub mode: ApiMode,
    pub provider: Option<String>,
    pub cache_ttl: CacheTtl,
    pub route_ttl_ceilings: CacheTtlCeilings,
    pub reasoning: Option<ReasoningConfig>,
    pub custom: Option<Arc<providers::Route>>,
    pub default_headers: Vec<(String, String)>,
    pub session_scope: Option<String>,
    pub native: hermes_config::model::NativeConfig,
}

/// Everything a review needs from the session that spawns it.
pub struct ReviewSetup {
    pub root: PathBuf,
    pub custom_providers: CustomProviders,
    /// The parent session offers the `memory` tool.
    pub memory_available: bool,
    /// The parent session offers `skill_manage`.
    pub skills_available: bool,
    /// The parent's workspace and the schemas of its read-only file tools, when it has them.
    pub files: Option<(PathBuf, Vec<Value>)>,
    /// External memory manager, for provider tools and mirroring review memory writes.
    pub memory_manager: Option<Arc<Mutex<MemoryManager>>>,
}

/// The tools of the review fork (`_review_tool_whitelist`, dispatch side): `memory` only when
/// the trigger was a memory review, `skill_manage` with the background guards, and read-only
/// skill browsing. Anything else is denied.
struct ReviewTools {
    root: PathBuf,
    memory: Option<Arc<Mutex<MemoryStore>>>,
    memory_manager: Option<Arc<Mutex<MemoryManager>>>,
    skills: Arc<SkillsTool>,
    manage: Option<Arc<SkillManage>>,
    reads: ReadMarks,
    /// `read_file` / `search_files` over a workspace of the fork's own (so its reads never
    /// touch the parent's repeat-read bookkeeping), with their advertised schemas.
    files: Option<(Arc<Workspace>, Vec<Value>)>,
    /// `auxiliary.background_review.extra_tools`: named parent tools admitted to dispatch.
    extra_tools: Vec<String>,
}

impl ReviewTools {
    fn new(setup: &ReviewSetup, review_memory: bool, extra_tools: Vec<String>) -> Self {
        let reads: ReadMarks = Arc::new(Mutex::new(HashSet::new()));
        let config = profiles::read_config(&setup.root)
            .ok()
            .and_then(|source| MemoryConfig::parse(&source).ok())
            .unwrap_or_default();
        let memory = (review_memory && setup.memory_available && config.any_enabled()).then(|| {
            Arc::new(Mutex::new(
                MemoryStore::load(setup.root.join("memories"), config).for_background_review(),
            ))
        });
        let memory_manager = review_memory
            .then(|| setup.memory_manager.clone())
            .flatten();
        let manage = setup.skills_available.then(|| {
            Arc::new(SkillManage::new(&setup.root).for_background_review(Arc::clone(&reads)))
        });
        let files = setup.files.as_ref().and_then(|(root, definitions)| {
            let workspace = Workspace::open(root, &setup.root).ok()?;
            Some((Arc::new(workspace), definitions.clone()))
        });
        Self {
            root: setup.root.clone(),
            memory,
            memory_manager,
            skills: Arc::new(SkillsTool::new(&setup.root)),
            manage,
            reads,
            files,
            extra_tools,
        }
    }

    fn definitions(&self) -> Vec<Value> {
        let mut definitions = Vec::new();
        if let Some(memory) = &self.memory {
            let config = memory
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .config();
            definitions.push(memory_tool::schema(&config));
        }
        let mut tools: Vec<Value> = definitions
            .into_iter()
            .map(|function| json!({"type": "function", "function": function}))
            .collect();
        if let Some(manager) = &self.memory_manager {
            let schemas = with_manager(manager, |manager| manager.get_all_tool_schemas());
            let mut existing: HashSet<String> = tools
                .iter()
                .filter_map(|tool| {
                    tool.get("function")
                        .and_then(|function| function.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            existing.extend(
                [
                    skill_manage::TOOL,
                    skills_tool::LIST_TOOL,
                    skills_tool::VIEW_TOOL,
                    "read_file",
                    "search_files",
                ]
                .into_iter()
                .map(str::to_owned),
            );
            for raw in schemas {
                let Some(schema) = normalize_tool_schema(&raw) else {
                    continue;
                };
                let Some(name) = schema.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if existing.contains(name) || crate::background_review::is_reserved_tool(name) {
                    continue;
                }
                existing.insert(name.to_owned());
                tools.push(json!({"type": "function", "function": schema}));
            }
        }
        if let Some(manage) = &self.manage {
            tools.push(json!({"type": "function", "function": manage.definition()}));
        }
        tools.push(json!({"type": "function", "function": skills_tool::list_definition()}));
        tools.push(json!({"type": "function", "function": skills_tool::view_definition()}));
        if let Some((_, files)) = &self.files {
            tools.extend(files.iter().cloned());
        }
        tools
    }

    fn is_provider_tool(&self, name: &str) -> bool {
        self.memory_manager
            .as_ref()
            .is_some_and(|manager| with_manager(manager, |manager| manager.has_tool(name)))
    }

    fn is_extra_tool(&self, name: &str) -> bool {
        self.extra_tools.iter().any(|extra| extra == name)
    }

    fn allowed(&self, name: &str) -> bool {
        match name {
            "memory" => self.memory.is_some(),
            skill_manage::TOOL => self.manage.is_some(),
            skills_tool::LIST_TOOL | skills_tool::VIEW_TOOL => true,
            "read_file" => true,
            "search_files" => self.files.is_some(),
            name if self.is_provider_tool(name) => true,
            name if self.is_extra_tool(name) => true,
            _ => false,
        }
    }

    fn deny_message(&self, name: &str) -> String {
        let extra = if self.extra_tools.is_empty() {
            String::new()
        } else {
            format!(
                " Configured extra tools also allowed: {}.",
                self.extra_tools.join(", ")
            )
        };
        format!(
            "Background review denied non-whitelisted tool: {name}. Allowed here: skill_view/skills_list/read_file/search_files to read, skill_manage(action='patch'|...) to change skills and memory for notes.{extra} Do not retry {name}."
        )
    }
}

#[async_trait]
impl ToolDispatcher for ReviewTools {
    fn prepare(&self, call: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        if !self.allowed(&call.name) {
            return Ok(ToolPreparation::Blocked(self.deny_message(&call.name)));
        }
        match call.name.as_str() {
            "read_file" => {
                if call
                    .arguments
                    .get("path")
                    .and_then(Value::as_str)
                    .is_none_or(|path| path.trim().is_empty())
                {
                    return Ok(ToolPreparation::Blocked(
                        "expected a path inside the workspace or a profile skill file".to_owned(),
                    ));
                }
            }
            "search_files" => {
                if let Err(error) = search_files::path(&call.arguments) {
                    return Ok(ToolPreparation::Blocked(error.to_string()));
                }
            }
            _ => {}
        }
        Ok(ToolPreparation::Ready(match call.name.as_str() {
            "memory" | skill_manage::TOOL => ToolEffect::External,
            name if self.is_provider_tool(name) || self.is_extra_tool(name) => ToolEffect::External,
            _ => ToolEffect::ReplaySafe,
        }))
    }

    async fn approve_external(&self, _session: &SessionId, _call: &ToolCall) -> ApprovalDecision {
        // Writes are gated inside the tools (staged or refused), never by a prompt.
        ApprovalDecision::Approved
    }

    /// The detached review fork's compaction passes provider context through best-effort;
    /// `review_compaction_policy` keeps `checkpoint_required` off for forks.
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
                Ok(context) => Ok(sanitize_memory_context(&context)),
                Err(error) if require_checkpoint => Err(error),
                Err(_) => Ok(String::new()),
            }
        })
    }

    async fn invoke(&self, call: &ToolCall, _history: &[Message]) -> Result<String, AdapterError> {
        let arguments = &call.arguments;
        Ok(match call.name.as_str() {
            "memory" => {
                let reply = match &self.memory {
                    Some(memory) => memory
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .call(arguments),
                    None => return Err(std::io::Error::other("memory is not available").into()),
                };
                if let Some(manager) = &self.memory_manager
                    && let Ok(result) = serde_json::from_str::<Value>(&reply)
                {
                    with_manager(manager, |manager| {
                        manager.notify_memory_tool_write(
                            &result,
                            arguments,
                            &json!({"tool_name": "memory"}),
                        );
                    });
                }
                reply
            }
            skill_manage::TOOL => match &self.manage {
                Some(manage) => manage.invoke(arguments, true),
                None => return Err(std::io::Error::other("skill_manage is not available").into()),
            },
            "read_file" => self.invoke_read_file(arguments).await?,
            "search_files" => {
                let Some((workspace, _)) = &self.files else {
                    return Err(std::io::Error::other("file tools are not available").into());
                };
                let workspace = Arc::clone(workspace);
                search_files::invoke(workspace, arguments).await?
            }
            skills_tool::LIST_TOOL => self.skills.list(arguments),
            skills_tool::VIEW_TOOL => {
                let reply = self.skills.view(arguments);
                let loaded = serde_json::from_str::<Value>(&reply)
                    .ok()
                    .is_some_and(|value| {
                        value.get("success").and_then(Value::as_bool) == Some(true)
                    });
                if loaded && let Some(name) = arguments.get("name").and_then(Value::as_str) {
                    let file = arguments.get("file_path").and_then(Value::as_str);
                    self.reads
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(skill_manage::read_key(name, file));
                }
                reply
            }
            name if self.is_provider_tool(name) => {
                let Some(manager) = &self.memory_manager else {
                    return Err(std::io::Error::other("memory provider is not available").into());
                };
                with_manager(manager, |manager| {
                    manager.handle_tool_call(
                        name,
                        arguments,
                        &ProviderToolContext {
                            session_id: None,
                            hermes_home: Some(self.root.clone()),
                            agent_identity: None,
                        },
                    )
                })
            }
            name if self.is_extra_tool(name) => {
                return Err(std::io::Error::other(format!(
                    "configured review extra tool '{name}' is not available on this host"
                ))
                .into());
            }
            _ => return Err(std::io::Error::other("cannot dispatch an unavailable tool").into()),
        })
    }
}

impl ReviewTools {
    /// `read_file` in the review fork: workspace files stay confined to the parent workspace;
    /// profile/configured skill files are read through the skill catalog and register their
    /// complete read with the `skill_manage` read-before-write guard (upstream #61521).
    async fn invoke_read_file(&self, arguments: &Value) -> Result<String, AdapterError> {
        let raw_path = arguments
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut workspace_reply: Option<String> = None;
        if let Some((workspace, _)) = &self.files
            && let Ok(path) = read_file::path(arguments)
        {
            let reply = read_file::invoke(Arc::clone(workspace), arguments).await?;
            let parsed = serde_json::from_str::<Value>(&reply).ok();
            let missing = parsed.as_ref().is_some_and(|value| {
                value.get("error").is_some() || value.get("not_found") == Some(&json!(true))
            });
            if !missing {
                if parsed
                    .as_ref()
                    .is_some_and(|value| read_is_complete(arguments, value))
                {
                    let absolute = workspace.root_path().join(&path);
                    if let Some((skill, file_path)) = self.skills.skill_file_target(&absolute) {
                        self.reads
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(skill_manage::read_key(&skill, Some(&file_path)));
                    }
                }
                return Ok(reply);
            }
            workspace_reply = Some(reply);
        }
        match self.skills.read_review_skill_file(raw_path) {
            Ok(Some(file)) => {
                let (offset, limit) = read_file::requested_range(arguments);
                let reply = read_file::render_profile_skill_read(&file.bytes, offset, limit);
                if serde_json::from_str::<Value>(&reply)
                    .ok()
                    .is_some_and(|value| read_is_complete(arguments, &value))
                {
                    self.reads
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(skill_manage::read_key(&file.skill, Some(&file.file_path)));
                }
                Ok(reply)
            }
            Ok(None) => Ok(workspace_reply.unwrap_or_else(|| {
                json!({
                    "error": format!(
                        "read_file can only read workspace files and profile skill files: '{raw_path}' is outside both."
                    )
                })
                .to_string()
            })),
            Err(error) => Ok(json!({"error": error}).to_string()),
        }
    }
}

/// Whether a `read_file` response delivered the complete file (partial ranges do not satisfy the
/// background-review read-before-write guard, matching upstream `read_file` marking).
fn read_is_complete(arguments: &Value, response: &Value) -> bool {
    let (offset, _) = read_file::requested_range(arguments);
    offset == 1
        && response.get("error").is_none()
        && response.get("not_found") != Some(&json!(true))
        && response.get("is_binary") != Some(&json!(true))
        && response.get("truncated") != Some(&json!(true))
        && response.get("truncated_lines") != Some(&json!(true))
        && response.get("next_offset").is_none()
        && response.get("content").and_then(Value::as_str).is_some()
}

fn is_reserved_tool(name: &str) -> bool {
    matches!(
        name,
        "memory"
            | skill_manage::TOOL
            | skills_tool::LIST_TOOL
            | skills_tool::VIEW_TOOL
            | "read_file"
            | "search_files"
    )
}

/// The fork's in-memory conversation: the parent's history, then the review prompt and replies.
/// Compaction state stays local to the fork (upstream `_detach_fork_compression`): the parent's
/// session row and transcript are never mutated.
struct ReviewSession {
    id: SessionId,
    messages: Vec<Message>,
    /// One record per model call the fork made, for the parent session's accounting.
    usage: Vec<UsageRecord>,
    compaction: Option<hermes_runtime::compaction::Compaction>,
    guard: Option<hermes_runtime::compaction::CompactionGuard>,
}

#[async_trait]
impl Session for ReviewSession {
    fn id(&self) -> &SessionId {
        &self.id
    }

    async fn load(&self) -> Result<Vec<Message>, AdapterError> {
        Ok(self.messages.clone())
    }

    async fn append(&mut self, messages: &[Message]) -> Result<(), AdapterError> {
        self.messages.extend_from_slice(messages);
        Ok(())
    }

    async fn compaction(
        &self,
    ) -> Result<Option<hermes_runtime::compaction::Compaction>, AdapterError> {
        Ok(self.compaction.clone())
    }

    async fn save_compaction(
        &mut self,
        compaction: &hermes_runtime::compaction::Compaction,
    ) -> Result<(), AdapterError> {
        self.compaction = Some(compaction.clone());
        Ok(())
    }

    async fn compaction_guard(
        &self,
    ) -> Result<Option<hermes_runtime::compaction::CompactionGuard>, AdapterError> {
        Ok(self.guard.clone())
    }

    async fn save_compaction_guard(
        &mut self,
        guard: &hermes_runtime::compaction::CompactionGuard,
    ) -> Result<(), AdapterError> {
        self.guard = Some(guard.clone());
        Ok(())
    }

    async fn record_usage(&mut self, usage: &UsageRecord) -> Result<(), AdapterError> {
        self.usage.push(usage.clone());
        Ok(())
    }

    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        Ok(None)
    }

    async fn start_tool(&mut self, _call_id: &str) -> Result<(), AdapterError> {
        Ok(())
    }

    async fn finish_tool(&mut self, result: &Message) -> Result<(), AdapterError> {
        self.messages.push(result.clone());
        Ok(())
    }
}

fn is_steer(content: &str) -> bool {
    content.starts_with(hermes_runtime::STEER_MARKER_OPEN)
}

/// `_digest_history`: the recent `DIGEST_TAIL` messages verbatim (never starting on a tool
/// result) behind one user-role digest of the older turns.
fn digest_history(messages: &[Message]) -> Vec<Message> {
    let mut tail = DIGEST_TAIL;
    while messages.len() > tail && matches!(messages[messages.len() - tail], Message::Tool { .. }) {
        tail += 1;
    }
    if messages.len() <= tail {
        return messages.to_vec();
    }
    let split = messages.len() - tail;
    let mut lines = Vec::new();
    for message in &messages[..split] {
        match message {
            Message::User { content } if !content.trim().is_empty() => {
                lines.push(format!("USER: {}", clip(content, 300)));
            }
            Message::Assistant { content, .. } if !content.trim().is_empty() => {
                lines.push(format!("ASSISTANT: {}", clip(content, 200)));
            }
            Message::AssistantToolCalls { calls, content, .. } => {
                let names: Vec<&str> = calls.iter().map(|call| call.name.as_str()).collect();
                lines.push(format!("ASSISTANT[tools: {}]", names.join(", ")));
                if let Some(content) = content.as_deref().filter(|c| !c.trim().is_empty()) {
                    lines.push(format!("ASSISTANT: {}", clip(content, 200)));
                }
            }
            _ => {}
        }
    }
    let digest = format!(
        "[Earlier conversation digest \u{2014} older turns summarised to bound the review's cold-write cost on the routed aux model. Recent turns follow verbatim below.]\n{}",
        lines.join("\n")
    );
    let mut out = vec![Message::User { content: digest }];
    out.extend_from_slice(&messages[split..]);
    out
}

fn clip(text: &str, limit: usize) -> String {
    text.replace('\n', " ").chars().take(limit).collect()
}

/// Human-facing lines for the successful writes among `messages[start..]`
/// (`summarize_background_review_actions`, notification mode `off|on|verbose`).
fn summarize(messages: &[Message], start: usize, mode: MemoryNotificationMode) -> Vec<String> {
    if mode == MemoryNotificationMode::Off {
        return Vec::new();
    }
    let verbose = mode == MemoryNotificationMode::Verbose;
    let mut calls: Vec<(&str, &str, &Value)> = Vec::new();
    for message in &messages[start.min(messages.len())..] {
        if let Message::AssistantToolCalls { calls: batch, .. } = message {
            calls.extend(
                batch
                    .iter()
                    .map(|call| (call.id.as_str(), call.name.as_str(), &call.arguments)),
            );
        }
    }
    let mut lines: Vec<String> = Vec::new();
    for message in &messages[start.min(messages.len())..] {
        let Message::Tool {
            tool_call_id,
            content,
            ..
        } = message
        else {
            continue;
        };
        let Some((_, tool, arguments)) = calls.iter().find(|(id, ..)| id == tool_call_id) else {
            continue;
        };
        let Ok(data) = serde_json::from_str::<Value>(content) else {
            continue;
        };
        if data.get("success").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        if data.get("staged").and_then(Value::as_bool) == Some(true) {
            // A consolidation proposal must surface here: the fork's own summary is never shown.
            if data.get("proposal_staged").and_then(Value::as_bool) == Some(true)
                && let Some(message) = data.get("message").and_then(Value::as_str)
            {
                lines.push(message.to_owned());
            }
            continue;
        }
        let message = data.get("message").and_then(Value::as_str).unwrap_or("");
        match *tool {
            "memory" => {
                let label = match data
                    .get("target")
                    .and_then(Value::as_str)
                    .or_else(|| arguments.get("target").and_then(Value::as_str))
                {
                    Some("user") => "User profile",
                    _ => "Memory",
                };
                if verbose {
                    lines.extend(verbose_memory_lines(label, arguments));
                } else {
                    lines.push(format!("{label} updated"));
                }
            }
            skill_manage::TOOL => {
                if let Some(results) = data.get("results").and_then(Value::as_array) {
                    if data
                        .get("operations_applied")
                        .is_none_or(|v| v.is_null() || v == &json!(false))
                    {
                        continue;
                    }
                    for result in results {
                        let verb = match result.get("action").and_then(Value::as_str) {
                            Some("create") => "created",
                            Some("patch") => "patched",
                            Some("edit") => "rewritten",
                            Some("write_file") => "written",
                            Some("remove_file") => "removed",
                            Some("delete") => "deleted",
                            _ => continue,
                        };
                        if result.get("success").and_then(Value::as_bool) != Some(true) {
                            continue;
                        }
                        if let Some(name) = result.get("name").and_then(Value::as_str) {
                            let path = result
                                .get("file_path")
                                .and_then(Value::as_str)
                                .map_or_else(String::new, |path| format!(" ({path})"));
                            lines.push(format!("Skill '{name}' {verb}{path}"));
                        }
                    }
                } else if verbose {
                    lines.push(verbose_skill_line(&data, arguments, message));
                } else {
                    let lower = message.to_lowercase();
                    if [
                        "created", "updated", "patched", "deleted", "written", "removed",
                    ]
                    .iter()
                    .any(|word| lower.contains(word))
                    {
                        lines.push(message.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    let mut seen = HashSet::new();
    lines.retain(|line| seen.insert(line.clone()));
    lines
}

fn preview_chars(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    let mut out: String = text.chars().take(limit).collect();
    if count > limit {
        out.push('\u{2026}');
    }
    out
}

fn split_lines_preview(text: &str, limit: usize) -> String {
    let single = text.replace(['\n', '\r'], " ");
    preview_chars(&single, limit)
}

/// `_memory_op_line` / `_verbose_memory_lines`: one preview line per memory operation.
fn verbose_memory_lines(label: &str, arguments: &Value) -> Vec<String> {
    let line_for = |detail: &Value| -> Option<String> {
        let action = detail.get("action").and_then(Value::as_str).unwrap_or("?");
        let (glyph, field, limit) = match action {
            "add" => ("\u{2795}", "content", 120),
            "replace" | "patch" => ("\u{270F}\u{FE0F}", "content", 120),
            "remove" => ("\u{2796}", "old_text", 60),
            _ => return None,
        };
        let text = detail.get(field).and_then(Value::as_str).unwrap_or("");
        if text.is_empty() {
            return None;
        }
        Some(format!("{label} {glyph} {}", preview_chars(text, limit)))
    };
    if let Some(ops) = arguments
        .get("operations")
        .and_then(Value::as_array)
        .filter(|ops| !ops.is_empty())
    {
        return ops
            .iter()
            .filter(|op| op.is_object())
            .filter_map(&line_for)
            .collect();
    }
    vec![line_for(arguments).unwrap_or_else(|| format!("{label} updated"))]
}

/// `_verbose_skill_line`: patch old/new preview or skill message.
fn verbose_skill_line(data: &Value, arguments: &Value, message: &str) -> String {
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("");
    let skill_name = arguments.get("name").and_then(Value::as_str).unwrap_or("");
    let change = data.get("_change").filter(|value| value.is_object());
    let old_string = change
        .and_then(|value| value.get("old"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            arguments
                .get("old_string")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        });
    let new_string = change
        .and_then(|value| value.get("new"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            arguments
                .get("new_string")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        });
    if action == "patch" && (old_string.is_some() || new_string.is_some()) {
        let old = split_lines_preview(old_string.unwrap_or(""), 80);
        let new = split_lines_preview(new_string.unwrap_or(""), 80);
        return format!("\u{1F4DD} Skill '{skill_name}' patched: \"{old}\" \u{2192} \"{new}\"");
    }
    let verb = match action {
        "create" => Some("created"),
        "edit" => Some("rewritten"),
        _ => None,
    };
    if let Some(verb) = verb
        && let Some(description) = change
            .and_then(|value| value.get("description"))
            .and_then(Value::as_str)
    {
        return format!("\u{1F4DD} Skill '{skill_name}' {verb}: {description}");
    }
    if !message.is_empty() {
        format!("\u{1F4DD} {message}")
    } else {
        format!("Skill {action}")
    }
}

/// Counts the cadence advances from the rows a turn added.
#[derive(Default, Debug, PartialEq, Eq)]
struct TurnCounts {
    user_turns: u64,
    iterations: u64,
    used_memory: bool,
    used_skill_manage: bool,
}

fn count_turn(messages: &[Message]) -> TurnCounts {
    let mut counts = TurnCounts::default();
    for message in messages {
        match message {
            Message::User { content } if !is_steer(content) => counts.user_turns += 1,
            Message::AssistantToolCalls { calls, .. } => {
                counts.iterations += 1;
                counts.used_memory |= calls.iter().any(|call| call.name == "memory");
                counts.used_skill_manage |=
                    calls.iter().any(|call| call.name == skill_manage::TOOL);
            }
            _ => {}
        }
    }
    counts
}

/// What one finished turn makes due.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Due {
    pub memory: bool,
    pub skills: bool,
}

/// The review cadence counters: user turns since the last memory review and tool-calling
/// iterations since the last skill review (`_turns_since_memory`, `_iters_since_skill`).
#[derive(Default, Debug)]
struct Cadence {
    turns_since_memory: u64,
    iters_since_skill: u64,
}

impl Cadence {
    fn advance(
        &mut self,
        counts: &TurnCounts,
        config: &ReviewConfig,
        memory_available: bool,
        skills_available: bool,
    ) -> Due {
        let mut due = Due::default();
        let interval = config.memory_nudge_interval;
        if interval > 0 && memory_available {
            self.turns_since_memory += counts.user_turns;
            if self.turns_since_memory >= interval {
                self.turns_since_memory = 0;
                due.memory = true;
            }
        }
        if counts.used_memory {
            self.turns_since_memory = 0;
        }
        self.iters_since_skill += counts.iterations;
        if counts.used_skill_manage {
            self.iters_since_skill = 0;
        }
        let interval = config.skill_nudge_interval;
        if interval > 0 && skills_available && self.iters_since_skill >= interval {
            self.iters_since_skill = 0;
            due.skills = true;
        }
        due
    }
}

/// One review's snapshot.
struct Pending {
    history: Vec<Message>,
    system_prompt: Option<String>,
    due: Due,
    config: ReviewConfig,
    notification_mode: MemoryNotificationMode,
    parent: SessionId,
}

/// Outbound summary delivery sink (gateway chat delivery or tests). Panics are isolated.
pub type ReviewNotifier = Arc<dyn Fn(&str) + Send + Sync>;

/// One-shot review warnings (mirrors upstream's per-agent `_warned_bg_review_*` flags).
#[derive(Default)]
struct ReviewWarnings {
    reasoning_effort: AtomicBool,
    routing_fallback: AtomicBool,
}

impl ReviewWarnings {
    fn claim_reasoning(&self) -> bool {
        !self.reasoning_effort.swap(true, Ordering::Relaxed)
    }

    fn claim_routing(&self) -> bool {
        !self.routing_fallback.swap(true, Ordering::Relaxed)
    }
}

/// Lifecycle events emitted by [`Reviewer`] to an injected [`ReviewHooks`] sink.
///
/// Events are content-free apart from the human-facing action summary lines (`Summary` /
/// `Completed`), which carry the same text the stderr line already shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewLifecycleEvent {
    /// A due review passed the per-session admission gate and will be spawned.
    Scheduled {
        session_id: String,
        memory: bool,
        skills: bool,
    },
    /// A due review was dropped because another review is already running for the session.
    Skipped { session_id: String, reason: String },
    /// The background task started (before building the fork/model route).
    Started {
        session_id: String,
        memory: bool,
        skills: bool,
    },
    /// A due review was queued for machine-idle dispatch (`auxiliary.background_review.defer`).
    Deferred {
        session_id: String,
        memory: bool,
        skills: bool,
    },
    /// The review produced human-facing action lines.
    Summary { session_id: String, text: String },
    /// The review task finished, with or without writes.
    Completed {
        session_id: String,
        actions: Vec<String>,
    },
    /// The review task failed or panicked; the failure never reaches the live turn.
    Failed { session_id: String, message: String },
}

impl ReviewLifecycleEvent {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Scheduled { .. } => "scheduled",
            Self::Skipped { .. } => "skipped",
            Self::Started { .. } => "started",
            Self::Deferred { .. } => "deferred",
            Self::Summary { .. } => "summary",
            Self::Completed { .. } => "completed",
            Self::Failed { .. } => "failed",
        }
    }

    /// Stable JSON shape for hook sinks (monitoring, tests); no prompt or transcript content.
    pub fn to_value(&self) -> Value {
        match self {
            Self::Scheduled {
                session_id,
                memory,
                skills,
            } => json!({
                "event": "scheduled",
                "session_id": session_id,
                "memory": memory,
                "skills": skills,
            }),
            Self::Skipped { session_id, reason } => json!({
                "event": "skipped",
                "session_id": session_id,
                "reason": reason,
            }),
            Self::Started {
                session_id,
                memory,
                skills,
            } => json!({
                "event": "started",
                "session_id": session_id,
                "memory": memory,
                "skills": skills,
            }),
            Self::Deferred {
                session_id,
                memory,
                skills,
            } => json!({
                "event": "deferred",
                "session_id": session_id,
                "memory": memory,
                "skills": skills,
            }),
            Self::Summary { session_id, text } => json!({
                "event": "summary",
                "session_id": session_id,
                "text": text,
            }),
            Self::Completed {
                session_id,
                actions,
            } => json!({
                "event": "completed",
                "session_id": session_id,
                "actions": actions,
                "action_count": actions.len(),
            }),
            Self::Failed {
                session_id,
                message,
            } => json!({
                "event": "failed",
                "session_id": session_id,
                "message": message,
            }),
        }
    }
}

/// Injectable review lifecycle hook sink. A panicking implementation is isolated by
/// [`emit_review_hook`] and can never fail or cancel a review or the live turn.
pub trait ReviewHooks: Send + Sync {
    fn on_event(&self, event: &ReviewLifecycleEvent);
}

impl<F> ReviewHooks for F
where
    F: Fn(&ReviewLifecycleEvent) + Send + Sync,
{
    fn on_event(&self, event: &ReviewLifecycleEvent) {
        self(event);
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoopReviewHooks;

impl ReviewHooks for NoopReviewHooks {
    fn on_event(&self, _event: &ReviewLifecycleEvent) {}
}

fn emit_review_hook(hooks: &Arc<dyn ReviewHooks>, event: &ReviewLifecycleEvent) {
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| hooks.on_event(event)));
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Frees the slot when the review task ends, even by a panic.
struct SlotGuard(Arc<Mutex<bool>>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        *locked(&self.0) = false;
    }
}

/// Idle deferral seam installed on a [`Reviewer`] (`auxiliary.background_review.defer`).
struct IdleDeferral {
    queue: ReviewIdleQueue<Pending>,
    managed_local: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// Spawns the post-turn review of a session (interactive chat or one gateway session).
pub struct Reviewer {
    setup: Arc<ReviewSetup>,
    main: Arc<Mutex<MainRoute>>,
    cadence: Cadence,
    /// Session rows already counted; `None` before the first turn.
    seen: Option<usize>,
    /// A review task is live (`prepare_background_review_run` admits one per session).
    running: Arc<Mutex<bool>>,
    task: Option<tokio::task::JoinHandle<()>>,
    hooks: Arc<dyn ReviewHooks>,
    platform: Option<String>,
    notifier: Option<ReviewNotifier>,
    warnings: Arc<ReviewWarnings>,
    idle_deferral: Option<IdleDeferral>,
}

impl Reviewer {
    pub fn new(setup: ReviewSetup, main: MainRoute) -> Self {
        Self {
            setup: Arc::new(setup),
            main: Arc::new(Mutex::new(main)),
            cadence: Cadence::default(),
            seen: None,
            running: Arc::default(),
            task: None,
            hooks: Arc::new(NoopReviewHooks),
            platform: None,
            notifier: None,
            warnings: Arc::default(),
            idle_deferral: None,
        }
    }

    /// Install the idle deferral seam: when `managed_local()` is true and the profile leaves
    /// `auxiliary.background_review.defer` at `auto`, due automatic reviews queue instead of
    /// spawning until [`Self::poll_deferred`] sees a sustained quiet period + server idle (or
    /// the review ages out).
    #[must_use]
    pub fn with_idle_deferral(
        mut self,
        managed_local: Arc<dyn Fn() -> bool + Send + Sync>,
        clock: QueueClock,
        server_idle: IdleProbe,
    ) -> Self {
        self.idle_deferral = Some(IdleDeferral {
            queue: ReviewIdleQueue::new(clock, server_idle),
            managed_local,
        });
        self
    }

    /// Forward a live turn start to the idle-quiet clock.
    pub fn note_turn_started(&self) {
        if let Some(deferral) = &self.idle_deferral {
            deferral.queue.note_turn_started();
        }
    }

    /// Forward a live turn end to the idle-quiet clock.
    pub fn note_turn_finished(&self) {
        if let Some(deferral) = &self.idle_deferral {
            deferral.queue.note_turn_finished();
        }
    }

    /// Number of automatic reviews waiting on the idle gate.
    pub fn pending_deferred_reviews(&self) -> usize {
        self.idle_deferral
            .as_ref()
            .map_or(0, |deferral| deferral.queue.pending_count())
    }

    /// Dispatch at most one deferred review if the idle gate (or its age-out) allows. Returns
    /// whether a review was spawned. Disabling reviews while queued drops the item.
    pub fn poll_deferred(&mut self) -> bool {
        if *locked(&self.running) {
            return false;
        }
        let Some(item) = self
            .idle_deferral
            .as_ref()
            .and_then(|deferral| deferral.queue.pop_dispatchable())
        else {
            return false;
        };
        if !self.config().enabled {
            return false;
        }
        self.start_review(item.payload);
        true
    }

    /// Attach a lifecycle hook sink; hook panics are isolated.
    pub fn with_hooks(mut self, hooks: Arc<dyn ReviewHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn set_hooks(&mut self, hooks: Arc<dyn ReviewHooks>) {
        self.hooks = hooks;
    }

    /// Scope `display.platforms.<platform>.memory_notifications` and outbound delivery.
    #[must_use]
    pub fn with_platform(mut self, platform: impl Into<String>) -> Self {
        self.platform = Some(platform.into());
        self
    }

    /// Attach an outbound summary sink (gateway chat delivery); panics are isolated.
    #[must_use]
    pub fn with_notifier(mut self, notifier: ReviewNotifier) -> Self {
        self.notifier = Some(notifier);
        self
    }

    /// Attach an outbound summary sink in place.
    pub fn set_notifier(&mut self, notifier: ReviewNotifier) {
        self.notifier = Some(notifier);
    }

    /// The route a review that has no route of its own would use now.
    pub fn main(&self) -> MainRoute {
        locked(&self.main).clone()
    }

    /// Move the main route (`/model` switch, or a gateway turn on a changed profile). A review
    /// already running keeps its route; a queued or later one starts on this.
    pub fn set_main(&self, main: MainRoute) {
        *locked(&self.main) = main;
    }

    /// Change only the model name of the main route (a name-only `/model` switch).
    pub fn set_main_model(&self, model: &str, reasoning: Option<ReasoningConfig>) {
        let mut main = locked(&self.main);
        model.clone_into(&mut main.model);
        main.reasoning = reasoning;
    }

    fn config(&self) -> ReviewConfig {
        profiles::read_config(&self.setup.root)
            .ok()
            .and_then(|source| ReviewConfig::parse_for_profile(&self.setup.root, &source).ok())
            .unwrap_or_default()
    }

    /// Count the turn that just committed in `messages` and start a review when one is due.
    /// `system_prompt` is the session's own, which the review shares; `parent` is the session
    /// the review's usage is recorded on.
    pub fn after_turn(
        &mut self,
        messages: &[Message],
        system_prompt: Option<String>,
        parent: &SessionId,
    ) {
        let config = self.config();
        let start = match self.seen {
            Some(seen) if seen <= messages.len() => seen,
            // History shrank (rewind, compaction rewrite): count nothing already seen.
            Some(_) => messages.len(),
            None => {
                // Hydrate like upstream: prior user turns modulo the interval, then this turn.
                let last_user = messages
                    .iter()
                    .rposition(|m| matches!(m, Message::User { content } if !is_steer(content)))
                    .unwrap_or(0);
                let prior = count_turn(&messages[..last_user]).user_turns;
                if config.memory_nudge_interval > 0 {
                    self.cadence.turns_since_memory = prior % config.memory_nudge_interval;
                }
                last_user
            }
        };
        self.seen = Some(messages.len());
        let counts = count_turn(&messages[start..]);
        let due = self.cadence.advance(
            &counts,
            &config,
            self.setup.memory_available,
            self.setup.skills_available,
        );
        if !config.enabled || (!due.memory && !due.skills) {
            return;
        }
        let (due_memory, due_skills) = (due.memory, due.skills);
        let notification_mode = config.notification_mode_for(self.platform.as_deref());
        let defer_mode = config.defer;
        let defer_max_age = config.defer_max_age_s;
        let job = Pending {
            history: messages.to_vec(),
            system_prompt,
            due,
            config,
            notification_mode,
            parent: parent.clone(),
        };
        let session_id = parent.to_string();
        if let Some(deferral) = &self.idle_deferral {
            let managed_local = (deferral.managed_local)();
            if defer_review(defer_mode, managed_local, false) {
                deferral
                    .queue
                    .enqueue(session_id.clone(), job, defer_max_age);
                emit_review_hook(
                    &self.hooks,
                    &ReviewLifecycleEvent::Deferred {
                        session_id,
                        memory: due_memory,
                        skills: due_skills,
                    },
                );
                return;
            }
        }
        self.start_review(job);
    }

    fn start_review(&mut self, job: Pending) {
        let due_memory = job.due.memory;
        let due_skills = job.due.skills;
        let session_id = job.parent.to_string();
        {
            let mut running = locked(&self.running);
            if *running {
                // Upstream admits one run per session and drops a review that comes due
                // meanwhile; the next due turn tries again.
                emit_review_hook(
                    &self.hooks,
                    &ReviewLifecycleEvent::Skipped {
                        session_id,
                        reason: "review already running".to_owned(),
                    },
                );
                return;
            }
            *running = true;
        }
        emit_review_hook(
            &self.hooks,
            &ReviewLifecycleEvent::Scheduled {
                session_id: session_id.clone(),
                memory: due_memory,
                skills: due_skills,
            },
        );
        let setup = Arc::clone(&self.setup);
        let main = Arc::clone(&self.main);
        let running = Arc::clone(&self.running);
        let hooks = Arc::clone(&self.hooks);
        let notifier = self.notifier.clone();
        let warnings = Arc::clone(&self.warnings);
        self.task = Some(tokio::spawn(async move {
            let _guard = SlotGuard(running);
            let route = locked(&main).clone();
            emit_review_hook(
                &hooks,
                &ReviewLifecycleEvent::Started {
                    session_id: session_id.clone(),
                    memory: due_memory,
                    skills: due_skills,
                },
            );
            let outcome = AssertUnwindSafe(run_review(&setup, &route, job, &warnings))
                .catch_unwind()
                .await;
            match outcome {
                Ok(Ok(lines)) => {
                    if !lines.is_empty() {
                        let summary = format!(
                            "\u{1F4BE} Self-improvement review: {}",
                            lines.join(" \u{b7} ")
                        );
                        eprintln!("  {summary}");
                        if let Some(notifier) = &notifier {
                            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                                notifier(&summary);
                            }));
                        }
                        emit_review_hook(
                            &hooks,
                            &ReviewLifecycleEvent::Summary {
                                session_id: session_id.clone(),
                                text: summary,
                            },
                        );
                    }
                    emit_review_hook(
                        &hooks,
                        &ReviewLifecycleEvent::Completed {
                            session_id,
                            actions: lines,
                        },
                    );
                }
                Ok(Err(error)) => {
                    eprintln!("\u{26A0} background review failed: {error}");
                    emit_review_hook(
                        &hooks,
                        &ReviewLifecycleEvent::Failed {
                            session_id,
                            message: error.to_string(),
                        },
                    );
                }
                Err(_) => {
                    let message = "background review task panicked".to_owned();
                    eprintln!("\u{26A0} background review failed: {message}");
                    emit_review_hook(
                        &hooks,
                        &ReviewLifecycleEvent::Failed {
                            session_id,
                            message,
                        },
                    );
                }
            }
        }));
    }

    /// Wait (bounded) for a review still in flight so a closing session does not
    /// lose it.
    pub async fn finish(&mut self) {
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(FINISH_WAIT, task).await;
        }
    }
}

/// Run one review fork over its snapshot and return the summary lines of its writes. The fork's
/// model calls are recorded on the parent session, also when the review fails part-way.
async fn run_review(
    setup: &ReviewSetup,
    main: &MainRoute,
    job: Pending,
    warnings: &ReviewWarnings,
) -> anyhow::Result<Vec<String>> {
    let Pending {
        history,
        system_prompt,
        due,
        config,
        notification_mode,
        parent,
    } = job;
    let settings = review_task_settings(&setup.root);
    let tools = ReviewTools::new(setup, due.memory, config.extra_tools.clone());
    let definitions = tools.definitions();
    let (mut model, routed) = build_model(
        setup,
        main,
        &config,
        &settings,
        definitions,
        system_prompt,
        Some(parent.as_str()),
        warnings,
    )?;
    let budget = review_input_token_budget(
        config.max_input_tokens,
        review_context_window(setup, main, &config, routed),
    );
    let mut session = ReviewSession {
        id: "background_review".parse()?,
        messages: if routed {
            digest_history(&history)
        } else {
            history
        },
        usage: Vec::new(),
        compaction: None,
        guard: None,
    };
    // Detached in-memory compaction bounds oversized snapshots without touching parent state
    // (upstream `_detach_fork_compression` + deferred compression gates). Archive writes are
    // disabled for the fork.
    let review_compaction = review_compaction_policy(&setup.root);
    // `summarize` reads rows past the replayed history, so count from where the prompt lands.
    let replayed = session.messages.len();
    let (sender, mut receiver) = mpsc::channel(32);
    let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
    let prompt = [
        prompt_for(due.memory, due.skills),
        format!(
            "\n\nYou can only call {}management tools. Other tools will be denied at runtime \u{2014} do not attempt them.{}",
            if tools.memory.is_some() || tools.memory_manager.is_some() {
                "memory and skill "
            } else {
                "skill "
            },
            extra_tools_prompt(&config.extra_tools)
        ),
    ]
    .concat();
    let policy = hermes_runtime::reliability::ReliabilityPolicy::legacy().with_reasoning_redactor(
        hermes_tools::redact::reasoning_redactor_for_profile(&setup.root),
    );
    let result = run_turn_with_policy(
        &mut session,
        &mut model,
        &tools,
        TurnInput::New(prompt),
        sender,
        CancellationToken::new(),
        TurnLimits {
            max_model_calls: MAX_MODEL_CALLS,
            timeout: review_timeout(&setup.root),
            compaction: review_compaction,
            max_input_tokens: budget,
        },
        policy,
    )
    .await;
    let _ = drain.await;
    record_usage(setup, &parent, &session.usage).await;
    match result {
        Ok(_) | Err(TurnError::InputBudget) => {
            Ok(summarize(&session.messages, replayed, notification_mode))
        }
        Err(error) => Err(error.into()),
    }
}

/// Suffix added to the review prompt when `auxiliary.background_review.extra_tools` admits
/// configured parent tools (upstream `prompt_extra`).
fn extra_tools_prompt(extra_tools: &[String]) -> String {
    if extra_tools.is_empty() {
        String::new()
    } else {
        format!(
            " Exception \u{2014} these configured tools are also allowed: {}.",
            extra_tools.join(", ")
        )
    }
}

/// Upstream `_context_derived_review_input_budget` / `_review_input_token_budget`: an explicit
/// positive `max_input_tokens` wins; `<= 0` disables the aggregate cap; unset/malformed derives
/// 75% of the review model's context window capped at 600k, falling back to 120k when unknown.
pub fn review_input_token_budget(
    explicit: Option<i64>,
    context_window: Option<u64>,
) -> Option<u64> {
    if let Some(value) = explicit {
        return (value > 0).then_some(value as u64);
    }
    let derived = context_window
        .filter(|window| *window > 0)
        .map(|window| ((window as f64) * 0.75).floor() as u64)
        .unwrap_or(120_000);
    Some(derived.clamp(1, 600_000))
}

fn review_context_window(
    setup: &ReviewSetup,
    main: &MainRoute,
    config: &ReviewConfig,
    routed: bool,
) -> Option<u64> {
    let model_config = profiles::read_config(&setup.root).ok().and_then(|source| {
        hermes_config::model::ModelConfig::parse_for_profile(&setup.root, &source).ok()
    });
    let (model, provider, base_url, configured) = if routed {
        let route = config.route.as_ref()?;
        let model = route.model.clone().unwrap_or_else(|| main.model.clone());
        let provider = route.provider.clone().unwrap_or_default();
        let base_url = route
            .base_url
            .clone()
            .or_else(|| (model == main.model).then(|| main.base_url.clone()))
            .unwrap_or_default();
        let configured = (model == main.model)
            .then(|| {
                model_config
                    .as_ref()
                    .and_then(|config| config.context_length)
            })
            .flatten();
        (model, provider, base_url, configured)
    } else {
        (
            main.model.clone(),
            main.provider.clone().unwrap_or_default(),
            main.base_url.clone(),
            model_config
                .as_ref()
                .and_then(|config| config.context_length),
        )
    };
    if let Some(configured) = configured.filter(|value| *value > 0) {
        return Some(configured);
    }
    let known = hermes_providers::context_lengths::lookup_default_context_length(&model).is_some()
        || hermes_providers::context_lengths::endpoint_scoped_context_length(&model, &base_url)
            .is_some()
        || (provider.eq_ignore_ascii_case("openai-codex")
            && hermes_providers::context_lengths::codex_oauth_context_length(&model, None)
                .is_some());
    known.then(|| {
        hermes_providers::context_lengths::get_model_context_length(
            &model, &provider, &base_url, None,
        )
    })
}

/// `_record_review_usage_to_parent`: the fork's calls go to the parent session's per-route usage
/// breakdown under `background_review`, never its transcript or counters. Best effort.
async fn record_usage(setup: &ReviewSetup, parent: &SessionId, usage: &[UsageRecord]) {
    if usage.is_empty() {
        return;
    }
    for record in usage {
        let _ = hermes_sqlite::record_auxiliary_usage(
            setup.root.clone(),
            parent.clone(),
            TASK.to_owned(),
            record.clone(),
        )
        .await;
    }
}

/// The detached review fork's compaction policy from the selected profile (`compression.*`),
/// with archive writes disabled. A malformed config keeps the fork uncompacted.
fn review_compaction_policy(
    root: &std::path::Path,
) -> Option<hermes_runtime::compaction::CompactionPolicy> {
    let raw = hermes_config::profile_config::read_config(root).ok()?;
    let config = hermes_config::model::ModelConfig::parse_for_profile(root, &raw).ok()?;
    let mut policy = crate::compaction::policy(&config);
    policy.archive_root = None;
    // Detached review fork: no persistable transcript boundary (`_persist_disabled` fork exemption).
    policy.checkpoint_required = false;
    Some(policy)
}

fn review_task_settings(root: &std::path::Path) -> AuxiliaryTaskSettings {
    hermes_config::profile_config::read_config(root)
        .ok()
        .and_then(|raw| task_settings_for_profile(root, &raw, "background_review").ok())
        .unwrap_or_default()
}

fn review_timeout(root: &std::path::Path) -> Duration {
    let settings = review_task_settings(root);
    Duration::from_secs_f64(
        settings
            .timeout_seconds
            .map(|seconds| seconds.max(0.001))
            .unwrap_or(REVIEW_TIMEOUT.as_secs_f64()),
    )
}

fn review_model_reasoning(
    settings: &AuxiliaryTaskSettings,
    main_reasoning: &Option<ReasoningConfig>,
    routed: bool,
    warnings: &ReviewWarnings,
) -> Option<ReasoningConfig> {
    let raw = settings
        .reasoning_effort_raw
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    if routed {
        if !raw.is_empty() && settings.reasoning_effort.is_none() && warnings.claim_reasoning() {
            eprintln!(
                "\u{26A0} auxiliary.background_review.reasoning_effort '{raw}' is not a valid level \u{2014} using the routed provider's default"
            );
        }
        return settings.reasoning_effort.clone();
    }
    if !raw.is_empty() && warnings.claim_reasoning() {
        eprintln!(
            "\u{26A0} auxiliary.background_review.reasoning_effort='{raw}' has no effect on the main-model review path; set auxiliary.background_review.provider and model to route the review and apply it"
        );
    }
    main_reasoning.clone()
}

fn configure_review_model(
    mut model: ChatModel,
    settings: &AuxiliaryTaskSettings,
    main_reasoning: &Option<ReasoningConfig>,
    routed: bool,
    warnings: &ReviewWarnings,
) -> ChatModel {
    if let Some(extra_body) = &settings.extra_body
        && extra_body
            .as_object()
            .is_none_or(|object| !object.is_empty())
    {
        model = model.with_extra_body(Some(extra_body.clone()));
    }
    model.set_reasoning(review_model_reasoning(
        settings,
        main_reasoning,
        routed,
        warnings,
    ));
    model.set_max_output_tokens(settings.max_tokens);
    model
}

/// The review fork's model: its own route when `auxiliary.background_review` resolves, else a
/// client on the main route (never streaming). Task `extra_body` and `max_tokens` apply on
/// either route; a routed fork applies task `reasoning_effort` while the same-model path keeps
/// the parent's reasoning config for prompt-cache parity (with a one-time warning when set).
/// The task timeout bounds the review turn.
#[allow(clippy::too_many_arguments)]
fn build_model(
    setup: &ReviewSetup,
    main: &MainRoute,
    config: &ReviewConfig,
    settings: &AuxiliaryTaskSettings,
    definitions: Vec<Value>,
    system_prompt: Option<String>,
    session_id: Option<&str>,
    warnings: &ReviewWarnings,
) -> anyhow::Result<(ChatModel, bool)> {
    if let Some(route) = &config.route {
        match auxiliary::resolve_for_native_with_headers(
            &setup.root,
            session_id,
            route,
            &main.model,
            &setup.custom_providers,
            definitions.clone(),
            system_prompt.clone(),
            &main.native,
            &main.default_headers,
        ) {
            Some((model, _label)) => {
                return Ok((
                    configure_review_model(model, settings, &main.reasoning, true, warnings),
                    true,
                ));
            }
            None => {
                if warnings.claim_routing() {
                    eprintln!(
                        "\u{26A0} auxiliary.background_review.provider='{}' (model '{}') could not be routed; falling back to the main model",
                        route.provider.as_deref().unwrap_or(""),
                        route.model.as_deref().unwrap_or("")
                    );
                }
            }
        }
    }
    let built = providers::build(providers::Build {
        base_url: &main.base_url,
        model: main.model.clone(),
        mode: main.mode,
        stream: false,
        definitions,
        session_system_prompt: system_prompt.clone(),
        system_prompt,
        static_system_prefix: None,
        provider: main.provider.as_deref(),
        session_source: Some("subagent"),
        custom_providers: Some(&setup.custom_providers),
        cache_ttl: main.cache_ttl,
        route_ttl_ceilings: &main.route_ttl_ceilings,
        reasoning: main.reasoning.clone(),
    })?
    .with_native_options(&main.native)
    .with_default_headers(&main.default_headers)?
    .with_session_scope(main.session_scope.as_deref());
    let built = match &main.custom {
        Some(route) => providers::finish(built, route)?,
        None => built,
    };
    Ok((
        configure_review_model(built, settings, &main.reasoning, false, warnings),
        false,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Message {
        Message::User {
            content: text.to_owned(),
        }
    }

    fn calls(name: &str, id: &str) -> Message {
        Message::AssistantToolCalls {
            calls: vec![ToolCall {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments: json!({}),
            }],
            content: None,
            reasoning: Vec::new(),
        }
    }

    fn config(memory: u64, skills: u64) -> ReviewConfig {
        ReviewConfig {
            memory_nudge_interval: memory,
            skill_nudge_interval: skills,
            ..ReviewConfig::default()
        }
    }

    #[test]
    fn memory_review_fires_every_interval_user_turns() {
        let mut cadence = Cadence::default();
        let turn = TurnCounts {
            user_turns: 1,
            ..TurnCounts::default()
        };
        let config = config(3, 0);
        let fired: Vec<bool> = (0..6)
            .map(|_| cadence.advance(&turn, &config, true, true).memory)
            .collect();
        assert_eq!(fired, [false, false, true, false, false, true]);
    }

    #[test]
    fn skill_review_counts_tool_iterations_and_resets_on_skill_manage() {
        let mut cadence = Cadence::default();
        let config = config(0, 4);
        let busy = TurnCounts {
            iterations: 3,
            ..TurnCounts::default()
        };
        assert!(!cadence.advance(&busy, &config, true, true).skills);
        assert!(cadence.advance(&busy, &config, true, true).skills);
        let wrote = TurnCounts {
            iterations: 3,
            used_skill_manage: true,
            ..TurnCounts::default()
        };
        assert!(!cadence.advance(&wrote, &config, true, true).skills);
        assert_eq!(cadence.iters_since_skill, 0);
    }

    #[test]
    fn nothing_is_due_without_the_tool_or_with_a_zero_interval() {
        let mut cadence = Cadence::default();
        let busy = TurnCounts {
            user_turns: 9,
            iterations: 9,
            ..TurnCounts::default()
        };
        assert_eq!(
            cadence.advance(&busy, &config(1, 1), false, false),
            Due::default()
        );
        assert_eq!(
            Cadence::default().advance(&busy, &config(0, 0), true, true),
            Due::default()
        );
    }

    #[test]
    fn a_memory_tool_call_restarts_the_memory_counter() {
        let mut cadence = Cadence::default();
        let counts = TurnCounts {
            user_turns: 1,
            used_memory: true,
            ..TurnCounts::default()
        };
        cadence.advance(&counts, &config(5, 0), true, true);
        assert_eq!(cadence.turns_since_memory, 0);
    }

    #[test]
    fn turn_counts_skip_steer_rows() {
        let steer = hermes_runtime::steer_message("go left");
        let rows = [
            user("hi"),
            calls("skill_manage", "1"),
            calls("memory", "2"),
            user(&steer),
        ];
        assert_eq!(
            count_turn(&rows),
            TurnCounts {
                user_turns: 1,
                iterations: 2,
                used_memory: true,
                used_skill_manage: true,
            }
        );
    }

    #[test]
    fn digest_keeps_the_tail_and_never_starts_on_a_tool_result() {
        let mut rows = Vec::new();
        for index in 0..30 {
            rows.push(user(&format!("question {index}")));
        }
        let digest = digest_history(&rows);
        assert_eq!(digest.len(), 1 + DIGEST_TAIL);
        assert!(
            matches!(&digest[0], Message::User { content } if content.contains("USER: question 0"))
        );
        assert_eq!(digest[1], rows[30 - DIGEST_TAIL]);

        let mut rows = vec![user("old")];
        rows.push(calls("memory", "a"));
        rows.push(Message::Tool {
            tool_call_id: "a".to_owned(),
            content: "{}".to_owned(),
            effect_disposition: None,
        });
        rows.extend((0..DIGEST_TAIL - 1).map(|i| user(&format!("later {i}"))));
        let digest = digest_history(&rows);
        assert!(!matches!(digest.get(1), Some(Message::Tool { .. })));
    }

    #[test]
    fn summary_lists_applied_writes_and_staged_proposals() {
        let rows = [
            calls("memory", "m1"),
            Message::Tool {
                tool_call_id: "m1".to_owned(),
                content: json!({"success": true, "target": "user", "message": "Entry added."})
                    .to_string(),
                effect_disposition: None,
            },
            calls("skill_manage", "s1"),
            Message::Tool {
                tool_call_id: "s1".to_owned(),
                content: json!({"success": true, "message": "Skill 'x' created."}).to_string(),
                effect_disposition: None,
            },
            calls("memory", "m2"),
            Message::Tool {
                tool_call_id: "m2".to_owned(),
                content: json!({"success": true, "staged": true, "proposal_staged": true, "message": "staged for approval"})
                    .to_string(),
                effect_disposition: None,
            },
        ];
        assert_eq!(
            summarize(&rows, 0, MemoryNotificationMode::On),
            [
                "User profile updated",
                "Skill 'x' created.",
                "staged for approval"
            ]
        );
        assert!(summarize(&rows, rows.len(), MemoryNotificationMode::On).is_empty());
    }

    #[test]
    fn prompts_follow_the_trigger() {
        assert!(
            prompt_for(true, false)
                .starts_with("Review the conversation above and consider saving to memory")
        );
        assert!(prompt_for(false, true).contains("update the skill library"));
        assert!(
            prompt_for(true, true)
                .starts_with("Review the conversation above and update two things")
        );
        assert!(prompt_for(false, false).contains("update the skill library"));
    }

    fn test_reviewer(hooks: Arc<dyn ReviewHooks>) -> (Reviewer, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("config.yaml"),
            "memory:\n  nudge_interval: 1\nskills:\n  creation_nudge_interval: 0\n",
        )
        .unwrap();
        let setup = ReviewSetup {
            root: root.path().to_path_buf(),
            custom_providers: Default::default(),
            memory_available: true,
            skills_available: false,
            files: None,
            memory_manager: None,
        };
        let main = MainRoute {
            base_url: "not-a-valid-url".into(),
            model: "test-model".into(),
            mode: ApiMode::ChatCompletions,
            provider: None,
            cache_ttl: CacheTtl::FiveMinutes,
            route_ttl_ceilings: CacheTtlCeilings::default(),
            reasoning: None,
            custom: None,
            default_headers: Vec::new(),
            session_scope: None,
            native: Default::default(),
        };
        (Reviewer::new(setup, main).with_hooks(hooks), root)
    }

    #[test]
    fn due_review_emits_skipped_when_another_run_is_live() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let hooks: Arc<dyn ReviewHooks> = Arc::new(move |event: &ReviewLifecycleEvent| {
            seen_clone.lock().unwrap().push(event.clone());
        });
        let (mut reviewer, _root) = test_reviewer(hooks);
        *locked(&reviewer.running) = true;
        let parent: SessionId = "s1".parse().unwrap();
        reviewer.after_turn(&[user("hi")], None, &parent);
        let events = seen.lock().unwrap();
        assert_eq!(
            &*events,
            &[ReviewLifecycleEvent::Skipped {
                session_id: "s1".into(),
                reason: "review already running".into(),
            }]
        );
        assert_eq!(events[0].kind(), "skipped");
        assert_eq!(events[0].to_value()["reason"], "review already running");
    }

    #[test]
    fn panicking_hook_is_isolated() {
        let panicking: Arc<dyn ReviewHooks> = Arc::new(|_event: &ReviewLifecycleEvent| {
            panic!("hook exploded");
        });
        emit_review_hook(
            &panicking,
            &ReviewLifecycleEvent::Failed {
                session_id: "s1".into(),
                message: "boom".into(),
            },
        );
        let seen = Arc::new(Mutex::new(0usize));
        let seen_clone = Arc::clone(&seen);
        let counting: Arc<dyn ReviewHooks> = Arc::new(move |_event: &ReviewLifecycleEvent| {
            *seen_clone.lock().unwrap() += 1;
        });
        emit_review_hook(
            &counting,
            &ReviewLifecycleEvent::Started {
                session_id: "s1".into(),
                memory: true,
                skills: false,
            },
        );
        assert_eq!(*seen.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn failed_review_emits_scheduled_started_and_failed_without_raising() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let hooks: Arc<dyn ReviewHooks> = Arc::new(move |event: &ReviewLifecycleEvent| {
            seen_clone.lock().unwrap().push(event.clone());
        });
        let (mut reviewer, _root) = test_reviewer(hooks);
        let parent: SessionId = "s1".parse().unwrap();
        reviewer.after_turn(&[user("hi")], None, &parent);
        reviewer.finish().await;
        let events = seen.lock().unwrap().clone();
        let kinds: Vec<&str> = events.iter().map(ReviewLifecycleEvent::kind).collect();
        assert_eq!(kinds.first(), Some(&"scheduled"), "{kinds:?}");
        assert_eq!(kinds.get(1), Some(&"started"), "{kinds:?}");
        assert_eq!(kinds.last(), Some(&"failed"), "{kinds:?}");
        assert_eq!(events[0].to_value()["memory"], true);
        assert_eq!(events[0].to_value()["skills"], false);
        assert!(matches!(
            &events[1],
            ReviewLifecycleEvent::Started {
                memory: true,
                skills: false,
                ..
            }
        ));
        assert!(matches!(&events[2], ReviewLifecycleEvent::Failed { .. }));
        assert!(!*locked(&reviewer.running));
    }

    #[tokio::test]
    async fn review_memory_writes_mirror_to_the_external_provider_and_route_provider_tools() {
        struct Fake {
            seen: Arc<Mutex<Vec<(String, String, String)>>>,
            calls: Arc<Mutex<Vec<String>>>,
        }
        impl hermes_tools::memory_provider::MemoryProvider for Fake {
            fn name(&self) -> &str {
                "fake"
            }
            fn is_available(&self) -> bool {
                true
            }
            fn get_tool_schemas(&self) -> Result<Vec<Value>, String> {
                Ok(vec![json!({
                    "name": "fake_recall",
                    "description": "Recall",
                    "parameters": {"type": "object", "properties": {}}
                })])
            }
            fn on_memory_write(
                &mut self,
                action: &str,
                target: &str,
                content: &str,
                _metadata: &Value,
            ) {
                self.seen.lock().unwrap().push((
                    action.to_owned(),
                    target.to_owned(),
                    content.to_owned(),
                ));
            }
            fn handle_tool_call(
                &mut self,
                tool_name: &str,
                _args: &Value,
                _context: &hermes_tools::memory_provider::ProviderToolContext,
            ) -> String {
                self.calls.lock().unwrap().push(tool_name.to_owned());
                json!({"ok": true}).to_string()
            }
        }
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("config.yaml"),
            "memory:\n  nudge_interval: 1\n  memory_enabled: true\n",
        )
        .unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut manager = MemoryManager::new();
        manager
            .add_provider(Box::new(Fake {
                seen: Arc::clone(&seen),
                calls: Arc::clone(&calls),
            }))
            .unwrap();
        let manager = Arc::new(Mutex::new(manager));
        let setup = ReviewSetup {
            root: root.path().to_path_buf(),
            custom_providers: Default::default(),
            memory_available: true,
            skills_available: false,
            files: None,
            memory_manager: Some(Arc::clone(&manager)),
        };
        let tools = ReviewTools::new(&setup, true, Vec::new());
        let definitions = tools.definitions();
        assert!(json!(definitions).to_string().contains("fake_recall"));
        assert!(tools.allowed("fake_recall"));
        assert!(tools.allowed("memory"));

        let memory_call = ToolCall {
            id: "m1".to_owned(),
            name: "memory".to_owned(),
            arguments: json!({
                "target": "memory",
                "operations": [{"action": "add", "content": "review fact"}]
            }),
        };
        let reply = tools.invoke(&memory_call, &[]).await.unwrap();
        let parsed: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(parsed["success"], json!(true));
        assert_eq!(
            &*seen.lock().unwrap(),
            &[(
                "add".to_owned(),
                "memory".to_owned(),
                "review fact".to_owned()
            )]
        );

        let provider_call = ToolCall {
            id: "p1".to_owned(),
            name: "fake_recall".to_owned(),
            arguments: json!({}),
        };
        assert!(matches!(
            tools.prepare(&provider_call).unwrap(),
            ToolPreparation::Ready(ToolEffect::External)
        ));
        let reply = tools.invoke(&provider_call, &[]).await.unwrap();
        assert!(reply.contains("\"ok\":true"));
        assert_eq!(&*calls.lock().unwrap(), &["fake_recall".to_owned()]);
    }

    #[tokio::test]
    async fn review_compaction_passes_provider_context_best_effort() {
        struct CheckpointProvider {
            fail: bool,
            inputs: Arc<Mutex<Vec<Vec<Value>>>>,
        }
        impl hermes_tools::memory_provider::MemoryProvider for CheckpointProvider {
            fn name(&self) -> &str {
                "durable"
            }
            fn is_available(&self) -> bool {
                true
            }
            fn pre_compress_checkpoint_api_version(&self) -> u32 {
                hermes_tools::memory_provider::PRE_COMPRESS_CHECKPOINT_API_VERSION
            }
            fn on_pre_compress_checked(
                &mut self,
                messages: &[Value],
                _require_checkpoint: bool,
            ) -> Result<String, String> {
                self.inputs.lock().unwrap().push(messages.to_vec());
                if self.fail {
                    Err("durable store unreachable".to_owned())
                } else {
                    Ok("review provider context".to_owned())
                }
            }
        }
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("config.yaml"),
            "model: {context_length: 4000}\ncompression: {checkpoint_required: true}\nmemory:\n  nudge_interval: 1\n  memory_enabled: true\n",
        )
        .unwrap();
        // Detached review forks never arm the required checkpoint gate.
        assert!(
            !review_compaction_policy(root.path())
                .expect("policy")
                .checkpoint_required
        );
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let mut manager = MemoryManager::new();
        manager
            .add_provider(Box::new(CheckpointProvider {
                fail: false,
                inputs: Arc::clone(&inputs),
            }))
            .unwrap();
        let manager = Arc::new(Mutex::new(manager));
        let mut setup = ReviewSetup {
            root: root.path().to_path_buf(),
            custom_providers: Default::default(),
            memory_available: true,
            skills_available: false,
            files: None,
            memory_manager: Some(manager),
        };
        let tools = ReviewTools::new(&setup, true, Vec::new());
        assert!(tools.supports_memory_pre_compress_checkpoint());
        let raw = vec![json!({"role": "user", "content": "raw transcript"})];
        let evidence = vec![json!({"role": "user", "content": "direct evidence"})];
        let context = tools.memory_pre_compress(&raw, &evidence, false).unwrap();
        assert!(context.contains("review provider context"), "{context}");
        assert_eq!(
            inputs.lock().unwrap().as_slice(),
            std::slice::from_ref(&evidence)
        );

        // Best-effort fallback: a failing provider yields no context, not an error.
        let mut failing = MemoryManager::new();
        failing
            .add_provider(Box::new(CheckpointProvider {
                fail: true,
                inputs: Arc::new(Mutex::new(Vec::new())),
            }))
            .unwrap();
        setup.memory_manager = Some(Arc::new(Mutex::new(failing)));
        let failing_tools = ReviewTools::new(&setup, true, Vec::new());
        assert_eq!(
            failing_tools
                .memory_pre_compress(&raw, &evidence, false)
                .unwrap(),
            ""
        );

        // Skills-only reviews carry no memory provider context.
        setup.memory_manager = None;
        let skill_tools = ReviewTools::new(&setup, false, Vec::new());
        assert!(!skill_tools.supports_memory_pre_compress_checkpoint());
        assert_eq!(
            skill_tools
                .memory_pre_compress(&raw, &evidence, false)
                .unwrap(),
            ""
        );
        assert!(
            skill_tools
                .memory_pre_compress(&raw, &evidence, true)
                .is_err()
        );
    }

    #[test]
    fn review_input_budget_resolution_matches_upstream() {
        assert_eq!(
            review_input_token_budget(Some(1_000_000), None),
            Some(1_000_000)
        );
        assert_eq!(review_input_token_budget(Some(0), None), None);
        assert_eq!(review_input_token_budget(Some(-5), None), None);
        assert_eq!(review_input_token_budget(None, Some(65_536)), Some(49_152));
        assert_eq!(
            review_input_token_budget(None, Some(2_000_000)),
            Some(600_000)
        );
        assert_eq!(review_input_token_budget(None, None), Some(120_000));
    }

    #[test]
    fn routed_reasoning_effort_applies_and_same_model_warns_once() {
        let routed = hermes_config::auxiliary_config::parse_task_settings(
            "auxiliary:\n  background_review:\n    reasoning_effort: xhigh\n",
            "background_review",
        )
        .unwrap();
        let warnings = ReviewWarnings::default();
        assert_eq!(
            review_model_reasoning(
                &routed,
                &Some(ReasoningConfig::Effort("high".into())),
                true,
                &warnings
            ),
            Some(ReasoningConfig::Effort("xhigh".into()))
        );
        let unset =
            hermes_config::auxiliary_config::parse_task_settings("", "background_review").unwrap();
        assert_eq!(
            review_model_reasoning(
                &unset,
                &Some(ReasoningConfig::Effort("high".into())),
                true,
                &warnings
            ),
            None
        );
        // Same-model path keeps the parent's reasoning and warns only once.
        let warnings = ReviewWarnings::default();
        let main = Some(ReasoningConfig::Effort("high".into()));
        assert!(warnings.claim_reasoning());
        assert!(!warnings.claim_reasoning());
        assert_eq!(
            review_model_reasoning(&routed, &main, false, &warnings),
            main
        );
        // Invalid routed level falls back to provider default.
        let invalid = hermes_config::auxiliary_config::parse_task_settings(
            "auxiliary:\n  background_review:\n    reasoning_effort: ludicrous\n",
            "background_review",
        )
        .unwrap();
        assert_eq!(invalid.reasoning_effort, None);
        assert_eq!(invalid.reasoning_effort_raw.as_deref(), Some("ludicrous"));
        assert_eq!(
            review_model_reasoning(&invalid, &main, true, &ReviewWarnings::default()),
            None
        );
    }

    #[test]
    fn extra_tools_are_admitted_prompted_and_named_in_denials() {
        let root = tempfile::tempdir().unwrap();
        let setup = ReviewSetup {
            root: root.path().to_path_buf(),
            custom_providers: Default::default(),
            memory_available: false,
            skills_available: false,
            files: None,
            memory_manager: None,
        };
        let tools = ReviewTools::new(&setup, false, vec!["propose_shared_memory".to_owned()]);
        assert!(tools.allowed("propose_shared_memory"));
        assert!(!tools.allowed("terminal"));
        let denied = tools.deny_message("terminal");
        assert!(
            denied.contains("Configured extra tools also allowed: propose_shared_memory"),
            "{denied}"
        );
        let prompt = extra_tools_prompt(&["propose_shared_memory".to_owned()]);
        assert!(prompt.contains("propose_shared_memory"), "{prompt}");
        assert!(extra_tools_prompt(&[]).is_empty());
        let call = ToolCall {
            id: "x1".to_owned(),
            name: "propose_shared_memory".to_owned(),
            arguments: json!({}),
        };
        assert!(matches!(
            tools.prepare(&call).unwrap(),
            ToolPreparation::Ready(ToolEffect::External)
        ));
    }

    #[test]
    fn summarize_honors_off_and_verbose_notification_modes() {
        let rows = [
            Message::AssistantToolCalls {
                calls: vec![
                    ToolCall {
                        id: "m1".to_owned(),
                        name: "memory".to_owned(),
                        arguments: json!({"action": "add", "target": "memory", "content": "User prefers terse replies"}),
                    },
                    ToolCall {
                        id: "s1".to_owned(),
                        name: "skill_manage".to_owned(),
                        arguments: json!({"action": "patch", "name": "demo", "old_string": "a", "new_string": "b"}),
                    },
                ],
                content: None,
                reasoning: Vec::new(),
            },
            Message::Tool {
                tool_call_id: "m1".to_owned(),
                content: json!({"success": true, "target": "memory", "message": "Entry added."}).to_string(),
                effect_disposition: None,
            },
            Message::Tool {
                tool_call_id: "s1".to_owned(),
                content: json!({"success": true, "message": "Patched SKILL.md in skill 'demo' (1 replacement).", "_change": {"old": "a", "new": "b"}}).to_string(),
                effect_disposition: None,
            },
        ];
        assert!(summarize(&rows, 0, MemoryNotificationMode::Off).is_empty());
        assert_eq!(
            summarize(&rows, 0, MemoryNotificationMode::On),
            [
                "Memory updated",
                "Patched SKILL.md in skill 'demo' (1 replacement)."
            ]
        );
        let verbose = summarize(&rows, 0, MemoryNotificationMode::Verbose);
        assert_eq!(verbose[0], "Memory \u{2795} User prefers terse replies");
        assert_eq!(
            verbose[1],
            "\u{1F4DD} Skill 'demo' patched: \"a\" \u{2192} \"b\""
        );
    }

    #[tokio::test]
    async fn read_file_marks_profile_skill_for_patch_and_partial_reads_do_not() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path().join("profile");
        let skills = profile.join("skills/demo");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(
            profile.join("config.yaml"),
            "memory:\n  nudge_interval: 0\nskills:\n  creation_nudge_interval: 1\n",
        )
        .unwrap();
        std::fs::write(
            skills.join("SKILL.md"),
            "---\nname: demo\ndescription: Use when demoing. Shows things.\n---\n# Demo\nDo the thing.\n",
        )
        .unwrap();
        std::fs::write(profile.join(".env"), "PROFILE_SECRET=do-not-read\n").unwrap();
        let work = temporary.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let setup = |profile: &PathBuf, work: &PathBuf| ReviewSetup {
            root: profile.clone(),
            custom_providers: Default::default(),
            memory_available: false,
            skills_available: true,
            files: Some((work.clone(), vec![hermes_tools::read_file::definition()])),
            memory_manager: None,
        };
        let tools = ReviewTools::new(&setup(&profile, &work), false, Vec::new());
        let read = ToolCall {
            id: "r1".to_owned(),
            name: "read_file".to_owned(),
            arguments: json!({"path": "skills/demo/SKILL.md"}),
        };
        let reply = tools.invoke(&read, &[]).await.unwrap();
        assert!(reply.contains("Do the thing."), "{reply}");
        let patch = ToolCall {
            id: "p1".to_owned(),
            name: "skill_manage".to_owned(),
            arguments: json!({"operations": [{"action": "patch", "name": "demo", "old_string": "Do the thing.", "new_string": "Do the new thing."}]}),
        };
        let result: Value =
            serde_json::from_str(&tools.invoke(&patch, &[]).await.unwrap()).unwrap();
        assert_eq!(result["success"], json!(true), "{result}");
        assert!(
            std::fs::read_to_string(skills.join("SKILL.md"))
                .unwrap()
                .contains("Do the new thing.")
        );

        // A partial read (offset=2) does not satisfy the guard.
        std::fs::write(
            skills.join("SKILL.md"),
            "---\nname: demo\ndescription: Use when demoing. Shows things.\n---\n# Demo\nDo the thing.\n",
        )
        .unwrap();
        let tools = ReviewTools::new(&setup(&profile, &work), false, Vec::new());
        let partial = ToolCall {
            id: "r2".to_owned(),
            name: "read_file".to_owned(),
            arguments: json!({"path": "skills/demo/SKILL.md", "offset": 2}),
        };
        let _ = tools.invoke(&partial, &[]).await.unwrap();
        let refused: Value =
            serde_json::from_str(&tools.invoke(&patch, &[]).await.unwrap()).unwrap();
        assert_eq!(refused["success"], json!(false), "{refused}");
        assert_eq!(refused["_read_before_write_required"], json!(true));

        // Non-skill profile files stay outside both the workspace and skill roots.
        let secret = ToolCall {
            id: "r3".to_owned(),
            name: "read_file".to_owned(),
            arguments: json!({"path": profile.join(".env").display().to_string()}),
        };
        let reply = tools.invoke(&secret, &[]).await.unwrap();
        assert!(!reply.contains("do-not-read"), "{reply}");
        assert!(reply.contains("error"), "{reply}");
    }

    #[tokio::test]
    async fn review_session_keeps_compaction_detached_from_parent_state() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("config.yaml"),
            "model: {context_length: 4000}\ncompression: {tail_mode: legacy, protect_first_n: 1}\n",
        )
        .unwrap();
        let policy = review_compaction_policy(root.path()).expect("policy");
        assert_eq!(policy.context_length, 4_000);
        assert!(policy.archive_root.is_none());
        assert_eq!(
            policy.tail_mode,
            hermes_runtime::compaction::TailMode::Legacy
        );
        let mut session = ReviewSession {
            id: "background_review".parse().unwrap(),
            messages: vec![user("hello")],
            usage: Vec::new(),
            compaction: None,
            guard: None,
        };
        let compaction = hermes_runtime::compaction::Compaction {
            covered: 1,
            messages: vec![user("summary")],
        };
        session.save_compaction(&compaction).await.unwrap();
        assert_eq!(session.compaction().await.unwrap(), Some(compaction));
        let guard = hermes_runtime::compaction::CompactionGuard {
            ineffective_count: 1,
            ..Default::default()
        };
        session.save_compaction_guard(&guard).await.unwrap();
        assert_eq!(session.compaction_guard().await.unwrap(), Some(guard));
    }

    #[tokio::test]
    async fn review_notifier_receives_the_summary_for_gateway_delivery() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let replies = [
            json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[
                {"id":"m1","type":"function","function":{"name":"memory","arguments":
                    json!({"target":"memory","operations":[{"action":"add","content":"Delivered fact"}]}).to_string()}}
            ]}}]}),
            json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"Saved."}}]}),
        ];
        let server = std::thread::spawn(move || {
            for reply in replies {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 4096];
                let header_end = loop {
                    let count = stream.read(&mut chunk).unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&chunk[..count]);
                    if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        break index + 4;
                    }
                };
                let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                while bytes.len() < header_end + length {
                    let count = stream.read(&mut chunk).unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&chunk[..count]);
                }
                let body = reply.to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });

        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("config.yaml"),
            "memory:\n  nudge_interval: 1\n  memory_enabled: true\nskills:\n  creation_nudge_interval: 0\n",
        )
        .unwrap();
        let setup = ReviewSetup {
            root: root.path().to_path_buf(),
            custom_providers: Default::default(),
            memory_available: true,
            skills_available: false,
            files: None,
            memory_manager: None,
        };
        let main = MainRoute {
            base_url: format!("http://{address}/v1"),
            model: "test-model".into(),
            mode: ApiMode::ChatCompletions,
            provider: None,
            cache_ttl: CacheTtl::FiveMinutes,
            route_ttl_ceilings: CacheTtlCeilings::default(),
            reasoning: None,
            custom: None,
            default_headers: Vec::new(),
            session_scope: None,
            native: Default::default(),
        };
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&delivered);
        let mut reviewer = Reviewer::new(setup, main)
            .with_platform("telegram")
            .with_notifier(Arc::new(move |summary: &str| {
                sink.lock().unwrap().push(summary.to_owned());
            }));
        let parent: SessionId = "s1".parse().unwrap();
        reviewer.after_turn(&[user("remember delivered fact")], None, &parent);
        reviewer.finish().await;
        server.join().unwrap();
        let delivered = delivered.lock().unwrap().clone();
        assert_eq!(delivered.len(), 1, "{delivered:?}");
        assert!(
            delivered[0].contains("Self-improvement review: Memory updated"),
            "{delivered:?}"
        );
        assert!(
            std::fs::read_to_string(root.path().join("memories/MEMORY.md"))
                .unwrap_or_default()
                .contains("Delivered fact")
        );
    }

    #[tokio::test]
    async fn reviewer_defers_managed_local_review_until_idle_gate_or_age_out() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let hooks: Arc<dyn ReviewHooks> = Arc::new(move |event: &ReviewLifecycleEvent| {
            seen_clone.lock().unwrap().push(event.clone());
        });
        let (reviewer, root) = test_reviewer(hooks);
        std::fs::write(
            root.path().join("config.yaml"),
            "memory:\n  nudge_interval: 1\nskills:\n  creation_nudge_interval: 0\nauxiliary:\n  background_review:\n    defer: auto\n    defer_max_age_s: 600\n",
        )
        .unwrap();
        let now = Arc::new(AtomicU64::new(0));
        let idle = Arc::new(AtomicBool::new(true));
        let now_view = Arc::clone(&now);
        let idle_view = Arc::clone(&idle);
        let mut reviewer = reviewer.with_idle_deferral(
            Arc::new(|| true),
            Arc::new(move || now_view.load(Ordering::Relaxed) as f64),
            Arc::new(move || idle_view.load(Ordering::Relaxed)),
        );
        let parent: SessionId = "deferred-s1".parse().unwrap();
        reviewer.note_turn_started();
        reviewer.note_turn_finished();
        reviewer.after_turn(&[user("remember this")], None, &parent);
        assert_eq!(reviewer.pending_deferred_reviews(), 1);
        assert!(
            !*locked(&reviewer.running),
            "no fork spawned while deferred"
        );
        {
            let events = seen.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].kind(), "deferred");
            assert_eq!(events[0].to_value()["memory"], true);
            assert_eq!(events[0].to_value()["skills"], false);
        }
        // Still inside the settle window: nothing dispatches.
        now.store(5, Ordering::Relaxed);
        assert!(!reviewer.poll_deferred());
        assert_eq!(reviewer.pending_deferred_reviews(), 1);
        // Sustained quiet + idle server dispatches the queued snapshot.
        now.store(16, Ordering::Relaxed);
        assert!(reviewer.poll_deferred());
        reviewer.finish().await;
        assert_eq!(reviewer.pending_deferred_reviews(), 0);
        let kinds: Vec<&str> = seen
            .lock()
            .unwrap()
            .iter()
            .map(ReviewLifecycleEvent::kind)
            .collect();
        assert_eq!(kinds.first(), Some(&"deferred"), "{kinds:?}");
        assert!(kinds.contains(&"scheduled"), "{kinds:?}");
        assert!(kinds.contains(&"started"), "{kinds:?}");
    }

    #[tokio::test]
    async fn deferred_review_dispatches_when_aged_out_even_busy() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let hooks: Arc<dyn ReviewHooks> = Arc::new(move |event: &ReviewLifecycleEvent| {
            seen_clone.lock().unwrap().push(event.clone());
        });
        let (reviewer, root) = test_reviewer(hooks);
        std::fs::write(
            root.path().join("config.yaml"),
            "memory:\n  nudge_interval: 1\nskills:\n  creation_nudge_interval: 0\nauxiliary:\n  background_review:\n    defer_max_age_s: 60\n",
        )
        .unwrap();
        let now = Arc::new(AtomicU64::new(0));
        let now_view = Arc::clone(&now);
        let mut reviewer = reviewer.with_idle_deferral(
            Arc::new(|| true),
            Arc::new(move || now_view.load(Ordering::Relaxed) as f64),
            Arc::new(|| false),
        );
        let parent: SessionId = "aged-s1".parse().unwrap();
        reviewer.note_turn_started();
        reviewer.after_turn(&[user("remember this")], None, &parent);
        assert_eq!(reviewer.pending_deferred_reviews(), 1);
        now.store(61, Ordering::Relaxed);
        assert!(reviewer.poll_deferred());
        reviewer.finish().await;
        assert_eq!(seen.lock().unwrap()[0].kind(), "deferred");
    }
}

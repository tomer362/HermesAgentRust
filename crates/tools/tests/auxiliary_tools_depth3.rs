//! Depth slice 3 coverage: onboarding run records in `session_metadata.model_config`, guidance
//! skill filtering/plugin resolution, greeting/opening prompt/prelude/turn note, guest identity
//! minting + `managed_tools` entitlement, and the one-shot footprint.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use hermes_tools::connections::HostedConnectors;
use hermes_tools::desktop_ui::{DesktopBackend, WorkspaceMove};
use hermes_tools::guest_identity;
use hermes_tools::hosted_connectors::{
    PortalHostedConnectors, PortalHttpRequest, PortalHttpResponse, PortalTransport,
    connections_available_with,
};
use hermes_tools::onboarding_guidance::{self, SkillIndex};
use hermes_tools::setup_beat::{self, Facts, SetupBeatTool};
use hermes_tools::skills_tool::PluginSkill;
use hermes_tools::toolset_scope::{ONESHOT_DISABLED_TOOLSETS, session_disabled_toolsets};
use hermes_tools::{Tools, Toolset};
use serde_json::{Map, Value, json};

#[derive(Clone, Default)]
struct QueueTransport {
    requests: Arc<Mutex<Vec<PortalHttpRequest>>>,
    responses: Arc<Mutex<VecDeque<Result<PortalHttpResponse, String>>>>,
}

impl QueueTransport {
    fn push(&self, status: u16, body: Value) {
        self.responses
            .lock()
            .unwrap()
            .push_back(Ok(PortalHttpResponse {
                status,
                headers: Default::default(),
                body,
            }));
    }

    fn requests(&self) -> Vec<PortalHttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl PortalTransport for QueueTransport {
    fn send(&self, request: &PortalHttpRequest) -> Result<PortalHttpResponse, String> {
        self.requests.lock().unwrap().push(request.clone());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err("unexpected request".to_owned()))
    }
}

fn jwt(claims: Value) -> String {
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = engine.encode(r#"{"alg":"none"}"#);
    let payload = engine.encode(claims.to_string());
    format!("{header}.{payload}.sig")
}

fn write_skill(root: &Path, rel: &str, name: &str, description: &str) {
    let dir = root.join(rel);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\nbody\n"),
    )
    .unwrap();
}

fn facts() -> Facts {
    Facts {
        os: "macos".to_owned(),
        arch: "arm64".to_owned(),
        machine_kind: "Mac".to_owned(),
        plugins: vec!["blender".to_owned()],
        locale: Some("en".to_owned()),
        ..Facts::default()
    }
}

#[derive(Default)]
struct CardDesktop {
    replies: Mutex<VecDeque<Option<Value>>>,
}

impl CardDesktop {
    fn with_replies(replies: impl IntoIterator<Item = Option<Value>>) -> Self {
        let desktop = Self::default();
        desktop.replies.lock().unwrap().extend(replies);
        desktop
    }
}

impl DesktopBackend for CardDesktop {
    fn available(&self) -> bool {
        true
    }

    fn request(&self, _method: &str, _payload: Value) -> Result<Option<Value>, String> {
        Err("the desktop renderer is not attached".to_owned())
    }

    fn connection_card(&self, _payload: Value) -> Result<Option<Value>, String> {
        Ok(self.replies.lock().unwrap().pop_front().flatten())
    }

    fn move_workspace(
        &self,
        _task_id: &str,
        _path: &str,
        _name: &str,
    ) -> Result<WorkspaceMove, String> {
        Ok(WorkspaceMove::NotMoved("not moved".to_owned()))
    }
}

#[test]
fn setup_beat_persists_runs_in_session_model_config_and_merges_records() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    hermes_sqlite::create_session_api(
        profile,
        hermes_sqlite::NewSession {
            id: Some("sess-1".to_owned()),
            source: "desktop".to_owned(),
            title: None,
            system_prompt: None,
            model: None,
            model_config: Some(json!({"gateway_runtime": {"keep": true}}).to_string()),
            hidden: false,
            parent_session_id: None,
        },
    )
    .unwrap();
    setup_beat::start_onboarding(profile, "sess-1", facts()).unwrap();
    assert!(!profile.join("onboarding/session-sess-1.json").exists());
    let config = hermes_sqlite::session_model_config(profile, "sess-1")
        .unwrap()
        .unwrap();
    assert_eq!(config["gateway_runtime"]["keep"], true);
    assert_eq!(config["onboarding_run"]["phase"], "onboarding");
    assert_eq!(
        config["onboarding_run"]["run_id"],
        setup_beat::load_record(profile, "sess-1").unwrap().run_id
    );
    assert_eq!(
        setup_beat::active_record(profile)
            .map(|(session, _)| session)
            .as_deref(),
        Some("sess-1")
    );

    // The tool-facing session metadata writer also drives state transitions.
    let tool = SetupBeatTool::new(profile).with_session_id(Some("sess-1".to_owned()));
    let recorded = tool.invoke(&json!({"beat": "name", "value": "Ada"}));
    assert!(recorded.contains("recorded"), "{recorded}");
    let config = hermes_sqlite::session_model_config(profile, "sess-1")
        .unwrap()
        .unwrap();
    assert_eq!(config["onboarding_run"]["picks"]["name"], "Ada");
    assert_eq!(config["onboarding_run"]["beats"]["name"], "done");

    // Observation hook persists through the same writer.
    let observed = setup_beat::observe_tool_result(
        profile,
        "sess-1",
        "gui_tour",
        &json!({"action": "start", "preset": "quick"}),
        &json!({"success": true}).to_string(),
    );
    assert!(observed.contains("reminder"), "{observed}");
    let record = setup_beat::load_record(profile, "sess-1").unwrap();
    assert_eq!(record.beats["tour"], "done");

    // A legacy file record still loads and retires alongside DB records.
    let mut legacy = setup_beat::OnboardingRecord::new(facts(), 1.0, "legacy-run".to_owned());
    legacy.updated_at = 9_000_000_000_000.0;
    legacy.started_at = legacy.updated_at;
    std::fs::create_dir_all(profile.join("onboarding")).unwrap();
    std::fs::write(
        profile.join("onboarding/session-legacy.json"),
        serde_json::to_string(&legacy).unwrap(),
    )
    .unwrap();
    let records = setup_beat::records(profile);
    assert_eq!(
        records
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        ["legacy", "sess-1"]
    );
    assert_eq!(
        setup_beat::active_record(profile)
            .map(|(session, _)| session)
            .as_deref(),
        Some("legacy")
    );
    let retired = setup_beat::retire_conversational_runs(profile);
    assert_eq!(retired, ["legacy", "sess-1"]);
    let config = hermes_sqlite::session_model_config(profile, "sess-1")
        .unwrap()
        .unwrap();
    assert_eq!(config["onboarding_run"]["sessionless"], true);
    let legacy_after: setup_beat::OnboardingRecord = serde_json::from_str(
        &std::fs::read_to_string(profile.join("onboarding/session-legacy.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(legacy_after.sessionless, Some(true));
    assert!(setup_beat::active_record(profile).is_none());

    // Ending a DB record writes the install flag and updates model_config.
    setup_beat::start_onboarding(profile, "sess-1", facts()).unwrap();
    let ended = setup_beat::end_onboarding(profile, "sess-1").unwrap();
    assert_eq!(ended.phase, "skipped");
    let config = hermes_sqlite::session_model_config(profile, "sess-1")
        .unwrap()
        .unwrap();
    assert_eq!(config["onboarding_run"]["phase"], "skipped");
    let config_yaml = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config_yaml.contains("run: false"), "{config_yaml}");
    assert!(
        config_yaml.contains("profile_build_offered: true"),
        "{config_yaml}"
    );
}

#[test]
fn setup_beat_guidance_filters_missing_skills_and_maps_plugin_skills() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    write_skill(
        profile,
        "skills/design/claude-design",
        "claude-design",
        "Design",
    );
    write_skill(
        profile,
        "skills/writing/humanizer",
        "humanizer",
        "Plain words",
    );

    let index = SkillIndex::for_profile(profile, &[]);
    assert_eq!(
        index.resolve("claude-design").as_deref(),
        Some("claude-design")
    );
    assert_eq!(index.resolve("humanizer").as_deref(), Some("humanizer"));
    assert_eq!(index.resolve("grounded-citations"), None);
    // A profile with no skills keeps the identity fallback (the port ships no bundled skill tree).
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(
        SkillIndex::for_profile(empty.path(), &[])
            .resolve("grounded-citations")
            .as_deref(),
        Some("grounded-citations")
    );

    let plugin = PluginSkill {
        qualified_name: "blender:blender".to_owned(),
        namespace: "blender".to_owned(),
        name: "blender".to_owned(),
        path: profile.join("plugins/blender/skills/blender/SKILL.md"),
        description: "Blender".to_owned(),
        frontmatter: Map::new(),
    };
    let with_plugin = SkillIndex::for_profile(profile, std::slice::from_ref(&plugin));
    assert_eq!(
        with_plugin.resolve("blender:blender").as_deref(),
        Some("blender:blender")
    );
    assert_eq!(with_plugin.resolve("blender:missing"), None);
    assert_eq!(
        onboarding_guidance::resolve_skill_name(
            profile,
            std::slice::from_ref(&plugin),
            "blender:blender"
        )
        .as_deref(),
        Some("blender:blender")
    );

    // End-to-end build reminder drops missing skills.
    setup_beat::start_onboarding(profile, "s-build", facts()).unwrap();
    let tool = SetupBeatTool::new(profile).with_session_id(Some("s-build".to_owned()));
    let _ = tool.invoke(&json!({"beat": "name", "value": "Ada"}));
    for beat in ["theme", "layout", "connectors", "plugins", "tour"] {
        let _ = tool.invoke(&json!({"beat": beat, "skip": true}));
    }
    let desktop = CardDesktop::with_replies([Some(json!({"answer": {"build": "explain"}}))]);
    let tool = SetupBeatTool::new(profile)
        .with_backend(Arc::new(desktop))
        .with_plugin_skills(vec![plugin])
        .with_session_id(Some("s-build".to_owned()));
    let out: Value = serde_json::from_str(&tool.invoke(&json!({
        "beat": "build",
        "options": [{"id": "explain", "label": "Explain gravity"}],
    })))
    .unwrap();
    assert_eq!(out["completed"], true);
    let reminder = out["reminder"].as_str().unwrap();
    assert!(
        reminder.contains("Load these skills with skill_view first: claude-design, humanizer."),
        "{reminder}"
    );
    assert!(!reminder.contains("grounded-citations"), "{reminder}");
}

#[test]
fn onboarding_greeting_opening_prompt_prelude_and_turn_note() {
    assert_eq!(
        onboarding_guidance::greeting(Some("de-DE")),
        "Hallo, ich bin Hermes. Richten wir alles für Sie ein. Danach machen wir etwas Cooles."
    );
    assert_eq!(
        onboarding_guidance::greeting(Some("zh_TW")),
        "你好，我是 Hermes。我們先幫你把一切設定好，然後一起做點很酷的事。"
    );
    assert_eq!(
        onboarding_guidance::greeting(Some("zh-CN")),
        "你好，我是 Hermes。我们先帮你把一切设置好，然后一起做点很酷的事。"
    );
    assert_eq!(
        onboarding_guidance::greeting(None),
        onboarding_guidance::GREETING
    );
    assert_eq!(onboarding_guidance::CHAT_TITLE, "Getting started");

    let mut remote = facts();
    remote.locale = Some("fr".to_owned());
    remote.facts_source = "remote".to_owned();
    remote.nvidia_platform = Some("rtx_spark".to_owned());
    let prompt = onboarding_guidance::opening_prompt(&remote);
    assert!(prompt.starts_with("[System note: This is the user's first time opening"));
    assert!(prompt.contains("mono, green, cyan, nous, violet, pink, red, orange"));
    assert!(prompt.contains("sidebar-left (Basic) or terminal-deck (Elite)"));
    assert!(prompt.contains("this seven dimensions") || prompt.contains("these seven dimensions"));
    assert!(prompt.contains(
        "What you know about the computer running Hermes, which is not the one in front of the user: macos on arm64, a Mac."
    ));
    assert!(prompt.contains("It is an NVIDIA RTX Spark (Windows on Arm)"));
    assert!(prompt.contains("Locale: fr."));
    assert!(prompt.contains("The app has already greeted them and is asking their name.]"));

    let mut record = setup_beat::OnboardingRecord::new(facts(), 1.0, "run".to_owned());
    let empty_history: Vec<Value> = Vec::new();
    let step = onboarding_guidance::onboarding_prelude(&record, &empty_history).unwrap();
    assert_eq!(step.content, onboarding_guidance::GREETING);
    assert_eq!(step.tool, "setup_beat");
    assert_eq!(step.arguments, json!({"beat": "name"}));
    let history = vec![json!({"role": "assistant", "content": onboarding_guidance::GREETING})];
    let step = onboarding_guidance::onboarding_prelude(&record, &history).unwrap();
    assert_eq!(step.content, "");
    record.beats.insert("name".to_owned(), "done".to_owned());
    assert!(onboarding_guidance::onboarding_prelude(&record, &empty_history).is_none());

    let note = onboarding_guidance::turn_note(&record);
    assert!(note.contains("the theme card is closed"), "{note}");
    assert!(note.contains("set_theme"), "{note}");
    record.waiting = Some(setup_beat::Waiting {
        beat: "layout".to_owned(),
        tool_call_id: String::new(),
        since: 1.0,
    });
    let note = onboarding_guidance::turn_note(&record);
    assert!(note.contains("the layout card is closed"), "{note}");
    assert!(note.contains("sidebar-left"), "{note}");
    record.phase = setup_beat::PHASE_COMPLETE.to_owned();
    assert_eq!(onboarding_guidance::turn_note(&record), "");
}

#[test]
fn setup_beat_wrote_reminder_adds_typed_theme_layout_hint() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    setup_beat::start_onboarding(profile, "s-wrote", facts()).unwrap();
    let tool = SetupBeatTool::new(profile).with_session_id(Some("s-wrote".to_owned()));
    let _ = tool.invoke(&json!({"beat": "name", "value": "Ada"}));
    let desktop = CardDesktop::with_replies([Some(json!({"wrote_instead": true}))]);
    let tool = SetupBeatTool::new(profile)
        .with_backend(Arc::new(desktop))
        .with_session_id(Some("s-wrote".to_owned()));
    let out: Value = serde_json::from_str(&tool.invoke(&json!({"beat": "theme"}))).unwrap();
    let reminder = out["reminder"].as_str().unwrap();
    assert!(
        reminder.contains("The theme card closed unanswered"),
        "{reminder}"
    );
    assert!(reminder.contains("pick the theme yourself"), "{reminder}");
    assert!(reminder.contains("set_theme"), "{reminder}");
}

#[test]
fn connections_available_uses_managed_tools_claim_guest_state_and_credentials() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    let transport = QueueTransport::default();
    assert!(!connections_available_with(profile, &transport, 1_000.0));
    std::fs::write(profile.join("config.yaml"), "nous:\n  guest: true\n").unwrap();
    assert!(connections_available_with(profile, &transport, 1_000.0));
    assert!(guest_identity::guest_identity_pending_with(
        profile, 1_000.0
    ));

    // Stored account JWT: only a literal `managed_tools: true` enables connectors.
    std::fs::write(
        profile.join("auth.json"),
        json!({"providers": {"nous": {"access_token": jwt(json!({
            "exp": 2_000,
            "account_tier": "named",
            "managed_tools": false,
        }))}}})
        .to_string(),
    )
    .unwrap();
    assert!(!connections_available_with(profile, &transport, 1_000.0));
    std::fs::write(
        profile.join("auth.json"),
        json!({"providers": {"nous": {"access_token": jwt(json!({
            "exp": 2_000,
            "account_tier": "named",
            "managed_tools": true,
        }))}}})
        .to_string(),
    )
    .unwrap();
    assert!(connections_available_with(profile, &transport, 1_000.0));
    assert!(transport.requests().is_empty());

    // Opaque account token probes the portal account API.
    std::fs::write(
        profile.join("auth.json"),
        json!({"providers": {"nous": {"access_token": "opaque-token"}}}).to_string(),
    )
    .unwrap();
    transport.push(200, json!({"managed_tools": true}));
    assert!(connections_available_with(profile, &transport, 1_000.0));
    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].url.ends_with("/api/oauth/account"));
    transport.push(200, json!({"managed_tools": false}));
    assert!(!connections_available_with(profile, &transport, 1_000.0));

    // A stored guest identity is always in, claim or not.
    std::fs::write(
        profile.join("auth.json"),
        json!({"providers": {"nous": {
            "auth_method": "anonymous",
            "connectors_token": {"access_token": "guest-token"},
        }}})
        .to_string(),
    )
    .unwrap();
    assert!(connections_available_with(profile, &transport, 1_000.0));

    // `nous.guest: false` removes the pending guest; explicit bearer override still counts.
    std::fs::write(profile.join("config.yaml"), "nous:\n  guest: false\n").unwrap();
    std::fs::remove_file(profile.join("auth.json")).unwrap();
    assert!(!connections_available_with(profile, &transport, 1_000.0));
    std::fs::write(profile.join(".env"), "TOOL_GATEWAY_USER_TOKEN=override\n").unwrap();
    assert!(connections_available_with(profile, &transport, 1_000.0));

    // The concrete hosted client mints the guest on an explicit creating action and reloads it.
    let mint_dir = tempfile::tempdir().unwrap();
    let mint_profile = mint_dir.path();
    std::fs::write(mint_profile.join("config.yaml"), "nous:\n  guest: true\n").unwrap();
    let mint_transport = QueueTransport::default();
    mint_transport.push(200, json!({"token": "anon_secret", "user_id": "u1"}));
    mint_transport.push(
        200,
        json!({"access_token": jwt(json!({
            "exp": 9_999_999_999_i64,
            "scope": "connectors:invoke",
        }))}),
    );
    let hosted = PortalHostedConnectors::from_profile(mint_profile)
        .with_transport(Arc::new(mint_transport.clone()));
    assert!(!hosted.available());
    assert_eq!(hosted.ensure_identity(), None);
    assert!(hosted.available());
    assert_eq!(mint_transport.requests().len(), 2);
    guest_identity::reset_guest_mint_memo();
}

#[test]
fn oneshot_footprint_drops_clarify_and_live_control_delegate_schema() {
    assert_eq!(ONESHOT_DISABLED_TOOLSETS, ["clarify"]);
    assert_eq!(
        session_disabled_toolsets(None, Some("desktop"), true),
        Some(vec!["clarify".to_owned()])
    );
    assert_eq!(
        session_disabled_toolsets(None, Some("tui"), true),
        Some(vec![
            "catalog".to_owned(),
            "onboarding".to_owned(),
            "clarify".to_owned()
        ])
    );
    assert_eq!(
        session_disabled_toolsets(Some(vec!["clarify".to_owned()]), Some("desktop"), true),
        Some(vec!["clarify".to_owned()])
    );

    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    let tools = Tools::new(
        false,
        &[Toolset::CLARIFY, Toolset::DELEGATION],
        None,
        profile,
    );
    let full = tools.definitions().unwrap();
    assert!(full.iter().any(|def| def["function"]["name"] == "clarify"));
    let delegate = full
        .iter()
        .find(|def| def["function"]["name"] == "delegate_task")
        .unwrap()
        .clone();
    assert!(
        delegate["function"]["parameters"]["properties"]
            .get("action")
            .is_some()
    );

    let oneshot = tools.with_oneshot_footprint();
    assert!(!oneshot.selected_toolsets().contains(&Toolset::CLARIFY));
    let definitions = oneshot.definitions().unwrap();
    assert!(
        !definitions
            .iter()
            .any(|def| def["function"]["name"] == "clarify")
    );
    let delegate = definitions
        .iter()
        .find(|def| def["function"]["name"] == "delegate_task")
        .unwrap();
    let description = delegate["function"]["description"].as_str().unwrap();
    assert!(
        description
            .contains("Parallel children are joined and their results return in this tool call.")
    );
    assert!(!description.contains("Pass background=true"));
    let properties = delegate["function"]["parameters"]["properties"]
        .as_object()
        .unwrap();
    for key in ["action", "subagent_id", "message", "background"] {
        assert!(properties.get(key).is_none(), "kept {key}");
    }
    let tasks = &properties["tasks"];
    assert!(tasks["items"]["properties"].get("group").is_none());
}

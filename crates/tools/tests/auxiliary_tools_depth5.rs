//! Depth slice 5 coverage: guest identity browser-challenge polling and shared-store locking,
//! onboarding bundled-skill fallback and catalog-plugin skill mapping, hosted connector
//! search/describe/execute routes and tool-search connector batches, and batch onboarding
//! delete guards.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

use hermes_contracts::ToolCall;
use hermes_runtime::{ToolDispatcher, ToolPreparation};
use hermes_tools::connections::HostedConnectors;
use hermes_tools::connector_search::CONNECTOR_BATCH_SENTINEL;
use hermes_tools::deferral::{ToolCatalog, ToolSearchConfig, ToolSpec, TriState};
use hermes_tools::guest_challenge::{
    self, BrowserChallenge, ChallengeOptions, ChallengePresenter, ChallengeSurface,
};
use hermes_tools::guest_identity::{self, ANON_CHALLENGE_REQUIRED, ANON_POW_REQUIRED};
use hermes_tools::hosted_connectors::{
    PortalHostedConnectors, PortalHttpRequest, PortalHttpResponse, PortalTransport,
};
use hermes_tools::onboarding_guidance::SkillIndex;
use hermes_tools::setup_beat::{self, Facts};
use hermes_tools::skills_tool::PluginSkill;
use hermes_tools::{Tools, Toolset};
use serde_json::{Map, Value, json};

#[derive(Clone, Default)]
struct QueueTransport {
    requests: Arc<Mutex<Vec<PortalHttpRequest>>>,
    responses: Arc<Mutex<VecDeque<Result<PortalHttpResponse, String>>>>,
}

impl QueueTransport {
    fn push(&self, status: u16, body: Value) {
        self.push_headers(status, body, BTreeMap::new());
    }

    fn push_headers(&self, status: u16, body: Value, headers: BTreeMap<String, String>) {
        self.responses
            .lock()
            .unwrap()
            .push_back(Ok(PortalHttpResponse {
                status,
                headers,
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

#[derive(Default)]
struct RecordingPresenter {
    seen: Mutex<Vec<BrowserChallenge>>,
}

impl ChallengePresenter for RecordingPresenter {
    fn present(&self, challenge: &BrowserChallenge) {
        self.seen.lock().unwrap().push(challenge.clone());
    }
}

fn stored_guest_profile(profile: &Path) {
    std::fs::write(profile.join("config.yaml"), "nous:\n  guest: true\n").unwrap();
    std::fs::write(
        profile.join("auth.json"),
        json!({"providers": {"nous": {
            "auth_method": "anonymous",
            "anon_token": "anon_stored",
            "portal_base_url": "https://portal.example",
        }}})
        .to_string(),
    )
    .unwrap();
}

fn challenge_options(
    clock: Arc<Mutex<f64>>,
    presenter: Arc<RecordingPresenter>,
) -> ChallengeOptions {
    let sleeper_clock = Arc::clone(&clock);
    ChallengeOptions::default()
        .with_surface(ChallengeSurface::Cli)
        .with_clock(move || *clock.lock().unwrap())
        .with_sleeper(move |seconds| *sleeper_clock.lock().unwrap() += seconds)
        .with_presenter(presenter)
        .with_gave_up_cooldown(5.0)
}

fn challenge_body(url: &str) -> Value {
    json!({
        "error": "challenge_required",
        "message": "Quick check",
        "challenges": [{
            "type": "browser",
            "url": url,
            "required": true,
            "expires_in": 60,
            "interval": 1,
        }],
    })
}

#[test]
fn guest_browser_challenge_polls_status_retries_once_and_locks_shared_store() {
    guest_challenge::reset_for_tests();
    guest_identity::reset_guest_mint_memo();
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    stored_guest_profile(profile);
    let transport = QueueTransport::default();
    transport.push(428, challenge_body("https://portal.example/check"));
    transport.push(200, json!({"status": "pending"}));
    transport.push(200, json!({"status": "none"}));
    let access = jwt(json!({
        "exp": 2_000,
        "account_tier": "anonymous",
        "scope": "connectors:invoke",
    }));
    transport.push(200, json!({"access_token": access, "expires_in": 900}));
    let clock = Arc::new(Mutex::new(100.0));
    let presenter = Arc::new(RecordingPresenter::default());
    let options = challenge_options(Arc::clone(&clock), Arc::clone(&presenter));
    guest_identity::ensure_guest_identity_with_options(profile, &transport, 100.0, &options)
        .unwrap();
    let requests = transport.requests();
    assert_eq!(requests.len(), 4, "{requests:?}");
    assert!(requests[0].url.ends_with("/api/anonymous/token"));
    assert!(requests[1].url.ends_with("/api/anonymous/challenge/status"));
    assert_eq!(requests[1].body, Some(json!({"token": "anon_stored"})));
    assert!(requests[2].url.ends_with("/api/anonymous/challenge/status"));
    assert!(requests[3].url.ends_with("/api/anonymous/token"));
    assert_eq!(requests[3].body.as_ref().unwrap()["token"], "anon_stored");
    assert_eq!(presenter.seen.lock().unwrap().len(), 1);
    assert_eq!(
        presenter.seen.lock().unwrap()[0].url,
        "https://portal.example/check"
    );
    assert!(guest_identity::pending_challenge(profile).is_none());
    let store: Value =
        serde_json::from_str(&std::fs::read_to_string(profile.join("auth.json")).unwrap()).unwrap();
    assert!(store["providers"]["nous"]["connectors_token"]["access_token"].is_string());
    assert!(
        profile.join("shared/nous_auth.lock").is_file(),
        "shared store writes take the cross-process lock"
    );
    assert!(profile.join("shared/nous_auth.json").is_file());
    guest_challenge::reset_for_tests();
    guest_identity::reset_guest_mint_memo();
}

#[test]
fn guest_browser_challenge_timeout_keeps_pending_and_honors_host_outcome() {
    guest_challenge::reset_for_tests();
    guest_identity::reset_guest_mint_memo();
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    stored_guest_profile(profile);
    let transport = QueueTransport::default();
    transport.push(428, challenge_body("https://portal.example/check"));
    for _ in 0..61 {
        transport.push(200, json!({"status": "pending"}));
    }
    for _ in 0..3 {
        transport.push(428, challenge_body("https://portal.example/check"));
    }
    let clock = Arc::new(Mutex::new(10.0));
    let presenter = Arc::new(RecordingPresenter::default());
    let options = challenge_options(Arc::clone(&clock), Arc::clone(&presenter));
    let error =
        guest_identity::ensure_guest_identity_with_options(profile, &transport, 10.0, &options)
            .unwrap_err();
    assert_eq!(error.code, ANON_CHALLENGE_REQUIRED);
    assert!(error.retryable);
    assert_eq!(
        error.message,
        "Finish the quick check in your browser, then try again."
    );
    assert_eq!(presenter.seen.lock().unwrap().len(), 1);
    let pending = guest_identity::pending_challenge_at(profile, *clock.lock().unwrap()).unwrap();
    assert_eq!(pending["url"], "https://portal.example/check");
    assert_eq!(pending["attempt"], 0);
    assert!(guest_identity::record_challenge_outcome_at(
        profile,
        "https://portal.example/check",
        0,
        "closed",
        *clock.lock().unwrap()
    ));
    assert!(guest_identity::pending_challenge_at(profile, *clock.lock().unwrap()).is_none());

    // Inside the fail-fast cooldown a new call re-mints without polling or presenting again.
    let requests_before = transport.requests().len();
    let error =
        guest_identity::ensure_guest_identity_with_options(profile, &transport, 10.0, &options)
            .unwrap_err();
    assert_eq!(error.code, ANON_CHALLENGE_REQUIRED);
    let requests = transport.requests();
    assert_eq!(requests.len(), requests_before + 2);
    assert!(
        requests[requests_before]
            .url
            .ends_with("/api/anonymous/token")
    );
    assert!(
        requests[requests_before + 1]
            .url
            .ends_with("/api/anonymous/token")
    );
    assert_eq!(presenter.seen.lock().unwrap().len(), 1);
    guest_challenge::reset_for_tests();
    guest_identity::reset_guest_mint_memo();
}

#[test]
fn guest_browser_challenge_no_wait_rejects_off_origin_and_pow_stays_separate() {
    guest_challenge::reset_for_tests();
    guest_identity::reset_guest_mint_memo();
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    stored_guest_profile(profile);

    // Synchronous no-wait API surfaces the pending refusal without status polling.
    let transport = QueueTransport::default();
    transport.push(428, challenge_body("https://portal.example/check"));
    let error = guest_identity::ensure_guest_identity_with(profile, &transport, 100.0).unwrap_err();
    assert_eq!(error.code, ANON_CHALLENGE_REQUIRED);
    assert_eq!(transport.requests().len(), 1);
    assert_eq!(
        guest_identity::pending_challenge(profile).unwrap()["attempt"],
        0
    );
    guest_challenge::reset_for_tests();
    guest_identity::reset_guest_mint_memo();

    // A challenge URL outside the portal origin is ignored (refusal, no status poll).
    let transport = QueueTransport::default();
    transport.push(428, challenge_body("https://evil.example/check"));
    let error = guest_identity::ensure_guest_identity_with(profile, &transport, 100.0).unwrap_err();
    assert_eq!(error.code, ANON_CHALLENGE_REQUIRED);
    assert_eq!(transport.requests().len(), 1);
    assert!(guest_identity::pending_challenge(profile).is_none());
    guest_identity::reset_guest_mint_memo();

    // `pow_` remains its own terminal refusal; browser proof-of-work belongs to the portal page.
    let transport = QueueTransport::default();
    transport.push(428, json!({"error": "pow_required"}));
    let error = guest_identity::ensure_guest_identity_with(profile, &transport, 100.0).unwrap_err();
    assert_eq!(error.code, ANON_POW_REQUIRED);
    assert!(!error.retryable);
    assert_eq!(transport.requests().len(), 1);
    guest_challenge::reset_for_tests();
    guest_identity::reset_guest_mint_memo();
}

fn write_skill(root: &Path, rel: &str, name: &str) {
    let dir = root.join(rel);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {name} desc\n---\nbody\n"),
    )
    .unwrap();
}

#[test]
fn onboarding_bundled_fallback_and_catalog_plugin_skill_mapping() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("profile");
    let bundled = directory.path().join("bundled");
    write_skill(&profile, "skills/local/design", "local-design");
    write_skill(&bundled, "creative/bundled-design", "bundled-design");
    write_skill(&bundled, "research/disabled-one", "disabled-one");
    std::fs::write(
        profile.join("config.yaml"),
        "skills:\n  disabled: [disabled-one]\n",
    )
    .unwrap();

    let index = SkillIndex::for_profile_with_bundled(&profile, &[], Some(&bundled));
    assert_eq!(
        index.resolve("local-design").as_deref(),
        Some("local-design")
    );
    assert_eq!(
        index.resolve("bundled-design").as_deref(),
        Some("bundled-design")
    );
    assert_eq!(index.resolve("disabled-one"), None);
    assert_eq!(index.resolve("missing-everywhere"), None);

    // Without any bundled tree and with no profile skills the legacy identity fallback stays.
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(
        SkillIndex::for_profile_with_bundled(empty.path(), &[], None)
            .resolve("grounded-citations")
            .as_deref(),
        Some("grounded-citations")
    );
    assert_eq!(
        SkillIndex::for_profile_with_bundled(empty.path(), &[], Some(&bundled))
            .resolve("grounded-citations"),
        None
    );

    // Catalog plugin id (`nvidia-blender`) maps to the installed plugin manifest namespace.
    let plugin_dir = profile.join("plugins/blender");
    let skill_path = plugin_dir.join("skills/model/SKILL.md");
    std::fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
    std::fs::write(
        &skill_path,
        "---\nname: blender-model\ndescription: model\n---\nbody\n",
    )
    .unwrap();
    std::fs::create_dir_all(profile.join("plugins")).unwrap();
    std::fs::write(
        profile.join("plugins/.install-metadata.json"),
        json!({
            "blender": {"catalog": {"name": "nvidia-blender"}},
            "nested/tool": {"catalog_name": "nvidia-tool"},
        })
        .to_string(),
    )
    .unwrap();
    let plugin_skill = PluginSkill {
        qualified_name: "blender:blender-model".to_owned(),
        namespace: "blender".to_owned(),
        name: "blender-model".to_owned(),
        path: skill_path,
        description: "model".to_owned(),
        frontmatter: Map::new(),
    };
    let mapped = SkillIndex::for_profile_with_bundled(
        &profile,
        std::slice::from_ref(&plugin_skill),
        Some(&bundled),
    );
    assert_eq!(
        mapped.resolve("nvidia-blender:blender-model").as_deref(),
        Some("blender:blender-model")
    );
    assert_eq!(
        mapped.resolve("blender:blender-model").as_deref(),
        Some("blender:blender-model")
    );
    assert_eq!(mapped.resolve("nvidia-blender:missing"), None);
    assert_eq!(mapped.resolve("nvidia-unknown:blender-model"), None);

    // Two installed dirs claiming one catalog name are ambiguous and do not map.
    write_skill(&profile, "plugins/second/skills/model", "second-model");
    std::fs::write(
        profile.join("plugins/.install-metadata.json"),
        json!({
            "blender": {"catalog_name": "nvidia-blender"},
            "second": {"catalog_name": "nvidia-blender"},
        })
        .to_string(),
    )
    .unwrap();
    let ambiguous =
        SkillIndex::for_profile_with_bundled(&profile, std::slice::from_ref(&plugin_skill), None);
    assert_eq!(ambiguous.resolve("nvidia-blender:blender-model"), None);
}

fn create_session(profile: &Path, id: &str) {
    hermes_sqlite::create_session_api(
        profile,
        hermes_sqlite::NewSession {
            id: Some(id.to_owned()),
            source: "desktop".to_owned(),
            title: None,
            system_prompt: None,
            model: None,
            model_config: None,
            hidden: false,
            parent_session_id: None,
        },
    )
    .unwrap();
}

fn onboarding_facts() -> Facts {
    Facts {
        os: "macos".to_owned(),
        arch: "arm64".to_owned(),
        machine_kind: "Mac".to_owned(),
        ..Facts::default()
    }
}

#[test]
fn onboarding_batch_delete_guard_restores_flag_on_partial_delete_and_ends_deleted_runs() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    create_session(profile, "onb-a");
    create_session(profile, "onb-b");
    setup_beat::start_onboarding(profile, "onb-a", onboarding_facts()).unwrap();
    setup_beat::start_onboarding(profile, "onb-b", onboarding_facts()).unwrap();
    assert_eq!(setup_beat::open_session_ids(profile).len(), 2);
    assert!(
        std::fs::read_to_string(profile.join("config.yaml"))
            .unwrap()
            .contains("run: true")
    );

    // Selected both open runs, but only one is actually deleted: the install flag reopens and
    // the deleted run ends while the survivor stays active.
    let selected = vec!["onb-a".to_owned(), "onb-b".to_owned()];
    let deleted = setup_beat::delete_chats_guarded(
        profile,
        &selected,
        || {
            hermes_sqlite::delete_session_records(profile, "onb-a")
                .map_err(|error| error.to_string())?;
            Ok::<Vec<String>, String>(vec!["onb-a".to_owned()])
        },
        |ids| ids.clone(),
    )
    .unwrap();
    assert_eq!(deleted, ["onb-a"]);
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("run: true"), "{config}");
    assert!(setup_beat::load_record(profile, "onb-a").is_none());
    assert!(
        setup_beat::load_record(profile, "onb-b")
            .unwrap()
            .is_active()
    );

    // Refused/failed delete also restores the flag.
    let error = setup_beat::delete_chats_guarded(
        profile,
        &selected,
        || Err::<Vec<String>, String>("busy".to_owned()),
        |ids| ids.clone(),
    )
    .unwrap_err();
    assert_eq!(error, "busy");
    assert!(
        std::fs::read_to_string(profile.join("config.yaml"))
            .unwrap()
            .contains("run: true")
    );

    // The final open run deleted closes the install flag.
    let deleted = setup_beat::delete_chats_guarded(
        profile,
        &selected,
        || {
            hermes_sqlite::delete_session_records(profile, "onb-b")
                .map_err(|error| error.to_string())?;
            Ok::<Vec<String>, String>(vec!["onb-b".to_owned()])
        },
        |ids| ids.clone(),
    )
    .unwrap();
    assert_eq!(deleted, ["onb-b"]);
    assert!(setup_beat::active_record(profile).is_none());
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("run: false"), "{config}");
    assert!(config.contains("profile_build_offered: true"), "{config}");
}

#[derive(Clone)]
struct FakeHosted {
    available: bool,
    search_response: Value,
    search_error: Option<String>,
    describe_response: Value,
    describe_error: Option<String>,
    execute_response: Option<Value>,
    searches: Arc<Mutex<Vec<Vec<String>>>>,
    describes: Arc<Mutex<Vec<Vec<String>>>>,
    executes: Arc<Mutex<Vec<Vec<Value>>>>,
}

impl FakeHosted {
    fn new() -> Self {
        Self {
            available: true,
            search_response: json!({
                "results": [{"useCase": "mail", "tools": ["SEND"]}],
                "schemas": {
                    "SEND": {
                        "connector": "gmail",
                        "description": "send mail",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"to": {"type": "string"}},
                            "required": ["to"],
                        },
                    },
                },
            }),
            search_error: None,
            describe_response: json!({
                "tools": {
                    "connectors__gmail__SEND": {
                        "description": "send mail",
                        "parameters": {"type": "object", "properties": {"to": {"type": "string"}}},
                    },
                },
            }),
            describe_error: None,
            execute_response: None,
            searches: Arc::new(Mutex::new(Vec::new())),
            describes: Arc::new(Mutex::new(Vec::new())),
            executes: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl HostedConnectors for FakeHosted {
    fn available(&self) -> bool {
        self.available
    }

    fn search_connectors(&self, queries: &[String]) -> Result<Value, String> {
        self.searches.lock().unwrap().push(queries.to_vec());
        if let Some(error) = &self.search_error {
            return Err(error.clone());
        }
        Ok(self.search_response.clone())
    }

    fn describe_connectors(&self, names: &[String]) -> Result<Value, String> {
        self.describes.lock().unwrap().push(names.to_vec());
        if let Some(error) = &self.describe_error {
            return Err(error.clone());
        }
        Ok(self.describe_response.clone())
    }

    fn execute_connector_calls(&self, calls: &[Value]) -> Result<Value, String> {
        self.executes.lock().unwrap().push(calls.to_vec());
        if let Some(response) = &self.execute_response {
            return Ok(response.clone());
        }
        let entries = calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                json!({
                    "index": index,
                    "name": call.get("name").cloned().unwrap_or(Value::Null),
                    "response": {"ok": true, "echo": call.get("arguments").cloned().unwrap_or(Value::Null)},
                    "account": "work",
                })
            })
            .collect();
        Ok(hermes_tools::connector_search::assemble_results(
            calls.len(),
            entries,
        ))
    }
}

fn spec(name: &str, toolset: &str, description: &str, parameters: Value) -> ToolSpec {
    ToolSpec {
        name: name.to_owned(),
        toolset: Some(toolset.to_owned()),
        definition: json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": parameters,
            }
        }),
    }
}

fn deferral_config() -> ToolSearchConfig {
    ToolSearchConfig {
        enabled: TriState::On,
        listing: TriState::Off,
        ..ToolSearchConfig::default()
    }
}

#[test]
fn tool_catalog_searches_describes_and_batches_hosted_connectors() {
    let hosted = Arc::new(FakeHosted::new());
    let catalog = ToolCatalog::new(
        vec![
            spec(
                "manage_connections",
                "connections",
                "connect apps",
                json!({"type": "object", "properties": {}}),
            ),
            spec(
                "deferred_demo",
                "demo",
                "a deferrable local tool",
                json!({"type": "object", "properties": {}}),
            ),
        ],
        deferral_config(),
    )
    .with_hosted_connectors(hosted.clone());

    let search: Value =
        serde_json::from_str(&catalog.dispatch_search(&json!({"queries": ["mail"]}))).unwrap();
    assert_eq!(
        search["tools"]["connectors__gmail__SEND"]["source"],
        "connectors"
    );
    assert_eq!(
        search["tools"]["connectors__gmail__SEND"]["source_name"],
        "gmail"
    );
    assert_eq!(
        search["tools"]["connectors__gmail__SEND"]["required"],
        json!(["to"])
    );
    assert_eq!(search["total_available"], 3);
    assert_eq!(
        search["results"][0]["matches"],
        json!(["connectors__gmail__SEND"])
    );
    assert_eq!(
        *hosted.searches.lock().unwrap(),
        vec![vec!["mail".to_owned()]]
    );

    let describe: Value = serde_json::from_str(
        &catalog.dispatch_describe(&json!({"names": ["connectors__gmail__SEND"]})),
    )
    .unwrap();
    assert_eq!(
        describe["tools"]["connectors__gmail__SEND"]["description"],
        "send mail"
    );
    assert_eq!(
        describe["tools"]["connectors__gmail__SEND"]["parameters"]["properties"]["to"]["type"],
        "string"
    );
    assert_eq!(
        *hosted.describes.lock().unwrap(),
        vec![vec!["connectors__gmail__SEND".to_owned()]]
    );

    let (name, arguments) = catalog
        .resolve_tool_call(&json!({
            "calls": [
                {"name": "connectors__gmail__SEND", "arguments": {"to": "a@example.com"}},
                {"name": "connectors__gmail__SEND", "arguments": {"to": "b@example.com"}},
            ]
        }))
        .unwrap();
    assert_eq!(name, CONNECTOR_BATCH_SENTINEL);
    assert_eq!(arguments["calls"].as_array().unwrap().len(), 2);
    assert_eq!(arguments["calls"][0]["arguments"]["to"], "a@example.com");

    let mixed = catalog
        .resolve_tool_call(&json!({
            "calls": [
                {"name": "deferred_demo", "arguments": {}},
                {"name": "connectors__gmail__SEND", "arguments": {}},
            ]
        }))
        .unwrap_err();
    assert!(
        mixed.contains("tool_call takes exactly one entry for local tools"),
        "{mixed}"
    );
    let malformed = catalog
        .resolve_tool_call(&json!({"name": "connectors__execute", "arguments": {}}))
        .unwrap_err();
    assert_eq!(
        malformed,
        "Malformed connector tool name; expected connectors__<connector>__{tool}."
    );

    // Without manage_connections in the session tool definitions connector batches are refused.
    let no_connections = ToolCatalog::new(
        vec![spec(
            "deferred_demo",
            "demo",
            "a deferrable local tool",
            json!({"type": "object", "properties": {}}),
        )],
        deferral_config(),
    )
    .with_hosted_connectors(hosted.clone());
    let err = no_connections
        .resolve_tool_call(&json!({"name": "connectors__gmail__SEND", "arguments": {}}))
        .unwrap_err();
    assert_eq!(err, "Connectors are not available in this session.");

    // A failed hosted search/describe leg adds the structured unavailable field.
    let mut failing = FakeHosted::new();
    failing.search_error = Some("sign_in_expired".to_owned());
    failing.describe_error = Some("unreachable".to_owned());
    let failing_catalog = ToolCatalog::new(
        vec![
            spec(
                "manage_connections",
                "connections",
                "connect apps",
                json!({"type": "object", "properties": {}}),
            ),
            spec(
                "deferred_demo",
                "demo",
                "a deferrable local tool",
                json!({"type": "object", "properties": {}}),
            ),
        ],
        deferral_config(),
    )
    .with_hosted_connectors(Arc::new(failing));
    let failure: Value =
        serde_json::from_str(&failing_catalog.dispatch_search(&json!({"queries": ["mail"]})))
            .unwrap();
    assert_eq!(failure["connectors"]["status"], "unavailable");
    assert_eq!(failure["connectors"]["reason"], "sign_in_expired");
    assert!(
        failure["connectors"]["hint"]
            .as_str()
            .unwrap()
            .contains("sign in to Nous again")
    );
    let failure: Value = serde_json::from_str(
        &failing_catalog.dispatch_describe(&json!({"names": ["connectors__gmail__SEND"]})),
    )
    .unwrap();
    assert_eq!(failure["connectors"]["reason"], "unreachable");
    assert_eq!(
        failure["connectors"]["names"],
        json!(["connectors__gmail__SEND"])
    );
    assert!(failure.get("not_found").is_none());
}

#[tokio::test]
async fn tools_dispatch_connector_tool_search_tool_call_and_direct_call() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    std::fs::write(
        profile.join(".env"),
        "TOOL_GATEWAY_USER_TOKEN=test-token\nXAI_API_KEY=test-key\n",
    )
    .unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    let hosted = Arc::new(FakeHosted::new());
    let tools = Tools::new(
        false,
        &[Toolset::CONNECTIONS, Toolset::X_SEARCH],
        None,
        profile,
    )
    .with_tool_search(deferral_config())
    .with_hosted_connectors(hosted.clone());
    assert!(tools.has_tool("tool_search"));

    let call = |name: &str, arguments: Value| ToolCall {
        id: "c".to_owned(),
        name: name.to_owned(),
        arguments,
    };
    let search: Value = serde_json::from_str(
        &tools
            .invoke(&call("tool_search", json!({"queries": ["mail"]})), &[])
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        search["tools"]["connectors__gmail__SEND"]["source"],
        "connectors"
    );
    let describe: Value = serde_json::from_str(
        &tools
            .invoke(
                &call(
                    "tool_describe",
                    json!({"names": ["connectors__gmail__SEND"]}),
                ),
                &[],
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        describe["tools"]["connectors__gmail__SEND"]["description"],
        "send mail"
    );

    let bridge = call(
        "tool_call",
        json!({"calls": [{"name": "connectors__gmail__SEND", "arguments": {"to": "a@example.com"}}]}),
    );
    let preparation = tools.prepare(&bridge).unwrap();
    assert!(matches!(preparation, ToolPreparation::Ready(_)));
    let batch: Value = serde_json::from_str(&tools.invoke(&bridge, &[]).await.unwrap()).unwrap();
    assert_eq!(batch["total_count"], 1);
    assert_eq!(batch["results"][0]["response"]["ok"], true);
    assert_eq!(
        batch["results"][0]["response"]["echo"]["to"],
        "a@example.com"
    );
    assert_eq!(hosted.executes.lock().unwrap().len(), 1);

    // A direct connector call is allowed when manage_connections is in the session.
    let direct: Value = serde_json::from_str(
        &tools
            .invoke(
                &call(
                    "connectors__gmail__SEND",
                    json!({"to": "direct@example.com"}),
                ),
                &[],
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(direct["response"]["ok"], true);
    assert_eq!(direct["account"], "work");
}

#[test]
fn portal_hosted_connectors_search_describe_execute_wire_contract() {
    let transport = Arc::new(QueueTransport::default());
    let client = PortalHostedConnectors::with_seams(
        "https://gateway.example",
        "https://portal.example",
        || Some("portal-token".to_owned()),
        transport.clone(),
    );
    // Search route.
    transport.push(
        200,
        json!({
            "results": [{"useCase": "mail", "tools": ["SEND"]}],
            "schemas": {"SEND": {"connector": "gmail", "description": "send mail", "inputSchema": {}}},
        }),
    );
    let search = client.search_connectors(&["mail".to_owned()]).unwrap();
    assert_eq!(search["schemas"]["SEND"]["connector"], "gmail");
    // Describe route asks for both vendor slug candidates and converts file inputs.
    transport.push(
        200,
        json!({
            "schemas": {
                "GMAIL_SEND": {
                    "description": "send mail",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"attachment": {"file_uploadable": true, "description": "File"}},
                    },
                },
            },
        }),
    );
    let described = client
        .describe_connectors(&["connectors__gmail__SEND".to_owned()])
        .unwrap();
    assert_eq!(
        described["tools"]["connectors__gmail__SEND"]["parameters"]["properties"]["attachment"],
        json!({"type": "string", "description": "File Pass a local file path."})
    );
    // Execute success, then TOOL_NOT_FOUND fallback to the literal slug, then structured failure.
    transport.push(200, json!({"result": {"data": {"id": "m1"}, "account": "work", "dataUse": {"requires": ["no_training"]}}}));
    transport.push(
        404,
        json!({"code": "TOOL_NOT_FOUND", "message": "missing", "family": "product"}),
    );
    transport.push(200, json!({"result": {"data": {"id": "m2"}}}));
    transport.push(
        409,
        json!({
            "code": "CONNECTION_REQUIRED",
            "message": "Connect Gmail",
            "connector": "gmail",
            "connectUrl": "https://connect.example/gmail",
            "connectionId": "ca_1",
            "hint": "connect it",
            "family": "product",
        }),
    );
    let payload = client
        .execute_connector_calls(&[
            json!({"name": "connectors__gmail__SEND", "arguments": {"to": "a"}}),
            json!({"name": "connectors__gmail__SEND", "arguments": {"to": "b"}}),
            json!({"name": "connectors__gmail__SEND", "arguments": {"to": "c"}}),
            json!({"name": "connectors__bad"}),
        ])
        .unwrap();
    assert_eq!(payload["total_count"], 4);
    assert_eq!(payload["success_count"], 2);
    assert_eq!(payload["error_count"], 2);
    assert_eq!(payload["results"][0]["response"], json!({"id": "m1"}));
    assert_eq!(payload["results"][0]["account"], "work");
    assert_eq!(payload["results"][0]["data_use"], json!(["no_training"]));
    assert_eq!(payload["results"][1]["response"], json!({"id": "m2"}));
    assert_eq!(
        payload["results"][2]["error"]["code"],
        "CONNECTION_REQUIRED"
    );
    assert_eq!(
        payload["results"][2]["error"]["connect_url"],
        "https://connect.example/gmail"
    );
    assert_eq!(payload["results"][2]["error"]["connection_id"], "ca_1");
    assert_eq!(payload["results"][2]["error"]["family"], "product");
    assert_eq!(payload["results"][3]["error"]["code"], "TOOL_NOT_FOUND");
    assert!(
        payload["results"][3]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Malformed connector tool name")
    );
    let requests = transport.requests();
    assert_eq!(requests.len(), 6);
    assert_eq!(
        requests[0].url,
        "https://gateway.example/v1/connectors/search"
    );
    assert_eq!(
        requests[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer portal-token")
    );
    assert_eq!(
        requests[0].body,
        Some(json!({"queries": [{"useCase": "mail"}]}))
    );
    assert_eq!(
        requests[1].url,
        "https://gateway.example/v1/connectors/schemas"
    );
    assert_eq!(
        requests[1].body,
        Some(json!({"tools": ["GMAIL_SEND", "SEND"]}))
    );
    assert_eq!(
        requests[2].url,
        "https://gateway.example/v1/connectors/execute"
    );
    assert_eq!(
        requests[2].body.as_ref().unwrap(),
        &json!({"call": {"connector": "gmail", "tool": "GMAIL_SEND", "arguments": {"to": "a"}}})
    );
    assert!(requests[2].headers.contains_key("Idempotency-Key"));
    assert_eq!(
        requests[4].body.as_ref().unwrap()["call"]["tool"],
        "SEND",
        "literal slug fallback after TOOL_NOT_FOUND"
    );

    // Auth failure maps to the sign_in_expired token.
    transport.push(
        401,
        json!({"error": {"code": "INVALID_TOKEN", "message": "expired"}}),
    );
    assert_eq!(
        client.search_connectors(&["mail".to_owned()]).unwrap_err(),
        "sign_in_expired"
    );
    // Missing bearer fails closed as not set up.
    let anonymous = PortalHostedConnectors::with_seams(
        "https://gateway.example",
        "https://portal.example",
        || None,
        transport.clone(),
    );
    assert_eq!(
        anonymous
            .search_connectors(&["mail".to_owned()])
            .unwrap_err(),
        "not_set_up"
    );
}

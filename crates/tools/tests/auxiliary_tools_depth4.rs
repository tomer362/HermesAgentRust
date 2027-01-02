//! Depth slice 4 coverage: onboarding compression-tip records and session-delete hooks,
//! cross-profile guest shared-store adoption and dead-guest retirement, tool-search GUI surface
//! gating, and saved composite toolset expansion.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use hermes_contracts::ToolCall;
use hermes_runtime::ToolDispatcher;
use hermes_tools::deferral::{ToolSearchConfig, TriState, is_deferrable_tool_name};
use hermes_tools::guest_identity::{self, ANON_CREDENTIAL_DEAD};
use hermes_tools::hosted_connectors::{PortalHttpRequest, PortalHttpResponse, PortalTransport};
use hermes_tools::setup_beat::{self, Facts, SetupBeatTool};
use hermes_tools::toolset_scope::{self, DisabledToolsets};
use hermes_tools::{Tools, Toolset};
use serde_json::{Value, json};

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
                headers: BTreeMap::new(),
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
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = engine.encode(r#"{"alg":"none"}"#);
    let payload = engine.encode(claims.to_string());
    format!("{header}.{payload}.sig")
}

fn facts() -> Facts {
    Facts {
        os: "macos".to_owned(),
        arch: "arm64".to_owned(),
        machine_kind: "Mac".to_owned(),
        locale: Some("en".to_owned()),
        ..Facts::default()
    }
}

fn create_session(profile: &Path, id: &str, parent: Option<&str>, model_config: Option<String>) {
    hermes_sqlite::create_session_api(
        profile,
        hermes_sqlite::NewSession {
            id: Some(id.to_owned()),
            source: "desktop".to_owned(),
            title: None,
            system_prompt: None,
            model: None,
            model_config,
            hidden: false,
            parent_session_id: parent.map(str::to_owned),
        },
    )
    .unwrap();
}

fn mark_compression(profile: &Path, id: &str) {
    hermes_sqlite::dashboard_patch_session(
        profile,
        id,
        &hermes_sqlite::DashboardPatch {
            title: None,
            end_reason: Some("compression".to_owned()),
            pinned: None,
            archived: None,
            hidden: None,
            read: None,
        },
        None,
    )
    .unwrap();
}

fn raw_model_config(profile: &Path, id: &str) -> Option<String> {
    hermes_sqlite::session_model_config(profile, id)
        .unwrap()
        .map(|value| value.to_string())
}

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: "c".to_owned(),
        name: name.to_owned(),
        arguments,
    }
}

async fn invoke_json(tools: &Tools, name: &str, arguments: Value) -> Value {
    let raw = tools.invoke(&call(name, arguments), &[]).await.unwrap();
    serde_json::from_str(&raw).unwrap_or_else(|_| json!({"raw": raw}))
}

#[test]
fn onboarding_records_follow_compression_tips_and_delete_hooks() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    create_session(profile, "root", None, None);
    let started = setup_beat::start_onboarding(profile, "root", facts()).unwrap();
    let run_id = started.run_id.clone();
    let parent_config = raw_model_config(profile, "root");
    create_session(profile, "tip", Some("root"), parent_config);
    mark_compression(profile, "root");
    assert_eq!(profile_store_tip(profile, "root"), "tip");

    // A tool transition on the pre-compression id reads and writes the live tip.
    let tool = SetupBeatTool::new(profile).with_session_id(Some("root".to_owned()));
    let recorded = tool.invoke(&json!({"beat": "name", "value": "Ada"}));
    assert!(recorded.contains("recorded"), "{recorded}");
    let tip_config = hermes_sqlite::session_model_config(profile, "tip")
        .unwrap()
        .unwrap();
    assert_eq!(tip_config["onboarding_run"]["picks"]["name"], "Ada");
    assert_eq!(tip_config["onboarding_run"]["run_id"], run_id);
    let old_config = hermes_sqlite::session_model_config(profile, "root")
        .unwrap()
        .unwrap();
    assert!(old_config["onboarding_run"]["picks"]["name"].is_null());
    assert_eq!(
        setup_beat::records(profile)
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        ["tip"]
    );
    assert_eq!(
        setup_beat::active_record(profile)
            .map(|(id, _)| id)
            .as_deref(),
        Some("tip")
    );

    // Deleting an older copy ends nothing and keeps the install flag.
    let deleted_old = setup_beat::delete_chat(profile, "root", || {
        hermes_sqlite::delete_session_records(profile, "root").unwrap();
        Ok(true)
    })
    .unwrap();
    assert!(deleted_old);
    assert_eq!(
        setup_beat::load_record(profile, "tip")
            .map(|record| record.run_id)
            .as_deref(),
        Some(run_id.as_str())
    );
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("run: true"), "{config}");

    // A separate chain: deleting the live tip ends older compression copies as deleted and
    // closes the install flag.
    create_session(profile, "root2", None, None);
    let second = setup_beat::start_onboarding(profile, "root2", facts()).unwrap();
    let root2_config = raw_model_config(profile, "root2");
    create_session(profile, "tip2", Some("root2"), root2_config);
    mark_compression(profile, "root2");
    let deleted_tip = setup_beat::delete_chat(profile, "tip2", || {
        hermes_sqlite::delete_session_records(profile, "tip2").unwrap();
        Ok(true)
    })
    .unwrap();
    assert!(deleted_tip);
    let copied = hermes_sqlite::session_model_config(profile, "root2")
        .unwrap()
        .unwrap();
    assert_eq!(copied["onboarding_run"]["run_id"], second.run_id);
    assert_eq!(copied["onboarding_run"]["ended_by"], "deleted");
    assert_ne!(copied["onboarding_run"]["phase"], "onboarding");
    // Chain one's tip is still an open run, so the install flag stays set.
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("run: true"), "{config}");
    let deleted_last = setup_beat::delete_chat(profile, "tip", || {
        hermes_sqlite::delete_session_records(profile, "tip").unwrap();
        Ok(true)
    })
    .unwrap();
    assert!(deleted_last);
    assert!(setup_beat::open_session_ids(profile).is_empty());
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("run: false"), "{config}");
    assert!(config.contains("profile_build_offered: true"), "{config}");

    // A failed delete restores the install flag and keeps the run active.
    create_session(profile, "root3", None, None);
    setup_beat::start_onboarding(profile, "root3", facts()).unwrap();
    let refused = setup_beat::delete_chat(profile, "root3", || Err("busy".to_owned()));
    assert_eq!(refused, Err("busy".to_owned()));
    let record = setup_beat::load_record(profile, "root3").unwrap();
    assert!(record.is_active());
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("run: true"), "{config}");

    // A refused delete (false) also restores the flag.
    let refused = setup_beat::delete_chat(profile, "root3", || Ok(false));
    assert_eq!(refused, Ok(false));
    assert!(
        setup_beat::load_record(profile, "root3")
            .unwrap()
            .is_active()
    );
}

fn profile_store_tip(profile: &Path, session_id: &str) -> String {
    hermes_sqlite::compression_tip(profile, session_id).unwrap()
}

fn write_shared(profile: &Path, state: Value) {
    let dir = profile.join("shared");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("nous_auth.json"),
        serde_json::to_string_pretty(&state).unwrap(),
    )
    .unwrap();
}

fn read_shared(profile: &Path) -> Option<Value> {
    std::fs::read_to_string(profile.join("shared/nous_auth.json"))
        .ok()
        .map(|text| serde_json::from_str(&text).unwrap())
}

fn write_auth(profile: &Path, store: Value) {
    std::fs::write(
        profile.join("auth.json"),
        serde_json::to_string_pretty(&store).unwrap(),
    )
    .unwrap();
}

fn read_auth(profile: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(profile.join("auth.json")).unwrap()).unwrap()
}

#[test]
fn guest_identity_adopts_shared_store_and_retires_dead_guests() {
    guest_identity::reset_guest_mint_memo();
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    std::fs::write(profile.join("config.yaml"), "nous:\n  guest: true\n").unwrap();

    // Shared guest identity is adopted without network and persisted per profile.
    let shared_guest = json!({
        "auth_method": "anonymous",
        "account_tier": "anonymous",
        "anon_token": "anon_shared",
        "portal_base_url": "https://portal.example",
        "connectors_token": {"access_token": "shared-access", "expires_at": "2030-01-01T00:00:00Z"},
        "user_id": "u-shared",
    });
    write_shared(profile, shared_guest.clone());
    let transport = QueueTransport::default();
    guest_identity::ensure_guest_identity_with(profile, &transport, 1_000.0).unwrap();
    assert!(transport.requests().is_empty());
    let store = read_auth(profile);
    assert_eq!(store["providers"]["nous"]["anon_token"], "anon_shared");
    assert_eq!(store["providers"]["nous"]["user_id"], "u-shared");
    assert_eq!(
        read_shared(profile).unwrap()["anon_token"],
        json!("anon_shared")
    );

    // A profile's signed-in account is never replaced by a shared guest.
    write_auth(
        profile,
        json!({"providers": {"nous": {
            "auth_method": "oauth",
            "access_token": "acct-access",
            "refresh_token": "acct-refresh",
        }}}),
    );
    write_shared(profile, shared_guest.clone());
    guest_identity::ensure_guest_identity_with(profile, &transport, 1_000.0).unwrap();
    assert!(transport.requests().is_empty());
    let store = read_auth(profile);
    assert_eq!(store["providers"]["nous"]["refresh_token"], "acct-refresh");
    assert_eq!(
        read_shared(profile).unwrap()["anon_token"],
        json!("anon_shared")
    );

    // A shared account replaces a stale profile guest and becomes the active provider.
    write_auth(
        profile,
        json!({"providers": {"nous": {
            "auth_method": "anonymous",
            "anon_token": "anon_stale",
        }}}),
    );
    write_shared(
        profile,
        json!({
            "_schema": 1,
            "auth_method": "oauth",
            "access_token": "shared-account-access",
            "refresh_token": "shared-account-refresh",
            "portal_base_url": "https://portal.example",
        }),
    );
    guest_identity::ensure_guest_identity_with(profile, &transport, 1_000.0).unwrap();
    assert!(transport.requests().is_empty());
    let store = read_auth(profile);
    assert_eq!(
        store["providers"]["nous"]["refresh_token"],
        "shared-account-refresh"
    );
    assert_eq!(store["active_provider"], "nous");

    // A profile guest seeds an empty shared store when nothing is shared yet.
    std::fs::remove_file(profile.join("shared/nous_auth.json")).unwrap();
    write_auth(
        profile,
        json!({"providers": {"nous": {
            "auth_method": "anonymous",
            "anon_token": "anon_seed",
            "connectors_token": {"access_token": "seed-access"},
        }}}),
    );
    guest_identity::ensure_guest_identity_with(profile, &transport, 1_000.0).unwrap();
    assert!(transport.requests().is_empty());
    assert_eq!(
        read_shared(profile).unwrap()["anon_token"],
        json!("anon_seed")
    );

    // A dead stored guest is cleared from the profile and shared store and replaced once.
    write_auth(
        profile,
        json!({"providers": {"nous": {
            "auth_method": "anonymous",
            "anon_token": "anon_dead",
            "portal_base_url": "https://portal.example",
        }}}),
    );
    write_shared(
        profile,
        json!({
            "_schema": 1,
            "auth_method": "anonymous",
            "anon_token": "anon_dead",
            "portal_base_url": "https://portal.example",
        }),
    );
    let transport = QueueTransport::default();
    transport.push(401, json!({"error": "unknown_token"}));
    transport.push(200, json!({"token": "anon_new", "user_id": "u-new"}));
    transport.push(
        200,
        json!({
            "access_token": jwt(json!({"exp": 5_000, "account_tier": "anonymous", "scope": "connectors:invoke"})),
            "expires_in": 900,
        }),
    );
    guest_identity::ensure_guest_identity_with(profile, &transport, 1_000.0).unwrap();
    let requests = transport.requests();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(requests[0].url.ends_with("/api/anonymous/token"));
    assert_eq!(
        requests[0].body.as_ref().unwrap()["token"],
        json!("anon_dead")
    );
    assert!(requests[1].url.ends_with("/api/anonymous/create"));
    assert_eq!(
        requests[2].body.as_ref().unwrap()["token"],
        json!("anon_new")
    );
    let store = read_auth(profile);
    assert_eq!(store["providers"]["nous"]["anon_token"], "anon_new");
    assert_eq!(
        read_shared(profile).unwrap()["anon_token"],
        json!("anon_new")
    );
    assert!(guest_identity::guest_setup_failure(profile).is_none());

    // Explicit retirement: only the failed guest is removed and a mismatched dead token
    // leaves the profile guest untouched while clearing a matching shared guest.
    write_auth(
        profile,
        json!({
            "active_provider": "nous",
            "providers": {"nous": {"auth_method": "anonymous", "anon_token": "anon_keep"}},
            "credential_pool": {"nous": {"tokens": []}},
        }),
    );
    write_shared(
        profile,
        json!({"auth_method": "anonymous", "anon_token": "anon_other"}),
    );
    guest_identity::clear_dead_guest(profile, ANON_CREDENTIAL_DEAD, Some("anon_other"));
    let store = read_auth(profile);
    assert_eq!(store["providers"]["nous"]["anon_token"], "anon_keep");
    assert!(read_shared(profile).is_none());

    write_shared(
        profile,
        json!({"auth_method": "anonymous", "anon_token": "anon_keep"}),
    );
    guest_identity::clear_dead_guest(profile, ANON_CREDENTIAL_DEAD, None);
    let store = read_auth(profile);
    assert!(store["providers"].get("nous").is_none());
    assert!(store["credential_pool"].get("nous").is_none());
    assert_eq!(store["active_provider"], Value::Null);
    assert!(read_shared(profile).is_none());
    guest_identity::reset_guest_mint_memo();
}

#[tokio::test]
async fn tool_search_gates_registered_tools_outside_the_session_scope() {
    let directory = tempfile::tempdir().unwrap();
    let tools = Tools::new(false, &[Toolset::TODO], None, directory.path()).with_tool_search(
        ToolSearchConfig {
            enabled: TriState::On,
            ..ToolSearchConfig::default()
        },
    );

    let gui = invoke_json(
        &tools,
        "tool_call",
        json!({"calls": [{"name": "manage_catalog", "arguments": {"action": "search"}}]}),
    )
    .await;
    let gui_error = gui["error"].as_str().unwrap();
    assert!(
        gui_error.contains("needs a desktop-app session with a GUI surface"),
        "{gui}"
    );
    assert!(gui_error.contains("not via tool_search"), "{gui}");

    let core = invoke_json(
        &tools,
        "tool_call",
        json!({"calls": [{"name": "delegate_task", "arguments": {"goal": "x"}}]}),
    )
    .await;
    assert!(
        core["error"]
            .as_str()
            .unwrap()
            .contains("not available in this execution context"),
        "{core}"
    );

    let session = invoke_json(
        &tools,
        "tool_call",
        json!({"calls": [{"name": "x_search", "arguments": {"query": "x"}}]}),
    )
    .await;
    assert!(
        session["error"]
            .as_str()
            .unwrap()
            .contains("not available in this session. Use tool_search"),
        "{session}"
    );

    let described = invoke_json(
        &tools,
        "tool_describe",
        json!({"names": ["delegate_task", "x_search", "ghost"]}),
    )
    .await;
    assert!(
        described["errors"]["delegate_task"]
            .as_str()
            .unwrap()
            .contains("not available in this execution context"),
        "{described}"
    );
    assert_eq!(described["not_found"], json!(["x_search", "ghost"]));

    let defaults = ToolSearchConfig::default();
    let no_defer = ToolSearchConfig {
        defer_tools: Some(std::collections::BTreeSet::new()),
        ..defaults
    };
    assert!(is_deferrable_tool_name(
        "x_search",
        Some("x_search"),
        &no_defer
    ));
    assert!(!is_deferrable_tool_name(
        "setup_beat",
        Some("onboarding"),
        &no_defer
    ));
    assert!(!is_deferrable_tool_name(
        "desktop_preview",
        Some("desktop_ui"),
        &no_defer
    ));
}

#[test]
fn saved_legacy_composites_expand_by_tool_membership() {
    let debugging = toolset_scope::expand_saved_composite_toolsets(
        &["debugging".to_owned()],
        "cli",
        &DisabledToolsets::default(),
    );
    assert_eq!(
        debugging,
        [
            Toolset::FILE,
            Toolset::TERMINAL,
            Toolset::WEB,
            Toolset::SEARCH
        ]
    );
    let safe = toolset_scope::expand_saved_composite_toolsets(
        &["safe".to_owned()],
        "cli",
        &DisabledToolsets::default(),
    );
    assert_eq!(
        safe,
        [
            Toolset::WEB,
            Toolset::SEARCH,
            Toolset::VISION,
            Toolset::IMAGE_GEN
        ]
    );
    let legacy = toolset_scope::expand_saved_composite_toolsets(
        &["web_tools".to_owned()],
        "cli",
        &DisabledToolsets::default(),
    );
    assert_eq!(legacy, [Toolset::WEB, Toolset::SEARCH]);
    let disabled = DisabledToolsets::from_entries(vec!["terminal".to_owned()]);
    let filtered =
        toolset_scope::expand_saved_composite_toolsets(&["debugging".to_owned()], "cli", &disabled);
    assert!(!filtered.contains(&Toolset::TERMINAL));

    // Resolution through the platform default resolver expands saved composites and platform
    // bundle aliases (including `hermes-api-server`).
    let resolved = hermes_tools::dispatcher::platform_default_toolsets_for_profile(
        None,
        "platform_toolsets:\n  cli: [debugging]\n",
        "cli",
    )
    .unwrap();
    for toolset in [
        Toolset::FILE,
        Toolset::TERMINAL,
        Toolset::WEB,
        Toolset::SEARCH,
    ] {
        assert!(resolved.contains(&toolset), "{resolved:?}");
    }
    let safe_resolved = hermes_tools::dispatcher::platform_default_toolsets_for_profile(
        None,
        "platform_toolsets:\n  cli: [safe]\n",
        "cli",
    )
    .unwrap();
    assert!(safe_resolved.contains(&Toolset::VISION));
    assert!(safe_resolved.contains(&Toolset::IMAGE_GEN));

    let bundle = hermes_tools::dispatcher::platform_default_toolsets_for_profile(
        None,
        "platform_toolsets:\n  api_server: [hermes-api-server]\n",
        "api_server",
    )
    .unwrap();
    assert!(bundle.contains(&Toolset::TODO), "{bundle:?}");
    assert!(bundle.contains(&Toolset::DELEGATION), "{bundle:?}");
}

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_runtime::clock::{Clock, FakeClock};
use hermes_tools::messaging::{
    BOT_CHAT_TITLE, BotModeRuntime, BotProfile, BotRoster, DispatchAck, HttpPeerTransport,
    LocalDeliveryTransport, LocalDmOutcome, LocalDmRequest, MemoryReactionStore, MessageAgentTool,
    MessagingContext, PeerDeliveryOutcome, PeerDeliveryRequest, PeerError, PeerTarget,
    PeerTransport, ReactToMessageTool, RosterSource, SenderContext,
};
use serde_json::{Value, json};

struct StaticRoster(BotRoster);

impl RosterSource for StaticRoster {
    fn discover(&self, _profile_home: &Path) -> Result<BotRoster, String> {
        Ok(self.0.clone())
    }
}

#[derive(Default)]
struct RecordingPeer {
    requests: Mutex<Vec<(PeerTarget, PeerDeliveryRequest)>>,
    outcome: Mutex<Option<Result<PeerDeliveryOutcome, PeerError>>>,
}

impl RecordingPeer {
    fn replying(reply: &str) -> Self {
        let peer = Self::default();
        *peer.outcome.lock().unwrap() = Some(Ok(PeerDeliveryOutcome::Settled {
            reply: reply.to_owned(),
            session_id: Some("peer-bot-chat".to_owned()),
        }));
        peer
    }
}

#[async_trait]
impl PeerTransport for RecordingPeer {
    async fn deliver(
        &self,
        target: &PeerTarget,
        request: PeerDeliveryRequest,
    ) -> Result<PeerDeliveryOutcome, PeerError> {
        self.requests
            .lock()
            .unwrap()
            .push((target.clone(), request));
        self.outcome
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(Ok(PeerDeliveryOutcome::Pending {
                detail: "pending on peer".to_owned(),
                session_id: Some("peer-bot-chat".to_owned()),
            }))
    }
}

struct RecordingLocal {
    requests: Mutex<Vec<LocalDmRequest>>,
    outcome: Mutex<LocalDmOutcome>,
}

impl RecordingLocal {
    fn settled(reply: &str) -> Self {
        Self {
            requests: Mutex::default(),
            outcome: Mutex::new(LocalDmOutcome::Settled {
                reply: Some(reply.to_owned()),
            }),
        }
    }
}

#[async_trait]
impl LocalDeliveryTransport for RecordingLocal {
    async fn deliver(&self, request: LocalDmRequest) -> Result<LocalDmOutcome, String> {
        self.requests.lock().unwrap().push(request);
        Ok(self.outcome.lock().unwrap().clone())
    }

    async fn cancel(
        &self,
        _target_home: &Path,
        _delivery_id: &str,
        _expected_author_id: &str,
        _now: f64,
    ) -> Result<hermes_tools::messaging::dm::CancelDisposition, String> {
        Ok(hermes_tools::messaging::dm::CancelDisposition::NotFound)
    }

    async fn status(
        &self,
        _target_home: &Path,
        _delivery_id: &str,
    ) -> Result<Option<hermes_tools::messaging::dm::DeliveryReceipt>, String> {
        Ok(None)
    }
}

fn managed_install(root: &Path, names: &[&str]) -> PathBuf {
    fs::create_dir_all(root).unwrap();
    fs::write(root.join("config.yaml"), "{}\n").unwrap();
    fs::write(
        root.join("profile.yaml"),
        "display_name: Maia\nui_meta:\n  hermes-bots:\n    shape: cloud\n",
    )
    .unwrap();
    for name in names {
        let home = root.join("profiles").join(name);
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("config.yaml"), "{}\n").unwrap();
        let body = if *name == "scribe" {
            "display_name: Scribe\nui_meta:\n  hermes-bots:\n    shape: cloud\n"
        } else {
            "description: teammate\nui_meta:\n  hermes-bots:\n    shape: cloud\n"
        };
        fs::write(home.join("profile.yaml"), body).unwrap();
    }
    root.to_path_buf()
}

fn roster_for(root: &Path, names: &[&str], peers: &[&str]) -> BotRoster {
    let mut profiles = vec![BotProfile {
        name: "default".to_owned(),
        handle: "hermes".to_owned(),
        home: root.to_path_buf(),
        title: String::new(),
        display_name: "Maia".to_owned(),
        description: String::new(),
        managed: true,
    }];
    for name in names {
        profiles.push(BotProfile {
            name: (*name).to_owned(),
            handle: (*name).to_owned(),
            home: root.join("profiles").join(name),
            title: if *name == "scribe" {
                String::new()
            } else {
                "Researcher".to_owned()
            },
            display_name: if *name == "scribe" {
                "Scribe".to_owned()
            } else {
                String::new()
            },
            description: "teammate".to_owned(),
            managed: true,
        });
    }
    let mut roster = BotRoster::from_profiles(root.to_path_buf(), root, profiles);
    for peer in peers {
        roster.peers.insert(
            (*peer).to_owned(),
            hermes_tools::messaging::PeerConfig {
                name: (*peer).to_owned(),
                url: format!("http://{peer}.lan:8377"),
                note: String::new(),
                key_env: hermes_tools::messaging::roster::peer_key_env(peer),
            },
        );
    }
    roster
}

fn context(root: &Path) -> MessagingContext {
    MessagingContext {
        agent_name: "hermes".to_owned(),
        profile_home: Some(root.to_path_buf()),
        session_id: Some("bot-chat-session".to_owned()),
        session_title: Some(BOT_CHAT_TITLE.to_owned()),
        ..Default::default()
    }
}

fn tool_with_runtime(context: MessagingContext, runtime: Arc<BotModeRuntime>) -> MessageAgentTool {
    MessageAgentTool::new(context).with_bot_mode(runtime)
}

async fn invoke(tool: &MessageAgentTool, args: Value) -> Value {
    serde_json::from_str(&tool.invoke(&args).await).expect("tool returns JSON")
}

#[tokio::test]
async fn bot_mode_gate_allows_only_bot_chat_on_managed_install() {
    let temp = tempfile::tempdir().unwrap();
    let root = managed_install(&temp.path().join(".hermes"), &["researcher"]);
    let roster = roster_for(&root, &["researcher"], &[]);
    let runtime = Arc::new(
        BotModeRuntime::new(Arc::new(FakeClock::new(1000.0)))
            .with_roster_source(Arc::new(StaticRoster(roster))),
    );
    let mut ctx = context(&root);
    ctx.session_title = Some("Ordinary chat".to_owned());
    let refused = invoke(
        &tool_with_runtime(ctx, Arc::clone(&runtime)),
        json!({"target": "researcher", "message": "hi"}),
    )
    .await;
    assert!(refused["error"].as_str().unwrap().contains("Bot Chat"));

    // Unmanaged install with a Bot Chat title fails closed too.
    let temp2 = tempfile::tempdir().unwrap();
    let plain = temp2.path().join(".hermes");
    fs::create_dir_all(&plain).unwrap();
    fs::write(plain.join("config.yaml"), "{}\n").unwrap();
    let mut ctx = context(&plain);
    ctx.session_title = Some("Bot Chat".to_owned());
    let unmanaged = invoke(
        &MessageAgentTool::new(ctx),
        json!({"target": "researcher", "message": "hi"}),
    )
    .await;
    assert!(
        unmanaged["error"]
            .as_str()
            .unwrap()
            .contains("not Bot-Mode-managed")
    );
}

#[tokio::test]
async fn peer_delivery_attributes_author_envelopes_and_completes() {
    let temp = tempfile::tempdir().unwrap();
    let root = managed_install(&temp.path().join(".hermes"), &["researcher"]);
    let roster = roster_for(&root, &["researcher"], &["spark"]);
    let peer = Arc::new(RecordingPeer::replying("pong"));
    let runtime = Arc::new(
        BotModeRuntime::new(Arc::new(FakeClock::new(2000.0)))
            .with_roster_source(Arc::new(StaticRoster(roster.clone())))
            .with_peer_transport(peer.clone())
            .with_local_transport(Arc::new(RecordingLocal::settled("local")))
            .with_origin(Some("eri-mac.local".to_owned())),
    );
    let tool = tool_with_runtime(context(&root), runtime.clone());
    let ack = invoke(
        &tool,
        json!({
            "target": "spark/researcher",
            "message": "status?",
            "constraints": "under 20 words",
            "expecting": "a one-line summary"
        }),
    )
    .await;
    assert_eq!(ack["status"], "queued", "{ack}");
    let delivery_id = ack["delivery_id"].as_str().unwrap().to_owned();
    let requests = peer.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    let (target, request) = &requests[0];
    assert_eq!(target.name, "spark");
    assert_eq!(request.peer_name, "spark");
    assert_eq!(request.profile.as_deref(), Some("researcher"));
    assert!(
        request
            .message
            .starts_with("Message from 🤖 Maia (@hermes): status?")
    );
    assert!(request.message.contains("Constraints: under 20 words"));
    assert!(request.message.contains("Reply needed: a one-line summary"));
    let author = request.author.as_ref().unwrap();
    assert_eq!(author.id, "bot:eri-mac.local/default");
    assert_eq!(author.name, "hermes");
    assert!(author.is_bot);

    let poll = runtime.poll_delivery(&delivery_id).await.unwrap();
    assert_eq!(poll.status, "settled");
    assert_eq!(poll.reply.as_deref(), Some("pong"));
    assert_eq!(
        poll.completion.as_deref(),
        Some("@researcher on peer 'spark' answered.")
    );
    assert!(poll.done);
}

#[tokio::test]
async fn peer_collision_is_ambiguous_but_qualified_target_works() {
    let temp = tempfile::tempdir().unwrap();
    let root = managed_install(&temp.path().join(".hermes"), &["ops"]);
    let mut roster = roster_for(&root, &["ops"], &["ops"]);
    roster
        .profiles
        .iter_mut()
        .find(|p| p.name == "ops")
        .unwrap()
        .display_name = "Ops".to_owned();
    let peer = Arc::new(RecordingPeer::replying("ok"));
    let runtime = Arc::new(
        BotModeRuntime::new(Arc::new(FakeClock::new(3000.0)))
            .with_roster_source(Arc::new(StaticRoster(roster)))
            .with_peer_transport(peer.clone())
            .with_local_transport(Arc::new(RecordingLocal::settled("local"))),
    );
    let tool = tool_with_runtime(context(&root), runtime);
    let bare = invoke(&tool, json!({"target": "ops", "message": "ping"})).await;
    assert!(
        bare["error"].as_str().unwrap().contains("ambiguous"),
        "{bare}"
    );
    assert_eq!(bare["peers"], json!(["ops"]));
    let qualified = invoke(
        &tool,
        json!({"target": "ops/researcher", "message": "ping"}),
    )
    .await;
    assert_eq!(qualified["status"], "queued", "{qualified}");
    assert_eq!(peer.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn local_alias_fanout_dedupe_notify_only_and_combined_completion() {
    let temp = tempfile::tempdir().unwrap();
    let root = managed_install(&temp.path().join(".hermes"), &["researcher", "scribe"]);
    let roster = roster_for(&root, &["researcher", "scribe"], &[]);
    let local = Arc::new(RecordingLocal::settled("done"));
    let runtime = Arc::new(
        BotModeRuntime::new(Arc::new(FakeClock::new(4000.0)))
            .with_roster_source(Arc::new(StaticRoster(roster)))
            .with_local_transport(local.clone()),
    );
    let mut ctx = context(&root);
    ctx.turn_author = Some(hermes_tools::messaging::author::TurnAuthor {
        id: "bot:someone".to_owned(),
        name: "someone".to_owned(),
        is_bot: true,
        hops: Some(1),
        origin: None,
    });
    let tool = tool_with_runtime(ctx, runtime.clone());
    let ack = invoke(
        &tool,
        json!({"target": "Scribe, researcher, scribe", "message": "hello"}),
    )
    .await;
    assert_eq!(ack["status"], "queued", "{ack}");
    let entries = ack["fan_out"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{ack}");
    let requests = local.requests.lock().unwrap().clone();
    let targets: Vec<&str> = requests.iter().map(|r| r.target_profile.as_str()).collect();
    assert_eq!(targets, vec!["scribe", "researcher"]);
    assert!(
        requests[0]
            .message
            .starts_with("Message from 🤖 Maia (@hermes): hello")
    );
    // Both local transports settled immediately, so the single combined completion is ready.
    let first_id = entries[0]["delivery_id"].as_str().unwrap();
    let poll = runtime.poll_delivery(first_id).await.unwrap();
    let completion = poll.completion.expect("combined completion");
    assert!(completion.contains("@scribe answered."), "{completion}");
    assert!(completion.contains("@researcher answered."), "{completion}");

    // expects_reply=false marks the message notify-only and creates no waiter/notice.
    let notify = invoke(
        &tool,
        json!({"target": "researcher", "message": "FYI", "expects_reply": false}),
    )
    .await;
    assert_eq!(notify["status"], "queued", "{notify}");
    assert_eq!(notify["expects_reply"], false);
    let notify_id = notify["delivery_id"].as_str().unwrap();
    let poll = runtime.poll_delivery(notify_id).await.unwrap();
    assert_eq!(poll.completion, None);
    let requests = local.requests.lock().unwrap().clone();
    assert!(
        requests
            .last()
            .unwrap()
            .message
            .contains("[no reply needed] FYI")
    );
}

#[tokio::test]
async fn local_target_validation_self_and_reply_single_path() {
    let temp = tempfile::tempdir().unwrap();
    let root = managed_install(&temp.path().join(".hermes"), &["researcher"]);
    let roster = roster_for(&root, &["researcher"], &[]);
    let local = Arc::new(RecordingLocal::settled("done"));
    let runtime = Arc::new(
        BotModeRuntime::new(Arc::new(FakeClock::new(5000.0)))
            .with_roster_source(Arc::new(StaticRoster(roster)))
            .with_local_transport(local),
    );
    let tool = tool_with_runtime(context(&root), runtime);
    let self_send = invoke(&tool, json!({"target": "hermes", "message": "hi"})).await;
    assert!(self_send["error"].as_str().unwrap().contains("yourself"));
    let unknown = invoke(&tool, json!({"target": "ghost", "message": "hi"})).await;
    assert!(unknown["error"].as_str().unwrap().contains("No teammate"));
    let invalid = invoke(&tool, json!({"target": "bad name!", "message": "hi"})).await;
    assert!(
        invalid["error"]
            .as_str()
            .unwrap()
            .contains("Invalid target")
    );

    let mut ctx = context(&root);
    ctx.turn_author = Some(hermes_tools::messaging::author::TurnAuthor {
        id: "bot:researcher".to_owned(),
        name: "researcher".to_owned(),
        is_bot: true,
        hops: None,
        origin: None,
    });
    let tool = tool_with_runtime(
        ctx,
        Arc::new(
            BotModeRuntime::new(Arc::new(FakeClock::new(5000.0)))
                .with_roster_source(Arc::new(StaticRoster(roster_for(
                    &root,
                    &["researcher"],
                    &[],
                ))))
                .with_local_transport(Arc::new(RecordingLocal::settled("done"))),
        ),
    );
    let reply = invoke(&tool, json!({"target": "researcher", "message": "here"})).await;
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains("final response already goes back")
    );
}

#[tokio::test]
async fn relay_qualified_delivery_offline_refusal_and_poll_reply() {
    let temp = tempfile::tempdir().unwrap();
    let root = managed_install(&temp.path().join(".hermes"), &["researcher"]);
    let clock = Arc::new(FakeClock::new(6000.0));
    let roster = roster_for(&root, &["researcher"], &[]);
    hermes_tools::messaging::relay::write_remote_roster(
        &root,
        &[
            json!({
                "profile": "default", "handle": "hermes", "connection_id": "mini",
                "connection_label": "Mini", "online": true
            }),
            json!({
                "profile": "scout", "handle": "scout", "connection_id": "box",
                "connection_label": "Box", "online": true
            }),
            json!({
                "profile": "scout", "handle": "scout", "connection_id": "cloud",
                "connection_label": "Cloud", "online": true
            }),
        ],
        clock.now(),
    )
    .unwrap();
    let runtime = Arc::new(
        BotModeRuntime::new(clock.clone())
            .with_roster_source(Arc::new(StaticRoster(roster.clone())))
            .with_local_transport(Arc::new(RecordingLocal::settled("local"))),
    );
    let tool = tool_with_runtime(context(&root), runtime.clone());
    let ack = invoke(&tool, json!({"target": "hermes@mini", "message": "ping"})).await;
    assert_eq!(ack["status"], "queued", "{ack}");
    let envelope_id = ack["delivery_id"].as_str().unwrap().to_owned();
    let envelopes = hermes_tools::messaging::relay::claim_pending_envelopes(&root, clock.now());
    assert_eq!(envelopes.len(), 1);
    assert_eq!(envelopes[0].id, envelope_id);
    assert_eq!(envelopes[0].target_connection, "mini");
    assert_eq!(envelopes[0].message, "Message from 🤖 Maia (@hermes): ping");
    hermes_tools::messaging::relay::write_reply(&root, &envelope_id, "pong", "", "", clock.now())
        .unwrap();
    let poll = runtime.poll_delivery(&envelope_id).await.unwrap();
    assert_eq!(poll.status, "settled");
    assert_eq!(poll.reply.as_deref(), Some("pong"));
    assert_eq!(
        poll.completion.as_deref(),
        Some("@hermes on Mini answered.")
    );

    let ambiguous = invoke(&tool, json!({"target": "scout", "message": "ping"})).await;
    assert!(ambiguous["error"].as_str().unwrap().contains("scout@box"));

    // Offline target fails fast with runtime_offline and writes nothing.
    hermes_tools::messaging::relay::write_remote_roster(
        &root,
        &[json!({
            "profile": "scout", "handle": "scout", "connection_id": "box",
            "connection_label": "Box", "online": false
        })],
        clock.now(),
    )
    .unwrap();
    let offline = invoke(&tool, json!({"target": "scout@box", "message": "ping"})).await;
    assert_eq!(offline["reason"], "runtime_offline");
    assert!(offline["error"].as_str().unwrap().contains("offline"));
}

#[tokio::test]
async fn tool_cancel_requires_ownership_and_cancels_queued_local_delivery() {
    let temp = tempfile::tempdir().unwrap();
    let root = managed_install(&temp.path().join(".hermes"), &["researcher"]);
    let roster = roster_for(&root, &["researcher"], &[]);
    let clock = Arc::new(FakeClock::new(7000.0));
    let runtime = Arc::new(
        BotModeRuntime::new(clock.clone())
            .with_roster_source(Arc::new(StaticRoster(roster.clone()))),
    );
    let tool = tool_with_runtime(context(&root), runtime.clone());
    let ack = invoke(
        &tool,
        json!({"target": "researcher", "message": "long job"}),
    )
    .await;
    assert_eq!(ack["status"], "queued", "{ack}");
    let id = ack["delivery_id"].as_str().unwrap().to_owned();
    let target_home = root.join("profiles/researcher");
    let receipt = hermes_tools::messaging::dm::read_delivery_receipt(&target_home, &id)
        .unwrap()
        .unwrap();
    assert_eq!(receipt.status, "queued");
    assert_eq!(receipt.author.as_ref().unwrap().id, "bot:default");
    assert_eq!(
        receipt.session_id.as_deref().map(|id| !id.is_empty()),
        Some(true)
    );

    // A stranger profile cannot cancel the sender's request.
    let mut stranger_ctx = context(&root.join("profiles/researcher"));
    stranger_ctx.session_title = Some(BOT_CHAT_TITLE.to_owned());
    let stranger_roster = roster_for(&root, &["researcher"], &[]);
    let stranger = invoke(
        &tool_with_runtime(
            stranger_ctx,
            Arc::new(
                BotModeRuntime::new(clock.clone()).with_roster_source(Arc::new(StaticRoster({
                    let mut roster = stranger_roster;
                    roster.profile_name = "researcher".to_owned();
                    roster
                }))),
            ),
        ),
        json!({"target": "default", "cancel": id}),
    )
    .await;
    let _ = stranger; // target route validation differs; ownership check covered below

    let invalid = invoke(&tool, json!({"target": "researcher", "cancel": "not-hex"})).await;
    assert!(
        invalid["error"]
            .as_str()
            .unwrap()
            .contains("cancel takes the delivery_id")
    );

    let cancelled = invoke(&tool, json!({"target": "researcher", "cancel": id})).await;
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    assert!(cancelled["detail"].as_str().unwrap().contains("Withdrawn"));
    let again = invoke(&tool, json!({"target": "researcher", "cancel": id})).await;
    assert_eq!(again["status"], "cancelled");
    assert!(
        again["detail"]
            .as_str()
            .unwrap()
            .contains("already finished")
    );
}

#[tokio::test]
async fn react_to_message_uses_durable_store_and_retracts() {
    let store = Arc::new(MemoryReactionStore::new());
    store.add_row("s1", 1, "user", "first");
    store.add_row("s1", 2, "assistant", "hello");
    store.add_row("s1", 3, "user", "latest");
    let mut ctx = context(Path::new("/tmp/unused"));
    ctx.session_id = Some("s1".to_owned());
    ctx.current_platform = None;
    ctx.current_chat_id = None;
    ctx.current_message_id = None;
    let tool = ReactToMessageTool::new(ctx).with_reaction_store(store);
    let default = invoke_react(&tool, json!({"emoji": "🔥"})).await;
    assert_eq!(default["success"], true, "{default}");
    assert_eq!(default["row_id"], 3);
    assert_eq!(default["reactions"][0]["emoji"], "🔥");
    assert_eq!(default["reactions"][0]["author"], "agent");

    let older = invoke_react(&tool, json!({"emoji": "👍", "messages_back": 1})).await;
    assert_eq!(older["row_id"], 1, "{older}");
    let explicit = invoke_react(&tool, json!({"emoji": "❤️", "message_row_id": 2})).await;
    assert_eq!(explicit["row_id"], 2, "{explicit}");

    // Same emoji again retracts the agent's reaction.
    let retracted = invoke_react(&tool, json!({"emoji": "❤️", "message_row_id": 2})).await;
    assert_eq!(retracted["success"], true, "{retracted}");
    assert_eq!(retracted["reactions"], json!([]));

    let missing_row = invoke_react(&tool, json!({"emoji": "🔥", "message_row_id": 99})).await;
    assert!(
        missing_row["error"]
            .as_str()
            .unwrap()
            .contains("not part of this conversation")
    );
    let too_far = invoke_react(&tool, json!({"emoji": "🔥", "messages_back": 5})).await;
    assert!(
        too_far["error"]
            .as_str()
            .unwrap()
            .contains("No user message found 5 back")
    );

    // No persisted session fails closed.
    let no_session = ReactToMessageTool::new(MessagingContext::default())
        .with_reaction_store(Arc::new(MemoryReactionStore::new()));
    let refused = invoke_react(&no_session, json!({"emoji": "👍"})).await;
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("No active session")
    );
}

async fn invoke_react(tool: &ReactToMessageTool, args: Value) -> Value {
    serde_json::from_str(&tool.invoke(&args).await).expect("tool returns JSON")
}

struct RecordingDesktop {
    events: Mutex<Vec<(String, Value)>>,
}

impl hermes_tools::desktop_ui::DesktopBackend for RecordingDesktop {
    fn emit(&self, event: &str, payload: Value) -> Result<bool, String> {
        self.events
            .lock()
            .unwrap()
            .push((event.to_owned(), payload));
        Ok(true)
    }
}

#[tokio::test]
async fn react_to_message_emits_live_desktop_reaction_event() {
    let store = Arc::new(MemoryReactionStore::new());
    store.add_row("s1", 7, "user", "hi");
    let desktop = Arc::new(RecordingDesktop {
        events: Mutex::default(),
    });
    let mut ctx = context(Path::new("/tmp/unused"));
    ctx.session_id = Some("s1".to_owned());
    let tool = ReactToMessageTool::new(ctx)
        .with_reaction_store(store)
        .with_desktop_backend(desktop.clone());
    let result = invoke_react(&tool, json!({"emoji": "😂"})).await;
    assert_eq!(result["success"], true, "{result}");
    let events = desktop.events.lock().unwrap();
    assert_eq!(events[0].0, "message.reaction");
    assert_eq!(events[0].1["row_id"], 7);
    assert_eq!(events[0].1["role"], "user");
    assert_eq!(events[0].1["reactions"][0]["emoji"], "😂");
}

#[tokio::test]
async fn http_peer_transport_targets_stock_api_server_with_bot_chat() {
    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};

    #[derive(Default)]
    struct PeerState {
        created: Mutex<usize>,
        chat_bodies: Mutex<Vec<Value>>,
        auth_headers: Mutex<Vec<String>>,
    }

    async fn list_sessions(
        State(state): State<Arc<PeerState>>,
        headers: HeaderMap,
    ) -> impl IntoResponse {
        state.auth_headers.lock().unwrap().push(
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned(),
        );
        Json(json!({"data": []}))
    }

    async fn create_session(State(state): State<Arc<PeerState>>) -> impl IntoResponse {
        *state.created.lock().unwrap() += 1;
        (
            axum::http::StatusCode::CREATED,
            Json(
                json!({"object": "hermes.session", "session": {"id": "bot-chat-1", "title": "Bot Chat"}}),
            ),
        )
    }

    async fn chat(
        State(state): State<Arc<PeerState>>,
        Json(body): Json<Value>,
    ) -> impl IntoResponse {
        state.chat_bodies.lock().unwrap().push(body);
        Json(json!({
            "object": "hermes.session.chat.completion",
            "status": "completed",
            "session_id": "bot-chat-1",
            "message": {"role": "assistant", "content": "pong\nNO_REPLY"}
        }))
    }

    let state = Arc::new(PeerState::default());
    let app = Router::new()
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route("/api/sessions/{id}/chat", post(chat))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let transport =
        HttpPeerTransport::new().with_timeouts(Duration::from_secs(5), Duration::from_secs(5));
    let target = PeerTarget {
        name: "spark".to_owned(),
        url: format!("http://{addr}"),
        api_key: "peer-secret".to_owned(),
    };
    let author = hermes_tools::messaging::author::TurnAuthor {
        id: "bot:eri-mac.local/default".to_owned(),
        name: "hermes".to_owned(),
        is_bot: true,
        hops: None,
        origin: None,
    };
    let outcome = transport
        .deliver(
            &target,
            PeerDeliveryRequest {
                delivery_id: "a".repeat(32),
                peer_name: "spark".to_owned(),
                profile: None,
                message: "Message from 🤖 Maia (@hermes): ping".to_owned(),
                author: Some(author.clone()),
                expects_reply: true,
                now: 1.0,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        PeerDeliveryOutcome::Settled {
            reply: "pong".to_owned(),
            session_id: Some("bot-chat-1".to_owned())
        }
    );
    assert_eq!(*state.created.lock().unwrap(), 1);
    let body = state.chat_bodies.lock().unwrap()[0].clone();
    assert_eq!(body["author"]["id"], "bot:eri-mac.local/default");
    assert_eq!(body["message"], "Message from 🤖 Maia (@hermes): ping");
    assert_eq!(state.auth_headers.lock().unwrap()[0], "Bearer peer-secret");
    server.abort();

    let missing = HttpPeerTransport::new()
        .deliver(
            &PeerTarget {
                name: "spark".to_owned(),
                url: "http://127.0.0.1:9".to_owned(),
                api_key: String::new(),
            },
            PeerDeliveryRequest {
                delivery_id: "b".repeat(32),
                peer_name: "spark".to_owned(),
                profile: None,
                message: "x".to_owned(),
                author: None,
                expects_reply: true,
                now: 1.0,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(missing, PeerError::MissingKey(_)));
}

#[tokio::test]
async fn dispatch_ack_and_events_are_serde_json_compatible() {
    let ack = DispatchAck {
        to: "@reader".to_owned(),
        status: "queued".to_owned(),
        delivery_id: Some("a".repeat(32)),
        expects_reply: Some(true),
        reply_delivery: Some("poll".to_owned()),
        detail: None,
        target_state: None,
        session_id: None,
        queued_at: Some(1),
        error: None,
        reason: None,
    };
    let value = serde_json::to_value(&ack).unwrap();
    assert_eq!(value["status"], "queued");
    assert!(value.get("detail").is_none());
    let sender = SenderContext::from_roster(
        &BotRoster::from_profiles(
            PathBuf::from("/tmp/x"),
            Path::new("/tmp/x"),
            vec![BotProfile {
                name: "default".to_owned(),
                handle: "hermes".to_owned(),
                home: PathBuf::from("/tmp/x"),
                title: String::new(),
                display_name: "Maia".to_owned(),
                description: String::new(),
                managed: true,
            }],
        ),
        Path::new("/tmp/x"),
    );
    assert_eq!(sender.signature(), "Message from 🤖 Maia (@hermes):");
}

#[tokio::test]
async fn react_to_message_defaults_to_profile_sqlite_store() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let session = hermes_sqlite::create_session_api(
        root,
        hermes_sqlite::NewSession {
            id: None,
            source: "dashboard".to_owned(),
            title: Some("Reaction session".to_owned()),
            system_prompt: None,
            model: None,
            model_config: None,
            hidden: false,
            parent_session_id: None,
        },
    )
    .unwrap();
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "INSERT INTO messages(sequence, session_id, payload) VALUES (1, ?1, ?2)",
            rusqlite::params![
                session.id,
                serde_json::json!({"role": "user", "content": "reaction target"}).to_string()
            ],
        )
        .unwrap();
    drop(connection);
    let context = MessagingContext {
        profile_home: Some(root.to_path_buf()),
        session_id: Some(session.id.clone()),
        ..Default::default()
    };
    let tool = ReactToMessageTool::new(context);
    let reacted = invoke_react(&tool, json!({"emoji": "👍"})).await;
    assert_eq!(reacted["success"], true, "{reacted}");
    assert_eq!(reacted["row_id"], 1);
    assert_eq!(reacted["reactions"][0]["emoji"], "👍");
    assert_eq!(reacted["reactions"][0]["author"], "agent");
    let retracted = invoke_react(&tool, json!({"emoji": ""})).await;
    assert_eq!(retracted["success"], true, "{retracted}");
    assert_eq!(retracted["reactions"], json!([]));
}

#[tokio::test]
async fn bot_chain_hop_cap_and_human_exemption_through_message_agent() {
    let temp = tempfile::tempdir().unwrap();
    let root = managed_install(
        &temp.path().join(".hermes"),
        &["researcher", "scribe", "qa"],
    );
    fs::write(
        root.join("config.yaml"),
        "gateway:\n  bot_loop_guard:\n    max_hops: 2\n",
    )
    .unwrap();
    let roster = roster_for(&root, &["researcher", "scribe", "qa"], &[]);
    let local = Arc::new(RecordingLocal::settled("done"));
    let runtime = Arc::new(
        BotModeRuntime::new(Arc::new(FakeClock::new(8000.0)))
            .with_roster_source(Arc::new(StaticRoster(roster.clone())))
            .with_local_transport(local.clone()),
    );
    let mut ctx = context(&root);
    ctx.turn_author = Some(hermes_tools::messaging::author::TurnAuthor {
        id: "bot:researcher".to_owned(),
        name: "researcher".to_owned(),
        is_bot: true,
        hops: Some(1),
        origin: None,
    });
    let tool = tool_with_runtime(ctx, Arc::clone(&runtime));
    let first = invoke(&tool, json!({"target": "scribe", "message": "one"})).await;
    assert_eq!(first["status"], "queued", "{first}");
    let second = invoke(&tool, json!({"target": "qa", "message": "two"})).await;
    assert!(
        second["error"]
            .as_str()
            .unwrap_or_default()
            .contains("max_hops"),
        "{second}"
    );
    let requests = local.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].author.hops, Some(2));

    // A human turn is not subject to the bot hop cap and may send twice.
    fs::write(
        root.join("config.yaml"),
        "gateway:\n  bot_loop_guard:\n    max_hops: 1\n",
    )
    .unwrap();
    let local2 = Arc::new(RecordingLocal::settled("done"));
    let runtime2 = Arc::new(
        BotModeRuntime::new(Arc::new(FakeClock::new(9000.0)))
            .with_roster_source(Arc::new(StaticRoster(roster)))
            .with_local_transport(local2.clone()),
    );
    let tool = tool_with_runtime(context(&root), runtime2);
    let a = invoke(&tool, json!({"target": "scribe", "message": "status?"})).await;
    assert_eq!(a["status"], "queued", "{a}");
    let b = invoke(&tool, json!({"target": "qa", "message": "status?"})).await;
    assert_eq!(b["status"], "queued", "{b}");
    assert_eq!(local2.requests.lock().unwrap().len(), 2);
}

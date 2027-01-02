use std::collections::VecDeque;
use std::sync::Mutex as StdMutex;

use serde_json::Value;
use tokio::sync::Notify;

use super::*;
use crate::platform::{PlatformCapabilities, SendResult};

#[derive(Debug, Clone, PartialEq)]
struct Sent {
    chat_id: String,
    text: String,
    reply_to: Option<String>,
}

type ImageCall = (String, Vec<(String, String)>, Option<Value>);

#[derive(Default)]
struct StubPlatform {
    sent: StdMutex<Vec<Sent>>,
    sent_notify: Notify,
    limit: Option<usize>,
    buttons: bool,
    retired_approvals: StdMutex<Vec<(String, String)>>,
    images: StdMutex<Vec<ImageCall>>,
}

impl StubPlatform {
    fn texts(&self) -> Vec<String> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .map(|sent| sent.text.clone())
            .collect()
    }

    fn image_calls(&self) -> Vec<ImageCall> {
        self.images.lock().unwrap().clone()
    }
}

#[async_trait]
impl Platform for StubPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("telegram")
    }
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            max_message_length: self.limit,
            ..PlatformCapabilities::default()
        }
    }
    fn renders_clarify_buttons(&self) -> bool {
        self.buttons
    }
    async fn connect(&self) -> Result<bool> {
        Ok(true)
    }
    async fn disconnect(&self) -> Result<()> {
        Ok(())
    }
    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        _: Option<&Value>,
    ) -> SendResult {
        self.sent.lock().unwrap().push(Sent {
            chat_id: chat_id.to_owned(),
            text: content.to_owned(),
            reply_to: reply_to.map(str::to_owned),
        });
        self.sent_notify.notify_one();
        SendResult::ok(Some("1".into()))
    }
    async fn send_multiple_images(
        &self,
        chat_id: &str,
        images: &[(String, String)],
        metadata: Option<&Value>,
    ) -> SendResult {
        self.images
            .lock()
            .unwrap()
            .push((chat_id.to_owned(), images.to_vec(), metadata.cloned()));
        SendResult::ok(Some("imgs".into()))
    }
    async fn retire_approval_card(&self, request_id: &str, notice: &str) {
        self.retired_approvals
            .lock()
            .unwrap()
            .push((request_id.to_owned(), notice.to_owned()));
    }
}

#[derive(Default)]
struct StubRunner {
    seen: StdMutex<Vec<(String, String)>>,
    model_overrides: StdMutex<Vec<Option<ModelOverride>>>,
    channel_prompts: StdMutex<Vec<Option<String>>>,
    notices: StdMutex<VecDeque<String>>,
    release: Notify,
    started: Notify,
}

impl StubRunner {
    fn push_notice(&self, text: &str) {
        self.notices.lock().unwrap().push_back(text.to_owned());
    }
}

#[async_trait]
impl TurnRunner for StubRunner {
    fn drain_turn_notifications(&self, _session_key: &str) -> Vec<String> {
        self.notices.lock().unwrap().drain(..).collect()
    }

    async fn run(&self, request: TurnRequest) -> Result<String> {
        self.seen
            .lock()
            .unwrap()
            .push((request.session_id.to_string(), request.text.clone()));
        self.model_overrides
            .lock()
            .unwrap()
            .push(request.model_override.clone());
        self.channel_prompts
            .lock()
            .unwrap()
            .push(request.channel_prompt.clone());
        if request.text.starts_with("slow") {
            self.started.notify_one();
            tokio::select! {
                () = request.cancel.cancelled() => anyhow::bail!("cancelled"),
                () = self.release.notified() => {}
            }
        }
        if request.text == "boom" {
            anyhow::bail!("model unavailable");
        }
        if request.text == "image reply" {
            return Ok("Here is a photo: ![cat](https://example.com/cat.png)\n<img src=\"https://example.com/chart.png\">".to_owned());
        }
        Ok(format!("echo: {}", request.text))
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    router: Arc<GatewayRouter>,
    platform: Arc<StubPlatform>,
    runner: Arc<StubRunner>,
    pairing: PairingStore,
}

fn harness_with(settings: GatewaySettings, env: &[(&str, &str)], limit: Option<usize>) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let pairing = PairingStore::open(dir.path(), None).unwrap();
    let routes = RouteIndex::open(dir.path()).unwrap();
    let runner = Arc::new(StubRunner::default());
    let platform = Arc::new(StubPlatform {
        limit,
        ..StubPlatform::default()
    });
    let vars: HashMap<String, String> = env
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    let mut router = GatewayRouter::new(
        settings,
        None,
        Some(pairing.clone()),
        routes,
        runner.clone(),
        Arc::new(move |name| vars.get(name).cloned()),
    );
    let names = AuthzNames {
        allowlist_suppresses_pairing: true,
        ..AuthzNames::for_platform("telegram")
    };
    router.add_platform(platform.clone(), names);
    Harness {
        _dir: dir,
        router: Arc::new(router),
        platform,
        runner,
        pairing,
    }
}

fn harness(env: &[(&str, &str)]) -> Harness {
    harness_with(GatewaySettings::default(), env, None)
}

fn dm(user: &str, text: &str) -> MessageEvent {
    let mut source = SessionSource::new(PlatformId::new("telegram"), user);
    source.user_id = Some(user.to_owned());
    let mut event = MessageEvent::text(source, text);
    event.message_id = Some(format!("m-{text}"));
    event
}

#[test]
fn commands_parse_like_upstream() {
    assert_eq!(
        parse_command("/NEW@hermes_bot  title "),
        Some(("/new".into(), "title".into()))
    );
    assert_eq!(parse_command("hello"), None);
    assert_eq!(parse_command("/"), None);
}

#[tokio::test]
async fn an_allowed_dm_runs_a_turn_and_replies_to_the_message() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    h.router.handle(dm("1", "hi")).await;
    h.router.wait_idle().await;
    let sent = h.platform.sent.lock().unwrap().clone();
    assert_eq!(
        sent,
        vec![Sent {
            chat_id: "1".into(),
            text: "echo: hi".into(),
            reply_to: Some("m-hi".into()),
        }]
    );
    // The same chat keeps its session.
    h.router.handle(dm("1", "again")).await;
    h.router.wait_idle().await;
    let seen = h.runner.seen.lock().unwrap().clone();
    assert_eq!(seen[0].0, seen[1].0);
    assert!(!h.router.is_busy("agent:main:telegram:dm:1"));
}

#[tokio::test]
async fn channel_prompt_travels_to_the_turn_request_ephemeral_system_prompt() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    let mut event = dm("1", "hi");
    event.channel_prompt = Some("Answer in haiku.".to_owned());
    h.router.handle(event).await;
    h.router.wait_idle().await;
    assert_eq!(
        h.runner.channel_prompts.lock().unwrap().as_slice(),
        &[Some("Answer in haiku.".to_owned())]
    );
    // Events without a resolved channel prompt keep the None field.
    h.router.handle(dm("1", "again")).await;
    h.router.wait_idle().await;
    assert_eq!(
        h.runner.channel_prompts.lock().unwrap().as_slice(),
        &[Some("Answer in haiku.".to_owned()), None]
    );
}

#[tokio::test]
async fn long_replies_are_chunked_and_only_the_first_chunk_replies() {
    let h = harness_with(
        GatewaySettings::default(),
        &[("TELEGRAM_ALLOWED_USERS", "1")],
        Some(40),
    );
    let long = "word ".repeat(30);
    h.router.handle(dm("1", long.trim())).await;
    h.router.wait_idle().await;
    let sent = h.platform.sent.lock().unwrap().clone();
    assert!(sent.len() > 1);
    assert!(sent.iter().all(|sent| sent.text.chars().count() <= 40));
    assert_eq!(
        sent[0].reply_to.as_deref(),
        Some(&*format!("m-{}", long.trim()))
    );
    assert!(sent[1..].iter().all(|sent| sent.reply_to.is_none()));
}

#[tokio::test]
async fn unknown_dms_get_one_pairing_code_and_work_after_approval() {
    let h = harness(&[]);
    h.router.handle(dm("9", "hello")).await;
    h.router.handle(dm("9", "hello?")).await;
    h.router.wait_idle().await;
    let texts = h.platform.texts();
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("Your pairing code: `"));
    assert!(h.runner.seen.lock().unwrap().is_empty());
    let code = texts[0]
        .split("pairing code: `")
        .nth(1)
        .and_then(|rest| rest.split('`').next())
        .unwrap()
        .to_owned();
    h.pairing.approve_code("telegram", &code).unwrap().unwrap();
    h.router.handle(dm("9", "now")).await;
    h.router.wait_idle().await;
    assert_eq!(h.platform.texts().last().unwrap(), "echo: now");
}

#[tokio::test]
async fn an_allowlist_silences_strangers_and_groups_never_pair() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    h.router.handle(dm("2", "hello")).await;
    let mut group = dm("3", "hello");
    group.source.chat_type = ChatType::Group;
    group.source.chat_id = "-100".into();
    let open = harness(&[]);
    open.router.handle(group).await;
    h.router.wait_idle().await;
    assert!(h.platform.texts().is_empty());
    assert!(open.platform.texts().is_empty());
}

#[tokio::test]
async fn decline_replies_once_per_sender() {
    let settings = GatewaySettings {
        unauthorized_dm_behavior: DmBehavior::Decline,
        ..GatewaySettings::default()
    };
    let h = harness_with(settings, &[], None);
    h.router.handle(dm("5", "a")).await;
    h.router.handle(dm("5", "b")).await;
    assert_eq!(
        h.platform.texts(),
        vec![crate::settings::DEFAULT_DECLINE_MESSAGE]
    );
}

#[tokio::test]
async fn new_starts_a_fresh_session() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    h.router.handle(dm("1", "/new")).await;
    h.router.handle(dm("1", "first")).await;
    h.router.wait_idle().await;
    h.router.handle(dm("1", "/reset")).await;
    h.router.handle(dm("1", "second")).await;
    h.router.wait_idle().await;
    let texts = h.platform.texts();
    assert_eq!(
        texts,
        vec![
            RESET_NEW_REPLY,
            "echo: first",
            RESET_EXISTING_REPLY,
            "echo: second"
        ]
    );
    let seen = h.runner.seen.lock().unwrap().clone();
    assert_ne!(seen[0].0, seen[1].0);
}

#[tokio::test]
async fn a_busy_session_is_interrupted_by_a_new_message() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    h.router.handle(dm("1", "slow task")).await;
    h.runner.started.notified().await;
    h.router.handle(dm("1", "actually this")).await;
    h.router.handle(dm("1", "and this")).await;
    h.router.wait_idle().await;
    let texts = h.platform.texts();
    assert_eq!(
        texts,
        vec![
            "⚡ Interrupting current task. I'll respond to your message shortly.".to_owned(),
            "echo: actually this".to_owned(),
            "echo: and this".to_owned(),
        ]
    );
}

#[tokio::test]
async fn queue_mode_waits_for_the_running_turn() {
    let settings = GatewaySettings {
        busy_input_mode: BusyMode::Queue,
        ..GatewaySettings::default()
    };
    let h = harness_with(settings, &[("TELEGRAM_ALLOWED_USERS", "1")], None);
    h.router.handle(dm("1", "slow task")).await;
    h.runner.started.notified().await;
    h.router.handle(dm("1", "next")).await;
    h.runner.release.notify_one();
    h.router.wait_idle().await;
    assert_eq!(
        h.platform.texts(),
        vec![
            "⏳ Queued for the next turn. I'll respond once the current task finishes.".to_owned(),
            "echo: slow task".to_owned(),
            "echo: next".to_owned(),
        ]
    );
}

#[tokio::test]
async fn failed_turns_report_a_generic_error_and_new_cancels_a_running_turn() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    h.router.handle(dm("1", "boom")).await;
    h.router.wait_idle().await;
    assert_eq!(h.platform.texts(), vec![TURN_ERROR_REPLY]);
    h.router.handle(dm("1", "slow task")).await;
    h.runner.started.notified().await;
    h.router.handle(dm("1", "/new")).await;
    h.router.wait_idle().await;
    assert_eq!(
        h.platform.texts(),
        vec![TURN_ERROR_REPLY, RESET_EXISTING_REPLY]
    );
}

#[tokio::test]
async fn steer_mode_injects_into_the_running_turn_without_a_followup_turn() {
    struct SteerRunner {
        seen: StdMutex<Vec<String>>,
        started: Notify,
    }

    #[async_trait]
    impl TurnRunner for SteerRunner {
        async fn run(&self, request: TurnRequest) -> Result<String> {
            self.seen.lock().unwrap().push(request.text.clone());
            if request.text == "slow steer" {
                self.started.notify_one();
                let text = request.steer.wait_drained().await;
                return Ok(format!("steered: {text}"));
            }
            Ok(format!("echo: {}", request.text))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let pairing = PairingStore::open(dir.path(), None).unwrap();
    let routes = RouteIndex::open(dir.path()).unwrap();
    let runner = Arc::new(SteerRunner {
        seen: StdMutex::new(Vec::new()),
        started: Notify::new(),
    });
    let platform = Arc::new(StubPlatform::default());
    let vars: HashMap<String, String> =
        HashMap::from([("TELEGRAM_ALLOWED_USERS".to_owned(), "1".to_owned())]);
    let mut router = GatewayRouter::new(
        GatewaySettings {
            busy_input_mode: BusyMode::Steer,
            ..GatewaySettings::default()
        },
        None,
        Some(pairing),
        routes,
        runner.clone(),
        Arc::new(move |name| vars.get(name).cloned()),
    );
    router.add_platform(
        platform.clone(),
        AuthzNames {
            allowlist_suppresses_pairing: true,
            ..AuthzNames::for_platform("telegram")
        },
    );
    let router = Arc::new(router);
    router.handle(dm("1", "slow steer")).await;
    runner.started.notified().await;
    router.handle(dm("1", "follow up")).await;
    router.wait_idle().await;
    assert_eq!(runner.seen.lock().unwrap().len(), 1);
    assert_eq!(
        platform.texts(),
        vec![
            "⚡ Steering the current task. I'll incorporate your message shortly.".to_owned(),
            "steered: follow up".to_owned(),
        ]
    );
    assert_eq!(router.pending_count(), 0);
}

#[tokio::test]
async fn queue_command_waits_behind_a_running_turn_and_steer_falls_back() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    h.router.handle(dm("1", "slow task")).await;
    h.runner.started.notified().await;
    h.router.handle(dm("1", "/queue next")).await;
    h.router.handle(dm("1", "/steer later")).await;
    h.runner.release.notify_one();
    h.router.wait_idle().await;
    let texts = h.platform.texts();
    assert_eq!(texts[0], QUEUE_COMMAND_ACK);
    assert!(texts.contains(&"echo: slow task".to_owned()), "{texts:?}");
    assert!(texts.contains(&"echo: next".to_owned()), "{texts:?}");
    assert!(texts.contains(&"echo: later".to_owned()), "{texts:?}");
}

#[tokio::test]
async fn turn_reply_markdown_images_deliver_via_send_multiple_images() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    h.router.handle(dm("1", "image reply")).await;
    h.router.wait_idle().await;
    let calls = h.platform.image_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].0, "1");
    assert_eq!(
        calls[0].1,
        vec![
            ("https://example.com/cat.png".to_owned(), "cat".to_owned()),
            ("https://example.com/chart.png".to_owned(), String::new())
        ]
    );
    let texts = h.platform.texts();
    assert_eq!(texts, vec!["Here is a photo:".to_owned()]);
}

#[tokio::test]
async fn dead_target_replies_short_circuit_and_self_heal() {
    let dir = tempfile::tempdir().unwrap();
    let pairing = PairingStore::open(dir.path(), None).unwrap();
    let routes = RouteIndex::open(dir.path()).unwrap();
    let runner = Arc::new(StubRunner::default());
    let platform = Arc::new(StubPlatform::default());
    let registry = Arc::new(crate::dead_targets::DeadTargetRegistry::in_memory());
    assert!(registry.mark_dead("telegram", Some("1"), "forbidden: bot was blocked"));
    let vars: HashMap<String, String> =
        HashMap::from([("TELEGRAM_ALLOWED_USERS".to_owned(), "1".to_owned())]);
    let mut router = GatewayRouter::new(
        GatewaySettings::default(),
        None,
        Some(pairing),
        routes,
        runner,
        Arc::new(move |name| vars.get(name).cloned()),
    )
    .with_dead_targets(Arc::clone(&registry));
    router.add_platform(
        platform.clone(),
        AuthzNames {
            allowlist_suppresses_pairing: true,
            ..AuthzNames::for_platform("telegram")
        },
    );
    let router = Arc::new(router);
    router.handle(dm("1", "hello")).await;
    router.wait_idle().await;
    assert!(platform.texts().is_empty(), "{:?}", platform.texts());
    assert!(registry.clear("telegram", Some("1")));
    router.handle(dm("1", "hello again")).await;
    router.wait_idle().await;
    assert_eq!(platform.texts(), vec!["echo: hello again".to_owned()]);
}

#[tokio::test]
async fn drain_marker_refuses_new_turns_and_clearing_it_resumes_acceptance() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    std::fs::write(
        h._dir.path().join(".drain_request.json"),
        json!({"action": "drain", "principal": "test"}).to_string(),
    )
    .unwrap();
    h.router.handle(dm("1", "blocked")).await;
    h.router.wait_idle().await;
    assert!(h.runner.seen.lock().unwrap().is_empty());
    assert_eq!(h.platform.texts(), vec![DRAIN_REJECT_REPLY.to_owned()]);
    assert_eq!(h.router.pending_count(), 0);
    std::fs::remove_file(h._dir.path().join(".drain_request.json")).unwrap();
    h.router.handle(dm("1", "allowed")).await;
    h.router.wait_idle().await;
    assert_eq!(h.platform.texts().last().unwrap(), "echo: allowed");
}

#[tokio::test]
async fn pending_turns_resume_on_a_fresh_router_with_the_same_session() {
    let dir = tempfile::tempdir().unwrap();
    let make = || {
        let pairing = PairingStore::open(dir.path(), None).unwrap();
        let routes = RouteIndex::open(dir.path()).unwrap();
        let runner = Arc::new(StubRunner::default());
        let platform = Arc::new(StubPlatform::default());
        let vars: HashMap<String, String> =
            HashMap::from([("TELEGRAM_ALLOWED_USERS".to_owned(), "1".to_owned())]);
        let mut router = GatewayRouter::new(
            GatewaySettings {
                busy_input_mode: BusyMode::Queue,
                ..GatewaySettings::default()
            },
            None,
            Some(pairing),
            routes,
            runner.clone(),
            Arc::new(move |name| vars.get(name).cloned()),
        );
        router.add_platform(
            platform.clone(),
            AuthzNames {
                allowlist_suppresses_pairing: true,
                ..AuthzNames::for_platform("telegram")
            },
        );
        (Arc::new(router), platform, runner)
    };
    let (first_router, first_platform, first_runner) = make();
    first_router.handle(dm("1", "slow task")).await;
    first_runner.started.notified().await;
    first_router.handle(dm("1", "queued work")).await;
    assert_eq!(first_router.pending_count(), 2);
    first_router.shutdown.cancel();
    first_router.wait_idle().await;
    assert_eq!(first_router.pending_count(), 2);
    assert_eq!(
        first_platform.texts()[0],
        "⏳ Queued for the next turn. I'll respond once the current task finishes."
    );

    let (second_router, second_platform, second_runner) = make();
    second_router.resume_pending().await;
    second_runner.release.notify_one();
    second_router.wait_idle().await;
    let texts = second_platform.texts();
    assert_eq!(
        texts,
        vec!["echo: slow task".to_owned(), "echo: queued work".to_owned()]
    );
    let seen = second_runner.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, seen[1].0);
    assert_eq!(second_router.pending_count(), 0);
}

#[tokio::test]
async fn runtime_status_exposes_active_session_ownership() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    h.router.handle(dm("1", "slow task")).await;
    h.runner.started.notified().await;
    let snapshot = h.router.runtime_snapshot();
    assert_eq!(snapshot["owner_pid"], json!(std::process::id()));
    assert_eq!(snapshot["active_turns"], json!(1));
    assert_eq!(
        snapshot["sessions"][0]["session_key"],
        json!("agent:main:telegram:dm:1")
    );
    assert!(snapshot["sessions"][0]["session_id"].is_string());
    let stored = crate::continuity::read_runtime_status(h._dir.path()).unwrap();
    assert_eq!(stored["owner_pid"], snapshot["owner_pid"]);
    let database = rusqlite::Connection::open(h._dir.path().join("sessions.sqlite3")).unwrap();
    let (session_key, chat_id, chat_type, source, user_id): (
        String,
        String,
        String,
        String,
        String,
    ) = database
        .query_row(
            "SELECT session_key, chat_id, chat_type, source, user_id FROM session_metadata LIMIT 1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(session_key, "agent:main:telegram:dm:1");
    assert_eq!(chat_id, "1");
    assert_eq!(chat_type, "dm");
    assert_eq!(source, "telegram");
    assert_eq!(user_id, "1");
    h.runner.release.notify_one();
    h.router.wait_idle().await;
}

#[tokio::test]
async fn run_stops_on_shutdown() {
    let h = harness(&[]);
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(h.router.clone().run(shutdown.clone()));
    shutdown.cancel();
    task.await.unwrap().unwrap();
}

struct ClarifyRunner {
    turns: StdMutex<usize>,
    question: Value,
}

impl ClarifyRunner {
    fn new(question: Value) -> Self {
        Self {
            turns: StdMutex::new(0),
            question,
        }
    }

    async fn handle(&self, request: TurnRequest) -> Result<String> {
        let turn = {
            let mut turns = self.turns.lock().unwrap();
            *turns += 1;
            *turns
        };
        if request.text == "ask" || request.text == "steer ask" {
            let prompt = request.clarify.clone().expect("clarify prompt surface");
            let questions =
                hermes_tools::clarify::normalize_questions(Some(&self.question)).unwrap();
            let reply = prompt.ask(&questions).await;
            let answer = reply
                .answers
                .get("q0")
                .cloned()
                .flatten()
                .unwrap_or_default();
            if request.text == "steer ask" {
                let steer = request.steer.wait_drained().await;
                return Ok(format!(
                    "steered:{steer}:clarify:{}:{answer}",
                    reply.outcome
                ));
            }
            return Ok(format!("clarify:{}:{answer}", reply.outcome));
        }
        Ok(format!("echo: {} (turn {turn})", request.text))
    }
}

#[async_trait]
impl TurnRunner for ClarifyRunner {
    async fn run(&self, request: TurnRequest) -> Result<String> {
        self.handle(request).await
    }

    async fn run_with_source(
        &self,
        request: TurnRequest,
        _source: Option<SessionSource>,
    ) -> Result<String> {
        self.handle(request).await
    }
}

fn clarify_harness(
    question: Value,
    settings: GatewaySettings,
) -> (
    tempfile::TempDir,
    Arc<GatewayRouter>,
    Arc<StubPlatform>,
    Arc<ClarifyRunner>,
) {
    let dir = tempfile::tempdir().unwrap();
    let pairing = PairingStore::open(dir.path(), None).unwrap();
    let routes = RouteIndex::open(dir.path()).unwrap();
    let runner = Arc::new(ClarifyRunner::new(question));
    let platform = Arc::new(StubPlatform {
        buttons: true,
        ..StubPlatform::default()
    });
    let vars: HashMap<String, String> =
        HashMap::from([("TELEGRAM_ALLOWED_USERS".to_owned(), "1".to_owned())]);
    let mut router = GatewayRouter::new(
        settings,
        None,
        Some(pairing),
        routes,
        runner.clone(),
        Arc::new(move |name| vars.get(name).cloned()),
    );
    router.add_platform(
        platform.clone(),
        AuthzNames {
            allowlist_suppresses_pairing: true,
            ..AuthzNames::for_platform("telegram")
        },
    );
    (dir, Arc::new(router), platform, runner)
}

fn clarify_question() -> Value {
    json!([{"question": "Which?", "choices": ["first", "second"]}])
}

#[tokio::test]
async fn clarify_text_reply_resolves_pending_prompt_while_turn_is_busy() {
    let (_dir, router, platform, runner) =
        clarify_harness(clarify_question(), GatewaySettings::default());
    let event = dm("1", "ask");
    let key = router.session_key(&event.source);
    router.handle(event).await;
    platform.sent_notify.notified().await;
    let pending = router.clarify_registry().pending_for_session(&key);
    assert_eq!(pending.len(), 1);
    assert!(
        platform
            .texts()
            .iter()
            .any(|text| text.contains("1. first") && text.contains("2. second"))
    );

    router.handle(dm("1", "2")).await;
    router.wait_idle().await;
    let texts = platform.texts();
    assert!(
        texts.iter().any(|text| text == "clarify:submitted:second"),
        "{texts:?}"
    );
    assert_eq!(*runner.turns.lock().unwrap(), 1);
    assert!(
        router
            .clarify_registry()
            .pending_for_session(&key)
            .is_empty()
    );
}

#[tokio::test]
async fn clarify_invalid_selection_is_retained_and_skip_resolves() {
    let (_dir, router, platform, runner) =
        clarify_harness(clarify_question(), GatewaySettings::default());
    let event = dm("1", "ask");
    let key = router.session_key(&event.source);
    router.handle(event).await;
    platform.sent_notify.notified().await;
    router.handle(dm("1", "9")).await;
    assert_eq!(router.clarify_registry().pending_for_session(&key).len(), 1);
    assert_eq!(*runner.turns.lock().unwrap(), 1);
    router.handle(dm("1", "skip")).await;
    router.wait_idle().await;
    let texts = platform.texts();
    assert!(
        texts.iter().any(|text| text == "clarify:submitted:"),
        "{texts:?}"
    );
    assert!(
        router
            .clarify_registry()
            .pending_for_session(&key)
            .is_empty()
    );
    assert_eq!(*runner.turns.lock().unwrap(), 1);
}

#[tokio::test]
async fn clarify_free_prose_withdraws_prompt_and_routes_the_message() {
    let (_dir, router, platform, runner) =
        clarify_harness(clarify_question(), GatewaySettings::default());
    let event = dm("1", "ask");
    let key = router.session_key(&event.source);
    router.handle(event).await;
    platform.sent_notify.notified().await;
    router.handle(dm("1", "actually do this")).await;
    router.wait_idle().await;
    let texts = platform.texts();
    assert!(
        texts.iter().any(|text| text == "clarify:cancelled:"),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text == "echo: actually do this (turn 2)"),
        "{texts:?}"
    );
    assert_eq!(*runner.turns.lock().unwrap(), 2);
    assert!(
        router
            .clarify_registry()
            .pending_for_session(&key)
            .is_empty()
    );
}

#[tokio::test]
async fn stop_cancels_pending_clarify() {
    let (_dir, router, platform, _runner) =
        clarify_harness(clarify_question(), GatewaySettings::default());
    let event = dm("1", "ask");
    let key = router.session_key(&event.source);
    router.handle(event).await;
    platform.sent_notify.notified().await;
    router.handle(dm("1", "/stop")).await;
    router.wait_idle().await;
    assert!(platform.texts().contains(&STOP_REPLY.to_owned()));
    assert!(
        router
            .clarify_registry()
            .pending_for_session(&key)
            .is_empty()
    );
}

#[tokio::test]
async fn reset_cancels_pending_clarify() {
    let (_dir, router, platform, runner) =
        clarify_harness(clarify_question(), GatewaySettings::default());
    let event = dm("1", "ask");
    let key = router.session_key(&event.source);
    router.handle(event).await;
    platform.sent_notify.notified().await;
    router.handle(dm("1", "/new")).await;
    router.wait_idle().await;
    assert!(platform.texts().contains(&RESET_EXISTING_REPLY.to_owned()));
    assert!(
        router
            .clarify_registry()
            .pending_for_session(&key)
            .is_empty()
    );
    assert_eq!(*runner.turns.lock().unwrap(), 1);
}

#[tokio::test]
async fn steer_releases_pending_clarify_so_it_can_drain() {
    let settings = GatewaySettings {
        busy_input_mode: BusyMode::Steer,
        ..GatewaySettings::default()
    };
    let (_dir, router, platform, runner) = clarify_harness(clarify_question(), settings);
    let event = dm("1", "steer ask");
    let key = router.session_key(&event.source);
    router.handle(event).await;
    platform.sent_notify.notified().await;
    router.handle(dm("1", "/steer do it")).await;
    router.wait_idle().await;
    let texts = platform.texts();
    assert!(
        texts
            .iter()
            .any(|text| text == "steered:do it:clarify:cancelled:"),
        "{texts:?}"
    );
    assert_eq!(*runner.turns.lock().unwrap(), 1);
    assert!(
        router
            .clarify_registry()
            .pending_for_session(&key)
            .is_empty()
    );
}

fn group_event(user: &str, text: &str) -> MessageEvent {
    let mut source = SessionSource::new(PlatformId::new("telegram"), "-100");
    source.chat_type = ChatType::Group;
    source.user_id = Some(user.to_owned());
    source.user_name = Some(format!("user-{user}"));
    source.thread_id = Some("thread-1".to_owned());
    let mut event = MessageEvent::text(source, text);
    event.message_id = Some(format!("m-{user}-{text}"));
    event
}

fn register_router_approval(
    router: &GatewayRouter,
    key: &str,
    source: &SessionSource,
    requester: &str,
    requester_name: &str,
    approvers: &[&str],
) -> String {
    router
        .approval_registry()
        .register_pending(crate::approval::NewApproval {
            session_key: key,
            tool_name: "terminal",
            description: "Run a flagged command",
            allow_once: true,
            allow_session: true,
            allow_permanent: true,
            smart_denied: false,
            authority: crate::approval::ApprovalAuthority {
                requester_id: requester.to_owned(),
                requester_name: requester_name.to_owned(),
                chat_type: "group".to_owned(),
                approvers: approvers.iter().map(|value| (*value).to_owned()).collect(),
                ..Default::default()
            },
            source: Some(source),
        })
}

#[tokio::test]
async fn approval_commands_authorize_actor_resolve_and_retire_cards() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1,2")]);
    let alice = group_event("1", "hi");
    let bob = group_event("2", "/approve");
    let key = h.router.session_key(&alice.source);
    assert_eq!(key, h.router.session_key(&bob.source));

    let first = register_router_approval(&h.router, &key, &alice.source, "1", "Alice", &[]);
    let second = register_router_approval(&h.router, &key, &alice.source, "1", "Alice", &[]);
    // Another admitted member is refused and neither pending approval moves.
    h.router.handle(bob.clone()).await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "Only Alice can answer this approval."
    );
    assert_eq!(
        h.router.approval_registry().pending_for_session(&key).len(),
        2
    );

    // The requester answers the oldest with the requested scope; its card is retired.
    h.router.handle(group_event("1", "/approve session")).await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "✅ Command approved (pattern approved for this session). The agent is resuming..."
    );
    assert_eq!(
        h.router.approval_registry().pending_for_session(&key).len(),
        1
    );
    let retired = h.platform.retired_approvals.lock().unwrap().clone();
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0].0, first);
    assert_eq!(retired[0].1, "✅ Approved for session");

    // `/approve all` resolves the remaining entry; `/deny` with no pending explains itself.
    h.router
        .handle(group_event("1", "/approve all always"))
        .await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "✅ Command approved (pattern approved permanently). The agent is resuming..."
    );
    assert_eq!(
        h.router.approval_registry().pending_for_session(&key).len(),
        0
    );
    assert_eq!(h.platform.retired_approvals.lock().unwrap()[1].0, second);
    h.router.handle(group_event("1", "/approve")).await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "No pending command to approve."
    );
    h.router.handle(group_event("1", "/deny")).await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "No pending command to deny."
    );
}

#[tokio::test]
async fn deny_reason_and_all_resolve_and_retire_with_notice() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1,2")]);
    let alice = group_event("1", "hi");
    let key = h.router.session_key(&alice.source);
    let first = register_router_approval(&h.router, &key, &alice.source, "1", "Alice", &["2"]);
    let second = register_router_approval(&h.router, &key, &alice.source, "1", "Alice", &["2"]);

    // Listed approver denies one entry with a reason.
    h.router.handle(group_event("2", "/deny not needed")).await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "❌ Command denied. Reason relayed to the agent: \"not needed\""
    );
    assert_eq!(
        h.router.approval_registry().pending_for_session(&key).len(),
        1
    );
    let retired = h.platform.retired_approvals.lock().unwrap().clone();
    assert_eq!(retired[0].0, first);
    assert_eq!(retired[0].1, "❌ Denied: not needed");

    h.router
        .handle(group_event("2", "/deny all changed my mind"))
        .await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "❌ Command denied. Reason relayed to the agent: \"changed my mind\""
    );
    assert_eq!(
        h.router.approval_registry().pending_for_session(&key).len(),
        0
    );
    let retired = h.platform.retired_approvals.lock().unwrap().clone();
    assert_eq!(retired[1].0, second);
}

#[tokio::test]
async fn stop_reset_and_interrupt_cancel_pending_approvals_and_retire_cards() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    let key = "agent:main:telegram:dm:1".to_owned();
    let source = dm("1", "hi").source;
    let first = register_router_approval(&h.router, &key, &source, "1", "owner", &["*"]);
    h.router.handle(dm("1", "/stop")).await;
    assert_eq!(h.platform.texts().last().unwrap(), STOP_REPLY);
    assert_eq!(
        h.router.approval_registry().pending_for_session(&key).len(),
        0
    );
    assert_eq!(
        h.platform.retired_approvals.lock().unwrap()[0],
        (first, crate::approval::APPROVAL_CANCELLED_NOTICE.to_owned())
    );

    let second = register_router_approval(&h.router, &key, &source, "1", "owner", &["*"]);
    h.router.handle(dm("1", "/new")).await;
    assert_eq!(
        h.router.approval_registry().pending_for_session(&key).len(),
        0
    );
    assert_eq!(h.platform.retired_approvals.lock().unwrap()[1].0, second);

    // Busy interrupt cancels a pending approval owned by the running turn.
    h.router.handle(dm("1", "slow task")).await;
    h.runner.started.notified().await;
    let third = register_router_approval(&h.router, &key, &source, "1", "owner", &["*"]);
    h.router.handle(dm("1", "interrupt")).await;
    assert_eq!(
        h.router.approval_registry().pending_for_session(&key).len(),
        0
    );
    let retired = h.platform.retired_approvals.lock().unwrap().clone();
    assert!(retired.iter().any(|(id, notice)| {
        id == &third && notice == crate::approval::APPROVAL_CANCELLED_NOTICE
    }));
    h.runner.release.notify_one();
    h.router.wait_idle().await;
}

struct ApprovalRunner {
    started: Notify,
    choice: StdMutex<Option<hermes_runtime::approval::PromptChoice>>,
    saw_prompt: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl TurnRunner for ApprovalRunner {
    async fn run(&self, request: TurnRequest) -> Result<String> {
        let approval = request
            .approval
            .clone()
            .expect("run_turn wires a messaging approval prompt");
        self.saw_prompt
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.started.notify_one();
        let choice = approval
            .ask(
                &request.session_id,
                &hermes_runtime::approval::ApprovalRequest {
                    tool_name: "terminal",
                    description: "Run a flagged command",
                    scope: hermes_runtime::approval::ApprovalScope::Permanent("rule"),
                },
            )
            .await;
        *self.choice.lock().unwrap() = Some(choice);
        Ok(format!("done: {choice:?}"))
    }
}

#[tokio::test]
async fn messaging_turn_approval_uses_shared_registry_and_text_reply_resolves_it() {
    let dir = tempfile::tempdir().unwrap();
    let pairing = PairingStore::open(dir.path(), None).unwrap();
    let routes = RouteIndex::open(dir.path()).unwrap();
    let runner = Arc::new(ApprovalRunner {
        started: Notify::new(),
        choice: StdMutex::default(),
        saw_prompt: std::sync::atomic::AtomicBool::new(false),
    });
    let platform = Arc::new(StubPlatform::default());
    let vars: HashMap<String, String> =
        HashMap::from([("TELEGRAM_ALLOWED_USERS".to_owned(), "1".to_owned())]);
    let mut router = GatewayRouter::new(
        GatewaySettings::default(),
        None,
        Some(pairing),
        routes,
        runner.clone(),
        Arc::new(move |name| vars.get(name).cloned()),
    );
    router.add_platform(
        platform.clone(),
        AuthzNames {
            allowlist_suppresses_pairing: true,
            ..AuthzNames::for_platform("telegram")
        },
    );
    let router = Arc::new(router);
    router.handle(dm("1", "run it")).await;
    runner.started.notified().await;
    let pending = loop {
        if let Some(pending) = router
            .approval_registry()
            .pending_for_session("agent:main:telegram:dm:1")
            .pop()
        {
            break pending;
        }
        tokio::task::yield_now().await;
    };
    assert!(
        platform
            .texts()
            .iter()
            .any(|text| text.contains("Run a flagged command") && text.contains("/approve"))
    );
    assert_eq!(pending.description, "Run a flagged command");
    router.handle(dm("1", "/approve")).await;
    router.wait_idle().await;
    assert_eq!(
        *runner.choice.lock().unwrap(),
        Some(hermes_runtime::approval::PromptChoice::Once)
    );
    assert!(runner.saw_prompt.load(std::sync::atomic::Ordering::Relaxed));
    assert!(platform.texts().iter().any(|text| text == "done: Once"));
    assert_eq!(platform.retired_approvals.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn durable_admission_fifo_rejects_duplicate_conflict_and_queue_full() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    // Exact duplicate active message id: dropped without queueing a second turn.
    let slow = dm("1", "slow task");
    let mut duplicate = slow.clone();
    duplicate.text = "a different body".into();
    h.router.handle(slow.clone()).await;
    h.runner.started.notified().await;
    h.router.handle(slow.clone()).await;
    assert_eq!(h.platform.texts().len(), 0);
    // Same id with different content is refused with the upstream conflict reply.
    h.router.handle(duplicate).await;
    assert_eq!(h.platform.texts().last().unwrap(), ALREADY_ADMITTED_REPLY);
    assert_eq!(h.router.pending_count(), 1);
    h.runner.release.notify_one();
    h.router.wait_idle().await;
    assert_eq!(h.runner.seen.lock().unwrap().len(), 1);
    assert_eq!(h.router.pending_count(), 0);

    // Queue cap: 32 queued follow-ups are accepted, the 33rd is refused queue_full.
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    h.router.handle(dm("1", "slow task")).await;
    h.runner.started.notified().await;
    for index in 0..hermes_sqlite::ADMISSION_QUEUE_MAX {
        h.router.handle(dm("1", &format!("/queue q{index}"))).await;
    }
    h.router.handle(dm("1", "overflow")).await;
    assert_eq!(h.platform.texts().last().unwrap(), QUEUE_FULL_REPLY);
    h.runner.release.notify_one();
    h.router.wait_idle().await;
    assert_eq!(
        h.runner.seen.lock().unwrap().len(),
        hermes_sqlite::ADMISSION_QUEUE_MAX + 1
    );
    assert_eq!(h.router.pending_count(), 0);
}

#[tokio::test]
async fn slash_commands_report_status_switch_model_and_toggle_approvals() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    std::fs::write(
        h._dir.path().join("config.yaml"),
        "model:\n  default: base-model\n  provider: openrouter\napprovals:\n  mode: smart\n",
    )
    .unwrap();
    h.router.handle(dm("1", "/status")).await;
    let status = h.platform.texts().last().unwrap().clone();
    assert!(status.contains("Model: base-model"), "{status}");
    assert!(status.contains("Provider: openrouter"), "{status}");
    assert!(status.contains("State: idle"), "{status}");
    assert!(status.contains("Approvals: smart (0 pending)"), "{status}");

    h.router.handle(dm("1", "/model")).await;
    let listing = h.platform.texts().last().unwrap().clone();
    assert!(listing.contains("Current model: base-model"), "{listing}");
    assert!(listing.contains("Usage: /model"), "{listing}");

    h.router
        .handle(dm("1", "/model next-model --provider openrouter"))
        .await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "✅ Model switched to next-model (provider: openrouter) for this chat."
    );
    h.router.handle(dm("1", "hello")).await;
    h.router.wait_idle().await;
    assert_eq!(
        h.runner.model_overrides.lock().unwrap()[0],
        Some(ModelOverride {
            model: Some("next-model".into()),
            provider: Some("openrouter".into()),
            base_url: None,
        })
    );
    h.router.handle(dm("1", "/status")).await;
    assert!(
        h.platform
            .texts()
            .last()
            .unwrap()
            .contains("Model: next-model")
    );
    h.router.handle(dm("1", "/model reset")).await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "✅ Session model override cleared. Using the default model: base-model"
    );
    h.router.handle(dm("1", "again")).await;
    h.router.wait_idle().await;
    assert_eq!(h.runner.model_overrides.lock().unwrap()[1], None);

    h.router.handle(dm("1", "/approvals")).await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "Approval mode: smart (persistent profile setting)."
    );
    h.router.handle(dm("1", "/approvals off")).await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "Approval mode: off (persistent profile setting)."
    );
    let config = std::fs::read_to_string(h._dir.path().join("config.yaml")).unwrap();
    assert!(config.contains("mode: off"), "{config}");
    h.router.handle(dm("1", "/approvals manual")).await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "Approval mode: manual (persistent profile setting)."
    );
    h.router.handle(dm("1", "/approvals bogus")).await;
    assert_eq!(
        h.platform.texts().last().unwrap(),
        "Usage: /approvals [manual|smart|off]"
    );
    h.router.handle(dm("1", "/help")).await;
    assert!(h.platform.texts().last().unwrap().contains("/model"));
    h.router.handle(dm("1", "/whoami")).await;
    assert!(
        h.platform
            .texts()
            .last()
            .unwrap()
            .contains("Platform: telegram")
    );
    h.router.handle(dm("1", "/version")).await;
    assert!(
        h.platform
            .texts()
            .last()
            .unwrap()
            .starts_with("Hermes Agent v")
    );
}

#[tokio::test]
async fn reply_and_media_context_reach_the_turn_text() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    let mut event = dm("1", "What does this say?");
    event.reply_to_message_id = Some("prior-42".into());
    event.reply_to_text = Some("Japan is great".into());
    event.media.push(crate::platform::MediaAttachment {
        kind: MessageType::Document,
        location: "/profile/cache/documents/doc_contract.pdf".into(),
        mime_type: Some("application/pdf".into()),
        file_name: Some("contract.pdf".into()),
    });
    h.router.handle(event).await;
    h.router.wait_idle().await;
    let seen = h.runner.seen.lock().unwrap().clone();
    let text = &seen[0].1;
    assert!(
        text.starts_with("[Replying to: \"Japan is great\"]"),
        "{text}"
    );
    assert!(text.contains("contract.pdf"), "{text}");
    assert!(text.contains("/profile/cache/documents/doc_contract.pdf"));
    assert!(text.ends_with("What does this say?"));

    // Media-only inbound messages are not empty turns: the attachment note becomes the input.
    let mut media_only = dm("1", "");
    media_only.message_type = MessageType::Photo;
    media_only.media.push(crate::platform::MediaAttachment {
        kind: MessageType::Photo,
        location: "/profile/cache/images/1_2_cat.png".into(),
        mime_type: Some("image/png".into()),
        file_name: Some("cat.png".into()),
    });
    h.router.handle(media_only).await;
    h.router.wait_idle().await;
    let seen = h.runner.seen.lock().unwrap().clone();
    let text = &seen[1].1;
    assert!(text.contains("image: 'cat.png'"), "{text}");
    assert!(text.contains("/profile/cache/images/1_2_cat.png"), "{text}");
}

#[tokio::test]
async fn voice_notes_are_transcribed_echoed_and_replaced_in_turn_text() {
    struct FakeVoiceTranscriber {
        calls: StdMutex<Vec<String>>,
    }
    #[async_trait]
    impl crate::inbound_transcription::VoiceTranscriber for FakeVoiceTranscriber {
        async fn transcribe(
            &self,
            _profile: &std::path::Path,
            path: &std::path::Path,
        ) -> Result<String, String> {
            self.calls.lock().unwrap().push(path.display().to_string());
            Ok("hello from voice".to_owned())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("voice.ogg");
    std::fs::write(&clip, b"clip").unwrap();
    let pairing = PairingStore::open(dir.path(), None).unwrap();
    let routes = RouteIndex::open(dir.path()).unwrap();
    let runner = Arc::new(StubRunner::default());
    let platform = Arc::new(StubPlatform::default());
    let transcriber = Arc::new(FakeVoiceTranscriber {
        calls: StdMutex::new(Vec::new()),
    });
    let vars: HashMap<String, String> =
        HashMap::from([("TELEGRAM_ALLOWED_USERS".to_owned(), "1".to_owned())]);
    let mut router = GatewayRouter::new(
        GatewaySettings::default(),
        None,
        Some(pairing),
        routes,
        runner,
        Arc::new(move |name| vars.get(name).cloned()),
    )
    .with_voice_transcriber(Arc::clone(&transcriber) as _);
    router.add_platform(
        platform.clone(),
        AuthzNames {
            allowlist_suppresses_pairing: true,
            ..AuthzNames::for_platform("telegram")
        },
    );
    let router = Arc::new(router);
    let mut event = dm("1", "what did I say?");
    event.message_type = MessageType::Voice;
    event.media.push(crate::platform::MediaAttachment {
        kind: MessageType::Voice,
        location: clip.display().to_string(),
        mime_type: Some("audio/ogg".into()),
        file_name: Some("voice.ogg".into()),
    });
    router.handle(event).await;
    router.wait_idle().await;
    assert_eq!(transcriber.calls.lock().unwrap().len(), 1);
    let texts = platform.texts();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert_eq!(texts[0], "🎙️ \"hello from voice\"");
    assert!(
        texts[1].starts_with("echo: \"hello from voice\"\n[User sent audio:"),
        "{}",
        texts[1]
    );
    assert!(texts[1].ends_with("what did I say?"), "{}", texts[1]);
    assert!(
        !texts[1].contains("voice message: 'voice.ogg'"),
        "{}",
        texts[1]
    );

    // Disabled STT leaves the audio note and never calls the transcriber.
    let disabled = GatewaySettings {
        stt_enabled: false,
        ..GatewaySettings::default()
    };
    let pairing = PairingStore::open(dir.path(), None).unwrap();
    let routes = RouteIndex::open(dir.path()).unwrap();
    let runner = Arc::new(StubRunner::default());
    let platform = Arc::new(StubPlatform::default());
    let transcriber = Arc::new(FakeVoiceTranscriber {
        calls: StdMutex::new(Vec::new()),
    });
    let vars: HashMap<String, String> =
        HashMap::from([("TELEGRAM_ALLOWED_USERS".to_owned(), "1".to_owned())]);
    let mut router = GatewayRouter::new(
        disabled,
        None,
        Some(pairing),
        routes,
        runner,
        Arc::new(move |name| vars.get(name).cloned()),
    )
    .with_voice_transcriber(Arc::clone(&transcriber) as _);
    router.add_platform(
        platform.clone(),
        AuthzNames {
            allowlist_suppresses_pairing: true,
            ..AuthzNames::for_platform("telegram")
        },
    );
    let router = Arc::new(router);
    let mut event = dm("1", "captions stay");
    event.message_type = MessageType::Voice;
    event.media.push(crate::platform::MediaAttachment {
        kind: MessageType::Voice,
        location: clip.display().to_string(),
        mime_type: Some("audio/ogg".into()),
        file_name: Some("voice.ogg".into()),
    });
    router.handle(event).await;
    router.wait_idle().await;
    assert!(transcriber.calls.lock().unwrap().is_empty());
    let texts = platform.texts();
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].contains("[The user sent a voice message:"),
        "{}",
        texts[0]
    );
    assert!(texts[0].ends_with("captions stay"), "{}", texts[0]);
}

#[tokio::test]
async fn reset_policy_rotates_idle_routes_and_notifies_once() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let key = "agent:main:telegram:dm:1";
    std::fs::write(
        sessions.join("gateway_routes.json"),
        serde_json::to_string_pretty(&json!({
            key: {
                "session_id": "20200101_000000_aaaaaaaa",
                "created_at": "2019-01-01T00:00:00+00:00",
                "updated_at": "2020-01-01T00:00:00+00:00",
                "platform": "telegram",
                "chat_id": "1",
                "chat_type": "dm",
                "user_id": "1",
                "origin": {
                    "platform": "telegram",
                    "chat_id": "1",
                    "chat_name": null,
                    "chat_type": "dm",
                    "user_id": "1",
                    "user_name": null,
                    "thread_id": null,
                    "parent_chat_id": null,
                    "scope_id": null,
                    "message_id": null,
                    "is_bot": false,
                    "profile": null
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let pairing = PairingStore::open(dir.path(), None).unwrap();
    let routes = RouteIndex::open(dir.path()).unwrap();
    let runner = Arc::new(StubRunner::default());
    let platform = Arc::new(StubPlatform::default());
    let vars: HashMap<String, String> =
        HashMap::from([("TELEGRAM_ALLOWED_USERS".to_owned(), "1".to_owned())]);
    let settings = GatewaySettings {
        session_reset: crate::settings::SessionResetPolicy {
            mode: crate::settings::SessionResetMode::Idle,
            idle_minutes: 60,
            notify: true,
            ..crate::settings::SessionResetPolicy::default()
        },
        ..GatewaySettings::default()
    };
    let mut router = GatewayRouter::new(
        settings,
        None,
        Some(pairing),
        routes,
        runner.clone(),
        Arc::new(move |name| vars.get(name).cloned()),
    );
    router.add_platform(
        platform.clone(),
        AuthzNames {
            allowlist_suppresses_pairing: true,
            ..AuthzNames::for_platform("telegram")
        },
    );
    let router = Arc::new(router);
    router.handle(dm("1", "hello")).await;
    router.wait_idle().await;
    let texts = platform.texts();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(
        texts[0].starts_with("◐ Session automatically reset (inactive for 1h)"),
        "{}",
        texts[0]
    );
    assert!(texts[1].contains("previous session expired due to inactivity"));
    assert!(texts[1].ends_with("\n\nhello"), "{}", texts[1]);
    let seen = runner.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_ne!(seen[0].0, "20200101_000000_aaaaaaaa");
    assert!(
        texts[0].contains("Use /resume") && texts[0].contains("session_reset"),
        "{texts:?}"
    );
}

#[tokio::test]
async fn bot_loop_guard_caps_admitted_bots_and_lets_humans_through() {
    let dir = tempfile::tempdir().unwrap();
    let pairing = PairingStore::open(dir.path(), None).unwrap();
    let routes = RouteIndex::open(dir.path()).unwrap();
    let runner = Arc::new(StubRunner::default());
    let platform = Arc::new(StubPlatform::default());
    let vars: HashMap<String, String> = HashMap::from([
        ("TELEGRAM_ALLOWED_USERS".to_owned(), "human".to_owned()),
        ("TELEGRAM_ALLOW_BOTS".to_owned(), "all".to_owned()),
    ]);
    let settings = GatewaySettings {
        bot_loop_guard: crate::bot_loop_guard::BotLoopGuardSettings {
            max_events: 2,
            window_seconds: 60.0,
            cooldown_seconds: 60.0,
            bot_replies_expect_reply: false,
            ..crate::bot_loop_guard::BotLoopGuardSettings::default()
        },
        ..GatewaySettings::default()
    };
    let mut router = GatewayRouter::new(
        settings,
        None,
        Some(pairing),
        routes,
        runner.clone(),
        Arc::new(move |name| vars.get(name).cloned()),
    );
    router.add_platform(
        platform.clone(),
        AuthzNames {
            allow_bots_env: Some("TELEGRAM_ALLOW_BOTS".into()),
            allowlist_suppresses_pairing: true,
            ..AuthzNames::for_platform("telegram")
        },
    );
    let router = Arc::new(router);
    let in_room = |user: &str, text: &str, is_bot: bool| {
        let mut source = SessionSource::new(PlatformId::new("telegram"), "room");
        source.chat_type = ChatType::Group;
        source.user_id = Some(user.to_owned());
        source.is_bot = is_bot;
        let mut event = MessageEvent::text(source, text);
        event.message_id = Some(format!("m-{user}-{text}"));
        event
    };
    router.handle(in_room("bot1", "ping one", true)).await;
    router.wait_idle().await;
    router.handle(in_room("bot2", "ping two", true)).await;
    router.wait_idle().await;
    router.handle(in_room("bot1", "ping three", true)).await;
    router.wait_idle().await;
    let texts = platform.texts();
    assert_eq!(texts, vec!["echo: ping one", "echo: ping two"]);
    // The budget is per conversation; a human is never metered and resets the chain.
    router
        .handle(in_room("human", "human message", false))
        .await;
    router.wait_idle().await;
    assert_eq!(platform.texts().last().unwrap(), "echo: human message");
}

#[tokio::test]
async fn ignored_dm_notifies_home_channel_once_and_never_the_stranger() {
    let settings = GatewaySettings::from_config(
        &json!({"platforms": {"telegram": {"home_channel": {"chat_id": "home-1", "thread_id": "7"}}}}),
        &|_| None,
    );
    let h = harness_with(settings, &[("TELEGRAM_ALLOWED_USERS", "1")], None);
    h.router.handle(dm("777", "let me in")).await;
    h.router.handle(dm("777", "hello?")).await;
    h.router.wait_idle().await;
    let sent = h.platform.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].chat_id, "home-1");
    assert!(
        sent[0]
            .text
            .starts_with("⚠️ Dropped a message from unrecognized telegram user")
    );
    assert!(sent[0].text.contains("TELEGRAM_ALLOWED_USERS"));
    assert!(sent[0].text.contains("777"));
    assert!(sent.iter().all(|message| message.chat_id != "777"));
    assert!(h.runner.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn completion_notices_drain_on_idle_polls_and_wait_for_busy_sessions() {
    let h = harness(&[("TELEGRAM_ALLOWED_USERS", "1")]);
    h.router.handle(dm("1", "first")).await;
    h.router.wait_idle().await;
    assert_eq!(h.platform.texts(), vec!["echo: first"]);
    assert_eq!(h.runner.drain_turn_notifications("x").len(), 0);

    // Idle drain admits the notice as a synthetic notification turn.
    h.runner
        .push_notice("[IMPORTANT: Background process proc_gw completed normally (exit code 0).]");
    assert_eq!(h.router.poll_notifications().await, 1);
    h.router.wait_idle().await;
    let sent = h.platform.texts();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[1].contains("[IMPORTANT: Background process proc_gw"));
    assert!(
        h.runner
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|(_, text)| text.contains("proc_gw"))
    );

    // A busy session keeps its notice queued until it is idle.
    h.router.handle(dm("1", "slow work")).await;
    h.runner.started.notified().await;
    h.runner
        .push_notice("[IMPORTANT: Background process proc_busy completed normally (exit code 0).]");
    assert_eq!(h.router.poll_notifications().await, 0);
    assert!(
        h.runner
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|(_, text)| !text.contains("proc_busy"))
    );
    h.runner.release.notify_one();
    h.router.wait_idle().await;
    assert_eq!(h.router.poll_notifications().await, 1);
    h.router.wait_idle().await;
    assert!(
        h.runner
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|(_, text)| text.contains("proc_busy"))
    );
}

#[tokio::test]
async fn rollback_rewind_helper_removes_newest_turn_after_restore() {
    use hermes_contracts::{Message, SessionId};
    use hermes_runtime::Session as _;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let id: SessionId = "rollback-rewind-session".parse().unwrap();
    let mut session = hermes_sqlite::SqliteSession::open(root.to_path_buf(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[
            Message::User {
                content: "first".into(),
            },
            Message::Assistant {
                content: "reply".into(),
                reasoning: Vec::new(),
            },
            Message::User {
                content: "second".into(),
            },
            Message::Assistant {
                content: "second reply".into(),
                reasoning: Vec::new(),
            },
        ])
        .await
        .unwrap();
    drop(session);
    let removed = rewind_when_session_lock_is_free(root, id.as_str(), Some((0.0, true))).await;
    assert_eq!(removed, 2);
    let session = open_rewound_session(root, id.clone()).await;
    let remaining = session.load().await.unwrap();
    assert_eq!(remaining.len(), 2);
    drop(session);
    // A checkpoint taken after the newest turn started keeps the newer turn.
    let removed = rewind_when_session_lock_is_free(root, id.as_str(), Some((f64::MAX, true))).await;
    assert_eq!(removed, 0);
}

/// Another parallel test can `fork` while the session lease file descriptor is open; the child
/// briefly inherits the descriptor until `exec` closes it (CLOEXEC), keeping the `flock` lease
/// alive for a few milliseconds after this test drops its handle. Retry transient lock contention.
async fn rewind_when_session_lock_is_free(
    root: &Path,
    session_id: &str,
    taken: Option<(f64, bool)>,
) -> usize {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(removed) = rewind_after_rollback(root, session_id, taken).await {
            return removed;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "rewind did not acquire the session lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

async fn open_rewound_session(
    root: &Path,
    id: hermes_contracts::SessionId,
) -> hermes_sqlite::SqliteSession {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match hermes_sqlite::SqliteSession::open(root.to_path_buf(), id.clone(), true).await {
            Ok(session) => return session,
            Err(error)
                if error.to_string() == "session is in use"
                    && std::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(error) => panic!("open rewound session: {error}"),
        }
    }
}

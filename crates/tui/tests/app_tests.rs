use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hermes_rpc::{RpcError, error_frame};
use hermes_tui::app::{
    App, ConnectionState, Effect, RECOVERY_LIMIT, RECOVERY_WINDOW_MS, RequestTag,
    plan_gateway_recovery, reconnect_delay_ms,
};
use hermes_tui::ui::render_app_to_string;
use serde_json::{Value, json};

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        if ch == '\n' {
            app.handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
        } else {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
    }
}

fn event(kind: &str, session_id: &str, seq: u64, payload: Value) -> Value {
    json!({
        "type": kind,
        "session_id": session_id,
        "seq": seq,
        "payload": payload,
    })
}

fn boot_app() -> App {
    let mut app = App::new();
    let effects = app.on_connected(1_000);
    assert!(matches!(
        effects.first(),
        Some(Effect::Request {
            tag: RequestTag::ClientCapabilities,
            method,
            ..
        }) if method == "client.capabilities"
    ));
    let create_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::CreateSession { .. },
                ..
            } => Some(tag.clone()),
            _ => None,
        })
        .expect("create effect");
    app.on_response(
        RequestTag::ClientCapabilities,
        Ok(json!({"server_requests": [], "client_activity": false})),
    );
    app.on_response(
        create_tag,
        Ok(json!({
            "session_id": "sess-1234567890abcdef",
            "stored_session_id": "sess-1234567890abcdef",
            "message_count": 0,
            "messages": [],
            "info": {
                "model": "fake-model",
                "provider": "fixture",
                "cwd": "/tmp/project",
                "title": "Test Chat",
                "running": false,
            }
        })),
    );
    app
}

fn submit_effect(effects: &[Effect]) -> (RequestTag, Value) {
    effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag,
                method,
                params,
            } if method == "prompt.submit" => Some((tag.clone(), params.clone())),
            _ => None,
        })
        .expect("prompt.submit effect")
}

#[test]
fn multi_line_input_submits_busy_queues_and_streams_tools() {
    let mut app = boot_app();
    type_text(&mut app, "line one");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
    type_text(&mut app, "line two");
    assert_eq!(app.input, "line one\nline two");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, params) = submit_effect(&effects);
    assert_eq!(params["text"], "line one\nline two");
    assert_eq!(params["session_id"], "sess-1234567890abcdef");
    assert!(app.input.is_empty());
    assert_eq!(app.transcript.last().unwrap().role, hermes_tui::Role::User);
    app.on_response(tag, Ok(json!({"status": "streaming"})));
    assert!(app.running);

    type_text(&mut app, "queued follow up");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.is_empty());
    assert_eq!(app.queued.len(), 1);
    assert!(render_app_to_string(&app, 80, 20).contains("1 queued"));

    let sid = "sess-1234567890abcdef";
    assert!(
        app.on_event_params(&event("message.start", sid, 1, json!({})))
            .is_empty()
    );
    app.on_event_params(&event("message.delta", sid, 2, json!({"text": "Hel"})));
    app.on_event_params(&event(
        "tool.start",
        sid,
        3,
        json!({"tool_id": "t1", "name": "read_file"}),
    ));
    app.on_event_params(&event(
        "tool.complete",
        sid,
        4,
        json!({"tool_id": "t1", "name": "read_file"}),
    ));
    app.on_event_params(&event("message.delta", sid, 5, json!({"text": "lo"})));
    assert_eq!(app.streaming.as_ref().unwrap().text, "Hello");
    let rendered = render_app_to_string(&app, 80, 24);
    assert!(rendered.contains("read_file"), "{rendered}");
    assert!(rendered.contains("Hello"), "{rendered}");

    let effects = app.on_event_params(&event(
        "message.complete",
        sid,
        6,
        json!({
            "text": "Hello",
            "status": "complete",
            "response_previewed": true,
            "usage": {"model": "fake-model", "input": 3, "output": 2, "total": 42, "calls": 1}
        }),
    ));
    assert!(!app.running);
    assert!(app.streaming.is_none());
    assert_eq!(app.usage.as_ref().unwrap().total, 42);
    let assistant = app
        .transcript
        .iter()
        .rev()
        .find(|entry| entry.role == hermes_tui::Role::Assistant)
        .expect("assistant transcript entry");
    assert_eq!(assistant.text, "Hello");
    assert_eq!(assistant.tools.len(), 1);
    assert_eq!(assistant.tools[0].name, "read_file");

    // Queued follow-up drains after completion.
    let effects = app.on_response(
        effects
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Request { tag, .. } => Some(tag),
                _ => None,
            })
            .expect("queued submit tag"),
        Ok(json!({"status": "streaming"})),
    );
    assert!(effects.is_empty());
    assert_eq!(app.transcript.last().unwrap().text, "queued follow up");

    let rendered = render_app_to_string(&app, 80, 24);
    assert!(rendered.contains("Hello"), "{rendered}");
    assert!(rendered.contains("42 tok"), "{rendered}");
    assert!(rendered.contains("fake-model"), "{rendered}");
    assert!(rendered.contains("Test Chat"), "{rendered}");
}

#[test]
fn duplicate_and_stale_events_are_ignored() {
    let mut app = boot_app();
    let sid = "sess-1234567890abcdef";
    app.on_event_params(&event("message.start", sid, 1, json!({})));
    app.on_event_params(&event("message.delta", sid, 2, json!({"text": "a"})));
    app.on_event_params(&event("message.delta", sid, 2, json!({"text": "a"})));
    app.on_event_params(&event("message.delta", sid, 1, json!({"text": "old"})));
    app.on_event_params(&event(
        "message.delta",
        "other-session",
        3,
        json!({"text": "x"}),
    ));
    assert_eq!(app.streaming.as_ref().unwrap().text, "a");
    assert_eq!(app.last_seq, 2);
}

#[test]
fn slash_palette_and_commands_cover_list_resume_new_status_and_fallback() {
    let mut app = boot_app();
    type_text(&mut app, "/resu");
    let matches = app.palette_matches();
    assert!(matches.iter().any(|command| command.name == "resume"));
    assert_eq!(matches.len(), 1);
    let rendered = render_app_to_string(&app, 80, 24);
    assert!(rendered.contains("/resume"), "{rendered}");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input, "/resume ");
    app.set_input("/resume");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ListSessions,
                method,
                ..
            } if method == "session.list" => Some(tag.clone()),
            _ => None,
        })
        .expect("session.list effect");
    app.on_response(
        tag,
        Ok(json!({"sessions": [
            {"id": "old-session-1234567890", "title": "Old One", "preview": "hi there", "message_count": 4},
            {"id": "newer-session-abcdef", "title": "Newer", "preview": "latest", "message_count": 2}
        ]})),
    );
    assert!(app.overlay.is_some());
    let rendered = render_app_to_string(&app, 80, 24);
    assert!(rendered.contains("Old One"), "{rendered}");
    assert!(rendered.contains("Newer"), "{rendered}");
    assert!(rendered.contains("quick pick"), "{rendered}");
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { target, .. },
                method,
                params,
            } if method == "session.resume" => {
                assert_eq!(params["session_id"], "newer-session-abcdef");
                assert_eq!(target, "newer-session-abcdef");
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("resume effect");
    assert!(app.overlay.is_none());
    let effects = app.on_response(
        resume_tag,
        Ok(json!({
            "session_id": "newer-session-abcdef",
            "message_count": 2,
            "messages": [
                {"role": "user", "text": "hello"},
                {"role": "assistant", "text": "world"}
            ],
            "info": {"model": "m2", "provider": "p2", "title": "Newer", "cwd": "/tmp"},
            "running": false,
            "status": "idle",
            "open_requests": []
        })),
    );
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::SyncEvents { apply: false, .. }, method, .. }
            if method == "session.events.since"
    )));
    assert_eq!(app.session_id.as_deref(), Some("newer-session-abcdef"));
    let rendered = render_app_to_string(&app, 80, 24);
    assert!(rendered.contains("hello"), "{rendered}");
    assert!(rendered.contains("world"), "{rendered}");
    assert!(rendered.contains("m2"), "{rendered}");

    // /new closes the idle session and creates a titled replacement.
    app.set_input("/new demo title");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "session.close"
    )));
    let create_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::CreateSession { title, .. },
                method,
                params,
            } if method == "session.create" => {
                assert_eq!(title.as_deref(), Some("demo title"));
                assert_eq!(params["title"], "demo title");
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("create effect");
    app.on_response(
        create_tag,
        Ok(json!({
            "session_id": "third-session-000000000",
            "message_count": 0,
            "messages": [],
            "info": {"model": "m3", "provider": "p3", "title": "demo title", "cwd": "/tmp"}
        })),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Started session"))
    );
    assert_eq!(app.session_id.as_deref(), Some("third-session-000000000"));

    // /status forwards the gateway's bounded status text.
    app.set_input("/status");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let status_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SessionStatus { .. },
                method,
                ..
            } if method == "session.status" => Some(tag.clone()),
            _ => None,
        })
        .expect("status effect");
    app.on_response(
        status_tag,
        Ok(json!({"output": "Session: third\nStatus: idle\n"})),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Status: idle"))
    );

    // Unknown slash commands fall through to slash.exec and surface -32601.
    app.set_input("/model gpt");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let slash_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                params,
            } if method == "slash.exec" => {
                assert_eq!(command, "model gpt");
                assert_eq!(params["command"], "model gpt");
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("slash.exec effect");
    app.on_response(
        slash_tag,
        Err(RpcError::new(-32601, "unknown method: slash.exec")),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("slash.exec"))
    );

    // !cmd falls through to shell.exec (also unported).
    app.set_input("!ls -la");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::ShellExec { command, .. }, method, .. }
            if method == "shell.exec" && command == "ls -la"
    )));
}

#[test]
fn picker_quick_pick_new_and_cancel_keys() {
    let mut app = boot_app();
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: vec![
            hermes_tui::protocol::SessionRow {
                id: "one-111111111111".to_owned(),
                title: "One".to_owned(),
                preview: "first".to_owned(),
                ..Default::default()
            },
            hermes_tui::protocol::SessionRow {
                id: "two-222222222222".to_owned(),
                title: "Two".to_owned(),
                preview: "second".to_owned(),
                ..Default::default()
            },
        ],
        selected: 0,
    });
    let effects = app.handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE));
    assert!(matches!(
        effects.first(),
        Some(Effect::Request { tag: RequestTag::ResumeSession { target, .. }, method, .. })
            if method == "session.resume" && target == "two-222222222222"
    ));
    assert!(app.overlay.is_none());

    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: Vec::new(),
        selected: 0,
    });
    let effects = app.handle_key(key(KeyCode::Char('n'), KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "session.create"
    )));

    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: Vec::new(),
        selected: 0,
    });
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.overlay.is_none());
}

#[test]
fn approval_prompts_answer_deny_quick_pick_and_render() {
    let mut app = boot_app();
    let effects = app.on_server_request(
        json!("srq-approval-1"),
        "approval",
        &json!({
            "session_id": "sess-1234567890abcdef",
            "description": "Run a dangerous command",
            "command": "rm -rf /tmp/example",
            "allow_permanent": true
        }),
    );
    assert!(effects.is_empty());
    assert!(app.visible_prompt().is_some());
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(rendered.contains("rm -rf /tmp/example"), "{rendered}");
    assert!(rendered.contains("Allow once"), "{rendered}");
    assert!(rendered.contains("Always allow"), "{rendered}");
    assert!(rendered.contains("Deny"), "{rendered}");
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-approval-1"),
            result: json!({"choice": "session"}),
        }]
    );
    assert!(app.prompts.is_empty());

    // Esc denies; quick-pick letter works too.
    app.on_server_request(
        json!("srq-approval-2"),
        "approval",
        &json!({"command": "echo hi"}),
    );
    let effects = app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-approval-2"),
            result: json!({"choice": "deny"}),
        }]
    );
    app.on_server_request(
        json!("srq-approval-3"),
        "approval",
        &json!({"command": "echo hi", "allow_permanent": false, "smart_denied": true}),
    );
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(!rendered.contains("Always allow"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Char('o'), KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-approval-3"),
            result: json!({"choice": "once"}),
        }]
    );
}

#[test]
fn clarify_prompts_batch_answers_cancel_and_prefill() {
    let mut app = boot_app();
    let params = json!({
        "session_id": "sess-1234567890abcdef",
        "questions": [
            {"qid": "q1", "question": "Pick a color", "choices": ["red", "blue"]},
            {"qid": "q2", "question": "Why?"}
        ]
    });
    assert!(
        app.on_server_request(json!("srq-clarify-1"), "clarify", &params)
            .is_empty()
    );
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(rendered.contains("Pick a color"), "{rendered}");
    assert!(rendered.contains("red"), "{rendered}");
    // Quick-pick second choice, then type a free-text answer for question 2.
    assert!(
        app.handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE))
            .is_empty()
    );
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(rendered.contains("Why?"), "{rendered}");
    assert!(rendered.contains("Clarify 2/2"), "{rendered}");
    type_text(&mut app, "because");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-clarify-1"),
            result: json!({
                "answers": {"q1": "blue", "q2": "because"},
                "outcome": "submitted"
            }),
        }]
    );

    // Esc cancels all remaining questions.
    assert!(
        app.on_server_request(json!("srq-clarify-2"), "clarify", &params)
            .is_empty()
    );
    let effects = app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-clarify-2"),
            result: json!({"answers": null, "outcome": "cancelled"}),
        }]
    );

    // Reconnect replay with a locked answer resumes on the first unanswered question.
    let replay = json!({
        "session_id": "sess-1234567890abcdef",
        "questions": [
            {"qid": "q1", "question": "Pick a color", "choices": ["red", "blue"]},
            {"qid": "q2", "question": "Why?"}
        ],
        "answers": {"q1": "red"}
    });
    assert!(
        app.on_server_request(json!("srq-clarify-3"), "clarify", &replay)
            .is_empty()
    );
    type_text(&mut app, "because");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Respond { result, .. }]
            if result["answers"]["q1"] == "red" && result["answers"]["q2"] == "because"
    ));

    // Empty question list answers immediately with {}.
    let effects = app.on_server_request(
        json!("srq-clarify-4"),
        "clarify",
        &json!({"session_id": "sess-1234567890abcdef", "questions": []}),
    );
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-clarify-4"),
            result: json!({}),
        }]
    );
}

#[test]
fn masked_value_prompts_do_not_render_secret_and_unsupported_requests_decline() {
    let mut app = boot_app();
    assert!(
        app.on_server_request(
            json!("srq-sudo"),
            "sudo",
            &json!({"session_id": "sess-1234567890abcdef", "command": "apt install thing"})
        )
        .is_empty()
    );
    type_text(&mut app, "hunter2");
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(!rendered.contains("hunter2"), "{rendered}");
    assert!(rendered.contains("•"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-sudo"),
            result: json!({"value": "hunter2"}),
        }]
    );

    assert!(app.on_server_request(
        json!("srq-secret"),
        "secret",
        &json!({"session_id": "sess-1234567890abcdef", "env_var": "API_KEY", "prompt": "Paste API key"})
    ).is_empty());
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(rendered.contains("Paste API key"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-secret"),
            result: json!({"value": ""}),
        }]
    );

    let effects = app.on_server_request(
        json!("srq-preview"),
        "preview.read",
        &json!({"session_id": "sess-1234567890abcdef"}),
    );
    assert_eq!(
        effects,
        vec![Effect::RespondError {
            id: json!("srq-preview"),
            code: -32601,
            message: hermes_rpc::unknown_method_message("preview.read"),
        }]
    );

    // A prompt for another session is deferred until that session is active.
    assert!(
        app.on_server_request(
            json!("srq-other"),
            "approval",
            &json!({"session_id": "other-session", "command": "echo other"})
        )
        .is_empty()
    );
    assert!(app.visible_prompt().is_none());
    assert_eq!(app.prompts.len(), 1);
    // request.cancel withdraws it.
    app.on_event_params(&event(
        "request.cancel",
        "other-session",
        1,
        json!({"id": "srq-other", "method": "approval", "reason": "interrupted"}),
    ));
    assert!(app.prompts.is_empty());
}

#[test]
fn recovery_plan_budget_matches_upstream() {
    let none = plan_gateway_recovery(None, None, &[], 1_000);
    assert!(!none.recover);
    assert!(none.session_id.is_none());

    let first = plan_gateway_recovery(Some("s1"), None, &[], 1_000);
    assert!(first.recover);
    assert_eq!(first.attempts, vec![1_000]);
    assert_eq!(first.session_id.as_deref(), Some("s1"));

    let second = plan_gateway_recovery(None, Some("s1"), &first.attempts, 2_000);
    assert!(second.recover);
    assert_eq!(second.attempts.len(), 2);
    let third = plan_gateway_recovery(Some("s1"), None, &second.attempts, 3_000);
    assert!(third.recover);
    assert_eq!(third.attempts.len(), RECOVERY_LIMIT);

    let exhausted = plan_gateway_recovery(Some("s1"), None, &third.attempts, 4_000);
    assert!(!exhausted.recover);
    assert_eq!(exhausted.attempts.len(), RECOVERY_LIMIT);

    let after_window = plan_gateway_recovery(
        Some("s1"),
        None,
        &third.attempts,
        1_000 + RECOVERY_WINDOW_MS,
    );
    assert!(after_window.recover);
    assert_eq!(
        after_window.attempts,
        vec![2_000, 3_000, 1_000 + RECOVERY_WINDOW_MS]
    );

    assert_eq!(reconnect_delay_ms(1), 100);
    assert!(reconnect_delay_ms(3) >= reconnect_delay_ms(2));
}

#[test]
fn disconnect_schedules_bounded_reconnect_and_preserves_live_turn() {
    let mut app = boot_app();
    let sid = "sess-1234567890abcdef";
    app.set_input("hello");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, _) = submit_effect(&effects);
    app.on_response(tag, Ok(json!({"status": "streaming"})));
    app.on_event_params(&event("message.start", sid, 1, json!({})));
    app.on_event_params(&event("message.delta", sid, 2, json!({"text": "partial"})));
    app.on_event_params(&event(
        "tool.start",
        sid,
        3,
        json!({"tool_id": "t1", "name": "read_file"}),
    ));

    let now = 10_000;
    let effects = app.on_disconnected("socket closed", now);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Reconnect { delay_ms: 100 }]
    ));
    assert!(matches!(
        app.connection,
        ConnectionState::Reconnecting { attempt: 1 }
    ));
    assert_eq!(app.streaming.as_ref().unwrap().text, "partial");
    assert!(app.running);
    assert_eq!(app.transcript.last().unwrap().role, hermes_tui::Role::User);

    // Reconnect: capabilities + recover-resume, keeping local live state.
    let effects = app.on_connected(now + 100);
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::ResumeSession { target, recover: true, .. }, method, .. }
            if method == "session.resume" && target == sid
    )));
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { .. },
                ..
            } => Some(tag.clone()),
            _ => None,
        })
        .unwrap();
    let effects = app.on_response(
        resume_tag,
        Ok(json!({
            "session_id": sid,
            "message_count": 0,
            "messages": [],
            "running": true,
            "status": "working",
            "info": {"model": "fake-model", "provider": "fixture", "title": "Test Chat"},
            "open_requests": []
        })),
    );
    let sync_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SyncEvents { apply: true, .. },
                method,
                params,
            } if method == "session.events.since" => {
                assert_eq!(params["last_seen"], 3);
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("replay sync effect");
    // Missed events from the still-running turn replay without duplicating the user prompt.
    let effects = app.on_response(
        sync_tag,
        Ok(json!({
            "events": [
                event("message.delta", sid, 4, json!({"text": " continued"})),
                event("tool.complete", sid, 5, json!({"tool_id": "t1", "name": "read_file"})),
                event("message.complete", sid, 6, json!({
                    "text": "partial continued",
                    "status": "complete",
                    "response_previewed": true
                }))
            ],
            "latest_seq": 6,
            "truncated": false,
            "epoch": "epoch-1",
            "open_requests": []
        })),
    );
    assert!(effects.is_empty());
    assert!(!app.running);
    assert!(app.streaming.is_none());
    assert_eq!(app.last_seq, 6);
    let users = app
        .transcript
        .iter()
        .filter(|entry| entry.role == hermes_tui::Role::User)
        .count();
    assert_eq!(users, 1);
    let assistant = app
        .transcript
        .iter()
        .rev()
        .find(|entry| entry.role == hermes_tui::Role::Assistant)
        .unwrap();
    assert_eq!(assistant.text, "partial continued");
    assert_eq!(assistant.tools.len(), 1);
    assert_eq!(
        assistant.tools[0].status,
        hermes_tui::protocol::ToolStatus::Complete
    );

    // Exhaust the recovery budget.
    let mut now = 20_000;
    for attempt in 1..=RECOVERY_LIMIT + 1 {
        app.running = true;
        app.streaming = Some(hermes_tui::StreamingTurn::default());
        let effects = app.on_disconnected("dropped", now);
        if attempt <= RECOVERY_LIMIT {
            assert!(matches!(effects.as_slice(), [Effect::Reconnect { .. }]));
        } else {
            assert!(effects.is_empty());
        }
        now += 100;
    }
    assert!(matches!(
        app.connection,
        ConnectionState::Disconnected { .. }
    ));
}

#[test]
fn resume_snapshot_is_authoritative_when_turn_finished_offline_and_missing_session_recovers() {
    let mut app = boot_app();
    let sid = "sess-1234567890abcdef";
    app.set_input("hi");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, _) = submit_effect(&effects);
    app.on_response(tag, Ok(json!({"status": "streaming"})));
    app.on_event_params(&event("message.start", sid, 1, json!({})));

    app.on_disconnected("lost", 1_000);
    let effects = app.on_connected(1_200);
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { .. },
                ..
            } => Some(tag.clone()),
            _ => None,
        })
        .unwrap();
    // Turn completed while offline: snapshot carries the full transcript.
    let effects = app.on_response(
        resume_tag,
        Ok(json!({
            "session_id": sid,
            "message_count": 2,
            "messages": [
                {"role": "user", "text": "hi"},
                {"role": "assistant", "text": "finished offline"}
            ],
            "running": false,
            "status": "idle",
            "info": {"model": "fake-model", "provider": "fixture", "title": "Test Chat"},
            "open_requests": []
        })),
    );
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request {
            tag: RequestTag::SyncEvents { apply: false, .. },
            ..
        }
    )));
    assert!(!app.running);
    assert!(app.streaming.is_none());
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text == "finished offline")
    );
    // Old events must not be replayed into the snapshot-derived transcript.
    let sync_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SyncEvents { .. },
                ..
            } => Some(tag.clone()),
            _ => None,
        })
        .unwrap();
    let effects = app.on_response(
        sync_tag,
        Ok(json!({
            "events": [
                event("message.delta", sid, 1, json!({"text": "stale"})),
                event("message.complete", sid, 2, json!({"text": "stale"}))
            ],
            "latest_seq": 2,
            "truncated": false,
            "epoch": "epoch",
            "open_requests": []
        })),
    );
    assert!(effects.is_empty());
    assert!(!app.transcript.iter().any(|entry| entry.text == "stale"));
    assert_eq!(app.last_seq, 2);

    // A reconnected gateway that forgot the live session starts a fresh one.
    app.on_disconnected("restarted", 2_000);
    let effects = app.on_connected(2_100);
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { recover: true, .. },
                ..
            } => Some(tag.clone()),
            _ => None,
        })
        .unwrap();
    let effects = app.on_response(resume_tag, Err(RpcError::new(4007, "session not found")));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Request { tag: RequestTag::CreateSession { announce: true, .. }, method, .. }]
            if method == "session.create"
    ));
    assert!(app.session_id.is_none());
}

#[test]
fn interrupt_clear_exit_and_line_continuation_keys() {
    let mut app = boot_app();
    type_text(&mut app, "line\\");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.input, "line\n");
    type_text(&mut app, "more");
    assert_eq!(app.input, "line\nmore");
    // Ctrl+C clears a non-empty draft when idle.
    app.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(app.input.is_empty());
    // Ctrl+C with nothing pending exits.
    let effects = app.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(effects, vec![Effect::Quit]);
    // Ctrl+L starts a new session.
    let effects = app.handle_key(key(KeyCode::Char('l'), KeyModifiers::CONTROL));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "session.create"
    )));

    // While running Ctrl+C interrupts instead of quitting.
    app.set_input("go");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, _) = submit_effect(&effects);
    app.on_response(tag, Ok(json!({"status": "streaming"})));
    let effects = app.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Request { tag: RequestTag::Interrupt { .. }, method, .. }]
            if method == "session.interrupt"
    ));
    app.set_input("/stop");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Request {
            tag: RequestTag::Interrupt { .. },
            ..
        }]
    ));
}

#[test]
fn transcript_modal_and_small_terminal_rendering() {
    let mut app = boot_app();
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: Vec::new(),
        selected: 0,
    });
    let picker = render_app_to_string(&app, 50, 10);
    assert!(picker.contains("No stored sessions"), "{picker}");
    app.overlay = None;

    // A very small terminal still renders without panicking.
    let tiny = render_app_to_string(&app, 20, 5);
    assert!(tiny.contains("connected"), "{tiny}");
    app.set_input("draft");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
    type_text(&mut app, "second line");
    app.notice = None;
    let rendered = render_app_to_string(&app, 60, 14);
    assert!(rendered.contains("draft"), "{rendered}");
    assert!(rendered.contains("second line"), "{rendered}");
    assert!(rendered.contains("Enter send"), "{rendered}");

    // Scrolling moves the transcript window.
    app.set_input("");
    for index in 0..30 {
        app.append_system(format!("system row {index}"));
    }
    let bottom = render_app_to_string(&app, 60, 12);
    assert!(bottom.contains("system row 29"), "{bottom}");
    for _ in 0..5 {
        app.handle_key(key(KeyCode::PageUp, KeyModifiers::NONE));
    }
    let scrolled = render_app_to_string(&app, 60, 12);
    assert!(!scrolled.contains("system row 29"), "{scrolled}");
}

#[test]
fn reset_step_and_cancel_error_frame_imports() {
    // Keep the imported wire helper exercised so protocol error handling stays bounded.
    let frame = error_frame(json!(7), -32601, "unknown method: x");
    assert_eq!(frame["error"]["code"], -32601);
}

#[test]
fn session_history_and_usage_protocol_parsers_track_gateway_shapes() {
    let history = hermes_tui::protocol::parse_session_history(&json!({
        "count": 2,
        "messages": [
            {"role": "user", "text": "hello"},
            {"role": "assistant", "text": "world"}
        ]
    }));
    assert_eq!(history.count, 2);
    assert_eq!(history.messages.len(), 2);
    assert_eq!(history.messages[0].role, "user");
    assert_eq!(history.messages[1].text, "world");

    let usage = hermes_tui::protocol::parse_session_usage(&json!({
        "model": "fake-model",
        "input": 10,
        "output": 4,
        "reasoning": 1,
        "prompt": 12,
        "completion": 4,
        "total": 16,
        "calls": 2,
        "cache_read": 2,
        "cache_write": 0,
        "cost_usd": 0.5
    }));
    assert_eq!(usage.model, "fake-model");
    assert_eq!(usage.total, 16);
    assert_eq!(usage.calls, 2);
    assert_eq!(usage.reasoning, 1);
    assert_eq!(usage.cost_usd, Some(0.5));
}

#[test]
fn slash_palette_aliases_and_help_cover_new_commands() {
    let mut app = boot_app();
    for (prefix, canonical) in [
        ("/comp", "compress"),
        ("/compact", "compress"),
        ("/rew", "rewind"),
        ("/bran", "branch"),
        ("/fork", "branch"),
        ("/cro", "cron"),
        ("/appr", "approvals"),
    ] {
        app.set_input(prefix);
        let matches = app.palette_matches();
        assert!(
            matches.iter().any(|command| command.name == canonical),
            "{prefix} matched {matches:?}"
        );
    }
    app.set_input("/help");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.is_empty());
    let rendered = render_app_to_string(&app, 200, 60);
    assert!(rendered.contains("/rewind"), "{rendered}");
    assert!(rendered.contains("/branch"), "{rendered}");
    assert!(rendered.contains("/compress"), "{rendered}");
    assert!(rendered.contains("aliases: /compact"), "{rendered}");
    assert!(rendered.contains("aliases: /fork"), "{rendered}");
    assert!(rendered.contains("/cron"), "{rendered}");
}

#[test]
fn slash_branch_response_switches_to_the_child_session() {
    let mut app = boot_app();
    let parent = app.session_id.clone().unwrap();
    app.set_input("/branch Copy");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let slash_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                ..
            } if method == "slash.exec" && command == "branch Copy" => Some(tag.clone()),
            _ => None,
        })
        .expect("slash.exec effect for branch");
    let child = "child-session-123456";
    let effects = app.on_response(
        slash_tag,
        Ok(json!({
            "output": "⑂ Branched to Copy (1 message copied)\nOriginal: parent\nBranch: child-session-123456",
            "branched_session_id": child,
            "branched_from": parent
        })),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Branched to Copy"))
    );
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { target, .. },
                method,
                params,
            } if method == "session.resume" => {
                assert_eq!(target, child);
                assert_eq!(params["session_id"], child);
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("branch switches with session.resume");
    assert_eq!(app.notice.as_deref(), Some("Switching to branch…"));
    app.on_response(
        resume_tag,
        Ok(json!({
            "session_id": child,
            "message_count": 1,
            "messages": [{"role": "user", "text": "hello"}],
            "info": {"model": "fake-model", "provider": "fixture", "title": "Copy"},
            "running": false,
            "status": "idle",
            "open_requests": []
        })),
    );
    assert_eq!(app.session_id.as_deref(), Some(child));
    assert!(app.transcript.iter().any(|entry| entry.text == "hello"));
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("Session resumed"))
    );
}

#[test]
fn slash_rewind_fork_prefills_and_switches_while_preserving_input() {
    let mut app = boot_app();
    app.set_input("/rewind fork 2");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let slash_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                ..
            } if method == "slash.exec" && command == "rewind fork 2" => Some(tag.clone()),
            _ => None,
        })
        .expect("slash.exec effect for rewind fork");
    let child = "fork-session-123456";
    let effects = app.on_response(
        slash_tag,
        Ok(json!({
            "type": "prefill",
            "message": "second prompt",
            "notice": "⑂ Forked before prompt 2; the original session is unchanged.",
            "branched_session_id": child
        })),
    );
    assert_eq!(app.input, "second prompt");
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Forked before prompt 2"))
    );
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { target, .. },
                method,
                ..
            } if method == "session.resume" => {
                assert_eq!(target, child);
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("fork switches to child");
    app.on_response(
        resume_tag,
        Ok(json!({
            "session_id": child,
            "message_count": 2,
            "messages": [
                {"role": "user", "text": "first"},
                {"role": "assistant", "text": "one"}
            ],
            "info": {"title": "branch"},
            "running": false,
            "status": "idle",
            "open_requests": []
        })),
    );
    assert_eq!(app.session_id.as_deref(), Some(child));
    assert_eq!(app.input, "second prompt");
}

#[test]
fn slash_compress_and_backend_errors_surface_clear_output() {
    let mut app = boot_app();
    app.set_input("/compress");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let slash_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                ..
            } if method == "slash.exec" && command == "compress" => Some(tag.clone()),
            _ => None,
        })
        .expect("slash.exec effect for compress");
    let effects = app.on_response(
        slash_tag,
        Ok(json!({
            "output": "Compression is not supported by this backend yet: use the classic CLI."
        })),
    );
    assert!(effects.is_empty());
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("not supported by this backend yet"))
    );

    app.set_input("/branch");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let slash_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                ..
            } if method == "slash.exec" && command == "branch" => Some(tag.clone()),
            _ => None,
        })
        .expect("slash.exec effect for branch");
    let effects = app.on_response(slash_tag, Err(RpcError::new(4008, "nothing to branch")));
    assert!(effects.is_empty());
    assert!(
        app.transcript.iter().any(|entry| {
            entry.role == hermes_tui::Role::Error
                && entry.text.contains("/branch failed: nothing to branch")
        }),
        "{:?}",
        app.transcript
    );
    assert_eq!(
        app.notice.as_deref(),
        Some("/branch not available on this backend")
    );
}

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
    boot_app_with(hermes_tui::AppOptions::interactive())
}

fn boot_app_with(options: hermes_tui::AppOptions) -> App {
    let mut app = App::with_options(options);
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
        ..Default::default()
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
        ..Default::default()
    });
    let effects = app.handle_key(key(KeyCode::Char('n'), KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "session.create"
    )));

    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: Vec::new(),
        selected: 0,
        ..Default::default()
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
fn mcp_elicitation_clarify_card_answers_and_mcp_progress_updates_the_notice() {
    let mut app = boot_app();
    let params = json!({
        "session_id": "sess-1234567890abcdef",
        "questions": [{
            "qid": "q0",
            "question": "fake asks: Approve access? token=[REDACTED] (required)",
            "choices": ["Yes", "No"],
            "multi_select": false
        }]
    });
    assert!(
        app.on_server_request(json!("srq-mcp-elicit"), "clarify", &params)
            .is_empty()
    );
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(rendered.contains("Approve access"), "{rendered}");
    assert!(rendered.contains("Yes"), "{rendered}");
    assert!(rendered.contains("No"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Char('1'), KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-mcp-elicit"),
            result: json!({
                "answers": {"q0": "Yes"},
                "outcome": "submitted"
            }),
        }]
    );
    assert!(
        app.on_event_params(&event(
            "mcp.progress",
            "sess-1234567890abcdef",
            5,
            json!({"progress": 1, "total": 2, "message": "stage one"})
        ))
        .is_empty()
    );
    assert_eq!(app.notice.as_deref(), Some("MCP: stage one"));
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
        ..Default::default()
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

#[test]
fn rich_markdown_code_highlighting_and_theme_commands_render() {
    let mut app = boot_app();
    app.transcript.push(hermes_tui::TranscriptEntry {
        role: hermes_tui::Role::Assistant,
        text: "# Heading\n- bullet with **bold** and `code` and [link](https://example.com)\n```rust\nfn main() { let x = 42; // note\n}\n```\n> quoted line".to_owned(),
        tools: Vec::new(),
    });
    let rendered = render_app_to_string(&app, 90, 32);
    assert!(rendered.contains("Heading"), "{rendered}");
    assert!(rendered.contains("• bullet"), "{rendered}");
    assert!(rendered.contains("bold"), "{rendered}");
    assert!(rendered.contains("code"), "{rendered}");
    assert!(
        rendered.contains("link (https://example.com)"),
        "{rendered}"
    );
    assert!(rendered.contains("┌─ rust"), "{rendered}");
    assert!(rendered.contains("fn main"), "{rendered}");
    assert!(rendered.contains("42"), "{rendered}");
    assert!(rendered.contains("│ quoted line"), "{rendered}");
    assert!(!rendered.contains("```"), "{rendered}");

    // Keyword/string/number/comment token styles are exposed for code fences.
    let palette = hermes_tui::theme::DARK_PALETTE;
    let base = ratatui::style::Style::default();
    let spans = hermes_tui::markdown::highlight_code_line(
        "fn main() { let x = 42; }",
        "rust",
        &palette,
        base,
    );
    let keyword = spans
        .iter()
        .find(|span| span.content.as_ref() == "fn")
        .unwrap();
    assert_eq!(keyword.style.fg, Some(palette.syntax_keyword));
    let number = spans
        .iter()
        .find(|span| span.content.as_ref() == "42")
        .unwrap();
    assert_eq!(number.style.fg, Some(palette.syntax_number));
    let comment_spans =
        hermes_tui::markdown::highlight_code_line("// comment", "rust", &palette, base);
    assert_eq!(comment_spans[0].style.fg, Some(palette.syntax_comment));

    let dark_user = app.theme.palette.user;
    app.set_input("/theme light");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.is_empty());
    assert_eq!(app.theme.name, hermes_tui::ThemeName::Light);
    assert_ne!(app.theme.palette.user, dark_user);
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Theme set to light"))
    );
    app.set_input("/theme");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Theme: light"))
    );
    app.set_input("/theme neon");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("/theme [dark|light|auto]"))
    );

    // Pure auto-detection respects explicit overrides and COLORFGBG.
    assert!(hermes_tui::theme::detect_light_mode(|name| {
        (name == "HERMES_TUI_THEME").then(|| "light".to_owned())
    }));
    assert!(!hermes_tui::theme::detect_light_mode(|name| {
        (name == "COLORFGBG").then(|| "15;0".to_owned())
    }));
    assert!(hermes_tui::theme::detect_light_mode(|name| {
        (name == "COLORFGBG").then(|| "0;15".to_owned())
    }));
}

#[test]
fn queue_editing_steer_and_status_commands() {
    let mut app = boot_app();
    let sid = "sess-1234567890abcdef";
    app.set_input("hello");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, _) = submit_effect(&effects);
    app.on_response(tag, Ok(json!({"status": "streaming"})));
    app.on_event_params(&event("message.start", sid, 1, json!({})));
    assert!(app.running);

    type_text(&mut app, "first queued");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    type_text(&mut app, "second queued");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.queued.len(), 2);
    assert!(render_app_to_string(&app, 80, 20).contains("2 queued"));

    app.set_input("/queue");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let rendered = render_app_to_string(&app, 90, 30);
    assert!(rendered.contains("Queued messages (2)"), "{rendered}");
    assert!(rendered.contains("first queued"), "{rendered}");

    app.set_input("/queue edit 1 edited first");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.queued[0], "edited first");
    app.set_input("/queue move 1 2");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.queued[0], "second queued");
    assert_eq!(app.queued[1], "edited first");
    app.set_input("/queue remove 2");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.queued.len(), 1);
    app.set_input("/queue add third");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.queued.len(), 2);

    // Steer a queued item through session.steer, then a direct /steer.
    app.set_input("/queue steer 2");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (steer_tag, steer_params) = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::Steer { .. },
                method,
                params,
            } if method == "session.steer" => Some((tag.clone(), params.clone())),
            _ => None,
        })
        .expect("queue steer effect");
    assert_eq!(steer_params["text"], "third");
    assert_eq!(app.queued.len(), 1);
    app.on_response(steer_tag, Ok(json!({"status": "queued", "text": "third"})));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Steer queued"))
    );

    app.set_input("/steer focus on tests");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let steer_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::Steer { .. },
                method,
                params,
            } if method == "session.steer" => {
                assert_eq!(params["text"], "focus on tests");
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("direct steer effect");
    // A rejected steer requeues the words so they are not lost.
    app.on_response(steer_tag, Ok(json!({"status": "rejected"})));
    assert!(app.queued.iter().any(|item| item == "focus on tests"));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("queued"))
    );

    app.set_input("/queue clear");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.queued.is_empty());
    app.set_input("/queue list");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Queue is empty"))
    );
}

#[test]
fn copy_export_and_slash_palette_enhancements() {
    let mut app = boot_app();
    let dir = tempfile::tempdir().unwrap();
    app.append_system("hello there");
    app.transcript.push(hermes_tui::TranscriptEntry {
        role: hermes_tui::Role::User,
        text: "question".to_owned(),
        tools: Vec::new(),
    });
    app.transcript.push(hermes_tui::TranscriptEntry {
        role: hermes_tui::Role::Assistant,
        text: "first reply".to_owned(),
        tools: Vec::new(),
    });
    app.transcript.push(hermes_tui::TranscriptEntry {
        role: hermes_tui::Role::Assistant,
        text: "## second reply".to_owned(),
        tools: Vec::new(),
    });

    app.set_input("/copy");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Local {
            action: hermes_tui::LocalAction::CopyText { text }
        }] if text == "## second reply"
    ));
    app.set_input("/copy 1");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Local {
            action: hermes_tui::LocalAction::CopyText { text }
        }] if text == "first reply"
    ));
    app.set_input("/copy all");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let Effect::Local {
        action: hermes_tui::LocalAction::CopyText { text },
    } = &effects[0]
    else {
        panic!("expected copy effect: {effects:?}");
    };
    assert!(text.contains("# Test Chat"));
    assert!(text.contains("first reply"));

    let export_path = dir.path().join("transcript.md");
    app.set_input(format!("/export {}", export_path.display()));
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let Effect::Local {
        action: hermes_tui::LocalAction::WriteFile { path, content },
    } = &effects[0]
    else {
        panic!("expected write effect: {effects:?}");
    };
    assert_eq!(path, &export_path.to_string_lossy());
    assert!(content.contains("# Test Chat"));
    assert!(content.contains("## User"));
    assert!(content.contains("hello there"));
    assert!(content.contains("## Hermes"));
    assert!(content.contains("first reply"));

    // Palette matches aliases, name substrings and descriptions.
    app.set_input("/q");
    assert!(
        app.palette_matches()
            .iter()
            .any(|command| command.name == "queue")
    );
    app.set_input("/save");
    assert!(
        app.palette_matches()
            .iter()
            .any(|command| command.name == "export")
    );
    app.set_input("/clipboard");
    assert!(
        app.palette_matches()
            .iter()
            .any(|command| command.name == "copy")
    );
    app.set_input("/expo");
    let rendered = render_app_to_string(&app, 96, 26);
    assert!(rendered.contains("/export"), "{rendered}");
    assert!(rendered.contains("/save"), "{rendered}");

    // Clipboard command ladders are platform-specific and ordered.
    let mac = hermes_tui::clipboard::candidates("macos", false, false);
    assert_eq!(mac[0].program, "pbcopy");
    let linux = hermes_tui::clipboard::candidates("linux", true, false);
    assert_eq!(linux[0].program, "wl-copy");
    assert_eq!(linux[1].program, "xclip");
    let wsl = hermes_tui::clipboard::candidates("linux", true, true);
    assert_eq!(wsl[0].program, "powershell.exe");
}

#[test]
fn model_picker_panel_uses_model_options_and_config_set() {
    let mut app = boot_app();
    app.set_input("/models");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let options_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ModelOptions,
                method,
                ..
            } if method == "model.options" => Some(tag.clone()),
            _ => None,
        })
        .expect("model.options effect");
    app.on_response(
        options_tag,
        Ok(json!({
            "model": "m1",
            "provider": "acme",
            "providers": [
                {"slug": "acme", "label": "Acme", "models": ["m1", "m2"], "is_current": true, "authenticated": true},
                {"slug": "other", "label": "Other", "models": ["o1"], "is_current": false, "authenticated": false}
            ]
        })),
    );
    assert!(app.panel.is_some());
    let rendered = render_app_to_string(&app, 90, 24);
    assert!(rendered.contains("Models"), "{rendered}");
    assert!(rendered.contains("current: m1 (acme)"), "{rendered}");
    assert!(rendered.contains("m1"), "{rendered}");
    assert!(rendered.contains("m2"), "{rendered}");
    assert!(rendered.contains("needs key"), "{rendered}");

    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let set_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SetModel { .. },
                method,
                params,
            } if method == "config.set" => {
                assert_eq!(params["key"], "model");
                assert_eq!(params["value"], "m2 --provider acme");
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("config.set model effect");
    assert!(app.panel.is_none());
    app.on_response(
        set_tag,
        Ok(json!({"key": "model", "value": "m2", "provider": "acme"})),
    );
    assert_eq!(app.session_info.model, "m2");
    assert_eq!(app.session_info.provider, "acme");
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Model set to m2 (acme)"))
    );
    let rendered = render_app_to_string(&app, 90, 24);
    assert!(rendered.contains("m2 (acme)"), "{rendered}");

    // Bare /model also opens the picker; Esc cancels it.
    app.set_input("/model");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "model.options"
    )));
    app.on_response(
        RequestTag::ModelOptions,
        Ok(json!({"model": "m2", "provider": "acme", "providers": []})),
    );
    assert!(app.panel.is_none());
    // Existing /model <arg> still falls through to slash.exec.
    app.set_input("/model gpt");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "slash.exec"
    )));
}

fn saved_state_effect(effects: &[Effect]) -> Option<hermes_tui::TuiState> {
    effects.iter().rev().find_map(|effect| match effect {
        Effect::Local {
            action: hermes_tui::LocalAction::SaveState { state, .. },
        } => Some(state.clone()),
        _ => None,
    })
}

fn picker_rows() -> Vec<hermes_tui::protocol::SessionRow> {
    vec![
        hermes_tui::protocol::SessionRow {
            id: "alpha-session-111111".to_owned(),
            title: "Alpha planning".to_owned(),
            preview: "design docs".to_owned(),
            message_count: 3,
            pinned: true,
            ..Default::default()
        },
        hermes_tui::protocol::SessionRow {
            id: "beta-session-222222".to_owned(),
            title: "Beta review".to_owned(),
            preview: "test notes".to_owned(),
            message_count: 2,
            ..Default::default()
        },
        hermes_tui::protocol::SessionRow {
            id: "gamma-session-333333".to_owned(),
            title: "Gamma archived".to_owned(),
            preview: "old".to_owned(),
            message_count: 1,
            archived: true,
            ..Default::default()
        },
    ]
}

#[test]
fn rich_markdown_tables_math_images_and_diff_render_in_transcript() {
    let mut app = boot_app();
    app.transcript.push(hermes_tui::TranscriptEntry {
        role: hermes_tui::Role::Assistant,
        text: "| Name | Value |\n| --- | --- |\n| **alpha** | `1` |\n| beta | 2 |\n\n$$\n\\sum_{i=1}^n x_i \\leq \\frac{a+b}{c}\n$$\n\nInline $\\mathbb{R}$ and ![chart](chart.png)\n\n- [x] done\n- [ ] todo\n\n```diff\n+added line\n-removed line\n```"
            .to_owned(),
        tools: Vec::new(),
    });
    let rendered = render_app_to_string(&app, 100, 42);
    assert!(rendered.contains("Name"), "{rendered}");
    assert!(rendered.contains("alpha"), "{rendered}");
    assert!(rendered.contains("1"), "{rendered}");
    assert!(rendered.contains("beta"), "{rendered}");
    assert!(rendered.contains("∑ᵢ₌₁ⁿ"), "{rendered}");
    assert!(rendered.contains("(a+b)/c"), "{rendered}");
    assert!(rendered.contains("ℝ"), "{rendered}");
    assert!(rendered.contains("[image: chart] chart.png"), "{rendered}");
    assert!(rendered.contains("☑ done"), "{rendered}");
    assert!(rendered.contains("☐ todo"), "{rendered}");
    assert!(rendered.contains("+added line"), "{rendered}");
    assert!(rendered.contains("-removed line"), "{rendered}");
    assert!(!rendered.contains("**alpha**"), "{rendered}");
}

#[test]
fn theme_and_queue_state_persist_and_queue_recovers_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    let mut initial = hermes_tui::TuiState::new();
    initial.set_theme(hermes_tui::ThemeName::Light);
    let mut app = boot_app_with(hermes_tui::AppOptions {
        initial_state: initial,
        state_dir: Some(dir.path().to_path_buf()),
        ..hermes_tui::AppOptions::interactive()
    });
    assert_eq!(app.theme.name, hermes_tui::ThemeName::Light);

    app.set_input("/theme dark");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let saved = saved_state_effect(&effects).expect("theme save effect");
    assert_eq!(saved.theme.as_deref(), Some("dark"));
    saved.save(dir.path()).unwrap();
    let loaded = hermes_tui::TuiState::load(dir.path());
    assert_eq!(loaded.theme_name(), Some(hermes_tui::ThemeName::Dark));

    // Explicit environment override outranks persisted state.
    let overridden = App::with_options(hermes_tui::AppOptions {
        initial_state: loaded,
        initial_theme: Some(hermes_tui::ThemeName::Dark),
        ..hermes_tui::AppOptions::interactive()
    });
    assert_eq!(overridden.theme.name, hermes_tui::ThemeName::Dark);
    assert!(
        hermes_tui::theme::env_theme_override(|key| {
            (key == "HERMES_TUI_THEME").then(|| "light".to_owned())
        }) == Some(hermes_tui::ThemeName::Light)
    );
    assert!(
        hermes_tui::theme::env_theme_override(|key| {
            (key == "HERMES_TUI_LIGHT").then(|| "1".to_owned())
        }) == Some(hermes_tui::ThemeName::Light)
    );
    assert!(
        hermes_tui::theme::env_theme_override(|key| {
            (key == "HERMES_TUI_THEME").then(|| "bogus".to_owned())
        })
        .is_none()
    );

    // Queue mutations persist immediately when a state dir is configured.
    let dir2 = tempfile::tempdir().unwrap();
    let mut app = boot_app_with(hermes_tui::AppOptions {
        state_dir: Some(dir2.path().to_path_buf()),
        ..hermes_tui::AppOptions::interactive()
    });
    let sid = "sess-1234567890abcdef";
    app.set_input("run");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, _) = submit_effect(&effects);
    app.on_response(tag, Ok(json!({"status": "streaming"})));
    type_text(&mut app, "queued one");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let saved = saved_state_effect(&effects).expect("queue save effect");
    assert_eq!(saved.queue_for(sid), vec!["queued one"]);
    saved.save(dir2.path()).unwrap();

    let loaded = hermes_tui::TuiState::load(dir2.path());
    let mut resumed = App::with_options(hermes_tui::AppOptions {
        initial_session: Some(sid.to_owned()),
        initial_state: loaded,
        state_dir: Some(dir2.path().to_path_buf()),
        ..hermes_tui::AppOptions::interactive()
    });
    let effects = resumed.on_connected(2_000);
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { .. },
                method,
                ..
            } if method == "session.resume" => Some(tag.clone()),
            _ => None,
        })
        .expect("resume effect");
    resumed.on_response(
        resume_tag,
        Ok(json!({
            "session_id": sid,
            "message_count": 0,
            "messages": [],
            "info": {"model": "fake-model", "provider": "fixture", "cwd": "/tmp/project"},
            "running": false,
            "status": "idle",
            "open_requests": []
        })),
    );
    assert_eq!(
        resumed.queued.iter().cloned().collect::<Vec<_>>(),
        vec!["queued one"]
    );
    assert!(
        resumed
            .transcript
            .iter()
            .any(|entry| entry.text.contains("Restored 1 queued message")),
        "{:?}",
        resumed.transcript
    );
    let rendered = render_app_to_string(&resumed, 80, 20);
    assert!(rendered.contains("1 queued"), "{rendered}");

    resumed.set_input("/queue clear");
    let effects = resumed.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let saved = saved_state_effect(&effects).expect("clear save effect");
    assert!(saved.queue_for(sid).is_empty());
    assert!(resumed.queued.is_empty());
}

#[test]
fn session_picker_search_bulk_rename_archive_delete_export_and_refresh() {
    let mut app = boot_app();
    let rows = picker_rows();
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: rows.clone(),
        ..Default::default()
    });
    app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
    assert!(app.overlay.as_ref().unwrap().search_mode);
    type_text(&mut app, "beta");
    assert_eq!(app.overlay.as_ref().unwrap().query, "beta");
    let rendered = render_app_to_string(&app, 96, 24);
    assert!(rendered.contains("Search: beta"), "{rendered}");
    assert!(rendered.contains("Beta review"), "{rendered}");
    assert!(!rendered.contains("Alpha planning"), "{rendered}");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.overlay.as_ref().unwrap().search_mode);
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        effects.first(),
        Some(Effect::Request {
            tag: RequestTag::ResumeSession { target, .. },
            method,
            ..
        }) if method == "session.resume" && target == "beta-session-222222"
    ));
    assert!(app.overlay.is_none());

    // Bulk mark + archive.
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: rows.clone(),
        ..Default::default()
    });
    app.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE));
    assert_eq!(app.overlay.as_ref().unwrap().marked.len(), 2);
    let rendered = render_app_to_string(&app, 96, 24);
    assert!(rendered.contains("2 marked"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Char('a'), KeyModifiers::NONE));
    assert_eq!(effects.len(), 2);
    assert!(effects.iter().all(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::ArchiveSession { archived: true, .. }, method, .. }
            if method == "session.archive"
    )));
    for effect in effects {
        let Effect::Request {
            tag: tag @ RequestTag::ArchiveSession { .. },
            ..
        } = effect
        else {
            continue;
        };
        app.on_response(tag, Ok(json!({"archived": true})));
    }
    assert!(app.overlay.as_ref().unwrap().rows[0].archived);
    assert!(app.overlay.as_ref().unwrap().rows[1].archived);
    assert!(app.overlay.as_ref().unwrap().visible_indices().is_empty());
    let rendered = render_app_to_string(&app, 96, 24);
    assert!(rendered.contains("No matching sessions"), "{rendered}");

    // Toggle archived view reloads including archived rows and shows markers.
    let effects = app.handle_key(key(KeyCode::Char('o'), KeyModifiers::NONE));
    assert!(matches!(
        effects.first(),
        Some(Effect::Request {
            tag: RequestTag::ListSessionsIncludeArchived,
            method,
            params,
        }) if method == "session.list" && params["include_archived"] == true
    ));
    app.on_response(
        RequestTag::ListSessionsIncludeArchived,
        Ok(json!({"sessions": [
            {"id": "gamma-session-333333", "title": "Gamma archived", "archived": true, "message_count": 1},
            {"id": "alpha-session-111111", "title": "Alpha planning", "pinned": true, "message_count": 3}
        ]})),
    );
    assert!(app.overlay.as_ref().unwrap().include_archived);
    let rendered = render_app_to_string(&app, 96, 24);
    assert!(rendered.contains("Gamma archived"), "{rendered}");
    assert!(rendered.contains("(archived)"), "{rendered}");
    assert!(rendered.contains("★"), "{rendered}");

    // Unarchive an archived row.
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: vec![hermes_tui::protocol::SessionRow {
            id: "gamma-session-333333".to_owned(),
            title: "Gamma archived".to_owned(),
            archived: true,
            ..Default::default()
        }],
        include_archived: true,
        ..Default::default()
    });
    let effects = app.handle_key(key(KeyCode::Char('u'), KeyModifiers::NONE));
    let unarchive_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ArchiveSession { archived, .. },
                method,
                ..
            } if method == "session.archive" && !*archived => Some(tag.clone()),
            _ => None,
        })
        .expect("unarchive effect");
    app.on_response(unarchive_tag, Ok(json!({"archived": false})));
    assert!(!app.overlay.as_ref().unwrap().rows[0].archived);

    // Rename editing prefill and save.
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: rows.clone(),
        ..Default::default()
    });
    app.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(matches!(
        app.overlay.as_ref().unwrap().editor,
        hermes_tui::PickerEditor::Rename { ref input } if input == "Alpha planning"
    ));
    type_text(&mut app, "!");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let rename_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::RenameSession { title, .. },
                method,
                params,
            } if method == "session.title"
                && params["title"] == "Alpha planning!"
                && title == "Alpha planning!" =>
            {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("rename effect");
    app.on_response(rename_tag, Ok(json!({"title": "Alpha planning!"})));
    assert_eq!(
        app.overlay.as_ref().unwrap().rows[0].title,
        "Alpha planning!"
    );
    let rendered = render_app_to_string(&app, 96, 24);
    assert!(rendered.contains("Alpha planning!"), "{rendered}");

    // Two-press delete.
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: rows.clone(),
        ..Default::default()
    });
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    let effects = app.handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE));
    assert!(effects.is_empty());
    assert!(app.overlay.as_ref().unwrap().confirm_delete);
    let effects = app.handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE));
    let delete_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::DeleteSession { session_id },
                method,
                ..
            } if method == "session.delete" && session_id == "beta-session-222222" => {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("delete effect");
    app.on_response(delete_tag, Ok(json!({"deleted": "beta-session-222222"})));
    assert!(
        app.overlay
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .all(|row| row.id != "beta-session-222222")
    );

    // Export selected session history to markdown.
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: rows.clone(),
        ..Default::default()
    });
    let effects = app.handle_key(key(KeyCode::Char('e'), KeyModifiers::NONE));
    let export_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ExportSessionHistory { session_id, .. },
                method,
                ..
            } if method == "session.history" && session_id == "alpha-session-111111" => {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("export history effect");
    let effects = app.on_response(
        export_tag,
        Ok(json!({
            "count": 2,
            "messages": [
                {"role": "user", "text": "hello"},
                {"role": "assistant", "text": "reply"}
            ]
        })),
    );
    let Effect::Local {
        action: hermes_tui::LocalAction::WriteFile { path, content },
    } = &effects[0]
    else {
        panic!("expected export write effect: {effects:?}");
    };
    assert!(path.ends_with("hermes-session-alpha-sessio.md"), "{path}");
    assert!(content.contains("# Alpha planning"), "{content}");
    assert!(content.contains("hello"), "{content}");
    assert!(content.contains("reply"), "{content}");
}

#[test]
fn transcript_search_panel_help_shortcuts_and_new_slash_commands() {
    let mut app = boot_app();
    for index in 0..30 {
        app.transcript.push(hermes_tui::TranscriptEntry {
            role: if index % 2 == 0 {
                hermes_tui::Role::User
            } else {
                hermes_tui::Role::Assistant
            },
            text: if index == 20 {
                "needle target".to_owned()
            } else {
                format!("filler line {index}")
            },
            tools: Vec::new(),
        });
    }
    let effects = app.handle_key(key(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert!(effects.is_empty());
    assert!(matches!(
        app.panel,
        Some(hermes_tui::PanelState::TranscriptSearch(_))
    ));
    type_text(&mut app, "needle");
    let rendered = render_app_to_string(&app, 80, 16);
    assert!(rendered.contains("Search: needle"), "{rendered}");
    assert!(rendered.contains("needle target"), "{rendered}");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.panel.is_none());
    assert_eq!(app.focused_entry, Some(20));
    let rendered = render_app_to_string(&app, 80, 16);
    assert!(rendered.contains("needle target"), "{rendered}");
    app.handle_key(key(KeyCode::PageDown, KeyModifiers::NONE));
    assert!(app.focused_entry.is_none());
    app.handle_key(key(KeyCode::Home, KeyModifiers::CONTROL));
    assert!(app.scroll_from_bottom > 0);
    app.handle_key(key(KeyCode::End, KeyModifiers::CONTROL));
    assert_eq!(app.scroll_from_bottom, 0);

    let effects = app.handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert!(effects.is_empty());
    assert_eq!(app.input, "/");
    assert!(!app.palette_matches().is_empty());
    app.set_input("");
    let effects = app.handle_key(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "model.options"
    )));
    let effects = app.handle_key(key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::ListSessions, method, .. } if method == "session.list"
    )));

    app.set_input("/keys");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.panel, Some(hermes_tui::PanelState::Help)));
    let rendered = render_app_to_string(&app, 120, 70);
    assert!(rendered.contains("Help & Keys"), "{rendered}");
    assert!(rendered.contains("Local commands"), "{rendered}");
    assert!(rendered.contains("Ctrl+F search"), "{rendered}");
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.panel.is_none());

    app.set_input("/search needle");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        app.panel,
        Some(hermes_tui::PanelState::TranscriptSearch(_))
    ));
    if let Some(hermes_tui::PanelState::TranscriptSearch(search)) = &app.panel {
        assert_eq!(search.query, "needle");
        assert!(search.matches.contains(&20));
    }
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.panel.is_none());

    app.set_input("/colors light");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.theme.name, hermes_tui::ThemeName::Light);
}

#[test]
fn slash_palette_ranking_aliases_and_descriptions_cover_new_commands() {
    let mut app = boot_app();
    app.set_input("/");
    let all = app.palette_matches();
    assert!(all.iter().any(|command| command.name == "search"));
    assert!(all.iter().any(|command| command.name == "keys"));
    assert!(
        all.iter()
            .find(|command| command.name == "search")
            .is_some_and(|command| command.aliases.contains(&"find"))
    );
    app.set_input("/q");
    assert_eq!(app.palette_matches()[0].name, "queue");
    app.set_input("/s");
    assert_eq!(app.palette_matches()[0].name, "steer");
    app.set_input("/colors");
    assert_eq!(app.palette_matches()[0].name, "theme");
    app.set_input("/hotkeys");
    assert_eq!(app.palette_matches()[0].name, "keys");
    app.set_input("/find");
    assert_eq!(app.palette_matches()[0].name, "search");
    app.set_input("/srch");
    assert!(
        app.palette_matches()
            .iter()
            .any(|command| command.name == "search")
    );
    app.set_input("/clipboard");
    assert!(
        app.palette_matches()
            .iter()
            .any(|command| command.name == "copy")
    );
    app.set_input("/");
    let rendered = render_app_to_string(&app, 100, 20);
    assert!(rendered.contains("/search"), "{rendered}");
    assert!(rendered.contains("search the transcript"), "{rendered}");
    assert!(rendered.contains("/keys"), "{rendered}");
}

fn request_for_method(effects: &[Effect], method: &str) -> Option<(RequestTag, Value)> {
    effects.iter().find_map(|effect| match effect {
        Effect::Request {
            tag,
            method: requested,
            params,
        } if requested == method => Some((tag.clone(), params.clone())),
        _ => None,
    })
}

fn request_by_tag(
    effects: &[Effect],
    predicate: impl Fn(&RequestTag) -> bool,
) -> Option<(RequestTag, Value)> {
    effects.iter().find_map(|effect| match effect {
        Effect::Request { tag, params, .. } if predicate(tag) => {
            Some((tag.clone(), params.clone()))
        }
        _ => None,
    })
}

fn boot_app_with_clarify_lock() -> App {
    let mut app = App::with_options(hermes_tui::AppOptions::interactive());
    let effects = app.on_connected(1_000);
    let caps_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ClientCapabilities,
                ..
            } => Some(tag.clone()),
            _ => None,
        })
        .expect("capabilities tag");
    app.on_response(
        caps_tag,
        Ok(json!({
            "server_requests": ["approval", "clarify"],
            "canonical_clarify_batch": true,
            "client_activity": false
        })),
    );
    let create_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::CreateSession { .. },
                ..
            } => Some(tag.clone()),
            _ => None,
        })
        .expect("create tag");
    app.on_response(
        create_tag,
        Ok(json!({
            "session_id": "sess-1234567890abcdef",
            "message_count": 0,
            "messages": [],
            "info": {
                "model": "fake-model",
                "provider": "fixture",
                "cwd": "/tmp/project",
                "title": "Test Chat"
            }
        })),
    );
    assert!(app.clarify_lock_supported);
    app
}

#[test]
fn dynamic_catalog_completion_palette_and_slash_fallbacks() {
    let mut app = boot_app();
    let sid = app.session_id.clone().unwrap();
    let effects = app.on_response(
        RequestTag::Catalog {
            session_id: Some(sid.clone()),
        },
        Ok(json!({
            "pairs": [
                ["/status", "Show status"],
                ["/deploy", "Deploy app"],
                ["/demo-skill", "Demo skill"]
            ],
            "canon": {
                "/status": "/status",
                "/dep": "/deploy",
                "/demo-skill": "/demo-skill"
            },
            "commands": {
                "/status": {"slash_exec": true},
                "/deploy": {"slash_exec": true},
                "/demo-skill": {"slash_exec": true}
            },
            "skills": {"/demo-skill": {"usage": 0, "origin": "local"}},
            "skill_count": 1,
            "warning": ""
        })),
    );
    assert!(effects.is_empty());
    app.set_input("/dep");
    let matches = app.palette_matches();
    assert!(
        matches.iter().any(|entry| entry.name == "deploy"
            && entry.source == hermes_tui::PaletteSource::Catalog
            && entry.aliases.contains(&"dep")),
        "{matches:?}"
    );
    let rendered = render_app_to_string(&app, 100, 20);
    assert!(rendered.contains("/deploy"), "{rendered}");
    assert!(rendered.contains("Deploy app"), "{rendered}");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input, "/deploy");

    app.set_input("/demo");
    assert!(app.palette_matches().iter().any(|entry| {
        entry.name == "demo-skill" && entry.source == hermes_tui::PaletteSource::Skill
    }));
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input, "/demo-skill");

    // complete.slash command-name items merge into the palette when the catalog lacks them.
    app.slash_catalog = None;
    app.set_input("");
    let mut effects = Vec::new();
    for ch in "/pla".chars() {
        effects = app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let (slash_tag, params) =
        request_for_method(&effects, "complete.slash").expect("complete.slash request");
    assert_eq!(params["text"], "/pla");
    app.on_response(
        slash_tag,
        Ok(json!({
            "items": [{"text": "platforms", "display": "/platforms", "meta": "Manage platforms", "kind": "command"}],
            "replace_from": 1
        })),
    );
    assert!(
        app.palette_matches()
            .iter()
            .any(|entry| entry.name == "platforms")
    );
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input, "/platforms");

    // Argument completions use complete.slash replace_from and replace the token on Tab.
    app.set_input("");
    for ch in "/cron ".chars() {
        effects = app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let (arg_tag, _) =
        request_for_method(&effects, "complete.slash").expect("argument complete.slash");
    app.on_response(
        arg_tag,
        Ok(json!({
            "items": [{"text": "add", "display": "add", "meta": "add a scheduled task"}],
            "replace_from": 6
        })),
    );
    let rendered = render_app_to_string(&app, 100, 20);
    assert!(rendered.contains("add a scheduled task"), "{rendered}");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input, "/cron add");

    // Path completions route from a trailing path-like token.
    app.set_input("");
    for ch in "open src/fi".chars() {
        effects = app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let (path_tag, params) =
        request_for_method(&effects, "complete.path").expect("complete.path request");
    assert_eq!(params["word"], "src/fi");
    assert_eq!(params["cwd"], "/tmp/project");
    assert_eq!(params["session_id"], sid);
    app.on_response(
        path_tag,
        Ok(json!({
            "items": [{"text": "src/file.rs", "display": "file.rs", "meta": "file"}]
        })),
    );
    let rendered = render_app_to_string(&app, 100, 20);
    assert!(rendered.contains("file.rs"), "{rendered}");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input, "open src/file.rs");
    // A stale completion response for old input is ignored.
    app.on_response(
        RequestTag::CompletePath {
            input: "open src/fi".to_owned(),
            replace_from: 5,
        },
        Ok(json!({"items": [{"text": "src/stale.rs"}]})),
    );
    assert!(app.completions.is_empty());

    // slash.exec -> command.dispatch fallback for upstream's not-mine refusal.
    app.set_input("/snapshot restore 1");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (slash_tag, _) = request_for_method(&effects, "slash.exec").expect("slash.exec");
    let effects = app.on_response(
        slash_tag,
        Err(RpcError::new(
            4018,
            "use command.dispatch for /snapshot restore",
        )),
    );
    let (dispatch_tag, params) =
        request_for_method(&effects, "command.dispatch").expect("command.dispatch fallback");
    assert_eq!(params["name"], "snapshot");
    assert_eq!(params["arg"], "restore 1");
    assert_eq!(params["session_id"], sid);
    let effects = app.on_response(
        dispatch_tag,
        Ok(json!({"type": "exec", "output": "Snapshot restored"})),
    );
    assert!(effects.is_empty());
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Snapshot restored"))
    );
}

#[test]
fn approval_paging_tell_then_deny_history_and_smart_deny_copy() {
    let mut app = boot_app();
    let sid = "sess-1234567890abcdef";
    let command = [
        "echo step 1",
        "echo step 2",
        "echo step 3",
        "echo step 4",
        "echo step 5",
        "echo step 6",
        "echo step 7",
        "echo step 8",
        "echo step 9",
        "echo step 10",
        "rm -rf ~/important",
    ]
    .join("\n");
    assert!(
        app.on_server_request(
            json!("srq-approval-long"),
            "approval",
            &json!({
                "session_id": sid,
                "description": "recursive delete",
                "command": command,
                "allow_permanent": true
            })
        )
        .is_empty()
    );
    let first = render_app_to_string(&app, 90, 40);
    assert!(first.contains("lines 1–10 of 11"), "{first}");
    assert!(
        first.contains("press v to see the rest before choosing"),
        "{first}"
    );
    assert!(!first.contains("rm -rf ~/important"), "{first}");
    assert!(first.contains("tell Hermes"), "{first}");
    assert!(
        app.handle_key(key(KeyCode::Char('v'), KeyModifiers::NONE))
            .is_empty()
    );
    let second = render_app_to_string(&app, 90, 40);
    assert!(second.contains("rm -rf ~/important"), "{second}");
    assert!(second.contains("lines 11–11 of 11 (end)"), "{second}");
    assert!(!app.prompts.is_empty());

    // 5 selects "No, and tell Hermes…"; Esc backs out without answering.
    assert!(
        app.handle_key(key(KeyCode::Char('5'), KeyModifiers::NONE))
            .is_empty()
    );
    assert!(matches!(
        app.visible_prompt().map(|prompt| &prompt.kind),
        Some(hermes_tui::PromptKind::Approval(approval)) if approval.telling
    ));
    type_text(&mut app, "use insert");
    assert!(render_app_to_string(&app, 90, 40).contains("> use insert"));
    assert!(
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE))
            .is_empty()
    );
    assert!(matches!(
        app.visible_prompt().map(|prompt| &prompt.kind),
        Some(hermes_tui::PromptKind::Approval(approval)) if !approval.telling
    ));

    app.handle_key(key(KeyCode::Char('t'), KeyModifiers::NONE));
    type_text(&mut app, "use replace");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tell_tag, params) =
        request_for_method(&effects, "session.steer").expect("steer effect for tell");
    assert_eq!(params["session_id"], sid);
    assert_eq!(params["text"], "use replace");
    assert!(matches!(
        tell_tag,
        RequestTag::ApprovalTell { ref prompt_id, .. } if prompt_id == &json!("srq-approval-long")
    ));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Respond { .. }))
    );
    assert_eq!(app.prompts.len(), 1);

    let effects = app.on_response(tell_tag, Ok(json!({"status": "queued"})));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Respond { id, result }
            if id == &json!("srq-approval-long") && result["choice"] == "deny"
    )));
    assert!(app.prompts.is_empty());
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Steer queued: use replace"))
    );
    assert_eq!(
        app.approval_history
            .back()
            .map(|decision| decision.choice.as_str()),
        Some("deny")
    );

    // A rejected steer keeps the instruction as the next prompt, then denies.
    app.on_server_request(
        json!("srq-approval-tell-reject"),
        "approval",
        &json!({"session_id": sid, "description": "danger", "command": "rm -rf build"}),
    );
    app.handle_key(key(KeyCode::Char('5'), KeyModifiers::NONE));
    type_text(&mut app, "do X instead");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tell_tag, _) = request_for_method(&effects, "session.steer").expect("steer");
    let effects = app.on_response(tell_tag, Ok(json!({"status": "rejected"})));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Respond { id, result }
            if id == &json!("srq-approval-tell-reject") && result["choice"] == "deny"
    )));
    assert_eq!(app.queued.back().map(String::as_str), Some("do X instead"));

    // Smart-denied prompts show explanatory copy and only once/deny + tell.
    app.on_server_request(
        json!("srq-approval-smart"),
        "approval",
        &json!({
            "session_id": sid,
            "description": "blocked",
            "command": "rm -rf /",
            "smart_denied": true,
            "choices": ["once", "deny"]
        }),
    );
    let rendered = render_app_to_string(&app, 90, 30);
    assert!(
        rendered.contains("Smart approval blocked this command"),
        "{rendered}"
    );
    assert!(!rendered.contains("Always allow"), "{rendered}");
    assert!(rendered.contains("tell Hermes"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Respond { id, result }
            if id == &json!("srq-approval-smart") && result["choice"] == "deny"
    )));
    assert!(app.approval_history.len() >= 3);
    app.set_input("/approvals history");
    assert!(
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE))
            .is_empty()
    );
    let history = app
        .transcript
        .iter()
        .rev()
        .find(|entry| entry.text.contains("Approval decisions"))
        .expect("approval history transcript");
    assert!(history.text.contains("Deny"), "{}", history.text);
    assert!(history.text.contains("rm -rf /"), "{}", history.text);

    // Non-history /approvals arguments still fall through to slash.exec.
    app.set_input("/approvals smart");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, params) = request_for_method(&effects, "slash.exec").expect("slash.exec");
    assert_eq!(params["command"], "approvals smart");
    assert!(matches!(tag, RequestTag::SlashExec { .. }));
}

#[test]
fn clarify_progressive_lock_fallback_expiry_and_timeout_transcript() {
    let mut app = boot_app_with_clarify_lock();
    let sid = "sess-1234567890abcdef";
    let params = json!({
        "session_id": sid,
        "questions": [
            {"qid": "q1", "question": "Pick a color", "choices": ["red", "blue"]},
            {"qid": "q2", "question": "Why?"}
        ]
    });
    assert!(
        app.on_server_request(json!("srq-clarify-lock"), "clarify", &params)
            .is_empty()
    );
    let effects = app.handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE));
    let (lock_tag, lock_params) =
        request_for_method(&effects, "clarify.lock").expect("clarify.lock effect");
    assert_eq!(lock_params["request_id"], "srq-clarify-lock");
    assert_eq!(lock_params["question_id"], "q1");
    assert_eq!(lock_params["answer"], "blue");
    assert!(matches!(lock_tag, RequestTag::ClarifyLock { .. }));
    assert_eq!(app.prompts.len(), 1);
    assert!(matches!(
        app.visible_prompt().map(|prompt| &prompt.kind),
        Some(hermes_tui::PromptKind::Clarify(clarify)) if clarify.lock_in_flight
    ));
    let effects = app.on_response(lock_tag, Ok(json!({"status": "ok", "remaining": ["q2"]})));
    assert!(effects.is_empty());
    assert_eq!(app.prompts.len(), 1);
    assert!(render_app_to_string(&app, 90, 30).contains("Why?"));
    type_text(&mut app, "because");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (lock_tag, lock_params) =
        request_for_method(&effects, "clarify.lock").expect("second clarify.lock effect");
    assert_eq!(lock_params["question_id"], "q2");
    assert_eq!(lock_params["answer"], "because");
    let effects = app.on_response(lock_tag, Ok(json!({"status": "ok", "remaining": []})));
    assert!(effects.is_empty());
    assert!(app.prompts.is_empty());
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Pick a color → blue"))
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Why? → because"))
    );

    // Expired locks close the form with an abandoned-style line.
    app.on_server_request(
        json!("srq-clarify-expired"),
        "clarify",
        &json!({
            "session_id": sid,
            "questions": [{"qid": "q1", "question": "Pick", "choices": ["a", "b"]}]
        }),
    );
    let effects = app.handle_key(key(KeyCode::Char('1'), KeyModifiers::NONE));
    let (lock_tag, _) = request_for_method(&effects, "clarify.lock").expect("lock");
    app.on_response(lock_tag, Ok(json!({"status": "expired"})));
    assert!(app.prompts.is_empty());
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Pick") && entry.text.contains("(expired)"))
    );

    // Older gateways without clarify.lock fall back to one final response.
    app.on_server_request(
        json!("srq-clarify-fallback"),
        "clarify",
        &json!({
            "session_id": sid,
            "questions": [{"qid": "q1", "question": "Pick", "choices": ["a", "b"]}]
        }),
    );
    let effects = app.handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE));
    let (lock_tag, _) = request_for_method(&effects, "clarify.lock").expect("lock");
    let effects = app.on_response(lock_tag, Err(RpcError::new(-32601, "unknown method")));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Respond { id, result }
            if id == &json!("srq-clarify-fallback")
                && result["answers"]["q1"] == "b"
                && result["outcome"] == "submitted"
    )));
    assert!(app.prompts.is_empty());
    assert!(!app.clarify_lock_supported);

    // Cancel and timeout persist abandoned-form transcript lines.
    app.on_server_request(
        json!("srq-clarify-cancel"),
        "clarify",
        &json!({
            "session_id": sid,
            "questions": [{"qid": "q1", "question": "Confirm?", "choices": ["yes", "no"]}]
        }),
    );
    let effects = app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Respond { id, result }
            if id == &json!("srq-clarify-cancel") && result["outcome"] == "cancelled"
    )));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Confirm? (no answer) (cancelled)"))
    );

    app.on_server_request(
        json!("srq-clarify-timeout"),
        "clarify",
        &json!({
            "session_id": sid,
            "questions": [
                {"qid": "q1", "question": "Colour?", "choices": ["red", "blue"]},
                {"qid": "q2", "question": "Size?", "choices": ["S", "L"]}
            ]
        }),
    );
    app.on_event_params(&event(
        "request.cancel",
        sid,
        1,
        json!({"id": "srq-clarify-timeout", "method": "clarify", "reason": "timeout"}),
    ));
    assert!(app.prompts.is_empty());
    let timed_out = app
        .transcript
        .iter()
        .rev()
        .find(|entry| entry.text.contains("(timed out)"))
        .expect("timed-out clarify transcript");
    assert!(
        timed_out.text.contains("Colour? (no answer)"),
        "{}",
        timed_out.text
    );
    assert!(
        timed_out.text.contains("Size? (no answer)"),
        "{}",
        timed_out.text
    );
}

#[test]
fn recent_auto_resume_and_theme_config_sync() {
    let mut config_app = App::with_options(hermes_tui::AppOptions {
        auto_resume_recent: None,
        ..hermes_tui::AppOptions::interactive()
    });
    let effects = config_app.on_connected(1_000);
    let (config_tag, params) =
        request_by_tag(&effects, |tag| matches!(tag, RequestTag::AutoResumeConfig))
            .expect("auto-resume config probe");
    assert!(matches!(config_tag, RequestTag::AutoResumeConfig));
    assert_eq!(params["key"], "auto_resume_recent");
    let effects = config_app.on_response(config_tag, Ok(json!({"value": true})));
    let (recent_tag, _) =
        request_for_method(&effects, "session.most_recent").expect("most_recent probe");
    assert!(matches!(
        recent_tag,
        RequestTag::MostRecent { startup: true }
    ));
    let effects = config_app.on_response(
        recent_tag,
        Ok(json!({"session_id": "recent-session-1234", "title": "Recent"})),
    );
    let (resume_tag, params) =
        request_for_method(&effects, "session.resume").expect("resume most recent");
    assert_eq!(params["session_id"], "recent-session-1234");
    assert!(matches!(
        resume_tag,
        RequestTag::ResumeSession { ref target, .. } if target == "recent-session-1234"
    ));

    let mut fallback = App::with_options(hermes_tui::AppOptions {
        auto_resume_recent: None,
        ..hermes_tui::AppOptions::interactive()
    });
    let effects = fallback.on_connected(1_000);
    let (config_tag, _) =
        request_by_tag(&effects, |tag| matches!(tag, RequestTag::AutoResumeConfig)).unwrap();
    let effects = fallback.on_response(config_tag, Ok(json!({"value": false})));
    assert!(request_for_method(&effects, "session.create").is_some());

    let mut opted_in = App::with_options(hermes_tui::AppOptions {
        auto_resume_recent: Some(true),
        initial_title: Some("Ignored unless fallback".to_owned()),
        ..hermes_tui::AppOptions::interactive()
    });
    let effects = opted_in.on_connected(1_000);
    let (recent_tag, _) = request_for_method(&effects, "session.most_recent").unwrap();
    let effects = opted_in.on_response(recent_tag, Ok(json!({"session_id": null})));
    let (create_tag, create_params) =
        request_for_method(&effects, "session.create").expect("fallback create");
    assert_eq!(create_params["title"], "Ignored unless fallback");
    assert!(matches!(
        create_tag,
        RequestTag::CreateSession {
            announce: false,
            ..
        }
    ));

    let mut app = boot_app();
    app.set_input("/recent");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (recent_tag, _) = request_for_method(&effects, "session.most_recent").expect("/recent");
    assert!(matches!(
        recent_tag,
        RequestTag::MostRecent { startup: false }
    ));
    let effects = app.on_response(recent_tag, Ok(json!({"session_id": null})));
    assert!(effects.is_empty());
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("No recent session"))
    );

    // Config theme sync applies display.tui_theme unless an env pin owns the theme.
    let dir = tempfile::tempdir().unwrap();
    let mut themed = App::with_options(hermes_tui::AppOptions {
        state_dir: Some(dir.path().to_path_buf()),
        ..hermes_tui::AppOptions::interactive()
    });
    let effects = themed.on_connected(1_000);
    let (theme_tag, params) =
        request_by_tag(&effects, |tag| matches!(tag, RequestTag::ConfigGetTheme)).unwrap();
    assert!(matches!(theme_tag, RequestTag::ConfigGetTheme));
    assert_eq!(params["key"], "theme");
    let effects = themed.on_response(
        theme_tag,
        Ok(json!({"key": "theme", "value": "light", "configured": true})),
    );
    assert_eq!(themed.theme.name, hermes_tui::ThemeName::Light);
    let saved = saved_state_effect(&effects).expect("theme sync persisted");
    assert_eq!(saved.theme.as_deref(), Some("light"));
    themed.set_input("/theme dark");
    let effects = themed.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(saved_state_effect(&effects).is_some());
    let (set_tag, params) =
        request_for_method(&effects, "config.set").expect("theme config.set sync");
    assert!(matches!(set_tag, RequestTag::ConfigSetTheme { ref theme } if theme == "dark"));
    assert_eq!(params["key"], "theme");
    assert_eq!(params["value"], "dark");
    let effects = themed.on_response(set_tag, Err(RpcError::new(5007, "config locked")));
    assert!(effects.is_empty());
    assert!(
        themed
            .transcript
            .iter()
            .any(|entry| entry.text.contains("Theme config sync failed"))
    );

    let mut pinned = App::with_options(hermes_tui::AppOptions {
        initial_theme: Some(hermes_tui::ThemeName::Dark),
        theme_env_pinned: true,
        ..hermes_tui::AppOptions::interactive()
    });
    let effects = pinned.on_connected(1_000);
    let (theme_tag, _) =
        request_by_tag(&effects, |tag| matches!(tag, RequestTag::ConfigGetTheme)).unwrap();
    let effects = pinned.on_response(
        theme_tag,
        Ok(json!({"key": "theme", "value": "light", "configured": true})),
    );
    assert_eq!(pinned.theme.name, hermes_tui::ThemeName::Dark);
    assert!(effects.is_empty());

    let mut unset = App::with_options(hermes_tui::AppOptions {
        initial_state: {
            let mut state = hermes_tui::TuiState::new();
            state.set_theme(hermes_tui::ThemeName::Light);
            state
        },
        ..hermes_tui::AppOptions::interactive()
    });
    let effects = unset.on_connected(1_000);
    let (theme_tag, _) =
        request_by_tag(&effects, |tag| matches!(tag, RequestTag::ConfigGetTheme)).unwrap();
    let effects = unset.on_response(
        theme_tag,
        Ok(json!({"key": "theme", "value": "auto", "configured": false})),
    );
    assert_eq!(unset.theme.name, hermes_tui::ThemeName::Light);
    assert!(effects.is_empty());
}

#[test]
fn goal_loop_and_subagent_indicators_render_and_update() {
    let mut app = boot_app();
    let sid = app.session_id.clone().unwrap();
    let effects = app.on_response(
        RequestTag::ControlRead {
            session_id: sid.clone(),
        },
        Ok(json!({
            "control": {
                "goal": {
                    "title": "Ship depth",
                    "status": "active",
                    "turns_used": 3,
                    "max_turns": 20,
                    "subgoals": ["one", "two"],
                    "gates": ["true"],
                    "revision": "rev"
                },
                "loop": {
                    "prompt": "check build",
                    "status": "active",
                    "mode": "interval",
                    "interval_seconds": 3600,
                    "times": 5,
                    "ticks_fired": 2,
                    "next_due_at": 0.0,
                    "awaiting_response": false,
                    "deferred_by_goal": false
                },
                "revision": "rev",
                "updated_at": 1.0
            }
        })),
    );
    assert!(effects.is_empty());
    let rendered = render_app_to_string(&app, 150, 24);
    assert!(rendered.contains("⊙ goal"), "{rendered}");
    assert!(rendered.contains("3/20 turns"), "{rendered}");
    assert!(rendered.contains("2 subgoals"), "{rendered}");
    assert!(rendered.contains("↻ loop"), "{rendered}");
    assert!(rendered.contains("every 1h"), "{rendered}");
    assert!(rendered.contains("2/5 runs"), "{rendered}");

    app.on_event_params(&event(
        "session.control.update",
        &sid,
        1,
        json!({
            "control": {
                "goal": {
                    "title": "Ship depth",
                    "status": "paused",
                    "turns_used": 3,
                    "max_turns": 20,
                    "subgoals": [],
                    "paused_reason": "user-paused"
                },
                "loop": {
                    "status": "paused",
                    "paused_reason": "waiting",
                    "interval_seconds": 60,
                    "times": null,
                    "ticks_fired": 1
                },
                "revision": "rev2"
            }
        }),
    ));
    let rendered = render_app_to_string(&app, 150, 24);
    assert!(rendered.contains("⏸ goal paused"), "{rendered}");
    assert!(rendered.contains("user-paused"), "{rendered}");
    assert!(rendered.contains("⏸ loop paused"), "{rendered}");

    let effects = app.on_response(
        RequestTag::SubagentList {
            session_id: sid.clone(),
        },
        Ok(json!({
            "subagents": [
                {"subagent_id": "sub-1", "goal": "A", "status": "running", "model": "m"},
                {"subagent_id": "sub-2", "goal": "B", "status": "completed", "model": "m"}
            ]
        })),
    );
    assert!(effects.is_empty());
    let rendered = render_app_to_string(&app, 150, 24);
    assert!(rendered.contains("1/2 agents"), "{rendered}");

    app.on_event_params(&event(
        "status.update",
        &sid,
        2,
        json!({"kind": "goal", "text": "⏸ Goal paused — turn was interrupted."}),
    ));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Goal paused"))
    );
    let rendered = render_app_to_string(&app, 150, 24);
    assert!(rendered.contains("Goal paused"), "{rendered}");
}

#[test]
fn mcp_interactive_poll_renders_answers_and_cancels_host_cards() {
    let mut app = boot_app();
    let effects = app.poll_mcp_interactive();
    assert_eq!(
        effects,
        vec![Effect::Request {
            tag: RequestTag::McpInteractivePoll,
            method: "mcp.interactive.pending".to_owned(),
            params: json!({}),
        }]
    );
    assert!(
        app.poll_mcp_interactive().is_empty(),
        "an in-flight poll must not duplicate requests"
    );
    let pending = json!({
        "requests": [
            {
                "id": "mcp-host-1",
                "server": "fake",
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": "Approve access? token=secret-value",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {"approved": {"type": "boolean", "description": "Approve"}},
                        "required": ["approved"]
                    }
                },
                "created_at": 1.0
            },
            {
                "id": "mcp-host-2",
                "server": "fake",
                "method": "sampling/createMessage",
                "params": {
                    "messages": [{"role": "user", "content": {"type": "text", "text": "why?"}}],
                    "maxTokens": 32
                },
                "created_at": 2.0
            }
        ],
        "count": 2
    });
    assert!(
        app.on_response(RequestTag::McpInteractivePoll, Ok(pending))
            .is_empty()
    );
    let rendered = render_app_to_string(&app, 90, 30);
    assert!(rendered.contains("MCP elicitation"), "{rendered}");
    assert!(rendered.contains("Approve access"), "{rendered}");
    assert!(
        rendered.contains("approved: boolean (required)"),
        "{rendered}"
    );

    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let result = json!({"action": "accept", "content": {"approved": true}});
    assert_eq!(
        effects,
        vec![Effect::Request {
            tag: RequestTag::McpInteractiveRespond {
                id: "mcp-host-1".to_owned(),
                result: result.clone(),
            },
            method: "mcp.interactive.respond".to_owned(),
            params: json!({"id": "mcp-host-1", "result": result}),
        }]
    );
    app.on_response(
        RequestTag::McpInteractiveRespond {
            id: "mcp-host-1".to_owned(),
            result: json!({"action": "accept", "content": {"approved": true}}),
        },
        Ok(json!({"ok": true, "id": "mcp-host-1"})),
    );

    let rendered = render_app_to_string(&app, 90, 30);
    assert!(rendered.contains("MCP sampling"), "{rendered}");
    assert!(rendered.contains("maxTokens: 32"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Request {
            tag: RequestTag::McpInteractiveCancel {
                id: "mcp-host-2".to_owned(),
            },
            method: "mcp.interactive.cancel".to_owned(),
            params: json!({"id": "mcp-host-2"}),
        }]
    );
    app.on_response(
        RequestTag::McpInteractiveCancel {
            id: "mcp-host-2".to_owned(),
        },
        Ok(json!({"ok": true, "id": "mcp-host-2", "cancelled": true})),
    );
    assert!(app.prompts.is_empty());
    assert!(
        render_app_to_string(&app, 90, 30)
            .find("MCP sampling")
            .is_none()
    );

    // An empty pending poll removes stale host cards and polling continues on the next tick.
    app.on_response(
        RequestTag::McpInteractivePoll,
        Ok(json!({"requests": [], "count": 0})),
    );
    assert_eq!(app.poll_mcp_interactive().len(), 1);
    app.on_response(
        RequestTag::McpInteractivePoll,
        Ok(json!({"requests": [], "count": 0})),
    );
    // Unsupported backends disable polling after the standard unknown-method reply.
    assert_eq!(app.poll_mcp_interactive().len(), 1);
    app.on_response(
        RequestTag::McpInteractivePoll,
        Err(RpcError::new(-32601, "unknown method")),
    );
    assert!(app.poll_mcp_interactive().is_empty());
}

#[test]
fn subagent_roster_dock_tail_steer_and_interrupt_actions() {
    let mut app = boot_app();
    let sid = app.session_id.clone().unwrap();
    let roster = json!({
        "subagents": [
            {
                "subagent_id": "agent-1111",
                "goal": "Inspect tests",
                "status": "running",
                "model": "m1",
                "accepting_steer": true,
                "tool_count": 2,
                "last_tool": "read_file",
                "started_at": 1000.0,
                "running_seconds": 12.0,
                "child_session_id": "child-session-1"
            },
            {
                "subagent_id": "agent-2222",
                "goal": "Write docs",
                "status": "completed",
                "model": "m2",
                "finished": true,
                "summary": "docs written"
            }
        ]
    });
    let effects = app.on_response(
        RequestTag::SubagentList {
            session_id: sid.clone(),
        },
        Ok(roster.clone()),
    );
    assert!(effects.is_empty());
    let rendered = render_app_to_string(&app, 120, 30);
    assert!(rendered.contains("1/2 agents"), "{rendered}");
    assert!(rendered.contains("Inspect tests"), "{rendered}");
    assert!(rendered.contains("read_file"), "{rendered}");

    // Ctrl+R collapses/expands the dock rows.
    app.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL));
    let collapsed = render_app_to_string(&app, 120, 30);
    assert!(collapsed.contains("1/2 agents"), "{collapsed}");
    assert!(collapsed.contains("Ctrl+R expand"), "{collapsed}");
    assert!(!collapsed.contains("Inspect tests"), "{collapsed}");
    app.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert!(render_app_to_string(&app, 120, 30).contains("Inspect tests"));

    // /agents opens the roster panel and refreshes subagent.list.
    app.set_input("/agents");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (list_tag, list_params) =
        request_for_method(&effects, "subagent.list").expect("subagent.list on open");
    assert!(matches!(list_tag, RequestTag::SubagentList { .. }));
    assert_eq!(list_params["session_id"], sid);
    assert!(matches!(app.panel, Some(hermes_tui::PanelState::Agents(_))));
    app.on_response(list_tag, Ok(roster));
    let panel = render_app_to_string(&app, 120, 32);
    assert!(panel.contains("Agents"), "{panel}");
    assert!(panel.contains("Inspect tests"), "{panel}");
    assert!(panel.contains("steerable"), "{panel}");
    assert!(panel.contains("child-sessio"), "{panel}");

    // Enter opens the bounded transcript tail.
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tail_tag, tail_params) =
        request_for_method(&effects, "subagent.tail").expect("subagent.tail request");
    assert_eq!(tail_params["subagent_id"], "agent-1111");
    assert!(matches!(tail_tag, RequestTag::SubagentTail { .. }));
    let loading = render_app_to_string(&app, 120, 32);
    assert!(loading.contains("Loading transcript"), "{loading}");
    app.on_response(
        tail_tag,
        Ok(json!({
            "subagent_id": "agent-1111",
            "available": true,
            "text": "line one\nline two",
            "truncated": true
        })),
    );
    let tail = render_app_to_string(&app, 120, 32);
    assert!(tail.contains("earlier output truncated"), "{tail}");
    assert!(tail.contains("line one"), "{tail}");
    assert!(tail.contains("line two"), "{tail}");
    // Esc backs out of the tail to the roster (does not close the panel).
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(app.panel, Some(hermes_tui::PanelState::Agents(_))));

    // s starts a steer editor; Enter sends subagent.steer.
    let effects = app.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE));
    assert!(effects.is_empty());
    assert!(matches!(app.panel, Some(hermes_tui::PanelState::Agents(_))));
    type_text(&mut app, "focus tests");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (steer_tag, steer_params) =
        request_for_method(&effects, "subagent.steer").expect("subagent.steer request");
    assert_eq!(steer_params["subagent_id"], "agent-1111");
    assert_eq!(steer_params["text"], "focus tests");
    let effects = app.on_response(steer_tag, Ok(json!({"status": "queued"})));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::SubagentList { .. }, method, .. }
            if method == "subagent.list"
    )));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Steer queued for agent"))
    );

    // x interrupts the selected agent and refreshes the roster.
    let effects = app.handle_key(key(KeyCode::Char('x'), KeyModifiers::NONE));
    let (interrupt_tag, interrupt_params) =
        request_for_method(&effects, "subagent.interrupt").expect("subagent.interrupt request");
    assert_eq!(interrupt_params["subagent_id"], "agent-1111");
    let effects = app.on_response(interrupt_tag, Ok(json!({"found": true})));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request {
            tag: RequestTag::SubagentList { .. },
            ..
        }
    )));
    let interrupted = render_app_to_string(&app, 120, 32);
    assert!(
        interrupted.contains("Interrupted agent agent-1"),
        "{interrupted}"
    );

    // X interrupts every active agent (the completed row is skipped).
    let effects = app.handle_key(key(KeyCode::Char('X'), KeyModifiers::NONE));
    let interrupt = request_for_method(&effects, "subagent.interrupt").expect("interrupt all");
    assert_eq!(interrupt.1["subagent_id"], "agent-1111");
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.panel.is_none());
}

#[test]
fn todo_panel_goal_loop_context_activity_and_statusbar_modes() {
    let state_dir = tempfile::tempdir().unwrap();
    let mut app = boot_app_with(hermes_tui::AppOptions {
        state_dir: Some(state_dir.path().to_path_buf()),
        ..hermes_tui::AppOptions::interactive()
    });
    let sid = app.session_id.clone().unwrap();
    app.on_event_params(&event(
        "todo.updated",
        &sid,
        1,
        json!({
            "todos": [
                {"id": "a", "content": "First", "status": "completed"},
                {"id": "b", "content": "Second", "status": "in_progress"},
                {"id": "c", "content": "Nested", "status": "pending", "parent": "b"},
                {"id": "d", "content": "Later", "status": "pending"}
            ],
            "revision": 2
        }),
    ));
    let rendered = render_app_to_string(&app, 120, 32);
    assert!(rendered.contains("Tasks (1/4)"), "{rendered}");
    assert!(rendered.contains("3 pending"), "{rendered}");
    assert!(rendered.contains("[x] First"), "{rendered}");
    assert!(rendered.contains("[>] Second"), "{rendered}");
    assert!(rendered.contains("[ ] Nested"), "{rendered}");

    app.set_input("/todo collapse");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let collapsed = render_app_to_string(&app, 120, 32);
    assert!(collapsed.contains("Tasks (1/4)"), "{collapsed}");
    assert!(!collapsed.contains("[x] First"), "{collapsed}");
    app.set_input("/todo expand");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(render_app_to_string(&app, 120, 32).contains("[x] First"));

    // tool.complete snapshots update the panel too.
    app.on_event_params(&event(
        "tool.complete",
        &sid,
        2,
        json!({
            "tool_id": "todo-1",
            "name": "todo_list",
            "todos": [{"id": "x", "content": "Wire task panel", "status": "pending"}],
            "revision": 3
        }),
    ));
    let refreshed = render_app_to_string(&app, 120, 32);
    assert!(refreshed.contains("Tasks (0/1)"), "{refreshed}");
    assert!(refreshed.contains("[ ] Wire task panel"), "{refreshed}");

    // Goal/loop bars with countdown + titles and the footer indicators.
    app.on_tick(1_000_000);
    app.on_event_params(&event(
        "session.control.update",
        &sid,
        3,
        json!({
            "control": {
                "goal": {
                    "title": "Ship depth",
                    "status": "active",
                    "turns_used": 3,
                    "max_turns": 20,
                    "subgoals": ["one", "two"],
                    "gates": ["true"]
                },
                "loop": {
                    "prompt": "check build",
                    "status": "active",
                    "mode": "interval",
                    "interval_seconds": 3600,
                    "times": 5,
                    "ticks_fired": 2,
                    "next_due_at": 3640.0,
                    "awaiting_response": false,
                    "deferred_by_goal": false
                },
                "revision": "rev"
            }
        }),
    ));
    let control = render_app_to_string(&app, 160, 32);
    assert!(control.contains("⊙ goal"), "{control}");
    assert!(control.contains("Ship depth"), "{control}");
    assert!(control.contains("↻ loop"), "{control}");
    assert!(control.contains("next in 44m"), "{control}");
    assert!(control.contains("check build"), "{control}");

    // Context gauge from session.stats (and estimated marker).
    let effects = app.on_response(
        RequestTag::SessionStats {
            session_id: sid.clone(),
        },
        Ok(json!({
            "context_used": 50_000,
            "context_length": 200_000,
            "context_percent": 25,
            "context_estimated": true,
            "total_tokens": 50_000,
            "api_calls": 3
        })),
    );
    assert!(effects.is_empty());
    let context = render_app_to_string(&app, 160, 32);
    assert!(context.contains("[██░░░░]"), "{context}");
    assert!(context.contains("~25%"), "{context}");
    assert!(context.contains("50k/200k"), "{context}");

    // message.complete context fields and session.usage ticks merge too.
    app.on_event_params(&event(
        "message.complete",
        &sid,
        4,
        json!({
            "text": "done",
            "status": "complete",
            "context_used": 60_000,
            "context_length": 200_000,
            "context_percent": 30,
            "context_estimated": false
        }),
    ));
    let context = render_app_to_string(&app, 160, 32);
    assert!(context.contains("30%"), "{context}");
    assert!(context.contains("60k/200k"), "{context}");
    app.on_event_params(&event(
        "session.usage",
        &sid,
        5,
        json!({"usage": {"context_percent": 42}}),
    ));
    assert!(
        render_app_to_string(&app, 160, 32).contains("42%"),
        "{}",
        render_app_to_string(&app, 160, 32)
    );

    // Deterministic busy spinner/verb/elapsed activity indicator.
    app.on_tick(1_003_000);
    app.on_event_params(&event("message.start", &sid, 6, json!({})));
    app.on_tick(1_005_000);
    let expected_activity = hermes_tui::dock::activity_indicator(1_005_000, Some(1_003_000), true);
    let busy = render_app_to_string(&app, 160, 32);
    assert!(busy.contains(&expected_activity), "{busy}");
    app.on_event_params(&event(
        "status.update",
        &sid,
        7,
        json!({"kind": "warn", "text": "approval queued"}),
    ));
    assert!(
        app.activity
            .back()
            .is_some_and(|text| text.contains("approval queued"))
    );

    // /statusbar persists compact/off modes and changes the status rule.
    app.set_input("/statusbar compact");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Local {
            action: hermes_tui::LocalAction::SaveState { state, .. }
        } if state.status_bar_mode() == Some("compact")
    )));
    let compact = render_app_to_string(&app, 160, 32);
    assert!(compact.contains("connected"), "{compact}");
    assert!(!compact.contains("Test Chat"), "{compact}");
    app.set_input("/statusbar off");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let off = render_app_to_string(&app, 160, 32);
    assert!(!off.contains("connected"), "{off}");
    app.set_input("/statusbar full");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(render_app_to_string(&app, 160, 32).contains("Test Chat"));
}

#[test]
fn interactive_queue_editor_paste_chips_and_editor_effect() {
    let state_dir = tempfile::tempdir().unwrap();
    let mut app = boot_app_with(hermes_tui::AppOptions {
        state_dir: Some(state_dir.path().to_path_buf()),
        ..hermes_tui::AppOptions::interactive()
    });
    let sid = app.session_id.clone().unwrap();
    app.on_event_params(&event("message.start", &sid, 1, json!({})));
    for text in ["one", "two", "three", "four"] {
        app.submit_prompt(text.to_owned());
    }
    assert_eq!(app.queued.len(), 4);
    let rendered = render_app_to_string(&app, 100, 32);
    assert!(rendered.contains("Queued (4)"), "{rendered}");
    assert!(rendered.contains("1. one"), "{rendered}");
    assert!(rendered.contains("… 1 more"), "{rendered}");

    // Up cycles the queue and loads the row into the composer.
    app.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.queue_edit, Some(0));
    assert_eq!(app.input, "one");
    assert!(render_app_to_string(&app, 100, 32).contains("editing #1"));
    // Repeated Up advances through the queue (upstream cycleQueue direction).
    app.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.queue_edit, Some(1));
    assert_eq!(app.input, "two");
    // Edit + Enter while busy updates the queued row in place.
    type_text(&mut app, " edited");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Local {
            action: hermes_tui::LocalAction::SaveState { .. }
        }
    )));
    assert_eq!(app.queue_edit, None);
    assert_eq!(app.input, "");
    assert_eq!(app.queued[1], "two edited");

    // Esc cancels a queue edit without altering the queue.
    app.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.queue_edit, Some(0));
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.queue_edit, None);
    assert_eq!(app.input, "");
    assert_eq!(app.queued[0], "one");

    // Ctrl+X while editing removes the queued row.
    app.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.queue_edit, Some(1));
    app.handle_key(key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert_eq!(app.queue_edit, None);
    assert_eq!(
        app.queued.iter().cloned().collect::<Vec<_>>(),
        vec!["one", "three", "four"]
    );

    // Idle: Enter on an edited queued row removes it and submits it.
    app.running = false;
    app.streaming = None;
    app.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.queue_edit, Some(0));
    type_text(&mut app, " updated");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (_, params) = submit_effect(&effects);
    assert_eq!(params["text"], "one updated");
    assert_eq!(
        app.queued.iter().cloned().collect::<Vec<_>>(),
        vec!["three", "four"]
    );

    // /paste reads the clipboard through a local effect and reports failures.
    app.set_input("/paste");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Local {
            action: hermes_tui::LocalAction::ReadClipboard
        }]
    ));
    app.on_clipboard_result(Err("no clipboard backend".to_owned()));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Clipboard paste failed"))
    );
    // Small pastes insert verbatim at the cursor; non-text/blank is rejected.
    app.set_input("");
    app.on_clipboard_result(Ok("   ".to_owned()));
    assert_eq!(app.input, "");
    assert_eq!(app.notice.as_deref(), Some("No usable text on clipboard"));
    app.on_clipboard_result(Ok("hello\nworld".to_owned()));
    assert_eq!(app.input, "hello\nworld");
    assert!(app.paste_tokens.is_empty());

    // Large multi-line pastes collapse into a chip, expand with Ctrl+P,
    // keep edits inside the span, fold back, and expand on submit.
    let large = (1..=6)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.set_input("");
    app.on_clipboard_result(Ok(large.clone()));
    assert!(app.input.contains("[[ "), "{}", app.input);
    assert!(app.input.contains("[6 lines]"), "{}", app.input);
    assert_eq!(app.paste_tokens.len(), 1);
    assert_eq!(app.paste_tokens[0].text, large);
    assert!(
        render_app_to_string(&app, 100, 24).contains("[6 lines]"),
        "{}",
        render_app_to_string(&app, 100, 24)
    );
    app.handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert_eq!(app.input, large);
    assert!(app.paste_span.is_some());
    assert!(app.paste_tokens.is_empty());
    let _ = app.handle_key(key(KeyCode::Char('!'), KeyModifiers::NONE));
    assert_eq!(app.input, format!("{large}!"));
    app.handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert!(app.paste_span.is_none());
    assert!(app.input.contains("[6 lines]"));
    assert_eq!(app.paste_tokens.len(), 1);
    assert_eq!(app.paste_tokens[0].text, format!("{large}!"));
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (_, params) = submit_effect(&effects);
    assert_eq!(params["text"], format!("{large}!"));
    assert!(app.paste_tokens.is_empty());

    // Ctrl+G / Alt+G open $EDITOR; a non-empty edit submits when unchanged.
    app.set_input("draft");
    let effects = app.handle_key(key(KeyCode::Char('g'), KeyModifiers::CONTROL));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Local {
            action: hermes_tui::LocalAction::EditText { initial }
        }] if initial == "draft"
    ));
    let effects = app.on_editor_result("draft", Ok(Some("edited prompt\n".to_owned())));
    let (_, params) = submit_effect(&effects);
    assert_eq!(params["text"], "edited prompt");
    assert_eq!(app.input, "");

    app.set_input("alt draft");
    let effects = app.handle_key(key(KeyCode::Char('g'), KeyModifiers::ALT));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Local {
            action: hermes_tui::LocalAction::EditText { initial }
        }] if initial == "alt draft"
    ));
    // Cancel and error leave the draft alone; editing with a changed draft queues.
    app.on_editor_result("alt draft", Ok(None));
    assert_eq!(app.input, "alt draft");
    app.on_editor_result("alt draft", Err("boom".to_owned()));
    assert_eq!(app.input, "alt draft");
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Editor failed: boom"))
    );
    app.set_input("changed draft");
    let effects = app.on_editor_result("alt draft", Ok(Some("from editor".to_owned())));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Local {
            action: hermes_tui::LocalAction::SaveState { .. }
        }
    )));
    assert_eq!(app.queued.back().map(String::as_str), Some("from editor"));
}

#[test]
fn approval_metadata_paging_and_clarify_revisit_multiselect_polish() {
    let mut app = boot_app();
    let sid = app.session_id.clone().unwrap();
    let command = (1..=12)
        .map(|index| format!("echo step {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.on_server_request(
        json!("srq-approval-polish"),
        "approval",
        &json!({
            "session_id": sid,
            "description": "Run script",
            "command": command,
            "kind": "network",
            "path": "/workspace/run.sh",
            "host": "example.test",
            "risk": "high"
        }),
    );
    let first = render_app_to_string(&app, 100, 42);
    assert!(first.contains("path: /workspace/run.sh"), "{first}");
    assert!(first.contains("host: example.test"), "{first}");
    assert!(first.contains("risk: high"), "{first}");
    assert!(first.contains("lines 1–10 of 12"), "{first}");
    assert!(first.contains("page 1/2"), "{first}");
    app.handle_key(key(KeyCode::PageDown, KeyModifiers::NONE));
    let second = render_app_to_string(&app, 100, 42);
    assert!(second.contains("lines 11–12 of 12 (end)"), "{second}");
    assert!(second.contains("page 2/2"), "{second}");
    app.handle_key(key(KeyCode::Char('V'), KeyModifiers::NONE));
    assert!(render_app_to_string(&app, 100, 42).contains("lines 1–10 of 12"));
    // Esc denies and records history.
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.prompts.is_empty());
    assert_eq!(app.approval_history.len(), 1);

    // Multi-select clarify: picked choices plus a typed Other become one JSON array.
    app.on_server_request(
        json!("srq-clarify-multi"),
        "clarify",
        &json!({
            "session_id": sid,
            "questions": [{
                "qid": "q1",
                "question": "Pick many",
                "choices": ["A", "B"],
                "multi_select": true
            }]
        }),
    );
    let rendered = render_app_to_string(&app, 100, 30);
    assert!(rendered.contains("[ ] A"), "{rendered}");
    assert!(rendered.contains("[ ] B"), "{rendered}");
    app.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    type_text(&mut app, "custom");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let result = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Respond { result, .. } => Some(result.clone()),
            _ => None,
        })
        .expect("clarify response");
    assert_eq!(result["answers"]["q1"], r#"["A","B","custom"]"#);
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Pick many → A, B, custom"))
    );

    // Prefilled answers restore the right cursor/Other state across Tab revisits.
    app.on_server_request(
        json!("srq-clarify-revisit"),
        "clarify",
        &json!({
            "session_id": sid,
            "questions": [
                {"qid": "q1", "question": "Colour", "choices": ["red", "blue"]},
                {"qid": "q2", "question": "Reason"}
            ],
            "answers": {"q1": "blue", "q2": "because"}
        }),
    );
    assert!(matches!(
        app.visible_prompt().map(|prompt| &prompt.kind),
        Some(hermes_tui::PromptKind::Clarify(clarify)) if clarify.active == 0 && clarify.selected == 1
    ));
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    assert!(matches!(
        app.visible_prompt().map(|prompt| &prompt.kind),
        Some(hermes_tui::PromptKind::Clarify(clarify))
            if clarify.active == 1 && clarify.custom == "because" && !clarify.typing
    ));
    // Enter on the prefilled free-text answer enters edit mode with its text staged.
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        app.visible_prompt().map(|prompt| &prompt.kind),
        Some(hermes_tui::PromptKind::Clarify(clarify))
            if clarify.typing && clarify.custom == "because"
    ));
    type_text(&mut app, "!");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let result = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Respond { result, .. } => Some(result.clone()),
            _ => None,
        })
        .expect("clarify submit");
    assert_eq!(result["answers"]["q1"], "blue");
    assert_eq!(result["answers"]["q2"], "because!");
}

#[test]
fn skin_ready_skin_command_and_branding_update_palette_and_chrome() {
    let mut app = boot_app();
    let dark_accent = format!("{:?}", app.theme.palette.accent);
    app.on_event_params(&event(
        "gateway.ready",
        "",
        0,
        json!({
            "skin": {
                "name": "ares",
                "colors": {"ui_accent": "#DD4A3A", "ui_ok": "#00C853"},
                "branding": {
                    "agent_name": "Ares Agent",
                    "welcome": "Welcome to Ares!",
                    "response_label": "⚔ Ares",
                    "prompt_symbol": "⚔",
                    "help_header": "[?] Available Commands"
                }
            }
        }),
    ));
    assert_ne!(format!("{:?}", app.theme.palette.accent), dark_accent);
    assert_eq!(
        format!("{:?}", app.theme.palette.accent),
        "Rgb(221, 74, 58)"
    );
    assert_eq!(app.skin_name.as_deref(), Some("ares"));
    let rendered = render_app_to_string(&app, 96, 20);
    assert!(rendered.contains("Ares Agent TUI"), "{rendered}");
    assert!(rendered.contains("Welcome to Ares!"), "{rendered}");
    assert!(
        rendered.contains("⚔ Message Ares Agent… (/help)"),
        "{rendered}"
    );
    app.append_system("hello");
    app.set_input("/help");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let help = app
        .transcript
        .last()
        .map(|entry| entry.text.clone())
        .unwrap_or_default();
    assert!(help.starts_with("[?] Available Commands:"), "{help}");
    assert!(help.contains("/skin"), "{help}");

    // /skin reads and writes config.get/set skin; a response carrying a skin payload repaints.
    app.set_input("/skin");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let get_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ConfigGetSkin,
                method,
                params,
            } if method == "config.get" && params["key"] == "skin" => Some(tag.clone()),
            _ => None,
        })
        .expect("config.get skin effect");
    app.on_response(get_tag, Ok(json!({"key": "skin", "value": "default"})));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Skin: default"))
    );
    app.set_input("/skin mono");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let set_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ConfigSetSkin { skin },
                method,
                params,
            } if method == "config.set"
                && params["key"] == "skin"
                && params["value"] == "mono"
                && skin == "mono" =>
            {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("config.set skin effect");
    app.on_response(
        set_tag,
        Ok(json!({
            "key": "skin",
            "value": "mono",
            "skin": {"name": "mono", "colors": {"ui_accent": "#aaaaaa"}}
        })),
    );
    assert_eq!(
        format!("{:?}", app.theme.palette.accent),
        "Rgb(170, 170, 170)"
    );
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("mono"))
    );

    // skin.changed events and explicit /theme switches keep the skin overlay.
    app.on_event_params(&event(
        "skin.changed",
        "",
        0,
        json!({"name": "ocean", "colors": {"ui_accent": "#5DB8F5"}}),
    ));
    assert_eq!(
        format!("{:?}", app.theme.palette.accent),
        "Rgb(93, 184, 245)"
    );
    app.set_input("/theme light");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.theme.name, hermes_tui::ThemeName::Light);
    assert_eq!(
        format!("{:?}", app.theme.palette.accent),
        "Rgb(93, 184, 245)"
    );
}

#[test]
fn statusbar_placement_git_mcp_version_and_background_session_cards() {
    let mut app = boot_app();
    let sid = app.session_id.clone().unwrap();
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join(".git")).unwrap();
    std::fs::write(repo.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    app.on_event_params(&event(
        "session.info",
        &sid,
        1,
        json!({
            "cwd": repo.path().to_string_lossy(),
            "version": "1.2.3",
            "release_date": "2026.1.1",
            "update_behind": 2,
            "mcp_servers": [
                {"name": "a", "connected": true},
                {"name": "b", "connected": true},
                {"name": "c", "connected": false}
            ]
        }),
    ));
    let rendered = render_app_to_string(&app, 140, 24);
    assert!(rendered.contains("⎇ main"), "{rendered}");
    assert!(rendered.contains("2 MCP"), "{rendered}");
    assert!(rendered.contains("v1.2.3 ↑2"), "{rendered}");

    // Active-session poll feeds background cards and the footer live count.
    let effects = app.on_response(
        RequestTag::ActiveSessions { for_picker: false },
        Ok(json!({
            "sessions": [
                {"id": sid, "title": "Test Chat", "status": "idle", "current": true},
                {"id": "bg-live-session", "title": "Background work", "status": "working", "model": "m2"}
            ]
        })),
    );
    assert!(effects.is_empty());
    let rendered = render_app_to_string(&app, 140, 28);
    assert!(rendered.contains("Background (1 live)"), "{rendered}");
    assert!(rendered.contains("Background work"), "{rendered}");
    assert!(rendered.contains("▶"), "{rendered}");
    assert!(rendered.contains("2 live"), "{rendered}");
    let tick_effects = app.on_tick(10_000_000);
    assert!(tick_effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::ActiveSessions { for_picker: false }, method, .. }
            if method == "session.active_list"
    )));

    // Status bar top/bottom placement and toggle persist in state.
    let state_dir = tempfile::tempdir().unwrap();
    let mut placed = boot_app_with(hermes_tui::AppOptions {
        state_dir: Some(state_dir.path().to_path_buf()),
        ..hermes_tui::AppOptions::interactive()
    });
    placed.set_input("/statusbar top");
    let effects = placed.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Local { action: hermes_tui::LocalAction::SaveState { state, .. } }
            if state.status_bar_position() == Some("top")
    )));
    let top = render_app_to_string(&placed, 100, 20);
    let first_line = top.lines().next().unwrap_or_default();
    assert!(first_line.contains("connected"), "{top}");
    placed.set_input("/statusbar bottom");
    placed.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let bottom = render_app_to_string(&placed, 100, 20);
    let first_line = bottom.lines().next().unwrap_or_default();
    assert!(!first_line.contains("connected"), "{bottom}");
    assert!(bottom.contains("connected"), "{bottom}");
    assert!(
        bottom.lines().last().unwrap_or_default().contains("› "),
        "{bottom}"
    );
    placed.set_input("/statusbar toggle");
    placed.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let off = render_app_to_string(&placed, 100, 20);
    assert!(!off.contains("connected"), "{off}");
    assert_eq!(placed.status_bar, hermes_tui::StatusBarMode::Off);
}

#[test]
fn picker_hidden_live_close_and_lineage_grouping() {
    let mut app = boot_app();
    let current = app.session_id.clone().unwrap();
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: vec![
            hermes_tui::protocol::SessionRow {
                id: "root".to_owned(),
                title: "Root".to_owned(),
                ..Default::default()
            },
            hermes_tui::protocol::SessionRow {
                id: "child".to_owned(),
                title: "Child".to_owned(),
                parent_id: Some("root".to_owned()),
                lineage_root: Some("root".to_owned()),
                ..Default::default()
            },
            hermes_tui::protocol::SessionRow {
                id: "other".to_owned(),
                title: "Other".to_owned(),
                hidden: true,
                ..Default::default()
            },
            hermes_tui::protocol::SessionRow {
                id: "live-bg".to_owned(),
                title: "Live Background".to_owned(),
                live: true,
                status: "working".to_owned(),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    // Hidden rows are excluded until the hidden-store toggle is enabled.
    assert_eq!(app.overlay.as_ref().unwrap().visible_indices().len(), 3);
    let effects = app.handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE));
    let list_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ListSessionsHidden { include_archived },
                method,
                params,
            } if method == "session.list"
                && params["include_hidden"] == true
                && !*include_archived =>
            {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("hidden session list request");
    app.on_response(
        list_tag,
        Ok(json!({
            "sessions": [
                {"id": "root", "title": "Root"},
                {"id": "child", "title": "Child", "parent_session_id": "root", "_lineage_root_id": "root"},
                {"id": "other", "title": "Other", "hidden": true}
            ]
        })),
    );
    let picker = app.overlay.as_ref().unwrap();
    assert!(picker.include_hidden);
    assert!(
        picker
            .rows
            .iter()
            .any(|row| row.id == "other" && row.hidden)
    );
    let rendered = render_app_to_string(&app, 120, 24);
    assert!(rendered.contains("(hidden)"), "{rendered}");

    // Hidden flag toggle sends session.set_hidden and updates the row.
    app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
    type_text(&mut app, "Other");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let effects = app.handle_key(key(KeyCode::Char('H'), KeyModifiers::NONE));
    let hide_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SetSessionHidden { session_id, hidden },
                method,
                params,
            } if method == "session.set_hidden"
                && session_id == "other"
                && !*hidden
                && params["session_id"] == "other" =>
            {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("session.set_hidden effect");
    app.on_response(
        hide_tag,
        Ok(json!({"hidden": false, "session_key": "other"})),
    );
    assert!(
        app.overlay
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .any(|row| row.id == "other" && !row.hidden)
    );
    app.overlay.as_mut().unwrap().query.clear();
    app.overlay.as_mut().unwrap().selected = 0;

    // Lineage grouping orders children under their parent and marks them.
    let effects = app.handle_key(key(KeyCode::Char('g'), KeyModifiers::NONE));
    assert!(effects.is_empty());
    let picker = app.overlay.as_ref().unwrap();
    assert!(picker.group_lineage);
    let ordered: Vec<String> = picker
        .visible_indices()
        .into_iter()
        .filter_map(|index| picker.rows.get(index))
        .map(|row| row.id.clone())
        .collect();
    let root_pos = ordered.iter().position(|id| id == "root").unwrap();
    let child_pos = ordered.iter().position(|id| id == "child").unwrap();
    assert!(child_pos == root_pos + 1, "{ordered:?}");
    let rendered = render_app_to_string(&app, 120, 24);
    assert!(rendered.contains("lineage grouped"), "{rendered}");
    assert!(rendered.contains("↳ Child"), "{rendered}");

    // Closing a background live row sends session.close and removes it from the picker.
    app.overlay.as_mut().unwrap().group_lineage = false;
    app.overlay.as_mut().unwrap().query.clear();
    app.overlay.as_mut().unwrap().selected = 0;
    // Select the live row via filter and close it.
    app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
    type_text(&mut app, "Live Background");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let effects = app.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE));
    let close_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ClosePickerLive { session_id },
                method,
                ..
            } if method == "session.close" && session_id == "live-bg" => Some(tag.clone()),
            _ => None,
        })
        .expect("session.close picker effect");
    app.on_response(
        close_tag,
        Ok(json!({"closed": true, "messages": ["plugin finalized"]})),
    );
    assert!(
        app.overlay
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .all(|row| row.id != "live-bg")
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("plugin finalized"))
    );
    assert!(app.session_id.as_deref() == Some(current.as_str()));
}

#[test]
fn slash_title_undo_rewind_backtrack_compress_fork_personality_worktree() {
    let mut app = boot_app();
    let sid = app.session_id.clone().unwrap();

    // /title reads/writes session.title directly and updates the header.
    app.set_input("/title Renamed Chat");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let title_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::Title { session_id, title },
                method,
                params,
            } if method == "session.title"
                && session_id == &sid
                && title.as_deref() == Some("Renamed Chat")
                && params["title"] == "Renamed Chat" =>
            {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("session.title effect");
    app.on_response(title_tag, Ok(json!({"title": "Renamed Chat"})));
    assert_eq!(app.session_title(), Some("Renamed Chat"));
    app.set_input("/title");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let read_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::Title { title, .. },
                method,
                params,
            } if method == "session.title" && title.is_none() && params.get("title").is_none() => {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("session.title read effect");
    app.on_response(read_tag, Ok(json!({"title": "Renamed Chat"})));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Session title set to Renamed Chat"))
    );

    // /undo uses session.undo, restores the prefill and trims the local exchange.
    app.transcript
        .push(hermes_tui::TranscriptEntry::user("hello"));
    app.transcript.push(hermes_tui::TranscriptEntry {
        role: hermes_tui::Role::Assistant,
        text: "reply".to_owned(),
        tools: Vec::new(),
    });
    app.set_input("/undo");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let undo_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::Undo { session_id },
                method,
                ..
            } if method == "session.undo" && session_id == &sid => Some(tag.clone()),
            _ => None,
        })
        .expect("session.undo effect");
    app.on_response(
        undo_tag,
        Ok(json!({
            "removed": 2,
            "prefill": "hello",
            "turns_undone": 1,
            "undo_hint": {"text": "Rollback hint line"}
        })),
    );
    assert_eq!(app.input, "hello");
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Undid 1 turn"))
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Rollback hint line"))
    );
    assert!(
        app.transcript
            .iter()
            .all(|entry| entry.text != "reply" && entry.text != "hello")
    );

    // /undo N uses session.mutate rewind.
    app.set_input("/undo 2");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let rewind_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::RewindTurns { session_id, turns },
                method,
                params,
            } if method == "session.mutate"
                && session_id == &sid
                && *turns == 2
                && params["operation"] == "rewind"
                && params["payload"]["turns"] == 2 =>
            {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("session.mutate rewind effect");
    app.on_response(rewind_tag, Ok(json!({"turns_undone": 2, "removed": 4})));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Undid 2 turns"))
    );

    // /backtrack maps onto rewind through slash.exec.
    app.set_input("/backtrack 2");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let backtrack_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                ..
            } if method == "slash.exec" && command == "rewind 2" => Some(tag.clone()),
            _ => None,
        })
        .expect("backtrack slash.exec effect");
    app.on_response(
        backtrack_tag,
        Ok(json!({"type": "exec", "output": "rewound"})),
    );

    // /compress supports preview/focus/here seams through session.compress.
    app.set_input("/compress --preview focus auth flow");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let compress_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::Compress { .. },
                method,
                params,
            } if method == "session.compress"
                && params["focus_topic"] == "--preview focus auth flow" =>
            {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("session.compress preview effect");
    app.on_response(
        compress_tag,
        Ok(json!({
            "status": "compressed",
            "removed": 4,
            "summary": {
                "headline": "Preview only",
                "token_line": "4 messages → 2 messages",
                "note": "no changes made"
            }
        })),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Preview only"))
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("4 messages → 2 messages"))
    );
    app.set_input("/compress here 3");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let here_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::Compress { .. },
                method,
                params,
            } if method == "session.compress" && params["focus_topic"] == "here 3" => {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("session.compress here effect");
    app.on_response(
        here_tag,
        Ok(json!({"status": "compressed", "removed": 2, "summary": {"noop": true, "headline": "Nothing to compress"}})),
    );

    // /fork branches directly through session.branch and switches to the child.
    app.set_input("/fork Feature");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let branch_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::BranchSession { session_id, name },
                method,
                params,
            } if method == "session.branch"
                && session_id == &sid
                && name == "Feature"
                && params["name"] == "Feature" =>
            {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("session.branch effect");
    let effects = app.on_response(
        branch_tag,
        Ok(json!({
            "session_id": "fork-child-123456",
            "title": "Feature",
            "message_count": 2
        })),
    );
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::ResumeSession { target, .. }, method, .. }
            if method == "session.resume" && target == "fork-child-123456"
    )));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Branched to Feature"))
    );

    // /personality reads/writes config.get/set personality.
    app.set_input("/personality concise");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let personality_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ConfigSetPersonality { name },
                method,
                params,
            } if method == "config.set"
                && name == "concise"
                && params["key"] == "personality"
                && params["value"] == "concise" =>
            {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("config.set personality effect");
    app.on_response(
        personality_tag,
        Ok(json!({"key": "personality", "value": "concise"})),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Personality set to concise"))
    );
    app.set_input("/personality");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let get_personality = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ConfigGetPersonality,
                method,
                params,
            } if method == "config.get" && params["key"] == "personality" => Some(tag.clone()),
            _ => None,
        })
        .expect("config.get personality effect");
    app.on_response(
        get_personality,
        Ok(json!({"key": "personality", "value": "concise"})),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Personality: concise"))
    );

    // /worktree delegates to slash.exec and surfaces output.
    app.set_input("/worktree list");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let worktree_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                ..
            } if method == "slash.exec" && command == "worktree list" => Some(tag.clone()),
            _ => None,
        })
        .expect("worktree slash.exec effect");
    app.on_response(worktree_tag, Ok(json!({"output": "worktree /repo main"})));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("worktree /repo main"))
    );
    app.set_input("/help");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let help = app
        .transcript
        .last()
        .map(|entry| entry.text.clone())
        .unwrap_or_default();
    for command in ["/skin", "/personality", "/worktree", "aliases: /backtrack"] {
        assert!(help.contains(command), "missing {command}: {help}");
    }
}

#[test]
fn vault_save_login_two_step_prompt_encodes_structured_json_answer() {
    let mut app = boot_app();
    let effects = app.on_server_request(
        json!("srq-save-login"),
        "vault.save_login",
        &json!({
            "session_id": "sess-1234567890abcdef",
            "origin": "https://example.com/login",
            "site": "example.com"
        }),
    );
    assert!(effects.is_empty());
    let rendered = render_app_to_string(&app, 90, 28);
    assert!(rendered.contains("vault save login"), "{rendered}");
    assert!(
        rendered.contains("Save login for example.com"),
        "{rendered}"
    );
    assert!(
        rendered.contains("origin: https://example.com/login"),
        "{rendered}"
    );
    type_text(&mut app, "alice");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.is_empty());
    let rendered = render_app_to_string(&app, 90, 28);
    assert!(rendered.contains("Password for alice"), "{rendered}");
    assert!(
        rendered.contains("Save login for example.com"),
        "{rendered}"
    );
    type_text(&mut app, "hunter2");
    let rendered = render_app_to_string(&app, 90, 28);
    assert!(!rendered.contains("hunter2"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let payload = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Respond { id, result } if id == &json!("srq-save-login") => result
                .get("value")
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        })
        .expect("vault save login response");
    let decoded: Value = serde_json::from_str(&payload).expect("structured JSON value");
    assert_eq!(
        decoded,
        json!({"identifier": "alice", "password": "hunter2"})
    );
    assert!(app.prompts.is_empty());

    // Empty identifier or Esc declines with an empty value (never a partial JSON blob).
    app.on_server_request(
        json!("srq-save-login-decline"),
        "vault.save_login",
        &json!({"site": "example.org"}),
    );
    let effects = app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-save-login-decline"),
            result: json!({"value": ""}),
        }]
    );
    app.on_server_request(
        json!("srq-save-login-empty-password"),
        "vault.save_login",
        &json!({"site": "example.org"}),
    );
    type_text(&mut app, "bob");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-save-login-empty-password"),
            result: json!({"value": ""}),
        }]
    );
}

#[test]
fn slash_payloads_handle_alias_skill_plugin_and_quick_commands() {
    let mut app = boot_app();
    // Alias responses re-dispatch the target with the original arguments.
    app.set_input("/shortcut mono");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let alias_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                ..
            } if method == "slash.exec" && command == "shortcut mono" => Some(tag.clone()),
            _ => None,
        })
        .expect("slash.exec effect");
    let effects = app.on_response(alias_tag, Ok(json!({"type": "alias", "target": "skin"})));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::ConfigSetSkin { skin }, method, params }
            if method == "config.set" && skin == "mono" && params["value"] == "mono"
    )));
    app.on_response(
        RequestTag::ConfigSetSkin {
            skin: "mono".to_owned(),
        },
        Ok(json!({"key": "skin", "value": "mono"})),
    );

    // Skill directives send the expanded message while showing the projected display line.
    app.set_input("/review focus");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let skill_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                ..
            } if method == "slash.exec" && command == "review focus" => Some(tag.clone()),
            _ => None,
        })
        .expect("slash.exec skill effect");
    let effects = app.on_response(
        skill_tag,
        Ok(json!({
            "type": "skill",
            "message": "[skill scaffold] body",
            "display": "/review focus",
            "notice": "⚡ Loading skill: review"
        })),
    );
    let submit = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: RequestTag::Submit { text, display, .. },
                method,
                params,
            } if method == "prompt.submit" => {
                Some((text.clone(), display.clone(), params["text"].clone()))
            }
            _ => None,
        })
        .expect("skill prompt submit");
    assert_eq!(submit.0, "[skill scaffold] body");
    assert_eq!(submit.1.as_deref(), Some("/review focus"));
    assert_eq!(submit.2, "[skill scaffold] body");
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.role == hermes_tui::Role::User && entry.text == "/review focus")
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Loading skill: review"))
    );
    app.on_response(
        RequestTag::Submit {
            session_id: app.session_id.clone().unwrap(),
            text: "[skill scaffold] body".to_owned(),
            display: Some("/review focus".to_owned()),
        },
        Ok(json!({"status": "streaming"})),
    );

    // Plugin directives render their output like exec output.
    app.set_input("/plug");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let plugin_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { .. },
                method,
                ..
            } if method == "slash.exec" => Some(tag.clone()),
            _ => None,
        })
        .expect("slash.exec plugin effect");
    app.on_response(
        plugin_tag,
        Ok(json!({"type": "plugin", "output": "plugin says hi", "warning": "w"})),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("plugin says hi"))
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Warning: w"))
    );
}

#[test]
fn activity_chrome_indicator_battery_and_prompt_cache_timers() {
    let state_dir = tempfile::tempdir().unwrap();
    let mut app = boot_app_with(hermes_tui::AppOptions {
        state_dir: Some(state_dir.path().to_path_buf()),
        ..hermes_tui::AppOptions::interactive()
    });
    let sid = app.session_id.clone().unwrap();

    // /statusbar indicator switches the busy face and persists locally + config.
    app.set_input("/statusbar indicator kaomoji");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let set_indicator = request_for_method(&effects, "config.set").expect("indicator config.set");
    assert_eq!(set_indicator.1["key"], "indicator");
    assert_eq!(set_indicator.1["value"], "kaomoji");
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Local {
            action: hermes_tui::LocalAction::SaveState { state, .. }
        } if state.indicator_style() == Some("kaomoji")
    )));
    app.on_tick(2_500);
    app.on_event_params(&event("message.start", &sid, 1, json!({})));
    app.on_tick(5_000);
    let expected = hermes_tui::dock::activity_indicator_for(
        hermes_tui::dock::IndicatorStyle::Kaomoji,
        5_000,
        Some(2_500),
        true,
    );
    let rendered = render_app_to_string(&app, 160, 24);
    assert!(rendered.contains(&expected), "{rendered}");
    app.set_input("/statusbar indicator");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (get_indicator, params) =
        request_for_method(&effects, "config.get").expect("indicator config.get");
    assert_eq!(params["key"], "indicator");
    app.on_response(
        get_indicator,
        Ok(json!({"key": "indicator", "value": "emoji"})),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("indicator: emoji"))
    );
    assert_eq!(app.indicator_style, hermes_tui::dock::IndicatorStyle::Emoji);
    app.set_input("/statusbar indicator bogus");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.transcript.iter().any(|entry| {
        entry
            .text
            .contains("usage: /statusbar indicator [ascii|emoji|kaomoji|unicode]")
    }));
    app.set_input("/statusbar indicator ascii");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        request_for_method(&effects, "config.set").unwrap().1["value"],
        "ascii"
    );

    // Battery toggle persists, requests an immediate reading and polls every 30s.
    app.set_input("/statusbar battery on");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let set_battery = request_for_method(&effects, "config.set").expect("battery config.set");
    assert_eq!(set_battery.1["key"], "battery");
    assert_eq!(set_battery.1["value"], "on");
    let (battery_tag, _) =
        request_for_method(&effects, "system.battery").expect("initial battery poll");
    assert!(matches!(battery_tag, RequestTag::BatteryPoll));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("battery indicator on"))
    );
    app.on_response(
        battery_tag,
        Ok(json!({"available": true, "percent": 42, "plugged": true, "category": "good"})),
    );
    assert_eq!(
        app.battery.as_ref(),
        Some(&hermes_tui::protocol::BatteryInfo {
            available: true,
            category: "good".to_owned(),
            percent: Some(42),
            plugged: Some(true),
        })
    );
    let rendered = render_app_to_string(&app, 160, 24);
    assert!(
        rendered.contains("⚡") && rendered.contains("42%"),
        "{rendered}"
    );
    let tick = app.on_tick(35_000);
    let (next_poll, _) = request_for_method(&tick, "system.battery").expect("periodic poll");
    assert!(matches!(next_poll, RequestTag::BatteryPoll));
    // Transient failures keep the last good reading.
    app.on_response(next_poll, Err(RpcError::new(-32603, "busy")));
    assert_eq!(app.battery.as_ref().unwrap().percent, Some(42));
    assert!(render_app_to_string(&app, 160, 24).contains("42%"));
    // Fresh lower reading updates the label and category colour input.
    let tick = app.on_tick(65_000);
    let (next_poll, _) = request_for_method(&tick, "system.battery").unwrap();
    app.on_response(
        next_poll,
        Ok(json!({"available": true, "percent": 17, "plugged": false, "category": "warn"})),
    );
    let rendered = render_app_to_string(&app, 160, 24);
    assert!(
        rendered.contains("🔋") && rendered.contains("17%"),
        "{rendered}"
    );

    // /statusbar battery status reports live/no-battery/error copy.
    app.set_input("/statusbar battery status");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (status_tag, _) = request_for_method(&effects, "system.battery").unwrap();
    app.on_response(
        status_tag,
        Ok(json!({"available": false, "percent": null, "plugged": null, "category": "dim"})),
    );
    assert!(
        app.transcript
            .last()
            .unwrap()
            .text
            .contains("battery indicator on — no battery detected on this machine")
    );
    app.set_input("/statusbar battery status");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (status_tag, _) = request_for_method(&effects, "system.battery").unwrap();
    app.on_response(
        status_tag,
        Ok(json!({"available": true, "percent": 44, "plugged": false, "category": "warn"})),
    );
    assert!(
        app.transcript
            .last()
            .unwrap()
            .text
            .contains("battery indicator on — currently 🔋 44%")
    );
    app.set_input("/statusbar battery status");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (status_tag, _) = request_for_method(&effects, "system.battery").unwrap();
    app.on_response(status_tag, Err(RpcError::new(-32601, "unsupported")));
    assert_eq!(app.transcript.last().unwrap().text, "battery indicator on");
    app.set_input("/statusbar battery maybe");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        app.transcript
            .last()
            .unwrap()
            .text
            .contains("usage: /statusbar battery [on|off|status]")
    );
    app.set_input("/statusbar battery off");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Local {
            action: hermes_tui::LocalAction::SaveState { state, .. }
        } if state.battery_enabled() == Some(false)
    )));
    assert!(app.battery.is_none());
    assert!(!render_app_to_string(&app, 160, 24).contains("17%"));

    // Prompt-cache countdown flips live -> cold purely from the ticker clock.
    app.on_tick(1_000_000);
    app.on_response(
        RequestTag::SessionStats {
            session_id: sid.clone(),
        },
        Ok(json!({"prompt_cache_warm_until": 1_060.0})),
    );
    let rendered = render_app_to_string(&app, 160, 24);
    assert!(rendered.contains("● live 1m"), "{rendered}");
    app.on_tick(1_061_000);
    let rendered = render_app_to_string(&app, 160, 24);
    assert!(rendered.contains("○ cold"), "{rendered}");
    app.on_event_params(&event(
        "session.usage",
        &sid,
        2,
        json!({"prompt_cache_warm_until": null}),
    ));
    let rendered = render_app_to_string(&app, 160, 24);
    assert!(!rendered.contains("○ cold"), "{rendered}");

    // Idle-since-last-response clock appears only while idle.
    app.on_event_params(&event("message.complete", &sid, 3, json!({"text": "done"})));
    app.on_tick(1_065_000);
    assert!(render_app_to_string(&app, 160, 24).contains("✓ 4s"));
    app.on_event_params(&event("message.start", &sid, 4, json!({})));
    assert!(!render_app_to_string(&app, 160, 24).contains("✓ 4s"));
}

#[test]
fn save_formats_use_session_export_and_write_local_files() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let cwd = dir.path().join("work");
    let mut app = boot_app_with(hermes_tui::AppOptions {
        state_dir: Some(state.clone()),
        ..hermes_tui::AppOptions::interactive()
    });
    let sid = app.session_id.clone().unwrap();
    app.session_info.cwd = cwd.to_string_lossy().into_owned();

    app.set_input("/save json");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, params) = request_for_method(&effects, "session.export").expect("session.export");
    assert_eq!(params["session_id"], sid);
    assert_eq!(params["format"], "json");
    assert_eq!(params["redact"], false);
    let effects = app.on_response(
        tag,
        Ok(json!({
            "format": "json",
            "filename": "hermes_session_example.json",
            "content": "{\"messages\":[]}"
        })),
    );
    let action = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Local {
                action: action @ hermes_tui::LocalAction::WriteSaveFile { .. },
            } => Some(action.clone()),
            _ => None,
        })
        .expect("save write effect");
    let hermes_tui::LocalAction::WriteSaveFile { path, content } = action else {
        unreachable!();
    };
    assert_eq!(
        path,
        state
            .join("sessions")
            .join("saved")
            .join("hermes_session_example.json")
            .to_string_lossy()
    );
    assert_eq!(content, "{\"messages\":[]}");
    assert!(app.transcript.iter().any(|entry| {
        entry
            .text
            .contains(&format!("conversation saved to: {path}"))
    }));

    // Format + named file + trailing redact resolves against session cwd.
    app.set_input("/save html reports/session.html redact");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, params) = request_for_method(&effects, "session.export").expect("html export");
    assert_eq!(params["format"], "html");
    assert_eq!(params["redact"], true);
    let effects = app.on_response(
        tag,
        Ok(json!({
            "format": "html",
            "filename": "ignored.html",
            "content": "<html>ok</html>"
        })),
    );
    let Effect::Local {
        action: hermes_tui::LocalAction::WriteSaveFile { path, content },
    } = &effects[0]
    else {
        panic!("expected save write effect: {effects:?}");
    };
    assert_eq!(
        path,
        &cwd.join("reports").join("session.html").to_string_lossy()
    );
    assert_eq!(content, "<html>ok</html>");

    // Server-side errors surface upstream copy and no write.
    app.set_input("/save md");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, _) = request_for_method(&effects, "session.export").unwrap();
    let effects = app.on_response(tag, Err(RpcError::new(4016, "not_found")));
    assert!(effects.is_empty());
    assert!(
        app.transcript
            .last()
            .unwrap()
            .text
            .contains("failed to save:")
    );

    // Legacy `/save <path>` markdown export and `/export` stay local writes.
    let legacy = dir.path().join("legacy.md");
    app.set_input(format!("/save {}", legacy.display()));
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Local {
            action: hermes_tui::LocalAction::WriteFile { path, content }
        }] if path == &legacy.to_string_lossy() && content.contains("# Test Chat")
    ));
    assert!(request_for_method(&effects, "session.export").is_none());
}

#[test]
fn search_covers_tool_args_and_streaming_deltas() {
    let mut app = boot_app();
    let sid = app.session_id.clone().unwrap();
    app.on_tick(1_000);
    app.on_event_params(&event("message.start", &sid, 1, json!({})));
    app.on_event_params(&event(
        "tool.start",
        &sid,
        2,
        json!({"tool_id": "t1", "name": "read_file", "args_text": "args-needle-xyz"}),
    ));
    app.on_event_params(&event(
        "message.delta",
        &sid,
        3,
        json!({"text": "delta needle text"}),
    ));
    assert_eq!(
        app.streaming.as_ref().unwrap().tools[0].args.as_deref(),
        Some("args-needle-xyz")
    );

    // Tool arguments are searchable while the turn is streaming.
    app.set_input("/search args-needle-xyz");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    if let Some(hermes_tui::PanelState::TranscriptSearch(search)) = &app.panel {
        assert_eq!(search.matches, vec![0]);
    } else {
        panic!("expected search panel");
    }
    let rendered = render_app_to_string(&app, 100, 20);
    assert!(rendered.contains("read_file"), "{rendered}");
    assert!(rendered.contains("args-needle-xyz"), "{rendered}");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.panel.is_none());
    assert_eq!(app.notice.as_deref(), Some("Jumped to live turn"));

    // Streaming deltas match the virtual live-turn entry too.
    app.set_input("/search delta needle");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    if let Some(hermes_tui::PanelState::TranscriptSearch(search)) = &app.panel {
        assert_eq!(search.matches, vec![0]);
    } else {
        panic!("expected search panel");
    }
    let rendered = render_app_to_string(&app, 100, 20);
    assert!(rendered.contains("delta needle text"), "{rendered}");

    // Completed tool traces keep their args in transcript search.
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    app.on_event_params(&event(
        "message.complete",
        &sid,
        4,
        json!({"text": "final answer"}),
    ));
    app.set_input("/search args-needle-xyz");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    if let Some(hermes_tui::PanelState::TranscriptSearch(search)) = &app.panel {
        assert_eq!(search.matches, vec![0]);
    } else {
        panic!("expected search panel");
    }
    // JSON args payloads without args_text are also indexed.
    let mut other = boot_app();
    other.on_event_params(&event(
        "tool.start",
        &sid,
        1,
        json!({"tool_id": "t2", "name": "grep", "args": {"pattern": "json-needle"}}),
    ));
    other.set_input("/search json-needle");
    other.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    if let Some(hermes_tui::PanelState::TranscriptSearch(search)) = &other.panel {
        assert_eq!(search.matches, vec![0]);
    } else {
        panic!("expected search panel");
    }
}

#[test]
fn picker_virtualizes_large_lists_and_windows_selection() {
    let mut app = boot_app();
    let rows: Vec<hermes_tui::protocol::SessionRow> = (0..5_000)
        .map(|index| hermes_tui::protocol::SessionRow {
            id: format!("session-{index:05}"),
            title: format!("Session {index:05}"),
            preview: format!("preview {index}"),
            message_count: index,
            ..Default::default()
        })
        .collect();
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows,
        ..Default::default()
    });
    let picker = app.overlay.as_ref().unwrap();
    assert_eq!(picker.visible_count(), 5_000);
    assert_eq!(picker.visible_at(0), Some(0));
    assert_eq!(picker.visible_at(4_999), Some(4_999));
    assert_eq!(picker.visible_at(5_000), None);

    app.handle_key(key(KeyCode::End, KeyModifiers::NONE));
    assert_eq!(app.overlay.as_ref().unwrap().selected, 4_999);
    let rendered = render_app_to_string(&app, 96, 12);
    assert!(rendered.contains("5000 session(s)"), "{rendered}");
    assert!(rendered.contains("Session 04999"), "{rendered}");
    assert!(!rendered.contains("Session 00000"), "{rendered}");
    app.handle_key(key(KeyCode::Home, KeyModifiers::NONE));
    let rendered = render_app_to_string(&app, 96, 12);
    assert!(rendered.contains("Session 00000"), "{rendered}");
    assert!(!rendered.contains("Session 04999"), "{rendered}");

    // Filtering changes the virtual count without building a huge render.
    let picker = app.overlay.as_mut().unwrap();
    picker.query = "Session 0250".to_owned();
    picker.selected = 0;
    assert_eq!(picker.visible_count(), 10);
    assert_eq!(picker.visible_at(0), Some(2_500));
    assert_eq!(picker.visible_at(9), Some(2_509));
    let rendered = render_app_to_string(&app, 96, 12);
    assert!(rendered.contains("Filter: Session 0250"), "{rendered}");
    assert!(rendered.contains("Session 02500"), "{rendered}");
}

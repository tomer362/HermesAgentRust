use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hermes_tui::app::{App, Effect, LocalAction, RequestTag};
use hermes_tui::markdown::markdown_lines;
use hermes_tui::program_status::{
    BlockedKind, ProgramState, ProgramStatusTracker, completion_outcome,
};
use hermes_tui::skin::Skin;
use hermes_tui::terminal::{TerminalDefaults, is_paintable_hex};
use hermes_tui::theme::{DARK_PALETTE, Theme, ThemeName};
use hermes_tui::ui::render_app_to_string;
use serde_json::{Value, json};

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn boot_app() -> App {
    let mut app = App::with_options(hermes_tui::AppOptions::interactive());
    let effects = app.on_connected(1_000);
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
    let _ = effects;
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

fn event(kind: &str, seq: u64, payload: Value) -> Value {
    json!({
        "type": kind,
        "session_id": "sess-1234567890abcdef",
        "seq": seq,
        "payload": payload,
    })
}

#[test]
fn app_program_status_tracks_busy_prompt_and_turn_outcome() {
    let mut app = boot_app();
    assert_eq!(app.program_status().state, ProgramState::Idle);

    app.on_event_params(&event("message.start", 1, json!({})));
    let report = app.program_status();
    assert_eq!(report.state, ProgramState::Working);
    assert_eq!(report.encode(), "\x1b]7501;state=working:app=hermes\x1b\\");

    app.on_event_params(&event(
        "message.complete",
        2,
        json!({"status": "error", "error": "HTTP 401", "text": ""}),
    ));
    let report = app.program_status();
    assert_eq!(report.state, ProgramState::Error);
    assert_eq!(report.msg, "HTTP 401");
    assert_eq!(
        hermes_tui::program_status::decode_program_status_message(&report.encode()).as_deref(),
        Some("HTTP 401")
    );

    let mut app = boot_app();
    app.on_event_params(&event("message.start", 1, json!({})));
    app.on_event_params(&event(
        "message.complete",
        2,
        json!({"status": "interrupted", "text": ""}),
    ));
    assert_eq!(app.program_status().state, ProgramState::Idle);

    let mut app = boot_app();
    app.on_server_request(json!(11), "approval", &json!({"command": "rm -rf build"}));
    let report = app.program_status();
    assert_eq!(report.state, ProgramState::Blocked);
    assert_eq!(report.kind, Some(BlockedKind::Permission));
    assert_eq!(report.msg, "rm -rf build");

    let mut app = boot_app();
    app.on_server_request(
        json!(12),
        "clarify",
        &json!({
            "questions": [
                {"qid": "a", "question": "Deploy?", "choices": ["yes", "no"]},
                {"qid": "b", "question": "Which region?", "choices": []}
            ]
        }),
    );
    let report = app.program_status();
    assert_eq!(report.state, ProgramState::Blocked);
    assert_eq!(report.kind, Some(BlockedKind::Question));
    assert_eq!(report.msg, "Deploy?");

    let mut app = boot_app();
    app.on_server_request(json!(13), "sudo", &json!({"session_id": null}));
    let report = app.program_status();
    assert_eq!(report.state, ProgramState::Blocked);
    assert_eq!(report.kind, Some(BlockedKind::Auth));
    assert_eq!(report.msg, "");
}

#[test]
fn emoji_presentation_is_normalized_in_markdown_and_rendered_transcript() {
    let palette = DARK_PALETTE;
    let lines = markdown_lines("⚠ careful ❤ done", 60, &palette, Default::default());
    let text: String = lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("⚠\u{fe0f} careful"), "{text:?}");
    assert!(text.contains("❤\u{fe0f} done"), "{text:?}");

    let mut app = boot_app();
    app.on_event_params(&event("message.start", 1, json!({})));
    app.on_event_params(&event(
        "message.delta",
        2,
        json!({"text": "⚠ careful ❤ done"}),
    ));
    app.on_event_params(&event(
        "message.complete",
        3,
        json!({"status": "complete", "text": "⚠ careful ❤ done"}),
    ));
    let rendered = render_app_to_string(&app, 80, 20);
    assert!(rendered.contains("⚠"), "{rendered}");
    assert!(rendered.contains("careful"), "{rendered}");
}

#[test]
fn terminal_setup_slash_command_emits_local_action_and_validates_target() {
    let mut app = boot_app();
    app.set_input("/terminal-setup vscode");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Local {
            action: LocalAction::TerminalSetup { target }
        } if target == "vscode"
    )));

    app.set_input("/terminal-setup auto");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Local {
            action: LocalAction::TerminalSetup { target }
        } if target == "auto"
    )));

    app.set_input("/terminal-setup bogus");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.is_empty());
    assert!(app.transcript.iter().any(|entry| {
        entry
            .text
            .contains("usage: /terminal-setup [auto|vscode|cursor|windsurf]")
    }));

    let help = hermes_tui::app::help_text();
    assert!(help.contains("/terminal-setup [auto|vscode|cursor|windsurf]"));
}

#[test]
fn theme_background_detection_and_terminal_default_paint_contract() {
    assert!(hermes_tui::theme::detect_light_mode(|key| {
        (key == "HERMES_TUI_BACKGROUND").then(|| "#ffffff".to_owned())
    }));
    assert!(!hermes_tui::theme::detect_light_mode(|key| {
        (key == "HERMES_TUI_BACKGROUND").then(|| "#1e1e1e".to_owned())
    }));
    assert!(hermes_tui::theme::detect_light_mode(|key| {
        (key == "HERMES_TUI_BACKGROUND").then(|| "#fff".to_owned())
    }));
    // Invalid hex is rejected strictly, not truncated/parsed partially.
    for junk in ["#fffgff", "ffggff", "#xyz", "#fffff", "#fffffff"] {
        assert!(!hermes_tui::theme::detect_light_mode(|key| {
            (key == "HERMES_TUI_BACKGROUND").then(|| junk.to_owned())
        }));
    }
    // Explicit mode pins outrank the background hint.
    assert!(!hermes_tui::theme::detect_light_mode(|key| match key {
        "HERMES_TUI_BACKGROUND" => Some("#ffffff".to_owned()),
        "HERMES_TUI_THEME" => Some("dark".to_owned()),
        _ => None,
    }));
    // Dark COLORFGBG dominates the Apple Terminal fallback; malformed fields
    // fall through to the allow-list.
    assert!(!hermes_tui::theme::detect_light_mode(|key| match key {
        "COLORFGBG" => Some("15;0".to_owned()),
        "TERM_PROGRAM" => Some("Apple_Terminal".to_owned()),
        _ => None,
    }));
    assert!(hermes_tui::theme::detect_light_mode(|key| match key {
        "COLORFGBG" => Some("15;".to_owned()),
        "TERM_PROGRAM" => Some("Apple_Terminal".to_owned()),
        _ => None,
    }));
    // Injectable allow-list proves precedence without relying on env.
    assert!(!hermes_tui::theme::detect_light_mode_with_defaults(
        |key| match key {
            "COLORFGBG" => Some("15;0".to_owned()),
            "TERM_PROGRAM" => Some("Apple_Terminal".to_owned()),
            _ => None,
        },
        &["Apple_Terminal"],
    ));
    assert!(hermes_tui::theme::detect_light_mode_with_defaults(
        |key| (key == "TERM_PROGRAM").then(|| "Apple_Terminal".to_owned()),
        &["Apple_Terminal"],
    ));

    let skin = Skin::from_value(&json!({
        "name": "ares",
        "colors": {
            "background": "#08201F",
            "ui_text": "#F8EEDD",
            "ui_accent": "#DD4A3A"
        },
        "branding": {"agent_name": "Ares Agent"}
    }))
    .expect("skin");
    let theme = Theme::from_name(ThemeName::Dark).with_skin(&skin);
    let (background, foreground) = hermes_tui::theme::terminal_defaults_for(&theme, Some(&skin));
    assert_eq!(background.as_deref(), Some("#08201F"));
    assert_eq!(foreground.as_deref(), Some("#f8eedd"));
    assert!(is_paintable_hex(background.as_deref().unwrap()));

    let mut defaults = TerminalDefaults::default();
    let painted = defaults.paint(
        background.as_deref().unwrap_or_default(),
        foreground.as_deref().unwrap_or_default(),
    );
    assert_eq!(painted, "\x1b]11;#08201F\x07\x1b]10;#f8eedd\x07");
    assert!(defaults.reset_sequences().contains("\x1b]110\x07"));

    // Without a skin background both defaults stay untouched/restored.
    let plain = Theme::dark();
    assert_eq!(
        hermes_tui::theme::terminal_defaults_for(&plain, None),
        (None, None)
    );
    assert_eq!(
        hermes_tui::theme::terminal_defaults_for(&plain, Some(&skin)),
        (Some("#08201F".to_owned()), Some("#f8eedd".to_owned()))
    );
    let mut plain_defaults = TerminalDefaults::default();
    assert_eq!(plain_defaults.paint("", ""), "");
}

#[test]
fn deterministic_snapshot_of_markdown_and_status_tracker_frames() {
    let palette = DARK_PALETTE;
    let lines = markdown_lines(
        "| key | value |\n| --- | --- |\n| ❤ | ⚠ ok |",
        40,
        &palette,
        Default::default(),
    );
    let rendered: Vec<String> = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect();
    let joined = rendered.join("\n");
    assert!(joined.contains("key"), "{joined}");
    assert!(joined.contains("value"), "{joined}");
    assert!(joined.contains("❤\u{fe0f}"), "{joined}");
    assert!(joined.contains("⚠\u{fe0f}"), "{joined}");

    let mut tracker = ProgramStatusTracker::new(150);
    let working =
        hermes_tui::program_status::encode_program_status(ProgramState::Working, None, "");
    tracker.observe(working.clone(), 100);
    assert_eq!(tracker.poll(249), None);
    assert_eq!(tracker.poll(250), Some(working));
    assert!(tracker.reported());

    let outcome = completion_outcome(false, "complete", None, "answer", false);
    assert_eq!(outcome.state, ProgramState::Done);
}

#[test]
fn osc_color_probe_and_theme_probe_contract() {
    let mut app = App::with_options(hermes_tui::AppOptions {
        initial_theme: Some(ThemeName::Auto),
        ..hermes_tui::AppOptions::interactive()
    });
    // Pure black is the unset-default fingerprint and never lands in the slot.
    assert!(!app.apply_terminal_color_probe(Some("#000000".to_owned()), None));
    assert!(app.probed_background.is_none());
    assert!(app.apply_terminal_color_probe(Some("#1e1e2e".to_owned()), Some("#cccccc".to_owned())));
    assert_eq!(app.probed_background.as_deref(), Some("#1e1e2e"));
    assert_eq!(app.probed_foreground.as_deref(), Some("#cccccc"));
    // First writer wins on a re-probe.
    assert!(!app.apply_terminal_color_probe(Some("#ffffff".to_owned()), None));
    assert_eq!(app.probed_background.as_deref(), Some("#1e1e2e"));

    let mut probe = hermes_tui::terminal::OscColorProbe::new(500, 150);
    let replies =
        probe.feed(b"\x1b]11;rgb:1e1e/2a2a/3f3f\x07\x1b]10;rgba:cccc/cccc/cccc/ffff\x1b\\");
    assert_eq!(replies.len(), 2);
    assert_eq!(probe.background(), Some("#1e2a3f"));
    assert_eq!(probe.foreground(), Some("#cccccc"));
    assert!(probe.is_complete());
    assert!(probe.expired(650));
    assert_eq!(
        hermes_tui::terminal::polarity_background_from_foreground("#cccccc"),
        Some("#1e1e1e")
    );
}

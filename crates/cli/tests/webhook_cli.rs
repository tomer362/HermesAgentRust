#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn seed(state: &Path, enabled: bool) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "platforms:\n  webhook:\n    enabled: {enabled}\n    extra:\n      host: 127.0.0.1\n      port: 8644\n"
        ),
    )
    .unwrap();
    profile
}

fn routes(profile: &Path) -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(profile.join("webhook_subscriptions.json")).unwrap(),
    )
    .unwrap()
}

#[test]
fn disabled_platform_reports_the_setup_hint() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, false);
    let output = cli(&state, &["webhook", "list"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).contains("Webhook platform is not enabled"),
        "{}",
        stdout(&output)
    );

    let subscribe = cli(&state, &["webhook", "subscribe", "alerts"]);
    assert_eq!(subscribe.status.code(), Some(1));
    assert!(
        stdout(&subscribe).contains("Webhook platform is not enabled"),
        "{}",
        stdout(&subscribe)
    );
}

#[test]
fn subscribe_list_update_and_remove_routes() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, true);

    let created = cli(
        &state,
        &[
            "webhook",
            "subscribe",
            "alerts",
            "--prompt",
            "Deploy {app}",
            "--events",
            "push, release",
            "--description",
            "Deploy alerts",
            "--skills",
            "deploy, ops",
            "--deliver",
            "telegram",
            "--deliver-chat-id",
            "123",
            "--secret",
            "topsecret-value",
            "--signature",
            "github",
        ],
    );
    assert!(created.status.success(), "{}", stderr(&created));
    let text = stdout(&created);
    assert!(
        text.contains("Created webhook subscription: alerts"),
        "{text}"
    );
    assert!(
        text.contains("URL:    http://127.0.0.1:8644/webhooks/alerts"),
        "{text}"
    );
    assert!(text.contains("Events: push, release"), "{text}");
    assert!(text.contains("Signature: github"), "{text}");
    assert!(text.contains("Deliver: telegram"), "{text}");
    assert!(text.contains("tops...alue"), "{text}");

    let stored = routes(&profile);
    assert_eq!(stored["alerts"]["secret"], "topsecret-value");
    assert_eq!(
        stored["alerts"]["events"],
        serde_json::json!(["push", "release"])
    );
    assert_eq!(
        stored["alerts"]["skills"],
        serde_json::json!(["deploy", "ops"])
    );
    assert_eq!(stored["alerts"]["deliver_extra"]["chat_id"], "123");
    assert_eq!(stored["alerts"]["signature"], "github");
    assert_eq!(stored["alerts"]["profile"], "default");
    assert!(
        stored["alerts"]["created_at"]
            .as_str()
            .unwrap()
            .ends_with('Z')
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(profile.join("webhook_subscriptions.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let listed = stdout(&cli(&state, &["webhook", "list"]));
    assert!(listed.contains("1 webhook subscription(s):"), "{listed}");
    assert!(listed.contains("\u{25c6} alerts"), "{listed}");
    assert!(
        listed.contains("URL:     http://127.0.0.1:8644/webhooks/alerts"),
        "{listed}"
    );
    assert!(listed.contains("Profile: default"), "{listed}");
    assert!(listed.contains("Events:  push, release"), "{listed}");
    assert!(listed.contains("Deliver: telegram"), "{listed}");

    let updated = cli(
        &state,
        &[
            "webhook",
            "add",
            "alerts",
            "--description",
            "Updated alerts",
        ],
    );
    assert!(updated.status.success(), "{}", stderr(&updated));
    assert!(stdout(&updated).contains("Updated webhook subscription: alerts"));
    let stored = routes(&profile);
    assert_eq!(stored["alerts"]["secret"], "topsecret-value");
    assert_eq!(stored["alerts"]["signature"], "github");
    assert_eq!(stored["alerts"]["description"], "Updated alerts");
    assert_eq!(stored["alerts"]["deliver"], "log");

    let removed = cli(&state, &["webhook", "rm", "alerts"]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(stdout(&removed).contains("Removed webhook subscription: alerts"));
    let listed = stdout(&cli(&state, &["webhook", "ls"]));
    assert!(
        listed.contains("No dynamic webhook subscriptions."),
        "{listed}"
    );
    let missing = cli(&state, &["webhook", "remove", "alerts"]);
    assert_eq!(missing.status.code(), Some(0));
    assert!(stdout(&missing).contains("No subscription named 'alerts'."));
}

#[test]
fn invalid_names_delivery_modes_and_profile_rebinds_are_refused() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, true);

    let bad_name = cli(&state, &["webhook", "subscribe", "Bad Name!"]);
    assert_eq!(bad_name.status.code(), Some(1));
    assert!(
        stdout(&bad_name).contains("Invalid name"),
        "{}",
        stdout(&bad_name)
    );

    let deliver_only_log = cli(
        &state,
        &["webhook", "subscribe", "direct", "--deliver-only"],
    );
    assert_eq!(deliver_only_log.status.code(), Some(1));
    assert!(
        stdout(&deliver_only_log).contains("requires --deliver to be a real target"),
        "{}",
        stdout(&deliver_only_log)
    );

    let conflict = cli(
        &state,
        &[
            "webhook",
            "subscribe",
            "direct",
            "--deliver",
            "telegram",
            "--deliver-only",
            "--cron-job",
            "job-1",
        ],
    );
    assert_eq!(conflict.status.code(), Some(1));
    assert!(
        stdout(&conflict).contains("mutually exclusive"),
        "{}",
        stdout(&conflict)
    );

    let direct = cli(
        &state,
        &[
            "webhook",
            "subscribe",
            "direct",
            "--deliver",
            "telegram",
            "--deliver-only",
            "--mirror-to-session",
            "--script",
            "filter.sh",
        ],
    );
    assert!(direct.status.success(), "{}", stderr(&direct));
    let stored = routes(&profile);
    assert_eq!(stored["direct"]["deliver_only"], true);
    assert_eq!(stored["direct"]["mirror_to_session"], true);
    assert_eq!(stored["direct"]["script"], "filter.sh");

    let rebind = cli(
        &state,
        &[
            "webhook",
            "subscribe",
            "direct",
            "--secret",
            stored["direct"]["secret"].as_str().unwrap(),
            "--route-profile",
            "coder",
        ],
    );
    assert_eq!(rebind.status.code(), Some(1));
    assert!(
        stdout(&rebind).contains("Rebinding a webhook route requires a new HMAC secret"),
        "{}",
        stdout(&rebind)
    );

    let test = cli(&state, &["webhook", "test", "direct"]);
    assert_eq!(test.status.code(), Some(0));
    assert!(
        stdout(&test).contains("Sending test POST to http://127.0.0.1:"),
        "{}",
        stdout(&test)
    );
}

#[test]
fn update_preserves_false_signature_and_enabled_flags() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, true);
    let subscribe = cli(
        &state,
        &[
            "webhook",
            "subscribe",
            "alerts",
            "--events",
            "push",
            "--prompt",
            "hi",
        ],
    );
    assert!(subscribe.status.success(), "{}", stdout(&subscribe));
    let path = profile.join("webhook_subscriptions.json");
    let mut stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    stored["alerts"]["signature"] = serde_json::json!(false);
    stored["alerts"]["enabled"] = serde_json::json!(false);
    std::fs::write(&path, serde_json::to_vec_pretty(&stored).unwrap()).unwrap();

    let updated = cli(
        &state,
        &[
            "webhook",
            "subscribe",
            "alerts",
            "--events",
            "push",
            "--prompt",
            "changed",
        ],
    );
    assert!(updated.status.success(), "{}", stdout(&updated));
    let stored: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(stored["alerts"]["signature"], false, "{stored}");
    assert_eq!(stored["alerts"]["enabled"], false, "{stored}");
}

#[test]
fn list_keeps_file_order_and_updates_keep_position() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, true);
    for name in ["zeta", "alpha", "mid"] {
        assert!(
            cli(&state, &["webhook", "subscribe", name])
                .status
                .success()
        );
    }
    assert!(
        cli(&state, &["webhook", "subscribe", "zeta", "--prompt", "x"])
            .status
            .success()
    );
    let text = stdout(&cli(&state, &["webhook", "list"]));
    let position = |name: &str| text.find(&format!("\u{25c6} {name}")).unwrap();
    assert!(
        position("zeta") < position("alpha") && position("alpha") < position("mid"),
        "{text}"
    );
    assert!(profile.join(".webhook_subscriptions.lock").exists());
}

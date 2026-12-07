#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_gateway::pairing::PairingStore;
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
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: m\n").unwrap();
    profile
}

#[test]
fn list_approve_revoke_and_clear_follow_upstream() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    assert!(stdout(&cli(&state, &["pairing", "list"])).contains("No pairing data found"));

    let store = PairingStore::open(&profile, None).unwrap();
    let code = store
        .generate_code("telegram", "42", "Ann")
        .unwrap()
        .unwrap();
    let listed = stdout(&cli(&state, &["pairing", "list"]));
    assert!(listed.contains("Pending Pairing Requests (1):"), "{listed}");
    assert!(listed.contains("42"), "{listed}");
    assert!(listed.contains("No approved users."), "{listed}");
    assert!(!listed.contains(&code));

    let wrong = stdout(&cli(
        &state,
        &["pairing", "approve", "telegram", "ZZZZZZZZ"],
    ));
    assert!(wrong.contains("not found or expired"), "{wrong}");

    let approved = stdout(&cli(
        &state,
        &["pairing", "approve", "Telegram", &code.to_lowercase()],
    ));
    assert!(
        approved.contains("Approved! User Ann (42) on telegram can now use the bot~"),
        "{approved}"
    );
    assert!(store.is_approved("telegram", "42"));
    assert!(stdout(&cli(&state, &["pairing", "list"])).contains("Approved Users (1):"));

    let revoked = stdout(&cli(&state, &["pairing", "revoke", "telegram", "42"]));
    assert!(
        revoked.contains("Revoked access for user 42 on telegram."),
        "{revoked}"
    );
    assert!(!store.is_approved("telegram", "42"));
    let missing = stdout(&cli(&state, &["pairing", "revoke", "telegram", "42"]));
    assert!(missing.contains("not found in approved list"), "{missing}");

    store.generate_code("telegram", "7", "").unwrap().unwrap();
    let cleared = stdout(&cli(&state, &["pairing", "clear-pending"]));
    assert!(
        cleared.contains("Cleared 1 pending pairing request(s)."),
        "{cleared}"
    );
    let again = stdout(&cli(&state, &["pairing", "clear-pending"]));
    assert!(again.contains("No pending requests to clear."), "{again}");
}

#[test]
fn request_ids_approve_and_lockouts_are_reported() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let store = PairingStore::open(&profile, None).unwrap();
    store.generate_code("telegram", "5", "").unwrap().unwrap();
    let id = store.list_pending(None).unwrap()[0].request_id.clone();
    let approved = stdout(&cli(&state, &["pairing", "approve", "telegram", &id]));
    assert!(approved.contains("User 5 on telegram"), "{approved}");

    for _ in 0..5 {
        cli(&state, &["pairing", "approve", "discord", "WRONGONE"]);
    }
    let locked = stdout(&cli(&state, &["pairing", "approve", "discord", "WRONGONE"]));
    assert!(locked.contains("is locked out"), "{locked}");
    assert!(locked.contains("Lockout clears in ~"), "{locked}");
}

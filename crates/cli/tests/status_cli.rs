use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::{Connection, params};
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

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("cron")).unwrap();
    std::fs::create_dir_all(profile.join("skills/demo")).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n  provider: openrouter\nterminal:\n  timeout: 42\n",
    )
    .unwrap();
    std::fs::write(
        profile.join(".env"),
        "OPENROUTER_API_KEY=sk-or-v1-abcdefghijklmnop\nTELEGRAM_BOT_TOKEN=123:abc\n",
    )
    .unwrap();
    std::fs::write(
        profile.join("cron/jobs.json"),
        r#"{"jobs":[{"enabled":true},{"enabled":false}]}"#,
    )
    .unwrap();
    std::fs::write(profile.join("skills/demo/SKILL.md"), "# Demo\n").unwrap();
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                content TEXT, sequence INTEGER NOT NULL
             );
             CREATE TABLE session_metadata (
                session_id TEXT PRIMARY KEY, source TEXT, archived INTEGER NOT NULL DEFAULT 0,
                auto_archived INTEGER NOT NULL DEFAULT 0
             );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_metadata(session_id, source) VALUES(?1, 'cli')",
            params!["one"],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO messages(session_id, role, content, sequence) VALUES('one', 'user', 'PRIVATE', 1)",
            [],
        )
        .unwrap();
    profile
}

#[test]
fn summary_reports_model_providers_platforms_and_jobs() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let output = cli(&state, &["status"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Hermes Agent Status"), "{text}");
    assert!(text.contains("Model:        safe-model"), "{text}");
    assert!(text.contains("Provider:     openrouter"), "{text}");
    assert!(text.contains("Providers:    openrouter"), "{text}");
    assert!(text.contains("Platforms:    telegram"), "{text}");
    assert!(text.contains("Jobs:         1 active / 2 total"), "{text}");
    assert!(text.contains("Run 'hermes status --full'"), "{text}");
    assert!(!text.contains("PRIVATE"), "{text}");
}

#[test]
fn full_report_adds_environment_terminal_keys_and_sessions() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let output = cli(&state, &["status", "--full"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("◆ Environment"), "{text}");
    assert!(text.contains("config.yaml:  exists"), "{text}");
    assert!(text.contains(".env:         exists"), "{text}");
    assert!(text.contains("Skills:       1"), "{text}");
    assert!(text.contains("◆ Terminal"), "{text}");
    assert!(text.contains("Backend:      local"), "{text}");
    assert!(text.contains("Timeout:      42s"), "{text}");
    assert!(text.contains("◆ API Keys"), "{text}");
    assert!(text.contains("openrouter:   configured"), "{text}");
    assert!(text.contains("anthropic:    not configured"), "{text}");
    assert!(text.contains("◆ Sessions"), "{text}");
    assert!(text.contains("Sessions:     1"), "{text}");
    assert!(text.contains("Messages:     1"), "{text}");
    assert!(text.contains("Database:"), "{text}");
    assert!(!text.contains("Run 'hermes status --full'"), "{text}");
}

#[test]
fn deep_reports_store_and_network_probes() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::write(profile.join(".env"), "").unwrap();
    let output = cli(&state, &["status", "--deep"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("◆ Deep checks"), "{text}");
    assert!(text.contains("Session store:opens cleanly"), "{text}");
    assert!(text.contains("Cron store:   parses 2 job(s)"), "{text}");
    assert!(text.contains("OpenRouter:   no key configured"), "{text}");
    assert!(text.contains("Port 18789:   "), "{text}");
}

#[test]
fn full_status_reports_auth_providers_without_secrets() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::write(
        profile.join("auth.json"),
        r#"{
            "providers": {
                "anthropic": {"logged_in": true, "account": "a@example.com"},
                "openrouter": {"type": "api-key"}
            },
            "credential_pool": {
                "openrouter": [
                    {"label": "one", "access_token": "SECRET-ONE"},
                    {"label": "two", "access_token": "SECRET-TWO"}
                ],
                "deepseek": [{"label": "three", "access_token": "SECRET-THREE"}]
            }
        }"#,
    )
    .unwrap();

    let output = cli(&state, &["status", "--full"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("◆ Auth Providers"), "{text}");
    assert!(
        text.contains("anthropic (logged in, a@example.com)"),
        "{text}"
    );
    assert!(text.contains("openrouter (stored, pool=2)"), "{text}");
    assert!(text.contains("deepseek (stored, pool=1)"), "{text}");
    assert!(!text.contains("SECRET"), "{text}");

    std::fs::remove_file(profile.join("auth.json")).unwrap();
    let text = stdout(&cli(&state, &["status", "--full"]));
    assert!(text.contains("Providers:    none stored"), "{text}");
}

#[test]
fn config_enabled_platforms_are_reported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let mut config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    config.push_str("platforms:\n  matrix:\n    enabled: true\n  discord:\n    enabled: false\n");
    std::fs::write(profile.join("config.yaml"), config).unwrap();

    let text = stdout(&cli(&state, &["status"]));
    assert!(text.contains("Platforms:    telegram, matrix"), "{text}");
    assert!(!text.contains("discord"), "{text}");
}

#[test]
fn status_shows_estop_and_terminal_env_override() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    std::fs::write(profile.join(".env"), "TERMINAL_ENV=docker\n").unwrap();
    std::fs::write(profile.join("ESTOP"), "maintenance\n").unwrap();
    let output = cli(&state, &["status", "--full"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Hermes is paused"), "{text}");
    assert!(
        text.contains("Backend:") && text.contains("docker"),
        "{text}"
    );
}

#[test]
fn irc_google_chat_and_ntfy_env_platforms_are_reported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let mut env = std::fs::read_to_string(profile.join(".env")).unwrap();
    env.push_str(
        "IRC_SERVER=irc.example\nIRC_CHANNEL=#hermes\nNTFY_TOPIC=alerts\nGOOGLE_CHAT_SERVICE_ACCOUNT_JSON=sa.json\n",
    );
    std::fs::write(profile.join(".env"), env).unwrap();
    let text = stdout(&cli(&state, &["status"]));
    assert!(
        text.contains("Platforms:    telegram, irc, google_chat, ntfy"),
        "{text}"
    );
}

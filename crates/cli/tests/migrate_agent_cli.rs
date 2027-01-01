#![forbid(unsafe_code)]

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("HERMES_NONINTERACTIVE");
    if cfg!(windows) {
        for var in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(var) {
                command.env(var, value);
            }
        }
    }
    command.output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn parse_yaml(path: &Path) -> serde_json::Value {
    hermes_config::document::parse_document(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn bare_migrate_detects_agents_and_reports_the_named_commands() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let empty = cli(&state, &home, &["migrate"]);
    assert!(empty.status.success(), "{}", stderr(&empty));
    assert!(
        stdout(&empty).contains("No other agent setup found on this computer"),
        "{}",
        stdout(&empty)
    );
    assert!(stdout(&empty).contains("hermes migrate claude-code"));

    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(home.join("Downloads")).unwrap();
    std::fs::write(home.join("Downloads/grok-bot-export.json"), "{}").unwrap();
    let found = cli(&state, &home, &["migrate"]);
    assert!(found.status.success(), "{}", stderr(&found));
    let text = stdout(&found);
    let sep = std::path::MAIN_SEPARATOR;
    assert!(
        text.contains(&format!(
            "Found: Claude Code (~{sep}.claude), Grok Bot (~{sep}Downloads{sep}grok-bot-export.json)"
        )),
        "{text}"
    );
    assert!(
        text.contains("hermes migrate claude-code") && text.contains("hermes migrate grok-bot"),
        "{text}"
    );
}

#[test]
fn claude_code_preview_then_apply_imports_memories_rules_mcp_skills_and_manifest() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    let source = home.join(".claude");
    std::fs::create_dir_all(source.join("skills/demo")).unwrap();
    std::fs::write(source.join("CLAUDE.md"), "Always answer briefly.\n").unwrap();
    std::fs::write(
        source.join("settings.json"),
        r#"{
  "permissions": {
    "allow": ["Bash(npm run test:*)", "Read(./secret)"],
    "deny": ["Bash(rm -rf:*)"]
  },
  "mcpServers": {
    "local": {"command": "npx", "args": ["demo"], "env": {"API_KEY": "secret", "MODE": "safe"}}
  }
}"#,
    )
    .unwrap();
    std::fs::write(
        home.join(".claude.json"),
        r#"{"mcpServers": {"remote": {"url": "https://example.test/mcp", "headers": {"Authorization": "Bearer secret", "X-Trace": "1"}}}}"#,
    )
    .unwrap();
    std::fs::write(
        source.join("skills/demo/SKILL.md"),
        "---\nname: demo\n---\n# demo\n",
    )
    .unwrap();
    let source_str = source.to_str().unwrap();

    let dry = cli(
        &state,
        &home,
        &[
            "migrate",
            "claude-code",
            "--source",
            source_str,
            "--dry-run",
        ],
    );
    assert!(dry.status.success(), "{} {}", stdout(&dry), stderr(&dry));
    let preview = stdout(&dry);
    assert!(
        preview.contains("Import preview (Claude Code)"),
        "{preview}"
    );
    assert!(
        preview.contains("stripped secret-like MCP value: local.env.API_KEY"),
        "{preview}"
    );
    assert!(
        preview.contains("stripped secret-like MCP value: remote.headers.Authorization"),
        "{preview}"
    );
    assert!(preview.contains("Dry run"), "{preview}");
    assert!(!state.join("config.yaml").exists());
    assert!(!state.join("memories/MEMORY.md").exists());
    assert!(!state.join("import-sync.json").exists());

    let apply = cli(
        &state,
        &home,
        &["migrate", "claude-code", "--source", source_str, "-y"],
    );
    assert!(
        apply.status.success(),
        "{} {}",
        stdout(&apply),
        stderr(&apply)
    );
    assert!(
        stdout(&apply).contains("Imported Claude Code setup"),
        "{}",
        stdout(&apply)
    );
    assert!(
        std::fs::read_to_string(state.join("memories/MEMORY.md"))
            .unwrap()
            .contains("Always answer briefly.")
    );
    let config = parse_yaml(&state.join("config.yaml"));
    assert_eq!(
        config["command_allowlist"],
        serde_json::json!(["npm run test*"])
    );
    assert_eq!(config["approvals"]["deny"], serde_json::json!(["rm -rf*"]));
    assert_eq!(
        config["mcp_servers"]["local"]["env"],
        serde_json::json!({"MODE": "safe"})
    );
    assert_eq!(
        config["mcp_servers"]["remote"]["headers"],
        serde_json::json!({"X-Trace": "1"})
    );
    let config_text = std::fs::read_to_string(state.join("config.yaml")).unwrap();
    assert!(!config_text.contains("secret"), "{config_text}");
    assert!(
        state
            .join("skills/claude-code-imports/demo/SKILL.md")
            .is_file()
    );
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("import-sync.json")).unwrap())
            .unwrap();
    let entry = &manifest["agents"]["claude-code"];
    assert_eq!(entry["source"], source_str);
    assert_eq!(entry["digest"].as_str().unwrap().len(), 64);
    assert_eq!(entry["imported_skills"], serde_json::json!(["demo"]));

    // A second apply keeps existing conflicts unless --overwrite is passed.
    let again = cli(
        &state,
        &home,
        &["migrate", "claude-code", "--source", source_str, "-y"],
    );
    assert!(again.status.success(), "{}", stdout(&again));
    assert!(
        stdout(&again).contains("skill 'demo' already exists"),
        "{}",
        stdout(&again)
    );
    assert!(
        stdout(&again).contains("MCP server 'local' already exists"),
        "{}",
        stdout(&again)
    );
}

#[test]
fn codex_toml_mcp_memories_and_skills_import() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    let source = home.join(".codex");
    std::fs::create_dir_all(source.join("memories")).unwrap();
    std::fs::create_dir_all(source.join("skills/s1")).unwrap();
    std::fs::write(source.join("AGENTS.md"), "Be precise.\n").unwrap();
    std::fs::write(source.join("memories/note.md"), "Remember X.\n").unwrap();
    std::fs::write(
        source.join("config.toml"),
        "[mcp_servers.demo]\ncommand = \"npx\"\nargs = [\"-y\", \"demo\"]\n\n[mcp_servers.demo.env]\nGITHUB_TOKEN = \"secret\"\nMODE = \"safe\"\n",
    )
    .unwrap();
    std::fs::write(source.join("skills/s1/SKILL.md"), "# s1\n").unwrap();
    let output = cli(
        &state,
        &home,
        &[
            "migrate",
            "codex",
            "--source",
            source.to_str().unwrap(),
            "-y",
        ],
    );
    assert!(
        output.status.success(),
        "{} {}",
        stdout(&output),
        stderr(&output)
    );
    let memory = std::fs::read_to_string(state.join("memories/MEMORY.md")).unwrap();
    assert!(
        memory.contains("Be precise.") && memory.contains("Remember X."),
        "{memory}"
    );
    let config = parse_yaml(&state.join("config.yaml"));
    assert_eq!(config["mcp_servers"]["demo"]["command"], "npx");
    assert_eq!(
        config["mcp_servers"]["demo"]["env"],
        serde_json::json!({"MODE": "safe"})
    );
    assert!(state.join("skills/codex-imports/s1/SKILL.md").is_file());
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("import-sync.json")).unwrap())
            .unwrap();
    assert!(manifest["agents"]["codex"]["digest"].is_string());
}

#[test]
fn cursor_rules_skills_mcp_and_overwrite_semantics() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    let source = home.join(".cursor");
    std::fs::create_dir_all(source.join("rules")).unwrap();
    std::fs::create_dir_all(source.join("skills/cat/land-it")).unwrap();
    std::fs::write(source.join("AGENTS.md"), "Cursor instructions.\n").unwrap();
    std::fs::write(
        source.join("rules/style.mdc"),
        "---\ndescription: routing only\n---\nUse tabs.\n",
    )
    .unwrap();
    std::fs::write(
        source.join("mcp.json"),
        r#"{"mcpServers": {"cursor-srv": {"command": "node", "env": {"API_TOKEN": "secret", "PLAIN": "1"}}}}"#,
    )
    .unwrap();
    std::fs::write(source.join("skills/cat/land-it/SKILL.md"), "# land it v1\n").unwrap();
    let output = cli(
        &state,
        &home,
        &[
            "migrate",
            "cursor",
            "--source",
            source.to_str().unwrap(),
            "-y",
        ],
    );
    assert!(
        output.status.success(),
        "{} {}",
        stdout(&output),
        stderr(&output)
    );
    let memory = std::fs::read_to_string(state.join("memories/MEMORY.md")).unwrap();
    assert!(memory.contains("Cursor instructions."), "{memory}");
    assert!(memory.contains("Use tabs."), "{memory}");
    assert!(!memory.contains("description: routing only"), "{memory}");
    let config = parse_yaml(&state.join("config.yaml"));
    assert_eq!(
        config["mcp_servers"]["cursor-srv"]["env"],
        serde_json::json!({"PLAIN": "1"})
    );
    let skill = state.join("skills/cursor-imports/land-it/SKILL.md");
    assert_eq!(std::fs::read_to_string(&skill).unwrap(), "# land it v1\n");

    // Change sources, re-import without overwrite: conflicts are kept.
    std::fs::write(source.join("skills/cat/land-it/SKILL.md"), "# land it v2\n").unwrap();
    std::fs::write(
        source.join("mcp.json"),
        r#"{"mcpServers": {"cursor-srv": {"command": "node2"}}}"#,
    )
    .unwrap();
    let kept = cli(
        &state,
        &home,
        &[
            "migrate",
            "cursor",
            "--source",
            source.to_str().unwrap(),
            "-y",
        ],
    );
    assert!(kept.status.success(), "{}", stdout(&kept));
    assert_eq!(std::fs::read_to_string(&skill).unwrap(), "# land it v1\n");
    assert_eq!(
        parse_yaml(&state.join("config.yaml"))["mcp_servers"]["cursor-srv"]["command"],
        "node"
    );

    let overwrite = cli(
        &state,
        &home,
        &[
            "migrate",
            "cursor",
            "--source",
            source.to_str().unwrap(),
            "--overwrite",
            "-y",
        ],
    );
    assert!(overwrite.status.success(), "{}", stdout(&overwrite));
    assert_eq!(std::fs::read_to_string(&skill).unwrap(), "# land it v2\n");
    assert_eq!(
        parse_yaml(&state.join("config.yaml"))["mcp_servers"]["cursor-srv"]["command"],
        "node2"
    );
}

#[test]
fn openclaw_import_maps_persona_memory_model_and_gates_secrets() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    let source = home.join(".openclaw");
    std::fs::create_dir_all(source.join("workspace/skills/oc")).unwrap();
    std::fs::write(source.join("SOUL.md"), "workspace stray\n").unwrap();
    std::fs::write(source.join("workspace/SOUL.md"), "OpenClaw soul\n").unwrap();
    std::fs::write(
        source.join("workspace/MEMORY.md"),
        "mem one\n\u{00a7}\nmem two\n",
    )
    .unwrap();
    std::fs::write(source.join("workspace/USER.md"), "user fact\n").unwrap();
    std::fs::write(source.join("workspace/skills/oc/SKILL.md"), "# oc\n").unwrap();
    std::fs::write(
        source.join("openclaw.json"),
        r#"{
  "agents": {"defaults": {"model": "openrouter/qwen3", "timeoutSeconds": 120, "userTimezone": "UTC"}},
  "mcp": {"servers": {"local": {"command": "npx", "env": {"SECRET_TOKEN": "s", "SAFE": "1"}}}}
}"#,
    )
    .unwrap();
    std::fs::write(source.join(".env"), "OPENROUTER_API_KEY=sk-or-secret\n").unwrap();

    let state = temp.path().join("state");
    let without = cli(
        &state,
        &home,
        &[
            "migrate",
            "openclaw",
            "--source",
            source.to_str().unwrap(),
            "-y",
        ],
    );
    assert!(
        without.status.success(),
        "{} {}",
        stdout(&without),
        stderr(&without)
    );
    assert!(
        stdout(&without).contains("API key/token candidate(s) were not imported"),
        "{}",
        stdout(&without)
    );
    assert_eq!(
        std::fs::read_to_string(state.join("SOUL.md")).unwrap(),
        "OpenClaw soul\n"
    );
    let memory = std::fs::read_to_string(state.join("memories/MEMORY.md")).unwrap();
    assert!(
        memory.contains("mem one") && memory.contains("mem two"),
        "{memory}"
    );
    let user = std::fs::read_to_string(state.join("memories/USER.md")).unwrap();
    assert!(user.contains("user fact"), "{user}");
    let config = parse_yaml(&state.join("config.yaml"));
    assert_eq!(config["model"]["provider"], "openrouter");
    assert_eq!(config["model"]["default"], "qwen3");
    assert_eq!(config["agent"]["max_turns"], 12);
    assert_eq!(config["timezone"], "UTC");
    assert_eq!(
        config["mcp_servers"]["local"]["env"],
        serde_json::json!({"SAFE": "1"})
    );
    assert!(state.join("skills/openclaw-imports/oc/SKILL.md").is_file());
    assert!(
        !std::fs::read_to_string(state.join(".env"))
            .unwrap_or_default()
            .contains("OPENROUTER_API_KEY")
    );

    let state_with = temp.path().join("state-with");
    let with = cli(
        &state_with,
        &home,
        &[
            "migrate",
            "openclaw",
            "--source",
            source.to_str().unwrap(),
            "--migrate-secrets",
            "-y",
        ],
    );
    assert!(with.status.success(), "{} {}", stdout(&with), stderr(&with));
    let env = std::fs::read_to_string(state_with.join(".env")).unwrap();
    assert!(env.contains("OPENROUTER_API_KEY=sk-or-secret"), "{env}");
    assert!(!stdout(&with).contains("sk-or-secret"));
}

#[test]
fn grok_bot_export_imports_and_refuses_credential_keys() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let export = temp.path().join("grok-bot-export.json");
    std::fs::write(
        &export,
        r#"{
  "instructions": "Grok Bot persona",
  "memories": ["grok memory"],
  "user_facts": ["grok fact"],
  "mcp_servers": {"g": {"command": "npx", "env": {"TOKEN": "bad", "KEEP": "1"}}}
}"#,
    )
    .unwrap();
    let imported = cli(
        &state,
        &home,
        &[
            "migrate",
            "grok-bot",
            "--source",
            export.to_str().unwrap(),
            "-y",
        ],
    );
    assert!(
        imported.status.success(),
        "{} {}",
        stdout(&imported),
        stderr(&imported)
    );
    assert!(stdout(&imported).contains("stripped secret-like MCP value: g.env.TOKEN"));
    assert_eq!(
        std::fs::read_to_string(state.join("SOUL.md")).unwrap(),
        "Grok Bot persona"
    );
    assert!(
        std::fs::read_to_string(state.join("memories/MEMORY.md"))
            .unwrap()
            .contains("grok memory")
    );
    assert!(
        std::fs::read_to_string(state.join("memories/USER.md"))
            .unwrap()
            .contains("grok fact")
    );
    let config = parse_yaml(&state.join("config.yaml"));
    assert_eq!(
        config["mcp_servers"]["g"]["env"],
        serde_json::json!({"KEEP": "1"})
    );

    let bad_state = temp.path().join("bad-state");
    let bad_export = temp.path().join("bad.json");
    std::fs::write(&bad_export, r#"{"api_key": "sk-secret-value"}"#).unwrap();
    let refused = cli(
        &bad_state,
        &home,
        &[
            "migrate",
            "grok-bot",
            "--source",
            bad_export.to_str().unwrap(),
            "-y",
        ],
    );
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("credential-looking key 'api_key'"),
        "{}",
        stderr(&refused)
    );
    assert!(!bad_state.join("SOUL.md").exists());
}

#[test]
fn openbot_workspace_imports_persona_memories_and_skills() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    let agents = home.join("OpenBot/Agents");
    std::fs::create_dir_all(agents.join("agent1/skills/s")).unwrap();
    std::fs::write(agents.join("agent1/AGENTS.md"), "Agent one persona\n").unwrap();
    std::fs::write(agents.join("agent1/MEMORY.md"), "agent memory\n").unwrap();
    std::fs::write(agents.join("agent1/skills/s/SKILL.md"), "# s\n").unwrap();
    let output = cli(
        &state,
        &home,
        &[
            "migrate",
            "openbot",
            "--source",
            agents.to_str().unwrap(),
            "--bot",
            "agent1",
            "-y",
        ],
    );
    assert!(
        output.status.success(),
        "{} {}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(
        std::fs::read_to_string(state.join("SOUL.md")).unwrap(),
        "Agent one persona\n"
    );
    assert!(
        std::fs::read_to_string(state.join("memories/MEMORY.md"))
            .unwrap()
            .contains("agent memory")
    );
    assert!(state.join("skills/openbot-imports/s/SKILL.md").is_file());
}

#[test]
fn grok_bot_routines_become_paused_cron_jobs_and_event_notes() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let export = temp.path().join("grok-bot-export.json");
    std::fs::write(
        &export,
        r#"{
  "name": "Scout",
  "instructions": "Scout persona",
  "routines": [
    {"name": "Daily digest", "schedule": "0 9 * * *", "prompt": "Summarize inbox", "timezone": "UTC"},
    {"name": "Slack ping", "trigger": {"type": "slack", "channel": "C1"}, "instruction": "Reply to ping"}
  ]
}"#,
    )
    .unwrap();
    let state = temp.path().join("state");
    let imported = cli(
        &state,
        &home,
        &[
            "migrate",
            "grok-bot",
            "--source",
            export.to_str().unwrap(),
            "-y",
        ],
    );
    assert!(
        imported.status.success(),
        "{} {}",
        stdout(&imported),
        stderr(&imported)
    );
    let text = stdout(&imported);
    assert!(text.contains("routine: Daily digest"), "{text}");
    assert!(text.contains("event routines note"), "{text}");
    let jobs: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("cron/jobs.json")).unwrap())
            .unwrap();
    let jobs = jobs["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(jobs[0]["name"], "Daily digest");
    assert_eq!(jobs[0]["prompt"], "Summarize inbox");
    assert_eq!(jobs[0]["enabled"], false);
    assert_eq!(jobs[0]["state"], "paused");
    assert_eq!(jobs[0]["schedule"]["expr"], "0 9 * * *");
    assert_eq!(jobs[0]["timezone"], "UTC");
    let note =
        std::fs::read_to_string(state.join("grok-bot-import/scout-event-routines.md")).unwrap();
    assert!(
        note.contains("Slack ping") && note.contains("slack") && note.contains("Reply to ping"),
        "{note}"
    );

    let active_state = temp.path().join("active-state");
    let active = cli(
        &active_state,
        &home,
        &[
            "migrate",
            "grok-bot",
            "--source",
            export.to_str().unwrap(),
            "--activate-routines",
            "-y",
        ],
    );
    assert!(
        active.status.success(),
        "{} {}",
        stdout(&active),
        stderr(&active)
    );
    let jobs: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(active_state.join("cron/jobs.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(jobs["jobs"][0]["enabled"], true);
    assert_eq!(jobs["jobs"][0]["state"], "scheduled");
}

#[test]
fn openclaw_maps_secret_refs_allowlist_tts_and_auth_profiles() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    let source = home.join(".openclaw");
    std::fs::create_dir_all(source.join("agents/main/agent")).unwrap();
    std::fs::write(
        source.join("openclaw.json"),
        r#"{
  "models": {"providers": {"openrouter": {"baseUrl": "https://openrouter.ai/api/v1", "apiKey": {"source": "env", "id": "OPENROUTER_API_KEY"}}}},
  "channels": {"discord": {"token": "${DISCORD_TOKEN}"}},
  "tools": {"web": {"search": {"brave": {"apiKey": "brave-secret"}}}},
  "messages": {"tts": {"providers": {"elevenlabs": {"voiceId": "voice-1", "modelId": "model-1"}}}}
}"#,
    )
    .unwrap();
    std::fs::write(
        source.join(".env"),
        "OPENROUTER_API_KEY=sk-from-ref\nDISCORD_TOKEN=discord-secret\n",
    )
    .unwrap();
    std::fs::write(
        source.join("exec-approvals.json"),
        r#"{"allowlist": [{"pattern": "git status"}, {"pattern": "npm test"}]}"#,
    )
    .unwrap();
    std::fs::write(
        source.join("agents/main/agent/auth-profiles.json"),
        r#"{"profiles": {"anthropic": {"apiKey": "sk-auth-profile"}}}"#,
    )
    .unwrap();
    let state = temp.path().join("state");
    let imported = cli(
        &state,
        &home,
        &[
            "migrate",
            "openclaw",
            "--source",
            source.to_str().unwrap(),
            "--migrate-secrets",
            "-y",
        ],
    );
    assert!(
        imported.status.success(),
        "{} {}",
        stdout(&imported),
        stderr(&imported)
    );
    let text = stdout(&imported);
    assert!(
        !text.contains("sk-from-ref") && !text.contains("sk-auth-profile"),
        "{text}"
    );
    let config = parse_yaml(&state.join("config.yaml"));
    assert_eq!(
        config["command_allowlist"],
        serde_json::json!(["git status", "npm test"])
    );
    assert_eq!(config["tts"]["provider"], "elevenlabs");
    assert_eq!(config["tts"]["elevenlabs"]["voice_id"], "voice-1");
    assert_eq!(config["tts"]["elevenlabs"]["model_id"], "model-1");
    let env = std::fs::read_to_string(state.join(".env")).unwrap();
    for expected in [
        "OPENROUTER_API_KEY=sk-from-ref",
        "DISCORD_BOT_TOKEN=discord-secret",
        "BRAVE_API_KEY=brave-secret",
        "ANTHROPIC_API_KEY=sk-auth-profile",
    ] {
        assert!(env.contains(expected), "missing {expected} in {env}");
    }
}

#[test]
fn openclaw_imports_providers_messaging_tts_assets_and_archives() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    let source = home.join(".openclaw");
    std::fs::create_dir_all(source.join("workspace/tts/voices")).unwrap();
    std::fs::create_dir_all(source.join("workspace/tts/generated")).unwrap();
    std::fs::create_dir_all(source.join("workspace/tts/__pycache__")).unwrap();
    std::fs::create_dir_all(source.join("credentials")).unwrap();
    std::fs::write(source.join("workspace/IDENTITY.md"), "identity doc\n").unwrap();
    std::fs::write(source.join("workspace/TOOLS.md"), "tools doc\n").unwrap();
    std::fs::write(source.join("workspace/HEARTBEAT.md"), "heartbeat doc\n").unwrap();
    std::fs::write(source.join("workspace/BOOTSTRAP.md"), "bootstrap doc\n").unwrap();
    std::fs::write(source.join("workspace/tts/voices/v1.mp3"), b"voice-bytes").unwrap();
    std::fs::write(source.join("workspace/tts/generated/skip.mp3"), b"skip").unwrap();
    std::fs::write(source.join("workspace/tts/__pycache__/x.pyc"), b"skip").unwrap();
    std::fs::write(
        source.join("credentials/telegram-default-allowFrom.json"),
        r#"{"allowFrom": [222, "333"]}"#,
    )
    .unwrap();
    std::fs::write(
        source.join("openclaw.json"),
        r##"{
  "models": {"providers": {
    "acme": {"baseUrl": "https://acme.test/v1", "apiType": "anthropic-messages", "apiKey": "sk-acme-secret"},
    "local": {"baseUrl": "http://127.0.0.1:8080/v1", "api": "openai-completions"}
  }},
  "channels": {
    "telegram": {"botToken": "tg-secret", "allowFrom": ["111"]},
    "discord": {"token": "dc-secret", "allowFrom": ["u1", "u2"], "requireMention": true, "autoThread": false},
    "slack": {"botToken": "sb-secret", "appToken": "sa-secret", "allowFrom": ["s1"]},
    "whatsapp": {"allowFrom": ["15550001"]},
    "signal": {"account": "+15550002", "httpUrl": "http://signal.test", "allowFrom": ["+15550003"]},
    "matrix": {"accessToken": "mt-secret", "homeserverUrl": "https://matrix.test", "userId": "@bot:test", "allowFrom": ["@alice:test"]},
    "mattermost": {"botToken": "mm-secret", "url": "https://mm.test", "teamId": "T1", "allowFrom": ["m1"]},
    "irc": {"server": "irc.test", "nick": "hermes", "channels": ["#a", "#b"]},
    "googlechat": {"serviceAccountKeyPath": "/path/key.json"},
    "msteams": {"botToken": "teams-secret", "allowFrom": ["t1"]},
    "twitch": {"token": "tw-secret", "channels": ["chan"]},
    "nostr": {"nsec": "ns-secret", "relays": ["wss://r.test"]},
    "bluebubbles": {"server": "http://bb.test", "password": "bb-secret"}
  },
  "messages": {"tts": {"providers": {
    "elevenlabs": {"voiceId": "v1", "apiKey": "el-secret"},
    "openai": {"voice": "alloy", "apiKey": "oa-secret"}
  }}},
  "plugins": {"entries": {"p1": {"enabled": true}}},
  "cron": {"jobs": [{"name": "job1"}]},
  "hooks": {"internal": {"enabled": true}},
  "memory": {"backend": "qmd"},
  "skills": {"entries": {"skill1": {"enabled": true}}},
  "ui": {"theme": "dark"},
  "logging": {"level": "debug"},
  "agents": {"defaults": {"models": {"alias": "model-x"}}, "list": [{"id": "a1"}]},
  "bindings": [{"agentId": "a1", "channel": "telegram"}],
  "session": {"identityLinks": {"a": "b"}}
}"##,
    )
    .unwrap();
    let source_str = source.to_str().unwrap();

    let dry_state = temp.path().join("dry-state");
    let dry = cli(
        &dry_state,
        &home,
        &[
            "migrate",
            "openclaw",
            "--source",
            source_str,
            "--migrate-secrets",
            "--dry-run",
        ],
    );
    assert!(dry.status.success(), "{} {}", stdout(&dry), stderr(&dry));
    let preview = stdout(&dry);
    assert!(
        preview.contains("custom provider: acme (https://acme.test/v1, anthropic_messages)"),
        "{preview}"
    );
    assert!(
        preview.contains("custom provider: local (http://127.0.0.1:8080/v1, chat_completions)"),
        "{preview}"
    );
    assert!(preview.contains("TTS assets: 1 file(s)"), "{preview}");
    assert!(
        preview.contains("archive: workspace/IDENTITY.md"),
        "{preview}"
    );
    assert!(preview.contains("archive: cron-config.json"), "{preview}");
    assert!(
        preview.contains("archive: channels-deep-config.json"),
        "{preview}"
    );
    assert!(!dry_state.join("tts").exists());
    assert!(!dry_state.join("migration").exists());
    assert!(!dry_state.join("config.yaml").exists());

    let state = temp.path().join("state");
    let imported = cli(
        &state,
        &home,
        &[
            "migrate",
            "openclaw",
            "--source",
            source_str,
            "--migrate-secrets",
            "-y",
        ],
    );
    assert!(
        imported.status.success(),
        "{} {}",
        stdout(&imported),
        stderr(&imported)
    );
    let config = parse_yaml(&state.join("config.yaml"));
    let providers = config["custom_providers"].as_array().unwrap();
    assert_eq!(providers.len(), 2, "{providers:?}");
    let acme = providers
        .iter()
        .find(|entry| entry["name"] == "acme")
        .unwrap();
    assert_eq!(acme["base_url"], "https://acme.test/v1");
    assert_eq!(acme["api_mode"], "anthropic_messages");
    assert_eq!(acme["api_key"], "");
    let local = providers
        .iter()
        .find(|entry| entry["name"] == "local")
        .unwrap();
    assert_eq!(local["base_url"], "http://127.0.0.1:8080/v1");
    assert_eq!(local["api_mode"], "chat_completions");
    assert_eq!(config["discord"]["require_mention"], true);
    assert_eq!(config["discord"]["auto_thread"], false);

    let env = std::fs::read_to_string(state.join(".env")).unwrap();
    for expected in [
        "TELEGRAM_ALLOWED_USERS=111,222,333",
        "DISCORD_ALLOWED_USERS=u1,u2",
        "SLACK_ALLOWED_USERS=s1",
        "WHATSAPP_ALLOWED_USERS=15550001",
        "SIGNAL_ACCOUNT=+15550002",
        "SIGNAL_HTTP_URL=http://signal.test",
        "SIGNAL_ALLOWED_USERS=+15550003",
        "MATRIX_ALLOWED_USERS=@alice:test",
        "MATRIX_HOMESERVER_URL=https://matrix.test",
        "MATRIX_USER_ID=@bot:test",
        "MATTERMOST_ALLOWED_USERS=m1",
        "MATTERMOST_URL=https://mm.test",
        "MATTERMOST_TEAM_ID=T1",
        "IRC_SERVER=irc.test",
        "IRC_NICK=hermes",
        "IRC_CHANNELS=\"#a,#b\"",
        "GOOGLE_CHAT_SA_KEY_PATH=/path/key.json",
        "MSTEAMS_ALLOWED_USERS=t1",
        "BLUEBUBBLES_SERVER=http://bb.test",
        "NOSTR_RELAYS=wss://r.test",
        "TWITCH_CHANNELS=chan",
        "TELEGRAM_BOT_TOKEN=tg-secret",
        "DISCORD_BOT_TOKEN=dc-secret",
        "SLACK_BOT_TOKEN=sb-secret",
        "SLACK_APP_TOKEN=sa-secret",
        "MATRIX_ACCESS_TOKEN=mt-secret",
        "MATTERMOST_BOT_TOKEN=mm-secret",
        "MSTEAMS_BOT_TOKEN=teams-secret",
        "TWITCH_BOT_TOKEN=tw-secret",
        "NOSTR_NSEC=ns-secret",
        "BLUEBUBBLES_PASSWORD=bb-secret",
        "ELEVENLABS_API_KEY=el-secret",
        "VOICE_TOOLS_OPENAI_KEY=oa-secret",
    ] {
        assert!(env.contains(expected), "missing {expected} in {env}");
    }
    assert!(!stdout(&imported).contains("tg-secret"));
    assert_eq!(
        std::fs::read(state.join("tts/voices/v1.mp3")).unwrap(),
        b"voice-bytes"
    );
    assert!(!state.join("tts/generated/skip.mp3").exists());
    assert!(!state.join("tts/__pycache__/x.pyc").exists());

    let migrations = state.join("migration/openclaw");
    let stamp_dir = std::fs::read_dir(&migrations)
        .unwrap()
        .flatten()
        .find(|entry| entry.path().is_dir())
        .map(|entry| entry.path())
        .unwrap();
    let archive = stamp_dir.join("archive");
    assert_eq!(
        std::fs::read_to_string(archive.join("workspace/IDENTITY.md")).unwrap(),
        "identity doc\n"
    );
    assert!(archive.join("workspace/TOOLS.md").is_file());
    for name in [
        "plugins-config.json",
        "cron-config.json",
        "hooks-config.json",
        "memory-backend-config.json",
        "skills-registry-config.json",
        "ui-identity-config.json",
        "logging-diagnostics-config.json",
        "agents-list.json",
        "bindings.json",
        "model-aliases.json",
        "session-config.json",
        "channels-deep-config.json",
    ] {
        assert!(archive.join(name).is_file(), "missing archive {name}");
    }
    let mut archived_text = String::new();
    for entry in walk_files(&archive) {
        archived_text.push_str(&std::fs::read_to_string(entry).unwrap_or_default());
    }
    for secret in [
        "tg-secret",
        "dc-secret",
        "bb-secret",
        "ns-secret",
        "mt-secret",
    ] {
        assert!(
            !archived_text.contains(secret),
            "archive leaked {secret}: {archived_text}"
        );
    }
    let deep: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(archive.join("channels-deep-config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(deep["irc"]["nick"], "hermes");
    assert_eq!(deep["mattermost"]["teamId"], "T1");
    assert!(deep["discord"].is_null());

    let gated_state = temp.path().join("gated-state");
    let gated = cli(
        &gated_state,
        &home,
        &["migrate", "openclaw", "--source", source_str, "-y"],
    );
    assert!(
        gated.status.success(),
        "{} {}",
        stdout(&gated),
        stderr(&gated)
    );
    let gated_text = stdout(&gated);
    assert!(
        gated_text.contains("API key/token candidate(s) were not imported"),
        "{gated_text}"
    );
    let gated_env = std::fs::read_to_string(gated_state.join(".env")).unwrap();
    for expected in [
        "TELEGRAM_ALLOWED_USERS=111,222,333",
        "SIGNAL_ACCOUNT=+15550002",
        "IRC_CHANNELS=\"#a,#b\"",
        "DISCORD_ALLOWED_USERS=u1,u2",
    ] {
        assert!(
            gated_env.contains(expected),
            "missing {expected} in {gated_env}"
        );
    }
    for forbidden in [
        "TELEGRAM_BOT_TOKEN",
        "DISCORD_BOT_TOKEN",
        "ELEVENLABS_API_KEY",
        "VOICE_TOOLS_OPENAI_KEY",
        "BLUEBUBBLES_PASSWORD",
        "sk-acme-secret",
    ] {
        assert!(
            !gated_env.contains(forbidden),
            "leaked {forbidden} in {gated_env}"
        );
    }
}

fn walk_files(root: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

#[test]
fn openclaw_custom_provider_conflicts_overwrite_and_backup_controls() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    let source = home.join(".openclaw");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(
        source.join("openclaw.json"),
        r#"{"models": {"providers": {"acme": {"baseUrl": "https://old.test/v1", "apiType": "openai"}}}}"#,
    )
    .unwrap();
    let source_str = source.to_str().unwrap();
    let state = temp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("config.yaml"),
        "model:\n  provider: auto\n  default: \"\"\ncustom_providers:\n  - name: acme\n    base_url: https://old.test/v1\n    api_key: \"\"\n    api_mode: chat_completions\n",
    )
    .unwrap();

    let dry = cli(
        &state,
        &home,
        &["migrate", "openclaw", "--source", source_str, "--dry-run"],
    );
    assert!(dry.status.success(), "{} {}", stdout(&dry), stderr(&dry));
    assert!(!state.join("backups").exists());

    let imported = cli(
        &state,
        &home,
        &["migrate", "openclaw", "--source", source_str, "-y"],
    );
    assert!(
        imported.status.success(),
        "{} {}",
        stdout(&imported),
        stderr(&imported)
    );
    let text = stdout(&imported);
    assert!(
        text.contains("custom provider 'acme' already exists; kept"),
        "{text}"
    );
    assert!(text.contains("Pre-migration backup:"), "{text}");
    let config = parse_yaml(&state.join("config.yaml"));
    assert_eq!(
        config["custom_providers"][0]["base_url"],
        "https://old.test/v1"
    );
    let backups: Vec<_> = std::fs::read_dir(state.join("backups"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("pre-migration-") && name.ends_with(".zip"))
        })
        .collect();
    assert_eq!(backups.len(), 1, "{backups:?}");
    assert!(std::fs::metadata(&backups[0]).unwrap().len() > 0);

    std::fs::write(
        source.join("openclaw.json"),
        r#"{"models": {"providers": {"acme": {"baseUrl": "https://new.test/v1", "apiType": "anthropic-messages"}}}}"#,
    )
    .unwrap();
    let overwritten = cli(
        &state,
        &home,
        &[
            "migrate",
            "openclaw",
            "--source",
            source_str,
            "--overwrite",
            "--no-backup",
            "-y",
        ],
    );
    assert!(
        overwritten.status.success(),
        "{} {}",
        stdout(&overwritten),
        stderr(&overwritten)
    );
    assert!(!stdout(&overwritten).contains("Pre-migration backup:"));
    let config = parse_yaml(&state.join("config.yaml"));
    let providers = config["custom_providers"].as_array().unwrap();
    assert_eq!(providers.len(), 1, "{providers:?}");
    assert_eq!(providers[0]["base_url"], "https://new.test/v1");
    assert_eq!(providers[0]["api_mode"], "anthropic_messages");
    let backups_after: Vec<_> = std::fs::read_dir(state.join("backups"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("pre-migration-") && name.ends_with(".zip"))
        })
        .collect();
    assert_eq!(backups_after.len(), 1, "{backups_after:?}");
}

fn create_openbot_db(path: &Path) {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE agents (
                id TEXT PRIMARY KEY,
                name TEXT,
                description TEXT,
                instructions TEXT,
                memories TEXT,
                mcp_servers TEXT
            );
            CREATE TABLE routines (
                id TEXT,
                name TEXT,
                prompt TEXT,
                schedule TEXT,
                timezone TEXT,
                agent_id TEXT
            );
            CREATE TABLE memories (
                agent_id TEXT,
                kind TEXT,
                content TEXT
            );
            CREATE TABLE chats (id TEXT PRIMARY KEY, title TEXT);
            CREATE TABLE messages (id TEXT PRIMARY KEY, chat_id TEXT, body TEXT);
            INSERT INTO agents VALUES (
                'a1', 'Scout', 'Scout persona from db', NULL,
                '[\"db memory one\"]',
                '{\"mcpServers\": {\"demo\": {\"command\": \"npx\", \"env\": {\"API_KEY\": \"secret\", \"MODE\": \"safe\"}}}}'
            );
            INSERT INTO agents VALUES ('a2', 'Runner', 'Runner persona', NULL, NULL, NULL);
            INSERT INTO routines VALUES (
                'r1', 'Daily digest', 'Summarize inbox',
                '{\"cron\": \"0 9 * * *\"}', 'UTC', 'a1'
            );
            INSERT INTO routines VALUES (
                'r2', 'Runner sweep', 'Check the queue',
                '{\"interval_minutes\": 30}', 'America/New_York', 'a2'
            );
            INSERT INTO memories VALUES ('a1', 'memory', 'db memory two');
            INSERT INTO memories VALUES ('a1', 'user_fact', 'likes concise reports');
            INSERT INTO chats VALUES ('c1', 'First chat');
            INSERT INTO messages VALUES ('m1', 'c1', 'hello');
            INSERT INTO messages VALUES ('m2', 'c1', 'world');",
        )
        .unwrap();
}

#[test]
fn openbot_database_imports_agents_memories_and_paused_routines() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    let source = home.join(".config/OpenBot");
    std::fs::create_dir_all(&source).unwrap();
    create_openbot_db(&source.join("openbot.db"));

    let output = cli(
        &state,
        &home,
        &[
            "migrate",
            "openbot",
            "--source",
            source.to_str().unwrap(),
            "-y",
        ],
    );
    assert!(
        output.status.success(),
        "{} {}",
        stdout(&output),
        stderr(&output)
    );
    let text = stdout(&output);
    assert!(text.contains("routine: Daily digest"), "{text}");
    assert!(text.contains("routine: Runner sweep"), "{text}");
    assert!(
        text.contains("stripped secret-like MCP value: demo.env.API_KEY"),
        "{text}"
    );
    assert!(
        text.contains(
            "OpenBot chats and provider accounts stay in OpenBot; 1 chat(s) and 2 message(s)"
        ),
        "{text}"
    );
    let soul = std::fs::read_to_string(state.join("SOUL.md")).unwrap();
    assert!(soul.contains("Scout persona from db"), "{soul}");
    let memory = std::fs::read_to_string(state.join("memories/MEMORY.md")).unwrap();
    assert!(memory.contains("db memory one"), "{memory}");
    assert!(memory.contains("db memory two"), "{memory}");
    assert!(memory.contains("Runner persona"), "{memory}");
    let user = std::fs::read_to_string(state.join("memories/USER.md")).unwrap();
    assert!(user.contains("likes concise reports"), "{user}");
    let config = parse_yaml(&state.join("config.yaml"));
    assert_eq!(config["mcp_servers"]["demo"]["command"], "npx");
    assert_eq!(config["mcp_servers"]["demo"]["env"]["MODE"], "safe");
    assert!(
        config["mcp_servers"]["demo"]["env"]
            .get("API_KEY")
            .is_none()
    );
    let jobs: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("cron/jobs.json")).unwrap())
            .unwrap();
    let jobs = jobs["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    let digest = jobs
        .iter()
        .find(|job| job["name"] == "Daily digest")
        .unwrap();
    assert_eq!(digest["prompt"], "Summarize inbox");
    assert_eq!(digest["schedule"]["expr"], "0 9 * * *");
    assert_eq!(digest["timezone"], "UTC");
    assert_eq!(digest["enabled"], false);
    assert_eq!(digest["state"], "paused");
    assert!(
        digest["paused_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("OpenBot")),
        "{digest}"
    );
    let sweep = jobs
        .iter()
        .find(|job| job["name"] == "Runner sweep")
        .unwrap();
    assert_eq!(sweep["schedule"]["display"], "every 30m");
    assert_eq!(sweep["schedule"]["minutes"], 30);
    assert_eq!(sweep["timezone"], "America/New_York");

    let active_state = temp.path().join("active-state");
    let active = cli(
        &active_state,
        &home,
        &[
            "migrate",
            "openbot",
            "--source",
            source.to_str().unwrap(),
            "--activate-routines",
            "--bot",
            "Scout",
            "-y",
        ],
    );
    assert!(
        active.status.success(),
        "{} {}",
        stdout(&active),
        stderr(&active)
    );
    let jobs: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(active_state.join("cron/jobs.json")).unwrap(),
    )
    .unwrap();
    let jobs = jobs["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(jobs[0]["name"], "Daily digest");
    assert_eq!(jobs[0]["enabled"], true);
    assert_eq!(jobs[0]["state"], "scheduled");
    let active_memory = std::fs::read_to_string(active_state.join("memories/MEMORY.md")).unwrap();
    assert!(!active_memory.contains("Runner persona"), "{active_memory}");
}

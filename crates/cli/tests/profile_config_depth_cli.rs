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
        .env("USERPROFILE", home);
    if cfg!(windows) {
        for var in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(var) {
                command.env(var, value);
            }
        }
    }
    command.output().unwrap()
}

fn cli_env(state: &Path, home: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home);
    for (name, value) in envs {
        command.env(name, value);
    }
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

#[test]
fn profile_create_soul_repair_export_import_round_trip() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    let created = cli(&state, &home, &["profile", "create", "work", "--no-alias"]);
    assert!(created.status.success(), "{}", stdout(&created));
    let work = state.join("profiles/work");
    assert_eq!(
        std::fs::read_to_string(work.join("SOUL.md")).unwrap(),
        hermes_config::profile_config::DEFAULT_SOUL_MD
    );
    let env_text = std::fs::read_to_string(work.join(".env")).unwrap();
    assert!(
        env_text
            .lines()
            .all(|line| line.starts_with('#') || line.is_empty())
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(work.join(".env"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    let soul_set = cli(
        &state,
        &home,
        &[
            "profile",
            "soul",
            "work",
            "--text",
            "Be concise and careful.\n",
        ],
    );
    assert!(soul_set.status.success(), "{}", stdout(&soul_set));
    let soul_get = cli(&state, &home, &["profile", "soul", "work"]);
    assert_eq!(stdout(&soul_get), "Be concise and careful.\n");
    let agents_source = temp.path().join("agents.md");
    std::fs::write(&agents_source, "Follow repository rules.\n").unwrap();
    let agents_set = cli(
        &state,
        &home,
        &[
            "profile",
            "soul",
            "work",
            "--agents",
            "--file",
            agents_source.to_str().unwrap(),
        ],
    );
    assert!(agents_set.status.success(), "{}", stdout(&agents_set));
    assert_eq!(
        std::fs::read_to_string(work.join("AGENTS.md")).unwrap(),
        "Follow repository rules.\n"
    );

    let secret = "sk-or-v1-reallyLongSecretKeyValue12345678";
    std::fs::write(work.join(".env"), format!("OPENROUTER_API_KEY={secret}\n")).unwrap();
    std::fs::create_dir_all(work.join("skills/demo")).unwrap();
    std::fs::write(
        work.join("skills/demo/SKILL.md"),
        format!("---\nname: demo\n---\nkey {secret}\n"),
    )
    .unwrap();
    std::fs::write(work.join("auth.json"), "{\"providers\":{}}\n").unwrap();
    std::fs::write(work.join("profile.yaml"), "description: Work bot\n").unwrap();
    std::fs::write(work.join("desktop.json"), "{\"theme\":\"slate\"}\n").unwrap();

    let archive = temp.path().join("work.tar.gz");
    let exported = cli(
        &state,
        &home,
        &["profile", "export", "work", "-o", archive.to_str().unwrap()],
    );
    assert!(exported.status.success(), "{}", stdout(&exported));
    assert!(
        stdout(&exported).contains("Exported 'work'"),
        "{}",
        stdout(&exported)
    );
    assert!(archive.is_file());

    let imported = cli(
        &state,
        &home,
        &[
            "profile",
            "import",
            archive.to_str().unwrap(),
            "--name",
            "copy",
        ],
    );
    assert!(imported.status.success(), "{}", stdout(&imported));
    assert!(
        stdout(&imported).contains("Imported profile 'copy'"),
        "{}",
        stdout(&imported)
    );
    let copy = state.join("profiles/copy");
    assert_eq!(
        std::fs::read_to_string(copy.join("SOUL.md")).unwrap(),
        "Be concise and careful.\n"
    );
    assert_eq!(
        std::fs::read_to_string(copy.join("AGENTS.md")).unwrap(),
        "Follow repository rules.\n"
    );
    assert!(copy.join("desktop.json").is_file());
    assert!(copy.join("profile.yaml").is_file());
    assert!(!copy.join("auth.json").exists());
    let copied_env = std::fs::read_to_string(copy.join(".env")).unwrap();
    assert!(!copied_env.contains(secret), "{copied_env}");
    let copied_skill = std::fs::read_to_string(copy.join("skills/demo/SKILL.md")).unwrap();
    assert!(!copied_skill.contains(secret), "{copied_skill}");
    assert!(copied_skill.contains("redacted"), "{copied_skill}");

    let duplicate = cli(
        &state,
        &home,
        &[
            "profile",
            "import",
            archive.to_str().unwrap(),
            "--name",
            "copy",
        ],
    );
    assert!(!duplicate.status.success());
    assert!(
        stdout(&duplicate).contains("already exists"),
        "{}",
        stdout(&duplicate)
    );

    // Legacy marker-only profile + stale staging tree are listed and repaired.
    let legacy = state.join("profiles/legacy");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("SOUL.md"), "legacy persona\n").unwrap();
    let stale = state.join("profiles/.legacy.staging-999");
    std::fs::create_dir_all(&stale).unwrap();
    let listed = stdout(&cli(&state, &home, &["profile", "list"]));
    assert!(listed.contains("legacy"), "{listed}");
    let repaired = cli(&state, &home, &["profile", "repair"]);
    assert!(repaired.status.success(), "{}", stdout(&repaired));
    assert!(
        stdout(&repaired).contains("Repaired 'legacy'"),
        "{}",
        stdout(&repaired)
    );
    assert!(legacy.join("config.yaml").is_file());
    assert!(legacy.join(".env").is_file());
    assert!(!stale.exists());
    assert_eq!(
        std::fs::read_to_string(legacy.join("SOUL.md")).unwrap(),
        "legacy persona\n"
    );
}

#[test]
fn default_profile_export_uses_the_managed_path() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("config.yaml"), "model:\n  default: m\n").unwrap();
    std::fs::write(state.join("SOUL.md"), "Root persona\n").unwrap();
    std::fs::write(state.join(".env"), "OPENROUTER_API_KEY=secret\n").unwrap();
    let export = cli(&state, &home, &["profile", "export", "default"]);
    assert!(export.status.success(), "{}", stderr(&export));
    let exported = stdout(&export);
    assert!(exported.contains("Exported 'default'"), "{exported}");
    let exports = std::fs::read_dir(state.join("profile-exports")).unwrap();
    let files: Vec<_> = exports
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(
        files[0].starts_with("default-") && files[0].ends_with(".tar.gz"),
        "{files:?}"
    );
}

#[test]
fn skin_fork_keeps_builtin_palette_and_symlinked_skin_stays_linked() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(state.join("config.yaml"), "model:\n  default: m\n").unwrap();

    let fork = cli(
        &state,
        &home,
        &["skin", "set", "ui_tool", "#00FFFF", "--skin", "default"],
    );
    assert!(fork.status.success(), "{}", stderr(&fork));
    let fork_text = std::fs::read_to_string(state.join("skins/default-custom.yaml")).unwrap();
    let fork_data = hermes_config::document::parse_document(&fork_text).unwrap();
    assert_eq!(fork_data["colors"]["ui_tool"], "#00FFFF");
    assert!(
        fork_data["colors"]["banner_title"].is_string(),
        "{fork_text}"
    );
    assert!(
        fork_data["colors"].get("background").is_none(),
        "{fork_text}"
    );
    let config = std::fs::read_to_string(state.join("config.yaml")).unwrap();
    assert!(config.contains("default-custom"), "{config}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        std::fs::create_dir_all(state.join("skins")).unwrap();
        std::fs::create_dir_all(state.join("dotfiles")).unwrap();
        let real = state.join("dotfiles/oasis.yaml");
        std::fs::write(
            &real,
            "name: oasis\ncolors:\n  background: \"#08201f\"\n  banner_title: \"#f2dfb3\"\n",
        )
        .unwrap();
        let link = state.join("skins/oasis.yaml");
        symlink(&real, &link).unwrap();
        assert!(
            cli(&state, &home, &["skin", "use", "oasis"])
                .status
                .success()
        );
        let edit = cli(&state, &home, &["skin", "set", "ui_tool", "#00FFFF"]);
        assert!(edit.status.success(), "{}", stderr(&edit));
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let data =
            hermes_config::document::parse_document(&std::fs::read_to_string(&real).unwrap())
                .unwrap();
        assert_eq!(data["colors"]["ui_tool"], "#00FFFF");
        assert_eq!(data["colors"]["background"], "#08201f");
        assert_eq!(data["colors"]["banner_title"], "#f2dfb3");
    }
}

#[test]
fn migrate_scrubs_rendered_personality_and_strips_managed_pins() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    let managed = temp.path().join("managed");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&managed).unwrap();
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "_config_version: 33\ndisplay:\n  personality: concise\nagent:\n  system_prompt: You are a concise assistant. Keep responses brief and to the point.\nmodel:\n  default: user/model\n  provider: openrouter\n",
    )
    .unwrap();
    std::fs::write(
        managed.join("config.yaml"),
        "model:\n  default: managed/model\n",
    )
    .unwrap();
    let managed_str = managed.to_str().unwrap();
    let envs = [("HERMES_MANAGED_DIR", managed_str)];
    let output = cli_env(
        &state,
        &home,
        &["--profile", "coder", "config", "migrate"],
        &envs,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("Personality reset to none"), "{out}");
    assert!(
        out.contains("Removed personality text from agent.system_prompt"),
        "{out}"
    );
    assert!(
        stderr(&output).contains("managed setting(s) were not saved"),
        "{}",
        stderr(&output)
    );
    let text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(!text.contains("default: user/model"), "{text}");
    assert!(!text.contains("default: managed/model"), "{text}");
    let config = hermes_config::document::parse_document(&text).unwrap();
    assert_eq!(config["display"]["personality"], "");
    assert_eq!(config["agent"]["system_prompt"], "");
    assert_eq!(config["model"]["provider"], "openrouter");
    assert!(config["model"].get("default").is_none(), "{text}");
    assert_eq!(config["_config_version"], 56);
}

#[test]
fn doctor_reports_structural_config_problems() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("config.yaml"),
        "model:\n  provider: custom\ncustom_providers:\n  name: box\n  base_url: https://example.invalid/v1\n",
    )
    .unwrap();
    let output = cli(&state, &home, &["doctor"]);
    let text = stdout(&output);
    assert!(text.contains("Config Structure"), "{text}");
    assert!(text.contains("custom_providers is a dict"), "{text}");
}

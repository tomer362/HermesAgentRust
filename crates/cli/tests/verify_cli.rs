use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .args(arguments)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn detect_only_and_save_manifest_for_go_and_rust_projects() {
    let temporary = TempDir::new().unwrap();
    let project = temporary.path().join("go-app");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("go.mod"), "module x\n").unwrap();
    let detected = cli(&[
        "verify",
        project.to_str().unwrap(),
        "--detect-only",
        "--json",
    ]);
    assert!(detected.status.success(), "{}", stderr(&detected));
    let payload: serde_json::Value = serde_json::from_str(stdout(&detected).trim()).unwrap();
    assert_eq!(payload["source"], "detected");
    assert_eq!(payload["recipe"]["kind"], "go");
    assert_eq!(
        payload["recipe"]["build"],
        serde_json::json!(["go build ./..."])
    );

    let saved = cli(&[
        "verify",
        project.to_str().unwrap(),
        "--detect-only",
        "--save",
        "--json",
    ]);
    assert!(saved.status.success(), "{}", stderr(&saved));
    let manifest_path = project.join(".hermes/environment.json");
    assert!(manifest_path.is_file());
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    assert_eq!(manifest["version"], 1);
    assert_eq!(manifest["recipe"]["kind"], "go");
    assert!(manifest["updatedAt"].is_string());

    // A saved manifest wins over fresh detection.
    let rust_project = temporary.path().join("rust-app");
    std::fs::create_dir_all(rust_project.join("src")).unwrap();
    std::fs::write(rust_project.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    std::fs::write(rust_project.join("src/main.rs"), "fn main() {}\n").unwrap();
    let detected = cli(&[
        "verify",
        rust_project.to_str().unwrap(),
        "--detect-only",
        "--json",
    ]);
    assert!(detected.status.success(), "{}", stderr(&detected));
    let payload: serde_json::Value = serde_json::from_str(stdout(&detected).trim()).unwrap();
    assert_eq!(payload["recipe"]["kind"], "rust");
    assert_eq!(payload["recipe"]["start"], "cargo run");
}

#[test]
fn no_recipe_and_bad_path_return_upstream_exit_codes() {
    let temporary = TempDir::new().unwrap();
    let empty = temporary.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let missing = cli(&["verify", empty.to_str().unwrap(), "--detect-only"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stderr(&missing).contains("No recognizable project found"),
        "{}",
        stderr(&missing)
    );

    let json = cli(&["verify", empty.to_str().unwrap(), "--detect-only", "--json"]);
    assert_eq!(json.status.code(), Some(1));
    let payload: serde_json::Value = serde_json::from_str(stdout(&json).trim()).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(false));
    assert_eq!(payload["error"], "no-recipe");

    let bad = cli(&["verify", temporary.path().join("nope").to_str().unwrap()]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(
        stderr(&bad).contains("error: not a directory"),
        "{}",
        stderr(&bad)
    );
}

#[test]
fn manifest_phases_run_and_report_json_and_failures() {
    let temporary = TempDir::new().unwrap();
    let project = temporary.path().join("project");
    std::fs::create_dir_all(project.join(".hermes")).unwrap();
    let ok_command = "echo ok";
    let fail_command = if cfg!(windows) { "exit /b 1" } else { "exit 1" };
    std::fs::write(
        project.join(".hermes/environment.json"),
        serde_json::json!({
            "recipe": {
                "name": "Fake",
                "kind": "custom",
                "test": [ok_command],
            }
        })
        .to_string(),
    )
    .unwrap();
    let passed = cli(&[
        "verify",
        project.to_str().unwrap(),
        "--json",
        "--skip-start",
    ]);
    assert!(passed.status.success(), "{}", stderr(&passed));
    let payload: serde_json::Value = serde_json::from_str(stdout(&passed).trim()).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(true));
    assert_eq!(payload["source"], "manifest");
    assert_eq!(payload["phases"][0]["command"], ok_command);
    assert_eq!(payload["phases"][0]["phase"], "test");

    let human = cli(&["verify", project.to_str().unwrap(), "--skip-start"]);
    assert!(human.status.success(), "{}", stderr(&human));
    let text = stdout(&human);
    assert!(text.contains("Recipe: Fake (custom)"), "{text}");
    assert!(text.contains("PASS"), "{text}");
    assert!(text.contains("Result: OK"), "{text}");

    std::fs::write(
        project.join(".hermes/environment.json"),
        serde_json::json!({
            "recipe": {
                "name": "Failing",
                "test": [fail_command],
            }
        })
        .to_string(),
    )
    .unwrap();
    let failed = cli(&[
        "verify",
        project.to_str().unwrap(),
        "--json",
        "--skip-start",
    ]);
    assert_eq!(failed.status.code(), Some(1));
    let payload: serde_json::Value = serde_json::from_str(stdout(&failed).trim()).unwrap();
    assert_eq!(payload["ok"], serde_json::json!(false));
    assert_eq!(payload["phases"][0]["ok"], serde_json::json!(false));
}

#[test]
fn phase_selection_and_phase_timeout_are_bounded() {
    let temporary = TempDir::new().unwrap();
    let project = temporary.path().join("project");
    std::fs::create_dir_all(project.join(".hermes")).unwrap();
    let sleep_command = if cfg!(windows) {
        "ping -n 10 127.0.0.1 > nul"
    } else {
        "sleep 10"
    };
    std::fs::write(
        project.join(".hermes/environment.json"),
        serde_json::json!({
            "recipe": {
                "name": "Slow",
                "bootstrap": ["echo bootstrap"],
                "test": [sleep_command],
            }
        })
        .to_string(),
    )
    .unwrap();
    let bootstrap_only = cli(&[
        "verify",
        project.to_str().unwrap(),
        "--json",
        "--phase",
        "bootstrap",
        "--skip-start",
    ]);
    assert!(
        bootstrap_only.status.success(),
        "{}",
        stderr(&bootstrap_only)
    );
    let payload: serde_json::Value = serde_json::from_str(stdout(&bootstrap_only).trim()).unwrap();
    assert_eq!(payload["phases"].as_array().unwrap().len(), 1);
    assert_eq!(payload["phases"][0]["phase"], "bootstrap");

    let started = std::time::Instant::now();
    let timed_out = cli(&[
        "verify",
        project.to_str().unwrap(),
        "--json",
        "--phase",
        "test",
        "--skip-start",
        "--timeout",
        "0.2",
    ]);
    assert_eq!(timed_out.status.code(), Some(1));
    assert!(
        started.elapsed().as_secs() < 6,
        "timeout did not bound the phase"
    );
    let payload: serde_json::Value = serde_json::from_str(stdout(&timed_out).trim()).unwrap();
    assert_eq!(payload["phases"][0]["timedOut"], serde_json::json!(true));
    assert_eq!(payload["phases"][0]["ok"], serde_json::json!(false));
}

#[test]
fn missing_directory_path_fails_without_panicking() {
    let temporary = TempDir::new().unwrap();
    let missing = temporary.path().join("absent");
    let output = cli(&["verify", missing.to_str().unwrap(), "--detect-only"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(!stderr(&output).is_empty());
}

#[test]
fn verify_records_workspace_evidence_when_ledger_enabled() {
    let temporary = TempDir::new().unwrap();
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.yaml"), "agent:\n  verify_on_stop: true\n").unwrap();
    let project = temporary.path().join("project");
    std::fs::create_dir_all(project.join(".hermes")).unwrap();
    std::fs::write(
        project.join("pyproject.toml"),
        "[tool.pytest.ini_options]\n",
    )
    .unwrap();
    let ok_command = "echo ok";
    std::fs::write(
        project.join(".hermes/environment.json"),
        serde_json::json!({
            "recipe": {"name": "Fake", "kind": "custom", "test": [ok_command]}
        })
        .to_string(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_HOME", &home)
        .args([
            "verify",
            project.to_str().unwrap(),
            "--json",
            "--skip-start",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let db = home.join("verification_evidence.db");
    assert!(db.is_file(), "verification ledger database was not created");
    let status =
        hermes_sqlite::verification_evidence::verification_status(&home, "default", &project);
    assert_eq!(status.status, "passed", "{status:?}");
    // --skip-start/--phase subsets are recorded as targeted, not as a full workspace pass.
    assert_eq!(
        status.evidence.as_ref().unwrap()["scope"],
        "targeted",
        "{status:?}"
    );

    // A full run (no --skip-start and no --phase subset) records full-scope evidence.
    let full_output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_HOME", &home)
        .args(["verify", project.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(full_output.status.success(), "{}", stderr(&full_output));
    let status =
        hermes_sqlite::verification_evidence::verification_status(&home, "default", &project);
    assert_eq!(status.status, "passed", "{status:?}");
    assert_eq!(
        status.evidence.as_ref().unwrap()["scope"],
        "full",
        "{status:?}"
    );

    // Failed runs append failed evidence without changing the CLI exit code contract.
    let fail_command = if cfg!(windows) { "exit /b 1" } else { "exit 1" };
    std::fs::write(
        project.join(".hermes/environment.json"),
        serde_json::json!({
            "recipe": {"name": "Failing", "kind": "custom", "test": [fail_command]}
        })
        .to_string(),
    )
    .unwrap();
    let failed_output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_HOME", &home)
        .args([
            "verify",
            project.to_str().unwrap(),
            "--json",
            "--skip-start",
        ])
        .output()
        .unwrap();
    assert_eq!(failed_output.status.code(), Some(1));
    let status =
        hermes_sqlite::verification_evidence::verification_status(&home, "default", &project);
    assert_eq!(status.status, "failed", "{status:?}");
    assert_eq!(
        status.evidence.as_ref().unwrap()["scope"],
        "targeted",
        "{status:?}"
    );
}

#[test]
fn detected_recipe_merges_project_facts_verify_commands_in_cli_output() {
    let temporary = TempDir::new().unwrap();
    let project = temporary.path().join("facts");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("package.json"),
        r#"{"scripts":{"test":"echo js-test"}}"#,
    )
    .unwrap();
    std::fs::write(project.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(project.join("Makefile"), "check:\n\techo make-check\n").unwrap();
    let output = cli(&[
        "verify",
        project.to_str().unwrap(),
        "--detect-only",
        "--json",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    let tests = payload["recipe"]["test"].as_array().unwrap();
    let tests: Vec<&str> = tests.iter().filter_map(serde_json::Value::as_str).collect();
    assert!(tests.contains(&"npm run test"), "{tests:?}");
    assert!(tests.contains(&"pytest"), "{tests:?}");
    assert!(tests.contains(&"make check"), "{tests:?}");

    // A saved manifest is the source of truth: no project-facts merge is applied.
    let saved = cli(&[
        "verify",
        project.to_str().unwrap(),
        "--detect-only",
        "--save",
        "--json",
    ]);
    assert!(saved.status.success(), "{}", stderr(&saved));
    std::fs::write(
        project.join(".hermes/environment.json"),
        serde_json::json!({
            "recipe": {"name": "Manual", "kind": "custom", "test": ["echo manual"]}
        })
        .to_string(),
    )
    .unwrap();
    let manifest = cli(&[
        "verify",
        project.to_str().unwrap(),
        "--detect-only",
        "--json",
    ]);
    assert!(manifest.status.success(), "{}", stderr(&manifest));
    let payload: serde_json::Value = serde_json::from_str(stdout(&manifest).trim()).unwrap();
    assert_eq!(payload["source"], "manifest");
    assert_eq!(
        payload["recipe"]["test"],
        serde_json::json!(["echo manual"])
    );
}

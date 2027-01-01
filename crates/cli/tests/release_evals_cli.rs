use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn cli(state: &Path, home: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .args(arguments)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("HERMES_MANAGED")
        .env_remove("HERMES_MANAGED_DIR")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn setup() -> (TempDir, PathBuf, PathBuf) {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let home = temporary.path().join("home");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&home).unwrap();
    (temporary, state, home)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[test]
fn trajectory_compress_cli_compresses_with_fixture_and_reports_metrics() {
    let (temporary, state, home) = setup();
    let root = temporary.path().join("work");
    fs::create_dir_all(&root).unwrap();
    let config = root.join("compression.yaml");
    fs::write(
        &config,
        "compression:\n  target_max_tokens: 120\n  summary_target_tokens: 10\nprotected_turns:\n  last_n_turns: 2\noutput:\n  add_summary_notice: true\n  output_suffix: _short\n",
    )
    .unwrap();
    let mut turns = vec![
        json!({"from": "system", "value": "system prompt"}),
        json!({"from": "human", "value": "h".repeat(120)}),
        json!({"from": "gpt", "value": "g".repeat(400)}),
        json!({"from": "tool", "value": "t".repeat(400)}),
    ];
    for index in 0..6 {
        turns.push(json!({"from": "gpt", "value": format!("turn {index} {}", "x".repeat(300))}));
        turns.push(json!({"from": "tool", "value": format!("tool {index} {}", "y".repeat(300))}));
    }
    turns.push(json!({"from": "gpt", "value": "final answer"}));
    turns.push(json!({"from": "human", "value": "thanks"}));
    let input = root.join("trajectories.jsonl");
    fs::write(&input, json!({"conversations": turns}).to_string() + "\n").unwrap();
    let summary_fixture = root.join("summary.txt");
    fs::write(&summary_fixture, "fixture summary text").unwrap();
    let output = root.join("out.jsonl");
    let result = cli(
        &state,
        &home,
        &[
            "eval",
            "trajectory-compress",
            "--input",
            input.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--summary-fixture",
            summary_fixture.to_str().unwrap(),
        ],
    );
    assert!(result.status.success(), "{}", stderr(&result));
    let text = stdout(&result);
    assert!(text.contains("Trajectory Compressor"), "{text}");
    assert!(text.contains("Compression complete"), "{text}");
    assert!(output.is_file());
    let rows: Vec<Value> = fs::read_to_string(&output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 1);
    let conversations = rows[0]["conversations"].as_array().unwrap();
    assert!(conversations.iter().any(|turn| {
        turn["value"]
            .as_str()
            .is_some_and(|value| value == "[CONTEXT SUMMARY]: fixture summary text")
    }));
    assert!(
        conversations[0]["value"]
            .as_str()
            .unwrap()
            .contains("Some of your previous tool responses may be summarized")
    );
    let metrics: Value =
        serde_json::from_str(&fs::read_to_string(root.join("out_metrics.json")).unwrap()).unwrap();
    assert_eq!(metrics["summary"]["trajectories_compressed"], 1);
    assert_eq!(metrics["summarization"]["total_api_calls"], 1);

    // Dry run writes nothing and does not require a summary fixture.
    let dry_output = root.join("dry.jsonl");
    let dry = cli(
        &state,
        &home,
        &[
            "eval",
            "trajectory-compress",
            "--input",
            input.to_str().unwrap(),
            "--output",
            dry_output.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--dry-run",
        ],
    );
    assert!(dry.status.success(), "{}", stderr(&dry));
    assert!(stdout(&dry).contains("DRY RUN MODE"));
    assert!(!dry_output.exists());

    // Non-dry run without a fixture fails closed instead of silently falling back.
    let failed = cli(
        &state,
        &home,
        &[
            "eval",
            "trajectory-compress",
            "--input",
            input.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
        ],
    );
    assert!(!failed.status.success());
    assert!(
        stderr(&failed).contains("summary-fixture") || stdout(&failed).contains("summary-fixture"),
        "{} {}",
        stdout(&failed),
        stderr(&failed)
    );
}

#[test]
fn batch_run_cli_replays_fixture_redacts_resumes_and_writes_stats() {
    let (temporary, state, home) = setup();
    let root = temporary.path().join("batch");
    fs::create_dir_all(&root).unwrap();
    let dataset = root.join("dataset.jsonl");
    let secret = "sk-proj-evalbatch-secret-1234567890";
    fs::write(
        &dataset,
        [
            json!({"prompt": format!("use api_key={secret}")}).to_string(),
            json!({"prompt": "discard me"}).to_string(),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    let fixture = root.join("results.json");
    fs::write(
        &fixture,
        json!({
            "0": {
                "success": true,
                "trajectory": [
                    {"from": "human", "value": format!("use api_key={secret}")},
                    {"from": "gpt", "value": format!("<REASONING_SCRATCHPAD> plan Authorization: Bearer {secret}")}
                ],
                "tool_stats": {"terminal": {"count": 1, "success": 1, "failure": 0}},
                "reasoning_stats": {"total_assistant_turns": 1, "turns_with_reasoning": 1, "turns_without_reasoning": 0, "has_any_reasoning": true},
                "completed": true,
                "partial": false,
                "api_calls": 1,
                "toolsets_used": ["terminal"],
                "metadata": {"batch_num": 0, "timestamp": "2026-01-01T00:00:00", "model": "fixture"}
            },
            "1": {
                "success": true,
                "trajectory": [{"from": "human", "value": "discard me"}, {"from": "gpt", "value": "plain"}],
                "tool_stats": {},
                "reasoning_stats": {"total_assistant_turns": 1, "turns_with_reasoning": 0, "turns_without_reasoning": 1, "has_any_reasoning": false},
                "completed": true,
                "partial": false,
                "api_calls": 1,
                "toolsets_used": [],
                "metadata": {}
            }
        })
        .to_string(),
    )
    .unwrap();
    let output_dir = root.join("out");
    let result = cli(
        &state,
        &home,
        &[
            "eval",
            "batch-run",
            "--dataset-file",
            dataset.to_str().unwrap(),
            "--batch-size",
            "1",
            "--run-name",
            "cli-test",
            "--model",
            "fixture",
            "--output-dir",
            output_dir.to_str().unwrap(),
            "--results-fixture",
            fixture.to_str().unwrap(),
            "--seed",
            "42",
        ],
    );
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(stdout(&result).contains("BATCH PROCESSING COMPLETE"));
    let raw_trajectory = fs::read_to_string(output_dir.join("trajectories.jsonl")).unwrap();
    assert!(!raw_trajectory.contains(secret), "{raw_trajectory}");
    let merged: Vec<Value> = raw_trajectory
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0]["prompt_index"], 0);
    assert_eq!(merged[0]["conversations"][0]["from"], "human");
    let batch0 = fs::read_to_string(output_dir.join("batch_0.jsonl")).unwrap();
    assert!(!batch0.contains(secret));
    let batch1: Value = serde_json::from_str(
        fs::read_to_string(output_dir.join("batch_1.jsonl"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(batch1["discarded"], "no_reasoning");
    let stats: Value =
        serde_json::from_str(&fs::read_to_string(output_dir.join("statistics.json")).unwrap())
            .unwrap();
    assert_eq!(stats["run_name"], "cli-test");
    assert_eq!(stats["discarded_no_reasoning"], 1);
    assert_eq!(stats["tool_statistics"]["terminal"]["success_rate"], 100.0);
    let checkpoint: Value =
        serde_json::from_str(&fs::read_to_string(output_dir.join("checkpoint.json")).unwrap())
            .unwrap();
    assert_eq!(checkpoint["completed_prompts"], json!([0, 1]));

    // All prompts already completed: resume runs zero batches and exits successfully.
    let resumed = cli(
        &state,
        &home,
        &[
            "eval",
            "batch-run",
            "--dataset-file",
            dataset.to_str().unwrap(),
            "--batch-size",
            "1",
            "--run-name",
            "cli-test",
            "--output-dir",
            output_dir.to_str().unwrap(),
            "--results-fixture",
            fixture.to_str().unwrap(),
            "--resume",
        ],
    );
    assert!(resumed.status.success(), "{}", stderr(&resumed));
    assert!(stdout(&resumed).contains("All prompts have already been processed!"));

    let bad = cli(
        &state,
        &home,
        &[
            "eval",
            "batch-run",
            "--dataset-file",
            dataset.to_str().unwrap(),
            "--batch-size",
            "0",
            "--run-name",
            "x",
            "--results-fixture",
            fixture.to_str().unwrap(),
        ],
    );
    assert_eq!(bad.status.code(), Some(1));
    assert!(stdout(&bad).contains("--batch_size must be a positive integer"));
}

#[test]
fn eval_grading_reports_and_gateway_receipt_cli() {
    let (temporary, state, home) = setup();
    let root = temporary.path().join("eval");
    fs::create_dir_all(&root).unwrap();
    let grade = cli(
        &state,
        &home,
        &[
            "eval",
            "grade",
            "--suite",
            "readtool",
            "--task",
            "lockfile_version",
            "--answer",
            "version 1.3.0 in package.json",
            "--json",
        ],
    );
    assert!(grade.status.success(), "{}", stderr(&grade));
    let graded: Value = serde_json::from_str(stdout(&grade).trim()).unwrap();
    assert_eq!(graded["score"], 1.0);
    let grade = cli(
        &state,
        &home,
        &[
            "eval",
            "grade",
            "--suite",
            "session-search",
            "--task",
            "t1_discover",
            "--answer",
            "We use pglogical",
        ],
    );
    assert!(grade.status.success(), "{}", stderr(&grade));
    assert_eq!(stdout(&grade).trim(), "true");
    let unknown = cli(
        &state,
        &home,
        &[
            "eval", "grade", "--suite", "readtool", "--task", "missing", "--answer", "x",
        ],
    );
    assert!(!unknown.status.success());

    // session_search report
    let results = root.join("results.jsonl");
    fs::write(
        &results,
        [
            json!({"task": "t1_discover", "arm": "base", "ok": 1, "n_tool_calls": 2, "total_tokens": 1000, "bad_calls": 0}).to_string(),
            json!({"task": "t1_discover", "arm": "cand", "ok": 1, "n_tool_calls": 1, "total_tokens": 500, "bad_calls": 0}).to_string(),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    let report = cli(
        &state,
        &home,
        &["eval", "session-search-report", results.to_str().unwrap()],
    );
    assert!(report.status.success(), "{}", stderr(&report));
    let report_text = stdout(&report);
    assert!(report_text.contains("TOTAL base: 1/1 ok"));
    assert!(report_text.contains("TOTAL cand: 1/1 ok"));

    // compaction scorecard
    let compact_dir = root.join("compact");
    fs::create_dir_all(&compact_dir).unwrap();
    fs::write(
        compact_dir.join("scorecard.json"),
        json!([{"policy": "lean", "recall_pct": 80.0, "before_tokens": 1200, "after_tokens": 300, "compress_seconds": 0.5}]).to_string(),
    )
    .unwrap();
    let compact = cli(
        &state,
        &home,
        &["eval", "compaction-report", compact_dir.to_str().unwrap()],
    );
    assert!(compact.status.success(), "{}", stderr(&compact));
    assert!(stdout(&compact).contains("lean"));
    assert!(compact_dir.join("scorecard.md").is_file());

    // shared gateway receipt
    fs::write(root.join("evidence.log"), "ok").unwrap();
    let manifest = root.join("cases.json");
    fs::write(
        &manifest,
        json!({"schema": 1, "cases": [{"name": "case-a"}]}).to_string(),
    )
    .unwrap();
    let receipt = root.join("receipt.json");
    fs::write(
        &receipt,
        json!({
            "schema": 1,
            "source_sha": "abc123",
            "native_os": "macos",
            "fixture_home_isolated": true,
            "production_dispatch": true,
            "model_boundary": "loopback",
            "remaining_owned_processes": [],
            "cases": [{"name": "case-a", "status": "passed", "assertions": 2, "evidence_paths": ["evidence.log"]}]
        })
        .to_string(),
    )
    .unwrap();
    let verified = cli(
        &state,
        &home,
        &[
            "eval",
            "verify-gateway-receipt",
            receipt.to_str().unwrap(),
            "--manifest",
            manifest.to_str().unwrap(),
            "--expected-sha",
            "abc123",
            "--expected-os",
            "macos",
        ],
    );
    assert!(verified.status.success(), "{}", stderr(&verified));
    assert!(stdout(&verified).contains("PASS: shared gateway receipt coverage"));
    let stale = cli(
        &state,
        &home,
        &[
            "eval",
            "verify-gateway-receipt",
            receipt.to_str().unwrap(),
            "--manifest",
            manifest.to_str().unwrap(),
            "--expected-sha",
            "other",
            "--expected-os",
            "macos",
        ],
    );
    assert_eq!(stale.status.code(), Some(1));
    assert!(stderr(&stale).contains("FAIL: stale source SHA"));
}

#[test]
fn release_candidate_docs_installer_and_checksum_cli() {
    let (temporary, state, home) = setup();
    let root = temporary.path().join("release");
    fs::create_dir_all(&root).unwrap();
    let tag = "v0.19.0";
    let commit = "abcdef1234567890abcdef1234567890abcdef12";
    let epoch = 1_700_000_000u64;
    let version = "2023.7630.800.0";
    let payload = b"artifact-bytes";
    fs::write(root.join("Hermes.zip"), payload).unwrap();
    let zip_sha = sha256_hex(payload);
    let msix = b"msix-bytes";
    fs::write(root.join("Hermes.msixbundle"), msix).unwrap();
    let msix_sha = sha256_hex(msix);
    let dmg = b"dmg-bytes";
    fs::write(root.join("HermesBundled-0.19.0-mac-arm64.dmg"), dmg).unwrap();
    let dmg_sha = sha256_hex(dmg);
    let bundle = b"bundle-bytes";
    fs::write(root.join("HermesBundled-0.19.0-win-x64.msixbundle"), bundle).unwrap();
    let bundle_sha = sha256_hex(bundle);
    let package =
        |platform: &str, arch: &str, filename: &str, pkg_version: &str, extra: Value, sha: &str| {
            let mut object = json!({
                "platform": platform,
                "arch": arch,
                "tag": tag,
                "commit": commit,
                "identity": "Hermes",
                "version": pkg_version,
                "artifact": {
                    "url": format!("https://example.com/releases/tag/{tag}/{filename}"),
                    "sha256": sha
                }
            });
            if let Some(extra) = extra.as_object() {
                for (key, value) in extra {
                    object
                        .as_object_mut()
                        .unwrap()
                        .insert(key.clone(), value.clone());
                }
            }
            object
        };
    let manifest = json!({
        "schema": 2,
        "tag": tag,
        "commit": commit,
        "archive": tag,
        "releaseEpoch": epoch,
        "packages": [
            package("macos", "arm64", "Hermes.zip", "0.19.0", json!({"teamId": "ABCDE12345"}), &zip_sha),
            package("windows", "x64", "Hermes.msixbundle", version, json!({"executableVersion": version, "publisher": "CN=Hermes", "applicationId": "HermesApp"}), &msix_sha),
            package("windows", "arm64", "Hermes.msixbundle", version, json!({"executableVersion": version, "publisher": "CN=Hermes", "applicationId": "HermesApp"}), &msix_sha)
        ],
        "files": [
            {"path": "Hermes.zip", "url": format!("https://example.com/releases/tag/{tag}/Hermes.zip"), "size": payload.len(), "sha256": zip_sha},
            {"path": "Hermes.msixbundle", "url": format!("https://example.com/releases/tag/{tag}/Hermes.msixbundle"), "size": msix.len(), "sha256": msix_sha},
            {"path": "HermesBundled-0.19.0-mac-arm64.dmg", "url": format!("https://example.com/releases/tag/{tag}/HermesBundled-0.19.0-mac-arm64.dmg"), "size": dmg.len(), "sha256": dmg_sha},
            {"path": "HermesBundled-0.19.0-win-x64.msixbundle", "url": format!("https://example.com/releases/tag/{tag}/HermesBundled-0.19.0-win-x64.msixbundle"), "size": bundle.len(), "sha256": bundle_sha}
        ],
        "smoke_results": {
            "smoke-darwin-arm64": {"result": "success"},
            "smoke-win32-arm64": {"result": "success"},
            "smoke-win32-x64": {"result": "success"}
        }
    });
    let manifest_path = root.join("release-candidates.json");
    fs::write(&manifest_path, manifest.to_string()).unwrap();
    let validated = cli(
        &state,
        &home,
        &[
            "release",
            "validate-candidate",
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--tag",
            tag,
            "--commit",
            commit,
            "--public-base",
            "https://example.com",
            "--archive",
            tag,
            "--release-epoch",
            &epoch.to_string(),
            "--json",
        ],
    );
    assert!(validated.status.success(), "{}", stderr(&validated));
    let validated_json: Value = serde_json::from_str(stdout(&validated).trim()).unwrap();
    assert_eq!(validated_json["ok"], true);
    assert_eq!(validated_json["targets"].as_array().unwrap().len(), 3);

    // Invalid smoke result fails closed with JSON error and exit 1.
    let mut bad_manifest = manifest.clone();
    bad_manifest["smoke_results"]["smoke-win32-x64"] = json!({"result": "skipped"});
    let bad_path = root.join("bad-candidates.json");
    fs::write(&bad_path, bad_manifest.to_string()).unwrap();
    let rejected = cli(
        &state,
        &home,
        &[
            "release",
            "validate-candidate",
            "--manifest",
            bad_path.to_str().unwrap(),
            "--tag",
            tag,
            "--commit",
            commit,
            "--public-base",
            "https://example.com",
            "--archive",
            tag,
            "--release-epoch",
            &epoch.to_string(),
            "--json",
        ],
    );
    assert_eq!(rejected.status.code(), Some(1));
    assert_eq!(
        serde_json::from_str::<Value>(stdout(&rejected).trim()).unwrap()["ok"],
        false
    );

    // Checksums round-trip and tamper rejection.
    let checksums = root.join("SHA256SUMS");
    let write = cli(
        &state,
        &home,
        &[
            "release",
            "write-checksums",
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--root",
            root.to_str().unwrap(),
            "--output",
            checksums.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(write.status.success(), "{}", stderr(&write));
    let verify = cli(
        &state,
        &home,
        &[
            "release",
            "verify-checksums",
            "--root",
            root.to_str().unwrap(),
            "--checksums",
            checksums.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(verify.status.success(), "{}", stderr(&verify));
    assert!(stdout(&verify).contains("\"files\":4"));
    fs::write(root.join("Hermes.zip"), b"tampered").unwrap();
    let tampered = cli(
        &state,
        &home,
        &[
            "release",
            "verify-checksums",
            "--root",
            root.to_str().unwrap(),
            "--checksums",
            checksums.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(tampered.status.code(), Some(1));
    assert!(stdout(&tampered).contains("Checksum mismatch"));
    fs::write(root.join("Hermes.zip"), payload).unwrap();

    // App Installer writer.
    let appinstaller = root.join("stable.appinstaller");
    let written = cli(
        &state,
        &home,
        &[
            "release",
            "app-installer",
            "--output",
            appinstaller.to_str().unwrap(),
            "--identity",
            "Hermes",
            "--publisher",
            "CN=Hermes",
            "--version",
            "1.2.3.4",
            "--self-uri",
            "https://example.com/feed/stable.appinstaller",
            "--artifact-uri",
            "https://example.com/Hermes.msixbundle",
            "--json",
        ],
    );
    assert!(written.status.success(), "{}", stderr(&written));
    let appinstaller_text = fs::read_to_string(&appinstaller).unwrap();
    assert!(appinstaller_text.contains("AppInstaller"));
    assert!(appinstaller_text.contains("HoursBetweenUpdateChecks=\"12\""));

    // Downloads page from the candidate manifest.
    let page = root.join("index.html");
    let rendered = cli(
        &state,
        &home,
        &[
            "release",
            "downloads-page",
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--base-url",
            "https://cdn.example.com",
            "--output",
            page.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(rendered.status.success(), "{}", stderr(&rendered));
    let html = fs::read_to_string(&page).unwrap();
    assert!(html.contains("Hermes Desktop stable builds"));
    assert!(html.contains("HermesBundled-0.19.0-mac-arm64.dmg"));

    // Docs index and link checker.
    let docs = root.join("docs");
    fs::create_dir_all(docs.join("getting-started")).unwrap();
    fs::create_dir_all(docs.join("guides")).unwrap();
    fs::write(
        docs.join("getting-started/installation.md"),
        "---\ntitle: Installation\ndescription: Install Hermes\n---\n# Installation\n",
    )
    .unwrap();
    fs::write(
        docs.join("guides/start.md"),
        "See [install](/docs/getting-started/installation) and [missing](/none).\n",
    )
    .unwrap();
    fs::write(
        docs.join("guides/other.md"),
        "See [install](/docs/getting-started/installation).\n",
    )
    .unwrap();
    let index_dir = root.join("static");
    let docs_index = cli(
        &state,
        &home,
        &[
            "release",
            "docs-index",
            "--docs-dir",
            docs.to_str().unwrap(),
            "--output-dir",
            index_dir.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(docs_index.status.success(), "{}", stderr(&docs_index));
    assert!(index_dir.join("llms.txt").is_file());
    assert!(index_dir.join("llms-full.txt").is_file());
    let links = cli(
        &state,
        &home,
        &[
            "release",
            "docs-links",
            "--docs-dir",
            docs.to_str().unwrap(),
        ],
    );
    assert_eq!(links.status.code(), Some(1));
    assert!(stderr(&links).contains("Route-style links that match no doc file"));
    let fixed = cli(
        &state,
        &home,
        &[
            "release",
            "docs-links",
            "--docs-dir",
            docs.to_str().unwrap(),
            "--fix",
        ],
    );
    assert_eq!(fixed.status.code(), Some(1));

    // Installer manifest protocol.
    let manifest_out = cli(
        &state,
        &home,
        &["release", "installer-manifest", "--include-desktop"],
    );
    assert!(manifest_out.status.success(), "{}", stderr(&manifest_out));
    let parsed: Value = serde_json::from_str(stdout(&manifest_out).trim()).unwrap();
    assert_eq!(parsed["protocol_version"], 1);
    assert_eq!(parsed["stages"].as_array().unwrap().len(), 9);
    assert_eq!(
        parsed["stages"][5]["title"],
        "Install command and app + desktop"
    );
}

#[test]
fn eval_readtool_ab_runner_and_release_docs_mirror_cli() {
    let (temporary, state, home) = setup();
    let root = temporary.path().join("slice");
    fs::create_dir_all(&root).unwrap();

    // Hostile workspace fixture builder (FIFO skipped for cross-platform determinism).
    let workspace = root.join("ws");
    let built = cli(
        &state,
        &home,
        &[
            "eval",
            "readtool-workspace",
            workspace.to_str().unwrap(),
            "--skip-fifo",
        ],
    );
    assert!(built.status.success(), "{}", stderr(&built));
    assert!(workspace.join("package.json").is_file());
    assert!(workspace.join("logs/server.log").is_file());
    assert!(workspace.join("notes").is_dir());
    assert!(stdout(&built).contains("ws"));

    // Readtool per-model label report.
    let results = root.join("readtool-results");
    for (label, score) in [("baseline", 0.5), ("feature", 1.0)] {
        let model = results.join(label).join("vendor_model");
        fs::create_dir_all(&model).unwrap();
        fs::write(
            model.join("rep1.json"),
            json!({"records": [{
                "task_id": "lockfile_version",
                "score": score,
                "api_turns": 3,
                "total_tokens": 12000,
                "wall_s": 12.0
            }]})
            .to_string(),
        )
        .unwrap();
    }
    let report = cli(
        &state,
        &home,
        &[
            "eval",
            "readtool-report",
            "--results-dir",
            results.to_str().unwrap(),
            "--labels",
            "baseline",
            "feature",
        ],
    );
    assert!(report.status.success(), "{}", stderr(&report));
    let text = stdout(&report);
    assert!(text.contains("=== vendor_model ==="), "{text}");
    assert!(text.contains("MEAN score"), "{text}");
    assert!(text.contains("(+100%)"), "{text}");
    let missing = cli(
        &state,
        &home,
        &[
            "eval",
            "readtool-report",
            "--results-dir",
            results.to_str().unwrap(),
            "--labels",
            "missing",
        ],
    );
    assert_eq!(missing.status.code(), Some(1));
    assert!(stderr(&missing).contains("no results for label 'missing'"));

    // A/B runner fixture client, resume skip, and report table.
    let ab_root = root.join("abeval");
    let fixture = root.join("ab-fixture.json");
    fs::write(
        &fixture,
        json!({
            "err_python_env": {
                "stdout": "VALUE=ENV_OK_4477",
                "exit_code": 0,
                "wall_s": 2.0,
                "atof": [
                    {"kind": "scope", "category": "llm", "scope_category": "end"},
                    {"kind": "scope", "category": "tool", "scope_category": "start", "name": "read_file"},
                    {"kind": "scope", "category": "tool", "scope_category": "end", "name": "read_file", "data": "ok"}
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    let ab_run = cli(
        &state,
        &home,
        &[
            "eval",
            "ab-run",
            "--root",
            ab_root.to_str().unwrap(),
            "--arm",
            "baseline",
            "--model",
            "vendor/model",
            "--reps",
            "1",
            "--only",
            "err_python_env",
            "--fixture",
            fixture.to_str().unwrap(),
        ],
    );
    assert!(ab_run.status.success(), "{}", stderr(&ab_run));
    assert!(stdout(&ab_run).contains("recorded 1 run(s)"));
    let resumed = cli(
        &state,
        &home,
        &[
            "eval",
            "ab-run",
            "--root",
            ab_root.to_str().unwrap(),
            "--arm",
            "baseline",
            "--model",
            "vendor/model",
            "--reps",
            "1",
            "--only",
            "err_python_env",
            "--fixture",
            fixture.to_str().unwrap(),
        ],
    );
    assert!(resumed.status.success(), "{}", stderr(&resumed));
    assert!(stdout(&resumed).contains("skipped 1 completed"));
    let ab_report = cli(
        &state,
        &home,
        &[
            "eval",
            "ab-report",
            "--root",
            ab_root.to_str().unwrap(),
            "--models",
            "vendor/model",
        ],
    );
    assert!(ab_report.status.success(), "{}", stderr(&ab_report));
    let table = stdout(&ab_report);
    assert!(table.contains("MODEL: vendor/model"), "{table}");
    assert!(table.contains("err_python_env"), "{table}");
    assert!(table.contains("TOTAL"), "{table}");

    // Docs link checker auto-scans the zh-Hans mirror and rewrites virtual relative links.
    let website = root.join("website");
    let docs = website.join("docs");
    fs::create_dir_all(docs.join("getting-started")).unwrap();
    fs::write(docs.join("getting-started/install.md"), "# Install\n").unwrap();
    let mirror = website.join("i18n/zh-Hans/docusaurus-plugin-content-docs/current");
    fs::create_dir_all(mirror.join("guides")).unwrap();
    fs::write(
        mirror.join("guides/start.md"),
        "see [install](/docs/getting-started/install#x)\n",
    )
    .unwrap();
    let check = cli(
        &state,
        &home,
        &[
            "release",
            "docs-links",
            "--docs-dir",
            docs.to_str().unwrap(),
        ],
    );
    assert_eq!(
        check.status.code(),
        Some(1),
        "{} {}",
        stdout(&check),
        stderr(&check)
    );
    let fixed = cli(
        &state,
        &home,
        &[
            "release",
            "docs-links",
            "--docs-dir",
            docs.to_str().unwrap(),
            "--fix",
        ],
    );
    assert!(fixed.status.success(), "{}", stderr(&fixed));
    let rewritten = fs::read_to_string(mirror.join("guides/start.md")).unwrap();
    assert!(
        rewritten.contains("../getting-started/install.md#x"),
        "{rewritten}"
    );
    fs::write(
        mirror.join("guides/start.md"),
        "see [install](/docs/getting-started/install)\n",
    )
    .unwrap();
    let en_only = cli(
        &state,
        &home,
        &[
            "release",
            "docs-links",
            "--docs-dir",
            docs.to_str().unwrap(),
            "--en-only",
        ],
    );
    assert!(
        en_only.status.success(),
        "{} {}",
        stdout(&en_only),
        stderr(&en_only)
    );
}

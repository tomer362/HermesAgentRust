use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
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
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn seed(state: &Path, jobs: Value) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("cron")).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    std::fs::write(
        profile.join("cron/jobs.json"),
        serde_json::to_vec_pretty(&json!({"jobs": jobs})).unwrap(),
    )
    .unwrap();
    profile
}

fn read_jobs(profile: &Path) -> Vec<Value> {
    let data: Value =
        serde_json::from_slice(&std::fs::read(profile.join("cron/jobs.json")).unwrap()).unwrap();
    data["jobs"].as_array().unwrap().clone()
}

fn interval_job(id: &str, minutes: i64) -> Value {
    json!({
        "id": id,
        "name": "Old name",
        "prompt": "old prompt",
        "enabled": true,
        "state": "scheduled",
        "schedule": {"kind": "interval", "minutes": minutes, "display": format!("every {minutes}m")},
        "schedule_display": format!("every {minutes}m"),
        "repeat": {"times": null, "completed": 0},
        "next_run_at": "2030-01-01T00:00:00+00:00",
        "deliver": "local",
    })
}

fn parse(value: &str) -> DateTime<chrono::FixedOffset> {
    DateTime::parse_from_rfc3339(value).unwrap()
}

#[test]
fn prompt_name_and_deliver_update_without_touching_the_schedule() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, json!([interval_job("job-1", 30)]));

    let output = cli(
        &state,
        &[
            "cron",
            "edit",
            "job-1",
            "--prompt",
            "new prompt",
            "--name",
            "New name",
            "--deliver",
            "local",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("Updated job: job-1"), "{text}");
    assert!(text.contains("  Name: New name"), "{text}");
    assert!(text.contains("  Schedule: every 30m"), "{text}");

    let job = &read_jobs(&profile)[0];
    assert_eq!(job["prompt"], "new prompt");
    assert_eq!(job["name"], "New name");
    assert_eq!(job["schedule"]["minutes"], 30);
    assert_eq!(job["next_run_at"], "2030-01-01T00:00:00+00:00");
    assert_eq!(job["repeat"]["times"], Value::Null);
}

#[test]
fn schedule_edits_recompute_the_next_run_and_rederive_repeat() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, json!([interval_job("job-1", 30)]));
    let before = Utc::now();

    let output = cli(&state, &["cron", "edit", "job-1", "--schedule", "every 2h"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("  Schedule: every 120m"));

    let job = &read_jobs(&profile)[0];
    assert_eq!(job["schedule"]["minutes"], 120);
    assert_eq!(job["schedule_display"], "every 120m");
    assert_eq!(job["repeat"]["times"], Value::Null);
    let next = parse(job["next_run_at"].as_str().unwrap());
    let elapsed = next.signed_duration_since(before);
    assert!(
        elapsed >= Duration::minutes(119) && elapsed <= Duration::minutes(121),
        "next run {next} is not about two hours after {before}"
    );

    // Interval -> once gives the job a single-run budget.
    let once = cli(
        &state,
        &["cron", "edit", "job-1", "--schedule", "2030-01-01T10:00:00"],
    );
    assert!(once.status.success(), "{}", stderr(&once));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["schedule"]["kind"], "once");
    assert_eq!(job["repeat"]["times"], 1);
    assert_eq!(job["next_run_at"], "2030-01-01T10:00:00+00:00");

    // Once -> interval clears the one-shot budget again.
    let recurring = cli(&state, &["cron", "edit", "job-1", "--schedule", "30m"]);
    assert!(recurring.status.success(), "{}", stderr(&recurring));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["schedule"]["kind"], "interval");
    assert_eq!(job["repeat"]["times"], Value::Null);
}

#[test]
fn explicit_repeat_wins_and_keeps_the_completed_counter() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let mut job = interval_job("job-1", 30);
    job["repeat"] = json!({"times": 5, "completed": 2});
    let profile = seed(&state, json!([job]));

    let output = cli(
        &state,
        &[
            "cron",
            "edit",
            "job-1",
            "--schedule",
            "2030-01-01T10:00:00",
            "--repeat",
            "4",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["repeat"]["times"], 4);
    assert_eq!(job["repeat"]["completed"], 2);
}

#[test]
fn paused_jobs_accept_schedules_without_a_next_run() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let mut job = interval_job("job-1", 30);
    job["state"] = json!("paused");
    job["enabled"] = json!(false);
    job["next_run_at"] = Value::Null;
    let profile = seed(&state, json!([job]));

    let output = cli(
        &state,
        &["cron", "edit", "job-1", "--schedule", "2000-01-01T10:00:00"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!stdout(&output).contains("Next run:"));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["schedule"]["kind"], "once");
    assert_eq!(job["next_run_at"], Value::Null);
}

#[test]
fn rejected_edits_and_id_or_name_resolution() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, json!([interval_job("abcdefghijkl", 30)]));

    let no_changes = cli(&state, &["cron", "edit", "abcdefghijkl"]);
    assert!(!no_changes.status.success());
    assert!(stderr(&no_changes).contains("No updates provided"));

    let past = cli(
        &state,
        &[
            "cron",
            "edit",
            "abcdefghijkl",
            "--schedule",
            "2000-01-01T10:00:00",
        ],
    );
    assert!(!past.status.success());
    assert!(stderr(&past).contains("in the past and cannot be scheduled"));
    assert_eq!(read_jobs(&profile)[0]["schedule"]["minutes"], 30);

    let deliver = cli(
        &state,
        &["cron", "edit", "abcdefghijkl", "--deliver", "telegram"],
    );
    assert!(!deliver.status.success());
    assert!(stderr(&deliver).contains("only local"));

    let empty_prompt = cli(&state, &["cron", "edit", "abcdefghijkl", "--prompt", ""]);
    assert!(!empty_prompt.status.success());
    assert!(stderr(&empty_prompt).contains("nothing to run"));

    let missing = cli(&state, &["cron", "edit", "nope", "--name", "x"]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("Job not found: nope"));

    // Upstream resolves by exact ID or case-insensitive name, never by ID prefix.
    let prefix = cli(&state, &["cron", "edit", "abcdef", "--name", "Renamed"]);
    assert!(!prefix.status.success());
    let by_id = cli(
        &state,
        &["cron", "edit", "abcdefghijkl", "--name", "Renamed"],
    );
    assert!(by_id.status.success(), "{}", stderr(&by_id));
    assert_eq!(read_jobs(&profile)[0]["name"], "Renamed");
    let by_name = cli(&state, &["cron", "edit", "RENAMED", "--prompt", "again"]);
    assert!(by_name.status.success(), "{}", stderr(&by_name));
    assert_eq!(read_jobs(&profile)[0]["prompt"], "again");
}

#[test]
fn finished_jobs_refuse_schedule_edits() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let mut job = interval_job("done-1", 30);
    job["state"] = json!("completed");
    job["enabled"] = json!(false);
    job["next_run_at"] = Value::Null;
    seed(&state, json!([job]));

    let output = cli(&state, &["cron", "edit", "done-1", "--schedule", "1h"]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("Cannot activate terminal cron job"));

    let rename = cli(&state, &["cron", "edit", "done-1", "--name", "Archived"]);
    assert!(rename.status.success(), "{}", stderr(&rename));
}

#[test]
fn schedule_knobs_are_edited_and_validated() {
    use chrono::Timelike;

    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        json!([
            {
                "id": "cron-job",
                "name": "Cron",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"kind": "cron", "expr": "0 9 * * *", "display": "0 9 * * *"},
                "schedule_display": "0 9 * * *",
                "repeat": {"times": null, "completed": 0},
                "next_run_at": "2030-01-01T09:00:00+00:00"
            },
            interval_job("interval-job", 30)
        ]),
    );

    let timezone = cli(
        &state,
        &["cron", "edit", "cron-job", "--timezone", "America/Toronto"],
    );
    assert!(timezone.status.success(), "{}", stderr(&timezone));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["timezone"], "America/Toronto");
    let next = parse(job["next_run_at"].as_str().unwrap());
    assert_eq!(next.hour(), 9);

    let knobs = cli(
        &state,
        &[
            "cron",
            "edit",
            "cron-job",
            "--grace-minutes",
            "5",
            "--catch-up",
            "off",
            "--no-wrap-response",
        ],
    );
    assert!(knobs.status.success(), "{}", stderr(&knobs));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["grace_minutes"], 5);
    assert_eq!(job["catch_up"], false);
    assert_eq!(job["wrap_response"], false);

    let bad_grace = cli(
        &state,
        &["cron", "edit", "cron-job", "--grace-minutes", "5000"],
    );
    assert!(!bad_grace.status.success());
    assert!(stderr(&bad_grace).contains("between 0 and 1440"));

    let interval_grace = cli(
        &state,
        &["cron", "edit", "interval-job", "--grace-minutes", "5"],
    );
    assert!(!interval_grace.status.success());
    assert!(stderr(&interval_grace).contains("only applies to cron"));

    // The zone may be pinned on any kind (jobs_invariants.validate_schedule_knobs).
    let interval_zone = cli(
        &state,
        &[
            "cron",
            "edit",
            "interval-job",
            "--timezone",
            "America/Toronto",
        ],
    );
    assert!(interval_zone.status.success(), "{}", stderr(&interval_zone));

    let bad_zone = cli(
        &state,
        &["cron", "edit", "cron-job", "--timezone", "Mars/Base"],
    );
    assert!(!bad_zone.status.success());
    assert!(stderr(&bad_zone).contains("Unknown timezone"));

    // Empty strings clear the pin and the override.
    let cleared = cli(
        &state,
        &[
            "cron",
            "edit",
            "cron-job",
            "--timezone",
            "",
            "--grace-minutes",
            "",
        ],
    );
    assert!(cleared.status.success(), "{}", stderr(&cleared));
    let job = &read_jobs(&profile)[0];
    assert!(job.get("timezone").is_none() && job.get("grace_minutes").is_none());

    // Grace is validated against the post-edit kind: cron -> interval with a grace set fails.
    let grace_then_kind = cli(
        &state,
        &[
            "cron",
            "edit",
            "cron-job",
            "--grace-minutes",
            "5",
            "--schedule",
            "30m",
        ],
    );
    assert!(!grace_then_kind.status.success());
    assert!(stderr(&grace_then_kind).contains("only applies to cron"));

    let catch_bad = cli(
        &state,
        &["cron", "edit", "cron-job", "--catch-up", "perhaps"],
    );
    assert!(!catch_bad.status.success());

    let wrap_both = cli(
        &state,
        &[
            "cron",
            "edit",
            "cron-job",
            "--wrap-response",
            "--no-wrap-response",
        ],
    );
    assert!(!wrap_both.status.success());
    assert!(stderr(&wrap_both).contains("--no-wrap-response"));

    let inherit = cli(
        &state,
        &["cron", "edit", "cron-job", "--inherit-wrap-response"],
    );
    assert!(inherit.status.success(), "{}", stderr(&inherit));
    assert!(read_jobs(&profile)[0]["wrap_response"].is_null());
}

#[test]
fn model_pins_are_edited() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, json!([interval_job("job-1", 30)]));

    let output = cli(
        &state,
        &[
            "cron",
            "edit",
            "job-1",
            "--model",
            "gpt-5",
            "--provider",
            "OpenAI",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["model"], "gpt-5");
    assert_eq!(job["provider"], "OpenAI");
}

#[test]
fn pin_and_unpin_edit_model_fields() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, json!([interval_job("job-1", 30)]));
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n  provider: openrouter\n",
    )
    .unwrap();

    let pinned = cli(&state, &["cron", "edit", "job-1", "--pin"]);
    assert!(pinned.status.success(), "{}", stderr(&pinned));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["model"], "safe-model");
    assert_eq!(job["provider"], "openrouter");

    let unpinned = cli(&state, &["cron", "edit", "job-1", "--unpin"]);
    assert!(unpinned.status.success(), "{}", stderr(&unpinned));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["model"], serde_json::Value::Null);
    assert_eq!(job["provider"], serde_json::Value::Null);

    // --pin never overwrites an existing pin (upstream `_apply_pin_update`).
    let manual = cli(&state, &["cron", "edit", "job-1", "--model", "hand-picked"]);
    assert!(manual.status.success(), "{}", stderr(&manual));
    let repin = cli(&state, &["cron", "edit", "job-1", "--pin"]);
    assert!(repin.status.success(), "{}", stderr(&repin));
    assert_eq!(read_jobs(&profile)[0]["model"], "hand-picked");

    // `--model ''` clears the pin.
    let clear = cli(&state, &["cron", "edit", "job-1", "--model", ""]);
    assert!(clear.status.success(), "{}", stderr(&clear));
    assert!(read_jobs(&profile)[0]["model"].is_null());

    let both = cli(&state, &["cron", "edit", "job-1", "--pin", "--unpin"]);
    assert!(!both.status.success());
}

#[test]
fn pin_heals_custom_provider_display_name_to_durable_identity() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, json!([interval_job("job-1", 30)]));
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: cool-model-1\n  provider: My Endpoint Display\nproviders:\n  my-endpoint:\n    name: My Endpoint Display\n    api: https://example.invalid/v1\n    default_model: cool-model-1\n",
    )
    .unwrap();
    let pinned = cli(&state, &["cron", "edit", "job-1", "--pin"]);
    assert!(pinned.status.success(), "{}", stderr(&pinned));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["model"], "cool-model-1");
    assert_eq!(job["provider"], "custom:my-endpoint");
}

#[test]
fn skills_can_be_replaced_added_removed_and_cleared() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let mut job = interval_job("job-1", 30);
    job["skills"] = json!(["alpha", "beta"]);
    job["skill"] = json!("alpha");
    let profile = seed(&state, json!([job]));

    let replaced = cli(
        &state,
        &[
            "cron", "edit", "job-1", "--skill", "gamma", "--skill", "delta",
        ],
    );
    assert!(replaced.status.success(), "{}", stderr(&replaced));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["skills"], json!(["gamma", "delta"]));
    assert_eq!(job["skill"], "gamma");

    let modified = cli(
        &state,
        &[
            "cron",
            "edit",
            "job-1",
            "--add-skill",
            "epsilon",
            "--remove-skill",
            "gamma",
        ],
    );
    assert!(modified.status.success(), "{}", stderr(&modified));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["skills"], json!(["delta", "epsilon"]));
    assert_eq!(job["skill"], "delta");

    let cleared = cli(&state, &["cron", "edit", "job-1", "--clear-skills"]);
    assert!(cleared.status.success(), "{}", stderr(&cleared));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["skills"], json!([]));
    assert_eq!(job["skill"], Value::Null);
}

#[test]
fn scripts_and_no_agent_mode_are_edited() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, json!([interval_job("job-1", 30)]));

    let script = cli(&state, &["cron", "edit", "job-1", "--script", "run.sh"]);
    assert!(script.status.success(), "{}", stderr(&script));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["script"], "run.sh");
    assert_eq!(job["no_agent"], Value::Null);

    let no_agent = cli(&state, &["cron", "edit", "job-1", "--no-agent"]);
    assert!(no_agent.status.success(), "{}", stderr(&no_agent));
    assert_eq!(read_jobs(&profile)[0]["no_agent"], true);

    let agent = cli(&state, &["cron", "edit", "job-1", "--agent"]);
    assert!(agent.status.success(), "{}", stderr(&agent));
    assert_eq!(read_jobs(&profile)[0]["no_agent"], false);

    let clear = cli(&state, &["cron", "edit", "job-1", "--script", ""]);
    assert!(clear.status.success(), "{}", stderr(&clear));
    assert_eq!(read_jobs(&profile)[0]["script"], serde_json::Value::Null);

    let conflict = cli(&state, &["cron", "edit", "job-1", "--no-agent", "--agent"]);
    assert!(!conflict.status.success());
    assert!(stderr(&conflict).contains("--agent"));
}

#[test]
fn monitor_workdir_and_interpreter_are_edited() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, json!([interval_job("job-1", 30)]));
    let workdir = temporary.path().join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    let workdir = workdir.canonicalize().unwrap();

    let output = cli(
        &state,
        &[
            "cron",
            "edit",
            "job-1",
            "--monitor-url",
            "https://example.com/monitor",
            "--workdir",
            workdir.to_str().unwrap(),
            "--interpreter",
            "/usr/bin/python3",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let job = &read_jobs(&profile)[0];
    let expected_workdir = workdir.to_str().unwrap();
    let expected_workdir = match expected_workdir.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => rest,
        _ => expected_workdir,
    };
    assert_eq!(job["monitor_url"], "https://example.com/monitor");
    assert_eq!(job["workdir"], expected_workdir);
    assert_eq!(job["interpreter"], "/usr/bin/python3");

    let conflict = cli(
        &state,
        &[
            "cron",
            "edit",
            "job-1",
            "--monitor-script",
            "m.sh",
            "--monitor-url",
            "https://other.example",
        ],
    );
    assert!(!conflict.status.success());
    assert!(stderr(&conflict).contains("mutually exclusive"));

    let relative = cli(&state, &["cron", "edit", "job-1", "--workdir", "relative"]);
    assert!(!relative.status.success());
    assert!(stderr(&relative).contains("absolute path"));

    let cleared = cli(
        &state,
        &[
            "cron",
            "edit",
            "job-1",
            "--monitor-url",
            "",
            "--workdir",
            "",
            "--interpreter",
            "",
        ],
    );
    assert!(cleared.status.success(), "{}", stderr(&cleared));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["monitor_url"], Value::Null);
    assert_eq!(job["workdir"], Value::Null);
    assert_eq!(job["interpreter"], Value::Null);
}

#[test]
fn continuity_preserves_other_refs_and_clears_optional_fields() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let mut job = interval_job("job-1", 30);
    job["context_from"] = json!(["other"]);
    job["failure_deliver"] = json!("local");
    job["reasoning_effort"] = json!("low");
    let profile = seed(&state, json!([job]));

    let disabled = cli(&state, &["cron", "edit", "job-1", "--no-continuity"]);
    assert!(disabled.status.success(), "{}", stderr(&disabled));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["context_from"], json!(["other"]));
    assert_eq!(job["failure_deliver"], "local");
    assert_eq!(job["reasoning_effort"], "low");

    let enabled = cli(&state, &["cron", "edit", "job-1", "--continuity"]);
    assert!(enabled.status.success(), "{}", stderr(&enabled));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["context_from"], json!(["other", "self"]));

    let cleared = cli(
        &state,
        &[
            "cron",
            "edit",
            "job-1",
            "--failure-deliver",
            "",
            "--reasoning-effort",
            "",
        ],
    );
    assert!(cleared.status.success(), "{}", stderr(&cleared));
    let job = &read_jobs(&profile)[0];
    assert_eq!(job["failure_deliver"], Value::Null);
    assert_eq!(job["reasoning_effort"], Value::Null);

    let conflict = cli(
        &state,
        &["cron", "edit", "job-1", "--continuity", "--no-continuity"],
    );
    assert!(!conflict.status.success());
    assert!(stderr(&conflict).contains("--no-continuity"));
}

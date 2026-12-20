use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use chrono::{DateTime, Duration, Utc};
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

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    profile
}

fn jobs(profile: &Path) -> Vec<Value> {
    let data: Value =
        serde_json::from_slice(&std::fs::read(profile.join("cron/jobs.json")).unwrap()).unwrap();
    match data {
        Value::Array(jobs) => jobs,
        Value::Object(mut root) => root.remove("jobs").unwrap().as_array().unwrap().clone(),
        _ => panic!("unexpected cron store shape"),
    }
}

fn parse(value: &str) -> DateTime<chrono::FixedOffset> {
    DateTime::parse_from_rfc3339(value).unwrap()
}

#[test]
fn interval_create_appends_a_prompt_only_job() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let before = Utc::now();

    let output = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "check disk",
            "--name",
            "Disk check",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Created job: "), "{text}");
    assert!(text.contains("  Name: Disk check"), "{text}");
    assert!(text.contains("  Schedule: every 30m"), "{text}");
    assert!(text.contains("  Next run: "), "{text}");

    let jobs = jobs(&profile);
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    assert_eq!(job["name"], "Disk check");
    assert_eq!(job["prompt"], "check disk");
    assert_eq!(job["schedule"]["kind"], "interval");
    assert_eq!(job["schedule"]["minutes"], 30);
    assert_eq!(job["schedule_display"], "every 30m");
    assert_eq!(job["enabled"], true);
    assert_eq!(job["state"], "scheduled");
    assert_eq!(job["deliver"], "local");
    assert_eq!(job["repeat"]["times"], Value::Null);
    assert_eq!(job["repeat"]["completed"], 0);
    assert_eq!(job["skills"], Value::Array(Vec::new()));
    let id = job["id"].as_str().unwrap();
    assert_eq!(id.len(), 12);
    let next = parse(job["next_run_at"].as_str().unwrap());
    let elapsed = next.signed_duration_since(before);
    assert!(
        elapsed >= Duration::minutes(29) && elapsed <= Duration::minutes(31),
        "next run {next} is not about 30 minutes after {before}"
    );
}

#[test]
fn cron_expression_and_one_shot_schedules_are_stored() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let expression = cli(&state, &["cron", "create", "0 9 * * *", "morning report"]);
    assert!(
        expression.status.success(),
        "{}",
        String::from_utf8_lossy(&expression.stderr)
    );
    assert!(stdout(&expression).contains("  Schedule: 0 9 * * *"));

    let one_shot = cli(
        &state,
        &["cron", "create", "2030-01-01T10:00:00", "new year"],
    );
    assert!(
        one_shot.status.success(),
        "{}",
        String::from_utf8_lossy(&one_shot.stderr)
    );
    assert!(stdout(&one_shot).contains("  Schedule: once at 2030-01-01 10:00"));

    let jobs = jobs(&profile);
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0]["schedule"]["kind"], "cron");
    assert_eq!(jobs[0]["schedule"]["expr"], "0 9 * * *");
    assert_eq!(jobs[1]["schedule"]["kind"], "once");
    assert_eq!(jobs[1]["schedule"]["run_at"], "2030-01-01T10:00:00+00:00");
    assert_eq!(jobs[1]["next_run_at"], "2030-01-01T10:00:00+00:00");
    assert_eq!(jobs[1]["repeat"]["times"], 1);
}

#[test]
fn paused_repeat_and_the_add_alias_are_supported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let output = cli(
        &state,
        &[
            "cron",
            "add",
            "every 2h",
            "poll inbox",
            "--paused",
            "--repeat",
            "3",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout(&output).contains("Created PAUSED"));
    assert!(stdout(&output).contains("  Schedule: every 120m"));

    let jobs = jobs(&profile);
    let job = &jobs[0];
    assert_eq!(job["schedule"]["minutes"], 120);
    assert_eq!(job["enabled"], false);
    assert_eq!(job["state"], "paused");
    assert_eq!(job["next_run_at"], Value::Null);
    assert!(job["paused_at"].is_string());
    assert!(
        job["paused_reason"]
            .as_str()
            .unwrap()
            .contains("Created paused")
    );
    assert_eq!(job["repeat"]["times"], 3);
}

#[test]
fn existing_store_shapes_are_preserved() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::create_dir_all(profile.join("cron")).unwrap();
    std::fs::write(
        profile.join("cron/jobs.json"),
        r#"{"jobs":[{"id":"existing","name":"Old","schedule":"30m"}]}"#,
    )
    .unwrap();
    assert!(
        cli(&state, &["cron", "create", "1h", "new job"])
            .status
            .success()
    );
    let data: Value =
        serde_json::from_slice(&std::fs::read(profile.join("cron/jobs.json")).unwrap()).unwrap();
    assert!(data["jobs"].as_array().unwrap().len() == 2);
    assert_eq!(data["jobs"][0]["id"], "existing");

    std::fs::write(
        profile.join("cron/jobs.json"),
        r#"[{"id":"bare","name":"Bare","schedule":"30m"}]"#,
    )
    .unwrap();
    assert!(
        cli(&state, &["cron", "create", "2h", "another"])
            .status
            .success()
    );
    let jobs = jobs(&profile);
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0]["id"], "bare");
}

#[test]
fn invalid_and_unsupported_inputs_are_rejected() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);

    let past = cli(
        &state,
        &["cron", "create", "2000-01-01T10:00:00", "too late"],
    );
    assert!(!past.status.success());
    assert!(String::from_utf8_lossy(&past.stderr).contains("in the past and cannot be scheduled"));

    let missing_prompt = cli(&state, &["cron", "create", "30m"]);
    assert!(!missing_prompt.status.success());
    assert!(String::from_utf8_lossy(&missing_prompt.stderr).contains("nothing to run"));

    let invalid = cli(&state, &["cron", "create", "sometime soon", "hello"]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Invalid schedule"));

    let natural = cli(&state, &["cron", "create", "every monday", "hello"]);
    assert!(!natural.status.success());
    assert!(String::from_utf8_lossy(&natural.stderr).contains("Invalid duration"));

    let deliver = cli(
        &state,
        &["cron", "create", "30m", "hello", "--deliver", "telegram"],
    );
    assert!(!deliver.status.success());
    assert!(String::from_utf8_lossy(&deliver.stderr).contains("only local"));
}

#[test]
fn natural_weekday_phrases_become_cron_schedules() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    for (schedule, display) in [
        ("every monday 9am", "every monday 9am"),
        ("weekdays at 9am", "weekdays at 9am"),
        ("monday, wednesday at 2:30pm", "monday, wednesday at 2:30pm"),
        ("every day at noon", "every day at noon"),
        ("weekends at midnight", "weekends at midnight"),
    ] {
        let output = cli(&state, &["cron", "create", schedule, "hello"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout(&output).contains(&format!("  Schedule: {display}")));
    }

    let jobs = jobs(&profile);
    assert_eq!(jobs.len(), 5);
    assert_eq!(jobs[0]["schedule"]["kind"], "cron");
    assert_eq!(jobs[0]["schedule"]["expr"], "0 9 * * 1");
    assert_eq!(jobs[1]["schedule"]["expr"], "0 9 * * 1-5");
    assert_eq!(jobs[2]["schedule"]["expr"], "30 14 * * 1,3");
    assert_eq!(jobs[3]["schedule"]["expr"], "0 12 * * *");
    assert_eq!(jobs[4]["schedule"]["expr"], "0 0 * * 0,6");
}

#[test]
fn paused_reason_is_recorded_and_requires_paused() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let output = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "hello",
            "--paused",
            "--paused-reason",
            "awaiting review",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let jobs = jobs(&profile);
    assert_eq!(jobs[0]["paused_reason"], "awaiting review");

    let invalid = cli(
        &state,
        &["cron", "create", "30m", "hello", "--paused-reason", "nope"],
    );
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("paused_reason requires paused"));
}

#[test]
fn timezone_pins_cron_schedules_and_is_validated() {
    use chrono::Timelike;

    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let output = cli(
        &state,
        &[
            "cron",
            "create",
            "0 9 * * *",
            "morning",
            "--timezone",
            "America/Toronto",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let jobs = jobs(&profile);
    assert_eq!(jobs[0]["timezone"], "America/Toronto");
    let next = parse(jobs[0]["next_run_at"].as_str().unwrap());
    assert_eq!(next.hour(), 9);
    assert!(
        next.offset().local_minus_utc() == -5 * 3600
            || next.offset().local_minus_utc() == -4 * 3600
    );

    let invalid = cli(
        &state,
        &[
            "cron",
            "create",
            "0 9 * * *",
            "morning",
            "--timezone",
            "Mars/Olympus",
        ],
    );
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Unknown timezone"));

    // Upstream pins a zone on any schedule kind (validate_schedule_knobs checks only the key).
    let interval = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "hello",
            "--timezone",
            "America/Toronto",
        ],
    );
    assert!(
        interval.status.success(),
        "{}",
        String::from_utf8_lossy(&interval.stderr)
    );
}

#[test]
fn grace_catch_up_and_wrap_knobs_are_stored_and_validated() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let output = cli(
        &state,
        &[
            "cron",
            "create",
            "0 9 * * *",
            "morning",
            "--grace-minutes",
            "5",
            "--catch-up",
            "off",
            "--no-wrap-response",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stored = jobs(&profile);
    assert_eq!(stored[0]["grace_minutes"], 5);
    assert_eq!(stored[0]["catch_up"], false);
    assert_eq!(stored[0]["wrap_response"], false);

    let enabled = cli(
        &state,
        &[
            "cron",
            "create",
            "0 9 * * *",
            "morning",
            "--catch-up",
            "on",
            "--wrap-response",
        ],
    );
    assert!(enabled.status.success());
    let stored = jobs(&profile);
    assert_eq!(stored[1]["catch_up"], true);
    assert_eq!(stored[1]["wrap_response"], true);

    let bad_grace = cli(
        &state,
        &[
            "cron",
            "create",
            "0 9 * * *",
            "x",
            "--grace-minutes",
            "5000",
        ],
    );
    assert!(!bad_grace.status.success());
    assert!(String::from_utf8_lossy(&bad_grace.stderr).contains("between 0 and 1440"));

    let interval_grace = cli(
        &state,
        &["cron", "create", "30m", "x", "--grace-minutes", "5"],
    );
    assert!(!interval_grace.status.success());
    assert!(String::from_utf8_lossy(&interval_grace.stderr).contains("only applies to cron"));

    let catch_bad = cli(
        &state,
        &["cron", "create", "30m", "x", "--catch-up", "maybe"],
    );
    assert!(!catch_bad.status.success());
    assert!(String::from_utf8_lossy(&catch_bad.stderr).contains("'on'"));

    let wrap_both = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "x",
            "--wrap-response",
            "--no-wrap-response",
        ],
    );
    assert!(!wrap_both.status.success());
    assert!(String::from_utf8_lossy(&wrap_both.stderr).contains("--no-wrap-response"));
}

#[test]
fn model_and_provider_pins_are_stored() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let output = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "hello",
            "--model",
            "deepseek-chat",
            "--provider",
            "DeepSeek",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stored = jobs(&profile);
    assert_eq!(stored[0]["model"], "deepseek-chat");
    assert_eq!(stored[0]["provider"], "DeepSeek");
    assert!(stored[0]["base_url"].is_null());
}

#[test]
fn pin_locks_the_main_model_and_explicit_models_win() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n  provider: openrouter\n",
    )
    .unwrap();

    let pinned = cli(&state, &["cron", "create", "30m", "hello", "--pin"]);
    assert!(
        pinned.status.success(),
        "{}",
        String::from_utf8_lossy(&pinned.stderr)
    );
    let stored = jobs(&profile);
    assert_eq!(stored[0]["model"], "safe-model");
    assert_eq!(stored[0]["provider"], "openrouter");

    let explicit = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "hello",
            "--pin",
            "--model",
            "explicit-model",
        ],
    );
    assert!(explicit.status.success());
    let stored = jobs(&profile);
    assert_eq!(stored[1]["model"], "explicit-model");
    assert_eq!(stored[1]["provider"], serde_json::Value::Null);

    let empty_config = state.join("profiles").join("coder");
    std::fs::write(empty_config.join("config.yaml"), "{}\n").unwrap();
    // Upstream `_main_model_pin` returns (None, None): the job stays unpinned, no error.
    let missing = cli(&state, &["cron", "create", "30m", "hello", "--pin"]);
    assert!(missing.status.success());
    assert!(jobs(&profile)[2]["model"].is_null());
}

#[test]
fn skills_are_normalized_on_create() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let output = cli(
        &state,
        &[
            "cron", "create", "30m", "hello", "--skill", " alpha ", "--skill", "beta", "--skill",
            "alpha", "--skill", "",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stored = jobs(&profile);
    assert_eq!(stored[0]["skills"], serde_json::json!(["alpha", "beta"]));
    assert_eq!(stored[0]["skill"], "alpha");
}

#[test]
fn scripts_and_no_agent_mode_are_stored_and_validated() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let output = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "hello",
            "--script",
            " run.sh ",
            "--no-agent",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stored = jobs(&profile);
    assert_eq!(stored[0]["script"], "run.sh");
    assert_eq!(stored[0]["no_agent"], true);

    let invalid = cli(&state, &["cron", "create", "30m", "hello", "--no-agent"]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("no_agent=True requires a script"));
}

#[test]
fn monitor_workdir_and_interpreter_are_stored_and_validated() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let workdir = temporary.path().join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    let workdir = workdir.canonicalize().unwrap();
    let output = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "hello",
            "--monitor-script",
            " monitor.sh ",
            "--workdir",
            workdir.to_str().unwrap(),
            "--interpreter",
            "/usr/bin/python3",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stored = jobs(&profile);
    let expected_workdir = workdir.to_str().unwrap();
    let expected_workdir = match expected_workdir.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => rest,
        _ => expected_workdir,
    };
    assert_eq!(stored[0]["monitor_script"], "monitor.sh");
    assert_eq!(stored[0]["workdir"], expected_workdir);
    assert_eq!(stored[0]["interpreter"], "/usr/bin/python3");

    let both = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "x",
            "--monitor-script",
            "m.sh",
            "--monitor-url",
            "https://example.com",
        ],
    );
    assert!(!both.status.success());
    assert!(String::from_utf8_lossy(&both.stderr).contains("mutually exclusive"));

    let no_agent = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "x",
            "--script",
            "run.sh",
            "--no-agent",
            "--monitor-script",
            "m.sh",
        ],
    );
    assert!(!no_agent.status.success());
    assert!(String::from_utf8_lossy(&no_agent.stderr).contains("cannot be combined with no_agent"));

    let relative = cli(
        &state,
        &["cron", "create", "30m", "x", "--workdir", "relative/path"],
    );
    assert!(!relative.status.success());
    assert!(String::from_utf8_lossy(&relative.stderr).contains("absolute path"));
}

#[test]
fn continuity_failure_delivery_and_reasoning_are_stored() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let output = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "hello",
            "--continuity",
            "--failure-deliver",
            "local",
            "--reasoning-effort",
            " high ",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stored = jobs(&profile);
    assert_eq!(stored[0]["context_from"], serde_json::json!(["self"]));
    assert_eq!(stored[0]["failure_deliver"], "local");
    assert_eq!(stored[0]["reasoning_effort"], "high");
}

#[test]
fn a_created_job_runs_on_tick_and_non_default_forms_are_refused_clearly() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let fixture = temporary.path().join("fixture.json");
    std::fs::write(&fixture, r#"[{"reply":{"type":"text","chunks":["done"]}}]"#).unwrap();
    // Created jobs carry `no_agent: false`, `skills: []` and null pins; tick must accept them.
    assert!(
        cli(
            &state,
            &["cron", "create", "30m", "hello", "--name", "plain"]
        )
        .status
        .success()
    );
    assert!(
        cli(
            &state,
            &[
                "cron", "create", "30m", "hello", "--name", "skilled", "--skill", "alpha"
            ]
        )
        .status
        .success()
    );
    let mut stored = jobs(&profile);
    assert_eq!(stored[0]["no_agent"], false);
    assert_eq!(stored[0]["skills"], serde_json::json!([]));
    for job in &mut stored {
        job["next_run_at"] = serde_json::json!((Utc::now() - Duration::seconds(60)).to_rfc3339());
    }
    std::fs::write(
        profile.join("cron/jobs.json"),
        serde_json::to_vec_pretty(&stored).unwrap(),
    )
    .unwrap();

    let tick = cli(
        &state,
        &[
            "cron",
            "tick",
            "--enable-scheduler-tick",
            "--confirm-python-scheduler-stopped",
            "--fixture",
            fixture.to_str().unwrap(),
        ],
    );
    let text = stdout(&tick);
    assert!(text.contains(": ran "), "{text}");
    assert!(text.contains("response: done"), "{text}");
    assert!(
        text.contains("job attaches skills, which the Rust scheduler cannot run"),
        "{text}"
    );
    assert!(!text.contains("unsupported job field: no_agent"), "{text}");
    assert!(!text.contains("unsupported job field: skills"), "{text}");
}

#[test]
fn concurrent_creates_do_not_lose_updates() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let handles: Vec<_> = (0..6)
        .map(|index| {
            let state = state.clone();
            std::thread::spawn(move || {
                let name = format!("job-{index}");
                cli(&state, &["cron", "create", "30m", "hello", "--name", &name])
            })
        })
        .collect();
    for handle in handles {
        let output = handle.join().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(jobs(&profile).len(), 6);
}

#[test]
fn resume_fills_missing_next_run_and_pause_refuses_completed_jobs() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let created = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "hello",
            "--name",
            "resume-job",
            "--paused",
        ],
    );
    assert!(created.status.success(), "{}", stdout(&created));
    let mut stored = jobs(&profile);
    stored[0]["next_run_at"] = Value::Null;
    std::fs::write(
        profile.join("cron/jobs.json"),
        serde_json::json!({"jobs": stored}).to_string(),
    )
    .unwrap();
    let resumed = cli(&state, &["cron", "resume", "resume-job"]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert!(
        jobs(&profile)[0]["next_run_at"].is_string(),
        "{:?}",
        jobs(&profile)
    );

    let mut stored = jobs(&profile);
    stored[0]["state"] = Value::String("completed".into());
    std::fs::write(
        profile.join("cron/jobs.json"),
        serde_json::json!({"jobs": stored}).to_string(),
    )
    .unwrap();
    let before = std::fs::read(profile.join("cron/jobs.json")).unwrap();
    let paused = cli(&state, &["cron", "pause", "resume-job"]);
    assert!(!paused.status.success());
    assert_eq!(
        std::fs::read(profile.join("cron/jobs.json")).unwrap(),
        before
    );
    assert!(
        String::from_utf8_lossy(&paused.stderr).contains("it has finished"),
        "{}",
        String::from_utf8_lossy(&paused.stderr)
    );
}

#[test]
fn edit_validates_timezone_and_grace_against_the_new_kind_and_clears_pins() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let created = cli(
        &state,
        &[
            "cron",
            "create",
            "30m",
            "hello",
            "--name",
            "edit-job",
            "--model",
            "pinned-model",
        ],
    );
    assert!(created.status.success(), "{}", stdout(&created));

    let grace = cli(
        &state,
        &[
            "cron",
            "edit",
            "edit-job",
            "--schedule",
            "2030-01-01T10:00:00Z",
            "--grace-minutes",
            "5",
        ],
    );
    assert!(!grace.status.success());
    assert!(
        String::from_utf8_lossy(&grace.stderr)
            .contains("grace_minutes only applies to cron schedules"),
        "{}",
        String::from_utf8_lossy(&grace.stderr)
    );

    let cleared = cli(&state, &["cron", "edit", "edit-job", "--model", ""]);
    assert!(cleared.status.success(), "{}", stdout(&cleared));
    assert!(jobs(&profile)[0]["model"].is_null(), "{:?}", jobs(&profile));
}

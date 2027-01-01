#![forbid(unsafe_code)]
//! Deterministic curator review-pass tests: classification, automatic transitions, report files,
//! injectable LLM runner, whole-tree snapshots/rollback and cron skill-reference rewrites.

use std::path::Path;

use hermes_tools::curator::{
    CuratorBackgroundSpawner, CuratorReviewRequest, CuratorReviewRunner, CuratorRunOptions,
    LlmReviewMeta, ToolCallRecord, classify_removed_skills, diff_and_classify,
    parse_structured_summary, reconcile_classification, run_curator_review,
    run_curator_review_background,
};
use hermes_tools::curator_backup;
use hermes_tools::skill_manage::SkillManage;
use hermes_tools::skill_usage;
use serde_json::{Value, json};

fn write_skill(profile: &Path, name: &str, body: &str) {
    let dir = profile.join("skills").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!(
            "---\nname: {name}\ndescription: Use when testing {name}. Shows things.\n---\n# {name}\n{body}\n"
        ),
    )
    .unwrap();
}

fn seed_managed(profile: &Path, name: &str, body: &str) {
    write_skill(profile, name, body);
    assert!(skill_usage::mark_agent_created(profile, name));
}

fn config(profile: &Path, text: &str) {
    std::fs::create_dir_all(profile).unwrap();
    std::fs::write(profile.join("config.yaml"), text).unwrap();
}

#[test]
fn classification_parses_structured_summary_and_audits_tool_calls() {
    let tool_calls = vec![
        json!({
            "name": "skill_manage",
            "arguments": json!({
                "action": "write_file",
                "name": "training-platforms",
                "file_path": "references/axolotl-training.md",
                "file_content": "# Axolotl\n..."
            })
        }),
        json!({
            "name": "skill_manage",
            "arguments": json!({"action": "delete", "name": "old-notes", "absorbed_into": ""})
        }),
    ];
    let removed = vec![
        "axolotl-training".to_owned(),
        "old-notes".to_owned(),
        "dead-skill".to_owned(),
    ];
    let after: std::collections::BTreeSet<String> = ["training-platforms", "keeper"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let heuristic = classify_removed_skills(&removed, &[], &after, &tool_calls);
    assert_eq!(heuristic["consolidated"].as_array().unwrap().len(), 1);
    assert_eq!(heuristic["consolidated"][0]["into"], "training-platforms");
    assert_eq!(heuristic["pruned"].as_array().unwrap().len(), 2);

    let model_text = "Processed clusters.\n\n## Structured summary (required)\n```yaml\nconsolidations:\n  - from: axolotl-training\n    into: training-platforms\n    reason: duplicate of the training umbrella\nprunings:\n  - name: dead-skill\n    reason: obsolete\n```\n";
    let block = parse_structured_summary(model_text);
    assert_eq!(block["consolidations"].as_array().unwrap().len(), 1);
    assert_eq!(block["consolidations"][0]["from"], "axolotl-training");
    assert_eq!(
        block["consolidations"][0]["reason"],
        "duplicate of the training umbrella"
    );
    assert_eq!(block["prunings"].as_array().unwrap().len(), 1);
    assert_eq!(
        parse_structured_summary("no block"),
        json!({"consolidations": [], "prunings": []})
    );

    let declarations = json!({"old-notes": {"into": "", "declared": true}});
    let mut destinations = after.clone();
    destinations.insert("umbrella".to_owned());
    let reconciled = reconcile_classification(
        &removed,
        &heuristic,
        &block,
        &destinations,
        declarations.as_object(),
    );
    let consolidated = reconciled["consolidated"].as_array().unwrap();
    let pruned = reconciled["pruned"].as_array().unwrap();
    assert_eq!(consolidated.len(), 1);
    assert_eq!(consolidated[0]["name"], "axolotl-training");
    assert_eq!(consolidated[0]["source"], "model+audit");
    assert_eq!(pruned.len(), 2);
    assert!(pruned.iter().any(|entry| entry["name"] == "old-notes"
        && entry["source"].as_str().unwrap().contains("absorbed_into")));
    assert!(
        pruned
            .iter()
            .any(|entry| entry["name"] == "dead-skill" && entry["source"] == "model")
    );

    // Model naming a missing umbrella falls back to the tool-call audit finding.
    let missing_model = json!({
        "consolidations": [{"from": "axolotl-training", "into": "ghost-umbrella", "reason": "same"}],
        "prunings": []
    });
    let reconciled =
        reconcile_classification(&removed, &heuristic, &missing_model, &destinations, None);
    let consolidated = reconciled["consolidated"].as_array().unwrap();
    assert_eq!(consolidated[0]["into"], "training-platforms");
    assert_eq!(consolidated[0]["model_claimed_into"], "ghost-umbrella");
    assert!(
        consolidated[0]["source"]
            .as_str()
            .unwrap()
            .contains("model named missing umbrella")
    );

    // diff_and_classify calls deletes with absorbed_into authoritative.
    let before: std::collections::BTreeSet<String> = ["alpha", "umbrella"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let after: std::collections::BTreeSet<String> = ["umbrella", "keeper"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let calls = vec![
        json!({"name": "skill_manage", "arguments": json!({"action": "delete", "name": "alpha", "absorbed_into": "umbrella"})}),
        json!({"name": "skill_manage", "arguments": json!({"action": "create", "name": "keeper", "content": "Absorbed alpha"})}),
    ];
    let diff = diff_and_classify(&before, &after, &calls, "");
    assert_eq!(diff.removed, ["alpha"]);
    assert_eq!(diff.added, ["keeper"]);
    assert_eq!(diff.consolidated.len(), 1);
    assert_eq!(diff.consolidated[0]["into"], "umbrella");
    assert_eq!(
        diff.consolidated[0]["source"],
        "absorbed_into (model-declared at delete)"
    );
}

#[test]
fn run_prune_only_transitions_writes_reports_and_honors_dry_run() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path();
    config(
        profile,
        "curator:\n  enabled: true\n  stale_after_days: 14\n  archive_after_days: 30\n",
    );
    seed_managed(profile, "stale-demo", "Body.");
    seed_managed(profile, "pinned-demo", "Pinned body.");
    let usage = json!({
        "stale-demo": {
            "created_by": "agent",
            "state": "active",
            "use_count": 1,
            "view_count": 0,
            "patch_count": 0,
            "last_used_at": "2020-01-01T00:00:00+00:00",
            "created_at": "2020-01-01T00:00:00+00:00"
        },
        "pinned-demo": {
            "created_by": "agent",
            "state": "active",
            "pinned": true,
            "use_count": 0,
            "creation_at": "2020-01-01T00:00:00+00:00",
            "created_at": "2020-01-01T00:00:00+00:00"
        }
    });
    std::fs::write(
        profile.join("skills/.usage.json"),
        serde_json::to_string_pretty(&usage).unwrap(),
    )
    .unwrap();

    let dry = run_curator_review(
        profile,
        &CuratorRunOptions {
            dry_run: true,
            consolidate: None,
        },
        None,
    );
    assert_eq!(dry.auto_transitions["archived"], 0);
    assert!(dry.report_dir.as_ref().unwrap().join("run.json").is_file());
    assert!(dry.report_dir.as_ref().unwrap().join("REPORT.md").is_file());
    assert!(profile.join("skills/stale-demo/SKILL.md").is_file());
    let state = hermes_tools::curator::load_state(profile);
    assert_eq!(state["run_count"], 0);
    assert!(
        state["last_run_summary"]
            .as_str()
            .unwrap()
            .starts_with("dry-run auto:")
    );

    let real = run_curator_review(profile, &CuratorRunOptions::default(), None);
    assert_eq!(real.auto_transitions["archived"], 1);
    assert!(!profile.join("skills/stale-demo").exists());
    assert!(
        profile
            .join("skills/.archive/stale-demo/SKILL.md")
            .is_file()
    );
    assert!(profile.join("skills/pinned-demo/SKILL.md").is_file());
    let state = hermes_tools::curator::load_state(profile);
    assert_eq!(state["run_count"], 1);
    assert_eq!(
        state["last_report_path"],
        real.report_dir.as_ref().unwrap().display().to_string()
    );
    assert!(
        state["last_run_summary"]
            .as_str()
            .unwrap()
            .contains("llm: skipped (consolidation off)")
    );
    let report_dir = real.report_dir.clone().unwrap();
    let payload: Value =
        serde_json::from_str(&std::fs::read_to_string(report_dir.join("run.json")).unwrap())
            .unwrap();
    assert_eq!(payload["archived"], json!([]));
    assert_eq!(payload["auto_transitions"]["archived"], 1);
    assert_eq!(payload["counts"]["archived_this_run"], 0);
    assert_eq!(payload["llm_summary"], "skipped (consolidation off)");
    let markdown = std::fs::read_to_string(report_dir.join("REPORT.md")).unwrap();
    assert!(
        markdown.contains("archived (no LLM, pure time-based staleness): 1"),
        "{markdown}"
    );
}

struct FakeConsolidationRunner;

impl CuratorReviewRunner for FakeConsolidationRunner {
    fn run_review(&self, request: &CuratorReviewRequest) -> LlmReviewMeta {
        assert!(request.prompt.contains("UMBRELLA-BUILDING"));
        assert!(request.candidates.len() >= 3, "{:?}", request.candidates);
        let manage = SkillManage::new(&request.profile).for_background_review(std::sync::Arc::new(
            std::sync::Mutex::new(std::collections::HashSet::new()),
        ));
        let create_args = json!({
            "action": "create",
            "name": "umbrella",
            "content": "---\nname: umbrella\ndescription: Umbrella skill for alpha and beta.\n---\n# Umbrella\nAbsorbs alpha and beta.\n",
        });
        let created: Value = serde_json::from_str(&manage.invoke(&create_args, false)).unwrap();
        assert_eq!(created["success"], true, "{created}");
        let mut calls = vec![ToolCallRecord {
            name: "skill_manage".to_owned(),
            arguments: create_args,
        }];
        for name in ["alpha", "beta"] {
            let delete_args = json!({
                "action": "delete",
                "name": name,
                "absorbed_into": "umbrella",
            });
            let deleted: Value = serde_json::from_str(&manage.invoke(&delete_args, false)).unwrap();
            assert_eq!(deleted["success"], true, "{deleted}");
            calls.push(ToolCallRecord {
                name: "skill_manage".to_owned(),
                arguments: delete_args,
            });
        }
        LlmReviewMeta {
            final_response: "Consolidated alpha and beta into umbrella.\n\n```yaml\nconsolidations:\n  - from: alpha\n    into: umbrella\n    reason: shared umbrella\n  - from: beta\n    into: umbrella\n    reason: shared umbrella\nprunings: []\n```".to_owned(),
            summary: "2 consolidated".to_owned(),
            model: "fake-model".to_owned(),
            provider: "fake-provider".to_owned(),
            tool_calls: calls,
            error: None,
        }
    }
}

#[test]
fn consolidation_runner_reports_rewrites_cron_and_rollback_restores_tree() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path();
    config(
        profile,
        "curator:\n  enabled: true\n  consolidate: true\n  backup:\n    keep: 4\n",
    );
    for (name, body) in [
        ("alpha", "Alpha instructions."),
        ("beta", "Beta instructions."),
        ("existing", "Existing instructions."),
    ] {
        seed_managed(profile, name, body);
    }
    std::fs::create_dir_all(profile.join("cron")).unwrap();
    std::fs::write(
        profile.join("cron/jobs.json"),
        json!({"jobs": [{
            "id": "j1",
            "name": "watcher",
            "skills": ["alpha", "beta", "existing"],
            "skill": "alpha",
            "prompt": "keep me"
        }]})
        .to_string(),
    )
    .unwrap();

    let result = run_curator_review(
        profile,
        &CuratorRunOptions {
            dry_run: false,
            consolidate: Some(true),
        },
        Some(&FakeConsolidationRunner),
    );
    let snapshot = result.snapshot.expect("pre-curator-run snapshot");
    assert!(snapshot.is_dir());
    assert!(snapshot.join("skills.tar.gz").is_file());
    let manifest = curator_backup::read_backup_manifest(&snapshot);
    assert_eq!(manifest["reason"], "pre-curator-run");
    assert_eq!(manifest["cron_jobs"]["backed_up"], true);

    assert!(profile.join("skills/umbrella/SKILL.md").is_file());
    assert!(profile.join("skills/.archive/alpha/SKILL.md").is_file());
    assert!(profile.join("skills/.archive/beta/SKILL.md").is_file());
    assert!(!profile.join("skills/alpha").exists());

    let report_dir = result.report_dir.clone().expect("report dir");
    let payload: Value =
        serde_json::from_str(&std::fs::read_to_string(report_dir.join("run.json")).unwrap())
            .unwrap();
    assert_eq!(payload["counts"]["before"], 3);
    assert_eq!(payload["counts"]["after"], 2);
    assert_eq!(payload["counts"]["consolidated_this_run"], 2);
    assert_eq!(payload["counts"]["pruned_this_run"], 0);
    assert_eq!(payload["counts"]["cron_jobs_rewritten"], 1);
    assert_eq!(payload["archived"], json!(["alpha", "beta"]));
    let consolidated = payload["consolidated"].as_array().unwrap();
    assert_eq!(consolidated.len(), 2);
    assert!(consolidated.iter().all(|entry| {
        entry["into"] == "umbrella"
            && entry["source"]
                .as_str()
                .unwrap()
                .starts_with("absorbed_into")
    }));
    assert_eq!(payload["cron_rewrites"]["jobs_updated"], 1);
    assert!(report_dir.join("cron_rewrites.json").is_file());
    let markdown = std::fs::read_to_string(report_dir.join("REPORT.md")).unwrap();
    assert!(markdown.contains("alpha"));
    assert!(markdown.contains("beta"));
    assert!(markdown.contains("umbrella"));
    let state = hermes_tools::curator::load_state(profile);
    assert!(
        state["last_run_summary"]
            .as_str()
            .unwrap()
            .contains("llm: 2 consolidated")
    );
    assert!(
        state["last_run_summary"]
            .as_str()
            .unwrap()
            .contains("archived 2 skill(s):")
    );

    let jobs: Value =
        serde_json::from_str(&std::fs::read_to_string(profile.join("cron/jobs.json")).unwrap())
            .unwrap();
    assert_eq!(jobs["jobs"][0]["skills"], json!(["umbrella", "existing"]));
    assert_eq!(jobs["jobs"][0]["skill"], "umbrella");
    assert_eq!(jobs["jobs"][0]["prompt"], "keep me");

    // Rollback restores the pre-run skills tree and cron skill links (safety snapshot taken first).
    let snapshot_id = snapshot.file_name().unwrap().to_str().unwrap().to_owned();
    let (ok, message, _) = curator_backup::rollback(profile, Some(&snapshot_id));
    assert!(ok, "{message}");
    assert!(profile.join("skills/alpha/SKILL.md").is_file());
    assert!(profile.join("skills/beta/SKILL.md").is_file());
    assert!(!profile.join("skills/umbrella").exists());
    assert!(curator_backup::list_backups(profile).iter().any(|row| {
        row["reason"]
            .as_str()
            .unwrap_or("")
            .contains("pre-rollback")
    }));
    let jobs: Value =
        serde_json::from_str(&std::fs::read_to_string(profile.join("cron/jobs.json")).unwrap())
            .unwrap();
    assert_eq!(
        jobs["jobs"][0]["skills"],
        json!(["alpha", "beta", "existing"])
    );
    assert_eq!(jobs["jobs"][0]["skill"], "alpha");

    // Consolidation without a runner records a clear llm error while reporting the pass.
    seed_managed(profile, "solo", "Solo body.");
    let no_runner = run_curator_review(
        profile,
        &CuratorRunOptions {
            dry_run: true,
            consolidate: Some(true),
        },
        None,
    );
    assert_eq!(
        no_runner.llm_meta.error.as_deref(),
        Some("no curator review runner configured")
    );
    assert!(
        no_runner
            .final_summary
            .contains("error (no curator review runner configured)")
    );
}

#[test]
fn completion_runner_panics_are_isolated() {
    struct PanicRunner;
    impl CuratorReviewRunner for PanicRunner {
        fn run_review(&self, _request: &CuratorReviewRequest) -> LlmReviewMeta {
            panic!("runner exploded");
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path();
    config(profile, "curator:\n  enabled: true\n  consolidate: true\n");
    seed_managed(profile, "alpha", "Alpha.");
    let runner = PanicRunner;
    let result = run_curator_review(
        profile,
        &CuratorRunOptions {
            dry_run: true,
            consolidate: Some(true),
        },
        Some(&runner),
    );
    assert_eq!(
        result.llm_meta.error.as_deref(),
        Some("review runner panicked")
    );
    assert!(result.report_dir.is_some());
}

struct RecordingSpawner {
    tasks: std::sync::Mutex<Vec<Box<dyn FnOnce() + Send + 'static>>>,
}

impl RecordingSpawner {
    fn new() -> Self {
        Self {
            tasks: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn pending(&self) -> usize {
        self.tasks.lock().unwrap().len()
    }

    fn run_all(&self) {
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap());
        for task in tasks {
            task();
        }
    }
}

impl CuratorBackgroundSpawner for RecordingSpawner {
    fn spawn(&self, name: &str, task: Box<dyn FnOnce() + Send + 'static>) {
        assert_eq!(name, "curator-review");
        self.tasks.lock().unwrap().push(task);
    }
}

#[test]
fn background_run_returns_after_auto_transitions_and_finishes_report_via_spawner() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path();
    config(
        profile,
        "curator:\n  enabled: true\n  consolidate: true\n  backup:\n    keep: 4\n",
    );
    for (name, body) in [
        ("alpha", "Alpha instructions."),
        ("beta", "Beta instructions."),
        ("existing", "Existing instructions."),
    ] {
        seed_managed(profile, name, body);
    }
    let spawner = RecordingSpawner::new();
    let result = run_curator_review_background(
        profile,
        &CuratorRunOptions {
            dry_run: false,
            consolidate: Some(true),
        },
        Some(std::sync::Arc::new(FakeConsolidationRunner)),
        &spawner,
    );
    assert!(result.background);
    assert_eq!(result.summary_so_far, "no changes");
    assert!(result.final_summary.is_empty());
    assert!(result.report_dir.is_none());
    assert!(result.snapshot.is_some());
    assert_eq!(spawner.pending(), 1);
    assert!(profile.join("skills/alpha/SKILL.md").is_file());
    assert!(!profile.join("skills/umbrella").exists());
    let state = hermes_tools::curator::load_state(profile);
    assert_eq!(state["run_count"], 1);
    assert_eq!(state["last_run_summary"], "auto: no changes");
    assert!(
        state.get("last_report_path").is_none_or(Value::is_null),
        "{state}"
    );

    spawner.run_all();
    assert!(profile.join("skills/umbrella/SKILL.md").is_file());
    assert!(profile.join("skills/.archive/alpha/SKILL.md").is_file());
    assert!(profile.join("skills/.archive/beta/SKILL.md").is_file());
    let state = hermes_tools::curator::load_state(profile);
    assert!(
        state["last_run_summary"]
            .as_str()
            .unwrap()
            .contains("llm: 2 consolidated"),
        "{state}"
    );
    let report_dir = state["last_report_path"].as_str().unwrap().to_owned();
    let payload: Value = serde_json::from_str(
        &std::fs::read_to_string(std::path::Path::new(&report_dir).join("run.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(payload["counts"]["consolidated_this_run"], 2);
    assert_eq!(payload["archived"], json!(["alpha", "beta"]));
}

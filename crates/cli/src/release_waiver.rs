//! Recorded release waivers (`scripts/releases/waiver.py` bounded).
//!
//! The workflow-graph classification (`leg` vs `needed` vs `aggregator` vs reusable `call`) is an
//! injectable [`WorkflowGraph`] seam so this module owns the pure waiver record, validation,
//! excuse/plan/apply state machine and release-note formatting without embedding workflow YAML.
//! GitHub tag reads and writes use an injectable [`GhRunner`].

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::release_metadata::{parse_attempt_ref, tag_record};

pub const COMPLETE: &str = "Stable release is green";
pub const GATES: [&str; 3] = [
    "All release acceptance checks pass",
    "All artifact publication succeeded",
    "Stable release is green",
];
pub const FAILED: [&str; 3] = ["failure", "timed_out", "cancelled"];
pub const PASSED: [&str; 3] = ["success", "skipped", "neutral"];
const KEYS: [&str; 9] = [
    "schema",
    "version",
    "attempt",
    "attemptRef",
    "runId",
    "runAttempt",
    "jobs",
    "reason",
    "waivedBy",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Leg,
    Aggregator,
    Needed,
    Call,
}

/// Injectable workflow-graph classification seam (`scripts/releases/workflow_jobs.py`).
pub trait WorkflowGraph: Send + Sync {
    /// Whether `job` is the caller itself or one of the jobs it runs.
    fn owns(&self, caller: &str, job: &str) -> bool;
    /// What `job` is in the run listing, or `None` when unknown.
    fn kind(&self, caller: &str, job: &str, listing: &BTreeSet<String>) -> Option<JobKind>;
    /// Whether a record (read without its run listing) can name `job` as a leg of `caller`.
    fn could_be_leg(&self, caller: &str, job: &str) -> bool;
}

#[derive(Clone, Copy, Debug)]
pub struct CallerShape {
    pub id: &'static str,
    pub name: &'static str,
    pub coverage: Option<&'static str>,
    pub groups: &'static [&'static str],
}

/// Fullmatch pattern for the `install-e2e` source-gate coverage groups.
pub const INSTALL_E2E_COVERAGE: &str =
    r"(?P<group>linux|macos|windows): .+ / (?:install & update|e2e|Hermes-Setup\.dmg)";

pub const WAIVABLE: [CallerShape; 9] = [
    CallerShape {
        id: "ci",
        name: "Full CI pipeline",
        coverage: None,
        groups: &[],
    },
    CallerShape {
        id: "nix",
        name: "nix",
        coverage: None,
        groups: &[],
    },
    CallerShape {
        id: "pm-bundle",
        name: "pm-bundle",
        coverage: None,
        groups: &[],
    },
    CallerShape {
        id: "termux-checks",
        name: "termux-checks",
        coverage: None,
        groups: &[],
    },
    CallerShape {
        id: "windows-live",
        name: "windows-live",
        coverage: None,
        groups: &[],
    },
    CallerShape {
        id: "install-e2e",
        name: "Install and update E2E",
        coverage: Some(INSTALL_E2E_COVERAGE),
        groups: &["linux", "macos", "windows"],
    },
    CallerShape {
        id: "bootstrap-version",
        name: "Bootstrap installer release identity",
        coverage: None,
        groups: &[],
    },
    CallerShape {
        id: "windows-packaged",
        name: "Windows signed-package acceptance",
        coverage: None,
        groups: &[],
    },
    CallerShape {
        id: "macos-packaged-arm64",
        name: "macOS arm64 signed-package acceptance",
        coverage: None,
        groups: &[],
    },
];

fn shape(caller: &str) -> Option<&'static CallerShape> {
    WAIVABLE.iter().find(|shape| shape.id == caller)
}

fn local_job<'a>(shape: &CallerShape, job: &'a str) -> &'a str {
    job.strip_prefix(&format!("{} / ", shape.name))
        .unwrap_or(job)
}

pub fn waiver_ref(attempt_ref: &str, index: u64) -> String {
    format!("waived-{attempt_ref}-{index}")
}

/// `waived-rc.<N>-vX.Y.Z-<k>` -> `(attempt_ref, k)`, or `None` for anything else.
pub fn parse_waiver_ref(reference: &str) -> Option<(String, u64)> {
    let captures = Regex::new(r"^waived-(rc\.[1-9][0-9]*-v[^/]+)-([1-9][0-9]*)$")
        .ok()?
        .captures(reference)?;
    let attempt = captures.get(1)?.as_str().to_owned();
    parse_attempt_ref(&attempt)?;
    let index = captures.get(2)?.as_str().parse::<u64>().ok()?;
    Some((attempt, index))
}

/// The waivable gate job that owns `job`, or `None`.
pub fn caller_of(job: &str, graph: &dyn WorkflowGraph) -> Option<&'static str> {
    WAIVABLE
        .iter()
        .find(|shape| graph.owns(shape.id, job))
        .map(|shape| shape.id)
}

/// The waivable gate job whose executed test leg `job` is in `listing`, or `None`.
pub fn leg_of(
    job: &str,
    listing: &BTreeSet<String>,
    graph: &dyn WorkflowGraph,
) -> Option<&'static str> {
    let caller = caller_of(job, graph)?;
    (graph.kind(caller, job, listing) == Some(JobKind::Leg)).then_some(caller)
}

fn is_failed(result: Option<&str>) -> bool {
    result.is_some_and(|result| FAILED.contains(&result))
}

fn is_passed(result: Option<&str>) -> bool {
    result.is_some_and(|result| PASSED.contains(&result))
}

/// Why the red `caller` stays blocking with `waived` legs read as passed, or `None`.
pub fn excuse(
    caller: &str,
    jobs: &BTreeMap<String, Option<String>>,
    waived: &BTreeSet<String>,
    graph: &dyn WorkflowGraph,
) -> Option<String> {
    let caller_shape = shape(caller)?;
    let listing: BTreeSet<String> = jobs.keys().cloned().collect();
    let mine: BTreeMap<&String, &Option<String>> = jobs
        .iter()
        .filter(|(name, _)| graph.owns(caller, name))
        .collect();
    let mut unknown: Vec<&str> = mine
        .iter()
        .filter(|(_, result)| !is_failed(result.as_deref()) && !is_passed(result.as_deref()))
        .map(|(name, _)| name.as_str())
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        return Some(format!(
            "jobs with no known conclusion: {}",
            unknown.join("; ")
        ));
    }
    let failed: BTreeSet<String> = mine
        .iter()
        .filter(|(_, result)| is_failed(result.as_deref()))
        .map(|(name, _)| (*name).clone())
        .collect();
    if failed.is_empty() {
        return Some(
            "no failed job is listed under it, so nothing shows what its red is".to_owned(),
        );
    }
    let mut kinds: BTreeMap<String, Option<JobKind>> = BTreeMap::new();
    for name in &failed {
        kinds.insert(name.clone(), graph.kind(caller, name, &listing));
    }
    let gates: BTreeSet<String> = kinds
        .iter()
        .filter(|(_, kind)| **kind == Some(JobKind::Aggregator))
        .map(|(name, _)| name.clone())
        .collect();
    let mut unread: Vec<String> = kinds
        .iter()
        .filter(|(name, kind)| {
            !((**kind == Some(JobKind::Leg) && waived.contains(*name)) || gates.contains(*name))
        })
        .map(|(name, _)| name.clone())
        .collect();
    unread.sort();
    if !unread.is_empty() {
        return Some(format!("a red no waiver names: {}", unread.join("; ")));
    }
    if failed.intersection(waived).next().is_none() {
        let gates_list: Vec<&str> = failed.iter().map(String::as_str).collect();
        return Some(format!(
            "only its aggregator is red ({}); no waived leg explains it",
            gates_list.join("; ")
        ));
    }
    if let Some(pattern) = caller_shape.coverage
        && !gates.is_empty()
    {
        let regex = Regex::new(&format!("^(?:{pattern})$")).expect("valid coverage regex");
        let mut passed: BTreeSet<String> = BTreeSet::new();
        for (name, result) in &mine {
            if result.as_deref() == Some("success")
                && let Some(captures) = regex.captures(local_job(caller_shape, name))
                && let Some(group) = captures.name("group")
            {
                passed.insert(group.as_str().to_owned());
            }
        }
        let lost: Vec<&str> = caller_shape
            .groups
            .iter()
            .copied()
            .filter(|group| !passed.contains(*group))
            .collect();
        if !lost.is_empty() {
            return Some(format!(
                "no {} source leg passed, so its gate's coverage is gone",
                lost.join(", ")
            ));
        }
    }
    None
}

/// `{gate job: [waived job names]}` for `names`, checked against the latest attempt's jobs.
pub fn plan(
    jobs: &BTreeMap<String, Option<String>>,
    names: &[String],
    graph: &dyn WorkflowGraph,
) -> Result<BTreeMap<String, Vec<String>>, String> {
    if names.is_empty() {
        return Err("name at least one failed test leg to waive (--job)".to_owned());
    }
    let listing: BTreeSet<String> = jobs.keys().cloned().collect();
    let mut covered: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for name in names {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(result) = jobs.get(name) else {
            return Err(format!(
                "no job named {name:?} in the run's latest attempt; give the exact job name"
            ));
        };
        if !is_failed(result.as_deref()) {
            let shown = result.as_deref().unwrap_or("not finished");
            return Err(format!(
                "{name:?} is {shown}; only a failed job can be waived"
            ));
        }
        let Some(caller) = leg_of(name, &listing, graph) else {
            let lanes: Vec<&str> = WAIVABLE.iter().map(|shape| shape.name).collect();
            return Err(format!(
                "{name:?} is not a test leg and cannot be waived. Only executed test legs of the test lanes ({}) can be: jobs nothing else waits on. Planners and other jobs a test needs, aggregators, builds, signing, staging, Docker and publication never can (an aggregator is excused with its legs). Fix it and rerun, or abandon the attempt.",
                lanes.join(", ")
            ));
        };
        covered
            .entry(caller.to_owned())
            .or_default()
            .push(name.clone());
    }
    for (caller, waived) in &covered {
        let waived_set: BTreeSet<String> = waived.iter().cloned().collect();
        let mut unnamed: Vec<String> = jobs
            .iter()
            .filter(|(name, result)| {
                is_failed(result.as_deref())
                    && leg_of(name, &listing, graph) == Some(caller.as_str())
                    && !waived_set.contains(*name)
            })
            .map(|(name, _)| name.clone())
            .collect();
        unnamed.sort();
        if !unnamed.is_empty() {
            let caller_name = shape(caller).map_or(caller.as_str(), |shape| shape.name);
            return Err(format!(
                "{caller_name} has other failed legs; waive them too or fix them: {}",
                unnamed.join("; ")
            ));
        }
        if let Some(reason) = excuse(caller, jobs, &waived_set, graph) {
            let caller_name = shape(caller).map_or(caller.as_str(), |shape| shape.name);
            return Err(format!("{caller_name} would still block: {reason}"));
        }
    }
    Ok(covered)
}

fn positive_int(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_u64)
        .is_some_and(|value| value >= 1)
        && value.is_some_and(Value::is_u64)
}

fn non_empty_text(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
}

fn could_be_leg(caller: &str, name: &Value, graph: &dyn WorkflowGraph) -> bool {
    name.as_str().is_some_and(|name| {
        caller_of(name, graph) == Some(caller) && graph.could_be_leg(caller, name)
    })
}

fn valid_jobs(jobs: Option<&Value>, graph: &dyn WorkflowGraph) -> bool {
    let Some(Value::Object(jobs)) = jobs else {
        return false;
    };
    !jobs.is_empty()
        && jobs.iter().all(|(caller, names)| {
            shape(caller).is_some()
                && names.as_array().is_some_and(|names| {
                    !names.is_empty() && names.iter().all(|name| could_be_leg(caller, name, graph))
                })
        })
}

/// A waiver record's exact shape for the attempt it must belong to.
pub fn validate(
    message: &Value,
    attempt_ref: &str,
    graph: &dyn WorkflowGraph,
) -> Result<Value, String> {
    let error = || format!("waiver for {attempt_ref} is invalid");
    let Some(object) = message.as_object() else {
        return Err(error());
    };
    let keys: BTreeSet<&str> = object.keys().map(String::as_str).collect();
    let expected: BTreeSet<&str> = KEYS.into_iter().collect();
    if keys != expected {
        return Err(error());
    }
    let parsed = parse_attempt_ref(attempt_ref).ok_or_else(error)?;
    let version = object.get("version").and_then(Value::as_str);
    let attempt = object.get("attempt").and_then(Value::as_u64);
    let schema_ok = object.get("schema").and_then(Value::as_i64) == Some(1)
        && version == Some(parsed.0.as_str())
        && attempt == Some(parsed.1)
        && object.get("attemptRef").and_then(Value::as_str) == Some(attempt_ref);
    if !schema_ok
        || !positive_int(object.get("runId"))
        || !positive_int(object.get("runAttempt"))
        || !non_empty_text(object.get("reason"))
        || !non_empty_text(object.get("waivedBy"))
        || !valid_jobs(object.get("jobs"), graph)
    {
        return Err(error());
    }
    Ok(message.clone())
}

/// Build and validate a waiver record.
#[allow(clippy::too_many_arguments)]
pub fn record(
    version: &str,
    attempt: u64,
    attempt_ref: &str,
    run_id: u64,
    run_attempt: u64,
    jobs: BTreeMap<String, Vec<String>>,
    reason: &str,
    waived_by: &str,
    graph: &dyn WorkflowGraph,
) -> Result<Value, String> {
    let jobs: Map<String, Value> = jobs
        .into_iter()
        .map(|(caller, names)| (caller, json!(names)))
        .collect();
    let value = json!({
        "schema": 1,
        "version": version,
        "attempt": attempt,
        "attemptRef": attempt_ref,
        "runId": run_id,
        "runAttempt": run_attempt,
        "jobs": Value::Object(jobs),
        "reason": reason,
        "waivedBy": waived_by,
    });
    validate(&value, attempt_ref, graph)
}

pub fn throw(error: impl Into<String>) -> String {
    error.into()
}

fn waived_by_run(waivers: &[Value], run_id: u64) -> BTreeMap<String, BTreeSet<String>> {
    let mut waived: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for entry in waivers {
        if entry.get("runId").and_then(Value::as_u64) != Some(run_id) {
            continue;
        }
        if let Some(jobs) = entry.get("jobs").and_then(Value::as_object) {
            for (caller, names) in jobs {
                if let Some(names) = names.as_array() {
                    let bucket = waived.entry(caller.clone()).or_default();
                    for name in names {
                        if let Some(name) = name.as_str() {
                            bucket.insert(name.to_owned());
                        }
                    }
                }
            }
        }
    }
    waived
}

/// `apply`: `needs` with each waived red test caller of this run read as passed, plus notes.
pub fn apply(
    needs: &BTreeMap<String, Value>,
    waivers: &[Value],
    run_id: u64,
    jobs: &BTreeMap<String, Option<String>>,
    graph: &dyn WorkflowGraph,
) -> (BTreeMap<String, Value>, Vec<String>) {
    let waived = waived_by_run(waivers, run_id);
    let mut excused = needs.clone();
    let mut notes = Vec::new();
    for (caller, names) in &waived {
        if shape(caller).is_none() {
            continue;
        }
        let Some(row) = needs.get(caller) else {
            continue;
        };
        let result = row.get("result").and_then(Value::as_str);
        if !is_failed(result) {
            continue;
        }
        if let Some(reason) = excuse(caller, jobs, names, graph) {
            notes.push(format!("{caller}: NOT waived, {reason}"));
            continue;
        }
        if let Some(object) = row.as_object() {
            let mut updated = object.clone();
            updated.insert("result".to_owned(), Value::String("success".to_owned()));
            excused.insert(caller.clone(), Value::Object(updated));
        }
        for entry in waivers {
            if entry.get("runId").and_then(Value::as_u64) != Some(run_id) {
                continue;
            }
            let Some(entry_jobs) = entry.get("jobs").and_then(Value::as_object) else {
                continue;
            };
            let Some(entry_names) = entry_jobs.get(caller).and_then(Value::as_array) else {
                continue;
            };
            let shown = entry_names
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("; ");
            let reason = entry.get("reason").and_then(Value::as_str).unwrap_or("");
            let waived_by = entry.get("waivedBy").and_then(Value::as_str).unwrap_or("");
            notes.push(format!(
                "{caller}: {} waived ({shown}): {reason}, waived by {waived_by}",
                result.unwrap_or("")
            ));
        }
    }
    (excused, notes)
}

/// A finished red run that is green but for waived tests.
pub fn waived_green(
    jobs: &BTreeMap<String, Option<String>>,
    waivers: &[Value],
    run_id: u64,
    graph: &dyn WorkflowGraph,
) -> bool {
    let waived = waived_by_run(waivers, run_id);
    let red: BTreeSet<String> = jobs
        .iter()
        .filter(|(_, result)| !is_passed(result.as_deref()))
        .map(|(name, _)| name.clone())
        .collect();
    if waived.is_empty() || red.is_empty() {
        return false;
    }
    if jobs.get(COMPLETE).and_then(Option::as_deref) != Some("success") {
        return false;
    }
    let mut callers: BTreeSet<Option<&'static str>> = BTreeSet::new();
    for name in &red {
        callers.insert(caller_of(name, graph));
    }
    if callers.contains(&None) {
        return false;
    }
    callers.into_iter().flatten().all(|caller| {
        excuse(
            caller,
            jobs,
            waived.get(caller).unwrap_or(&BTreeSet::new()),
            graph,
        )
        .is_none()
    })
}

/// The lines the published notes open with; empty when nothing was waived.
pub fn release_note(waivers: &[Value]) -> String {
    let mut lines = Vec::new();
    for waiver in waivers {
        let reason = waiver.get("reason").and_then(Value::as_str).unwrap_or("");
        let waived_by = waiver.get("waivedBy").and_then(Value::as_str).unwrap_or("");
        if let Some(jobs) = waiver.get("jobs").and_then(Value::as_object) {
            for names in jobs.values() {
                if let Some(names) = names.as_array() {
                    for name in names.iter().filter_map(Value::as_str) {
                        lines.push(format!(
                            "> Published with waived test: `{name}` ({reason}, waived by @{waived_by})"
                        ));
                    }
                }
            }
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    let mut prefixed = vec!["> [!NOTE]".to_owned()];
    prefixed.extend(lines);
    prefixed.join("\n")
}

/// Injectable GitHub CLI runner seam for waiver reads.
pub trait GhRunner: Send + Sync {
    fn run(&self, args: &[String]) -> Result<String, String>;
}

/// `read`: every waiver recorded on `claim_tag`, read through the injected GitHub runner.
pub fn read_waivers(
    repository: &str,
    claim_tag: &str,
    commit: &str,
    runner: &dyn GhRunner,
    graph: &dyn WorkflowGraph,
) -> Result<Vec<Value>, String> {
    let prefix = format!("waived-{claim_tag}-");
    let refs_output = runner.run(&[
        "api".to_owned(),
        format!("repos/{repository}/git/matching-refs/tags/{prefix}"),
    ])?;
    let refs: Value = serde_json::from_str(if refs_output.trim().is_empty() {
        "[]"
    } else {
        &refs_output
    })
    .map_err(|error| error.to_string())?;
    let mut waivers = Vec::new();
    for row in refs.as_array().into_iter().flatten() {
        let reference = row.get("ref").and_then(Value::as_str).unwrap_or("");
        let name = reference.strip_prefix("refs/tags/").unwrap_or(reference);
        if parse_waiver_ref(name)
            .map(|(attempt, _)| attempt)
            .as_deref()
            != Some(claim_tag)
        {
            continue;
        }
        let object = row.get("object").cloned().unwrap_or(Value::Null);
        if object.get("type").and_then(Value::as_str) != Some("tag") {
            return Err(format!("{name} must be an annotated tag"));
        }
        let sha = object.get("sha").and_then(Value::as_str).unwrap_or("");
        let tag_output = runner.run(&[
            "api".to_owned(),
            format!("repos/{repository}/git/tags/{sha}"),
        ])?;
        let tag: Value = serde_json::from_str(&tag_output).map_err(|error| error.to_string())?;
        let target = tag.get("object").cloned().unwrap_or(Value::Null);
        if tag.get("tag").and_then(Value::as_str) != Some(name)
            || target.get("type").and_then(Value::as_str) != Some("commit")
            || target.get("sha").and_then(Value::as_str) != Some(commit)
        {
            return Err(format!("{name} does not point at {claim_tag}'s commit"));
        }
        let message = tag.get("message").and_then(Value::as_str).unwrap_or("");
        let record = tag_record(message).map_err(|error| error.to_string())?;
        waivers.push(validate(&record, claim_tag, graph)?);
    }
    Ok(waivers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct TestGraph {
        kinds: BTreeMap<String, (String, JobKind)>,
    }

    impl TestGraph {
        fn new(entries: &[(&str, JobKind)]) -> Self {
            Self {
                kinds: entries
                    .iter()
                    .map(|(name, kind)| ((*name).to_owned(), ((*name).to_owned(), *kind)))
                    .collect(),
            }
        }
        fn with_owned(entries: &[(&str, &str, JobKind)]) -> Self {
            Self {
                kinds: entries
                    .iter()
                    .map(|(name, caller, kind)| ((*name).to_owned(), ((*caller).to_owned(), *kind)))
                    .collect(),
            }
        }
    }

    impl WorkflowGraph for TestGraph {
        fn owns(&self, caller: &str, job: &str) -> bool {
            job == caller
                || self
                    .kinds
                    .get(job)
                    .is_some_and(|(owner, _)| owner == caller)
        }
        fn kind(&self, _caller: &str, job: &str, _listing: &BTreeSet<String>) -> Option<JobKind> {
            self.kinds.get(job).map(|(_, kind)| *kind)
        }
        fn could_be_leg(&self, _caller: &str, job: &str) -> bool {
            self.kinds
                .get(job)
                .is_some_and(|(_, kind)| *kind == JobKind::Leg)
        }
    }

    fn jobs(entries: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
        entries
            .iter()
            .map(|(name, result)| ((*name).to_owned(), result.map(str::to_owned)))
            .collect()
    }

    #[test]
    fn waiver_refs_records_and_shape_validation() {
        assert_eq!(waiver_ref("rc.2-v0.19.0", 1), "waived-rc.2-v0.19.0-1");
        assert_eq!(
            parse_waiver_ref("waived-rc.2-v0.19.0-3"),
            Some(("rc.2-v0.19.0".to_owned(), 3))
        );
        assert_eq!(parse_waiver_ref("waived-rc.0-v0.19.0-1"), None);
        assert_eq!(parse_waiver_ref("waived-rc.2-v0.19.0-0"), None);
        assert_eq!(parse_waiver_ref("other"), None);
        let graph = TestGraph::with_owned(&[
            ("Full CI pipeline / test", "ci", JobKind::Leg),
            ("Full CI pipeline / plan", "ci", JobKind::Needed),
            ("Full CI pipeline / gate", "ci", JobKind::Aggregator),
        ]);
        let record = record(
            "0.19.0",
            2,
            "rc.2-v0.19.0",
            12345,
            1,
            BTreeMap::from([("ci".to_owned(), vec!["Full CI pipeline / test".to_owned()])]),
            "flaky network",
            "maintainer",
            &graph,
        )
        .unwrap();
        assert_eq!(record["schema"], 1);
        assert_eq!(validate(&record, "rc.2-v0.19.0", &graph).unwrap(), record);
        assert!(validate(&record, "rc.3-v0.19.0", &graph).is_err());
        let mut wrong_keys = record.clone();
        wrong_keys["extra"] = json!(true);
        assert!(validate(&wrong_keys, "rc.2-v0.19.0", &graph).is_err());
        let mut not_leg = record.clone();
        not_leg["jobs"]["ci"] = json!(["Full CI pipeline / plan"]);
        assert!(validate(&not_leg, "rc.2-v0.19.0", &graph).is_err());
        let mut empty_reason = record.clone();
        empty_reason["reason"] = json!("  ");
        assert!(validate(&empty_reason, "rc.2-v0.19.0", &graph).is_err());
    }

    #[test]
    fn excuse_covers_legs_aggregators_unknowns_and_coverage_groups() {
        let graph = TestGraph::with_owned(&[
            ("ci / test", "ci", JobKind::Leg),
            ("ci / gate", "ci", JobKind::Aggregator),
            ("ci / plan", "ci", JobKind::Needed),
            ("ci / other", "ci", JobKind::Leg),
            (
                "Install and update E2E / linux: src / e2e",
                "install-e2e",
                JobKind::Leg,
            ),
            (
                "Install and update E2E / linux: src / install & update",
                "install-e2e",
                JobKind::Leg,
            ),
            (
                "Install and update E2E / windows: src / e2e",
                "install-e2e",
                JobKind::Leg,
            ),
            (
                "Install and update E2E / macos: src / e2e",
                "install-e2e",
                JobKind::Leg,
            ),
            (
                "Install and update E2E / gate",
                "install-e2e",
                JobKind::Aggregator,
            ),
        ]);
        let waived: BTreeSet<String> = ["ci / test".to_owned()].into_iter().collect();
        let clean = jobs(&[
            ("ci / test", Some("failure")),
            ("ci / gate", Some("failure")),
        ]);
        assert_eq!(excuse("ci", &clean, &waived, &graph), None);
        let unread = jobs(&[
            ("ci / test", Some("failure")),
            ("ci / plan", Some("failure")),
        ]);
        assert_eq!(
            excuse("ci", &unread, &waived, &graph).unwrap(),
            "a red no waiver names: ci / plan"
        );
        let unknown = jobs(&[
            ("ci / test", Some("failure")),
            ("ci / other", Some("weird")),
        ]);
        assert!(
            excuse("ci", &unknown, &waived, &graph)
                .unwrap()
                .starts_with("jobs with no known conclusion")
        );
        let only_gate = jobs(&[("ci / gate", Some("failure"))]);
        assert!(
            excuse("ci", &only_gate, &BTreeSet::new(), &graph)
                .unwrap()
                .contains("only its aggregator is red")
        );
        let no_failed = jobs(&[("ci / test", Some("success"))]);
        assert!(excuse("ci", &no_failed, &waived, &graph).is_some());

        let e2e_waived: BTreeSet<String> = ["Install and update E2E / linux: src / e2e".to_owned()]
            .into_iter()
            .collect();
        let missing_windows = jobs(&[
            ("Install and update E2E / linux: src / e2e", Some("failure")),
            ("Install and update E2E / gate", Some("failure")),
        ]);
        let reason = excuse("install-e2e", &missing_windows, &e2e_waived, &graph).unwrap();
        assert!(
            reason.contains("no linux, macos, windows source leg passed"),
            "{reason}"
        );
        let covered = jobs(&[
            ("Install and update E2E / linux: src / e2e", Some("failure")),
            (
                "Install and update E2E / linux: src / install & update",
                Some("success"),
            ),
            (
                "Install and update E2E / windows: src / e2e",
                Some("success"),
            ),
            ("Install and update E2E / macos: src / e2e", Some("success")),
            ("Install and update E2E / gate", Some("failure")),
        ]);
        assert_eq!(excuse("install-e2e", &covered, &e2e_waived, &graph), None);
        let passed_leg = jobs(&[(
            "Install and update E2E / windows: src / e2e",
            Some("success"),
        )]);
        assert!(excuse("install-e2e", &passed_leg, &e2e_waived, &graph).is_some());
    }

    #[test]
    fn plan_requires_all_failed_legs_and_apply_rewrites_needs() {
        let graph = TestGraph::with_owned(&[
            ("ci / t1", "ci", JobKind::Leg),
            ("ci / t2", "ci", JobKind::Leg),
            ("ci / gate", "ci", JobKind::Aggregator),
            ("nix / check", "nix", JobKind::Leg),
            ("nix / gate", "nix", JobKind::Aggregator),
        ]);
        let latest = jobs(&[
            ("ci / t1", Some("failure")),
            ("ci / t2", Some("failure")),
            ("ci / gate", Some("failure")),
            ("nix / check", Some("success")),
            ("nix / gate", Some("success")),
        ]);
        assert!(plan(&latest, &[], &graph).is_err());
        let error = plan(&latest, &["nix / check".to_owned()], &graph).unwrap_err();
        assert!(error.contains("is success; only a failed job can be waived"));
        let error = plan(&latest, &["ci / gate".to_owned()], &graph).unwrap_err();
        assert!(error.contains("is not a test leg and cannot be waived"));
        let error = plan(&latest, &["ci / t1".to_owned()], &graph).unwrap_err();
        assert!(error.contains("Full CI pipeline has other failed legs"));
        let covered = plan(
            &latest,
            &["ci / t1".to_owned(), "ci / t2".to_owned()],
            &graph,
        )
        .unwrap();
        assert_eq!(covered["ci"], vec!["ci / t1", "ci / t2"]);

        let waiver = record(
            "0.19.0",
            1,
            "rc.1-v0.19.0",
            77,
            1,
            covered,
            "flaky",
            "alice",
            &graph,
        )
        .unwrap();
        let mut needs = BTreeMap::new();
        needs.insert("ci".to_owned(), json!({"result": "failure"}));
        needs.insert("nix".to_owned(), json!({"result": "success"}));
        let (excused, notes) = apply(&needs, std::slice::from_ref(&waiver), 77, &latest, &graph);
        assert_eq!(excused["ci"]["result"], "success");
        assert_eq!(excused["nix"]["result"], "success");
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("ci: failure waived (ci / t1; ci / t2): flaky, waived by alice"));
        let (not_for_other_run, notes) =
            apply(&needs, std::slice::from_ref(&waiver), 78, &latest, &graph);
        assert_eq!(not_for_other_run["ci"]["result"], "failure");
        assert!(notes.is_empty());
        // A later red sibling makes the old waiver not excuse the caller.
        let mut red_sibling = latest.clone();
        red_sibling.insert("ci / t2".to_owned(), Some("failure".to_owned()));
        let partial = record(
            "0.19.0",
            1,
            "rc.1-v0.19.0",
            77,
            1,
            BTreeMap::from([("ci".to_owned(), vec!["ci / t1".to_owned()])]),
            "flaky",
            "alice",
            &graph,
        )
        .unwrap();
        let (still_red, notes) = apply(&needs, &[partial], 77, &red_sibling, &graph);
        assert_eq!(still_red["ci"]["result"], "failure");
        assert!(notes.iter().any(|note| note.contains("NOT waived")));
    }

    #[test]
    fn waived_green_release_note_and_github_read_seam() {
        let graph = TestGraph::with_owned(&[
            ("ci / test", "ci", JobKind::Leg),
            ("ci / gate", "ci", JobKind::Aggregator),
            ("Stable release is green", "ci", JobKind::Aggregator),
        ]);
        let waiver = record(
            "0.19.0",
            1,
            "rc.1-v0.19.0",
            9,
            1,
            BTreeMap::from([("ci".to_owned(), vec!["ci / test".to_owned()])]),
            "flaky",
            "alice",
            &graph,
        )
        .unwrap();
        let green_jobs = jobs(&[
            ("ci / test", Some("failure")),
            ("ci / gate", Some("failure")),
            ("Stable release is green", Some("success")),
        ]);
        assert!(waived_green(
            &green_jobs,
            std::slice::from_ref(&waiver),
            9,
            &graph
        ));
        assert!(!waived_green(
            &green_jobs,
            std::slice::from_ref(&waiver),
            10,
            &graph
        ));
        let mut red_complete = green_jobs.clone();
        red_complete.insert(
            "Stable release is green".to_owned(),
            Some("failure".to_owned()),
        );
        assert!(!waived_green(
            &red_complete,
            std::slice::from_ref(&waiver),
            9,
            &graph
        ));
        assert_eq!(
            release_note(std::slice::from_ref(&waiver)),
            "> [!NOTE]\n> Published with waived test: `ci / test` (flaky, waived by @alice)"
        );
        assert_eq!(release_note(&[]), "");

        struct FakeGh {
            responses: Mutex<Vec<String>>,
        }
        impl GhRunner for FakeGh {
            fn run(&self, args: &[String]) -> Result<String, String> {
                assert!(args.first().map(String::as_str) == Some("api"));
                Ok(self.responses.lock().unwrap().remove(0))
            }
        }
        let tag = json!({
            "tag": "waived-rc.1-v0.19.0-1",
            "object": {"type": "commit", "sha": "abcdef1234567890abcdef1234567890abcdef12"},
            "message": "signed body\n-----BEGIN PGP SIGNATURE-----\n..."
        });
        let _ = tag;
        let fake = FakeGh {
            responses: Mutex::from(vec![
                json!([{
                    "ref": "refs/tags/waived-rc.1-v0.19.0-1",
                    "object": {"type": "tag", "sha": "tagsha"}
                }])
                .to_string(),
                json!({
                    "tag": "waived-rc.1-v0.19.0-1",
                    "object": {"type": "commit", "sha": "abcdef1234567890abcdef1234567890abcdef12"},
                    "message": format!("{}\n-----BEGIN PGP SIGNATURE-----\n...", waiver)
                })
                .to_string(),
            ]),
        };
        let read = read_waivers(
            "NousResearch/hermes-agent",
            "rc.1-v0.19.0",
            "abcdef1234567890abcdef1234567890abcdef12",
            &fake,
            &graph,
        )
        .unwrap();
        assert_eq!(read, vec![waiver]);
        let lightweight = FakeGh {
            responses: Mutex::from(vec![
                json!([{
                    "ref": "refs/tags/waived-rc.1-v0.19.0-1",
                    "object": {"type": "commit", "sha": "tagsha"}
                }])
                .to_string(),
            ]),
        };
        let error = read_waivers(
            "NousResearch/hermes-agent",
            "rc.1-v0.19.0",
            "abcdef1234567890abcdef1234567890abcdef12",
            &lightweight,
            &graph,
        )
        .unwrap_err();
        assert!(error.contains("must be an annotated tag"));
    }
}

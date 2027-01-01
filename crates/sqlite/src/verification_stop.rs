//! Turn-end verification guard for coding edits (bounded port of
//! `agent/verification_stop.py`).
//!
//! Policy-only: it never runs checks itself. The passive verification ledger is turned into a
//! bounded synthetic follow-up when the model tries to finish right after editing code without
//! fresh passing verification evidence.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::verification_evidence::{
    ProjectFacts, VerificationStatus, last_unattributed_run, project_facts, verification_status,
};

const MAX_CHANGED_PATHS_IN_NUDGE: usize = 8;
const MAX_STATUS_SUMMARY_CHARS: usize = 1200;
const MAX_UNATTRIBUTED_COMMAND_CHARS: usize = 200;
/// Default bound on verification-stop nudges per turn (`max_attempts=2`).
pub const MAX_VERIFY_ON_STOP_NUDGES: usize = 2;

const NON_CODE_VERIFY_EXTENSIONS: [&str; 12] = [
    "md", "markdown", "mdx", "rst", "txt", "text", "adoc", "asciidoc", "org", "log", "csv", "tsv",
];
const NON_CODE_VERIFY_FILENAMES: [&str; 7] = [
    "license",
    "licence",
    "notice",
    "authors",
    "contributors",
    "changelog",
    "codeowners",
];

const UNATTRIBUTED_RUN_WARNING: &str = " Your last check run (`{command}`) did not count: the shell could not tell the check's own exit status apart from the commands around it. Run the check directly; if you pipe it, keep the check as the first command in the pipeline. The terminal already truncates long output and spills the rest to a file.";

/// Upstream `_is_non_code_path`: documentation/prose paths carry no verifiable runtime behavior.
pub fn is_non_code_path(raw: &str) -> bool {
    let path = Path::new(raw);
    if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
        let suffix = extension.to_ascii_lowercase();
        return NON_CODE_VERIFY_EXTENSIONS.contains(&suffix.as_str());
    }
    path.file_name()
        .and_then(|value| value.to_str())
        .map(|name| NON_CODE_VERIFY_FILENAMES.contains(&name.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

fn resolve_dir(path: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(path) {
        return resolved;
    }
    let mut cursor = path;
    while let Some(parent) = cursor.parent() {
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(resolved) = fs::canonicalize(parent) {
            if let Ok(tail) = path.strip_prefix(parent) {
                return resolved.join(tail);
            }
            break;
        }
        cursor = parent;
    }
    path.to_path_buf()
}

/// Distinct resolved directories (a file's parent) for the edited paths, in order.
fn candidate_cwds(paths: &[String]) -> Vec<PathBuf> {
    let mut seen: Vec<PathBuf> = Vec::new();
    for raw in paths.iter().filter(|path| !path.is_empty()) {
        let path = PathBuf::from(raw);
        let candidate = if path.is_dir() {
            path
        } else {
            let Some(parent) = path.parent() else {
                continue;
            };
            parent.to_path_buf()
        };
        let resolved = resolve_dir(&candidate);
        if !seen.contains(&resolved) {
            seen.push(resolved);
        }
    }
    seen
}

fn verification_snapshot(
    profile: &Path,
    session_id: &str,
    changed_paths: &[String],
) -> Option<(VerificationStatus, ProjectFacts)> {
    let mut first_snapshot: Option<(VerificationStatus, ProjectFacts)> = None;
    for cwd in candidate_cwds(changed_paths) {
        let Some(facts) = project_facts(&cwd) else {
            continue;
        };
        let status = verification_status(profile, session_id, &cwd);
        if first_snapshot.is_none() {
            first_snapshot = Some((status.clone(), facts.clone()));
        }
        if status.status != "passed" {
            return Some((status, facts));
        }
    }
    first_snapshot
}

fn elide(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = chars[..keep].iter().collect();
    out.push('…');
    out
}

fn format_changed_paths(paths: &[String]) -> String {
    let mut lines: Vec<String> = paths
        .iter()
        .take(MAX_CHANGED_PATHS_IN_NUDGE)
        .map(|path| format!("- `{path}`"))
        .collect();
    if paths.len() > MAX_CHANGED_PATHS_IN_NUDGE {
        lines.push(format!(
            "- ... and {} more",
            paths.len() - MAX_CHANGED_PATHS_IN_NUDGE
        ));
    }
    lines.join("\n")
}

fn read_text(root: &Path, name: &str) -> Option<String> {
    let text = fs::read_to_string(root.join(name)).ok()?;
    Some(text.trim_start_matches('\u{feff}').to_owned())
}

fn detect_recipe_has_start(root: &Path) -> bool {
    // package.json wins the detection order: its node recipe start comes only from dev/start.
    if let Some(package) = read_text(root, "package.json")
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
    {
        return package
            .get("scripts")
            .and_then(Value::as_object)
            .is_some_and(|scripts| {
                ["dev", "start"].iter().any(|name| {
                    scripts
                        .get(*name)
                        .and_then(Value::as_str)
                        .is_some_and(|command| !command.trim().is_empty())
                })
            });
    }
    let pyproject = read_text(root, "pyproject.toml");
    let requirements = read_text(root, "requirements.txt");
    let manage_py = root.join("manage.py").exists();
    if pyproject.is_some() || requirements.is_some() || manage_py || root.join("setup.py").exists()
    {
        let lower = format!(
            "{}\n{}",
            pyproject.unwrap_or_default(),
            requirements.unwrap_or_default()
        )
        .to_ascii_lowercase();
        return manage_py
            || lower.contains("django")
            || lower.contains("fastapi")
            || lower.contains("uvicorn")
            || lower.contains("flask");
    }
    if root.join("go.mod").exists() {
        return root.join("main.go").exists();
    }
    if root.join("Cargo.toml").exists() {
        return root.join("src").join("main.rs").exists();
    }
    if root.join("pom.xml").exists()
        || root.join("build.gradle").exists()
        || root.join("build.gradle.kts").exists()
    {
        return false;
    }
    if let Some(makefile) = read_text(root, "Makefile") {
        let targets: Vec<&str> = makefile
            .lines()
            .filter_map(|line| {
                let (name, rest) = line.split_once(':')?;
                if name.is_empty()
                    || !name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
                {
                    return None;
                }
                (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(name)
            })
            .collect();
        return ["run", "start", "serve", "dev"]
            .iter()
            .any(|phase| targets.contains(phase));
    }
    [
        "docker-compose.yml",
        "docker-compose.yaml",
        "compose.yml",
        "compose.yaml",
    ]
    .iter()
    .any(|name| root.join(name).exists())
}

/// Upstream `_workspace_has_runnable_recipe`: a saved manifest or a statically detected recipe
/// with a start command. Fail-silent and cheap; it only decorates the nudge text.
pub fn workspace_has_runnable_recipe(root: &Path) -> bool {
    if root.join(".hermes").join("environment.json").is_file() {
        return true;
    }
    detect_recipe_has_start(root)
}

fn status_detail(status: &VerificationStatus) -> String {
    let state = if status.status.is_empty() {
        "unverified".to_owned()
    } else {
        status.status.clone()
    };
    let Some(evidence) = status.evidence.as_ref().filter(|value| value.is_object()) else {
        return state;
    };
    let command = evidence
        .get("canonical_command")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            evidence
                .get("command")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        });
    let summary = evidence
        .get("output_summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut parts = vec![state];
    if let Some(command) = command {
        parts.push(format!("last command `{command}`"));
    }
    if let Some(summary) = summary {
        parts.push(format!(
            "last output:\n{}",
            elide(summary, MAX_STATUS_SUMMARY_CHARS)
        ));
    }
    parts.join("\n")
}

/// Upstream `build_verify_on_stop_nudge`: return a synthetic follow-up when edited code lacks
/// fresh verification evidence. `max_attempts` defaults to [`MAX_VERIFY_ON_STOP_NUDGES`] when
/// callers pass 0 (use a positive bound to disable earlier).
pub fn build_verify_on_stop_nudge(
    profile: &Path,
    session_id: Option<&str>,
    changed_paths: &[String],
    attempts: usize,
    max_attempts: usize,
) -> Option<String> {
    let max_attempts = if max_attempts == 0 {
        MAX_VERIFY_ON_STOP_NUDGES
    } else {
        max_attempts
    };
    let changed: BTreeSet<String> = changed_paths
        .iter()
        .filter(|path| !path.is_empty() && !is_non_code_path(path))
        .cloned()
        .collect();
    if changed.is_empty() || attempts >= max_attempts {
        return None;
    }
    let paths: Vec<String> = changed.into_iter().collect();
    let session_id = session_id.unwrap_or("");
    let (status, facts) = verification_snapshot(profile, session_id, &paths)?;
    if status.status == "passed" {
        return None;
    }
    let unattributed = last_unattributed_run(
        status.session_id.as_deref().unwrap_or(session_id),
        status.root.as_deref(),
        status
            .evidence
            .as_ref()
            .and_then(|evidence| evidence.get("created_at"))
            .and_then(Value::as_str),
    );
    let run_warning = unattributed
        .map(|command| {
            UNATTRIBUTED_RUN_WARNING.replace(
                "{command}",
                &elide(&command, MAX_UNATTRIBUTED_COMMAND_CHARS),
            )
        })
        .unwrap_or_default();
    let verify_commands: Vec<&str> = facts
        .verify_commands
        .iter()
        .map(|command| command.trim())
        .filter(|command| !command.is_empty())
        .collect();
    let has_recipe = workspace_has_runnable_recipe(&facts.root);
    let command_instruction = if !verify_commands.is_empty() {
        let mut commands: Vec<String> = verify_commands
            .iter()
            .take(3)
            .map(|command| format!("`{command}`"))
            .collect();
        if verify_commands.len() > 3 {
            commands.push("...".to_owned());
        }
        let mut instruction = format!(
            "Run the relevant verification command now ({}), read any failure, repair the code, and summarize what passed.",
            commands.join(", ")
        );
        if has_recipe {
            instruction.push_str(
                " For a full check including a runtime boot (build + test + start + readiness), prefer `hermes verify --json` — a passing run records verification evidence for this workspace.",
            );
        }
        instruction
    } else if has_recipe {
        "No canonical test/lint/build command was detected, but the project has a runnable verification recipe. Run `hermes verify --json` (detect -> build -> test -> boot -> readiness poll); a passing run records verification evidence for this workspace. Read any failure, repair the code, and summarize what passed.".to_owned()
    } else {
        let temp_dir =
            fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        format!(
            "No canonical test/lint/build command was detected. Create a focused temporary verification script under `{}` using an OS-safe `tempfile` path with a `hermes-verify-` filename prefix, run it against the changed behavior, clean it up when possible, and summarize it explicitly as ad-hoc verification rather than suite green.",
            temp_dir.display()
        )
    };
    Some(format!(
        "[System: You edited code in this turn, but the workspace does not have fresh passing verification evidence yet.\n\nVerification status: {}\n\nChanged paths:\n{}\n\n{command_instruction}{run_warning} If verification is not possible, explain the concrete blocker instead of claiming the work is fully verified.]",
        status_detail(&status),
        format_changed_paths(&paths),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verification_evidence::{
        mark_workspace_edited, record_terminal_result, record_verify_run,
    };

    fn node_project(root: &Path) {
        fs::create_dir_all(root).unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"scripts":{"test":"vitest","lint":"eslint .","dev":"vite"}}"#,
        )
        .unwrap();
        fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
    }

    fn profile_with_ledger(enabled: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.yaml"),
            format!("agent:\n  verify_on_stop: {enabled}\n"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn auto_surface_enablement_and_prose_filtering() {
        assert!(crate::verification_evidence::parse_verify_on_stop_token(
            "auto", false
        ));
        assert!(!crate::verification_evidence::parse_verify_on_stop_token(
            "auto", true
        ));
        assert!(crate::verification_evidence::parse_verify_on_stop_token(
            "TRUE", false
        ));
        assert!(!crate::verification_evidence::parse_verify_on_stop_token(
            "bogus", false
        ));
        assert!(
            crate::verification_evidence::surface_is_messaging_for("telegram", ""),
            "messaging platform is a messaging surface"
        );
        assert!(
            !crate::verification_evidence::surface_is_messaging_for("", "cli"),
            "cli stays a non-messaging surface"
        );
        assert!(
            !crate::verification_evidence::surface_is_messaging_for("api_server", "cli"),
            "api_server is non-messaging"
        );
        let profile = tempfile::tempdir().unwrap();
        fs::write(
            profile.path().join("config.yaml"),
            "agent:\n  verify_on_stop: bogus\n",
        )
        .unwrap();
        assert!(!crate::verification_evidence::verify_on_stop_enabled(
            profile.path()
        ));
        fs::write(
            profile.path().join("config.yaml"),
            "agent:\n  verify_on_stop: true\n",
        )
        .unwrap();
        assert!(crate::verification_evidence::verify_on_stop_enabled(
            profile.path()
        ));
        assert!(is_non_code_path("README.md"));
        assert!(is_non_code_path("docs/guide.rst"));
        assert!(is_non_code_path("LICENSE"));
        assert!(!is_non_code_path("src/app.ts"));
        assert!(!is_non_code_path("Cargo.toml"));
    }

    #[test]
    fn nudge_names_commands_recipe_changed_paths_and_is_bounded() {
        let profile_dir = profile_with_ledger(true);
        let profile = profile_dir.path();
        let project = tempfile::tempdir().unwrap();
        node_project(project.path());
        let changed = project.path().join("src/app.ts");
        let changed = changed.to_string_lossy().into_owned();
        mark_workspace_edited(
            profile,
            "s1",
            project.path(),
            std::slice::from_ref(&changed),
        )
        .unwrap();
        let nudge =
            build_verify_on_stop_nudge(profile, Some("s1"), std::slice::from_ref(&changed), 0, 2)
                .unwrap();
        assert!(nudge.contains("pnpm run test"), "{nudge}");
        assert!(nudge.contains("hermes verify --json"), "{nudge}");
        assert!(nudge.contains(&changed), "{nudge}");
        assert!(nudge.contains("unverified"), "{nudge}");
        // Attempts bound the guard.
        assert!(
            build_verify_on_stop_nudge(profile, Some("s1"), std::slice::from_ref(&changed), 2, 2)
                .is_none()
        );
        // Prose-only changes never trip the nudge; mixed docs + code keep only code.
        let readme = project
            .path()
            .join("README.md")
            .to_string_lossy()
            .into_owned();
        assert!(
            build_verify_on_stop_nudge(profile, Some("s1"), std::slice::from_ref(&readme), 0, 2)
                .is_none()
        );
        let mixed = build_verify_on_stop_nudge(
            profile,
            Some("s1"),
            &[readme.clone(), changed.clone()],
            0,
            2,
        )
        .unwrap();
        assert!(mixed.contains(&changed), "{mixed}");
        assert!(!mixed.contains(&readme), "{mixed}");
    }

    #[test]
    fn nudge_checks_all_edited_workspaces_and_clears_after_verify() {
        let profile_dir = profile_with_ledger(true);
        let profile = profile_dir.path();
        let project_a = tempfile::tempdir().unwrap();
        let project_b = tempfile::tempdir().unwrap();
        node_project(project_a.path());
        node_project(project_b.path());
        record_terminal_result(
            profile,
            "pnpm test",
            project_a.path(),
            "s1",
            0,
            "green",
            None,
        )
        .unwrap();
        let changed_a = project_a.path().join("src/app.ts");
        let changed_b = project_b.path().join("src/app.ts");
        let changed_a = changed_a.to_string_lossy().into_owned();
        let changed_b = changed_b.to_string_lossy().into_owned();
        mark_workspace_edited(
            profile,
            "s1",
            project_b.path(),
            std::slice::from_ref(&changed_b),
        )
        .unwrap();
        let nudge = build_verify_on_stop_nudge(
            profile,
            Some("s1"),
            &[changed_a.clone(), changed_b.clone()],
            0,
            2,
        )
        .unwrap();
        assert!(nudge.contains(&changed_b), "{nudge}");
        // A full passing `hermes verify` satisfies the guard for the editing session.
        record_verify_run(profile, project_b.path(), "default", true, "full", "ok").unwrap();
        assert!(build_verify_on_stop_nudge(profile, Some("s1"), &[changed_b], 0, 2).is_none());
    }

    #[test]
    fn nudge_warns_only_for_an_unattributed_run_and_no_suite_uses_canonical_temp() {
        let profile_dir = profile_with_ledger(true);
        let profile = profile_dir.path();
        let project = tempfile::tempdir().unwrap();
        node_project(project.path());
        let changed = project.path().join("src/app.ts");
        let changed = changed.to_string_lossy().into_owned();
        mark_workspace_edited(
            profile,
            "s1",
            project.path(),
            std::slice::from_ref(&changed),
        )
        .unwrap();
        let no_run =
            build_verify_on_stop_nudge(profile, Some("s1"), std::slice::from_ref(&changed), 0, 2)
                .unwrap();
        assert!(!no_run.contains("did not count"), "{no_run}");
        // Masking the exit status records the hidden-status run without evidence.
        record_terminal_result(
            profile,
            "pnpm test || true",
            project.path(),
            "s1",
            0,
            "",
            None,
        );
        let hidden =
            build_verify_on_stop_nudge(profile, Some("s1"), std::slice::from_ref(&changed), 0, 2)
                .unwrap();
        assert!(
            hidden.contains("Your last check run (`pnpm test || true`) did not count"),
            "{hidden}"
        );
        // A scored pipeline run clears the warning and satisfies the guard.
        record_terminal_result(
            profile,
            "pnpm test 2>&1 | tail -5",
            project.path(),
            "s1",
            0,
            "ok",
            Some(&[0, 0]),
        )
        .unwrap();
        assert!(build_verify_on_stop_nudge(profile, Some("s1"), &[changed], 0, 2).is_none());

        // No canonical suite and no recipe: the ad-hoc hint points at the canonical temp dir.
        let plain = tempfile::tempdir().unwrap();
        fs::write(plain.path().join("package.json"), "{}").unwrap();
        let plain_changed = plain
            .path()
            .join("src/app.ts")
            .to_string_lossy()
            .into_owned();
        mark_workspace_edited(
            profile,
            "s2",
            plain.path(),
            std::slice::from_ref(&plain_changed),
        )
        .unwrap();
        let nudge = build_verify_on_stop_nudge(
            profile,
            Some("s2"),
            std::slice::from_ref(&plain_changed),
            0,
            2,
        )
        .unwrap();
        assert!(!nudge.contains("hermes verify"), "{nudge}");
        let canonical_temp =
            fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        assert!(
            nudge.contains(&canonical_temp.to_string_lossy().into_owned()),
            "{nudge}"
        );
        assert!(build_verify_on_stop_nudge(profile, Some("s2"), &[plain_changed], 0, 2).is_some());
        // Covered by the node recipe only when a dev/start script exists.
        assert!(!workspace_has_runnable_recipe(plain.path()));
        fs::write(
            plain.path().join("package.json"),
            r#"{"scripts":{"test":"vitest","dev":"vite"}}"#,
        )
        .unwrap();
        assert!(workspace_has_runnable_recipe(plain.path()));
    }

    #[test]
    fn recipe_detection_covers_manifest_python_rust_make_and_compose() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("manifest");
        fs::create_dir_all(manifest.join(".hermes")).unwrap();
        fs::write(manifest.join(".hermes/environment.json"), "{}").unwrap();
        assert!(workspace_has_runnable_recipe(&manifest));

        let python = dir.path().join("python");
        fs::create_dir_all(&python).unwrap();
        fs::write(python.join("pyproject.toml"), "[project]\n").unwrap();
        assert!(!workspace_has_runnable_recipe(&python));
        fs::write(python.join("manage.py"), "").unwrap();
        assert!(workspace_has_runnable_recipe(&python));

        let rust = dir.path().join("rust");
        fs::create_dir_all(rust.join("src")).unwrap();
        fs::write(rust.join("Cargo.toml"), "[package]\n").unwrap();
        assert!(!workspace_has_runnable_recipe(&rust));
        fs::write(rust.join("src/main.rs"), "fn main() {}\n").unwrap();
        assert!(workspace_has_runnable_recipe(&rust));

        let make = dir.path().join("make");
        fs::create_dir_all(&make).unwrap();
        fs::write(make.join("Makefile"), "test:\n\ttrue\nserve:\n\ttrue\n").unwrap();
        assert!(workspace_has_runnable_recipe(&make));

        let compose = dir.path().join("compose");
        fs::create_dir_all(&compose).unwrap();
        fs::write(compose.join("compose.yaml"), "services: {}\n").unwrap();
        assert!(workspace_has_runnable_recipe(&compose));
    }
}

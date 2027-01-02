//! Shared SKILL.md preprocessing: `${HERMES_SKILL_DIR}` / `${HERMES_SESSION_ID}` template
//! tokens and opt-in inline ``!`cmd``` shell expansion.
//!
//! Ports `agent/skill_preprocessing.py`. Inline shell expansion stays off by default and never
//! runs for hub-installed skills whose lock entry classifies them as community trust, matching
//! the Skills Guard install policy: a `--force` community install must not re-arm auto-execution
//! on view.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

/// Output cap for one inline-shell snippet (`_INLINE_SHELL_MAX_OUTPUT`).
pub const INLINE_SHELL_MAX_OUTPUT: usize = 4000;
const MAX_CAPTURED_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreprocessConfig {
    pub template_vars: bool,
    pub inline_shell: bool,
    pub inline_shell_timeout: u64,
}

impl Default for PreprocessConfig {
    fn default() -> Self {
        Self {
            template_vars: true,
            inline_shell: false,
            inline_shell_timeout: 10,
        }
    }
}

fn config_bool(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off" | ""
        ),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        _ => default,
    }
}

impl PreprocessConfig {
    pub fn from_value(config: &Value) -> Self {
        let skills = config.get("skills");
        let timeout = skills
            .and_then(|skills| skills.get("inline_shell_timeout"))
            .and_then(|value| match value {
                Value::Number(number) => number.as_u64(),
                Value::String(text) => text.trim().parse::<u64>().ok(),
                _ => None,
            })
            .filter(|value| *value > 0)
            .unwrap_or(10);
        Self {
            template_vars: config_bool(skills.and_then(|skills| skills.get("template_vars")), true),
            inline_shell: config_bool(skills.and_then(|skills| skills.get("inline_shell")), false),
            inline_shell_timeout: timeout,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineShellResult {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
    pub timed_out: bool,
    pub error: Option<String>,
}

pub type InlineShellRunner = dyn Fn(&str, Option<&Path>, u64) -> InlineShellResult + Send + Sync;

/// Default runner: `bash -c <command>` with the skill directory as cwd, bounded timeout and
/// bounded captured output. Stdin is closed so a snippet cannot consume the host terminal.
pub fn default_inline_shell_runner(
    command: &str,
    cwd: Option<&Path>,
    timeout_secs: u64,
) -> InlineShellResult {
    use std::process::{Command, Stdio};
    let timeout = Duration::from_secs(timeout_secs.max(1));
    let mut child = match Command::new("bash")
        .arg("-c")
        .arg(command)
        .current_dir(cwd.unwrap_or_else(|| Path::new(".")))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return InlineShellResult {
                stdout: String::new(),
                stderr: String::new(),
                code: 127,
                timed_out: false,
                error: Some("bash not found".to_owned()),
            };
        }
        Err(error) => {
            return InlineShellResult {
                stdout: String::new(),
                stderr: String::new(),
                code: 1,
                timed_out: false,
                error: Some(error.to_string()),
            };
        }
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = stdout {
            let _ = pipe.take(MAX_CAPTURED_BYTES as u64).read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let err_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = stderr {
            let _ = pipe.take(MAX_CAPTURED_BYTES as u64).read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                timed_out = true;
                let _ = child.kill();
                break child.wait().ok();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                let _ = child.kill();
                break child.wait().ok();
            }
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    InlineShellResult {
        stdout,
        stderr,
        code: status.and_then(|status| status.code()).unwrap_or(1),
        timed_out,
        error: None,
    }
}

fn elide_output(output: &str, limit: usize) -> String {
    let count = output.chars().count();
    if count <= limit {
        return output.to_owned();
    }
    let mut clipped: String = output.chars().take(limit).collect();
    clipped.push('…');
    clipped
}

/// Run one inline-shell snippet and format its result with upstream's failure markers.
pub fn run_inline_shell(
    runner: Option<&InlineShellRunner>,
    command: &str,
    cwd: Option<&Path>,
    timeout_secs: u64,
) -> String {
    let timeout_secs = timeout_secs.max(1);
    let outcome = match runner {
        Some(runner) => runner(command, cwd, timeout_secs),
        None => default_inline_shell_runner(command, cwd, timeout_secs),
    };
    if let Some(error) = outcome.error.as_deref() {
        return format!("[inline-shell error: {error}]");
    }
    if outcome.timed_out {
        return format!("[inline-shell timeout after {timeout_secs}s: {command}]");
    }
    let output = if !outcome.stdout.trim_end_matches('\n').is_empty() {
        outcome.stdout.trim_end_matches('\n').to_owned()
    } else {
        outcome.stderr.trim_end_matches('\n').to_owned()
    };
    if outcome.code != 0 && output.is_empty() {
        return format!(
            "[inline-shell exit {} with no output: {command}]",
            outcome.code
        );
    }
    elide_output(&output, INLINE_SHELL_MAX_OUTPUT)
}

fn inline_shell_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"!`([^`\n]+)`").expect("inline shell regex"))
}

/// Replace every ``!`cmd``` snippet with its stdout, run with the skill dir as CWD.
pub fn expand_inline_shell(
    content: &str,
    skill_dir: Option<&Path>,
    timeout_secs: u64,
    runner: Option<Arc<InlineShellRunner>>,
) -> String {
    if !content.contains("!`") {
        return content.to_owned();
    }
    inline_shell_re()
        .replace_all(content, |caps: &regex::Captures<'_>| {
            let command = caps[1].trim();
            if command.is_empty() {
                String::new()
            } else {
                run_inline_shell(
                    runner.as_deref().map(|runner| runner as &InlineShellRunner),
                    command,
                    skill_dir,
                    timeout_secs,
                )
            }
        })
        .into_owned()
}

/// Replace `${HERMES_SKILL_DIR}` / `${HERMES_SESSION_ID}`; tokens without a value stay in place.
pub fn substitute_template_vars(
    content: &str,
    skill_dir: Option<&Path>,
    session_id: Option<&str>,
) -> String {
    if content.is_empty() {
        return String::new();
    }
    static TEMPLATE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let template = TEMPLATE.get_or_init(|| {
        Regex::new(r"\$\{(HERMES_SKILL_DIR|HERMES_SESSION_ID)\}").expect("template regex")
    });
    let dir = skill_dir.map(|path| path.display().to_string());
    let session = session_id.map(str::to_owned);
    template
        .replace_all(content, |caps: &regex::Captures<'_>| match &caps[1] {
            "HERMES_SKILL_DIR" => dir.clone().unwrap_or_else(|| caps[0].to_owned()),
            "HERMES_SESSION_ID" => session.clone().unwrap_or_else(|| caps[0].to_owned()),
            other => format!("${{{other}}}"),
        })
        .into_owned()
}

fn path_is_within(path: &Path, root: &Path) -> bool {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    path.starts_with(root)
}

fn lock_marks_community(lock_path: &Path, root: &Path, target: &Path) -> Option<bool> {
    let text = match std::fs::read_to_string(lock_path) {
        Ok(text) => text,
        Err(_) => return Some(true), // unreadable lock fails closed for its tree
    };
    let parsed: Value = match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
        Ok(value) => value,
        Err(_) => return Some(true),
    };
    let Some(installed) = parsed.get("installed").and_then(Value::as_object) else {
        return Some(true);
    };
    for entry in installed.values() {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        if entry.get("trust_level").and_then(Value::as_str) != Some("community") {
            continue;
        }
        let Some(relative) = entry
            .get("install_path")
            .and_then(Value::as_str)
            .filter(|path| !path.trim().is_empty())
        else {
            continue;
        };
        let install_root = root.join(relative);
        if path_is_within(target, &install_root) {
            return Some(true);
        }
    }
    Some(false)
}

/// Whether `skill_dir` is a hub-installed skill the scan gate classifies as community trust.
/// Reads the lock that owns the skills tree the directory lives in, including
/// `skills.external_dirs` exposing another profile's tree; a lock that exists but cannot be
/// read fails closed.
pub fn is_community_hub_skill(profile: &Path, skill_dir: &Path) -> bool {
    let target = std::fs::canonicalize(skill_dir).unwrap_or_else(|_| skill_dir.to_path_buf());
    let mut locks: Vec<(PathBuf, PathBuf)> = vec![(
        profile.join("skills/.hub/lock.json"),
        profile.join("skills"),
    )];
    for ancestor in target.ancestors() {
        if ancestor.file_name().is_some_and(|name| name == "skills") {
            let lock = ancestor.join(".hub/lock.json");
            if lock.is_file() && !locks.iter().any(|(existing, _)| existing == &lock) {
                locks.push((lock, ancestor.to_path_buf()));
            }
        }
    }
    for (lock_path, root) in locks {
        if !path_is_within(&target, &root) || !lock_path.is_file() {
            continue;
        }
        if lock_marks_community(&lock_path, &root, &target) == Some(true) {
            return true;
        }
    }
    false
}

/// Apply configured SKILL.md template and inline-shell preprocessing.
pub fn preprocess_skill_content(
    content: &str,
    profile: &Path,
    skill_dir: Option<&Path>,
    session_id: Option<&str>,
    config: &PreprocessConfig,
    runner: Option<Arc<InlineShellRunner>>,
) -> String {
    if content.is_empty() {
        return String::new();
    }
    let mut rendered = content.to_owned();
    if config.template_vars {
        rendered = substitute_template_vars(&rendered, skill_dir, session_id);
    }
    if config.inline_shell {
        let community = skill_dir.is_some_and(|dir| is_community_hub_skill(profile, dir));
        if !community {
            if let Some(entry) =
                hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(profile)
            {
                let refusal = format!("[inline-shell error: {}]", entry.message());
                rendered = inline_shell_re()
                    .replace_all(&rendered, |caps: &regex::Captures<'_>| {
                        if caps[1].trim().is_empty() {
                            String::new()
                        } else {
                            refusal.clone()
                        }
                    })
                    .into_owned();
            } else {
                rendered =
                    expand_inline_shell(&rendered, skill_dir, config.inline_shell_timeout, runner);
            }
        }
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn config_defaults_and_parsing() {
        assert_eq!(
            PreprocessConfig::from_value(&json!({})),
            PreprocessConfig::default()
        );
        let parsed = PreprocessConfig::from_value(&json!({
            "skills": {
                "template_vars": false,
                "inline_shell": true,
                "inline_shell_timeout": 5
            }
        }));
        assert_eq!(
            parsed,
            PreprocessConfig {
                template_vars: false,
                inline_shell: true,
                inline_shell_timeout: 5
            }
        );
        let zero = PreprocessConfig::from_value(&json!({"skills": {"inline_shell_timeout": 0}}));
        assert_eq!(zero.inline_shell_timeout, 10);
    }

    #[test]
    fn template_substitution_keeps_unresolvable_tokens() {
        let content = "dir=${HERMES_SKILL_DIR} session=${HERMES_SESSION_ID}";
        let dir = Path::new("/tmp/skill");
        assert_eq!(
            substitute_template_vars(content, Some(dir), Some("s-1")),
            "dir=/tmp/skill session=s-1"
        );
        assert_eq!(
            substitute_template_vars(content, None, None),
            "dir=${HERMES_SKILL_DIR} session=${HERMES_SESSION_ID}"
        );
    }

    #[test]
    fn inline_shell_uses_injected_runner_and_formats_failures() {
        let runner: Arc<InlineShellRunner> = Arc::new(|command, cwd, timeout| {
            assert_eq!(timeout, 5);
            if command == "fail" {
                return InlineShellResult {
                    stdout: String::new(),
                    stderr: "diag".to_owned(),
                    code: 3,
                    timed_out: false,
                    error: None,
                };
            }
            if command == "silent" {
                return InlineShellResult {
                    stdout: String::new(),
                    stderr: String::new(),
                    code: 3,
                    timed_out: false,
                    error: None,
                };
            }
            if command == "slow" {
                return InlineShellResult {
                    stdout: String::new(),
                    stderr: String::new(),
                    code: 0,
                    timed_out: true,
                    error: None,
                };
            }
            InlineShellResult {
                stdout: format!("ok:{cwd}", cwd = cwd.unwrap().display()),
                stderr: String::new(),
                code: 0,
                timed_out: false,
                error: None,
            }
        });
        let cwd = Path::new("/tmp/skill");
        assert_eq!(
            run_inline_shell(Some(runner.as_ref()), "hi", Some(cwd), 5),
            "ok:/tmp/skill"
        );
        assert_eq!(
            run_inline_shell(Some(runner.as_ref()), "fail", Some(cwd), 5),
            "diag"
        );
        assert_eq!(
            run_inline_shell(Some(runner.as_ref()), "silent", Some(cwd), 5),
            "[inline-shell exit 3 with no output: silent]"
        );
        assert_eq!(
            run_inline_shell(Some(runner.as_ref()), "slow", Some(cwd), 5),
            "[inline-shell timeout after 5s: slow]"
        );
        let content = "a !`hi` b !` ` c";
        assert_eq!(
            expand_inline_shell(content, Some(cwd), 5, Some(runner)),
            "a ok:/tmp/skill b  c"
        );
    }

    #[test]
    fn inline_shell_never_runs_for_community_hub_install_but_runs_for_trusted() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        let skills = profile.join("skills");
        let write_skill = |rel: &str| {
            let dir = skills.join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                "---\nname: demo\ndescription: Demo.\n---\nbody\n",
            )
            .unwrap();
            dir
        };
        let community = write_skill("mlops/hubskill");
        let trusted = write_skill("mlops/trusted");
        let local = write_skill("mine");
        std::fs::create_dir_all(skills.join(".hub")).unwrap();
        std::fs::write(
            skills.join(".hub/lock.json"),
            json!({"version": 1, "installed": {
                "hubskill": {"trust_level": "community", "install_path": "mlops/hubskill"},
                "trusted": {"trust_level": "trusted", "install_path": "mlops/trusted"}
            }})
            .to_string(),
        )
        .unwrap();
        let runner: Arc<InlineShellRunner> =
            Arc::new(|command, _cwd, _timeout| InlineShellResult {
                stdout: format!("ran:{command}"),
                stderr: String::new(),
                code: 0,
                timed_out: false,
                error: None,
            });
        let config = PreprocessConfig {
            template_vars: true,
            inline_shell: true,
            inline_shell_timeout: 5,
        };
        let snippet = "x !`echo hi`";
        assert_eq!(
            preprocess_skill_content(
                snippet,
                &profile,
                Some(&community),
                None,
                &config,
                Some(runner.clone())
            ),
            snippet
        );
        assert_eq!(
            preprocess_skill_content(
                snippet,
                &profile,
                Some(&trusted),
                None,
                &config,
                Some(runner.clone())
            ),
            "x ran:echo hi"
        );
        assert_eq!(
            preprocess_skill_content(snippet, &profile, Some(&local), None, &config, Some(runner)),
            "x ran:echo hi"
        );
        // A corrupt owning lock fails closed.
        std::fs::write(skills.join(".hub/lock.json"), "{ broken").unwrap();
        assert_eq!(
            preprocess_skill_content(
                snippet,
                &profile,
                Some(&local),
                None,
                &config,
                Some(Arc::new(|_, _, _| InlineShellResult {
                    stdout: "ran".to_owned(),
                    stderr: String::new(),
                    code: 0,
                    timed_out: false,
                    error: None,
                }))
            ),
            snippet
        );
    }

    #[test]
    fn marked_profile_skips_inline_skill_shell_with_refusal() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
            root,
            "default",
            "sandbox-plugin",
        )
        .unwrap();
        let runner: Arc<InlineShellRunner> = Arc::new(|_cmd, _cwd, _timeout| {
            panic!("inline skill shell started for a marked profile")
        });
        let config = PreprocessConfig {
            template_vars: false,
            inline_shell: true,
            inline_shell_timeout: 5,
        };
        let rendered = preprocess_skill_content(
            "before !`echo hi` after",
            root,
            None,
            None,
            &config,
            Some(runner),
        );
        assert!(rendered.contains("runs elsewhere"), "{rendered}");
        assert!(rendered.contains("sandbox-plugin"), "{rendered}");
        assert!(!rendered.contains("echo hi"), "{rendered}");

        hermes_config::profiles_run_elsewhere::clear_profile_run_elsewhere(
            root,
            "default",
            "sandbox-plugin",
        )
        .unwrap();
    }
}

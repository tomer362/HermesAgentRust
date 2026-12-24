//! Webhook outbound delivery helpers: destination snapshot shape, `github_comment` adapter
//! (upstream `WebhookAdapter._deliver_github_comment` / `_github_env`) and autonomous silence
//! suppression (`gateway/response_filters.py::is_autonomous_silence_response`).

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use tokio::process::Command;

use crate::platform::{SendErrorKind, SendResult};

pub const GH_COMMENT_TIMEOUT_SECONDS: u64 = 30;

static REPO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$").expect("repository name pattern")
});

/// One validated webhook delivery destination (upstream `_delivery_info` value).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliveryDestination {
    pub deliver: String,
    pub deliver_extra: BTreeMap<String, String>,
    pub profile: Option<String>,
    pub route: String,
    pub mirror: bool,
}

impl DeliveryDestination {
    /// Build the destination from a route config and its rendered `deliver_extra`.
    pub fn from_route(
        route_config: &serde_json::Value,
        rendered_extra: BTreeMap<String, String>,
        route_name: &str,
        profile: Option<String>,
    ) -> Self {
        Self {
            deliver: route_config
                .get("deliver")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("log")
                .to_owned(),
            deliver_extra: rendered_extra,
            profile,
            route: route_name.to_owned(),
            mirror: route_config
                .get("mirror_to_session")
                .and_then(serde_json::Value::as_bool)
                == Some(true),
        }
    }

    pub fn thread_id(&self) -> Option<&str> {
        self.deliver_extra
            .get("message_thread_id")
            .or_else(|| self.deliver_extra.get("thread_id"))
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    pub fn chat_id(&self) -> Option<&str> {
        self.deliver_extra
            .get("chat_id")
            .map(String::as_str)
            .filter(|value| !value.trim().is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubCommentTarget {
    pub repo: String,
    pub pr_number: u64,
}

fn positive_pr_number(value: &serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::String(text) => {
            if text.is_empty() || !text.chars().all(|ch| ch.is_ascii_digit()) {
                return None;
            }
            text.parse::<u64>().ok().filter(|number| *number > 0)
        }
        serde_json::Value::Number(number) => {
            if let Some(unsigned) = number.as_u64() {
                return (unsigned > 0).then_some(unsigned);
            }
            if let Some(signed) = number.as_i64() {
                return (signed > 0).then_some(signed as u64);
            }
            number
                .as_f64()
                .filter(|float| float.is_finite() && *float > 0.0 && float.fract() == 0.0)
                .map(|float| float as u64)
                .filter(|number| *number > 0)
        }
        _ => None,
    }
}

/// Validate a `github_comment` destination's `repo` and `pr_number` before any CLI call.
/// Error strings match upstream's SendResult errors.
pub fn validate_github_comment(
    extra: &BTreeMap<String, String>,
) -> Result<GithubCommentTarget, String> {
    let repo = extra
        .get("repo")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Missing repo or pr_number".to_owned())?;
    let pr_raw = extra
        .get("pr_number")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Missing repo or pr_number".to_owned())?;
    let pr_number = positive_pr_number(&serde_json::Value::String(pr_raw.to_owned()))
        .ok_or_else(|| "Invalid pr_number".to_owned())?;
    if !REPO_RE.is_match(repo) {
        return Err("Invalid repo format".to_owned());
    }
    Ok(GithubCommentTarget {
        repo: repo.to_owned(),
        pr_number,
    })
}

/// One `github_comment` CLI invocation, including the routed profile's credential overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhCommentRequest {
    pub repo: String,
    pub pr_number: u64,
    pub body: String,
    /// Routed profile name (non-default routes use their own GH_TOKEN/GITHUB_TOKEN).
    pub profile: Option<String>,
    /// When true, inherited GH_TOKEN/GITHUB_TOKEN are dropped and replaced from `github_env`.
    pub strip_inherited_github_tokens: bool,
    pub github_env: BTreeMap<String, String>,
}

pub type GhRunner =
    Arc<dyn Fn(GhCommentRequest) -> Pin<Box<dyn Future<Output = SendResult> + Send>> + Send + Sync>;

/// Resolve a routed profile's GH token overlay. Bare/default routes inherit the process env
/// (`strip_inherited_github_tokens = false`); routed profiles fail closed by dropping inherited
/// tokens and only reading the profile's own secret scope (never the launch profile's env).
pub fn resolve_profile_github_env(
    profile_root: Option<&Path>,
    profile: Option<&str>,
) -> (bool, BTreeMap<String, String>) {
    let routed = profile
        .map(str::trim)
        .filter(|name| !name.is_empty() && *name != "default")
        .is_some();
    if !routed {
        return (false, BTreeMap::new());
    }
    let mut tokens = BTreeMap::new();
    if let Some(root) = profile_root {
        let env = hermes_config::credentials::ProfileEnv::load(root);
        for name in ["GH_TOKEN", "GITHUB_TOKEN"] {
            if let Some(value) = env
                .resolve(name, |_| None)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
            {
                tokens.insert(name.to_owned(), value);
            }
        }
    }
    (true, tokens)
}

pub fn default_gh_runner() -> GhRunner {
    Arc::new(|request| {
        Box::pin(async move {
            run_gh_subprocess(
                "gh",
                Duration::from_secs(GH_COMMENT_TIMEOUT_SECONDS),
                &request,
            )
            .await
        })
    })
}

/// Post one PR/issue comment through `gh pr comment` off the async runtime's blocking threads.
/// The child inherits the process env (minus routed-profile token overrides when configured).
pub async fn run_gh_subprocess(
    program: &str,
    timeout: Duration,
    request: &GhCommentRequest,
) -> SendResult {
    let mut command = Command::new(program);
    command
        .arg("pr")
        .arg("comment")
        .arg(request.pr_number.to_string())
        .arg("--repo")
        .arg(&request.repo)
        .arg("--body")
        .arg(&request.body)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if request.strip_inherited_github_tokens {
        command.env_remove("GH_TOKEN");
        command.env_remove("GITHUB_TOKEN");
    }
    for (name, value) in &request.github_env {
        command.env(name, value);
    }
    let output = match tokio::time::timeout(timeout, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return SendResult::failed("gh CLI not installed", SendErrorKind::NotFound);
        }
        Ok(Err(error)) => {
            return SendResult::failed(error.to_string(), SendErrorKind::Unknown);
        }
        Err(_) => {
            return SendResult::failed(
                format!("gh pr comment timed out after {}s", timeout.as_secs()),
                SendErrorKind::Transient,
            );
        }
    };
    if output.status.success() {
        return SendResult::ok(None);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    SendResult::failed(
        if stderr.is_empty() {
            format!("gh pr comment failed ({})", output.status)
        } else {
            stderr
        },
        SendErrorKind::Unknown,
    )
}

fn strip_format_characters(text: &str) -> String {
    text.chars()
        .filter(|ch| {
            !matches!(
                *ch,
                '\u{00ad}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}'
                    | '\u{feff}'
            )
        })
        .collect()
}

fn strip_bracket_padding(text: &str) -> String {
    let mut out = text.to_owned();
    loop {
        let next = out.replace("[ ", "[").replace(" ]", "]");
        if next == out {
            return out;
        }
        out = next;
    }
}

fn canonical_candidate(text: &str) -> String {
    let collapsed = strip_format_characters(text)
        .trim()
        .to_uppercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    strip_bracket_padding(&collapsed)
}

fn strip_code_wrap(text: &str) -> &str {
    let trimmed = text.trim();
    if let Some(rest) = trimmed
        .strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("```"))
    {
        return rest.trim();
    }
    if let Some(rest) = trimmed
        .strip_prefix('`')
        .and_then(|rest| rest.strip_suffix('`'))
    {
        return rest.trim();
    }
    if let Some(rest) = trimmed
        .strip_prefix("**")
        .and_then(|rest| rest.strip_suffix("**"))
    {
        return rest.trim();
    }
    trimmed
}

/// Loose silence matcher for autonomous lanes (upstream `is_autonomous_silence_response`):
/// exact marker as the whole response or on its own first/last line, or a bracketed sentinel
/// opening the response. Mid-sentence mentions are delivered.
pub fn is_autonomous_silence_response(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "[SILENT]", "SILENT", "NO_REPLY", "NO REPLY", "[静默]", "静默", "[沉默]", "沉默", "[审核]",
        "审核",
    ];
    const BRACKETED: &[&str] = &["[SILENT]", "[静默]", "[沉默]", "[审核]"];
    let stripped = strip_format_characters(text);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return false;
    }
    let opened = canonical_candidate(strip_code_wrap(trimmed));
    if BRACKETED.iter().any(|marker| opened.starts_with(marker)) {
        return true;
    }
    for candidate in [trimmed, lines[0], lines[lines.len() - 1]] {
        let canonical = canonical_candidate(strip_code_wrap(candidate));
        if MARKERS.contains(&canonical.as_str()) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_github_comment_targets() {
        let mut extra = BTreeMap::new();
        assert_eq!(
            validate_github_comment(&extra).unwrap_err(),
            "Missing repo or pr_number"
        );
        extra.insert("repo".into(), "owned/repo".into());
        extra.insert("pr_number".into(), "7".into());
        assert_eq!(
            validate_github_comment(&extra).unwrap(),
            GithubCommentTarget {
                repo: "owned/repo".into(),
                pr_number: 7
            }
        );
        extra.insert("pr_number".into(), "0".into());
        assert_eq!(
            validate_github_comment(&extra).unwrap_err(),
            "Invalid pr_number"
        );
        extra.insert("pr_number".into(), "-2".into());
        assert_eq!(
            validate_github_comment(&extra).unwrap_err(),
            "Invalid pr_number"
        );
        extra.insert("pr_number".into(), "7".into());
        extra.insert("repo".into(), "not a repo!".into());
        assert_eq!(
            validate_github_comment(&extra).unwrap_err(),
            "Invalid repo format"
        );
        let mut object = serde_json::Map::new();
        object.insert("repo".into(), json!("o/r"));
        object.insert("pr_number".into(), json!(9));
        assert_eq!(
            positive_pr_number(object.get("pr_number").unwrap()),
            Some(9)
        );
    }

    #[test]
    fn routed_profile_resolves_its_own_tokens_only() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("profiles/sec");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".env"), "GH_TOKEN=sec-token\n").unwrap();
        let (strip, env) = resolve_profile_github_env(Some(&root), Some("sec"));
        assert!(strip);
        assert_eq!(env.get("GH_TOKEN").map(String::as_str), Some("sec-token"));
        let (strip, env) = resolve_profile_github_env(Some(&root), None);
        assert!(!strip);
        assert!(env.is_empty());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn gh_subprocess_runs_expected_args_and_maps_failures() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("fake-gh");
        let log = directory.path().join("args.txt");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s' \"$GH_TOKEN\" > '{}'\nexit 0\n",
                log.display(),
                directory.path().join("token.txt").display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();
        let mut github_env = BTreeMap::new();
        github_env.insert("GH_TOKEN".into(), "sec-token".into());
        let request = GhCommentRequest {
            repo: "owned/repo".into(),
            pr_number: 7,
            body: "hello world".into(),
            profile: Some("sec".into()),
            strip_inherited_github_tokens: true,
            github_env,
        };
        let result =
            run_gh_subprocess(script.to_str().unwrap(), Duration::from_secs(5), &request).await;
        assert!(result.success, "{:?}", result.error);
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(
            args.lines().collect::<Vec<_>>()
                == [
                    "pr",
                    "comment",
                    "7",
                    "--repo",
                    "owned/repo",
                    "--body",
                    "hello world"
                ],
            "{args}"
        );
        assert_eq!(
            std::fs::read_to_string(directory.path().join("token.txt")).unwrap(),
            "sec-token"
        );

        let failing = directory.path().join("fail-gh");
        std::fs::write(&failing, "#!/bin/sh\necho 'boom' >&2\nexit 2\n").unwrap();
        let mut permissions = std::fs::metadata(&failing).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&failing, permissions).unwrap();
        let result =
            run_gh_subprocess(failing.to_str().unwrap(), Duration::from_secs(5), &request).await;
        assert!(!result.success);
        assert_eq!(result.error.as_deref(), Some("boom"));
        let missing = run_gh_subprocess(
            directory.path().join("missing-gh").to_str().unwrap(),
            Duration::from_secs(5),
            &request,
        )
        .await;
        assert!(!missing.success);
        assert_eq!(missing.error.as_deref(), Some("gh CLI not installed"));
    }

    #[test]
    fn silence_markers_match_autonomous_rule() {
        assert!(is_autonomous_silence_response("[SILENT]"));
        assert!(is_autonomous_silence_response(
            "[SILENT]\n\nNothing new to reply to."
        ));
        assert!(is_autonomous_silence_response("report\n\n[silent]"));
        assert!(is_autonomous_silence_response(
            "[SILENT] No changes detected"
        ));
        assert!(is_autonomous_silence_response("`[SILENT]`"));
        assert!(!is_autonomous_silence_response(
            "here is [SILENT] mid-sentence"
        ));
        assert!(!is_autonomous_silence_response("Silent retry succeeded"));
        assert!(!is_autonomous_silence_response(""));
    }
}

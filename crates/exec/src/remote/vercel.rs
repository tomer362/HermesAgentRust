//! The `vercel_sandbox` backend configuration and injectable runner adapter
//! (upstream `terminal_backends/vercel_sandbox.py`).

use std::path::PathBuf;
use std::sync::Arc;

use crate::remote::snapshots::SnapshotStore;
use crate::remote::{SandboxBackend, SandboxPrepare, SandboxRunner, SnapshotStyle};

pub const DEFAULT_CWD: &str = "/vercel/sandbox";
pub const DEFAULT_IMAGE: &str = "vercel/sandbox/universal:latest";
pub const DEFAULT_DISK_MB: u64 = 51200;
pub const SUPPORTED_RUNTIMES: [&str; 3] = ["node24", "node22", "python3.13"];

#[derive(Clone, Debug, PartialEq)]
pub struct VercelConfig {
    pub runtime: String,
    pub image: String,
    pub cwd: String,
    pub cpu: f64,
    pub memory_mb: u64,
    pub disk_mb: u64,
    pub persistent_filesystem: bool,
    pub task_id: String,
    pub snapshot_store: Option<PathBuf>,
}

impl Default for VercelConfig {
    fn default() -> Self {
        Self {
            runtime: String::new(),
            image: DEFAULT_IMAGE.to_owned(),
            cwd: DEFAULT_CWD.to_owned(),
            cpu: 1.0,
            memory_mb: 5120,
            disk_mb: DEFAULT_DISK_MB,
            persistent_filesystem: true,
            task_id: "default".to_owned(),
            snapshot_store: None,
        }
    }
}

pub fn is_supported_runtime(runtime: &str) -> bool {
    let runtime = runtime.trim();
    runtime.is_empty() || SUPPORTED_RUNTIMES.contains(&runtime)
}

/// Vercel rejects runtime and image together: a pinned runtime wins and drops the image.
pub fn create_kwargs(config: &VercelConfig) -> (Option<String>, Option<String>) {
    let runtime = config.runtime.trim();
    if runtime.is_empty() {
        (None, Some(config.image.clone()))
    } else {
        (Some(runtime.to_owned()), None)
    }
}

pub const CREATE_RETRY_ATTEMPTS: u32 = 3;
pub const TRANSIENT_STATUS_CODES: [u16; 7] = [408, 425, 429, 500, 502, 503, 504];

/// Facts about an SDK/API error used for transient retry classification
/// (`_is_transient_vercel_error`): HTTP status, exception class names along the cause chain, and
/// whether the underlying error is a transport/network failure.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ErrorFacts {
    pub status_codes: Vec<u16>,
    pub type_names: Vec<String>,
    pub transport: bool,
}

/// True when the error looks retryable (transient status, transport failure, or a rate-limit /
/// server-error class name anywhere in the cause chain).
pub fn is_transient_error(facts: &ErrorFacts) -> bool {
    facts.transport
        || facts
            .status_codes
            .iter()
            .any(|code| TRANSIENT_STATUS_CODES.contains(code))
        || facts.type_names.iter().any(|name| {
            let lower = name.to_lowercase();
            lower.contains("ratelimit") || lower.contains("servererror")
        })
}

/// Retry a transient call up to `attempts` total tries. The retry observer receives the failed
/// attempt number and error; no sleeping is built in so hosts/tests control backoff
/// deterministically (upstream sleeps `0.1 * attempt` seconds).
pub fn retry_transient<T, E>(
    label: &str,
    attempts: u32,
    mut call: impl FnMut() -> Result<T, E>,
    transient: impl Fn(&E) -> bool,
    mut on_retry: impl FnMut(&str, u32, u32, &E),
) -> Result<T, E> {
    let attempts = attempts.max(1);
    let mut attempt = 1;
    loop {
        match call() {
            Ok(value) => return Ok(value),
            Err(error) => {
                if attempt >= attempts || !transient(&error) {
                    return Err(error);
                }
                on_retry(label, attempt, attempts, &error);
                attempt += 1;
            }
        }
    }
}

/// Build a Vercel backend over an injected runner (real SDK adapter or test fake).
pub fn backend(config: VercelConfig, runner: Arc<dyn SandboxRunner>) -> SandboxBackend {
    let snapshots = config
        .snapshot_store
        .as_ref()
        .map(|path| SnapshotStore::new(path.clone()));
    let runtime = config.runtime.trim();
    let spec = SandboxPrepare {
        backend: "vercel_sandbox",
        task_id: config.task_id.clone(),
        cwd: config.cwd.clone(),
        image: config.image.clone(),
        runtime: (!runtime.is_empty()).then(|| runtime.to_owned()),
        cpu: config.cpu,
        memory_mb: config.memory_mb,
        disk_mb: config.disk_mb,
        persistent: config.persistent_filesystem,
        restore_snapshot: None,
    };
    SandboxBackend::new(
        "vercel_sandbox",
        config.cwd.clone(),
        config.task_id.clone(),
        config.persistent_filesystem,
        runner,
        snapshots,
        SnapshotStyle::Vercel,
    )
    .with_spec(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_and_image_rules_match_upstream() {
        assert!(is_supported_runtime(""));
        assert!(is_supported_runtime("  "));
        assert!(is_supported_runtime("node24"));
        assert!(is_supported_runtime("python3.13"));
        assert!(!is_supported_runtime("node20"));
        let mut config = VercelConfig::default();
        assert_eq!(create_kwargs(&config), (None, Some(DEFAULT_IMAGE.into())));
        config.runtime = "node22".into();
        assert_eq!(create_kwargs(&config), (Some("node22".into()), None));
        assert_eq!(config.cwd, "/vercel/sandbox");
    }

    #[test]
    fn transient_classification_matches_upstream_statuses_and_names() {
        for code in TRANSIENT_STATUS_CODES {
            assert!(
                is_transient_error(&ErrorFacts {
                    status_codes: vec![code],
                    ..ErrorFacts::default()
                }),
                "{code}"
            );
        }
        assert!(!is_transient_error(&ErrorFacts {
            status_codes: vec![400],
            ..ErrorFacts::default()
        }));
        assert!(is_transient_error(&ErrorFacts {
            type_names: vec!["RateLimitError".into()],
            ..ErrorFacts::default()
        }));
        assert!(is_transient_error(&ErrorFacts {
            type_names: vec!["Inner".into(), "ServerError".into()],
            ..ErrorFacts::default()
        }));
        assert!(is_transient_error(&ErrorFacts {
            transport: true,
            ..ErrorFacts::default()
        }));
        assert!(!is_transient_error(&ErrorFacts {
            type_names: vec!["ValueError".into()],
            status_codes: vec![422],
            transport: false,
        }));
    }

    #[test]
    fn retry_transient_retries_only_transient_failures_deterministically() {
        let mut calls = 0;
        let mut retries = Vec::new();
        let result = retry_transient(
            "sandbox create",
            3,
            || {
                calls += 1;
                if calls < 3 {
                    Err(ErrorFacts {
                        status_codes: vec![503],
                        ..ErrorFacts::default()
                    })
                } else {
                    Ok("created")
                }
            },
            is_transient_error,
            |label, attempt, attempts, _| {
                retries.push((label.to_owned(), attempt, attempts));
            },
        );
        assert_eq!(result, Ok("created"));
        assert_eq!(calls, 3);
        assert_eq!(
            retries,
            vec![
                ("sandbox create".to_owned(), 1, 3),
                ("sandbox create".to_owned(), 2, 3)
            ]
        );

        let mut broken_calls = 0;
        let result = retry_transient(
            "sandbox create",
            3,
            || -> Result<&str, ErrorFacts> {
                broken_calls += 1;
                Err(ErrorFacts {
                    status_codes: vec![400],
                    ..ErrorFacts::default()
                })
            },
            is_transient_error,
            |_, _, _, _| panic!("non-transient errors must not retry"),
        );
        assert_eq!(broken_calls, 1);
        assert!(result.is_err());

        // Exhausted transient retries stop at the attempt cap.
        let mut exhausted = 0;
        let result = retry_transient(
            "sandbox create",
            2,
            || -> Result<&str, ErrorFacts> {
                exhausted += 1;
                Err(ErrorFacts {
                    transport: true,
                    ..ErrorFacts::default()
                })
            },
            is_transient_error,
            |_, _, _, _| {},
        );
        assert_eq!(exhausted, 2);
        assert!(result.is_err());
    }
}

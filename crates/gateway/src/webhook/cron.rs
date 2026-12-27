//! Webhook `cron_job` route triggers: fire an existing cron job per event instead of starting
//! a webhook agent session. Upstream `WebhookAdapter._handle_cron_trigger` calls
//! `tools.cronjob_tools.execute_job_for_event`; this port queues the job through the shared
//! profile cron store (`hermes_tools::cronjob_manage::api_cron_trigger`) so the profile's
//! scheduler runs it with the rendered prompt as transient per-run context.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronTriggerRequest {
    pub profile_root: PathBuf,
    pub job_ref: String,
    pub event_type: String,
    pub route_name: String,
    pub prompt: String,
    pub delivery_id: String,
    pub event_context: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CronTriggerOutcome {
    /// Queued for the profile scheduler's next tick (the default library behavior).
    Queued,
    /// Claimed and executed in-process by an installed event runner.
    Executed,
    NotFound,
    /// The job exists but the runner could not claim/complete it.
    Failed {
        error: String,
    },
}

pub type CronTriggerFn = Arc<
    dyn Fn(
            CronTriggerRequest,
        ) -> Pin<Box<dyn Future<Output = Result<CronTriggerOutcome, String>> + Send>>
        + Send
        + Sync,
>;

/// Upstream's transient per-run prompt context for a webhook-triggered cron fire.
pub fn event_context(event_type: &str, route_name: &str, prompt: &str) -> String {
    format!(
        "This run was triggered by webhook event '{event_type}' on route '{route_name}' (not the schedule).\n\n{prompt}"
    )
}

type InstalledRunner = Arc<
    dyn Fn(
            CronTriggerRequest,
        ) -> Pin<Box<dyn Future<Output = Result<CronTriggerOutcome, String>> + Send>>
        + Send
        + Sync,
>;

static INSTALLED_EVENT_RUNNER: std::sync::OnceLock<std::sync::Mutex<Option<InstalledRunner>>> =
    std::sync::OnceLock::new();

/// Install (or clear with `None`) the in-process `execute_job_for_event` runner used by
/// `cron_job` webhook routes. The CLI gateway host wires its scheduler engine here; library
/// embedders without one keep the queue-and-tick behavior.
pub fn install_cron_event_runner(runner: Option<CronTriggerFn>) {
    let slot = INSTALLED_EVENT_RUNNER.get_or_init(|| std::sync::Mutex::new(None));
    *slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = runner;
}

/// Default trigger: use an installed in-process runner when present, otherwise queue the job in
/// the routed profile's cron store off the async runtime.
pub fn default_cron_trigger() -> CronTriggerFn {
    if let Some(slot) = INSTALLED_EVENT_RUNNER.get()
        && let Some(runner) = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    {
        return runner;
    }
    Arc::new(|request| {
        Box::pin(async move {
            let root = request.profile_root.clone();
            let job_ref = request.job_ref.clone();
            let context = request.event_context.clone();
            let result = tokio::task::spawn_blocking(move || {
                hermes_tools::cronjob_manage::api_cron_trigger(&root, &job_ref, Some(&context))
            })
            .await
            .map_err(|error| error.to_string())?;
            match result {
                Ok(Some(_)) => Ok(CronTriggerOutcome::Queued),
                Ok(None) => Ok(CronTriggerOutcome::NotFound),
                Err(error) => Err(error),
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn default_trigger_queues_existing_job_with_event_context() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(root.join("config.yaml"), "timezone: UTC\n").unwrap();
        std::fs::write(
            root.join("cron/jobs.json"),
            serde_json::json!({"jobs": [{
                "id": "job-abc123",
                "name": "sweeper",
                "prompt": "Review PR",
                "enabled": true,
                "state": "scheduled",
                "schedule": {"kind": "interval", "minutes": 60},
                "next_run_at": "2030-01-01T00:00:00+00:00"
            }]})
            .to_string(),
        )
        .unwrap();
        let trigger = default_cron_trigger();
        let outcome = trigger(CronTriggerRequest {
            profile_root: root.to_path_buf(),
            job_ref: "job-abc123".into(),
            event_type: "pull_request_review".into(),
            route_name: "pr-feedback".into(),
            prompt: "PR #7 needs tests".into(),
            delivery_id: "delivery-cron-1".into(),
            event_context: event_context("pull_request_review", "pr-feedback", "PR #7 needs tests"),
        })
        .await
        .unwrap();
        assert_eq!(outcome, CronTriggerOutcome::Queued);
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        let prompt = stored["jobs"][0]["manual_run_prompt"].as_str().unwrap();
        assert!(prompt.contains("PR #7 needs tests"));
        assert!(prompt.contains("pull_request_review"));
        assert!(stored["jobs"][0]["manual_run_at"].is_string());

        let missing = trigger(CronTriggerRequest {
            profile_root: root.to_path_buf(),
            job_ref: "missing".into(),
            event_type: "push".into(),
            route_name: "r".into(),
            prompt: "p".into(),
            delivery_id: "d".into(),
            event_context: event_context("push", "r", "p"),
        })
        .await
        .unwrap();
        assert_eq!(missing, CronTriggerOutcome::NotFound);
    }
}

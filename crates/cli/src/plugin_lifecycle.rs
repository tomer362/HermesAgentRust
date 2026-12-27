//! Plugin lifecycle hook wiring for synchronous skill/curator surfaces.
//!
//! `skill_usage` emits `on_skill_lifecycle` facts through an observer seam; this module
//! forwards them to the loaded [`PluginHost`] (observer-only, errors isolated by the host).
//! Curator passes call [`notify_post_curator_run`] once their `run.json` + `REPORT.md` exist.

use std::path::Path;
use std::sync::Arc;

use hermes_tools::plugins::PluginHost;
use hermes_tools::skill_usage::{self, LifecycleSubscription, SkillLifecycleEvent};

/// Subscribe the plugin host to `on_skill_lifecycle` events; drop the returned subscription to
/// unsubscribe at session/command end.
pub fn subscribe_skill_lifecycle(host: Arc<PluginHost>) -> LifecycleSubscription {
    skill_usage::subscribe_lifecycle(Arc::new(move |event: &SkillLifecycleEvent| {
        let payload = event.to_json();
        let host = Arc::clone(&host);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if host.has_hook("on_skill_lifecycle").await {
                    let _ = host.invoke_hook("on_skill_lifecycle", payload).await;
                }
            });
        } else {
            let _ = std::thread::Builder::new()
                .name("hermes-skill-hook".into())
                .spawn(move || {
                    if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        runtime.block_on(async move {
                            if host.has_hook("on_skill_lifecycle").await {
                                let _ = host.invoke_hook("on_skill_lifecycle", payload).await;
                            }
                        });
                    }
                });
        }
    }))
}

/// Fire `post_curator_run` lazily when this pass wrote both report files (never for a failed or
/// missing report directory).
pub async fn notify_post_curator_run(
    host: &Arc<PluginHost>,
    run_dir: Option<&Path>,
    dry_run: bool,
) {
    let Some(run_dir) = run_dir else {
        return;
    };
    let run_json = run_dir.join("run.json");
    let report_md = run_dir.join("REPORT.md");
    if !run_json.is_file() || !report_md.is_file() {
        return;
    }
    if !host.has_hook("post_curator_run").await {
        return;
    }
    let _ = host
        .invoke_hook(
            "post_curator_run",
            serde_json::json!({
                "run_dir": run_dir.display().to_string(),
                "run_json_path": run_json.display().to_string(),
                "report_md_path": report_md.display().to_string(),
                "dry_run": dry_run,
            }),
        )
        .await;
}

//! `hermes gateway`: serve the API server and every configured messaging platform
//! (upstream `gateway/run.py` start-up, reduced to platform selection and lifecycle).
//!
//! A messaging platform is served when its config block sets `enabled: true`, or when its
//! credentials are present (`TELEGRAM_BOT_TOKEN`, `DISCORD_BOT_TOKEN`) and no block sets
//! `enabled: false`. With no
//! messaging platform the command serves the API server alone, as before. Alongside messaging
//! platforms the API server runs when `platforms.api_server.enabled` says so or, without that,
//! when `API_SERVER_KEY` is set.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::api_server;
use crate::authz::AuthzNames;
use crate::kanban_dispatch::{
    DispatchSettings, KanbanWorkerRunner, LocalCommandWorkerRunner, UnavailableWorkerRunner,
    dispatch_tick_with_probe,
};
use crate::kanban_notify::{NotifySettings, NotifyState, notifier_tick};
use crate::kanban_supervision::SystemProcessProbe;
use crate::pairing::PairingStore;
use crate::platform::{Platform, PlatformConfig, PlatformId};
use crate::registry::PlatformRegistry;
use crate::router::{GatewayRouter, SharedEnv};
use crate::routes::RouteIndex;
use crate::settings::GatewaySettings;

/// Whether a platform with `required_env` and this config block should be served.
pub fn platform_enabled(
    config: Option<&PlatformConfig>,
    required_env: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> bool {
    if let Some(config) = config
        && config.enabled_explicit
    {
        return config.enabled;
    }
    let configured_token = config.is_some_and(|config| {
        let has = |key: &str| {
            config
                .extra
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
        };
        ["token", "bot_token", "access_token"]
            .iter()
            .any(|key| has(key))
            || (has("http_url") && has("account"))
            || (has("url") && has("token"))
            || (has("client_id") && has("client_secret") && has("tenant_id"))
            || (has("server") && has("channel"))
            || has("topic")
            || ((has("http_events_url") || (has("project_id") && has("subscription_name")))
                && (has("service_account_json")
                    || env("GOOGLE_CHAT_SERVICE_ACCOUNT_JSON")
                        .is_some_and(|value| !value.trim().is_empty())))
            || (has("server_url") && has("password"))
            || has("ws_url")
            || (has("relay_url") && has("private_key"))
            || (has("channel_access_token") && has("channel_secret"))
            || has("client_state")
            || (has("project_id") && has("project_secret"))
            || has("bridge_url")
            || has("runtime_session")
            || has("bridge_token")
            || has("peer_tokens")
            || has("bearer_token")
    });
    let required_present = if required_env.iter().any(|name| name == "WHATSAPP_ENABLED") {
        env("WHATSAPP_ENABLED").is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    } else {
        !required_env.is_empty()
            && required_env
                .iter()
                .all(|name| env(name).is_some_and(|value| !value.trim().is_empty()))
    };
    configured_token || required_present
}

/// The messaging platforms to serve, with their authorization names. `profile_root` is handed to
/// each adapter so its media policy and cache target the active profile.
pub fn messaging_platforms(
    registry: &PlatformRegistry,
    settings: &GatewaySettings,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<(Arc<dyn Platform>, AuthzNames)> {
    messaging_platforms_for_profile(registry, settings, env, None)
}

fn messaging_platforms_for_profile(
    registry: &PlatformRegistry,
    settings: &GatewaySettings,
    env: &dyn Fn(&str) -> Option<String>,
    profile_root: Option<&std::path::Path>,
) -> Vec<(Arc<dyn Platform>, AuthzNames)> {
    let mut selected = Vec::new();
    for name in registry.registered_names() {
        if PlatformId::new(&name) == PlatformId::api_server() {
            continue;
        }
        let Some(entry) = registry.get(&name) else {
            continue;
        };
        let config = settings.platform(&name);
        let enabled = if matches!(name.as_str(), "webhook" | "whatsapp")
            && config.is_none_or(|block| !block.enabled_explicit)
        {
            env("WEBHOOK_ENABLED").is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
        } else {
            platform_enabled(config, &entry.required_env, env)
        };
        if !enabled {
            continue;
        }
        let mut config = config.cloned().unwrap_or_default();
        config.enabled = true;
        if let Some(root) = profile_root {
            config
                .extra
                .entry("profile_root".to_owned())
                .or_insert_with(|| Value::String(root.to_string_lossy().into_owned()));
        }
        match registry.create_adapter(&name, &config) {
            Some(platform) => selected.push((Arc::from(platform), entry.authz.clone())),
            None => eprintln!("[gateway] {name} is enabled but could not be set up; skipping it"),
        }
    }
    selected
}

fn api_server_wanted(settings: &GatewaySettings, env: &dyn Fn(&str) -> Option<String>) -> bool {
    match settings.platform("api_server") {
        Some(config) if config.enabled_explicit => config.enabled,
        _ => env("API_SERVER_KEY").is_some_and(|key| !key.trim().is_empty()),
    }
}

/// Build a messenger containing the profile's configured/enabled platform adapters. Unlike
/// [`run`], this does not start listeners or connect adapters; it is the standalone cron
/// daemon's live delivery bridge.
pub fn configured_messenger(
    profile_root: &Path,
) -> Result<Arc<crate::messaging::GatewayMessenger>> {
    let env: SharedEnv = Arc::new(hermes_config::credentials::get);
    let settings = GatewaySettings::load(profile_root, &*env)?;
    let registry = PlatformRegistry::with_builtin();
    let platforms =
        messaging_platforms_for_profile(&registry, &settings, &*env, Some(profile_root));
    let dead_targets = Arc::new(crate::dead_targets::DeadTargetRegistry::at_profile(
        profile_root,
    ));
    let messenger = Arc::new(
        crate::messaging::GatewayMessenger::default()
            .with_dead_targets(dead_targets)
            .with_silence_filter(settings.filter_silence_narration),
    );
    for (platform, _) in platforms {
        platform.attach_messenger(messenger.clone());
        messenger.register(platform);
    }
    Ok(messenger)
}

fn served_profile_roster(profile_root: &Path, profile_name: Option<&str>) -> Vec<String> {
    let state_root = hermes_config::profiles::Profiles::at(profile_root.to_path_buf())
        .map(|profiles| profiles.state_root().to_path_buf())
        .unwrap_or_else(|_| profile_root.to_path_buf());
    let launch = profile_name
        .map(str::to_owned)
        .unwrap_or_else(|| crate::cron_ticker::profile_name_for_home(profile_root));
    let homes = crate::cron_ticker::enumerate_profile_homes(&state_root, &launch, profile_root);
    let mut others: Vec<String> = homes
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| name != &launch)
        .collect();
    others.sort();
    others.dedup();
    std::iter::once(launch).chain(others).collect()
}

pub async fn run(profile_name: Option<&str>, profile_root: PathBuf) -> Result<()> {
    crate::code_skew::record_boot_fingerprint();
    // Upstream `_guard_existing_gateway_process_conflict` (hermes_cli/gateway.py:4278-4311): a
    // live pid-file record means a gateway already serves this profile.
    if let Some(record) = hermes_config::gateway_pid::read(&profile_root)
        && record.pid != std::process::id()
        && hermes_config::gateway_pid::alive(&record)
    {
        crate::logging::append(
            &profile_root,
            "gateway.log",
            "WARNING",
            "gateway.run",
            "",
            &format!(
                "refusing to start: gateway already running (pid {})",
                record.pid
            ),
        )
        .ok();
        anyhow::bail!(
            "A gateway is already running (PID {}), so your bots are most likely online already.\n  Check with `hermes gateway status`.\n  To restart it: `hermes gateway restart`. To stop it: `hermes gateway stop`.\n  To replace it from here: `hermes gateway run --replace`.",
            record.pid
        );
    }
    // The pid file (with its start-time fingerprint) is what `gateway status/stop` verify.
    let _ = hermes_config::gateway_pid::write(&profile_root, std::process::id());
    let _ = crate::logging::append(
        &profile_root,
        "gateway.log",
        "INFO",
        "gateway.run",
        "",
        &format!("gateway starting (pid {})", std::process::id()),
    );
    let pid_root = profile_root.clone();
    let log_root = profile_root.clone();
    let result = run_serving(profile_name, profile_root).await;
    match &result {
        Ok(()) => {
            let _ = crate::logging::append(
                &log_root,
                "gateway.log",
                "INFO",
                "gateway.run",
                "",
                "gateway stopped",
            );
        }
        Err(error) => {
            let _ = crate::logging::append(
                &log_root,
                "gateway.log",
                "ERROR",
                "gateway.run",
                "",
                &format!("gateway exited with error: {error:#}"),
            );
        }
    }
    // Remove only our own record: a replacement gateway may already have written its own.
    if hermes_config::gateway_pid::read(&pid_root)
        .is_some_and(|record| record.pid == std::process::id())
    {
        hermes_config::gateway_pid::remove(&pid_root);
    }
    result
}

async fn run_serving(profile_name: Option<&str>, profile_root: PathBuf) -> Result<()> {
    let env: SharedEnv = Arc::new(hermes_config::credentials::get);
    let settings = GatewaySettings::load(&profile_root, &*env)?;
    if let Ok(config_source) = hermes_config::profile_config::read_config(&profile_root) {
        let _ = hermes_tools::checkpoints::auto_prune_from_config(
            &profile_root,
            &config_source,
            &hermes_runtime::clock::SystemClock,
        );
        if let Some(notice) = hermes_tools::checkpoints::checkpoint_footprint_notice_from_config(
            &profile_root,
            &config_source,
        ) {
            let _ = crate::logging::append(
                &profile_root,
                "gateway.log",
                "WARNING",
                "gateway.run",
                "",
                &notice,
            );
            eprintln!("{notice}");
        }
    }
    let roster = served_profile_roster(&profile_root, profile_name);
    let _ = crate::continuity::publish_served_profiles(&profile_root, &roster);
    // Monitoring is opt-in config and fail-open: when configured with an OTLP endpoint the host
    // builds the built-in HTTP exporter; an injected exporter still wins for tests.
    let monitoring = crate::monitoring::start(&profile_root);
    if let Some(runtime) = monitoring.runtime() {
        let _ = crate::logging::append(
            &profile_root,
            "gateway.log",
            "INFO",
            "gateway.monitoring",
            "",
            &format!(
                "monitoring runtime: {} (reason: {}, metrics: {})",
                if runtime.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                runtime.reason,
                runtime.metrics_enabled
            ),
        );
    }
    let registry = PlatformRegistry::with_builtin();
    let platforms =
        messaging_platforms_for_profile(&registry, &settings, &*env, Some(&profile_root));
    if platforms.is_empty() {
        let _ = crate::logging::append(
            &profile_root,
            "gateway.log",
            "INFO",
            "gateway.run",
            "",
            "no messaging platforms configured; serving the API server only",
        );
        return api_server::run(profile_name, profile_root).await;
    }

    let shutdown = CancellationToken::new();
    {
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            api_server::shutdown_signal().await;
            shutdown.cancel();
        });
    }
    let api = api_server_wanted(&settings, &*env).then(|| {
        let profile = profile_name.map(str::to_owned);
        let root = profile_root.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            api_server::run_until(profile.as_deref(), root, stop.cancelled_owned()).await
        })
    });

    let kanban_settings = settings.kanban.clone();
    let pairing =
        PairingStore::open(&profile_root, profile_name).context("open the pairing store")?;
    let mut routes = RouteIndex::open(&profile_root).context("open the gateway session routes")?;
    routes.set_write_sessions_json(settings.write_sessions_json);
    let dead_targets = Arc::new(crate::dead_targets::DeadTargetRegistry::at_profile(
        &profile_root,
    ));
    let messenger = Arc::new(
        crate::messaging::GatewayMessenger::default().with_dead_targets(Arc::clone(&dead_targets)),
    );
    let runner = Arc::new(
        api_server::AgentTurnRunner::new(profile_root.clone())
            .with_platform_messenger(messenger.clone()),
    );
    let mut router = GatewayRouter::new(
        settings,
        profile_name.map(str::to_owned),
        Some(pairing),
        routes,
        runner,
        env,
    )
    .with_dead_targets(Arc::clone(&dead_targets));
    router.publish_served_profiles(roster);
    let mut directory_platforms: Vec<Arc<dyn Platform>> = Vec::new();
    for (platform, authz) in platforms {
        platform.attach_messenger(messenger.clone());
        messenger.register(Arc::clone(&platform));
        directory_platforms.push(Arc::clone(&platform));
        router.add_platform(platform, authz);
    }
    let router = Arc::new(router);
    {
        let root = profile_root.clone();
        let platforms = directory_platforms;
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(300));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    _ = interval.tick() => {
                        crate::channel_directory::build_channel_directory(&root, &platforms).await;
                    }
                }
            }
        });
    }
    spawn_kanban_watchers(
        profile_root.clone(),
        &kanban_settings,
        messenger.clone(),
        shutdown.clone(),
    );
    let names: Vec<String> = router
        .platform_ids()
        .iter()
        .map(ToString::to_string)
        .collect();
    let _ = crate::logging::append(
        &profile_root,
        "gateway.log",
        "INFO",
        "gateway.run",
        "",
        &format!("serving platforms: {}", names.join(", ")),
    );
    let served = Arc::clone(&router).run(shutdown.clone());
    let result = match api {
        Some(mut api) => {
            tokio::select! {
                result = served => {
                    shutdown.cancel();
                    let api_result = api.await.context("API server task")?;
                    result.and(api_result)
                }
                result = &mut api => {
                    shutdown.cancel();
                    result.context("API server task")?
                }
            }
        }
        None => served.await,
    };
    match &result {
        Ok(()) => {
            let _ = crate::logging::append(
                &profile_root,
                "gateway.log",
                "INFO",
                "gateway.run",
                "",
                &format!("stopped serving {}", names.join(", ")),
            );
        }
        Err(error) => {
            let _ = crate::logging::append(
                &profile_root,
                "gateway.log",
                "ERROR",
                "gateway.run",
                "",
                &format!("gateway serving failed: {error:#}"),
            );
        }
    }
    eprintln!("[gateway] stopped serving {}", names.join(", "));
    result
}

fn worker_runner(
    settings: &crate::settings::KanbanRuntimeSettings,
    profile_root: &Path,
) -> Arc<dyn KanbanWorkerRunner> {
    let configured = settings.worker_program.clone();
    match configured {
        Some(program) => Arc::new(LocalCommandWorkerRunner::new(program, profile_root)),
        None => match LocalCommandWorkerRunner::current_exe(profile_root) {
            Ok(runner) => Arc::new(runner),
            Err(error) => {
                eprintln!("[gateway] kanban dispatcher worker runner unavailable: {error}");
                Arc::new(UnavailableWorkerRunner)
            }
        },
    }
}

/// Start the explicitly opted-in Kanban dispatcher/notifier watcher loops. Both loops
/// are disabled unless config/env enables them, never block gateway shutdown, and a
/// single tick failure is reported without killing the loop.
fn spawn_kanban_watchers(
    profile_root: PathBuf,
    settings: &crate::settings::KanbanRuntimeSettings,
    messenger: Arc<crate::messaging::GatewayMessenger>,
    shutdown: CancellationToken,
) {
    if settings.dispatch_enabled {
        let dispatch = DispatchSettings {
            board: hermes_sqlite::DEFAULT_BOARD.to_owned(),
            claim_ttl_seconds: settings.claim_ttl_seconds,
            max_spawn: settings.max_spawn,
            max_in_progress: settings.max_in_progress,
            max_in_progress_per_profile: settings.max_in_progress_per_profile,
            dispatch_profiles: settings.dispatch_profiles.clone(),
            memory_guard: true,
            failure_limit: settings.failure_limit,
            stale_timeout_seconds: settings.stale_timeout_seconds,
            reconcile_orphans: settings.reconcile_orphans,
            default_assignee: settings.default_assignee.clone(),
            review_dispatch: settings.review_dispatch,
            dry_run: false,
            reap_dead_workers: true,
            enforce_max_runtime: true,
            extend_live_worker_claims: true,
            respawn_guard: true,
            profile_root: Some(profile_root.clone()),
            ..DispatchSettings::default()
        };
        let interval = Duration::from_secs(settings.dispatch_interval_seconds.max(1));
        let runner = worker_runner(settings, &profile_root);
        let root = profile_root.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    _ = ticker.tick() => {
                        let Ok(store) = hermes_sqlite::KanbanStore::open(&root) else {
                            continue;
                        };
                        let now = chrono::Utc::now().timestamp();
                        let boards: Vec<String> = store
                            .list_boards()
                            .map(|boards| boards.into_iter().map(|board| board.slug).collect())
                            .unwrap_or_else(|_| vec![dispatch.board.clone()]);
                        for board in boards {
                            let mut tick = dispatch.clone();
                            tick.board = board;
                            match dispatch_tick_with_probe(&store, runner.as_ref(), &tick, now, &SystemProcessProbe).await {
                                Ok(report) if !report.summary_line().is_empty() => {
                                    eprintln!("[gateway] kanban dispatch [{}]: {}", tick.board, report.summary_line());
                                }
                                Ok(_) => {}
                                Err(error) => eprintln!("[gateway] kanban dispatch tick failed: {error}"),
                            }
                        }
                    }
                }
            }
        });
    }
    if settings.notify_enabled {
        let notify = NotifySettings {
            board: hermes_sqlite::DEFAULT_BOARD.to_owned(),
            max_send_failures: crate::kanban_notify::MAX_SEND_FAILURES,
            done_sub_retention_days: settings.done_sub_retention_days,
            gc_due: false,
            notifier_profile: None,
            include_unowned: true,
            all_boards: true,
            ..NotifySettings::default()
        };
        let interval = Duration::from_secs(settings.notify_interval_seconds.max(1));
        let root = profile_root.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut state = NotifyState::default();
            let mut first = true;
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    _ = ticker.tick() => {
                        let Ok(store) = hermes_sqlite::KanbanStore::open(&root) else {
                            continue;
                        };
                        let now = chrono::Utc::now().timestamp();
                        let mut tick_settings = notify.clone();
                        tick_settings.gc_due = first;
                        first = false;
                        if let Err(error) = notifier_tick(
                            &store,
                            messenger.as_ref(),
                            &tick_settings,
                            &mut state,
                            now,
                        ).await {
                            eprintln!("[gateway] kanban notifier tick failed: {error}");
                        }
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn platforms_follow_config_then_credentials() {
        let required = vec!["TELEGRAM_BOT_TOKEN".to_owned()];
        let token = |name: &str| (name == "TELEGRAM_BOT_TOKEN").then(|| "t".to_owned());
        let none = |_: &str| None;
        assert!(platform_enabled(None, &required, &token));
        assert!(!platform_enabled(None, &required, &none));
        let off = PlatformConfig {
            enabled: false,
            enabled_explicit: true,
            ..PlatformConfig::default()
        };
        assert!(!platform_enabled(Some(&off), &required, &token));
        let mut with_token = PlatformConfig::default();
        with_token.extra.insert("token".into(), json!("t"));
        assert!(platform_enabled(Some(&with_token), &required, &none));
        // Credential-shaped extra blocks enable Signal, Mattermost and Teams without env vars.
        let mut signal = PlatformConfig::default();
        signal
            .extra
            .insert("http_url".into(), json!("http://127.0.0.1:8080"));
        signal.extra.insert("account".into(), json!("+15550000001"));
        assert!(platform_enabled(Some(&signal), &[], &none));
        let mut mattermost = PlatformConfig::default();
        mattermost
            .extra
            .insert("url".into(), json!("https://mm.example"));
        mattermost.extra.insert("token".into(), json!("t"));
        assert!(platform_enabled(Some(&mattermost), &[], &none));
        let mut teams = PlatformConfig::default();
        teams.extra.insert("client_id".into(), json!("id"));
        teams.extra.insert("client_secret".into(), json!("sec"));
        teams.extra.insert("tenant_id".into(), json!("tenant"));
        assert!(platform_enabled(Some(&teams), &[], &none));
        let mut irc = PlatformConfig::default();
        irc.extra.insert("server".into(), json!("irc.example"));
        irc.extra.insert("channel".into(), json!("#hermes"));
        assert!(platform_enabled(Some(&irc), &[], &none));
        let mut ntfy = PlatformConfig::default();
        ntfy.extra.insert("topic".into(), json!("alerts"));
        assert!(platform_enabled(Some(&ntfy), &[], &none));
        let mut google_chat = PlatformConfig::default();
        google_chat.extra.insert(
            "http_events_url".into(),
            json!("https://bot.example/events"),
        );
        google_chat
            .extra
            .insert("service_account_json".into(), json!("{}"));
        assert!(platform_enabled(Some(&google_chat), &[], &none));
        let mut google_chat_config_only = PlatformConfig::default();
        google_chat_config_only.extra.insert(
            "http_events_url".into(),
            json!("https://bot.example/events"),
        );
        assert!(!platform_enabled(
            Some(&google_chat_config_only),
            &[],
            &none
        ));
        // Env-only recognition still uses the registry's required env names.
        let google_chat_env =
            |name: &str| (name == "GOOGLE_CHAT_SERVICE_ACCOUNT_JSON").then(|| "{}".to_owned());
        assert!(platform_enabled(
            None,
            &["GOOGLE_CHAT_SERVICE_ACCOUNT_JSON".to_owned()],
            &google_chat_env
        ));
    }

    #[test]
    fn api_server_runs_beside_platforms_with_a_key_or_explicit_config() {
        let key = |name: &str| (name == "API_SERVER_KEY").then(|| "k".to_owned());
        let none = |_: &str| None;
        let defaults = GatewaySettings::default();
        assert!(api_server_wanted(&defaults, &key));
        assert!(!api_server_wanted(&defaults, &none));
        let config = json!({"platforms": {"api_server": {"enabled": false}}});
        let off = GatewaySettings::from_config(&config, &none);
        assert!(!api_server_wanted(&off, &key));
    }

    #[test]
    fn telegram_is_selected_from_config() {
        let config = json!({"platforms": {"telegram": {"token": "T"}}});
        let settings = GatewaySettings::from_config(&config, &|_| None);
        let selected = messaging_platforms(&PlatformRegistry::with_builtin(), &settings, &|_| None);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].0.id().as_str(), "telegram");
        assert!(
            messaging_platforms(
                &PlatformRegistry::with_builtin(),
                &GatewaySettings::default(),
                &|_| None
            )
            .is_empty()
        );
    }

    #[test]
    fn remaining_platform_entries_and_config_enablement() {
        let registry = PlatformRegistry::with_builtin();
        for name in [
            "line",
            "simplex",
            "bluebubbles",
            "buzz",
            "photon",
            "raft",
            "a2a",
            "msgraph_webhook",
            "whatsapp",
        ] {
            assert!(
                registry.is_registered(name),
                "missing registry entry {name}"
            );
        }
        let none = |_: &str| None;
        let case = |extra: serde_json::Value| {
            let mut block = PlatformConfig::default();
            if let Some(object) = extra.as_object() {
                for (key, value) in object {
                    block.extra.insert(key.clone(), value.clone());
                }
            }
            block
        };
        assert!(platform_enabled(
            Some(&case(
                json!({"channel_access_token": "t", "channel_secret": "s"})
            )),
            &[],
            &none
        ));
        assert!(platform_enabled(
            Some(&case(
                json!({"server_url": "http://127.0.0.1:1", "password": "p"})
            )),
            &[],
            &none
        ));
        assert!(platform_enabled(
            Some(&case(json!({"ws_url": "ws://127.0.0.1:5225"}))),
            &[],
            &none
        ));
        assert!(platform_enabled(
            Some(&case(
                json!({"relay_url": "https://relay", "private_key": "k"})
            )),
            &[],
            &none
        ));
        assert!(platform_enabled(
            Some(&case(json!({"project_id": "p", "project_secret": "s"}))),
            &[],
            &none
        ));
        assert!(platform_enabled(
            Some(&case(json!({"bridge_token": "tok"}))),
            &[],
            &none
        ));
        assert!(platform_enabled(
            Some(&case(json!({"peer_tokens": "alice:tok"}))),
            &[],
            &none
        ));
        assert!(platform_enabled(
            Some(&case(json!({"client_state": "state"}))),
            &[],
            &none
        ));
        assert!(platform_enabled(
            Some(&case(json!({"bridge_url": "http://127.0.0.1:3000"}))),
            &[],
            &none
        ));
        let whatsapp_env = |name: &str| (name == "WHATSAPP_ENABLED").then(|| "true".to_owned());
        assert!(platform_enabled(
            None,
            &["WHATSAPP_ENABLED".to_owned()],
            &whatsapp_env
        ));
        let whatsapp_off = |name: &str| (name == "WHATSAPP_ENABLED").then(|| "false".to_owned());
        assert!(!platform_enabled(
            None,
            &["WHATSAPP_ENABLED".to_owned()],
            &whatsapp_off
        ));
        let raft_env = |name: &str| (name == "RAFT_PROFILE").then(|| "agent".to_owned());
        assert!(platform_enabled(
            None,
            &["RAFT_PROFILE".to_owned()],
            &raft_env
        ));
    }
}

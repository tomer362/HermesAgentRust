//! CLI subcommand: `hermes send` — pipe text from shell scripts to any configured messaging
//! platform (upstream `hermes_cli/send_cmd.py`).
//!
//! Reads the body from a positional argument, `--file PATH`/`--file -`, or piped stdin; extracts
//! `MEDIA:` attachments, resolves home channels and formats the outgoing sender result as human
//! text or raw JSON.

use std::io::{IsTerminal, Read, Write};
use std::path::Path;

use anyhow::Result;
use hermes_gateway::channel_directory;
use hermes_gateway::messaging::outbound;
use hermes_gateway::registry::PlatformRegistry;
use hermes_gateway::settings::GatewaySettings;
use serde_json::Value;

const USAGE_EXIT: i32 = 2;
const FAILURE_EXIT: i32 = 1;
const SUCCESS_EXIT: i32 = 0;

#[derive(Debug, Clone, Default)]
pub struct SendOptions {
    pub to: Option<String>,
    pub message: Option<String>,
    pub file: Option<String>,
    pub subject: Option<String>,
    pub mentions: Vec<String>,
    pub list: bool,
    pub quiet: bool,
    pub json: bool,
}

fn fail(message: &str, code: Option<i32>) -> Result<i32> {
    let _ = writeln!(std::io::stderr().lock(), "{message}");
    Ok(code.unwrap_or(FAILURE_EXIT))
}

fn stdin_is_tty() -> bool {
    std::io::stdin().is_terminal()
}

fn read_message_body(
    positional: Option<&str>,
    file_path: Option<&str>,
) -> Result<Option<String>, (String, i32)> {
    if let Some(positional) = positional.filter(|value| !value.is_empty()) {
        return Ok(Some(positional.to_owned()));
    }
    if let Some(file_path) = file_path {
        if file_path == "-" {
            let mut body = String::new();
            std::io::stdin()
                .read_to_string(&mut body)
                .map_err(|error| {
                    (
                        format!("hermes send: cannot read stdin: {error}"),
                        USAGE_EXIT,
                    )
                })?;
            return Ok(Some(body));
        }
        return match std::fs::read(file_path) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(mut body) => {
                    if body.starts_with('\u{feff}') {
                        body.remove(0);
                    }
                    Ok(Some(body))
                }
                Err(_) => Err((
                    format!(
                        "hermes send: {file_path} is not a text file. --file reads the message \
                         *body* (logs, reports, markdown).\nTo send an image/document/audio file \
                         as a native attachment, reference it with MEDIA: in the message text \
                         instead:\n  hermes send --to telegram \"MEDIA:{file_path}\"\n  hermes \
                         send --to telegram \"optional caption MEDIA:{file_path}\"\nAdd \
                         [[as_document]] to deliver an image as an uncompressed file:\n  hermes \
                         send --to telegram \"[[as_document]] MEDIA:{file_path}\""
                    ),
                    USAGE_EXIT,
                )),
            },
            Err(error) => Err((
                format!("hermes send: cannot read {file_path}: {error}"),
                USAGE_EXIT,
            )),
        };
    }
    if !stdin_is_tty() {
        let mut body = String::new();
        if std::io::stdin().read_to_string(&mut body).is_ok() && !body.is_empty() {
            return Ok(Some(body));
        }
    }
    Ok(None)
}

fn emit_result(payload: &Value, json_mode: bool, quiet: bool) -> i32 {
    if json_mode {
        println!(
            "{}",
            serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string())
        );
    } else if !quiet {
        if let Some(warnings) = payload.get("warnings").and_then(Value::as_array) {
            for warning in warnings {
                if let Some(warning) = warning.as_str() {
                    eprintln!("hermes send: warning: {warning}");
                }
            }
        }
        if let Some(error) = payload.get("error").and_then(Value::as_str) {
            eprintln!("hermes send: {error}");
        } else if payload.get("success").and_then(Value::as_bool) == Some(true) {
            println!(
                "{}",
                payload
                    .get("note")
                    .and_then(Value::as_str)
                    .unwrap_or("sent")
            );
        } else if payload.get("skipped").is_some() {
            if let Some(reason) = payload.get("reason").and_then(Value::as_str) {
                println!("skipped: {reason}");
            }
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string())
            );
        }
    }
    let errored = payload
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|error| !error.is_empty());
    let skipped = payload.get("skipped").is_some();
    let success = payload.get("success").and_then(Value::as_bool) == Some(true);
    if !errored && (skipped || success) {
        SUCCESS_EXIT
    } else {
        FAILURE_EXIT
    }
}

fn load_settings(
    root: &Path,
) -> Result<(GatewaySettings, impl Fn(&str) -> Option<String>), String> {
    let profile_env = hermes_config::credentials::ProfileEnv::load(root);
    let settings = GatewaySettings::load(root, &|name| {
        profile_env.resolve(name, |key| std::env::var(key).ok())
    })
    .map_err(|error| format!("hermes send: failed to load gateway settings: {error:#}"))?;
    let lookup = move |name: &str| profile_env.resolve(name, |key| std::env::var(key).ok());
    Ok((settings, lookup))
}

fn list_targets(root: &Path, platform_filter: Option<&str>, json_mode: bool) -> Result<i32> {
    let (settings, lookup) = match load_settings(root) {
        Ok(loaded) => loaded,
        Err(error) => return fail(&error, None),
    };
    let messenger = match hermes_gateway::serve::configured_messenger(root) {
        Ok(messenger) => messenger,
        Err(error) => {
            return fail(
                &format!("hermes send: failed to load gateway config: {error:#}"),
                None,
            );
        }
    };
    let mut platform_names = messenger
        .platform_ids()
        .into_iter()
        .map(|id| id.to_string())
        .filter(|name| !matches!(name.as_str(), "local" | "api_server" | "webhook"))
        .collect::<Vec<_>>();
    platform_names.sort();
    platform_names.dedup();
    let mut platforms = outbound::configured_home_targets(&settings, &lookup, &platform_names);
    platforms = channel_directory::merge_list_targets(root, platforms);
    if let Some(filter) = platform_filter {
        let key = filter.trim().to_ascii_lowercase();
        let Some(entries) = platforms.remove(&key) else {
            return fail(
                &format!(
                    "hermes send: no targets found for platform '{key}'. Configured: {}",
                    if platform_names.is_empty() {
                        "(none)".to_owned()
                    } else {
                        platform_names.join(", ")
                    }
                ),
                None,
            );
        };
        platforms = [(key, entries)].into_iter().collect();
    }
    if platforms.is_empty() {
        println!("No messaging platforms configured or no channels discovered yet.");
        return Ok(SUCCESS_EXIT);
    }
    if json_mode {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "platforms": platforms }))
                .unwrap_or_else(|_| "{}".to_owned())
        );
        return Ok(SUCCESS_EXIT);
    }
    for (name, entries) in &platforms {
        println!("{name}:");
        if entries.is_empty() {
            println!("  (no channels discovered yet)");
            continue;
        }
        for entry in entries {
            let label = entry.get("name").and_then(Value::as_str).unwrap_or("home");
            let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
            println!("  {name}:{label}  [{id}]");
        }
    }
    Ok(SUCCESS_EXIT)
}

pub async fn run(root: &Path, options: SendOptions) -> Result<i32> {
    if options.list {
        return list_targets(root, options.message.as_deref(), options.json);
    }
    let (settings, lookup) = match load_settings(root) {
        Ok(loaded) => loaded,
        Err(error) => return fail(&error, None),
    };
    let target = options
        .to
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(target) = target else {
        return fail(
            "hermes send: --to PLATFORM[:channel[:thread]] is required\nExamples:\n  hermes send \
             --to telegram \"hello\"\n  hermes send --to discord:#ops --file report.md\n  hermes \
             send --list      # list available targets",
            Some(USAGE_EXIT),
        );
    };
    let platform_name = target
        .split_once(':')
        .map_or(target, |(platform, _)| platform)
        .trim()
        .to_ascii_lowercase();
    if !options.mentions.is_empty()
        && let Err(error) = outbound::normalize_mentions(&platform_name, &options.mentions)
    {
        let message = if platform_name != "whatsapp" {
            "hermes send: --mention is only supported for WhatsApp targets.".to_owned()
        } else {
            format!("hermes send: {error}")
        };
        return fail(&message, Some(USAGE_EXIT));
    }
    let mut message = match read_message_body(options.message.as_deref(), options.file.as_deref()) {
        Ok(Some(message)) => message,
        Ok(None) => {
            return fail(
                "hermes send: no message provided. Pass text as a positional argument, use \
                 --file PATH, or pipe data via stdin.",
                Some(USAGE_EXIT),
            );
        }
        Err((error, code)) => return fail(&error, Some(code)),
    };
    if message.trim().is_empty() {
        return fail(
            "hermes send: no message provided. Pass text as a positional argument, use --file \
             PATH, or pipe data via stdin.",
            Some(USAGE_EXIT),
        );
    }
    if let Some(subject) = options.subject.as_deref().filter(|value| !value.is_empty()) {
        message = format!("{subject}\n\n{}", message.trim_start());
    }
    if !PlatformRegistry::with_builtin().is_registered(&platform_name) {
        let payload = outbound::error_payload(&format!("Unknown platform: {platform_name}"));
        return Ok(emit_result(&payload, options.json, options.quiet));
    }
    let registry = PlatformRegistry::with_builtin();
    let directory = channel_directory::load_directory(root);
    let resolved = match outbound::resolve_target_for_send(
        target,
        &settings,
        &lookup,
        &registry,
        Some(&directory),
        false,
    ) {
        Ok(resolved) => resolved,
        Err(error) => {
            let payload = outbound::error_payload(&error);
            return Ok(emit_result(&payload, options.json, options.quiet));
        }
    };
    let messenger = match hermes_gateway::serve::configured_messenger(root) {
        Ok(messenger) => messenger,
        Err(error) => {
            let payload = outbound::error_payload(&format!(
                "failed to load gateway platform adapters: {error:#}"
            ));
            return Ok(emit_result(&payload, options.json, options.quiet));
        }
    };
    let send_options = outbound::OutboundOptions {
        mentions: options.mentions,
        notify: None,
        force_document: false,
        job_id: None,
    };
    let process_env = |name: &str| std::env::var(name).ok();
    if !messenger
        .platform_ids()
        .iter()
        .any(|id| id.as_str() == platform_name)
    {
        if let Some(entry) = registry.get(&platform_name)
            && entry.standalone_sender().is_some()
        {
            if let Some(skipped) = outbound::maybe_skip_cron_duplicate_send(
                &process_env,
                &resolved.platform,
                &resolved.chat_id,
                resolved.thread_id.as_deref(),
            ) {
                return Ok(emit_result(&skipped.to_json(), options.json, options.quiet));
            }
            let mut config = settings
                .platform(&platform_name)
                .cloned()
                .unwrap_or_default();
            config.enabled = true;
            let mut result = outbound::send_via_standalone(
                entry,
                &config,
                Some(root),
                &resolved,
                &message,
                &send_options,
            )
            .await;
            if result.success
                && outbound::mirror_sent_message(
                    root,
                    &resolved.platform,
                    &resolved.chat_id,
                    resolved.thread_id.as_deref(),
                    &message,
                    "cli",
                    std::env::var("HERMES_SESSION_USER_ID").ok().as_deref(),
                )
            {
                result.mirrored = true;
            }
            return Ok(emit_result(&result.to_json(), options.json, options.quiet));
        }
        let payload = outbound::error_payload(&format!(
            "Platform '{platform_name}' is not configured or enabled for this profile. Looked in: \
             {} (.env/config.yaml) and the environment.",
            root.display()
        ));
        return Ok(emit_result(&payload, options.json, options.quiet));
    }
    if let Some(skipped) = outbound::maybe_skip_cron_duplicate_send(
        &process_env,
        &resolved.platform,
        &resolved.chat_id,
        resolved.thread_id.as_deref(),
    ) {
        return Ok(emit_result(&skipped.to_json(), options.json, options.quiet));
    }
    let mut result = messenger
        .send_outbound(&resolved, &message, &send_options)
        .await;
    if result.success
        && outbound::mirror_sent_message(
            root,
            &resolved.platform,
            &resolved.chat_id,
            resolved.thread_id.as_deref(),
            &message,
            "cli",
            std::env::var("HERMES_SESSION_USER_ID").ok().as_deref(),
        )
    {
        result.mirrored = true;
    }
    Ok(emit_result(&result.to_json(), options.json, options.quiet))
}

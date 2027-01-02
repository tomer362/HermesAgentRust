//! `hermes hooks` — inspect and manage shell-script hooks.
//!
//! Ports upstream `hermes_cli/hooks.py` and the read/consent half of `agent/shell_hooks.py`:
//! parse the `hooks:` config block, list hooks with their consent state, revoke allowlist
//! entries, fire hooks against synthetic payloads (showing the Hermes wire-shape directive the
//! dispatcher would act on) and health-check each script.

use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::document as doc;
use hermes_tools::plugins::shell_hooks::{
    ALLOWLIST_FILENAME, ShellHookSpec as Hook, VALID_HOOKS, find_approval, is_tool_event,
    load_allowlist, matcher_matches, parse_shell_hooks, run_once_in, script_is_executable,
    script_mtime, wire_payload,
};
use hermes_tools::profile_config::read_config;
use serde_json::{Value, json};

fn warn(message: String) {
    eprintln!("WARNING {message}");
}

/// Upstream `_parse_hooks`: malformed entries warn and are skipped, never fatal.
fn hooks(config: &Value) -> Vec<Hook> {
    parse_shell_hooks(config, warn)
}

#[derive(Clone, Debug, PartialEq)]
struct Webhook {
    url: String,
    label: String,
    events: Vec<String>,
    signed: bool,
    matcher: Option<String>,
    timeout: u64,
}

/// Upstream `outbound_webhooks.iter_configured_targets`.
fn webhooks(config: &Value, root: &Path) -> Vec<Webhook> {
    let Some(entries) = doc::get_path(config, "hooks.outbound")
        .ok()
        .flatten()
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let env = hermes_config::credentials::ProfileEnv::load(root);
    entries
        .iter()
        .filter_map(|entry| {
            let entry = entry.as_object()?;
            let url = entry.get("url").and_then(Value::as_str)?.trim();
            let lower = url.to_lowercase();
            if url.is_empty() || !(lower.starts_with("http://") || lower.starts_with("https://")) {
                return None;
            }
            let events = entry
                .get("events")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(Value::as_str)
                .filter(|event| VALID_HOOKS.contains(event))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if events.is_empty() {
                return None;
            }
            let matcher = entry
                .get("matcher")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|matcher| !matcher.is_empty())
                .filter(|_| events.iter().any(|event| is_tool_event(event)))
                .map(str::to_owned);
            let timeout = entry
                .get("timeout")
                .map_or(Some(10), |value| {
                    value
                        .as_i64()
                        .or_else(|| value.as_f64().map(|float| float as i64))
                        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
                })
                .unwrap_or(10)
                .clamp(1, 60) as u64;
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            // `secret_env` (an env var name) wins over an inline `secret`.
            let signed = match entry
                .get("secret_env")
                .and_then(Value::as_str)
                .map(str::trim)
            {
                Some(var) if !var.is_empty() => env
                    .resolve(var, |name| std::env::var(name).ok())
                    .is_some_and(|value| !value.is_empty()),
                _ => entry
                    .get("secret")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.is_empty()),
            };
            Some(Webhook {
                url: url.to_owned(),
                label: if name.is_empty() { url } else { name }.to_owned(),
                events,
                signed,
                matcher,
                timeout,
            })
        })
        .collect()
}

fn allowlist(root: &Path) -> Vec<Value> {
    load_allowlist(root)
}

fn approval<'a>(approvals: &'a [Value], hook: &Hook) -> Option<&'a Value> {
    find_approval(approvals, &hook.event, &hook.command)
}

/// Python `repr` of a matcher string.
fn py_repr(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

fn matcher_part(matcher: Option<&String>) -> String {
    matcher
        .map(|matcher| format!(" matcher={}", py_repr(matcher)))
        .unwrap_or_default()
}

/// Python `str(round(value, 3))` for an elapsed time.
fn py_seconds(value: f64) -> String {
    let rounded = (value * 1000.0).round() / 1000.0;
    let text = format!("{rounded}");
    if text.contains('.') {
        text
    } else {
        format!("{text}.0")
    }
}

/// List configured shell hooks and their consent state.
pub fn list(root: &Path) -> Result<()> {
    let source = read_config(root)?;
    let config = doc::merged_config(&source).context("parse profile config")?;
    let hooks = hooks(&config);
    let outbound = webhooks(&config, root);
    if hooks.is_empty() && outbound.is_empty() {
        println!("No shell hooks or outbound webhooks configured in ~/.hermes/config.yaml.");
        println!("See `hermes hooks --help` or");
        println!("    website/docs/user-guide/features/hooks.md");
        println!("for the config schema and worked examples.");
        return Ok(());
    }
    if hooks.is_empty() {
        println!("No shell hooks configured in ~/.hermes/config.yaml.");
    } else {
        let approvals = allowlist(root);
        println!("Configured shell hooks ({} total):\n", hooks.len());
        let mut event = String::new();
        for hook in &hooks {
            if hook.event != event {
                if !event.is_empty() {
                    println!();
                }
                event = hook.event.clone();
                println!("  [{event}]");
            }
            let entry = approval(&approvals, hook);
            let status = if entry.is_some() {
                "\u{2713} allowed"
            } else {
                "\u{2717} not allowlisted"
            };
            println!(
                "    - {}{} (timeout={}s, {status})",
                hook.command,
                matcher_part(hook.matcher.as_ref()),
                hook.timeout
            );
            if let Some(entry) = entry
                && let Some(approved_at) = entry
                    .get("approved_at")
                    .and_then(Value::as_str)
                    .filter(|stamp| !stamp.is_empty())
            {
                println!("      approved_at: {approved_at}");
                if let Some((true, at, now)) = mtime_drift(entry, &hook.command) {
                    println!(
                        "      \u{26a0} script modified since approval (was {at}, now {now}) \u{2014} run `hermes hooks doctor` to re-validate"
                    );
                }
            }
        }
        println!();
    }
    if !outbound.is_empty() {
        println!("Configured outbound webhooks ({} total):\n", outbound.len());
        for target in &outbound {
            println!("  - {}", target.label);
            println!("      url:     {}", target.url);
            println!(
                "      events:  {}{} (timeout={}s, {})",
                target.events.join(", "),
                matcher_part(target.matcher.as_ref()),
                target.timeout,
                if target.signed { "signed" } else { "UNSIGNED" }
            );
        }
        println!();
    }
    Ok(())
}

/// Remove every allowlist entry for one exact command string.
pub fn revoke(root: &Path, command: &str) -> Result<()> {
    let _lock = hermes_config::file_lock::FileLock::acquire(
        &root.join(format!("{ALLOWLIST_FILENAME}.lock")),
    )?;
    let path = root.join(ALLOWLIST_FILENAME);
    let mut store = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok())
        .filter(|value| value.get("approvals").is_some_and(Value::is_array))
        .unwrap_or_else(|| json!({"approvals": []}));
    let approvals = store
        .get_mut("approvals")
        .and_then(Value::as_array_mut)
        .expect("approvals array checked above");
    let before = approvals.len();
    approvals.retain(|entry| {
        !(entry.is_object() && entry.get("command").and_then(Value::as_str) == Some(command))
    });
    let removed = before - approvals.len();
    if removed == 0 {
        println!("No allowlist entry found for command: {command}");
        return Ok(());
    }
    let mut temporary = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer_pretty(&mut temporary, &store)?;
    temporary.as_file_mut().write_all(b"\n")?;
    temporary.persist(&path).context("write allowlist")?;
    println!("Removed {removed} allowlist entry/entries for: {command}");
    println!(
        "Note: a running gateway stops running it within about 30 seconds (unless --accept-hooks / HERMES_ACCEPT_HOOKS / hooks_auto_accept approves every hook there); other running processes keep it until they restart."
    );
    Ok(())
}

/// `(drifted, mtime_at_approval, mtime_now)`; `None` when either mtime is unknown. The
/// comparison is the string comparison upstream makes.
fn mtime_drift(entry: &Value, command: &str) -> Option<(bool, String, String)> {
    let now = script_mtime(command)?;
    let at = entry
        .get("script_mtime_at_approval")
        .and_then(Value::as_str)
        .filter(|stamp| !stamp.is_empty())?
        .to_owned();
    Some((now > at, at, now))
}

/// Event keys of the `hooks:` block in file order.
fn event_order(source: &str) -> Vec<String> {
    use saphyr::{LoadableYamlNode, Yaml};
    let Ok(documents) = Yaml::load_from_str(source) else {
        return Vec::new();
    };
    let Some(hooks) = documents
        .first()
        .and_then(|document| document.as_mapping_get("hooks"))
        .and_then(|block| block.as_mapping())
    else {
        return Vec::new();
    };
    hooks
        .keys()
        .filter_map(|key| key.as_str().map(str::to_owned))
        .collect()
}

/// Check each configured hook's script presence/exec bit, allowlist status, mtime drift and,
/// when allowlisted and runnable, a synthetic JSON smoke test. Returns `true` when healthy.
pub async fn doctor(root: &Path) -> Result<bool> {
    let source = read_config(root)?;
    let config = doc::merged_config(&source).context("parse profile config")?;
    let mut specs = hooks(&config);
    // `doctor` walks the config in file order (the `list` view sorts by event instead).
    let order = event_order(&source);
    specs.sort_by_key(|hook| order.iter().position(|event| *event == hook.event));
    if specs.is_empty() {
        println!("No shell hooks configured \u{2014} nothing to check.");
        return Ok(true);
    }
    let approvals = allowlist(root);
    println!("Checking {} configured shell hook(s)...\n", specs.len());
    let mut problems = 0;
    for hook in &specs {
        println!("  [{}] {}", hook.event, hook.command);
        problems += doctor_one(hook, &approvals, root).await;
        println!();
    }
    if problems > 0 {
        println!("{problems} issue(s) found.  Fix before relying on these hooks.");
    } else {
        println!("All shell hooks look healthy.");
    }
    Ok(problems == 0)
}

async fn doctor_one(hook: &Hook, approvals: &[Value], root: &Path) -> usize {
    let mut problems = 0;
    let executable = script_is_executable(&hook.command);
    if executable {
        println!("      \u{2713} script exists and is executable");
    } else {
        problems += 1;
        println!(
            "      \u{2717} script missing or not executable (chmod +x the file, or fix the path)"
        );
    }
    let entry = approval(approvals, hook);
    match entry {
        Some(entry) => {
            let at = entry
                .get("approved_at")
                .and_then(Value::as_str)
                .unwrap_or("?");
            println!("      \u{2713} allowlisted (approved {at})");
        }
        None => {
            problems += 1;
            println!(
                "      \u{2717} not allowlisted \u{2014} hook will NOT fire at runtime (run with --accept-hooks once, or confirm at the TTY prompt)"
            );
        }
    }
    if let Some(entry) = entry
        && entry
            .get("script_mtime_at_approval")
            .and_then(Value::as_str)
            .is_some_and(|stamp| !stamp.is_empty())
        && let Some((drift, at, now)) = mtime_drift(entry, &hook.command)
    {
        if drift {
            problems += 1;
            println!(
                "      \u{26a0} script modified since approval (was {at}, now {now}) \u{2014} review changes, then `hermes hooks revoke` + re-approve to refresh"
            );
        } else if at == now {
            println!("      \u{2713} script unchanged since approval");
        }
    }
    if entry.is_none() {
        println!(
            "      \u{2139} skipped JSON smoke test \u{2014} not allowlisted yet. Approve the hook first (via TTY prompt or --accept-hooks), then re-run `hermes hooks doctor`."
        );
    } else if executable {
        let kwargs = match default_kwargs(&hook.event) {
            Value::Null => json!({"extra": {}}),
            other => other,
        };
        let result = run_once_in(root, hook, &wire_payload(&hook.event, &kwargs, root)).await;
        if result.timed_out {
            problems += 1;
            println!(
                "      \u{2717} timed out after {}s on synthetic payload (timeout={}s)",
                py_seconds(result.elapsed),
                hook.timeout
            );
        } else if let Some(error) = &result.error {
            problems += 1;
            println!("      \u{2717} execution error: {error}");
        } else {
            let rc = result
                .returncode
                .map_or("None".to_owned(), |code| code.to_string());
            let elapsed = py_seconds(result.elapsed);
            let stdout = result.stdout.trim();
            if stdout.is_empty() {
                println!(
                    "      \u{2713} ran clean with empty stdout (exit={rc}, {elapsed}s) \u{2014} hook is observer-only"
                );
            } else if serde_json::from_str::<Value>(stdout).is_ok() {
                println!(
                    "      \u{2713} produced valid JSON on synthetic payload (exit={rc}, {elapsed}s)"
                );
            } else {
                problems += 1;
                println!(
                    "      \u{2717} stdout was not valid JSON (exit={rc}, {elapsed}s): {}",
                    truncate(stdout, 120)
                );
            }
        }
    }
    problems
}

/// Synthetic kwargs per event (upstream `_DEFAULT_PAYLOADS`); `Null` when the event has none.
fn default_kwargs(event: &str) -> Value {
    match event {
        "pre_tool_call" | "post_tool_call" => {
            let mut kwargs = json!({
                "tool_name": "terminal",
                "args": {"command": "echo hello"},
                "session_id": "test-session",
                "task_id": "test-task",
                "tool_call_id": "test-call",
            });
            if event == "post_tool_call" {
                kwargs["result"] = json!("{\"output\": \"hello\"}");
                kwargs["duration_ms"] = json!(42);
            }
            kwargs
        }
        "pre_llm_call" => json!({
            "session_id": "test-session",
            "user_message": "What is the weather?",
            "conversation_history": [],
            "is_first_turn": true,
            "model": "gpt-4",
            "platform": "cli",
        }),
        "post_llm_call" => json!({
            "session_id": "test-session",
            "model": "gpt-4",
            "platform": "cli",
        }),
        "pre_verify" => json!({
            "session_id": "test-session",
            "platform": "cli",
            "model": "gpt-4",
            "coding": true,
            "attempt": 0,
            "final_response": "All done — the change is applied.",
            "changed_paths": ["src/app.tsx"],
        }),
        "on_session_start" => json!({"session_id": "test-session"}),
        "on_session_open" => json!({
            "session_id": "test-session",
            "platform": "cli",
            "reason": "create",
        }),
        "on_session_end" => json!({
            "session_id": "test-session",
            "task_id": "test-task",
            "turn_id": "test-turn",
            "completed": true,
            "failed": false,
            "interrupted": false,
            "turn_exit_reason": "text_response(stop)",
            "model": "gpt-4",
            "platform": "cli",
        }),
        "on_session_finalize" | "on_session_reset" => json!({"session_id": "test-session"}),
        "on_session_delete" => json!({
            "session_id": "test-session",
            "reason": "delete",
            "profile": "default",
        }),
        "pre_api_request" => json!({
            "session_id": "test-session",
            "task_id": "test-task",
            "platform": "cli",
            "model": "claude-sonnet-4-6",
            "provider": "anthropic",
            "base_url": "https://api.anthropic.com",
            "api_mode": "anthropic_messages",
            "api_call_count": 1,
            "message_count": 4,
            "tool_count": 12,
            "approx_input_tokens": 2048,
            "request_char_count": 8192,
            "max_tokens": 4096,
        }),
        "post_api_request" => json!({
            "session_id": "test-session",
            "task_id": "test-task",
            "platform": "cli",
            "model": "claude-sonnet-4-6",
            "provider": "anthropic",
            "base_url": "https://api.anthropic.com",
            "api_mode": "anthropic_messages",
            "api_call_count": 1,
            "api_duration": 1.234,
            "started_at": 1756000000.0,
            "ended_at": 1756000001.234,
            "first_chunk_at": 1756000000.512,
            "finish_reason": "stop",
            "message_count": 4,
            "response_model": "claude-sonnet-4-6",
            "usage": {"input_tokens": 2048, "output_tokens": 512},
            "context_length": 200000,
            "assistant_content_chars": 1200,
            "assistant_tool_call_count": 0,
            "moa_references": null,
        }),
        "pre_auxiliary_call" => json!({
            "aux_task": "title_generation",
            "session_id": "test-session",
            "task_id": "test-task",
            "turn_id": "test-turn",
            "api_request_id": "aux-0123abcd",
            "platform": "cli",
            "model": "claude-haiku-4-5",
            "provider": "anthropic",
            "base_url": "https://api.anthropic.com",
            "api_mode": "anthropic_messages",
            "api_call_count": 1,
            "retry_count": 0,
            "streaming": false,
            "message_count": 2,
            "tool_count": 0,
            "approx_input_tokens": 256,
            "request_char_count": 1024,
            "max_tokens": 64,
        }),
        "post_auxiliary_call" => json!({
            "aux_task": "title_generation",
            "session_id": "test-session",
            "task_id": "test-task",
            "turn_id": "test-turn",
            "api_request_id": "aux-0123abcd",
            "platform": "cli",
            "model": "claude-haiku-4-5",
            "provider": "anthropic",
            "base_url": "https://api.anthropic.com",
            "api_mode": "anthropic_messages",
            "api_call_count": 1,
            "retry_count": 0,
            "streaming": false,
            "api_duration": 0.42,
            "started_at": 1756000000.0,
            "ended_at": 1756000000.42,
            "finish_reason": "stop",
            "response_model": "claude-haiku-4-5",
            "usage": {"input_tokens": 256, "output_tokens": 12},
            "assistant_content_chars": 40,
            "assistant_tool_call_count": 0,
            "error": null,
            "error_type": null,
        }),
        "post_curator_run" => json!({
            "run_dir": "/home/user/.hermes/logs/curator/20260101-000000",
            "run_json_path": "/home/user/.hermes/logs/curator/20260101-000000/run.json",
            "report_md_path": "/home/user/.hermes/logs/curator/20260101-000000/REPORT.md",
            "dry_run": false,
        }),
        "subagent_stop" => json!({
            "parent_session_id": "parent-sess",
            "child_role": null,
            "child_summary": "Synthetic summary for hooks test",
            "child_status": "completed",
            "tool_call_history": [{
                "tool_name": "write_file",
                "tool_input": {
                    "argument_keys": ["content", "path"],
                    "targets": {"path": "notes/report.txt"}
                },
                "input_bytes": 128,
                "output_bytes": 32,
                "status": "ok",
            }],
            "duration_ms": 1234,
        }),
        _ => Value::Null,
    }
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_owned()
    } else {
        format!("{}...", text.chars().take(limit - 3).collect::<String>())
    }
}

/// Fire the configured hooks for one event with a synthetic payload.
pub async fn test(
    root: &Path,
    event: &str,
    for_tool: Option<&str>,
    payload_file: Option<&Path>,
) -> Result<()> {
    if !VALID_HOOKS.contains(&event) {
        println!("Unknown event: {}", py_repr(event));
        println!("Valid events: {}", VALID_HOOKS.join(", "));
        return Ok(());
    }
    let source = read_config(root)?;
    let config = doc::merged_config(&source).context("parse profile config")?;
    let mut kwargs = match default_kwargs(event) {
        Value::Null => json!({"session_id": "test-session"}),
        other => other,
    };
    if let Some(tool) = for_tool.filter(|tool| !tool.is_empty()) {
        kwargs["tool_name"] = json!(tool);
    }
    if let Some(path) = payload_file {
        let loaded = fs::read(path)
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                let text = String::from_utf8_lossy(&bytes);
                serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
                    .map_err(|error| error.to_string())
            });
        match loaded {
            Ok(Value::Object(custom)) => {
                if let Some(object) = kwargs.as_object_mut() {
                    object.extend(custom);
                }
            }
            Ok(_) => println!("Warning: {} is not a JSON object; ignoring", path.display()),
            Err(error) => {
                println!("Error reading payload file: {error}");
                return Ok(());
            }
        }
    }
    let for_tool = for_tool.filter(|tool| !tool.is_empty());
    let mut specs = hooks(&config)
        .into_iter()
        .filter(|hook| hook.event == event)
        .collect::<Vec<_>>();
    if let Some(tool) = for_tool {
        specs.retain(|hook| {
            !is_tool_event(&hook.event) || matcher_matches(hook.matcher.as_deref(), Some(tool))
        });
    }
    let profile_env = hermes_config::credentials::ProfileEnv::load(root);
    let env = |name: &str| profile_env.resolve(name, |key| std::env::var(key).ok());
    let outbound_targets = hermes_gateway::webhook::iter_configured_targets(&config, &env)
        .into_iter()
        .filter(|target| target.events.iter().any(|name| name == event))
        .collect::<Vec<_>>();
    if specs.is_empty() {
        println!("No shell hooks configured for event: {event}");
        if let Some(tool) = for_tool {
            println!("(with matcher filter --for-tool={tool})");
        }
        if outbound_targets.is_empty() {
            return Ok(());
        }
    }
    if !specs.is_empty() {
        let payload = wire_payload(event, &kwargs, root);
        println!("Firing {} hook(s) for event '{event}':\n", specs.len());
        for hook in specs {
            println!("  \u{2192} {}", hook.command);
            let result = run_once_in(root, &hook, &payload).await;
            if let Some(error) = &result.error {
                println!("      \u{2717} error: {error}");
            } else if result.timed_out {
                println!(
                    "      \u{2717} timed out after {}s",
                    py_seconds(result.elapsed)
                );
            } else {
                println!(
                    "      exit={}  elapsed={}s",
                    result
                        .returncode
                        .map_or("None".to_owned(), |code| code.to_string()),
                    py_seconds(result.elapsed)
                );
                for (stream, text) in [("stdout", &result.stdout), ("stderr", &result.stderr)] {
                    let text = text.trim();
                    if !text.is_empty() {
                        println!("      {stream}: {}", truncate(text, 400));
                    }
                }
            }
            match &result.parsed {
                Some(parsed) => println!("      parsed (Hermes wire shape): {parsed}"),
                None => {
                    println!(
                        "      parsed: <none \u{2014} hook contributed nothing to the dispatcher>"
                    )
                }
            }
            println!();
        }
    }
    if !outbound_targets.is_empty() {
        let profile = root
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|_| {
                root.parent()
                    .and_then(|parent| parent.file_name())
                    .and_then(|name| name.to_str())
                    == Some("profiles")
            })
            .unwrap_or("default")
            .to_owned();
        let safe_mode = hermes_gateway::webhook::safe_mode_enabled(&env);
        let dispatcher = hermes_gateway::webhook::OutboundWebhookDispatcher::new(
            outbound_targets.clone(),
            profile,
            safe_mode,
        );
        println!(
            "Firing outbound webhook(s) for event '{event}':\n  targets: {}",
            outbound_targets.len()
        );
        let map = kwargs.as_object().cloned().unwrap_or_default();
        let outcomes = dispatcher.dispatch_now(event, &map).await;
        if outcomes.is_empty() {
            println!("  (no outbound webhook matched this event/matcher)");
        }
        for outcome in outcomes {
            if outcome.success {
                println!(
                    "  \u{2713} {} ({}) HTTP {:?}",
                    outcome.label, outcome.event, outcome.status
                );
            } else {
                println!(
                    "  \u{2717} {} ({}) failed after {} attempt(s): {}",
                    outcome.label,
                    outcome.event,
                    outcome.attempts,
                    outcome.error.as_deref().unwrap_or("delivery failed")
                );
            }
        }
        println!();
    }
    Ok(())
}

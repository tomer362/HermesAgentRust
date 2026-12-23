//! `hermes hooks` — inspect and manage shell-script hooks.
//!
//! Ports upstream `hermes_cli/hooks.py` and the read/consent half of `agent/shell_hooks.py`:
//! parse the `hooks:` config block, list hooks with their consent state, revoke allowlist
//! entries, fire hooks against synthetic payloads (showing the Hermes wire-shape directive the
//! dispatcher would act on) and health-check each script.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hermes_config::document as doc;
use hermes_tools::profile_config::read_config;
use serde_json::{Value, json};

const ALLOWLIST: &str = "shell-hooks-allowlist.json";
const DEFAULT_TIMEOUT: u64 = 60;
const MAX_TIMEOUT: u64 = 300;
const BLOCK_EXIT_CODE: i32 = 2;
const DEFAULT_BLOCK_MESSAGE: &str = "Blocked by shell hook.";
const STDERR_MESSAGE_LIMIT: usize = 400;
const RESERVED: [&str; 2] = ["output_spill", "outbound"];
const SHELL_UNSUPPORTED: [&str; 1] = ["transform_api_error_classification"];
const SCRIPT_EXTENSIONS: [&str; 13] = [
    ".sh", ".bash", ".zsh", ".fish", ".py", ".pyw", ".rb", ".pl", ".lua", ".js", ".mjs", ".cjs",
    ".ts",
];

/// Upstream `hermes_cli.plugins.VALID_HOOKS`.
const VALID_HOOKS: [&str; 50] = [
    "agent_loop_stopped",
    "api_request_error",
    "gateway_platform_event",
    "kanban_task_blocked",
    "kanban_task_claimed",
    "kanban_task_completed",
    "on_human_input_request",
    "on_human_input_resolved",
    "on_interim_message",
    "on_kanban_dispatch_tick",
    "on_kanban_task_updated",
    "on_kanban_worker_exited",
    "on_kanban_worker_spawned",
    "on_kanban_worker_stale_claim",
    "on_room_member_activity",
    "on_session_delete",
    "on_session_end",
    "on_session_finalize",
    "on_session_open",
    "on_session_prompt",
    "on_session_prompt_settled",
    "on_session_reset",
    "on_session_start",
    "on_skill_lifecycle",
    "on_stream_delta",
    "on_stream_end",
    "on_stream_start",
    "post_api_request",
    "post_approval_response",
    "post_auxiliary_call",
    "post_compaction",
    "post_curator_run",
    "post_gateway_admission",
    "post_llm_call",
    "post_tool_call",
    "pre_api_request",
    "pre_approval_request",
    "pre_auxiliary_call",
    "pre_command",
    "pre_gateway_dispatch",
    "pre_llm_call",
    "pre_tool_call",
    "pre_transcription",
    "pre_verify",
    "subagent_start",
    "subagent_stop",
    "transform_api_error_classification",
    "transform_llm_output",
    "transform_terminal_output",
    "transform_tool_result",
];

fn is_tool_event(event: &str) -> bool {
    matches!(event, "pre_tool_call" | "post_tool_call")
}

#[derive(Clone, Debug, PartialEq)]
struct Hook {
    event: String,
    command: String,
    matcher: Option<String>,
    timeout: u64,
    fail_closed: bool,
}

fn warn(message: String) {
    eprintln!("WARNING {message}");
}

/// Upstream `_parse_hooks`: malformed entries warn and are skipped, never fatal.
fn hooks(config: &Value) -> Vec<Hook> {
    let Some(block) = doc::get_path(config, "hooks").ok().flatten() else {
        return Vec::new();
    };
    let Some(events) = block.as_object() else {
        return Vec::new();
    };
    let mut hooks = Vec::new();
    for (event, entries) in events {
        if RESERVED.contains(&event.as_str()) || SHELL_UNSUPPORTED.contains(&event.as_str()) {
            continue;
        }
        if !VALID_HOOKS.contains(&event.as_str()) {
            warn(format!("unknown hook event {event:?} in hooks: config"));
            continue;
        }
        if entries.is_null() {
            continue;
        }
        let Some(entries) = entries.as_array() else {
            warn(format!("hooks.{event} must be a list of hook definitions"));
            continue;
        };
        for (index, entry) in entries.iter().enumerate() {
            let Some(entry) = entry.as_object() else {
                warn(format!(
                    "hooks.{event}[{index}] must be a mapping with a 'command' key"
                ));
                continue;
            };
            let Some(command) = entry
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|command| !command.is_empty())
            else {
                warn(format!(
                    "hooks.{event}[{index}] is missing a non-empty 'command' field"
                ));
                continue;
            };
            let matcher = entry
                .get("matcher")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|matcher| !matcher.is_empty() && is_tool_event(event))
                .map(str::to_owned);
            let timeout = match entry.get("timeout") {
                None => DEFAULT_TIMEOUT,
                Some(value) => match value
                    .as_i64()
                    .or_else(|| value.as_f64().map(|float| float as i64))
                    .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
                {
                    Some(seconds) if seconds < 1 => DEFAULT_TIMEOUT,
                    Some(seconds) => (seconds as u64).min(MAX_TIMEOUT),
                    None => DEFAULT_TIMEOUT,
                },
            };
            let fail_closed = entry
                .get("fail_closed")
                .or_else(|| entry.get("failClosed"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && event == "pre_tool_call";
            hooks.push(Hook {
                event: event.clone(),
                command: command.to_owned(),
                matcher,
                timeout,
                fail_closed,
            });
        }
    }
    // Events iterate alphabetically (config maps are ordered); entries keep their config order.
    hooks.sort_by(|left, right| left.event.cmp(&right.event));
    hooks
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
    fs::read_to_string(root.join(ALLOWLIST))
        .ok()
        .and_then(|text| {
            serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}').trim()).ok()
        })
        .and_then(|value| value.get("approvals").and_then(Value::as_array).cloned())
        .unwrap_or_default()
}

fn approval<'a>(approvals: &'a [Value], hook: &Hook) -> Option<&'a Value> {
    approvals.iter().find(|entry| {
        entry.get("event").and_then(Value::as_str) == Some(hook.event.as_str())
            && entry.get("command").and_then(Value::as_str) == Some(hook.command.as_str())
    })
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
    let _lock =
        hermes_config::file_lock::FileLock::acquire(&root.join(format!("{ALLOWLIST}.lock")))?;
    let path = root.join(ALLOWLIST);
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

/// POSIX `shlex.split`; `None` on unbalanced quotes.
fn split_command_line(line: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                started = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        other => current.push(other),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            escaped @ ('"' | '\\' | '$' | '`') => current.push(escaped),
                            '\n' => {}
                            other => {
                                current.push('\\');
                                current.push(other);
                            }
                        },
                        other => current.push(other),
                    }
                }
            }
            '\\' => {
                started = true;
                let next = chars.next()?;
                if next != '\n' {
                    current.push(next);
                }
            }
            ch if ch.is_whitespace() => {
                if started {
                    tokens.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            other => {
                started = true;
                current.push(other);
            }
        }
    }
    if started {
        tokens.push(current);
    }
    Some(tokens)
}

fn expand_user(text: &str) -> String {
    let home = || {
        std::env::var("HOME")
            .ok()
            .or_else(|| std::env::var("USERPROFILE").ok())
    };
    if text == "~" {
        return home().unwrap_or_else(|| text.to_owned());
    }
    match (text.strip_prefix("~/"), home()) {
        (Some(rest), Some(home)) => format!("{}/{rest}", home.trim_end_matches('/')),
        _ => text.to_owned(),
    }
}

/// Upstream `_command_script_path`: first token with a script extension, else the first
/// path-like token, else the first token.
fn command_script_path(command: &str) -> String {
    let Some(parts) = split_command_line(command) else {
        return command.to_owned();
    };
    if parts.is_empty() {
        return command.to_owned();
    }
    parts
        .iter()
        .find(|part| {
            let lower = part.to_lowercase();
            SCRIPT_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
        })
        .or_else(|| {
            parts
                .iter()
                .find(|part| part.contains('/') || part.starts_with('~'))
        })
        .unwrap_or(&parts[0])
        .clone()
}

/// Upstream `script_mtime_iso`: `datetime.isoformat()` of the mtime with `Z` for UTC.
fn script_mtime(command: &str) -> Option<String> {
    let path = command_script_path(command);
    let modified = fs::metadata(expand_user(&path)).ok()?.modified().ok()?;
    let stamp = chrono::DateTime::<chrono::Utc>::from(modified);
    let micros = stamp.timestamp_subsec_micros();
    let base = stamp.format("%Y-%m-%dT%H:%M:%S");
    Some(if micros == 0 {
        format!("{base}Z")
    } else {
        format!("{base}.{micros:06}Z")
    })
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

/// Upstream `script_is_executable`: a bare script needs X_OK, an interpreter-prefixed one R_OK.
fn script_is_executable(command: &str) -> bool {
    let path = command_script_path(command);
    let expanded = PathBuf::from(expand_user(&path));
    if !expanded.is_file() {
        return false;
    }
    let Some(argv) = split_command_line(command) else {
        return false;
    };
    let bare = argv.first().is_some_and(|first| *first == path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&expanded)
            .map(|m| m.permissions().mode())
            .unwrap_or(0);
        if bare {
            mode & 0o111 != 0
        } else {
            mode & 0o444 != 0
        }
    }
    #[cfg(not(unix))]
    {
        let _ = bare;
        true
    }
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
        let result = run_once(hook, &wire_payload(&hook.event, &kwargs, root)).await;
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

fn wire_payload(event: &str, kwargs: &Value, root: &Path) -> Value {
    let mut extra = kwargs.as_object().cloned().unwrap_or_default();
    for key in ["tool_name", "args", "session_id", "parent_session_id"] {
        extra.remove(key);
    }
    extra.insert("kanban_task_id".to_owned(), Value::Null);
    let tool_name = kwargs.get("tool_name").cloned().unwrap_or(Value::Null);
    let tool_input = kwargs
        .get("args")
        .filter(|args| args.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    let session_id = kwargs
        .get("session_id")
        .or_else(|| kwargs.get("parent_session_id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    json!({
        "hook_event_name": event,
        "tool_name": tool_name,
        "tool_input": tool_input,
        "session_id": session_id,
        "cwd": std::env::current_dir().map(|path| path.to_string_lossy().into_owned()).unwrap_or_default(),
        "profile": profile_name(root),
        "extra": extra,
    })
}

fn profile_name(root: &Path) -> String {
    if root
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
    {
        root.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("(unknown)")
            .to_owned()
    } else {
        "(default)".to_owned()
    }
}

fn matcher_matches(hook: &Hook, tool: Option<&str>) -> bool {
    let Some(matcher) = &hook.matcher else {
        return true;
    };
    let Some(tool) = tool else {
        return false;
    };
    // Python `re.match`: anchored at the start only; an invalid regex falls back to equality.
    regex::Regex::new(&format!("^(?:{matcher})"))
        .map_or(tool == matcher, |regex| regex.is_match(tool))
}

struct HookRun {
    returncode: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
    elapsed: f64,
    error: Option<String>,
    /// The Hermes wire-shape directive the dispatcher would act on (upstream `_evaluate_result`).
    parsed: Option<Value>,
}

impl HookRun {
    fn failed(error: String) -> Self {
        Self {
            returncode: None,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
            elapsed: 0.0,
            error: Some(error),
            parsed: None,
        }
    }
}

/// Upstream `_windows_script_argv`: CreateProcess has no shebang support, so an existing
/// `.sh`/`.bash` script is started with bash and a `.py` one with python.
#[cfg(windows)]
fn windows_script_argv(mut argv: Vec<String>) -> Vec<String> {
    let extension = Path::new(&argv[0])
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()));
    let interpreter = match extension.as_deref() {
        Some(".sh" | ".bash") => "bash",
        Some(".py") => "python",
        _ => return argv,
    };
    if !Path::new(&argv[0]).is_file() {
        return argv;
    }
    argv.insert(0, interpreter.to_owned());
    argv
}

async fn spawn(hook: &Hook, payload: &Value) -> HookRun {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let argv = match split_command_line(&expand_user(&hook.command)) {
        Some(argv) => argv,
        None => {
            return HookRun::failed(format!(
                "command {:?} cannot be parsed: No closing quotation",
                hook.command
            ));
        }
    };
    if argv.is_empty() {
        return HookRun::failed("empty command".to_owned());
    }
    #[cfg(windows)]
    let argv = windows_script_argv(argv);
    let Some((program, args)) = argv.split_first() else {
        return HookRun::failed("empty command".to_owned());
    };
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let started = std::time::Instant::now();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return HookRun::failed(match error.kind() {
                std::io::ErrorKind::NotFound => "command not found".to_owned(),
                std::io::ErrorKind::PermissionDenied => "command not executable".to_owned(),
                _ if cfg!(windows) && error.raw_os_error() == Some(193) => format!(
                    "{program:?} cannot be run directly on Windows (there is no shebang support): start it with its interpreter, e.g. 'bash <path>'"
                ),
                _ => error.to_string(),
            });
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let text = payload.to_string();
        tokio::spawn(async move {
            let _ = stdin.write_all(text.as_bytes()).await;
        });
    }
    match tokio::time::timeout(
        std::time::Duration::from_secs(hook.timeout),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(output)) => HookRun {
            returncode: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            timed_out: false,
            elapsed: started.elapsed().as_secs_f64(),
            error: None,
            parsed: None,
        },
        Ok(Err(error)) => HookRun::failed(error.to_string()),
        Err(_) => HookRun {
            returncode: None,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: true,
            elapsed: started.elapsed().as_secs_f64(),
            error: None,
            parsed: None,
        },
    }
}

fn block_message(primary: Option<&Value>, secondary: Option<&Value>) -> String {
    [primary, secondary]
        .into_iter()
        .flatten()
        .find(|value| !value.is_null() && value.as_str() != Some(""))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .unwrap_or(DEFAULT_BLOCK_MESSAGE)
        .to_owned()
}

/// Upstream `_parse_response`: translate stdout JSON into a Hermes wire-shape dict.
fn parse_response(event: &str, stdout: &str) -> Option<Value> {
    let stdout = stdout.trim();
    if stdout.is_empty() {
        return None;
    }
    let data: Value = serde_json::from_str(stdout).ok()?;
    let data = data.as_object()?;
    let text = |key: &str| data.get(key).and_then(Value::as_str);
    let context = || {
        text("context")
            .filter(|context| !context.trim().is_empty())
            .map(|context| json!({"context": context}))
    };
    let dialect_block = || {
        for (verb, primary, secondary) in [
            ("action", "message", "reason"),
            ("decision", "reason", "message"),
        ] {
            if text(verb) == Some("block") {
                return Some(json!({
                    "action": "block",
                    "message": block_message(data.get(primary), data.get(secondary)),
                }));
            }
        }
        None
    };
    match event {
        "pre_tool_call" => {
            if let Some(block) = dialect_block() {
                return Some(block);
            }
            for (verb, payload) in [("action", "args"), ("decision", "tool_input")] {
                if text(verb) == Some("modify")
                    && let Some(args) = data.get(payload).filter(|value| value.is_object())
                {
                    return Some(json!({"action": "modify", "args": args}));
                }
            }
            if text("action") == Some("approve") {
                let mut directive = serde_json::Map::new();
                directive.insert("action".to_owned(), json!("approve"));
                for key in ["message", "rule_key"] {
                    if let Some(value) = text(key).map(str::trim).filter(|value| !value.is_empty())
                    {
                        directive.insert(key.to_owned(), json!(value));
                    }
                }
                return Some(Value::Object(directive));
            }
            None
        }
        "pre_verify" => {
            let action = data
                .get("action")
                .or_else(|| data.get("decision"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            let message = text("message")
                .filter(|message| !message.is_empty())
                .or_else(|| text("reason"));
            match message.map(str::trim).filter(|message| !message.is_empty()) {
                Some(message) if action == "continue" || action == "block" => {
                    Some(json!({"action": "continue", "message": message}))
                }
                _ => None,
            }
        }
        "pre_llm_call" => dialect_block().or_else(context),
        _ => context(),
    }
}

/// Upstream `_evaluate_result`: the failure semantics shared by the live callback and `hooks test`.
fn evaluate(hook: &Hook, run: &HookRun) -> Option<Value> {
    let blocking = hook.event == "pre_tool_call";
    let fail_closed = hook.fail_closed && blocking;
    let closed = |reason: String| json!({"action": "block", "message": format!("hook {} failed closed: {reason}", hook.command)});
    if run.error.is_some() || run.timed_out {
        return fail_closed.then(|| {
            closed(
                run.error
                    .clone()
                    .unwrap_or_else(|| format!("timed out after {}s", hook.timeout)),
            )
        });
    }
    let stderr = run.stderr.trim();
    if run.returncode == Some(BLOCK_EXIT_CODE) && blocking {
        if let Some(parsed) = parse_response(&hook.event, &run.stdout)
            && parsed.get("action").and_then(Value::as_str) == Some("block")
        {
            return Some(parsed);
        }
        let message = if stderr.is_empty() {
            DEFAULT_BLOCK_MESSAGE.to_owned()
        } else {
            stderr.chars().take(STDERR_MESSAGE_LIMIT).collect()
        };
        return Some(json!({"action": "block", "message": message}));
    }
    let stdout = run.stdout.trim();
    let parsed = parse_response(&hook.event, stdout);
    if parsed.is_none() && fail_closed && run.returncode != Some(0) {
        return Some(closed(format!(
            "hook exited {} with no directive",
            run.returncode
                .map_or("None".to_owned(), |code| code.to_string())
        )));
    }
    if parsed.is_none()
        && fail_closed
        && !stdout.is_empty()
        && !serde_json::from_str::<Value>(stdout).is_ok_and(|value| value.is_object())
    {
        return Some(closed(
            "unparseable stdout (expected a JSON object)".to_owned(),
        ));
    }
    parsed
}

async fn run_once(hook: &Hook, payload: &Value) -> HookRun {
    let mut run = spawn(hook, payload).await;
    run.parsed = evaluate(hook, &run);
    run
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
        specs.retain(|hook| !is_tool_event(&hook.event) || matcher_matches(hook, Some(tool)));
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
            let result = run_once(&hook, &payload).await;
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

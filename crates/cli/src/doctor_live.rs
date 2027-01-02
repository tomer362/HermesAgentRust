//! `hermes doctor --live` — opt-in bounded real-call tool-backend probes.
//!
//! Ports upstream `hermes_cli/doctor_live.py`: after the static checks, one read-only probe per
//! configured backend (Firecrawl, FAL, browser, each MCP server, TTS, STT). Every probe is a
//! metadata request (no generation credits); a crash or timeout becomes a failed row instead of
//! killing doctor. Probe URLs are overridable with `HERMES_DOCTOR_LIVE_<NAME>_URL` so tests and
//! staging can target a loopback server.
//!
//! The browser probe checks the configured/live CDP endpoint (or
//! `HERMES_DOCTOR_LIVE_BROWSER_URL`) for a reachable `/json/version` or full DevTools socket.

use std::path::Path;
use std::time::Duration;

use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use serde_json::{Value, json};

const DEFAULT_TIMEOUT: f64 = 10.0;

const LOCAL_AUDIO: [&str; 6] = ["", "local", "edge", "neutts", "kittentts", "piper"];

struct Probe {
    name: String,
    status: &'static str,
    detail: String,
}

fn probe(name: &str, status: &'static str, detail: impl Into<String>) -> Probe {
    Probe {
        name: name.to_owned(),
        status,
        detail: detail.into(),
    }
}

fn classify(name: &str, status: u16, key_hint: &str) -> Probe {
    if (200..300).contains(&status) {
        probe(name, "pass", format!("(HTTP {status})"))
    } else if matches!(status, 401 | 403) {
        probe(
            name,
            "fail",
            format!("(HTTP {status} \u{2014} check {key_hint})"),
        )
    } else {
        probe(name, "fail", format!("(HTTP {status})"))
    }
}

fn url_for(name: &str, default: &str) -> String {
    std::env::var(format!("HERMES_DOCTOR_LIVE_{name}_URL")).unwrap_or_else(|_| default.to_owned())
}

async fn get(url: &str, headers: &[(&str, String)], timeout: Duration) -> Result<u16, String> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|error| error.to_string())?;
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    match request.send().await {
        Ok(response) => Ok(response.status().as_u16()),
        Err(error) if error.is_timeout() => Err(format!("timed out: {error}")),
        Err(error) => Err(error.to_string()),
    }
}

fn failed(name: &str, message: String) -> Probe {
    let message = if message.to_lowercase().contains("time") && !message.starts_with("timed out") {
        format!("timed out: {message}")
    } else {
        message
    };
    probe(name, "fail", format!("({message})"))
}

async fn keyed(
    name: &str,
    default_url: &str,
    env_var: &str,
    scheme: &str,
    env: &ProfileEnv,
    timeout: Duration,
) -> Probe {
    let key = env
        .resolve(env_var, |name| std::env::var(name).ok())
        .map(|key| key.trim().to_owned())
        .unwrap_or_default();
    if key.is_empty() {
        return probe(name, "skip", "(not configured)");
    }
    let url = url_for(&name.to_uppercase(), default_url);
    match get(
        &url,
        &[("Authorization", format!("{scheme} {key}"))],
        timeout,
    )
    .await
    {
        Ok(status) => classify(name, status, env_var),
        Err(message) => failed(name, message),
    }
}

async fn audio(kind: &str, config: &Value, env: &ProfileEnv, timeout: Duration) -> Probe {
    let name = kind.to_uppercase();
    let provider = doc::get_path(config, &format!("{kind}.provider"))
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if LOCAL_AUDIO.contains(&provider.as_str()) {
        let shown = if provider.is_empty() {
            "local"
        } else {
            &provider
        };
        return probe(
            &name,
            "skip",
            format!("(provider '{shown}' \u{2014} no remote backend to probe)"),
        );
    }
    let (default_url, env_var, xi) = match provider.as_str() {
        "openai" => ("https://api.openai.com/v1/models", "OPENAI_API_KEY", false),
        "groq" => (
            "https://api.groq.com/openai/v1/models",
            "GROQ_API_KEY",
            false,
        ),
        "elevenlabs" => (
            "https://api.elevenlabs.io/v1/voices",
            "ELEVENLABS_API_KEY",
            true,
        ),
        _ => {
            return probe(
                &name,
                "skip",
                format!("(provider '{provider}' \u{2014} no live probe implemented)"),
            );
        }
    };
    let key = env
        .resolve(env_var, |name| std::env::var(name).ok())
        .map(|key| key.trim().to_owned())
        .unwrap_or_default();
    if key.is_empty() {
        return probe(
            &name,
            "warn",
            format!("(provider '{provider}' configured but {env_var} is not set)"),
        );
    }
    let header = if xi {
        ("xi-api-key", key)
    } else {
        ("Authorization", format!("Bearer {key}"))
    };
    let url = url_for(&provider.to_uppercase(), default_url);
    match get(&url, &[header], timeout).await {
        Ok(status) => {
            let mut result = classify(&name, status, env_var);
            result.detail = format!("({provider}) {}", result.detail);
            result
        }
        Err(message) => failed(&name, message),
    }
}

async fn probe_browser(root: &Path, timeout: Duration) -> Probe {
    let mut harvest_source: Option<String> = None;
    let raw = match std::env::var("HERMES_DOCTOR_LIVE_BROWSER_URL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| hermes_tools::browser::configured_cdp_url(root))
    {
        Some(raw) => raw,
        None => match hermes_tools::browser::launch::harvest_devtools_endpoint(root) {
            Some(harvested) => {
                harvest_source = Some(harvested.source);
                harvested.url
            }
            None => return probe("Browser", "skip", "(not configured)"),
        },
    };
    let connectable = match hermes_tools::browser::overrides::connectable_cdp_url(&raw) {
        Ok(value) => value,
        Err(error) => return failed("Browser", error),
    };
    let lower = connectable.to_ascii_lowercase();
    if lower.starts_with("ws://") || lower.starts_with("wss://") {
        let Ok(parsed) = reqwest::Url::parse(&connectable) else {
            return failed(
                "Browser",
                format!(
                    "invalid CDP URL: {}",
                    hermes_tools::browser::cdp::redact_cdp_url(&connectable)
                ),
            );
        };
        let Some(host) = parsed.host_str().map(str::to_owned) else {
            return failed("Browser", "CDP URL has no host".to_owned());
        };
        let port = parsed
            .port_or_known_default()
            .unwrap_or(if lower.starts_with("wss://") { 443 } else { 80 });
        let target = format!("{host}:{port}");
        match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(&target)).await {
            Ok(Ok(_)) => probe(
                "Browser",
                "pass",
                format!("(CDP WebSocket {host}:{port} reachable)"),
            ),
            Ok(Err(error)) => failed(
                "Browser",
                format!(
                    "CDP WebSocket unreachable: {}",
                    hermes_tools::browser::cdp::redact_cdp_url(&error.to_string())
                ),
            ),
            Err(_) => failed(
                "Browser",
                "timed out connecting to CDP WebSocket".to_owned(),
            ),
        }
    } else {
        let version_url = format!("{}/json/version", connectable.trim_end_matches('/'));
        let client = match reqwest::Client::builder().timeout(timeout).build() {
            Ok(client) => client,
            Err(error) => return failed("Browser", error.to_string()),
        };
        match client.get(&version_url).send().await {
            Ok(response) if response.status().is_success() => {
                let status = response.status().as_u16();
                match response.json::<Value>().await {
                    Ok(payload)
                        if payload
                            .get("webSocketDebuggerUrl")
                            .and_then(Value::as_str)
                            .is_some_and(|url| !url.trim().is_empty()) =>
                    {
                        let detail = match &harvest_source {
                            Some(source) => format!(
                                "(CDP discovery HTTP {status} \u{2014} DevToolsActivePort via {source})"
                            ),
                            None => format!("(CDP discovery HTTP {status})"),
                        };
                        probe("Browser", "pass", detail)
                    }
                    Ok(_) => failed(
                        "Browser",
                        "CDP discovery did not return webSocketDebuggerUrl".to_owned(),
                    ),
                    Err(error) => failed(
                        "Browser",
                        format!("CDP discovery returned invalid JSON: {error}"),
                    ),
                }
            }
            Ok(response) => failed(
                "Browser",
                format!("CDP discovery returned HTTP {}", response.status()),
            ),
            Err(error) if error.is_timeout() => failed("Browser", format!("timed out: {error}")),
            Err(error) => failed("Browser", error.to_string()),
        }
    }
}

/// `initialize` + `tools/list` against one configured MCP server; returns the tool count.
async fn probe_mcp(entry: &Value, timeout: Duration) -> Result<usize, String> {
    let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2024-11-05", "capabilities": {},
        "clientInfo": {"name": "hermes-doctor", "version": env!("CARGO_PKG_VERSION")}}});
    let listing = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}});
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    if let Some(url) = entry.get("url").and_then(Value::as_str) {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| error.to_string())?;
        let mut session: Option<String> = None;
        let mut tools = 0;
        for (message, wants_reply) in [(&initialize, true), (&initialized, false), (&listing, true)]
        {
            let mut request = client
                .post(url)
                .header("Accept", "application/json, text/event-stream")
                .json(message);
            if let Some(session) = &session {
                request = request.header("Mcp-Session-Id", session);
            }
            let response = request.send().await.map_err(|error| error.to_string())?;
            if !response.status().is_success() {
                return Err(format!("HTTP {}", response.status().as_u16()));
            }
            if let Some(id) = response
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
            {
                session = Some(id.to_owned());
            }
            let text = response.text().await.map_err(|error| error.to_string())?;
            if wants_reply && message["id"] == 2 {
                tools = parse_tool_count(&text)?;
            }
        }
        return Ok(tools);
    }
    let command = entry
        .get("command")
        .and_then(Value::as_str)
        .ok_or("no command or url configured")?;
    let args: Vec<String> = entry
        .get("args")
        .and_then(Value::as_array)
        .map(|args| {
            args.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut child = tokio::process::Command::new(command)
        .args(&args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| error.to_string())?;
    let run = async {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut stdin = child.stdin.take().ok_or("no stdin")?;
        let mut lines = BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();
        for message in [&initialize, &initialized, &listing] {
            stdin
                .write_all(format!("{message}\n").as_bytes())
                .await
                .map_err(|error| error.to_string())?;
        }
        while let Some(line) = lines.next_line().await.map_err(|error| error.to_string())? {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if value.get("id") == Some(&json!(2)) {
                return parse_tool_count(&line);
            }
        }
        Err::<usize, String>("server closed before answering tools/list".to_owned())
    };
    tokio::time::timeout(timeout, run)
        .await
        .map_err(|_| "timed out waiting for the MCP server".to_owned())?
}

fn parse_tool_count(text: &str) -> Result<usize, String> {
    let payload = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim))
        .next_back()
        .unwrap_or(text.trim());
    let value: Value = serde_json::from_str(payload).map_err(|error| error.to_string())?;
    if let Some(error) = value.get("error") {
        return Err(error.to_string());
    }
    value
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .map(Vec::len)
        .ok_or_else(|| "tools/list returned no tools array".to_owned())
}

fn report(result: &Probe, issues: &mut Vec<String>) {
    let detail = if result.detail.is_empty() {
        String::new()
    } else {
        format!(" {}", result.detail)
    };
    match result.status {
        "pass" => println!("  \u{2713} {}{detail}", result.name),
        "warn" => println!("  \u{26a0} {}{detail}", result.name),
        "fail" => {
            println!("  \u{2717} {}{detail}", result.name);
            issues.push(format!("Live probe failed: {}{detail}", result.name));
        }
        _ => println!("    \u{2192} {}{detail} \u{2014} skipped", result.name),
    }
}

/// Run every probe after the static checks; failed probes append to `issues`.
pub async fn run(root: &Path, issues: &mut Vec<String>) {
    let source = std::fs::read_to_string(root.join("config.yaml")).unwrap_or_default();
    let config = doc::merged_config(&source).unwrap_or_else(|_| json!({}));
    let env = ProfileEnv::load(root);
    let timeout = doc::get_path(&config, "doctor.live_probe_timeout")
        .ok()
        .flatten()
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_TIMEOUT)
        .max(1.0);
    let timeout = Duration::from_secs_f64(timeout);
    println!();
    println!("\u{25c6} Live Backend Probes (opt-in, real calls)");
    let mut results = vec![
        keyed(
            "Firecrawl",
            "https://api.firecrawl.dev/v2/team/credit-usage",
            "FIRECRAWL_API_KEY",
            "Bearer",
            &env,
            timeout,
        )
        .await,
        keyed(
            "FAL",
            "https://fal.ai/api/models?page=1",
            "FAL_KEY",
            "Key",
            &env,
            timeout,
        )
        .await,
        probe_browser(root, timeout).await,
    ];
    let servers = doc::get_path(&config, "mcp_servers")
        .ok()
        .flatten()
        .and_then(Value::as_object)
        .filter(|servers| !servers.is_empty());
    match servers {
        Some(servers) => {
            let mut names: Vec<&String> = servers.keys().collect();
            names.sort();
            for name in names {
                let label = format!("MCP: {name}");
                let entry = &servers[name];
                results.push(if !entry.is_object() {
                    probe(&label, "skip", "(malformed config entry)")
                } else {
                    match probe_mcp(entry, timeout).await {
                        Ok(count) => probe(&label, "pass", format!("({count} tool(s))")),
                        Err(message) => failed(&label, message),
                    }
                });
            }
        }
        None => results.push(probe("MCP", "skip", "(no servers configured)")),
    }
    for kind in ["tts", "stt"] {
        results.push(audio(kind, &config, &env, timeout).await);
    }
    for result in &results {
        report(result, issues);
    }
}

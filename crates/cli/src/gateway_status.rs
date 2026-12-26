//! `hermes gateway status|start|stop|restart|install|uninstall|setup` — the pid-file gateway
//! lifecycle.
//!
//! Upstream manages installed services and multiplexer topology; the Rust port keeps the
//! foreground `gateway run` lifecycle here (`status` reports the live fingerprinted pid-file
//! record, then probes `API_SERVER_HOST:API_SERVER_PORT/health`; `start` spawns a detached
//! `gateway run` and waits for its pid file; `stop` signals the recorded pid (refusing a reused
//! one); `restart` does both). Service definition management lives in `crate::gateway_service`.

use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use hermes_gateway::api_server::{DEFAULT_HOST, DEFAULT_PORT};

pub async fn probe(root: &Path) -> String {
    if let Some(pid) = hermes_config::gateway_pid::read(root)
        && hermes_config::gateway_pid::alive(&pid)
    {
        return format!("running (pid {})", pid.pid);
    }
    let host = hermes_config::credentials::get("API_SERVER_HOST")
        .filter(|host| !host.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_HOST.to_owned());
    let port = hermes_config::credentials::get("API_SERVER_PORT")
        .and_then(|port| port.parse::<u16>().ok())
        .unwrap_or(DEFAULT_PORT);
    let url = format!("http://{host}:{port}/health");
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
    {
        Ok(client) => client,
        Err(error) => return format!("probe failed ({error}) at {url}"),
    };
    match client.get(&url).send().await {
        Ok(response) if response.status().is_success() => format!("running at {url}"),
        Ok(response) => format!("responding at {url} with HTTP {}", response.status()),
        Err(_) => format!("not running at {url}"),
    }
}

/// `hermes gateway status`, worded as upstream's no-service branch (`gateway.py::_cmd_status`).
/// `deep` appends the recent gateway log lines, the analog of upstream's journal tail for an
/// installed service. `full` has nothing to widen here: this output is never truncated.
pub async fn status(root: &Path, deep: bool, _full: bool) -> Result<()> {
    let state = probe(root).await;
    if let Some(pid) = hermes_config::gateway_pid::read(root)
        .filter(hermes_config::gateway_pid::alive)
        .map(|pid| pid.pid)
    {
        println!("\u{2713} Gateway is running (PID: {pid})");
        println!("  (Running manually, not as a system service)");
    } else if state.starts_with("running") || state.starts_with("responding") {
        println!("\u{2713} Gateway is running ({state})");
    } else {
        println!("\u{2717} Gateway is not running ({state})");
        println!();
        println!("To start:");
        println!("  hermes gateway run      # Run in foreground");
    }
    if deep {
        println!();
        println!("Recent logs:");
        for name in ["gateway.log", "gateway.error.log", "gateway.stdout.log"] {
            let path = root.join("logs").join(name);
            if let Ok(bytes) = std::fs::read(&path) {
                let text = String::from_utf8_lossy(&bytes);
                let lines: Vec<&str> = text.lines().collect();
                for line in &lines[lines.len().saturating_sub(20)..] {
                    println!("{line}");
                }
                break;
            }
        }
    }
    Ok(())
}

/// Stop the pid-file gateway with SIGTERM, waiting briefly for it to exit.
pub async fn stop(root: &Path) -> Result<i32> {
    let Some(pid) = hermes_config::gateway_pid::read(root) else {
        println!(
            "Gateway: not running (no pid file at {})",
            hermes_config::gateway_pid::path(root).display()
        );
        return Ok(1);
    };
    if !hermes_config::gateway_pid::alive(&pid) {
        hermes_config::gateway_pid::remove(root);
        println!(
            "Gateway: not running (stale pid file for pid {} removed)",
            pid.pid
        );
        return Ok(1);
    }
    if !hermes_config::gateway_pid::terminate(&pid) {
        println!("Gateway: could not send SIGTERM to pid {}", pid.pid);
        return Ok(1);
    }
    for _ in 0..50 {
        if !hermes_config::gateway_pid::alive(&pid) {
            hermes_config::gateway_pid::remove(root);
            println!("Gateway stopped (pid {}).", pid.pid);
            return Ok(0);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    println!("Gateway pid {} did not exit within 5 seconds.", pid.pid);
    Ok(1)
}

/// Blocking gateway process probe for sync surfaces such as `hermes dump`.
///
/// Maps the port's single manual pid-file gateway onto upstream `dump._gateway_status`'s
/// `running (<manager>, pid N)` / `stopped (<manager>)` shape, while keeping the health-port
/// fallback for a gateway whose PID cannot be read from this profile.
pub fn probe_blocking(root: &Path) -> String {
    if let Some(pid) = hermes_config::gateway_pid::read(root)
        && hermes_config::gateway_pid::alive(&pid)
    {
        return format!("running (manual process, pid {})", pid.pid);
    }
    let host = hermes_config::credentials::get("API_SERVER_HOST")
        .filter(|host| !host.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_HOST.to_owned());
    let port = hermes_config::credentials::get("API_SERVER_PORT")
        .and_then(|port| port.parse::<u16>().ok())
        .unwrap_or(DEFAULT_PORT);
    let address = format!("{host}:{port}");
    let Ok(addresses) = address.to_socket_addrs() else {
        return format!("not running at {address} (stopped (manual process))");
    };
    for address in addresses {
        if TcpStream::connect_timeout(&address, std::time::Duration::from_secs(2)).is_ok() {
            return format!("running (port open at {address}) (manual process)");
        }
    }
    format!("not running at {address} (stopped (manual process))")
}

/// Spawn a detached `gateway run` child and wait for its pid file.
pub fn start(state_root: &Path, profile_root: &Path, profile_name: Option<&str>) -> Result<i32> {
    if let Some(pid) = hermes_config::gateway_pid::read(profile_root)
        && hermes_config::gateway_pid::alive(&pid)
    {
        println!("Gateway is already running (pid {}).", pid.pid);
        return Ok(0);
    }
    let log_dir = profile_root.join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join("gateway.log");
    let error_path = log_dir.join("gateway.error.log");
    let stdout_log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let stderr_log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&error_path)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--state-dir")
        .arg(state_root)
        .arg("gateway")
        .arg("run")
        .stdin(Stdio::null())
        .stdout(stdout_log)
        .stderr(stderr_log);
    if let Some(name) = profile_name {
        command.arg("--profile").arg(name);
    }
    // Detach the child from this terminal's session/console so it outlives the CLI.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        std::os::windows::process::CommandExt::creation_flags(&mut command, DETACHED_PROCESS);
    }
    let mut child = command.spawn().context("spawn gateway run")?;
    for _ in 0..50 {
        if let Some(pid) = hermes_config::gateway_pid::read(profile_root)
            && hermes_config::gateway_pid::alive(&pid)
        {
            println!("Gateway started (pid {}).", pid.pid);
            println!("  log: {}", log_path.display());
            return Ok(0);
        }
        if let Ok(Some(status)) = child.try_wait() {
            println!(
                "Gateway did not start (exit {status}); see {}.",
                log_path.display()
            );
            return Ok(1);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    println!(
        "Gateway did not write a pid file within 5 seconds; see {}.",
        log_path.display()
    );
    Ok(1)
}

/// Stop any running pid-file gateway, then start a fresh one.
pub fn restart(state_root: &Path, profile_root: &Path, profile_name: Option<&str>) -> Result<i32> {
    let _ = stop_blocking(profile_root);
    start(state_root, profile_root, profile_name)
}

fn stop_blocking(profile_root: &Path) -> Result<i32> {
    let Some(pid) = hermes_config::gateway_pid::read(profile_root) else {
        return Ok(1);
    };
    if !hermes_config::gateway_pid::alive(&pid) {
        hermes_config::gateway_pid::remove(profile_root);
        return Ok(1);
    }
    if !hermes_config::gateway_pid::terminate(&pid) {
        return Ok(1);
    }
    for _ in 0..50 {
        if !hermes_config::gateway_pid::alive(&pid) {
            hermes_config::gateway_pid::remove(profile_root);
            println!("Gateway stopped (pid {}).", pid.pid);
            return Ok(0);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    println!("Gateway pid {} did not exit within 5 seconds.", pid.pid);
    Ok(1)
}

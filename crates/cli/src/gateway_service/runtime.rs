//! Gateway service discovery, uninstall and restart hooks.
//!
//! Upstream installs systemd user units (Linux), launchd LaunchAgents (macOS) and Windows
//! scheduled tasks. This port does not install services, but it removes and restarts the Hermes
//! service artifacts an external installer (or another Hermes install) left on disk, using an
//! injectable command runner (`HERMES_FAKE_SERVICE_RUNNER` logs commands instead of executing
//! them for deterministic tests).

use std::fs;
use std::path::{Path, PathBuf};

/// Injectable system command runner.
pub trait ServiceRunner {
    fn run(&self, program: &str, args: &[String]) -> std::result::Result<(), String>;
}

pub struct SystemRunner;

impl ServiceRunner for SystemRunner {
    fn run(&self, program: &str, args: &[String]) -> std::result::Result<(), String> {
        std::process::Command::new(program)
            .args(args)
            .status()
            .map(|_| ())
            .map_err(|error| format!("{program}: {error}"))
    }
}

/// Test seam: log each invocation line to `path` instead of spawning a process.
pub struct LogRunner {
    pub path: PathBuf,
}

impl ServiceRunner for LogRunner {
    fn run(&self, program: &str, args: &[String]) -> std::result::Result<(), String> {
        use std::io::Write;
        let mut line = program.to_owned();
        for arg in args {
            line.push(' ');
            line.push_str(arg);
        }
        line.push('\n');
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|error| format!("open runner log {}: {error}", self.path.display()))?;
        file.write_all(line.as_bytes())
            .map_err(|error| format!("write runner log {}: {error}", self.path.display()))
    }
}

pub fn default_runner() -> Box<dyn ServiceRunner> {
    if let Some(path) = std::env::var_os("HERMES_FAKE_SERVICE_RUNNER")
        && !path.is_empty()
    {
        return Box::new(LogRunner {
            path: PathBuf::from(path),
        });
    }
    Box::new(SystemRunner)
}

fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|home| !home.as_os_str().is_empty())
}

fn uid() -> u32 {
    #[cfg(unix)]
    {
        rustix::process::getuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ServiceKind {
    Launchd,
    SystemdUser,
}

struct ServiceArtifact {
    path: PathBuf,
    kind: ServiceKind,
    label_or_unit: String,
}

fn profile_name(state_root: &Path, home: &Path) -> Option<String> {
    let relative = home.strip_prefix(state_root).ok()?;
    let mut components = relative.components();
    let profiles = components.next()?.as_os_str();
    if profiles != "profiles" {
        return None;
    }
    let name = components.next()?.as_os_str();
    if components.next().is_some() {
        return None;
    }
    name.to_str().map(str::to_owned)
}

fn derived_service_name(state_root: &Path, home: &Path) -> String {
    match profile_name(state_root, home) {
        Some(name) => format!("hermes-gateway-{name}"),
        None => "hermes-gateway".to_owned(),
    }
}

fn launchd_pattern(label: &str) -> bool {
    label.starts_with("ai.hermes.gateway")
        || label.starts_with("io.nousresearch.hermes-agent.gateway")
}

fn systemd_unit_dirs(user_home: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME")
        && !config.is_empty()
    {
        dirs.push(PathBuf::from(config).join("systemd").join("user"));
    }
    let default = user_home.join(".config").join("systemd").join("user");
    if !dirs.contains(&default) {
        dirs.push(default);
    }
    dirs
}

fn system_systemd_unit_dir() -> PathBuf {
    std::env::var_os("HERMES_SYSTEMD_SYSTEM_DIR")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("/etc/systemd/system"))
}

fn plist_unescape(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn plist_value_after_key(content: &str, key: &str) -> Option<String> {
    let needle = format!("<key>{key}</key>");
    let start = content.find(&needle)? + needle.len();
    let rest = &content[start..];
    let value_start = rest.find("<string>")? + "<string>".len();
    let value_end = rest[value_start..].find("</string>")? + value_start;
    Some(plist_unescape(rest[value_start..value_end].trim()))
}

fn plist_array_after_key(content: &str, key: &str) -> Option<Vec<String>> {
    let needle = format!("<key>{key}</key>");
    let start = content.find(&needle)? + needle.len();
    let rest = &content[start..];
    let array_start = rest.find("<array>")? + "<array>".len();
    let array_end = rest[array_start..].find("</array>")? + array_start;
    let array = &rest[array_start..array_end];
    let mut values = Vec::new();
    let mut cursor = 0usize;
    while let Some(open) = array[cursor..].find("<string>") {
        let value_start = cursor + open + "<string>".len();
        let close = array[value_start..].find("</string>")?;
        values.push(plist_unescape(
            array[value_start..value_start + close].trim(),
        ));
        cursor = value_start + close + "</string>".len();
    }
    Some(values)
}

/// Parse a dashboard/serve LaunchAgent plist (bounded label + ProgramArguments XML support) and
/// return its label when its arguments launch `hermes dashboard` or `hermes serve`.
fn dashboard_launchd_label(content: &str) -> Option<String> {
    let label = plist_value_after_key(content, "Label")?;
    if label.trim().is_empty() {
        return None;
    }
    let args = plist_array_after_key(content, "ProgramArguments")?;
    if args.is_empty() {
        return None;
    }
    let mut runs_hermes = false;
    for (index, arg) in args.iter().enumerate() {
        let normalized = arg.replace('\\', "/").to_ascii_lowercase();
        let basename = normalized.rsplit('/').next().unwrap_or(&normalized);
        if basename.contains("hermes") {
            runs_hermes = true;
        }
        if index > 0 && args[index - 1] == "-m" && normalized.ends_with("hermes_cli.main") {
            runs_hermes = true;
        }
    }
    if !runs_hermes {
        return None;
    }
    let dashboard = args.iter().any(|arg| arg == "dashboard" || arg == "serve");
    dashboard.then_some(label)
}

fn dashboard_plist_paths(user_home: &Path) -> Vec<(PathBuf, String)> {
    let launch_agents = user_home.join("Library").join("LaunchAgents");
    let Ok(entries) = fs::read_dir(&launch_agents) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    let mut jobs = Vec::new();
    for path in paths {
        if path.extension().and_then(|ext| ext.to_str()) != Some("plist") {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(label) = dashboard_launchd_label(&content) else {
            continue;
        };
        jobs.push((path, label));
    }
    jobs
}

fn systemd_system_artifacts(
    state_root: &Path,
    home: &Path,
    system_dir: &Path,
) -> Vec<(PathBuf, String)> {
    let exact_unit = derived_service_name(state_root, home);
    let Ok(entries) = fs::read_dir(system_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    let mut artifacts = Vec::new();
    for path in paths {
        let Some(name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        if !name.starts_with("hermes-gateway") || !name.ends_with(".service") {
            continue;
        }
        let unit_name = name.strip_suffix(".service").unwrap_or(&name).to_owned();
        let content = fs::read_to_string(&path).unwrap_or_default();
        if unit_name == exact_unit
            || artifact_matches_state(&content, state_root, home, &exact_unit)
        {
            artifacts.push((path, name));
        }
    }
    artifacts
}

fn artifact_matches_state(content: &str, state_root: &Path, home: &Path, exact_unit: &str) -> bool {
    if content.trim().is_empty() {
        return false;
    }
    let canonical = fs::canonicalize(state_root)
        .unwrap_or_else(|_| state_root.to_path_buf())
        .display()
        .to_string();
    let raw = state_root.display().to_string();
    let home_raw = home.display().to_string();
    let home_canonical = fs::canonicalize(home)
        .unwrap_or_else(|_| home.to_path_buf())
        .display()
        .to_string();
    content.contains(&canonical)
        || content.contains(&raw)
        || content.contains(&home_canonical)
        || content.contains(&home_raw)
        || content.contains(exact_unit)
}

fn service_artifacts(
    user_home: &Path,
    state_root: &Path,
    home: &Path,
    sweep_all_launchd: bool,
) -> Vec<ServiceArtifact> {
    let mut artifacts = Vec::new();
    let exact_unit = derived_service_name(state_root, home);
    let launch_agents = user_home.join("Library").join("LaunchAgents");
    if let Ok(entries) = fs::read_dir(&launch_agents) {
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if path.extension().and_then(|ext| ext.to_str()) != Some("plist") {
                continue;
            }
            let Some(stem) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_owned)
            else {
                continue;
            };
            if !launchd_pattern(&stem) {
                continue;
            }
            if sweep_all_launchd {
                artifacts.push(ServiceArtifact {
                    path,
                    kind: ServiceKind::Launchd,
                    label_or_unit: stem,
                });
                continue;
            }
            let content = fs::read_to_string(&path).unwrap_or_default();
            if artifact_matches_state(&content, state_root, home, &exact_unit) {
                artifacts.push(ServiceArtifact {
                    path,
                    kind: ServiceKind::Launchd,
                    label_or_unit: stem,
                });
            }
        }
    }
    for unit_dir in systemd_unit_dirs(user_home) {
        if let Ok(entries) = fs::read_dir(&unit_dir) {
            let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            paths.sort();
            for path in paths {
                let Some(name) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if !name.starts_with("hermes-gateway") || !name.ends_with(".service") {
                    continue;
                }
                let unit_name = name.strip_suffix(".service").unwrap_or(&name).to_owned();
                let content = fs::read_to_string(&path).unwrap_or_default();
                if unit_name == exact_unit
                    || artifact_matches_state(&content, state_root, home, &exact_unit)
                {
                    artifacts.push(ServiceArtifact {
                        path,
                        kind: ServiceKind::SystemdUser,
                        label_or_unit: name,
                    });
                }
            }
        }
    }
    artifacts
}

/// Remove Hermes gateway service definitions and stop a standalone gateway process if present.
pub fn uninstall_gateway_service(
    state_root: &Path,
    home: &Path,
    runner: &dyn ServiceRunner,
) -> bool {
    let Some(user_home) = user_home() else {
        return false;
    };
    uninstall_gateway_service_with_home(&user_home, state_root, home, runner)
}

pub(crate) fn uninstall_gateway_service_with_home(
    user_home: &Path,
    state_root: &Path,
    home: &Path,
    runner: &dyn ServiceRunner,
) -> bool {
    let mut removed = uninstall_gateway_service_with_home_and_system_dir(
        user_home,
        state_root,
        home,
        runner,
        &system_systemd_unit_dir(),
        uid(),
    );
    if uninstall_dashboard_launchd_jobs(user_home, runner) > 0 {
        removed = true;
    }
    removed
}

fn uninstall_dashboard_launchd_jobs(user_home: &Path, runner: &dyn ServiceRunner) -> usize {
    let mut removed = 0usize;
    for (path, label) in dashboard_plist_paths(user_home) {
        for domain in [format!("gui/{}", uid()), format!("user/{}", uid())] {
            if let Err(error) = runner.run(
                "launchctl",
                &["bootout".to_owned(), format!("{domain}/{label}")],
            ) {
                println!("\u{26a0} Could not boot out {domain}/{label}: {error}");
            }
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                println!(
                    "\u{2713} Removed macOS dashboard/serve service ({})",
                    path.display()
                );
                removed += 1;
            }
            Err(error) => println!("\u{26a0} Could not remove {}: {error}", path.display()),
        }
    }
    removed
}

fn uninstall_gateway_service_with_home_and_system_dir(
    user_home: &Path,
    state_root: &Path,
    home: &Path,
    runner: &dyn ServiceRunner,
    system_systemd_dir: &Path,
    euid: u32,
) -> bool {
    let mut removed = false;
    let pid_file_home = if home.exists() { home } else { state_root };
    if let Some(pid) = hermes_config::gateway_pid::read(pid_file_home)
        && hermes_config::gateway_pid::alive(&pid)
        && pid.pid != std::process::id()
    {
        if hermes_config::gateway_pid::terminate(&pid) {
            println!("\u{2713} Stopped running gateway process (pid {})", pid.pid);
        } else {
            println!("\u{26a0} Could not stop gateway process (pid {})", pid.pid);
        }
        removed = true;
    }
    let artifacts = service_artifacts(user_home, state_root, home, true);
    for artifact in artifacts {
        match artifact.kind {
            ServiceKind::Launchd => {
                let label = &artifact.label_or_unit;
                let mut spawn_error = None;
                for domain in [
                    format!("gui/{}/{label}", uid()),
                    format!("user/{}/{label}", uid()),
                ] {
                    if spawn_error.is_some() {
                        break;
                    }
                    if let Err(error) = runner.run("launchctl", &["bootout".to_owned(), domain]) {
                        spawn_error = Some(error);
                    }
                }
                if spawn_error.is_none()
                    && let Err(error) = runner.run(
                        "launchctl",
                        &["unload".to_owned(), artifact.path.display().to_string()],
                    )
                {
                    spawn_error = Some(error);
                }
                if let Some(error) = spawn_error {
                    println!("\u{26a0} Could not remove launchd gateway service: {error}");
                    continue;
                }
                match fs::remove_file(&artifact.path) {
                    Ok(()) => {
                        println!(
                            "\u{2713} Removed macOS gateway service ({})",
                            artifact.path.display()
                        );
                        removed = true;
                    }
                    Err(error) => println!(
                        "\u{26a0} Could not remove {}: {error}",
                        artifact.path.display()
                    ),
                }
            }
            ServiceKind::SystemdUser => {
                let unit = &artifact.label_or_unit;
                let mut spawn_error = None;
                for verb in ["stop", "disable"] {
                    if spawn_error.is_some() {
                        break;
                    }
                    if let Err(error) = runner.run(
                        "systemctl",
                        &["--user".to_owned(), verb.to_owned(), unit.clone()],
                    ) {
                        spawn_error = Some(error);
                    }
                }
                if let Some(error) = spawn_error {
                    println!("\u{26a0} Could not stop systemd gateway service: {error}");
                    continue;
                }
                match fs::remove_file(&artifact.path) {
                    Ok(()) => {
                        println!(
                            "\u{2713} Removed user gateway service ({})",
                            artifact.path.display()
                        );
                        removed = true;
                    }
                    Err(error) => {
                        println!(
                            "\u{26a0} Could not remove {}: {error}",
                            artifact.path.display()
                        );
                        continue;
                    }
                }
                let _ = runner.run(
                    "systemctl",
                    &["--user".to_owned(), "daemon-reload".to_owned()],
                );
            }
        }
    }
    for (path, unit) in systemd_system_artifacts(state_root, home, system_systemd_dir) {
        if euid != 0 {
            println!(
                "\u{26a0} System gateway service exists at {} but needs sudo to remove",
                path.display()
            );
            continue;
        }
        let mut spawn_error = None;
        for verb in ["stop", "disable"] {
            if spawn_error.is_some() {
                break;
            }
            if let Err(error) = runner.run("systemctl", &[verb.to_owned(), unit.clone()]) {
                spawn_error = Some(error);
            }
        }
        if let Some(error) = spawn_error {
            println!("\u{26a0} Could not stop system gateway service: {error}");
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                println!(
                    "\u{2713} Removed system gateway service ({})",
                    path.display()
                );
                removed = true;
            }
            Err(error) => {
                println!("\u{26a0} Could not remove {}: {error}", path.display());
                continue;
            }
        }
        let _ = runner.run("systemctl", &["daemon-reload".to_owned()]);
    }
    removed
}

/// Whether a gateway service artifact is installed for this state root.
pub fn gateway_service_installed(state_root: &Path, home: &Path) -> bool {
    let Some(user_home) = user_home() else {
        return false;
    };
    !service_artifacts(&user_home, state_root, home, false).is_empty()
        || !dashboard_plist_paths(&user_home).is_empty()
        || !systemd_system_artifacts(state_root, home, &system_systemd_unit_dir()).is_empty()
}

/// Restart installed gateway service definitions belonging to `state_root` after an update.
pub fn restart_gateway_services_for_state(state_root: &Path, runner: &dyn ServiceRunner) -> usize {
    let Some(user_home) = user_home() else {
        return 0;
    };
    restart_gateway_services_for_state_with_home(&user_home, state_root, runner)
}

pub(crate) fn restart_gateway_services_for_state_with_home(
    user_home: &Path,
    state_root: &Path,
    runner: &dyn ServiceRunner,
) -> usize {
    let artifacts = service_artifacts(user_home, state_root, state_root, false);
    let mut seen = std::collections::BTreeSet::new();
    let mut count = 0;
    for artifact in artifacts {
        let key = (
            format!("{:?}", artifact.kind),
            artifact.label_or_unit.clone(),
        );
        if !seen.insert(key) {
            continue;
        }
        match artifact.kind {
            ServiceKind::Launchd => {
                let target = format!("gui/{}/{}", uid(), artifact.label_or_unit);
                if let Err(error) = runner.run(
                    "launchctl",
                    &["kickstart".to_owned(), "-k".to_owned(), target],
                ) {
                    println!("\u{26a0} Could not restart launchd gateway service: {error}");
                } else {
                    println!(
                        "\u{2713} Restarted macOS gateway service ({})",
                        artifact.label_or_unit
                    );
                    count += 1;
                }
            }
            ServiceKind::SystemdUser => {
                if let Err(error) = runner.run(
                    "systemctl",
                    &[
                        "--user".to_owned(),
                        "restart".to_owned(),
                        artifact.label_or_unit.clone(),
                    ],
                ) {
                    println!("\u{26a0} Could not restart systemd gateway service: {error}");
                } else {
                    println!(
                        "\u{2713} Restarted user gateway service ({})",
                        artifact.label_or_unit
                    );
                    count += 1;
                }
            }
        }
    }
    if count == 0
        && let Some(pid) = hermes_config::gateway_pid::read(state_root)
        && hermes_config::gateway_pid::alive(&pid)
    {
        println!(
            "  \u{2139} Gateway is running manually (pid {}); restart it to pick up the update.",
            pid.pid
        );
    }
    count
}

/// Start installed gateway service definitions belonging to `state_root` after a restore.
pub fn start_gateway_services_for_state_with_home(
    user_home: &Path,
    state_root: &Path,
    home: &Path,
    runner: &dyn ServiceRunner,
) -> usize {
    if let Some(pid) =
        hermes_config::gateway_pid::read(if home.exists() { home } else { state_root })
        && hermes_config::gateway_pid::alive(&pid)
    {
        return 0;
    }
    let artifacts = service_artifacts(user_home, state_root, home, false);
    let mut seen = std::collections::BTreeSet::new();
    let mut count = 0;
    for artifact in artifacts {
        let key = (
            format!("{:?}", artifact.kind),
            artifact.label_or_unit.clone(),
        );
        if !seen.insert(key) {
            continue;
        }
        match artifact.kind {
            ServiceKind::Launchd => {
                let target = format!("gui/{}/{}", uid(), artifact.label_or_unit);
                if let Err(error) = runner.run(
                    "launchctl",
                    &["kickstart".to_owned(), "-k".to_owned(), target],
                ) {
                    println!(
                        "\u{26a0} Gateway did not start again: {error}\n  Start it with: hermes gateway start"
                    );
                } else {
                    println!(
                        "\u{2713} Started macOS gateway service ({})",
                        artifact.label_or_unit
                    );
                    count += 1;
                }
            }
            ServiceKind::SystemdUser => {
                if let Err(error) = runner.run(
                    "systemctl",
                    &[
                        "--user".to_owned(),
                        "start".to_owned(),
                        artifact.label_or_unit.clone(),
                    ],
                ) {
                    println!(
                        "\u{26a0} Gateway did not start again: {error}\n  Start it with: hermes gateway start"
                    );
                } else {
                    println!(
                        "\u{2713} Started user gateway service ({})",
                        artifact.label_or_unit
                    );
                    count += 1;
                }
            }
        }
    }
    count
}

/// Prompt-free revive after `hermes import` through the default injectable runner.
pub fn revive_gateway_after_restore(state_root: &Path, home: &Path) -> usize {
    let Some(user_home) = user_home() else {
        return 0;
    };
    let runner = default_runner();
    start_gateway_services_for_state_with_home(&user_home, state_root, home, runner.as_ref())
}

/// Run the restart hook with the default runner.
pub fn restart_after_update(state_root: &Path) -> usize {
    let runner = default_runner();
    restart_gateway_services_for_state(state_root, runner.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_sweeps_launchd_labels_and_keeps_unrelated_agents() {
        let temporary = tempfile::tempdir().unwrap();
        let user_home = temporary.path().join("home");
        let state_root = temporary.path().join("state");
        let launch_agents = user_home.join("Library/LaunchAgents");
        fs::create_dir_all(&launch_agents).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        for name in [
            "ai.hermes.gateway.plist",
            "ai.hermes.gateway-work.plist",
            "io.nousresearch.hermes-agent.gateway.plist",
            "com.other.agent.plist",
        ] {
            fs::write(
                launch_agents.join(name),
                format!("<plist>{}</plist>", state_root.display()),
            )
            .unwrap();
        }
        let log = temporary.path().join("runner.log");
        let runner = LogRunner { path: log.clone() };
        assert!(uninstall_gateway_service_with_home(
            &user_home,
            &state_root,
            &state_root,
            &runner,
        ));
        assert!(!launch_agents.join("ai.hermes.gateway.plist").exists());
        assert!(!launch_agents.join("ai.hermes.gateway-work.plist").exists());
        assert!(
            !launch_agents
                .join("io.nousresearch.hermes-agent.gateway.plist")
                .exists()
        );
        assert!(launch_agents.join("com.other.agent.plist").exists());
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("launchctl bootout gui/"), "{calls}");
        assert!(calls.contains("unload"), "{calls}");
    }

    #[test]
    fn uninstall_removes_matching_systemd_user_unit() {
        let temporary = tempfile::tempdir().unwrap();
        let user_home = temporary.path().join("home");
        let state_root = temporary.path().join("state");
        let unit_dir = user_home.join(".config/systemd/user");
        fs::create_dir_all(&unit_dir).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        fs::write(
            unit_dir.join("hermes-gateway.service"),
            format!(
                "[Service]\nEnvironment=HERMES_HOME={}\n",
                state_root.display()
            ),
        )
        .unwrap();
        let log = temporary.path().join("runner.log");
        let runner = LogRunner { path: log.clone() };
        assert!(uninstall_gateway_service_with_home(
            &user_home,
            &state_root,
            &state_root,
            &runner,
        ));
        assert!(!unit_dir.join("hermes-gateway.service").exists());
        let calls = fs::read_to_string(&log).unwrap();
        assert!(
            calls.contains("systemctl --user stop hermes-gateway.service"),
            "{calls}"
        );
        assert!(
            calls.contains("systemctl --user disable hermes-gateway.service"),
            "{calls}"
        );
        assert!(calls.contains("systemctl --user daemon-reload"), "{calls}");
    }

    #[test]
    fn uninstall_sweeps_dashboard_launchd_plists_and_keeps_unrelated_jobs() {
        let temporary = tempfile::tempdir().unwrap();
        let user_home = temporary.path().join("home");
        let state_root = temporary.path().join("state");
        let launch_agents = user_home.join("Library/LaunchAgents");
        fs::create_dir_all(&launch_agents).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        let plist = |label: &str, args: &[&str]| {
            let mut items = String::new();
            for arg in args {
                items.push_str(&format!("<string>{arg}</string>"));
            }
            format!(
                "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>\
                 <key>Label</key><string>{label}</string>\
                 <key>ProgramArguments</key><array>{items}</array>\
                 </dict></plist>"
            )
        };
        fs::write(
            launch_agents.join("com.user.hermes-dashboard.plist"),
            plist(
                "com.user.hermes-dashboard",
                &["/Users/u/.hermes/bin/hermes", "dashboard", "--port", "9200"],
            ),
        )
        .unwrap();
        fs::write(
            launch_agents.join("com.user.hermes-serve.plist"),
            plist("com.user.hermes-serve", &["hermes_cli.main", "serve"]),
        )
        .unwrap();
        fs::write(
            launch_agents.join("com.user.keep.plist"),
            plist("com.user.keep", &["/usr/bin/say", "hello"]),
        )
        .unwrap();
        fs::write(launch_agents.join("broken.plist"), "<plist><dict>&").unwrap();
        let log = temporary.path().join("runner.log");
        let runner = LogRunner { path: log.clone() };
        assert!(uninstall_gateway_service_with_home(
            &user_home,
            &state_root,
            &state_root,
            &runner,
        ));
        assert!(
            !launch_agents
                .join("com.user.hermes-dashboard.plist")
                .exists()
        );
        assert!(!launch_agents.join("com.user.hermes-serve.plist").exists());
        assert!(launch_agents.join("com.user.keep.plist").exists());
        assert!(launch_agents.join("broken.plist").exists());
        let calls = fs::read_to_string(&log).unwrap();
        assert!(
            calls.contains("launchctl bootout gui/")
                && calls.contains("/com.user.hermes-dashboard"),
            "{calls}"
        );
        assert!(calls.contains("/com.user.hermes-serve"), "{calls}");
        assert!(!calls.contains("com.user.keep"), "{calls}");
    }

    #[test]
    fn uninstall_removes_system_scope_gateway_unit_only_with_root_and_matching_state() {
        let temporary = tempfile::tempdir().unwrap();
        let user_home = temporary.path().join("home");
        let state_root = temporary.path().join("state");
        let system_dir = temporary.path().join("etc-systemd");
        fs::create_dir_all(&user_home).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&system_dir).unwrap();
        fs::write(
            system_dir.join("hermes-gateway.service"),
            format!(
                "[Service]\nEnvironment=HERMES_HOME={}\n",
                state_root.display()
            ),
        )
        .unwrap();
        fs::write(
            system_dir.join("hermes-gateway-other.service"),
            "[Service]\nEnvironment=HERMES_HOME=/elsewhere\n",
        )
        .unwrap();
        fs::write(system_dir.join("unrelated.service"), "[Service]\n").unwrap();
        let log = temporary.path().join("runner.log");
        let runner = LogRunner { path: log.clone() };
        // Non-root leaves the unit and prints the sudo warning.
        assert!(!uninstall_gateway_service_with_home_and_system_dir(
            &user_home,
            &state_root,
            &state_root,
            &runner,
            &system_dir,
            501,
        ));
        assert!(system_dir.join("hermes-gateway.service").is_file());
        // Root stops/disables/removes the matching system unit and reloads.
        assert!(uninstall_gateway_service_with_home_and_system_dir(
            &user_home,
            &state_root,
            &state_root,
            &runner,
            &system_dir,
            0,
        ));
        assert!(!system_dir.join("hermes-gateway.service").exists());
        assert!(system_dir.join("hermes-gateway-other.service").exists());
        assert!(system_dir.join("unrelated.service").exists());
        let calls = fs::read_to_string(&log).unwrap();
        assert!(
            calls.contains("systemctl stop hermes-gateway.service"),
            "{calls}"
        );
        assert!(
            calls.contains("systemctl disable hermes-gateway.service"),
            "{calls}"
        );
        assert!(
            calls.lines().any(|line| line == "systemctl daemon-reload"),
            "{calls}"
        );
        assert!(!calls.contains("--user"), "{calls}");
    }

    #[test]
    fn revive_starts_installed_service_with_fake_runner_and_skips_uninstalled() {
        let temporary = tempfile::tempdir().unwrap();
        let user_home = temporary.path().join("home");
        let state_root = temporary.path().join("state");
        let launch_agents = user_home.join("Library/LaunchAgents");
        fs::create_dir_all(&launch_agents).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        let log = temporary.path().join("runner.log");
        let runner = LogRunner { path: log.clone() };
        assert_eq!(
            start_gateway_services_for_state_with_home(
                &user_home,
                &state_root,
                &state_root,
                &runner
            ),
            0
        );
        assert!(!log.exists());
        fs::write(
            launch_agents.join("ai.hermes.gateway.plist"),
            format!("<plist>{}</plist>", state_root.display()),
        )
        .unwrap();
        assert_eq!(
            start_gateway_services_for_state_with_home(
                &user_home,
                &state_root,
                &state_root,
                &runner
            ),
            1
        );
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("launchctl kickstart -k gui/"), "{calls}");
    }

    #[test]
    fn restart_hook_uses_matching_service_and_fake_runner() {
        let temporary = tempfile::tempdir().unwrap();
        let user_home = temporary.path().join("home");
        let state_root = temporary.path().join("state");
        let launch_agents = user_home.join("Library/LaunchAgents");
        fs::create_dir_all(&launch_agents).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        fs::write(
            launch_agents.join("ai.hermes.gateway.plist"),
            format!("<plist>{}</plist>", state_root.display()),
        )
        .unwrap();
        let log = temporary.path().join("runner.log");
        let runner = LogRunner { path: log.clone() };
        assert_eq!(
            restart_gateway_services_for_state_with_home(&user_home, &state_root, &runner),
            1
        );
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("launchctl kickstart -k gui/"), "{calls}");
    }
}

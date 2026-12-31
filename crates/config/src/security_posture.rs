//! Startup security posture checks (`hermes_cli/security_audit_startup.py`).
//!
//! Surfaces dangerous host/deployment posture as advisory warnings: running as root, sshd password
//! authentication enabled, running in a container with an ephemeral data directory, and a network
//! reachable API server with no API key. Checks are independent and fail-safe: an internal error
//! contributes no finding and nothing here blocks startup or a command.

use std::fs;
use std::io::Write;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

/// Human-readable warning for an effective uid of 0 on POSIX systems. Windows always reports
/// `false` upstream, so callers pass `false` there.
pub fn root_warning(is_root: bool) -> Option<String> {
    if !is_root {
        return None;
    }
    Some(
        "Running as ROOT. The agent's terminal/file tools execute with full root privileges — a single \
         prompt-injection or exposed endpoint is a full host compromise. Run Hermes as an unprivileged user \
         (or in a sandboxed terminal backend / container with a non-root user)."
            .to_owned(),
    )
}

fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        rustix::process::geteuid().as_raw() == 0
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Non-comment, non-empty sshd config lines from `sshd_config` and sorted `sshd_config.d/*.conf`
/// drop-ins. Missing files or unreadable directories simply contribute nothing.
pub fn read_sshd_config_lines(config_dir: &Path) -> Vec<String> {
    let mut paths = vec![config_dir.join("sshd_config")];
    if let Ok(entries) = fs::read_dir(config_dir.join("sshd_config.d")) {
        let mut dropins: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("conf"))
            })
            .collect();
        dropins.sort();
        paths.extend(dropins);
    }
    let mut lines = Vec::new();
    for path in paths {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                lines.push(trimmed.to_owned());
            }
        }
    }
    lines
}

/// Upstream last-directive-wins `PasswordAuthentication` parser. A config with no directive
/// defaults to `yes` in OpenSSH, so it warns with the default qualifier; no config at all is not
/// a finding.
pub fn ssh_password_auth_warning_from_lines(lines: &[String]) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    let mut directives: Vec<String> = Vec::new();
    for line in lines {
        let mut parts = line.split_whitespace();
        let Some(keyword) = parts.next() else {
            continue;
        };
        if !keyword.eq_ignore_ascii_case("PasswordAuthentication") {
            continue;
        }
        if let Some(value) = parts.next() {
            let value = value.split('#').next().unwrap_or(value).trim();
            if !value.is_empty() {
                directives.push(value.to_ascii_lowercase());
            }
        }
    }
    if directives.last().is_some_and(|value| value == "no") {
        return None;
    }
    let qualifier = if directives.is_empty() {
        " (default — no explicit directive)"
    } else {
        ""
    };
    Some(format!(
        "SSH password authentication is ENABLED{qualifier}. Password auth is brute-forceable and dangerous \
         on an internet-facing box. Set 'PasswordAuthentication no' in sshd_config and use key-based auth."
    ))
}

/// Upstream `_in_container` inputs. `desktop_child` mirrors `HERMES_DESKTOP_CHILD_PID`: a desktop
/// child process is not a server container even if its cgroup mentions container runtimes.
pub fn in_container_from(dockerenv: bool, desktop_child: bool, cgroup: Option<&str>) -> bool {
    if dockerenv {
        return true;
    }
    if desktop_child {
        return false;
    }
    cgroup.is_some_and(|cgroup| {
        ["docker", "containerd", "kubepods", "libpod"]
            .iter()
            .any(|token| cgroup.contains(token))
    })
}

fn in_container() -> bool {
    let dockerenv = Path::new("/.dockerenv").exists();
    let desktop_child = std::env::var("HERMES_DESKTOP_CHILD_PID")
        .ok()
        .is_some_and(|value| !value.is_empty());
    let cgroup = fs::read_to_string("/proc/1/cgroup").ok();
    in_container_from(dockerenv, desktop_child, cgroup.as_deref())
}

/// Interpret `/proc/mounts` content for `target`: the longest mountpoint at or above `target`
/// decides whether it lives on a persistent filesystem. `None` means the mount table could not
/// be read, which fails safe (no warning) just like upstream.
pub fn path_is_mounted_from(target: &Path, mounts: Option<&str>) -> bool {
    let Some(mounts) = mounts else {
        return true;
    };
    let resolved = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let mut best: Option<(PathBuf, String)> = None;
    for line in mounts.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let mountpoint = PathBuf::from(parts[1]);
        let covers = (parts[1] == "/" && resolved.is_absolute())
            || resolved == mountpoint
            || resolved.starts_with(&mountpoint);
        if !covers {
            continue;
        }
        let replace = best
            .as_ref()
            .is_none_or(|(current, _)| mountpoint.as_os_str().len() > current.as_os_str().len());
        if replace {
            best = Some((mountpoint, parts[2].to_owned()));
        }
    }
    match best {
        Some((_, fstype)) => !matches!(fstype.as_str(), "overlay" | "tmpfs" | "aufs"),
        None => true,
    }
}

/// Warning when a container's Hermes data directory is on an ephemeral container root overlay.
pub fn container_volume_warning(
    container: bool,
    hermes_home: &Path,
    mounts: Option<&str>,
) -> Option<String> {
    if !container || path_is_mounted_from(hermes_home, mounts) {
        return None;
    }
    Some(format!(
        "Running in a container but the data dir ({}) is NOT on a persistent volume mount — sessions, \
         memory, skills, and API keys are ephemeral and lost on container restart. Mount a host volume \
         over the HERMES_HOME data directory.",
        hermes_home.display()
    ))
}

fn ip_is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback(),
        IpAddr::V6(ip) => {
            if ip.is_loopback() {
                return true;
            }
            match ip.to_ipv4_mapped() {
                Some(mapped) => mapped.is_loopback(),
                None => false,
            }
        }
    }
}

/// Upstream `gateway.platforms.base.is_network_accessible`: loopback literals (including
/// IPv4-mapped IPv6 loopback) are local; any non-loopback resolved address is network-accessible;
/// DNS failures fail closed as network-accessible.
pub fn is_network_accessible(host: &str) -> bool {
    let trimmed = host.trim();
    let candidate = trimmed
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = candidate.parse::<IpAddr>() {
        return !ip_is_loopback(ip);
    }
    let mut resolved = false;
    match (candidate, 0u16).to_socket_addrs() {
        Ok(addresses) => {
            for address in addresses {
                resolved = true;
                if !ip_is_loopback(address.ip()) {
                    return true;
                }
            }
            !resolved
        }
        Err(_) => true,
    }
}

/// Warning for an enabled API server bound beyond loopback without any configured key.
pub fn network_listener_warnings(enabled: bool, host: &str, key: &str) -> Vec<String> {
    if !enabled || host.trim().is_empty() || !is_network_accessible(host) || !key.trim().is_empty()
    {
        return Vec::new();
    }
    vec![format!(
        "OpenAI-compatible API server is network-accessible ({host}) with NO API_SERVER_KEY. It dispatches \
         terminal-capable agent work — an unauthenticated network endpoint is remote code execution. Set a \
         strong API_SERVER_KEY."
    )]
}

/// Inputs for the pure posture evaluator; tests can build this deterministically without touching
/// the host's uid, `/etc/ssh`, `/proc`, or environment.
pub struct PostureInputs<'a> {
    pub is_root: bool,
    pub sshd_lines: &'a [String],
    pub in_container: bool,
    pub mounts: Option<&'a str>,
    pub api_server_enabled: bool,
    pub api_host: &'a str,
    pub api_key: &'a str,
}

pub fn evaluate(inputs: &PostureInputs<'_>, hermes_home: &Path) -> Vec<String> {
    let mut findings = Vec::new();
    if let Some(warning) = root_warning(inputs.is_root) {
        findings.push(warning);
    }
    if let Some(warning) = ssh_password_auth_warning_from_lines(inputs.sshd_lines) {
        findings.push(warning);
    }
    if let Some(warning) = container_volume_warning(inputs.in_container, hermes_home, inputs.mounts)
    {
        findings.push(warning);
    }
    findings.extend(network_listener_warnings(
        inputs.api_server_enabled,
        inputs.api_host,
        inputs.api_key,
    ));
    findings
}

fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Run all checks for `root` against the merged profile `config`. A failing check contributes no
/// finding and never raises.
pub fn audit(root: &Path, config: &Value) -> Vec<String> {
    let sshd_lines = std::panic::catch_unwind(|| read_sshd_config_lines(Path::new("/etc/ssh")))
        .unwrap_or_default();
    let container = std::panic::catch_unwind(in_container).unwrap_or(false);
    let mounts =
        std::panic::catch_unwind(|| fs::read_to_string("/proc/mounts").ok()).unwrap_or(None);
    let api = config
        .get("platforms")
        .and_then(|platforms| platforms.get("api_server"));
    let enabled = api
        .and_then(|api| api.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let extra = api.and_then(|api| api.get("extra"));
    let profile_env = crate::credentials::ProfileEnv::load(root);
    let env = |name: &str| profile_env.resolve(name, |key| std::env::var(key).ok());
    let host = non_empty_string(extra.and_then(|extra| extra.get("host")))
        .or_else(|| non_empty_string(api.and_then(|api| api.get("host"))))
        .or_else(|| env("API_SERVER_HOST"))
        .unwrap_or_else(|| "127.0.0.1".to_owned());
    let key = non_empty_string(extra.and_then(|extra| extra.get("key")))
        .or_else(|| non_empty_string(api.and_then(|api| api.get("key"))))
        .or_else(|| env("API_SERVER_KEY"))
        .unwrap_or_default();
    let inputs = PostureInputs {
        is_root: std::panic::catch_unwind(running_as_root).unwrap_or(false),
        sshd_lines: &sshd_lines,
        in_container: container,
        mounts: mounts.as_deref(),
        api_server_enabled: enabled,
        api_host: &host,
        api_key: &key,
    };
    evaluate(&inputs, root)
}

/// Human-readable rendering shared by doctor/security commands.
pub fn render_lines(findings: &[String]) -> Vec<String> {
    findings
        .iter()
        .map(|finding| format!("  \u{26a0} {finding}"))
        .collect()
}

static STARTUP_AUDIT_RAN: AtomicBool = AtomicBool::new(false);

/// Emit the warning lines for `findings` (used by the once-per-process startup logger).
pub fn emit_startup_warnings(findings: &[String], log: &mut impl FnMut(&str)) {
    if findings.is_empty() {
        return;
    }
    log(&format!(
        "Security posture audit found {} issue(s) — review your deployment:",
        findings.len()
    ));
    for (index, finding) in findings.iter().enumerate() {
        log(&format!(
            "  [security {}/{}] {finding}",
            index + 1,
            findings.len()
        ));
    }
}

/// Run the posture audit once per process (unless `force`) and emit each finding through `log`.
/// Mirrors upstream `log_startup_security_warnings`; callers log warnings, never block startup.
pub fn log_startup_security_warnings(
    root: &Path,
    config: &Value,
    force: bool,
    log: &mut impl FnMut(&str),
) -> Vec<String> {
    if !force && STARTUP_AUDIT_RAN.swap(true, Ordering::SeqCst) {
        return Vec::new();
    }
    STARTUP_AUDIT_RAN.store(true, Ordering::SeqCst);
    let findings = audit(root, config);
    emit_startup_warnings(&findings, log);
    findings
}

/// Effective merged profile config (raw `config.yaml` + env refs) for posture checks.
pub fn effective_config(root: &Path) -> Value {
    let raw = crate::profile_config::read_config(root).unwrap_or_default();
    crate::document::merged_config_for_profile(root, &raw).unwrap_or_else(|_| serde_json::json!({}))
}

/// Once-per-process startup posture logger for a profile root, resolving the merged config.
pub fn log_startup_security_warnings_for_profile(
    root: &Path,
    force: bool,
    log: &mut impl FnMut(&str),
) -> Vec<String> {
    let config = effective_config(root);
    log_startup_security_warnings(root, &config, force, log)
}

/// Append startup posture warnings to `<profile>/logs/agent.log` (for entry points without the
/// CLI logging pipeline, e.g. the TUI binary). Warnings are static host-posture strings.
pub fn log_startup_security_warnings_to_agent_log(root: &Path, force: bool) -> Vec<String> {
    log_startup_security_warnings_for_profile(root, force, &mut |line| {
        let dir = root.join("logs");
        if fs::create_dir_all(&dir).is_err() {
            return;
        }
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("agent.log"))
        {
            let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S,%3f");
            let _ = writeln!(file, "{timestamp} WARNING hermes.security_audit: {line}");
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    static STARTUP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn warnings(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|line| (*line).to_owned()).collect()
    }

    #[test]
    fn root_check_warns_only_for_effective_uid_zero() {
        assert!(root_warning(false).is_none());
        assert!(root_warning(true).unwrap().contains("Running as ROOT"));
    }

    #[test]
    fn sshd_config_reads_dropins_and_last_password_directive_wins() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("sshd_config"),
            "\u{feff}# comment\nPasswordAuthentication yes\nPermitRootLogin no\n",
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("sshd_config.d")).unwrap();
        fs::write(
            dir.path().join("sshd_config.d/50-cloud.conf"),
            "PasswordAuthentication no\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("sshd_config.d/10-old.conf"),
            "PasswordAuthentication yes\n",
        )
        .unwrap();
        let lines = read_sshd_config_lines(dir.path());
        assert!(lines.iter().any(|line| line == "PermitRootLogin no"));
        assert!(
            ssh_password_auth_warning_from_lines(&lines).is_none(),
            "{lines:?}"
        );
        // Last directive in drop-in sort order wins; a later yes re-enables the warning.
        fs::write(
            dir.path().join("sshd_config.d/60-late.conf"),
            "PasswordAuthentication yes\n",
        )
        .unwrap();
        let lines = read_sshd_config_lines(dir.path());
        assert!(
            ssh_password_auth_warning_from_lines(&lines)
                .unwrap()
                .contains("SSH password authentication is ENABLED")
        );
        assert!(ssh_password_auth_warning_from_lines(&[]).is_none());
        let explicit_yes =
            ssh_password_auth_warning_from_lines(&warnings(&["PasswordAuthentication yes"]))
                .unwrap();
        assert!(explicit_yes.contains("SSH password authentication is ENABLED"));
        assert!(!explicit_yes.contains("default — no explicit directive"));
        let default_yes = ssh_password_auth_warning_from_lines(&warnings(&["Port 22"])).unwrap();
        assert!(default_yes.contains("default — no explicit directive"));
    }

    #[test]
    fn container_detection_and_mount_classification() {
        assert!(in_container_from(true, false, None));
        assert!(in_container_from(false, false, Some("0::/docker/abc")));
        assert!(!in_container_from(false, true, Some("0::/docker/abc")));
        assert!(!in_container_from(false, false, Some("0::/init.scope")));

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let root_str = root.display().to_string();
        let mounts = format!(
            "overlay / overlay rw 0 0\ntmpfs /tmp tmpfs rw 0 0\n/dev/sda1 {root_str} ext4 rw 0 0\n"
        );
        assert!(path_is_mounted_from(&root, Some(&mounts)));
        assert!(!path_is_mounted_from(
            &root,
            Some("overlay / overlay rw 0 0\n")
        ));
        assert!(path_is_mounted_from(&root, None));
        assert!(
            container_volume_warning(true, &root, Some("overlay / overlay rw 0 0\n"))
                .unwrap()
                .contains("NOT on a persistent volume mount")
        );
        assert!(
            container_volume_warning(false, &root, Some("overlay / overlay rw 0 0\n")).is_none()
        );
        assert!(container_volume_warning(true, &root, Some(&mounts)).is_none());
    }

    #[test]
    fn network_accessible_hosts_match_loopback_and_fail_closed_dns() {
        for local in ["127.0.0.1", "127.2.3.4", "::1", "[::1]", "::ffff:127.0.0.1"] {
            assert!(!is_network_accessible(local), "{local}");
        }
        for remote in ["0.0.0.0", "::", "192.168.1.10", "::ffff:10.0.0.1"] {
            assert!(is_network_accessible(remote), "{remote}");
        }
        let warning = network_listener_warnings(true, "0.0.0.0", "");
        assert_eq!(warning.len(), 1);
        assert!(warning[0].contains("NO API_SERVER_KEY"));
        assert!(network_listener_warnings(false, "0.0.0.0", "").is_empty());
        assert!(network_listener_warnings(true, "127.0.0.1", "").is_empty());
        assert!(network_listener_warnings(true, "0.0.0.0", "secret-key").is_empty());
    }

    #[test]
    fn evaluate_aggregates_independent_checks_and_clean_posture_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        fs::create_dir_all(&root).unwrap();
        let sshd = warnings(&["PasswordAuthentication yes"]);
        let dirty = PostureInputs {
            is_root: true,
            sshd_lines: &sshd,
            in_container: true,
            mounts: Some("overlay / overlay rw 0 0\n"),
            api_server_enabled: true,
            api_host: "0.0.0.0",
            api_key: "",
        };
        assert_eq!(evaluate(&dirty, &root).len(), 4);
        let clean = PostureInputs {
            is_root: false,
            sshd_lines: &warnings(&["PasswordAuthentication no"]),
            in_container: false,
            mounts: None,
            api_server_enabled: false,
            api_host: "0.0.0.0",
            api_key: "",
        };
        assert!(evaluate(&clean, &root).is_empty());
        assert_eq!(
            render_lines(&warnings(&["hello"])),
            vec!["  \u{26a0} hello".to_owned()]
        );
    }

    #[test]
    fn startup_warnings_to_agent_log_write_findings_once() {
        let _guard = STARTUP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("config.yaml"),
            "platforms:\n  api_server:\n    enabled: true\n    extra:\n      host: 0.0.0.0\n",
        )
        .unwrap();
        STARTUP_AUDIT_RAN.store(false, Ordering::SeqCst);
        let findings = log_startup_security_warnings_to_agent_log(root, false);
        assert!(
            findings
                .iter()
                .any(|finding| finding.contains("NO API_SERVER_KEY")),
            "{findings:?}"
        );
        let log = fs::read_to_string(root.join("logs/agent.log")).unwrap();
        assert!(log.contains("WARNING hermes.security_audit:"), "{log}");
        assert!(log.contains("NO API_SERVER_KEY"), "{log}");
        let second = log_startup_security_warnings_to_agent_log(root, false);
        assert!(second.is_empty());
        STARTUP_AUDIT_RAN.store(false, Ordering::SeqCst);
    }

    #[test]
    fn startup_warnings_emit_once_per_process_unless_forced() {
        let _guard = STARTUP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = serde_json::json!({});
        STARTUP_AUDIT_RAN.store(false, Ordering::SeqCst);
        let mut lines = Vec::new();
        let first = log_startup_security_warnings(root, &config, false, &mut |line| {
            lines.push(line.to_owned());
        });
        assert_eq!(
            lines.len(),
            if first.is_empty() { 0 } else { first.len() + 1 }
        );
        let second = log_startup_security_warnings(root, &config, false, &mut |line| {
            lines.push(line.to_owned());
        });
        assert!(second.is_empty());
        let forced = log_startup_security_warnings(root, &config, true, &mut |line| {
            lines.push(line.to_owned());
        });
        assert_eq!(forced.len(), first.len());
        STARTUP_AUDIT_RAN.store(true, Ordering::SeqCst);

        let mut emitted = Vec::new();
        emit_startup_warnings(&warnings(&["one", "two"]), &mut |line| {
            emitted.push(line.to_owned());
        });
        assert!(emitted[0].contains("2 issue(s)"), "{emitted:?}");
        assert!(emitted[1].contains("[security 1/2] one"), "{emitted:?}");
        assert!(emitted[2].contains("[security 2/2] two"), "{emitted:?}");
    }
}

//! Docker egress proxy status (`hermes_cli/proxy_cli.py::egress_status_section` and
//! `format_status_text`, `agent/proxy_sources/iron_proxy.py::get_status`).
//!
//! Shared by the CLI `/status` trailing section and the authenticated dashboard
//! `GET /api/egress/status` route. Never returns proxy tokens: mappings are masked with
//! [`mask_secret`] in the text and preview-only in the structured payload.

use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use crate::credentials::ProfileEnv;
use crate::document::{self as doc, mask_secret};
use crate::egress_docker::{
    DockerEgressConfig, DockerEgressPlan, DockerEgressStatus, build_docker_egress,
};

const DEFAULT_TUNNEL_PORT: u16 = 9090;
const UNCOVERED_ENV: [&str; 3] = [
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
];

#[derive(Default)]
struct ProxyConfig {
    enabled: bool,
    credential_source: String,
    enforce_on_docker: bool,
    tunnel_port: u16,
}

fn load_proxy_config(root: &Path) -> ProxyConfig {
    let mut config = ProxyConfig {
        enabled: false,
        credential_source: "env".to_owned(),
        enforce_on_docker: true,
        tunnel_port: DEFAULT_TUNNEL_PORT,
    };
    let Ok(raw) = crate::profile_config::read_config(root) else {
        return config;
    };
    let Ok(merged) = doc::merged_config(&raw) else {
        return config;
    };
    let Some(proxy) = doc::get_path(&merged, "proxy").ok().flatten() else {
        return config;
    };
    if let Some(enabled) = proxy.get("enabled").and_then(Value::as_bool) {
        config.enabled = enabled;
    }
    if let Some(source) = proxy
        .get("credential_source")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    {
        config.credential_source = source.trim().to_owned();
    }
    if let Some(enforce) = proxy.get("enforce_on_docker").and_then(Value::as_bool) {
        config.enforce_on_docker = enforce;
    }
    if let Some(port) = proxy.get("tunnel_port").and_then(Value::as_u64)
        && (1..=65534).contains(&port)
    {
        config.tunnel_port = port as u16;
    }
    config
}

struct ProxyStatus {
    binary_path: Option<PathBuf>,
    binary_version: Option<String>,
    config_path: Option<PathBuf>,
    ca_cert_path: Option<PathBuf>,
    pid: Option<u32>,
    listening: bool,
    tunnel_port: u16,
}

impl ProxyStatus {
    fn configured(&self) -> bool {
        self.config_path.as_ref().is_some_and(|path| path.exists())
            && self.ca_cert_path.as_ref().is_some_and(|path| path.exists())
    }
}

/// Injectable status probes (binary resolution/version, pid liveness, port listening,
/// secret lookup). Production uses [`SystemEgressProbe`]; tests use a deterministic fake.
pub trait EgressProbe: Send + Sync {
    fn find_binary(&self, name: &str) -> Option<PathBuf>;
    fn binary_version(&self, binary: &Path) -> Option<String>;
    fn pid_alive(&self, pid: u32) -> bool;
    fn port_listening(&self, host: &str, port: u16) -> bool;
    fn configured_secret(&self, env: &ProfileEnv, name: &str) -> Option<String>;
}

#[derive(Default)]
pub struct SystemEgressProbe;

impl EgressProbe for SystemEgressProbe {
    fn find_binary(&self, name: &str) -> Option<PathBuf> {
        find_on_path(name)
    }

    fn binary_version(&self, binary: &Path) -> Option<String> {
        binary_version(binary)
    }

    fn pid_alive(&self, pid: u32) -> bool {
        pid_alive(pid)
    }

    fn port_listening(&self, host: &str, port: u16) -> bool {
        port_listening(host, port)
    }

    fn configured_secret(&self, env: &ProfileEnv, name: &str) -> Option<String> {
        configured_secret(env, name)
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = directory.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

fn binary_version(binary: &Path) -> Option<String> {
    let output = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = if !output.stdout.is_empty() {
        String::from_utf8_lossy(&output.stdout).into_owned()
    } else {
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let text = text.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn parse_listen(value: &str) -> Option<(String, u16)> {
    let (host, port) = value.rsplit_once(':')?;
    let port = port.parse::<u16>().ok()?;
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    Some((host.to_owned(), port))
}

fn probe_target(proxy_yaml: &Path, configured_port: u16) -> (String, u16) {
    let fallback = ("127.0.0.1".to_owned(), configured_port);
    let Ok(text) = std::fs::read_to_string(proxy_yaml) else {
        return fallback;
    };
    let Ok(document) = doc::parse_document(&text) else {
        return fallback;
    };
    for (section, keys) in [
        ("proxy", &["tunnel_listen", "http_listen"][..]),
        ("proxy", &["http_listen"][..]),
    ] {
        let Some(block) = document.get(section) else {
            continue;
        };
        for key in keys {
            if let Some(value) = block.get(*key).and_then(Value::as_str)
                && let Some(parsed) = parse_listen(value)
            {
                return parsed;
            }
        }
    }
    fallback
}

fn read_pid(state: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(state.join("iron-proxy.pid")).ok()?;
    let pid = text.trim().parse::<u32>().ok()?;
    (pid > 0).then_some(pid)
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let proc = Path::new("/proc").join(pid.to_string());
        if !proc.exists() {
            return false;
        }
        if let Ok(cmdline) = std::fs::read(proc.join("cmdline")) {
            let first = cmdline
                .split(|byte| *byte == 0)
                .next()
                .map(String::from_utf8_lossy)
                .unwrap_or_default();
            let base = first.rsplit('/').next().unwrap_or(&first);
            return base.starts_with("iron-proxy");
        }
    }
    let Ok(output) = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let comm = String::from_utf8_lossy(&output.stdout);
    let base = comm.trim().rsplit('/').next().unwrap_or("");
    base.starts_with("iron-proxy")
}

fn port_listening(host: &str, port: u16) -> bool {
    let probe_host = match host {
        "0.0.0.0" | "::" => "127.0.0.1",
        other => other,
    };
    let query = format!("{probe_host}:{port}");
    let Ok(addresses) = query.to_socket_addrs() else {
        return false;
    };
    for address in addresses {
        if TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok() {
            return true;
        }
    }
    false
}

fn status(state: &Path, proxy: &ProxyConfig, probe: &dyn EgressProbe) -> ProxyStatus {
    let proxy_yaml = state.join("proxy.yaml");
    let ca = state.join("ca.crt");
    let (host, tunnel_port) = probe_target(&proxy_yaml, proxy.tunnel_port);
    let binary_path = probe.find_binary("iron-proxy");
    let binary_version = binary_path
        .as_deref()
        .and_then(|path| probe.binary_version(path));
    let pid = read_pid(state).filter(|pid| probe.pid_alive(*pid));
    let listening = pid.is_some() && probe.port_listening(&host, tunnel_port);
    ProxyStatus {
        binary_path,
        binary_version,
        config_path: proxy_yaml.exists().then_some(proxy_yaml),
        ca_cert_path: ca.exists().then_some(ca),
        pid,
        listening,
        tunnel_port,
    }
}

fn configured_secret(env: &ProfileEnv, name: &str) -> Option<String> {
    env.resolve(name, |name| std::env::var(name).ok())
}

struct Mapping {
    proxy_token: String,
    env_name: String,
    upstream_hosts: Vec<String>,
}

fn load_mappings(state: &Path) -> Vec<Mapping> {
    let path = state.join("mappings.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    value
        .get("tokens")
        .and_then(Value::as_array)
        .map(|tokens| {
            tokens
                .iter()
                .filter_map(|item| {
                    let proxy_token = item.get("proxy_token")?.as_str()?.to_owned();
                    let env_name = item.get("env_name")?.as_str()?.to_owned();
                    let upstream_hosts = item
                        .get("upstream_hosts")
                        .and_then(Value::as_array)
                        .map(|hosts| {
                            hosts
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(Mapping {
                        proxy_token,
                        env_name,
                        upstream_hosts,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn uncovered_providers(root: &Path, probe: &dyn EgressProbe) -> Vec<String> {
    let env = ProfileEnv::load(root);
    UNCOVERED_ENV
        .iter()
        .copied()
        .filter(|name| {
            probe
                .configured_secret(&env, name)
                .is_some_and(|value| !value.is_empty())
        })
        .map(str::to_owned)
        .collect()
}

fn format_text(
    proxy: &ProxyConfig,
    status: &ProxyStatus,
    mappings: &[Mapping],
    uncovered: &[String],
) -> String {
    let yn = |value: bool| if value { "yes" } else { "no" };
    let mut lines = vec![
        "Egress proxy status".to_owned(),
        String::new(),
        format!("Enabled: {}", yn(proxy.enabled)),
        format!(
            "Binary: {}",
            status
                .binary_path
                .as_ref()
                .map_or("(missing)".to_owned(), |path| path.display().to_string())
        ),
        format!(
            "Binary version: {}",
            status.binary_version.as_deref().unwrap_or("(unknown)")
        ),
        format!(
            "Config: {}",
            status
                .config_path
                .as_ref()
                .map_or("(not generated)".to_owned(), |path| path
                    .display()
                    .to_string())
        ),
        format!(
            "CA cert: {}",
            status
                .ca_cert_path
                .as_ref()
                .map_or("(not generated)".to_owned(), |path| path
                    .display()
                    .to_string())
        ),
        format!("Tunnel port: {}", status.tunnel_port),
        format!(
            "Process: {}",
            status
                .pid
                .map_or("(stopped)".to_owned(), |pid| format!("pid {pid}"))
        ),
        format!("Listening: {}", yn(status.listening)),
        format!("Credential src: {}", proxy.credential_source),
        format!("Docker enforce: {}", yn(proxy.enforce_on_docker)),
        "Scope: Docker backend only in this release".to_owned(),
    ];
    if !mappings.is_empty() {
        lines.push(String::new());
        lines.push("Token mappings:".to_owned());
        for mapping in mappings {
            lines.push(format!(
                "  - {}: {} ({})",
                mapping.env_name,
                mask_secret(&mapping.proxy_token),
                mapping.upstream_hosts.join(", ")
            ));
        }
    }
    if !uncovered.is_empty() {
        lines.push(String::new());
        lines.push(
            "Uncovered providers (real credentials still visible inside the sandbox):".to_owned(),
        );
        for name in uncovered {
            lines.push(format!("  - {name}"));
        }
    }
    if proxy.enabled && !status.configured() {
        lines.push(String::new());
        lines.push(
            "Next: run `hermes egress setup` to mint tokens and write proxy.yaml.".to_owned(),
        );
    } else if proxy.enabled && !(status.pid.is_some() && status.listening) {
        lines.push(String::new());
        lines.push("Next: run `hermes egress start` before launching Docker sandboxes.".to_owned());
    }
    lines.join("\n")
}

/// `format_status_text(show_tokens=False)`.
pub fn format_status_text(root: &Path) -> String {
    format_status_text_with(root, &SystemEgressProbe)
}

pub fn format_status_text_with(root: &Path, probe: &dyn EgressProbe) -> String {
    let state = root.join("proxy");
    let proxy = load_proxy_config(root);
    let status = status(&state, &proxy, probe);
    let mappings = load_mappings(&state);
    let uncovered = uncovered_providers(root, probe);
    format_text(&proxy, &status, &mappings, &uncovered)
}

/// Structured, redacted egress status for the dashboard (`GET /api/egress/status`).
pub fn status_payload(root: &Path) -> Value {
    status_payload_with(root, &SystemEgressProbe)
}

pub fn status_payload_with(root: &Path, probe: &dyn EgressProbe) -> Value {
    let state = root.join("proxy");
    let proxy = load_proxy_config(root);
    let status = status(&state, &proxy, probe);
    let mappings = load_mappings(&state);
    let uncovered = uncovered_providers(root, probe);
    let text = format_text(&proxy, &status, &mappings, &uncovered);
    let mapping_rows: Vec<Value> = mappings
        .iter()
        .map(|mapping| {
            json!({
                "env_name": mapping.env_name,
                "token_preview": mask_secret(&mapping.proxy_token),
                "upstream_hosts": mapping.upstream_hosts,
            })
        })
        .collect();
    let next_step = if proxy.enabled && !status.configured() {
        Some("Run `hermes egress setup` to mint tokens and write proxy.yaml.")
    } else if proxy.enabled && !(status.pid.is_some() && status.listening) {
        Some("Run `hermes egress start` before launching Docker sandboxes.")
    } else {
        None
    };
    json!({
        "text": text,
        "enabled": proxy.enabled,
        "configured": status.configured(),
        "process_running": status.pid.is_some(),
        "listening": status.listening,
        "pid": status.pid,
        "tunnel_port": status.tunnel_port,
        "credential_source": proxy.credential_source,
        "enforce_on_docker": proxy.enforce_on_docker,
        "binary_available": status.binary_path.is_some(),
        "binary_version": status.binary_version,
        "config_present": status.config_path.is_some(),
        "ca_cert_present": status.ca_cert_path.is_some(),
        "mappings": mapping_rows,
        "uncovered_providers": uncovered,
        "next_step": next_step,
        "scope": "Docker backend only in this release",
        "tokens_included": false,
    })
}

/// Build the Docker backend egress posture for a profile (upstream
/// `terminal_backends.docker._egress_proxy_args_for_docker`).
pub fn docker_egress_plan(root: &Path) -> Result<DockerEgressPlan, String> {
    docker_egress_plan_with(root, &SystemEgressProbe)
}

pub fn docker_egress_plan_with(
    root: &Path,
    probe: &dyn EgressProbe,
) -> Result<DockerEgressPlan, String> {
    let state = root.join("proxy");
    let proxy = load_proxy_config(root);
    let status = status(&state, &proxy, probe);
    let mappings = crate::proxy_sources::load_mappings(&state);
    let config = DockerEgressConfig {
        enabled: proxy.enabled,
        enforce: proxy.enforce_on_docker,
    };
    let status_view = DockerEgressStatus {
        configured: status.configured(),
        pid: status.pid,
        listening: status.listening,
        tunnel_port: status.tunnel_port,
        ca_cert_path: status.ca_cert_path.clone(),
    };
    build_docker_egress(&config, &status_view, &mappings)
}

/// `egress_status_lines`: blank line first, empty unless the proxy is enabled or set up.
pub fn status_lines(root: &Path) -> Vec<String> {
    status_lines_with(root, &SystemEgressProbe)
}

pub fn status_lines_with(root: &Path, probe: &dyn EgressProbe) -> Vec<String> {
    let state = root.join("proxy");
    let proxy = load_proxy_config(root);
    let set_up = state.join("proxy.yaml").is_file() && state.join("ca.crt").is_file();
    if !(set_up || proxy.enabled) {
        return Vec::new();
    }
    let text = format_status_text_with(root, probe);
    let mut lines = vec![String::new()];
    lines.extend(text.split('\n').map(str::to_owned));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_section_unless_enabled_or_set_up() {
        let dir = tempfile::tempdir().unwrap();
        assert!(status_lines(dir.path()).is_empty());
    }

    #[test]
    fn enabled_proxy_renders_rows_and_masks_mappings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.yaml"), "proxy:\n  enabled: true\n").unwrap();
        let proxy = dir.path().join("proxy");
        std::fs::create_dir_all(&proxy).unwrap();
        std::fs::write(proxy.join("proxy.yaml"), "proxy: {}\n").unwrap();
        std::fs::write(proxy.join("ca.crt"), "ca").unwrap();
        std::fs::write(
            proxy.join("mappings.json"),
            r#"{"tokens":[{"proxy_token":"sk-proj-1234567890abcdef","env_name":"OPENAI_API_KEY","upstream_hosts":["api.openai.com"]}]}"#,
        )
        .unwrap();
        let lines = status_lines(dir.path());
        let text = lines.join("\n");
        assert!(text.contains("Egress proxy status"), "{text}");
        assert!(text.contains("Enabled: yes"), "{text}");
        assert!(text.contains("Tunnel port: 9090"), "{text}");
        assert!(text.contains("Process: (stopped)"), "{text}");
        assert!(
            text.contains("  - OPENAI_API_KEY: sk-p...cdef (api.openai.com)"),
            "{text}"
        );
        let payload = status_payload(dir.path());
        assert_eq!(payload["enabled"], json!(true));
        assert_eq!(payload["tokens_included"], json!(false));
        assert!(!payload.to_string().contains("1234567890abcdef"));
        assert_eq!(
            payload["mappings"][0]["token_preview"],
            json!("sk-p...cdef")
        );
    }

    struct FakeProbe {
        binary: Option<PathBuf>,
        version: Option<String>,
        alive: bool,
        listening: bool,
        secret: Option<String>,
    }

    impl EgressProbe for FakeProbe {
        fn find_binary(&self, _name: &str) -> Option<PathBuf> {
            self.binary.clone()
        }
        fn binary_version(&self, _binary: &Path) -> Option<String> {
            self.version.clone()
        }
        fn pid_alive(&self, _pid: u32) -> bool {
            self.alive
        }
        fn port_listening(&self, _host: &str, _port: u16) -> bool {
            self.listening
        }
        fn configured_secret(&self, _env: &ProfileEnv, _name: &str) -> Option<String> {
            self.secret.clone()
        }
    }

    #[test]
    fn injectable_probe_reports_running_proxy_and_uncovered_provider() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.yaml"), "proxy:\n  enabled: true\n").unwrap();
        let proxy = dir.path().join("proxy");
        std::fs::create_dir_all(&proxy).unwrap();
        std::fs::write(proxy.join("proxy.yaml"), "proxy: {}\n").unwrap();
        std::fs::write(proxy.join("ca.crt"), "ca").unwrap();
        std::fs::write(proxy.join("iron-proxy.pid"), "4242\n").unwrap();
        let probe = FakeProbe {
            binary: Some(PathBuf::from("/opt/iron-proxy")),
            version: Some("iron-proxy 0.39.0".into()),
            alive: true,
            listening: true,
            secret: Some("aws-secret".into()),
        };
        let payload = status_payload_with(dir.path(), &probe);
        assert_eq!(payload["process_running"], json!(true));
        assert_eq!(payload["listening"], json!(true));
        assert_eq!(payload["pid"], json!(4242));
        assert_eq!(payload["binary_available"], json!(true));
        assert_eq!(payload["binary_version"], json!("iron-proxy 0.39.0"));
        assert_eq!(
            payload["uncovered_providers"],
            json!([
                "AWS_ACCESS_KEY_ID",
                "AWS_SECRET_ACCESS_KEY",
                "GOOGLE_APPLICATION_CREDENTIALS"
            ])
        );
        assert_eq!(payload["next_step"], Value::Null);
        let text = format_status_text_with(dir.path(), &probe);
        assert!(text.contains("Process: pid 4242"), "{text}");
        assert!(text.contains("Listening: yes"), "{text}");
        assert!(!text.contains("aws-secret"), "{text}");
    }

    #[test]
    fn docker_egress_plan_uses_probe_status_and_mappings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.yaml"), "proxy:\n  enabled: true\n").unwrap();
        let proxy = dir.path().join("proxy");
        std::fs::create_dir_all(&proxy).unwrap();
        std::fs::write(
            proxy.join("proxy.yaml"),
            "proxy:\n  tunnel_listen: 127.0.0.1:9090\n",
        )
        .unwrap();
        std::fs::write(proxy.join("ca.crt"), "ca").unwrap();
        std::fs::write(proxy.join("iron-proxy.pid"), "4242\n").unwrap();
        std::fs::write(
            proxy.join("mappings.json"),
            r#"{"tokens":[{"proxy_token":"tok","env_name":"OPENAI_API_KEY","upstream_hosts":["api.openai.com"]}]}"#,
        )
        .unwrap();
        let probe = FakeProbe {
            binary: None,
            version: None,
            alive: true,
            listening: true,
            secret: None,
        };
        let plan = docker_egress_plan_with(dir.path(), &probe).unwrap();
        let DockerEgressPlan::Active(posture) = plan else {
            panic!("expected active plan");
        };
        assert_eq!(posture.env_overrides["OPENAI_API_KEY"], "tok");
        assert!(posture.volume_args[1].contains(":ro"));
        let stopped = FakeProbe {
            binary: None,
            version: None,
            alive: false,
            listening: false,
            secret: None,
        };
        assert!(docker_egress_plan_with(dir.path(), &stopped).is_err());
    }
}

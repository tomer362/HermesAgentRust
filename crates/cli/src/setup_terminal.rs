//! Interactive `hermes setup terminal` backend wizard (upstream `hermes_cli/setup_terminal.py`).
//!
//! Bounded to the backend choices the port can configure: local, Docker/Podman, Modal, SSH,
//! Daytona and Vercel Sandbox. Prompts go through the injectable [`Console`], secrets are saved
//! to the profile `.env` without being echoed, and config edits stay comment-preserving through
//! `document::set_text` + `config_cmd::write_config`. Plugin-registered backends and SDK
//! installation are not part of this port. See `docs/parity/INTERACTIVE_PICKERS_PARITY.md`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_config::terminal::TerminalConfig;
use serde_json::{Value, json};

use crate::prompt::Console;

const DOCS_GUIDE: &str = "https://hermes-agent.nousresearch.com/docs/user-guide/configuration#terminal-backend-configuration";

/// `(key, label)` rows matching upstream `_BUILTIN_TERMINAL_BACKENDS` order.
const BUILTIN_BACKENDS: [(&str, &str); 6] = [
    ("local", "Local - run directly on this machine (default)"),
    (
        "docker",
        "Docker/Podman - isolated container with configurable resources",
    ),
    ("modal", "Modal - serverless cloud sandbox"),
    ("ssh", "SSH - run on a remote machine"),
    (
        "daytona",
        "Daytona - persistent cloud development environment",
    ),
    (
        "vercel_sandbox",
        "Vercel Sandbox - cloud microVM with snapshot filesystem persistence",
    ),
];

struct ConfigDraft {
    root: PathBuf,
    text: String,
}

impl ConfigDraft {
    fn load(root: &Path) -> Result<Self> {
        Ok(Self {
            root: root.to_path_buf(),
            text: crate::profiles::read_config(root)?,
        })
    }

    fn value(&self, path: &str) -> Option<Value> {
        doc::parse_document(&self.text)
            .ok()
            .and_then(|document| doc::get_path(&document, path).ok().flatten().cloned())
    }

    fn string(&self, path: &str) -> Option<String> {
        self.value(path)
            .and_then(|value| value.as_str().map(str::trim).map(str::to_owned))
            .filter(|value| !value.is_empty())
    }

    fn bool_or(&self, path: &str, default: bool) -> bool {
        self.value(path)
            .and_then(|value| value.as_bool())
            .unwrap_or(default)
    }

    fn number_or(&self, path: &str, default: f64) -> f64 {
        self.value(path)
            .and_then(|value| value.as_f64())
            .unwrap_or(default)
    }

    fn set(&mut self, path: &str, value: &Value) -> Result<()> {
        self.text = doc::set_text(&self.text, path, value, false)
            .with_context(|| format!("write {path}"))?;
        Ok(())
    }

    fn set_if_missing_or_empty(&mut self, path: &str, value: &Value) -> Result<()> {
        let missing = match self.value(path) {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => text.trim().is_empty(),
            _ => false,
        };
        if missing {
            self.set(path, value)?;
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
        crate::config_cmd::write_config(&self.root, &self.text)
    }
}

fn profile_env(root: &Path, name: &str) -> Option<String> {
    ProfileEnv::load(root)
        .resolve(name, |name| std::env::var(name).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn default_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default()
}

fn prompt_with_default(console: &mut Console<'_>, label: &str, default: &str) -> String {
    let question = if default.is_empty() {
        format!("{label}: ")
    } else {
        format!("{label} [{default}]: ")
    };
    match console.ask(&question) {
        Some(value) if !value.is_empty() => value,
        _ => default.to_owned(),
    }
}

fn prompt_yes_no(console: &mut Console<'_>, question: &str, default: bool) -> bool {
    let hint = if default { "Y/n" } else { "y/N" };
    console.confirm(&format!("{question} [{hint}]: "), default)
}

fn prompt_secret(console: &mut Console<'_>, label: &str) -> Option<String> {
    console
        .ask_secret(&format!("{label}: "))
        .filter(|value| !value.is_empty())
}

fn existing_secret_keeps(
    root: &Path,
    console: &mut Console<'_>,
    env_var: &str,
    label: &str,
    question: &str,
) -> bool {
    if profile_env(root, env_var).is_none() {
        return false;
    }
    console.line(format!("  {label}: already configured"));
    !prompt_yes_no(console, question, false)
}

fn save_secret(
    root: &Path,
    console: &mut Console<'_>,
    env_var: &str,
    label: &str,
    confirm: &str,
) -> Result<()> {
    if let Some(value) = prompt_secret(console, label) {
        crate::config_cmd::set_env_value(root, env_var, &value)?;
        if !confirm.is_empty() {
            console.line(format!("    {confirm}"));
        }
    }
    Ok(())
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(metadata) = std::fs::metadata(path) else {
            return false;
        };
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    find_on_path_in(std::env::var_os("PATH")?, name)
}

fn find_on_path_in(path: std::ffi::OsString, name: &str) -> Option<PathBuf> {
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            for extension in ["exe", "cmd", "bat"] {
                let candidate = directory.join(format!("{name}.{extension}"));
                if is_executable(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn find_docker_runtime() -> Option<(String, PathBuf)> {
    find_on_path("docker")
        .map(|path| ("Docker".to_owned(), path))
        .or_else(|| find_on_path("podman").map(|path| ("Podman".to_owned(), path)))
}

fn read_nearest_vercel_project() -> Option<Value> {
    let current = std::env::current_dir().ok()?.canonicalize().ok()?;
    read_nearest_vercel_project_from(&current)
}

fn read_nearest_vercel_project_from(start: &Path) -> Option<Value> {
    let start = start.canonicalize().ok()?;
    for directory in start.ancestors() {
        let path = directory.join(".vercel").join("project.json");
        if !path.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(path).ok()?;
        let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
        if value.is_object() {
            return Some(value);
        }
        return None;
    }
    None
}

pub(crate) async fn run(root: &Path, console: &mut Console<'_>) -> Result<()> {
    console.line("Choose where Hermes runs shell commands and code.");
    console.line("This affects tool execution, file access, and isolation.");
    console.line(format!("   Guide: {DOCS_GUIDE}"));
    console.blank();
    let mut draft = ConfigDraft::load(root)?;
    let current_backend = draft
        .string("terminal.backend")
        .unwrap_or_else(|| "local".to_owned());
    let mut rows = BUILTIN_BACKENDS
        .iter()
        .map(|(_, label)| (*label).to_owned())
        .collect::<Vec<_>>();
    rows.push(format!("Keep current ({current_backend})"));
    let Some(index) = console.choose("Select terminal backend:", &rows, BUILTIN_BACKENDS.len())
    else {
        return Ok(());
    };
    if index >= BUILTIN_BACKENDS.len() {
        console.line(format!("  Keeping current backend: {current_backend}"));
        return Ok(());
    }
    let selected = BUILTIN_BACKENDS[index].0;
    draft.set("terminal.backend", &Value::String(selected.to_owned()))?;
    match selected {
        "local" => setup_local(&mut draft, console)?,
        "docker" => setup_docker(root, &mut draft, console)?,
        "modal" => setup_modal(root, &mut draft, console)?,
        "ssh" => setup_ssh(root, &mut draft, console).await?,
        "daytona" => setup_daytona(root, &mut draft, console)?,
        "vercel_sandbox" => setup_vercel(root, &mut draft, console)?,
        other => anyhow::bail!("unknown terminal backend: {other}"),
    }
    draft.save()?;
    crate::config_cmd::set_env_value(root, "TERMINAL_ENV", selected)?;
    match selected {
        "modal" => {
            let mode = draft
                .string("terminal.modal_mode")
                .unwrap_or_else(|| "auto".to_owned());
            crate::config_cmd::set_env_value(root, "TERMINAL_MODAL_MODE", &mode)?;
        }
        "vercel_sandbox" => {
            let image = draft
                .string("terminal.vercel_image")
                .unwrap_or_else(|| TerminalConfig::default().vercel_image);
            crate::config_cmd::set_env_value(root, "TERMINAL_VERCEL_IMAGE", &image)?;
        }
        _ => {}
    }
    console.blank();
    console.line(format!("\u{2713} Terminal backend set to: {selected}"));
    Ok(())
}

fn setup_local(draft: &mut ConfigDraft, console: &mut Console<'_>) -> Result<()> {
    console.line("\u{2713} Terminal backend: Local");
    console.line("  Commands run directly on this machine.");
    let home = home_dir().display().to_string();
    draft.set_if_missing_or_empty("terminal.cwd", &Value::String(home))?;
    Ok(())
}

fn setup_docker(root: &Path, draft: &mut ConfigDraft, console: &mut Console<'_>) -> Result<()> {
    console.line("\u{2713} Terminal backend: Docker / Podman");
    match find_docker_runtime() {
        Some((runtime, path)) => {
            console.line(format!("  {runtime} found: {}", path.display()));
        }
        None => {
            console.line("\u{26a0} Docker or Podman not found in PATH!");
            console.line("  Install Docker: https://docs.docker.com/get-docker/ or Podman: https://podman.io/docs/installation");
        }
    }
    let default_image = TerminalConfig::default().docker_image;
    draft.set_if_missing_or_empty(
        "terminal.docker_image",
        &Value::String(default_image.clone()),
    )?;
    console.line("Docker sandboxes can be protected with the egress credential firewall.");
    console.line("It routes sandbox traffic through iron-proxy so containers receive");
    console.line("proxy tokens instead of real API keys.");
    console
        .line("   Docker only for now; Modal, SSH, Daytona and plugin backends are not wired yet.");
    if prompt_yes_no(
        console,
        "  Enable egress firewall for Docker sandboxes?",
        false,
    ) {
        draft.set("proxy.enabled", &Value::Bool(true))?;
        draft.set_if_missing_or_empty("proxy.enforce_on_docker", &Value::Bool(true))?;
        console.line("\u{2713} Egress firewall enabled in config");
        console.line("  Run `hermes egress setup` then `hermes egress start` to mint tokens and launch the proxy.");
    } else {
        console.line(
            "  Skipping egress firewall. You can enable it later with `hermes egress setup`.",
        );
    }
    let _ = root;
    Ok(())
}

fn setup_modal(root: &Path, draft: &mut ConfigDraft, console: &mut Console<'_>) -> Result<()> {
    console.line("\u{2713} Terminal backend: Modal");
    console.line("  Serverless cloud sandboxes. Each session gets its own container.");
    console.line("  Requires a Modal account: https://modal.com");
    console.line("Modal authentication:");
    console.line("  Get your token at: https://modal.com/settings");
    if !existing_secret_keeps(
        root,
        console,
        "MODAL_TOKEN_ID",
        "Modal token",
        "  Update Modal credentials?",
    ) {
        save_secret(root, console, "MODAL_TOKEN_ID", "    Modal Token ID", "")?;
        save_secret(
            root,
            console,
            "MODAL_TOKEN_SECRET",
            "    Modal Token Secret",
            "",
        )?;
    }
    draft.set("terminal.modal_mode", &Value::String("direct".to_owned()))?;
    Ok(())
}

fn setup_daytona(root: &Path, draft: &mut ConfigDraft, console: &mut Console<'_>) -> Result<()> {
    console.line("\u{2713} Terminal backend: Daytona");
    console.line("  Persistent cloud development environments.");
    console.line("  Each session gets a dedicated sandbox with filesystem persistence.");
    console.line("  Sign up at: https://daytona.io");
    let had_key = profile_env(root, "DAYTONA_API_KEY").is_some();
    if !existing_secret_keeps(
        root,
        console,
        "DAYTONA_API_KEY",
        "Daytona API key",
        "  Update API key?",
    ) {
        save_secret(
            root,
            console,
            "DAYTONA_API_KEY",
            "    Daytona API key",
            if had_key { "Updated" } else { "Configured" },
        )?;
    }
    let default_image = TerminalConfig::default().daytona_image;
    draft.set_if_missing_or_empty("terminal.daytona_image", &Value::String(default_image))?;
    Ok(())
}

fn setup_vercel(root: &Path, draft: &mut ConfigDraft, console: &mut Console<'_>) -> Result<()> {
    console.line("\u{2713} Terminal backend: Vercel Sandbox");
    console.line("  Cloud microVM sandboxes with snapshot-backed filesystem persistence.");
    console.line("Vercel Sandbox settings:");
    console.line("  Filesystem persistence uses Vercel snapshots.");
    console.line(
        "  Snapshots restore files only; live processes do not continue after sandbox recreation.",
    );
    let default_image = TerminalConfig::default().vercel_image;
    let current_image = draft
        .string("terminal.vercel_image")
        .unwrap_or(default_image);
    let image = prompt_with_default(
        console,
        "  Image (Vercel managed image or VCR repository[:tag])",
        &current_image,
    );
    let image = if image.trim().is_empty() {
        current_image
    } else {
        image.trim().to_owned()
    };
    draft.set("terminal.vercel_image", &Value::String(image.clone()))?;
    crate::config_cmd::set_env_value(root, "TERMINAL_VERCEL_IMAGE", &image)?;
    if let Some(runtime) = draft.string("terminal.vercel_runtime") {
        console.line(format!(
            "\u{26a0} terminal.vercel_runtime={runtime:?} is deprecated by Vercel and overrides the image; unset it to use the image above."
        ));
    }
    let persistent = draft.bool_or("terminal.container_persistent", true);
    let persist_answer = prompt_with_default(
        console,
        "  Persist filesystem with snapshots? (yes/no)",
        if persistent { "yes" } else { "no" },
    );
    let persist = matches!(
        persist_answer.trim().to_ascii_lowercase().as_str(),
        "yes" | "true" | "y" | "1"
    );
    draft.set("terminal.container_persistent", &Value::Bool(persist))?;
    let current_cpu = draft.number_or("terminal.container_cpu", 1.0);
    let cpu = prompt_with_default(console, "  CPU cores", &current_cpu.to_string());
    if let Ok(value) = cpu.trim().parse::<f64>()
        && value > 0.0
    {
        draft.set("terminal.container_cpu", &json!(value))?;
    }
    let current_memory = draft.number_or("terminal.container_memory", 5120.0) as u64;
    let memory = prompt_with_default(
        console,
        "  Memory in MB (5120 = 5GB)",
        &current_memory.to_string(),
    );
    if let Ok(value) = memory.trim().parse::<u64>()
        && value > 0
    {
        draft.set("terminal.container_memory", &Value::Number(value.into()))?;
    }
    let disk = draft.number_or("terminal.container_disk", 51200.0) as u64;
    if disk != 0 && disk != 51200 {
        console.line("\u{26a0} Vercel Sandbox does not support custom disk sizing; resetting container_disk to 51200.");
    }
    draft.set("terminal.container_disk", &Value::Number(51200u64.into()))?;
    console.line("Vercel authentication:");
    console.line("  Use a long-lived Vercel access token plus project/team IDs.");
    let linked = read_nearest_vercel_project();
    if linked.is_some() {
        console.line("  Found defaults in nearest .vercel/project.json.");
    }
    let _ = crate::config_cmd::unset_env_value(root, "VERCEL_OIDC_TOKEN")?;
    let linked_field = |key: &str| -> String {
        linked
            .as_ref()
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_default()
    };
    if let Some(token) = prompt_secret(console, "    Vercel access token") {
        crate::config_cmd::set_env_value(root, "VERCEL_TOKEN", &token)?;
    }
    let project_default =
        profile_env(root, "VERCEL_PROJECT_ID").unwrap_or_else(|| linked_field("projectId"));
    let project = prompt_with_default(console, "    Vercel project ID", &project_default);
    if !project.trim().is_empty() {
        crate::config_cmd::set_env_value(root, "VERCEL_PROJECT_ID", project.trim())?;
    }
    let team_default = profile_env(root, "VERCEL_TEAM_ID").unwrap_or_else(|| linked_field("orgId"));
    let team = prompt_with_default(console, "    Vercel team ID", &team_default);
    if !team.trim().is_empty() {
        crate::config_cmd::set_env_value(root, "VERCEL_TEAM_ID", team.trim())?;
    }
    Ok(())
}

async fn setup_ssh(root: &Path, draft: &mut ConfigDraft, console: &mut Console<'_>) -> Result<()> {
    console.line("\u{2713} Terminal backend: SSH");
    console.line("  Run commands on a remote machine via SSH.");
    let default_key = home_dir().join(".ssh").join("id_rsa").display().to_string();
    let host_default = profile_env(root, "TERMINAL_SSH_HOST").unwrap_or_default();
    let user_default = profile_env(root, "TERMINAL_SSH_USER").unwrap_or_else(default_user);
    let port_default = profile_env(root, "TERMINAL_SSH_PORT").unwrap_or_else(|| "22".to_owned());
    let key_default = profile_env(root, "TERMINAL_SSH_KEY").unwrap_or(default_key);
    let host = prompt_with_default(console, "  SSH host (hostname or IP)", &host_default);
    let user = prompt_with_default(console, "  SSH user", &user_default);
    let port = prompt_with_default(console, "  SSH port", &port_default);
    let ssh_key = prompt_with_default(console, "  SSH private key path", &key_default);
    for (name, value) in [
        ("TERMINAL_SSH_HOST", host.as_str()),
        ("TERMINAL_SSH_USER", user.as_str()),
        ("TERMINAL_SSH_KEY", ssh_key.as_str()),
    ] {
        if !value.trim().is_empty() {
            crate::config_cmd::set_env_value(root, name, value.trim())?;
        }
    }
    if port.trim() == "22" || port.trim().is_empty() {
        // Answering the default undoes a previously saved non-default port instead of
        // leaving the stale value shadowing it.
        let _ = crate::config_cmd::unset_env_value(root, "TERMINAL_SSH_PORT")?;
    } else {
        crate::config_cmd::set_env_value(root, "TERMINAL_SSH_PORT", port.trim())?;
    }
    // Reflect the SSH fields in config.yaml too so the terminal parser sees the same target.
    for (path, value) in [
        ("terminal.ssh_host", host.trim()),
        ("terminal.ssh_user", user.trim()),
        ("terminal.ssh_key", ssh_key.trim()),
    ] {
        if !value.is_empty() {
            draft.set(path, &Value::String(value.to_owned()))?;
        }
    }
    if let Ok(number) = port.trim().parse::<u16>()
        && number > 0
    {
        draft.set("terminal.ssh_port", &Value::Number(number.into()))?;
    }
    if !host.trim().is_empty() && prompt_yes_no(console, "  Test SSH connection?", true) {
        console.line("  Testing connection...");
        // Same override the exec SSH backend honours (`HERMES_SSH_BINARY`), so tests and hosts
        // can point the wizard at a fake client without relying on a global PATH.
        let ssh_binary = profile_env(root, "HERMES_SSH_BINARY").unwrap_or_else(|| "ssh".to_owned());
        let mut command = tokio::process::Command::new(&ssh_binary);
        command
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5"])
            .kill_on_drop(true);
        if !ssh_key.trim().is_empty() {
            command.arg("-i").arg(ssh_key.trim());
        }
        if !port.trim().is_empty() && port.trim() != "22" {
            command.arg("-p").arg(port.trim());
        }
        let target = if user.trim().is_empty() {
            host.trim().to_owned()
        } else {
            format!("{}@{}", user.trim(), host.trim())
        };
        command.arg(target).args(["echo", "ok"]);
        command.stdin(Stdio::null());
        match tokio::time::timeout(Duration::from_secs(10), command.output()).await {
            Ok(Ok(output)) if output.status.success() => {
                console.line("\u{2713} SSH connection successful!");
            }
            Ok(Ok(output)) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let detail = hermes_tools::redact::redact_sensitive_text(stderr.trim(), true);
                let detail: String = detail.chars().take(200).collect();
                console.line(format!("\u{26a0} SSH connection failed: {detail}"));
                console.line("  Check your SSH key and host settings.");
            }
            Ok(Err(error)) => {
                console.line(format!("\u{26a0} SSH connection failed: {error}"));
                console.line("  Check your SSH key and host settings.");
            }
            Err(_) => {
                console.line("\u{26a0} SSH connection failed: timed out after 10s");
                console.line("  Check your SSH key and host settings.");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tempfile::TempDir;

    use super::*;

    fn fixture(config: &str, env: &str) -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("config.yaml"), config).unwrap();
        std::fs::write(root.join(".env"), env).unwrap();
        (dir, root)
    }

    async fn run_wizard(root: &Path, input: &str) -> String {
        let mut output = Vec::new();
        {
            let mut console = Console::from_parts(
                Box::new(Cursor::new(input.as_bytes())),
                Box::new(&mut output),
            );
            super::run(root, &mut console).await.unwrap();
        }
        String::from_utf8(output).unwrap()
    }

    fn stored_config(root: &Path) -> Value {
        doc::parse_document(&std::fs::read_to_string(root.join("config.yaml")).unwrap()).unwrap()
    }

    fn stored_env(root: &Path) -> String {
        std::fs::read_to_string(root.join(".env")).unwrap_or_default()
    }

    #[tokio::test]
    async fn keep_current_backend_and_eof_leave_the_profile_untouched() {
        let (_dir, root) = fixture("terminal:\n  backend: docker\n", "KEEP=1\n");
        let output = run_wizard(&root, "\n").await;
        assert!(
            output.contains("Keeping current backend: docker"),
            "{output}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("config.yaml")).unwrap(),
            "terminal:\n  backend: docker\n"
        );
        assert_eq!(stored_env(&root), "KEEP=1\n");

        let output = run_wizard(&root, "").await;
        assert!(output.contains("Select terminal backend:"), "{output}");
        assert_eq!(stored_env(&root), "KEEP=1\n");
    }

    #[tokio::test]
    async fn local_backend_presets_environment_and_missing_cwd() {
        let (_dir, root) = fixture(
            "# keep comment\nterminal:\n  backend: ssh\n  cwd: /workspace\n",
            "",
        );
        let output = run_wizard(&root, "1\n").await;
        assert!(output.contains("Terminal backend: Local"), "{output}");
        assert!(
            output.contains("Terminal backend set to: local"),
            "{output}"
        );
        let text = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(text.contains("# keep comment"), "{text}");
        let config = stored_config(&root);
        assert_eq!(config["terminal"]["backend"], "local");
        assert_eq!(config["terminal"]["cwd"], "/workspace");
        assert!(stored_env(&root).contains("TERMINAL_ENV=local"));

        let (_dir, fresh) = fixture("terminal:\n  backend: ssh\n", "");
        let _ = run_wizard(&fresh, "1\n").await;
        let config = stored_config(&fresh);
        assert_eq!(config["terminal"]["cwd"], home_dir().display().to_string());
    }

    #[tokio::test]
    async fn docker_backend_sets_default_image_and_optional_egress_firewall() {
        let (_dir, root) = fixture("terminal:\n  backend: local\n", "");
        let output = run_wizard(&root, "2\ny\n").await;
        assert!(
            output.contains("Terminal backend set to: docker"),
            "{output}"
        );
        let config = stored_config(&root);
        assert_eq!(config["terminal"]["backend"], "docker");
        assert_eq!(
            config["terminal"]["docker_image"],
            TerminalConfig::default().docker_image
        );
        assert_eq!(config["proxy"]["enabled"], true);
        assert_eq!(config["proxy"]["enforce_on_docker"], true);
        assert!(stored_env(&root).contains("TERMINAL_ENV=docker"));

        let (_dir, declined) = fixture("terminal:\n  backend: local\n", "");
        let output = run_wizard(&declined, "2\nn\n").await;
        assert!(output.contains("Skipping egress firewall"), "{output}");
        let config = stored_config(&declined);
        assert!(config.get("proxy").is_none(), "{config}");
    }

    #[tokio::test]
    async fn modal_backend_prompts_secrets_without_echoing_them() {
        let (_dir, root) = fixture("terminal:\n  backend: local\n", "");
        let output = run_wizard(&root, "3\nmodal-token-id\nmodal-token-secret\n").await;
        assert!(output.contains("Terminal backend: Modal"), "{output}");
        assert!(!output.contains("modal-token-id"), "{output}");
        assert!(!output.contains("modal-token-secret"), "{output}");
        let config = stored_config(&root);
        assert_eq!(config["terminal"]["backend"], "modal");
        assert_eq!(config["terminal"]["modal_mode"], "direct");
        let env = stored_env(&root);
        assert!(env.contains("MODAL_TOKEN_ID=modal-token-id"), "{env}");
        assert!(
            env.contains("MODAL_TOKEN_SECRET=modal-token-secret"),
            "{env}"
        );
        assert!(env.contains("TERMINAL_ENV=modal"), "{env}");
        assert!(env.contains("TERMINAL_MODAL_MODE=direct"), "{env}");
    }

    #[tokio::test]
    async fn daytona_backend_saves_key_and_default_image() {
        let (_dir, root) = fixture("terminal:\n  backend: local\n", "");
        let output = run_wizard(&root, "5\ndaytona-key\n").await;
        assert!(output.contains("Terminal backend: Daytona"), "{output}");
        assert!(output.contains("Configured"), "{output}");
        assert!(!output.contains("daytona-key"), "{output}");
        let config = stored_config(&root);
        assert_eq!(config["terminal"]["backend"], "daytona");
        assert_eq!(
            config["terminal"]["daytona_image"],
            TerminalConfig::default().daytona_image
        );
        let env = stored_env(&root);
        assert!(env.contains("DAYTONA_API_KEY=daytona-key"), "{env}");
        assert!(env.contains("TERMINAL_ENV=daytona"), "{env}");
    }

    #[tokio::test]
    async fn ssh_backend_saves_target_and_clears_stale_default_port() {
        let (_dir, root) = fixture("terminal:\n  backend: local\n", "TERMINAL_SSH_PORT=2200\n");
        let output = run_wizard(&root, "4\nhost.test\nalice\n22\n/tmp/key\nn\n").await;
        assert!(output.contains("Terminal backend: SSH"), "{output}");
        assert!(!output.contains("Testing connection"), "{output}");
        let config = stored_config(&root);
        assert_eq!(config["terminal"]["backend"], "ssh");
        assert_eq!(config["terminal"]["ssh_host"], "host.test");
        assert_eq!(config["terminal"]["ssh_user"], "alice");
        assert_eq!(config["terminal"]["ssh_port"], 22);
        assert_eq!(config["terminal"]["ssh_key"], "/tmp/key");
        let env = stored_env(&root);
        assert!(env.contains("TERMINAL_ENV=ssh"), "{env}");
        assert!(env.contains("TERMINAL_SSH_HOST=host.test"), "{env}");
        assert!(env.contains("TERMINAL_SSH_USER=alice"), "{env}");
        assert!(env.contains("TERMINAL_SSH_KEY=/tmp/key"), "{env}");
        assert!(!env.contains("TERMINAL_SSH_PORT"), "{env}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ssh_connection_test_uses_the_profile_binary_override() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, root) = fixture("terminal:\n  backend: local\n", "");
        let script = dir.path().join("fake-ssh");
        std::fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            root.join(".env"),
            format!("HERMES_SSH_BINARY={}\n", script.display()),
        )
        .unwrap();
        let output = run_wizard(&root, "4\nhost.test\nalice\n\n/tmp/key\ny\n").await;
        assert!(output.contains("SSH connection successful!"), "{output}");
    }

    #[tokio::test]
    async fn vercel_backend_writes_sandbox_settings_and_auth_env() {
        let (_dir, root) = fixture(
            "terminal:\n  backend: local\n  vercel_runtime: node20\n",
            "VERCEL_PROJECT_ID=proj\nVERCEL_TEAM_ID=team\nVERCEL_OIDC_TOKEN=old\n",
        );
        let output = run_wizard(&root, "6\n\n\n\n\nsecret-token\n\n\n").await;
        assert!(
            output.contains("Terminal backend: Vercel Sandbox"),
            "{output}"
        );
        assert!(
            output.contains("terminal.vercel_runtime") && output.contains("deprecated"),
            "{output}"
        );
        assert!(!output.contains("secret-token"), "{output}");
        let config = stored_config(&root);
        assert_eq!(config["terminal"]["backend"], "vercel_sandbox");
        assert_eq!(
            config["terminal"]["vercel_image"],
            TerminalConfig::default().vercel_image
        );
        assert_eq!(config["terminal"]["container_persistent"], true);
        assert_eq!(config["terminal"]["container_disk"], 51200);
        let env = stored_env(&root);
        assert!(env.contains("VERCEL_TOKEN=secret-token"), "{env}");
        assert!(env.contains("VERCEL_PROJECT_ID=proj"), "{env}");
        assert!(env.contains("VERCEL_TEAM_ID=team"), "{env}");
        assert!(!env.contains("VERCEL_OIDC_TOKEN"), "{env}");
        assert!(env.contains("TERMINAL_ENV=vercel_sandbox"), "{env}");
    }

    #[test]
    fn nearest_vercel_project_reads_bom_json_and_ignores_invalid_entries() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("repo");
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(root.join(".vercel")).unwrap();
        std::fs::write(
            root.join(".vercel/project.json"),
            "\u{feff}{\"projectId\":\" prj_1 \",\"orgId\":\"team_1\",\"extra\":1}",
        )
        .unwrap();
        let linked = read_nearest_vercel_project_from(&nested).unwrap();
        assert_eq!(linked["projectId"], " prj_1 ");
        assert_eq!(linked["orgId"], "team_1");

        std::fs::write(root.join(".vercel/project.json"), "[]").unwrap();
        assert!(read_nearest_vercel_project_from(&nested).is_none());
    }
}

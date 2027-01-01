//! `hermes egress ...` — manage the iron-proxy egress credential-injection firewall
//! (`hermes_cli/proxy_cli.py`). Bounded port of install/setup-free lifecycle commands: install,
//! start, stop, restart, reload, status, config and disable.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use clap::Subcommand;
use hermes_config::document;
use hermes_config::proxy_lifecycle::{
    InstallEnv, IronProxyVersionCache, ProxyDownloader, StartRequest, SystemDaemonSpawner,
    SystemGpgVerifier, SystemLifecycleRuntime, SystemProcessProbe, TarCommandExtractor,
    daemon_env_for_profile, install_iron_proxy_with, reload_proxy_with_probe, start_proxy_with,
    stop_proxy_with,
};
use hermes_config::proxy_sources::{
    CommandRunner, LoopbackHttpClient, ProcessSecrets, SystemCommandRunner,
};
use hermes_config::secret_sources::bitwarden::BitwardenSource;
use hermes_config::secret_sources::{FetchContext, SecretSource as _, profile_environment};
use serde_json::Value;

#[derive(Subcommand)]
pub(crate) enum EgressAction {
    /// Install the pinned iron-proxy binary.
    Install {
        /// Verify and repair the managed copy.
        #[arg(long)]
        force: bool,
    },
    /// Start the managed iron-proxy.
    Start,
    /// Stop the managed iron-proxy.
    Stop,
    /// Restart the managed iron-proxy (stop if running, then start).
    Restart,
    /// Hot-reload the running daemon's ruleset via POST /v1/reload.
    Reload,
    /// Show proxy state and mappings.
    Status {
        /// Print the proxy tokens (default: redacted prefix only).
        #[arg(long)]
        show_tokens: bool,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print the generated proxy.yaml path.
    Config,
    /// Turn off the proxy integration in the profile config.
    Disable,
}

struct CliDownloader;

impl ProxyDownloader for CliDownloader {
    fn download(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        crate::plugin_download::fetch_bytes(url, "iron-proxy", max_bytes)
            .map_err(|error| format!("{error:#}"))
    }
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn runner() -> Arc<dyn CommandRunner> {
    Arc::new(SystemCommandRunner)
}

fn install_production(
    root: &Path,
    force: bool,
    runner: Arc<dyn CommandRunner>,
    version_cache: &IronProxyVersionCache,
) -> Result<hermes_config::proxy_lifecycle::InstalledIronProxy, String> {
    let extractor = TarCommandExtractor {
        runner: Arc::clone(&runner),
    };
    let gpg = SystemGpgVerifier::from_path(Arc::clone(&runner));
    let env = InstallEnv {
        profile_root: root,
        target: None,
        force,
        downloader: &CliDownloader,
        extractor: &extractor,
        gpg: &gpg,
        runner,
        version_cache,
    };
    install_iron_proxy_with(&env)
}

fn run_install(root: &Path, force: bool) -> Result<i32> {
    let version_cache = IronProxyVersionCache::new();
    match install_production(root, force, runner(), &version_cache) {
        Ok(installed) => {
            for warning in &installed.warnings {
                eprintln!("warning: {warning}");
            }
            let version = if installed.version.trim().is_empty() {
                "(version unknown)".to_owned()
            } else {
                installed.version.clone()
            };
            println!(
                "\u{2713} installed {}  {version}",
                installed.binary_path.display()
            );
            Ok(0)
        }
        Err(error) => {
            eprintln!("\u{2717} install failed: {error}");
            eprintln!("  Manual install: https://github.com/ironsh/iron-proxy/releases");
            Ok(1)
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ProxySection {
    enabled: bool,
    credential_source: String,
    auto_install: bool,
    allow_env_fallback: bool,
    bitwarden: Option<Value>,
}

fn parse_proxy_section(source: &str) -> ProxySection {
    let document = document::parse_document(source).unwrap_or(Value::Null);
    let proxy = document.get("proxy").cloned().unwrap_or(Value::Null);
    let bitwarden = document
        .get("secrets")
        .and_then(|secrets| secrets.get("bitwarden"))
        .cloned();
    ProxySection {
        enabled: proxy
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        credential_source: proxy
            .get("credential_source")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("env")
            .trim()
            .to_owned(),
        auto_install: proxy
            .get("auto_install")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        allow_env_fallback: proxy
            .get("allow_env_fallback")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        bitwarden,
    }
}

fn bitwarden_refusal(profile: &ProxySection, root: &Path) -> Result<Option<String>> {
    if profile.credential_source != "bitwarden" {
        return Ok(None);
    }
    let enabled = profile
        .bitwarden
        .as_ref()
        .and_then(|block| block.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        if profile.allow_env_fallback {
            eprintln!(
                "warning: credential_source=bitwarden but secrets.bitwarden is disabled or missing — falling back to host-env secrets (allow_env_fallback=true).  Rotated Bitwarden keys will NOT propagate."
            );
            return Ok(None);
        }
        return Ok(Some(
            "proxy.credential_source is 'bitwarden' but secrets.bitwarden is disabled or missing.\n  Re-enable it (`secrets.bitwarden.enabled: true`), switch back to env credentials with `hermes egress setup --no-bitwarden`, or set `proxy.allow_env_fallback: true` to opt into the host-env fallback."
                .to_owned(),
        ));
    }
    let block = profile.bitwarden.as_ref().expect("enabled implies block");
    let token_env = block
        .get("access_token_env")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("BWS_ACCESS_TOKEN");
    let env = profile_environment(root);
    if env
        .get(token_env)
        .is_none_or(|value| value.trim().is_empty())
    {
        return Ok(Some(format!(
            "credential_source=bitwarden but {token_env} is not set in the environment.\n  Either export the access token, or run `hermes egress setup --no-bitwarden` to switch back to env-based credentials."
        )));
    }
    if block
        .get("project_id")
        .and_then(Value::as_str)
        .is_none_or(|value| value.trim().is_empty())
    {
        return Ok(Some(
            "credential_source=bitwarden but secrets.bitwarden.project_id is empty.\n  Run `hermes secrets bitwarden setup` to configure the project, or switch back via `hermes egress setup --no-bitwarden`."
                .to_owned(),
        ));
    }
    Ok(None)
}

fn build_start_env(
    root: &Path,
    profile: &ProxySection,
) -> Result<std::collections::BTreeMap<String, String>> {
    let secrets = ProcessSecrets::from_process();
    let refresh_bitwarden = profile.credential_source == "bitwarden"
        && profile
            .bitwarden
            .as_ref()
            .and_then(|block| block.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if !refresh_bitwarden {
        return daemon_env_for_profile(root, &secrets, None, None)
            .map_err(|error| anyhow::anyhow!(error));
    }
    let block = profile.bitwarden.clone().unwrap_or(Value::Null);
    let allow_fallback = profile.allow_env_fallback;
    let mut refresher =
        |_needed: &BTreeSet<String>| -> Result<std::collections::BTreeMap<String, String>, String> {
            let source = BitwardenSource::default();
            let context =
                FetchContext::new(root.to_path_buf(), profile_environment(root), now_secs());
            let result = source.fetch(&block, &context);
            for warning in &result.warnings {
                eprintln!("warning: {warning}");
            }
            if let Some(error) = result.error {
                if allow_fallback {
                    eprintln!(
                        "warning: Bitwarden refresh failed ({error}) — falling back to host env (allow_env_fallback=true)."
                    );
                    Ok(std::collections::BTreeMap::new())
                } else {
                    Err(error)
                }
            } else {
                Ok(result.secrets)
            }
        };
    daemon_env_for_profile(root, &secrets, None, Some((&mut refresher, allow_fallback)))
        .map_err(|error| anyhow::anyhow!(error))
}

fn run_start(root: &Path) -> Result<i32> {
    let source = hermes_config::profile_config::read_config(root).unwrap_or_default();
    let profile = parse_proxy_section(&source);
    if !profile.enabled {
        println!("proxy.enabled is false — run `hermes egress setup` first.");
        return Ok(1);
    }
    if let Some(refusal) = bitwarden_refusal(&profile, root)? {
        eprintln!("\u{2717} Refusing to start: {refusal}");
        return Ok(1);
    }
    let subprocess_env = match build_start_env(root, &profile) {
        Ok(env) => env,
        Err(error) => {
            eprintln!("\u{2717} Refusing to start: {error}");
            return Ok(1);
        }
    };
    let version_cache = IronProxyVersionCache::new();
    let install_runner = runner();
    let installer = || -> Result<PathBuf, String> {
        install_production(root, false, Arc::clone(&install_runner), &version_cache)
            .map(|installed| installed.binary_path)
    };
    let installer_fn: Option<&dyn Fn() -> Result<PathBuf, String>> =
        profile.auto_install.then_some(&installer);
    let request = StartRequest {
        profile_root: root,
        binary: None,
        config_path: None,
        subprocess_env,
        installer: installer_fn,
        nonce: None,
    };
    let probe = SystemProcessProbe::new(runner());
    let runtime = SystemLifecycleRuntime;
    let spawner = SystemDaemonSpawner;
    let run_runner = runner();
    match start_proxy_with(
        &request,
        &runtime,
        &probe,
        &spawner,
        &version_cache,
        &*run_runner,
    ) {
        Ok(status) => {
            if status.pid.is_none() {
                eprintln!("\u{2717} iron-proxy did not come up cleanly");
                return Ok(1);
            }
            let listening = if status.listening {
                "listening"
            } else {
                "not yet listening"
            };
            println!(
                "\u{2713} iron-proxy running  pid={}  port={}  {listening}",
                status.pid.unwrap_or_default(),
                status.tunnel_port
            );
            Ok(0)
        }
        Err(error) => {
            eprintln!("\u{2717} failed to start iron-proxy: {error}");
            Ok(1)
        }
    }
}

fn run_stop(root: &Path) -> Result<i32> {
    let probe = SystemProcessProbe::new(runner());
    let runtime = SystemLifecycleRuntime;
    if stop_proxy_with(root, &runtime, &probe) {
        println!("\u{2713} iron-proxy stopped");
    } else {
        println!("iron-proxy was not running");
    }
    Ok(0)
}

fn run_reload(root: &Path) -> Result<i32> {
    let probe = SystemProcessProbe::new(runner());
    match reload_proxy_with_probe(root, &probe, &LoopbackHttpClient) {
        Ok(()) => {
            println!(
                "\u{2713} iron-proxy ruleset reloaded in-place (no restart, connections preserved)"
            );
            println!(
                "Note: new upstream secrets (rotated keys, new providers) still need `hermes egress restart` — the daemon reads real credentials from its environment at spawn time."
            );
            Ok(0)
        }
        Err(error) => {
            eprintln!("\u{2717} reload failed: {error}");
            Ok(1)
        }
    }
}

fn disable_config(root: &Path) -> Result<bool> {
    let source = hermes_config::profile_config::read_config(root).unwrap_or_default();
    let profile = parse_proxy_section(&source);
    if !profile.enabled {
        return Ok(false);
    }
    let updated = document::set_text(&source, "proxy.enabled", &Value::Bool(false), false)?;
    crate::config_cmd::write_config(root, &updated)?;
    Ok(true)
}

fn run_disable(root: &Path) -> Result<i32> {
    if !disable_config(root)? {
        println!("proxy.enabled was already false.");
        return Ok(0);
    }
    println!("\u{2713} proxy.enabled set to false");
    let lines = hermes_config::egress::status_lines(root);
    if lines.join("\n").contains("Process: pid ") {
        println!(
            "  iron-proxy is still running — stop it with `hermes egress stop` if you want it down too."
        );
    }
    Ok(0)
}

fn run_status(root: &Path, show_tokens: bool, json: bool) -> Result<i32> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&hermes_config::egress::status_payload(root))?
        );
        return Ok(0);
    }
    let mut text = hermes_config::egress::format_status_text(root);
    if show_tokens {
        let mappings = hermes_config::proxy_sources::load_mappings(
            &hermes_config::proxy_sources::state_dir(root),
        );
        if !mappings.is_empty() {
            text.push_str("\n\nProxy tokens (redaction disabled):");
            for mapping in &mappings {
                text.push_str(&format!(
                    "\n  - {}: {}",
                    mapping.real_env_name, mapping.proxy_token
                ));
            }
            text.push_str(
                "\nWarning: proxy tokens just printed in full — they may persist in your shell history.",
            );
        }
    }
    println!("{text}");
    Ok(0)
}

fn run_config(root: &Path) -> Result<i32> {
    let path = hermes_config::proxy_sources::state_dir(root).join("proxy.yaml");
    if !path.exists() {
        println!("(no config generated — run `hermes egress setup`)");
        return Ok(1);
    }
    println!("{}", path.display());
    Ok(0)
}

pub(crate) fn run(root: &Path, action: EgressAction) -> Result<i32> {
    match action {
        EgressAction::Install { force } => run_install(root, force),
        EgressAction::Start => run_start(root),
        EgressAction::Stop => run_stop(root),
        EgressAction::Restart => {
            run_stop(root)?;
            run_start(root)
        }
        EgressAction::Reload => run_reload(root),
        EgressAction::Status { show_tokens, json } => run_status(root, show_tokens, json),
        EgressAction::Config => run_config(root),
        EgressAction::Disable => run_disable(root),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disable_config_flips_enabled_false_and_preserves_other_proxy_keys() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "proxy:\n  enabled: true\n  tunnel_port: 9191\n  credential_source: env\nmodel:\n  default: x\n",
        )
        .unwrap();
        assert!(disable_config(dir.path()).unwrap());
        let source = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
        let parsed = document::parse_document(&source).unwrap();
        assert_eq!(parsed["proxy"]["enabled"], Value::Bool(false));
        assert_eq!(parsed["proxy"]["tunnel_port"], serde_json::json!(9191));
        assert_eq!(parsed["model"]["default"], serde_json::json!("x"));
        assert!(!disable_config(dir.path()).unwrap());
    }

    #[test]
    fn proxy_section_parses_defaults_and_bitwarden_guards() {
        let profile = parse_proxy_section("proxy: {}\n");
        assert!(!profile.enabled);
        assert_eq!(profile.credential_source, "env");
        assert!(profile.auto_install);
        assert!(!profile.allow_env_fallback);
        let dir = tempfile::tempdir().unwrap();
        let strict = parse_proxy_section(
            "proxy:\n  enabled: true\n  credential_source: bitwarden\nsecrets:\n  bitwarden:\n    enabled: false\n",
        );
        let refusal = bitwarden_refusal(&strict, dir.path()).unwrap().unwrap();
        assert!(
            refusal.contains("secrets.bitwarden is disabled"),
            "{refusal}"
        );
        let relaxed = parse_proxy_section(
            "proxy:\n  enabled: true\n  credential_source: bitwarden\n  allow_env_fallback: true\n",
        );
        assert!(bitwarden_refusal(&relaxed, dir.path()).unwrap().is_none());
        let missing_token = parse_proxy_section(
            "proxy:\n  enabled: true\n  credential_source: bitwarden\nsecrets:\n  bitwarden:\n    enabled: true\n    project_id: p1\n    access_token_env: HERMES_TEST_MISSING_BWS_TOKEN\n",
        );
        let refusal = bitwarden_refusal(&missing_token, dir.path())
            .unwrap()
            .unwrap();
        assert!(
            refusal.contains("HERMES_TEST_MISSING_BWS_TOKEN"),
            "{refusal}"
        );
    }
}

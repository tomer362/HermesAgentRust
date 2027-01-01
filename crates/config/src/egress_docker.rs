//! Pure Docker egress-proxy plumbing (`terminal_backends/docker_egress.py`): posture args for
//! routing a sandbox through iron-proxy, reuse fingerprint, collision guards over the three
//! bypass surfaces (`docker_forward_env`, `docker_env`, `docker_extra_args`) and the
//! `NODE_OPTIONS` append-merge.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::json;

use crate::proxy_sources::TokenMapping;

pub const EGRESS_LABEL_KEY: &str = "hermes-egress";
pub const EGRESS_OFF: &str = "off";
pub const CONTAINER_CA_PATH: &str = "/etc/ssl/certs/hermes-egress-ca.crt";
pub const NODE_OPTIONS_SENTINEL: &str = "_HERMES_EGRESS_NODE_OPTIONS_APPEND";
pub const NODE_OPTIONS_CA_MODES: [&str; 2] = ["--use-openssl-ca", "--use-bundled-ca"];

/// Env names whose override would weaken or bypass enforced egress.
pub const PROXY_CONTROL_ENV: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "NO_PROXY",
    "no_proxy",
    "REQUESTS_CA_BUNDLE",
    "SSL_CERT_FILE",
    "CURL_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockerEgressConfig {
    pub enabled: bool,
    pub enforce: bool,
}

impl Default for DockerEgressConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            enforce: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DockerEgressStatus {
    pub configured: bool,
    pub pid: Option<u32>,
    pub listening: bool,
    pub tunnel_port: u16,
    pub ca_cert_path: Option<PathBuf>,
}

/// Volume/env/host args that route a sandbox through iron-proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockerEgressPosture {
    pub volume_args: Vec<String>,
    pub env_overrides: BTreeMap<String, String>,
    pub host_args: Vec<String>,
    pub enforce: bool,
    /// Canonical provider env names from `mappings.json` (real keys a docker_env override would
    /// substitute inside the sandbox).
    pub provider_keys: BTreeSet<String>,
}

impl DockerEgressPosture {
    pub fn is_active(&self) -> bool {
        !(self.volume_args.is_empty() && self.env_overrides.is_empty() && self.host_args.is_empty())
    }

    /// Stable Docker-label value for the egress posture of a container (24 hex chars), matching
    /// upstream `_egress_reuse_fingerprint`.
    pub fn fingerprint(&self) -> String {
        if !self.is_active() {
            return EGRESS_OFF.to_owned();
        }
        let payload = json!({
            "volume_args": self.volume_args,
            "env_overrides": self.env_overrides,
            "host_args": self.host_args,
        });
        // Serialize through a sorted top-level map to mirror `json.dumps(sort_keys=True)`.
        let sorted: BTreeMap<String, serde_json::Value> = payload
            .as_object()
            .map(|object| {
                object
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let bytes = serde_json::to_vec(&sorted).unwrap_or_default();
        crate::proxy_lifecycle::sha256_hex(&bytes)
            .chars()
            .take(24)
            .collect()
    }

    /// Every env name that would weaken/bypass enforced egress if overridden.
    pub fn critical_names(&self) -> BTreeSet<String> {
        let mut names: BTreeSet<String> = PROXY_CONTROL_ENV
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        names.insert("NODE_OPTIONS".to_owned());
        names.extend(self.env_overrides.keys().cloned());
        names
    }
}

/// Outcome of building the Docker egress posture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DockerEgressPlan {
    Off,
    Degraded { warning: String },
    Active(DockerEgressPosture),
}

fn degraded(message: &str, enforce: bool) -> Result<DockerEgressPlan, String> {
    if enforce {
        Err(message.to_owned())
    } else {
        Ok(DockerEgressPlan::Degraded {
            warning: format!("{message} — continuing without proxy (enforce_on_docker=false)."),
        })
    }
}

/// Build the Docker posture from proxy config/status/mappings, refusing or degrading on a
/// half-configured state exactly like upstream `_egress_proxy_args_for_docker`.
pub fn build_docker_egress(
    config: &DockerEgressConfig,
    status: &DockerEgressStatus,
    mappings: &[TokenMapping],
) -> Result<DockerEgressPlan, String> {
    if !config.enabled {
        return Ok(DockerEgressPlan::Off);
    }
    let enforce = config.enforce;
    if !status.configured {
        return degraded(
            "proxy.enabled is true but iron-proxy is not configured. Run `hermes egress setup` to mint tokens and write proxy.yaml.",
            enforce,
        );
    }
    if !(status.pid.is_some() && status.listening) {
        return degraded(
            &format!(
                "iron-proxy is enabled but not running on port {}. Start it with `hermes egress start`.",
                status.tunnel_port
            ),
            enforce,
        );
    }
    let Some(ca_cert) = status.ca_cert_path.as_ref() else {
        return degraded(
            "iron-proxy CA cert vanished from (missing). Re-run `hermes egress setup` to regenerate it.",
            enforce,
        );
    };
    if !ca_cert.exists() {
        return degraded(
            &format!(
                "iron-proxy CA cert vanished from {}. Re-run `hermes egress setup` to regenerate it.",
                ca_cert.display()
            ),
            enforce,
        );
    }
    if mappings.is_empty() {
        return degraded(
            "iron-proxy is configured but mappings.json is empty or corrupt.  Re-run `hermes egress setup` to mint provider tokens before starting a sandbox.",
            enforce,
        );
    }
    let proxy_url = format!("http://host.docker.internal:{}", status.tunnel_port);
    let plain_http_url = format!(
        "http://host.docker.internal:{}",
        status.tunnel_port.saturating_add(1)
    );
    let mut env_overrides: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in [
        ("HTTPS_PROXY", proxy_url.as_str()),
        ("https_proxy", proxy_url.as_str()),
        ("HTTP_PROXY", plain_http_url.as_str()),
        ("http_proxy", plain_http_url.as_str()),
        ("NO_PROXY", "127.0.0.1,localhost,::1"),
        ("no_proxy", "127.0.0.1,localhost,::1"),
        ("REQUESTS_CA_BUNDLE", CONTAINER_CA_PATH),
        ("SSL_CERT_FILE", CONTAINER_CA_PATH),
        ("CURL_CA_BUNDLE", CONTAINER_CA_PATH),
        ("NODE_EXTRA_CA_CERTS", CONTAINER_CA_PATH),
        ("HERMES_EGRESS_PROXY", "1"),
        (NODE_OPTIONS_SENTINEL, "--use-openssl-ca"),
    ] {
        env_overrides.insert(name.to_owned(), value.to_owned());
    }
    let mut provider_keys = BTreeSet::new();
    for mapping in mappings {
        provider_keys.insert(mapping.real_env_name.clone());
        env_overrides.insert(mapping.real_env_name.clone(), mapping.proxy_token.clone());
        env_overrides.insert(
            format!("HERMES_PROXY_TOKEN_{}", mapping.real_env_name),
            mapping.proxy_token.clone(),
        );
        for alias in &mapping.alias_env_names {
            env_overrides.insert(alias.clone(), mapping.proxy_token.clone());
        }
    }
    let volume_args = vec![
        "-v".to_owned(),
        format!("{}:{CONTAINER_CA_PATH}:ro", ca_cert.display()),
    ];
    let host_args = vec![
        "--add-host".to_owned(),
        "host.docker.internal:host-gateway".to_owned(),
    ];
    Ok(DockerEgressPlan::Active(DockerEgressPosture {
        volume_args,
        env_overrides,
        host_args,
        enforce,
        provider_keys,
    }))
}

/// One parsed Docker env flag (`--env`, `--env-file`, or pflag shorthand chain ending in `e`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvFlag {
    pub env_file: bool,
    pub inline: Option<String>,
}

/// Parse a Docker run env flag under pflag shorthand rules (`-iteNAME=v` = `-i -t -e NAME=v`).
pub fn parse_env_flag(arg: &str) -> Option<EnvFlag> {
    if arg.starts_with("--") {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag, (!value.is_empty()).then(|| value.to_owned())),
            None => (arg, None),
        };
        if flag == "--env" {
            return Some(EnvFlag {
                env_file: false,
                inline,
            });
        }
        if flag == "--env-file" {
            return Some(EnvFlag {
                env_file: true,
                inline,
            });
        }
        return None;
    }
    if !arg.starts_with('-') {
        return None;
    }
    let chars: Vec<char> = arg[1..].chars().collect();
    for (pos, ch) in chars.iter().enumerate() {
        if "ditPq".contains(*ch) {
            continue;
        }
        if *ch == 'e' {
            let rest: String = chars[pos + 1..].iter().collect();
            let rest = rest.strip_prefix('=').unwrap_or(&rest).to_owned();
            return Some(EnvFlag {
                env_file: false,
                inline: (!rest.is_empty()).then_some(rest),
            });
        }
        return None;
    }
    None
}

fn python_list(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| format!("'{item}'")).collect();
    format!("[{}]", quoted.join(", "))
}

/// Return `docker_extra_args` entries that can override egress controls.
pub fn extra_args_egress_collisions(
    extra_args: &[String],
    critical_names: &BTreeSet<String>,
) -> Vec<String> {
    let critical_folded: BTreeSet<String> = critical_names
        .iter()
        .map(|name| name.to_uppercase())
        .collect();
    let mut collisions = Vec::new();
    let mut index = 0usize;
    while index < extra_args.len() {
        let arg = &extra_args[index];
        if arg == "--" {
            break;
        }
        if let Some(parsed) = parse_env_flag(arg) {
            if parsed.env_file {
                collisions.push("--env-file".to_owned());
            } else {
                let value = parsed
                    .inline
                    .clone()
                    .unwrap_or_else(|| extra_args.get(index + 1).cloned().unwrap_or_default());
                let name = value
                    .split_once('=')
                    .map_or(value.as_str(), |(name, _)| name);
                if critical_folded.contains(&name.to_uppercase()) {
                    collisions.push(name.to_owned());
                }
            }
            index += if parsed.inline.is_some() { 1 } else { 2 };
            continue;
        }
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        if flag == "--network" || flag == "--net" {
            collisions.push(arg.clone());
        }
        index += 1;
    }
    collisions.sort();
    collisions.dedup();
    collisions
}

fn collision_guard(
    message: &str,
    enforce: bool,
    remedy: &str,
    consequence: &str,
) -> Result<Option<String>, String> {
    let message = format!(
        "{message}; enforce_on_docker is {}.",
        if enforce { "enabled" } else { "disabled" }
    );
    if enforce {
        Err(format!("{message}  {remedy}"))
    } else {
        Ok(Some(format!("{message}  {consequence}")))
    }
}

pub fn check_forward_env_collisions(
    forward_env: &[String],
    critical: &BTreeSet<String>,
    enforce: bool,
) -> Result<Option<String>, String> {
    let critical_folded: BTreeSet<String> =
        critical.iter().map(|name| name.to_uppercase()).collect();
    let mut collisions: Vec<String> = forward_env
        .iter()
        .filter(|name| critical_folded.contains(&name.to_uppercase()))
        .cloned()
        .collect();
    collisions.sort();
    if collisions.is_empty() {
        return Ok(None);
    }
    collision_guard(
        &format!(
            "docker_forward_env would inject real egress-protected variables {}",
            python_list(&collisions)
        ),
        enforce,
        "Remove these names from docker_forward_env or disable enforce_on_docker to opt out of egress isolation.",
        "Explicit docker_forward_env values will override egress tokens.",
    )
}

pub fn check_docker_env_collisions(
    user_env: &BTreeMap<String, String>,
    egress_env: &BTreeMap<String, String>,
    provider_keys: &BTreeSet<String>,
    enforce: bool,
) -> Result<Option<String>, String> {
    let mut names: BTreeSet<String> = PROXY_CONTROL_ENV
        .iter()
        .map(|name| (*name).to_owned())
        .chain(provider_keys.iter().cloned())
        .collect();
    names.extend(user_env.keys().cloned());
    let collides = |key: &str| -> bool {
        let Some(value) = user_env.get(key) else {
            return false;
        };
        if provider_keys.contains(key) {
            egress_env.get(key).is_none_or(|egress| egress != value)
        } else {
            egress_env.get(key).is_some_and(|egress| egress != value)
        }
    };
    let collisions: Vec<String> = names.into_iter().filter(|name| collides(name)).collect();
    if collisions.is_empty() {
        return Ok(None);
    }
    collision_guard(
        &format!(
            "docker_env in config.yaml overrides egress-proxy variables {}",
            python_list(&collisions)
        ),
        enforce,
        "Remove these keys from docker_env or disable enforce_on_docker to opt out of egress isolation.",
        "Falling back to docker_env values; sandbox traffic will NOT route through the proxy.",
    )
}

pub fn check_extra_args_collisions(
    extra_args: &[String],
    critical: &BTreeSet<String>,
    enforce: bool,
) -> Result<Option<String>, String> {
    let collisions = extra_args_egress_collisions(extra_args, critical);
    if collisions.is_empty() {
        return Ok(None);
    }
    collision_guard(
        &format!(
            "docker_extra_args would override egress-proxy controls {}",
            python_list(&collisions)
        ),
        enforce,
        "Remove these args or disable enforce_on_docker to opt out of egress isolation.",
        "Extra Docker args may bypass egress isolation.",
    )
}

/// Merge `docker_env` with egress overrides (egress wins under enforcement, `docker_env` otherwise)
/// and resolve the `NODE_OPTIONS` sentinel: append the CA-mode flag to the operator's
/// `NODE_OPTIONS` after stripping conflicting CA-mode flags. Returns `(merged, warnings)`.
pub fn merge_egress_env(
    user_env: &BTreeMap<String, String>,
    egress_env: &BTreeMap<String, String>,
    enforce: bool,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut merged = if enforce && !egress_env.is_empty() {
        let mut merged = user_env.clone();
        merged.extend(egress_env.clone());
        merged
    } else {
        let mut merged = egress_env.clone();
        merged.extend(user_env.clone());
        merged
    };
    let mut warnings = Vec::new();
    if let Some(raw_append) = merged.remove(NODE_OPTIONS_SENTINEL) {
        let append_token = raw_append.trim().to_owned();
        if !append_token.is_empty() {
            let mut tokens: Vec<String> = merged
                .get("NODE_OPTIONS")
                .map(|value| {
                    value
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if NODE_OPTIONS_CA_MODES.contains(&append_token.as_str()) {
                let dropped: Vec<String> = tokens
                    .iter()
                    .filter(|token| {
                        NODE_OPTIONS_CA_MODES.contains(&token.as_str())
                            && token.as_str() != append_token
                    })
                    .cloned()
                    .collect();
                if !dropped.is_empty() {
                    warnings.push(format!(
                        "Overriding conflicting NODE_OPTIONS CA-mode flag(s) {} with egress-required {append_token} to keep Node routed through the egress CA store.",
                        python_list(&dropped)
                    ));
                }
                tokens.retain(|token| {
                    !NODE_OPTIONS_CA_MODES.contains(&token.as_str()) || token == &append_token
                });
            }
            if !tokens.contains(&append_token) {
                tokens.push(append_token);
            }
            let joined = tokens.join(" ").trim().to_owned();
            if joined.is_empty() {
                merged.remove("NODE_OPTIONS");
            } else {
                merged.insert("NODE_OPTIONS".to_owned(), joined);
            }
        }
    }
    (merged, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(name: &str, token: &str, hosts: &[&str], aliases: &[&str]) -> TokenMapping {
        TokenMapping {
            proxy_token: token.to_owned(),
            real_env_name: name.to_owned(),
            upstream_hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
            match_headers: vec!["Authorization".to_owned()],
            alias_env_names: aliases.iter().map(|alias| (*alias).to_owned()).collect(),
        }
    }

    fn active_status(dir: &tempfile::TempDir) -> DockerEgressStatus {
        let ca = dir.path().join("ca.crt");
        std::fs::write(&ca, "cert").unwrap();
        DockerEgressStatus {
            configured: true,
            pid: Some(42),
            listening: true,
            tunnel_port: 9090,
            ca_cert_path: Some(ca),
        }
    }

    #[test]
    fn build_active_posture_mounts_ca_and_injects_tokens_aliases_and_proxy_env() {
        let dir = tempfile::tempdir().unwrap();
        let mappings = vec![mapping(
            "GEMINI_API_KEY",
            "tok-1",
            &["generativelanguage.googleapis.com"],
            &["GOOGLE_API_KEY"],
        )];
        let plan = build_docker_egress(
            &DockerEgressConfig {
                enabled: true,
                enforce: true,
            },
            &active_status(&dir),
            &mappings,
        )
        .unwrap();
        let DockerEgressPlan::Active(posture) = plan else {
            panic!("expected active");
        };
        assert_eq!(posture.volume_args[0], "-v");
        assert!(posture.volume_args[1].ends_with(":/etc/ssl/certs/hermes-egress-ca.crt:ro"));
        assert_eq!(
            posture.host_args,
            ["--add-host", "host.docker.internal:host-gateway"]
        );
        assert_eq!(
            posture.env_overrides["HTTPS_PROXY"],
            "http://host.docker.internal:9090"
        );
        assert_eq!(
            posture.env_overrides["HTTP_PROXY"],
            "http://host.docker.internal:9091"
        );
        assert_eq!(posture.env_overrides["NO_PROXY"], "127.0.0.1,localhost,::1");
        assert_eq!(posture.env_overrides["GEMINI_API_KEY"], "tok-1");
        assert_eq!(posture.env_overrides["GOOGLE_API_KEY"], "tok-1");
        assert_eq!(
            posture.env_overrides["HERMES_PROXY_TOKEN_GEMINI_API_KEY"],
            "tok-1"
        );
        assert_eq!(
            posture.env_overrides[NODE_OPTIONS_SENTINEL],
            "--use-openssl-ca"
        );
        assert!(!posture.env_overrides.contains_key("NODE_OPTIONS"));
        assert!(posture.provider_keys.contains("GEMINI_API_KEY"));
        assert_eq!(posture.fingerprint().len(), 24);
        assert_ne!(posture.fingerprint(), EGRESS_OFF);
    }

    #[test]
    fn disabled_off_and_half_configured_states_refuse_or_degrade() {
        let dir = tempfile::tempdir().unwrap();
        let mappings = vec![mapping("OPENAI_API_KEY", "tok", &["api.openai.com"], &[])];
        let off = build_docker_egress(
            &DockerEgressConfig {
                enabled: false,
                enforce: true,
            },
            &DockerEgressStatus::default(),
            &mappings,
        )
        .unwrap();
        assert_eq!(off, DockerEgressPlan::Off);
        let enforce = DockerEgressConfig {
            enabled: true,
            enforce: true,
        };
        let err =
            build_docker_egress(&enforce, &DockerEgressStatus::default(), &mappings).unwrap_err();
        assert!(err.contains("not configured"), "{err}");
        let mut status = active_status(&dir);
        status.listening = false;
        let err = build_docker_egress(&enforce, &status, &mappings).unwrap_err();
        assert!(err.contains("not running on port 9090"), "{err}");
        let mut status = active_status(&dir);
        status.ca_cert_path = Some(dir.path().join("missing.crt"));
        let err = build_docker_egress(&enforce, &status, &mappings).unwrap_err();
        assert!(err.contains("CA cert vanished"), "{err}");
        let status = active_status(&dir);
        let err = build_docker_egress(&enforce, &status, &[]).unwrap_err();
        assert!(err.contains("mappings.json is empty"), "{err}");

        let relaxed = DockerEgressConfig {
            enabled: true,
            enforce: false,
        };
        let degraded =
            build_docker_egress(&relaxed, &DockerEgressStatus::default(), &mappings).unwrap();
        assert!(matches!(degraded, DockerEgressPlan::Degraded { .. }));
    }

    #[test]
    fn collision_guards_cover_forward_env_docker_env_and_pflag_extra_args() {
        let critical: BTreeSet<String> = ["OPENAI_API_KEY", "HTTPS_PROXY", "NODE_OPTIONS"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let warn = check_forward_env_collisions(
            &["openai_api_key".to_owned(), "OTHER".to_owned()],
            &critical,
            false,
        )
        .unwrap()
        .unwrap();
        assert!(warn.contains("openai_api_key"), "{warn}");
        assert!(warn.contains("enforce_on_docker is disabled"), "{warn}");
        let err = check_forward_env_collisions(&["OPENAI_API_KEY".to_owned()], &critical, true)
            .unwrap_err();
        assert!(err.contains("enforce_on_docker is enabled"), "{err}");
        assert!(err.contains("Remove these names"), "{err}");
        assert!(
            check_forward_env_collisions(&["OTHER".to_owned()], &critical, true)
                .unwrap()
                .is_none()
        );

        let user = BTreeMap::from([
            ("HTTPS_PROXY".to_owned(), "http://wrong".to_owned()),
            ("OPENAI_API_KEY".to_owned(), "sk-real".to_owned()),
        ]);
        let egress = BTreeMap::from([("HTTPS_PROXY".to_owned(), "http://right".to_owned())]);
        let provider_keys: BTreeSet<String> = ["OPENAI_API_KEY".to_owned()].into_iter().collect();
        let err = check_docker_env_collisions(&user, &egress, &provider_keys, true).unwrap_err();
        assert!(err.contains("'HTTPS_PROXY'"), "{err}");
        assert!(err.contains("'OPENAI_API_KEY'"), "{err}");
        let user_ok = BTreeMap::from([("HTTPS_PROXY".to_owned(), "http://right".to_owned())]);
        assert!(
            check_docker_env_collisions(&user_ok, &egress, &provider_keys, true)
                .unwrap()
                .is_none()
        );

        assert_eq!(
            parse_env_flag("-iteOPENAI_API_KEY=sk"),
            Some(EnvFlag {
                env_file: false,
                inline: Some("OPENAI_API_KEY=sk".into())
            })
        );
        assert_eq!(
            parse_env_flag("--env"),
            Some(EnvFlag {
                env_file: false,
                inline: None
            })
        );
        assert_eq!(
            parse_env_flag("--env-file=secrets.env"),
            Some(EnvFlag {
                env_file: true,
                inline: Some("secrets.env".into())
            })
        );
        assert!(parse_env_flag("--env=").unwrap().inline.is_none());
        assert!(parse_env_flag("--network").is_none());
        assert!(parse_env_flag("-d").is_none());
        let collisions = extra_args_egress_collisions(
            &[
                "-iteHTTPS_PROXY=http://host".to_owned(),
                "-e".to_owned(),
                "openai_api_key=sk".to_owned(),
                "--env-file=secrets.env".to_owned(),
                "--network=host".to_owned(),
                "--".to_owned(),
                "--network=bridge".to_owned(),
            ],
            &critical,
        );
        assert_eq!(
            collisions,
            [
                "--env-file",
                "--network=host",
                "HTTPS_PROXY",
                "openai_api_key"
            ]
        );
        let err = check_extra_args_collisions(&["--net=host".to_owned()], &critical, false)
            .unwrap()
            .unwrap();
        assert!(err.contains("--net=host"), "{err}");
    }

    #[test]
    fn merge_env_prefers_egress_under_enforcement_and_resolves_node_options_sentinel() {
        let user = BTreeMap::from([
            (
                "NODE_OPTIONS".to_owned(),
                "--max-old-space-size=4096 --use-bundled-ca".to_owned(),
            ),
            ("HTTPS_PROXY".to_owned(), "http://user".to_owned()),
            ("KEEP".to_owned(), "1".to_owned()),
        ]);
        let egress = BTreeMap::from([
            ("HTTPS_PROXY".to_owned(), "http://egress".to_owned()),
            (
                NODE_OPTIONS_SENTINEL.to_owned(),
                "--use-openssl-ca".to_owned(),
            ),
        ]);
        let (enforced, warnings) = merge_egress_env(&user, &egress, true);
        assert_eq!(enforced["HTTPS_PROXY"], "http://egress");
        assert_eq!(enforced["KEEP"], "1");
        assert_eq!(
            enforced["NODE_OPTIONS"],
            "--max-old-space-size=4096 --use-openssl-ca"
        );
        assert!(!enforced.contains_key(NODE_OPTIONS_SENTINEL));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("--use-bundled-ca"), "{warnings:?}");

        let (relaxed, _) = merge_egress_env(&user, &egress, false);
        assert_eq!(relaxed["HTTPS_PROXY"], "http://user");
        assert_eq!(
            relaxed["NODE_OPTIONS"],
            "--max-old-space-size=4096 --use-openssl-ca"
        );
    }
}

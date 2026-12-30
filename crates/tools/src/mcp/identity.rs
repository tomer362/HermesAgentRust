//! Connection identity digests for cross-profile shared MCP connections.
//!
//! Mirrors upstream `tools/mcp/registration.py` `_connection_identity` /
//! `_adopter_identity_digest`: only a hash of the resolved connection inputs is retained, so
//! credentials never leak while two profiles can compare whether a live connection was opened
//! with the same route, headers, env, auth type and TLS policy. OAuth connections are never
//! shared (tokens live in the owner profile's token store) and stdio children are pinned to
//! their owner profile's home, so only non-OAuth HTTP connections are adoptable.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::config::ServerConfig;

fn normalized_auth(config: &ServerConfig) -> String {
    config
        .auth
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn canonical_headers(config: &ServerConfig) -> BTreeMap<String, String> {
    config
        .headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect()
}

fn canonical_tool_filter(config: &ServerConfig) -> (Vec<String>, Vec<String>) {
    let mut include = config.tool_filter.include.clone().unwrap_or_default();
    let mut exclude = config.tool_filter.exclude.clone();
    include.sort();
    exclude.sort();
    (include, exclude)
}

fn digest_hex(value: &Value) -> String {
    let raw = serde_json::to_vec(value).unwrap_or_default();
    let digest = Sha256::digest(&raw);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Digest of everything a live connection is opened with, resolved for the owning profile:
/// route (`command`/`args`/`url`/`transport`), tool filter, stdio env/cwd, HTTP headers
/// (including a resolved `identity_header`), auth type, client certificates, TLS/proxy policy
/// and protocol mode. Consuming-profile policy (`trust`, sampling/elicitation guards, utility
/// flags, timeouts, lifecycle) is deliberately excluded: adopters apply their own policy.
///
/// Returns `None` for an entry with neither URL nor command (cannot be connected).
pub fn connection_identity(name: &str, config: &ServerConfig) -> Option<String> {
    if config.url.is_none() && config.command.is_none() {
        return None;
    }
    let (tools_include, tools_exclude) = canonical_tool_filter(config);
    let payload = json!({
        "name": name,
        "command": config.command,
        "args": config.args,
        "env": config.env,
        "cwd": config.cwd.as_ref().map(|path| path.to_string_lossy().into_owned()),
        "url": config.url,
        "headers": canonical_headers(config),
        "transport": config.transport,
        "tools_include": tools_include,
        "tools_exclude": tools_exclude,
        "auth": normalized_auth(config),
        "client_cert": config.client_cert,
        "client_key": config.client_key,
        "client_cert_passphrase": config.client_cert_passphrase,
        "ssl_verify": config.ssl_verify,
        "strict_redirect_headers": config.strict_redirect_headers,
        "proxy": config.proxy,
        "protocol": config.protocol,
    });
    Some(digest_hex(&payload))
}

/// Digest under which `profile` may *adopt* another profile's live connection for `name`.
///
/// Upstream refuses adoption for OAuth (`tokens live in the owner's token store`) and for stdio
/// (the child inherits its owner's `HERMES_HOME`/env); only non-OAuth HTTP connections with
/// identical resolved connection identity are shareable. `None` fails closed.
pub fn adoption_identity(name: &str, config: &ServerConfig) -> Option<String> {
    if config.url.is_none() || config.is_stdio() || config.is_oauth() {
        return None;
    }
    connection_identity(name, config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn http() -> ServerConfig {
        let mut config = ServerConfig::for_url("https://mcp.example.test/mcp");
        config
            .headers
            .insert("Authorization".to_owned(), "Bearer secret-value".to_owned());
        config.hermes_home = Some(std::path::PathBuf::from("/tmp/profile-a"));
        config
    }

    #[test]
    fn identity_is_stable_across_profile_homes_and_never_contains_secrets() {
        let first = http();
        let mut second = http();
        second.hermes_home = Some(std::path::PathBuf::from("/tmp/profile-b"));
        let first_id = connection_identity("shared", &first).unwrap();
        let second_id = connection_identity("shared", &second).unwrap();
        assert_eq!(first_id, second_id);
        assert_eq!(first_id.len(), 64);
        assert!(!first_id.contains("secret-value"));

        let mut renamed_header_case = http();
        renamed_header_case.headers.clear();
        renamed_header_case
            .headers
            .insert("authorization".to_owned(), "Bearer secret-value".to_owned());
        assert_eq!(
            first_id,
            connection_identity("shared", &renamed_header_case).unwrap()
        );
    }

    #[test]
    fn identity_separates_credentials_routes_certs_and_transport_policy() {
        let base = http();
        let base_id = connection_identity("shared", &base).unwrap();
        let mut other_header = http();
        other_header
            .headers
            .insert("Authorization".to_owned(), "Bearer other".to_owned());
        assert_ne!(
            base_id,
            connection_identity("shared", &other_header).unwrap()
        );

        let mut other_url = http();
        other_url.url = Some("https://mcp.example.test/other".to_owned());
        assert_ne!(base_id, connection_identity("shared", &other_url).unwrap());

        let mut other_cert = http();
        other_cert.client_cert = Some("/certs/a.pem".to_owned());
        assert_ne!(base_id, connection_identity("shared", &other_cert).unwrap());

        let mut other_tls = http();
        other_tls.ssl_verify = false;
        assert_ne!(base_id, connection_identity("shared", &other_tls).unwrap());

        let mut other_protocol = http();
        other_protocol.protocol = "stateless".to_owned();
        assert_ne!(
            base_id,
            connection_identity("shared", &other_protocol).unwrap()
        );

        // Consuming-profile policy does not change the identity.
        let mut untrusted = base.clone();
        untrusted.trust = super::super::config::TrustTier::Untrusted;
        untrusted.tool_timeout = Duration::from_secs(99);
        untrusted.resources_enabled = false;
        assert_eq!(base_id, connection_identity("shared", &untrusted).unwrap());
    }

    #[test]
    fn adoption_refuses_oauth_stdio_and_unconnectable_entries() {
        let http = http();
        assert!(adoption_identity("shared", &http).is_some());

        let mut oauth = http.clone();
        oauth.auth = Some("oauth".to_owned());
        assert_eq!(adoption_identity("shared", &oauth), None);

        let mut oauth_upper = http.clone();
        oauth_upper.auth = Some(" OAuth ".to_owned());
        assert_eq!(adoption_identity("shared", &oauth_upper), None);

        let stdio = ServerConfig::for_command("npx");
        assert_eq!(adoption_identity("shared", &stdio), None);
        assert!(connection_identity("shared", &stdio).is_some());

        let mut empty = ServerConfig::for_command("");
        empty.command = None;
        assert_eq!(connection_identity("shared", &empty), None);
        assert_eq!(adoption_identity("shared", &empty), None);
    }
}

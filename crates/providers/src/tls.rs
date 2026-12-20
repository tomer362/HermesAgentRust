//! Per-provider TLS settings for custom endpoints (`ssl_ca_cert`, `ssl_verify`).

use hermes_config::providers::SslVerify;

/// The TLS trust configuration of one model endpoint.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TlsConfig {
    /// Path to a PEM CA bundle replacing the built-in trust store (`ssl_ca_cert`).
    pub ca_bundle: Option<String>,
    /// Disable certificate verification (`ssl_verify: false`); local development only.
    pub insecure: bool,
}

impl TlsConfig {
    pub fn from_provider(ca_bundle: Option<&str>, verify: Option<&SslVerify>) -> Self {
        Self {
            ca_bundle: ca_bundle
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_owned),
            insecure: verify.is_some_and(SslVerify::is_insecure),
        }
    }
}

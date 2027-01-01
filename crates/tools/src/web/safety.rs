//! URL safety: refuse targets on private or internal networks (SSRF), as
//! `utils/url_safety.py` does. Cloud metadata addresses are blocked even when
//! `HERMES_ALLOW_PRIVATE_URLS` lifts the private-address block.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use hermes_config::web::Cidr;
use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

const BLOCKED_HOSTNAMES: &[&str] = &["metadata.google.internal", "metadata.goog"];
const METADATA_V4: &[Ipv4Addr] = &[
    Ipv4Addr::new(169, 254, 169, 254),
    Ipv4Addr::new(169, 254, 170, 2),
    Ipv4Addr::new(169, 254, 169, 253),
    Ipv4Addr::new(100, 100, 100, 200),
];
const PROXY_VARIABLES: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// ASCII-safe form of a model-supplied URL: repairs whitespace after the scheme separator and
/// encodes non-ASCII text. A URL whose authority holds a backslash is returned untouched so
/// the safety check still sees it.
pub fn normalize_url(url: &str) -> String {
    let trimmed = url.trim();
    let repaired = match trimmed.split_once("://") {
        Some((scheme, rest))
            if !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
                && scheme.starts_with(|c: char| c.is_ascii_alphabetic()) =>
        {
            format!("{scheme}://{}", rest.trim_start())
        }
        _ => trimmed.to_owned(),
    };
    if repaired.is_ascii() || authority(&repaired).contains('\\') {
        return repaired;
    }
    Url::parse(&repaired).map_or(repaired, |parsed| parsed.to_string())
}

/// Decode `%XX` escapes (invalid ones stay), as `urllib.parse.unquote` does.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(value) = bytes
                .get(index + 1..index + 3)
                .and_then(|pair| std::str::from_utf8(pair).ok())
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        {
            out.push(value);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn after_scheme(url: &str) -> &str {
    url.split_once(':').map_or("", |(_, rest)| rest)
}

/// The `//authority` part up to the first path, query or fragment delimiter.
fn authority(url: &str) -> &str {
    let rest = after_scheme(url);
    let Some(rest) = rest.strip_prefix("//") else {
        return "";
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    &rest[..end]
}

/// Why another client could read a different host or port than we do, else `None`.
fn ambiguity(url: &str) -> Option<&'static str> {
    if url.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
        return Some("control character in URL");
    }
    if !after_scheme(url).starts_with("//") {
        return Some("authority not introduced by //");
    }
    let netloc = authority(url);
    if netloc.contains('\\') {
        return Some("backslash in authority");
    }
    let host = match netloc.rsplit_once('@') {
        Some(_) => return Some("userinfo in authority"),
        None => netloc,
    };
    if host.contains('%') {
        return Some("percent-encoding in host");
    }
    if host.chars().any(char::is_whitespace) {
        return Some("whitespace in host");
    }
    let port = if let Some(bracketed) = host.strip_prefix('[') {
        bracketed
            .split_once(']')
            .and_then(|(_, rest)| rest.strip_prefix(':'))
    } else {
        host.rsplit_once(':').map(|(_, port)| port)
    };
    if port.is_some_and(|port| !port.is_empty() && port.parse::<u16>().is_err()) {
        return Some("invalid port");
    }
    None
}

fn embedded_v4(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            let segments = v6.segments();
            // RFC 2765 IPv4-translated: ::ffff:0:a.b.c.d
            if segments[..4] == [0; 4] && segments[4] == 0xffff && segments[5] == 0 {
                let [a, b] = segments[6].to_be_bytes();
                let [c, d] = segments[7].to_be_bytes();
                return IpAddr::V4(Ipv4Addr::new(a, b, c, d));
            }
            ip
        }
        IpAddr::V4(_) => ip,
    }
}

fn is_metadata(ip: IpAddr) -> bool {
    match embedded_v4(ip) {
        IpAddr::V4(v4) => {
            METADATA_V4.contains(&v4) || (v4.octets()[0] == 169 && v4.octets()[1] == 254)
        }
        IpAddr::V6(v6) => v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254),
    }
}

fn v4_blocked(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 198 && (b == 18 || b == 19))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
}

fn v6_blocked(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    let first = segments[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (first & 0xfe00) == 0xfc00 // unique local
        || (first & 0xffc0) == 0xfe80 // link-local
        || (first & 0xffc0) == 0xfec0 // deprecated site-local
        || (first == 0x0100 && segments[1..4] == [0; 3]) // discard-only
        || (first == 0x2001 && (segments[1] == 0x0002 && segments[2] == 0 || segments[1] == 0x0db8))
        || (first == 0x2001 && segments[1] & 0xfff0 == 0x0020) // ORCHIDv2
        || (first == 0x2001 && segments[1] < 0x0200) // IETF protocol assignments
        || (first == 0x0064 && segments[1] == 0xff9b && segments[2] == 1) // local-use NAT64
}

fn ip_blocked(ip: IpAddr) -> bool {
    match embedded_v4(ip) {
        IpAddr::V4(v4) => v4_blocked(v4),
        IpAddr::V6(v6) => v6_blocked(v6),
    }
}

fn proxy_configured() -> bool {
    PROXY_VARIABLES
        .iter()
        .any(|name| hermes_config::credentials::get(name).is_some_and(|value| !value.is_empty()))
}

/// Injectable hostname lookup used by the pinned DNS resolver and URL pre-checks.
pub type DnsLookup = Arc<dyn Fn(&str) -> Result<Vec<IpAddr>, String> + Send + Sync>;

/// True when the URL target is not a private or internal address. Resolves the hostname and
/// checks every answer; fails closed on DNS errors, unexpected input and ambiguous authorities.
pub async fn is_safe_url(url: &str, allow_private: bool, fake_ip_ranges: &[Cidr]) -> bool {
    is_safe_url_with_lookup(url, allow_private, fake_ip_ranges, None).await
}

/// [`is_safe_url`] with an injectable DNS lookup (tests and connect-time pinning coverage).
pub async fn is_safe_url_with_lookup(
    url: &str,
    allow_private: bool,
    fake_ip_ranges: &[Cidr],
    lookup: Option<&DnsLookup>,
) -> bool {
    let url = url.trim_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let scheme = url
        .split_once(':')
        .map_or("", |(scheme, _)| scheme)
        .to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return false;
    }
    if ambiguity(url).is_some() {
        return false;
    }
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let addresses: Vec<IpAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![ip]
    } else {
        let name = host.trim_end_matches('.').to_ascii_lowercase();
        if name.is_empty() || BLOCKED_HOSTNAMES.contains(&name.as_str()) {
            return false;
        }
        match lookup {
            Some(lookup) => match lookup(&name) {
                Ok(ips) => ips,
                Err(_) => return proxy_configured(),
            },
            None => match tokio::net::lookup_host((name.as_str(), port)).await {
                Ok(found) => found.map(|socket| socket.ip()).collect(),
                // A configured proxy resolves names itself; metadata names are refused above.
                Err(_) => return proxy_configured(),
            },
        }
    };
    // Exact HTTPS hostnames allowed to resolve to private space (upstream's trusted list).
    let trusted = scheme == "https"
        && host.parse::<IpAddr>().is_err()
        && TRUSTED_PRIVATE_HOSTS
            .contains(&host.trim_end_matches('.').to_ascii_lowercase().as_str());
    let allow_private = allow_private || trusted;
    addresses.into_iter().all(|ip| {
        !is_metadata(ip) && (allow_private || !ip_blocked(ip) || declared_fake(ip, fake_ip_ranges))
    })
}

/// True when the answer falls in a block declared in `security.fake_ip_ranges`.
fn declared_fake(ip: IpAddr, ranges: &[Cidr]) -> bool {
    let ip = embedded_v4(ip);
    ranges.iter().any(|net| net.contains(ip))
}

const MAX_SSRF_CONNECT_IPS: usize = 8;

#[derive(Debug)]
struct PinnedDnsError(String);

impl fmt::Display for PinnedDnsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for PinnedDnsError {}

fn dns_error(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(PinnedDnsError(message.into()))
}

type Lookup = DnsLookup;

/// Upstream `_resolved_http_connect_ips`: validate every resolved answer at TCP-connect time and
/// return the dialable addresses (deduped, capped), rejecting metadata and private/internal
/// answers unless explicitly allowed or excused by `security.fake_ip_ranges`.
pub(crate) fn vetted_ips(
    host: &str,
    resolved: &[IpAddr],
    allow_private: bool,
    fake_ip_ranges: &[Cidr],
) -> Result<Vec<IpAddr>, String> {
    let host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err("Blocked request with empty hostname".to_owned());
    }
    if BLOCKED_HOSTNAMES.contains(&host.as_str()) {
        return Err(format!("Blocked request to internal hostname: {host}"));
    }
    let allow_private = allow_private || TRUSTED_PRIVATE_HOSTS.contains(&host.as_str());
    if resolved.is_empty() {
        return Err(format!(
            "Blocked request - DNS returned no results for: {host}"
        ));
    }
    let mut safe: Vec<IpAddr> = Vec::new();
    for ip in resolved {
        if is_metadata(*ip) {
            return Err(format!(
                "Blocked request to cloud metadata address during connect: {host} -> {ip}"
            ));
        }
        if !allow_private && ip_blocked(*ip) && !declared_fake(*ip, fake_ip_ranges) {
            return Err(format!(
                "Blocked request to a private/internal address during connect: {host} -> {ip}"
            ));
        }
        if !safe.contains(ip) && safe.len() < MAX_SSRF_CONNECT_IPS {
            safe.push(*ip);
        }
    }
    if safe.is_empty() {
        return Err(format!(
            "Blocked request - DNS returned no usable IPs for: {host}"
        ));
    }
    Ok(safe)
}

async fn resolve_ips(host: &str) -> Result<Vec<IpAddr>, String> {
    let candidate = host.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = candidate.parse::<IpAddr>() {
        return Ok(vec![ip]);
    }
    let found = tokio::net::lookup_host((candidate, 0))
        .await
        .map_err(|error| format!("Blocked request - DNS resolution failed for: {host}: {error}"))?;
    Ok(found.map(|address| address.ip()).collect())
}

#[derive(Clone)]
struct PinnedResolver {
    allow_private: bool,
    fake_ip_ranges: Vec<Cidr>,
    lookup: Option<Lookup>,
}

impl PinnedResolver {
    fn new(allow_private: bool, fake_ip_ranges: Vec<Cidr>) -> Self {
        Self {
            allow_private,
            fake_ip_ranges,
            lookup: None,
        }
    }

    fn with_lookup(allow_private: bool, fake_ip_ranges: Vec<Cidr>, lookup: Lookup) -> Self {
        Self {
            allow_private,
            fake_ip_ranges,
            lookup: Some(lookup),
        }
    }
}

impl Resolve for PinnedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let resolver = self.clone();
        Box::pin(async move {
            let ips = match &resolver.lookup {
                Some(lookup) => lookup(&host).map_err(dns_error)?,
                None => resolve_ips(&host).await.map_err(dns_error)?,
            };
            let vetted = vetted_ips(
                &host,
                &ips,
                resolver.allow_private,
                &resolver.fake_ip_ranges,
            )
            .map_err(dns_error)?;
            let addresses: Addrs = Box::new(vetted.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            Ok(addresses)
        })
    }
}

/// A `reqwest::ClientBuilder` whose DNS answers are validated and pinned at connect time
/// (DNS-rebinding safe; Host/SNI stay the original hostname). Mirrors upstream
/// `create_ssrf_safe_[async_]client`.
pub fn pinned_client_builder(
    allow_private: bool,
    fake_ip_ranges: &[Cidr],
) -> reqwest::ClientBuilder {
    reqwest::Client::builder().dns_resolver(Arc::new(PinnedResolver::new(
        allow_private,
        fake_ip_ranges.to_vec(),
    )))
}

/// A pinned client builder with an injectable DNS lookup (tests and local rebinding coverage).
pub fn pinned_client_builder_with_lookup(
    allow_private: bool,
    fake_ip_ranges: &[Cidr],
    lookup: DnsLookup,
) -> reqwest::ClientBuilder {
    reqwest::Client::builder().dns_resolver(Arc::new(PinnedResolver::with_lookup(
        allow_private,
        fake_ip_ranges.to_vec(),
        lookup,
    )))
}

/// Blocking counterpart of [`pinned_client_builder`] for synchronous fetch seams (validates and
/// pins every DNS answer at TCP-connect time while preserving `Host`/SNI).
pub fn pinned_blocking_client_builder(
    allow_private: bool,
    fake_ip_ranges: &[Cidr],
) -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder().dns_resolver(Arc::new(PinnedResolver::new(
        allow_private,
        fake_ip_ranges.to_vec(),
    )))
}

/// Blocking pinned client builder with an injectable DNS lookup (tests/embedders).
pub fn pinned_blocking_client_builder_with_lookup(
    allow_private: bool,
    fake_ip_ranges: &[Cidr],
    lookup: DnsLookup,
) -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder().dns_resolver(Arc::new(PinnedResolver::with_lookup(
        allow_private,
        fake_ip_ranges.to_vec(),
        lookup,
    )))
}

const TRUSTED_PRIVATE_HOSTS: &[&str] = &["multimedia.nt.qq.com.cn"];

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn private_and_metadata_literals_are_blocked() {
        for url in [
            "http://127.0.0.1/",
            "http://localhost:8080/x",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://172.16.0.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://100.64.0.1/",
            "http://0.0.0.0/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[fe80::1]/",
            "http://[fd12::1]/",
            "http://2130706433/",
            "http://0x7f.0.0.1/",
            "http://metadata.google.internal/",
            "ftp://example.com/",
            "file:///etc/passwd",
            "http://user:pw@example.com/",
            "http://127.0.0.1:80\\@example.com/",
            "http:example.com",
        ] {
            assert!(!is_safe_url(url, false, &[]).await, "{url}");
        }
    }

    #[tokio::test]
    async fn public_literals_are_allowed_and_the_toggle_keeps_the_metadata_floor() {
        assert!(is_safe_url("https://93.184.216.34/page", false, &[]).await);
        assert!(is_safe_url("http://[2606:2800:220:1::1]/", false, &[]).await);
        assert!(is_safe_url("http://127.0.0.1:9/", true, &[]).await);
        assert!(!is_safe_url("http://169.254.169.254/", true, &[]).await);
    }

    #[tokio::test]
    async fn defaults_keep_every_internal_class_blocked() {
        for url in [
            "http://127.0.0.1:9/",
            "http://[::1]:9/",
            "http://localhost:9/",
            "http://10.1.2.3/",
            "http://169.254.1.1/",
            "http://169.254.169.254/",
            "http://[fd00:ec2::254]/",
            "http://198.18.0.5/",
            "http://100.100.100.200/",
        ] {
            assert!(!is_safe_url(url, false, &[]).await, "{url}");
        }
    }

    #[tokio::test]
    async fn declared_fake_ranges_excuse_only_what_they_name() {
        let ranges = vec![Cidr::parse("198.18.0.0/15").unwrap()];
        assert!(is_safe_url("http://198.18.0.5/", false, &ranges).await);
        assert!(is_safe_url("http://[::ffff:198.19.1.1]/", false, &ranges).await);
        // Only the declared block is excused; the same sentinel space stays blocked undeclared.
        assert!(!is_safe_url("http://198.18.0.5/", false, &[]).await);
        assert!(!is_safe_url("http://100.64.0.5/", false, &ranges).await);
        assert!(!is_safe_url("http://127.0.0.1/", false, &ranges).await);
        assert!(!is_safe_url("http://10.0.0.1/", false, &ranges).await);
        assert!(!is_safe_url("http://169.254.169.254/", false, &ranges).await);
    }

    #[test]
    fn normalization_repairs_scheme_whitespace_and_keeps_authority_tricks_visible() {
        assert_eq!(
            normalize_url(" https:// example.com/a "),
            "https://example.com/a"
        );
        assert_eq!(
            normalize_url("https://example.com/Köln"),
            "https://example.com/K%C3%B6ln"
        );
        assert_eq!(percent_decode("a%2Fb%zz"), "a/b%zz");
    }

    #[tokio::test]
    async fn pinned_resolver_validates_every_answer_and_honors_fake_ranges() {
        use std::str::FromStr;
        let public = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
        assert_eq!(
            vetted_ips("example.test", &[public], false, &[]).unwrap(),
            vec![public]
        );
        assert_eq!(
            vetted_ips("example.test", &[public, public], false, &[]).unwrap(),
            vec![public],
            "duplicate answers are deduped"
        );
        let private = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1));
        let error = vetted_ips("example.test", &[public, private], false, &[]).unwrap_err();
        assert!(error.contains("private/internal"), "{error}");
        assert_eq!(
            vetted_ips("example.test", &[private], true, &[]).unwrap(),
            vec![private],
            "allow_private lifts ordinary private addresses"
        );
        let metadata = IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254));
        let error = vetted_ips("example.test", &[metadata], true, &[]).unwrap_err();
        assert!(error.contains("metadata"), "{error}");
        let error = vetted_ips("metadata.google.internal", &[public], true, &[]).unwrap_err();
        assert!(error.contains("internal hostname"), "{error}");
        let fake = vec![Cidr::parse("198.18.0.0/15").unwrap()];
        let sentinel = IpAddr::V4(Ipv4Addr::new(198, 18, 0, 5));
        assert_eq!(
            vetted_ips("example.test", &[sentinel], false, &fake).unwrap(),
            vec![sentinel]
        );
        assert!(vetted_ips("example.test", &[sentinel], false, &[]).is_err());
        // Resolver trait path rejects a fake-DNS answer before any socket is opened.
        let lookup: Lookup = Arc::new(|_| Ok(vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))]));
        let resolver = PinnedResolver::with_lookup(false, Vec::new(), lookup);
        let failed = resolver
            .resolve(Name::from_str("rebind.test").unwrap())
            .await
            .err()
            .expect("private pinned answer must be rejected");
        assert!(failed.to_string().contains("private/internal"), "{failed}");
    }

    #[tokio::test]
    async fn pinned_client_dials_the_vetted_ip_and_keeps_the_host_name() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 2048];
            let read = stream.read(&mut buffer).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
            let _ = seen_tx.send(request);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
        });
        let answer = vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))];
        let lookup: Lookup = Arc::new(move |_| Ok(answer.clone()));
        let allowed = pinned_client_builder_with_lookup(true, &[], Arc::clone(&lookup))
            .build()
            .unwrap();
        let response = allowed
            .get(format!("http://pinned.test:{}/check", address.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let request = seen_rx.await.unwrap();
        assert!(
            request.to_ascii_lowercase().contains("host: pinned.test"),
            "{request}"
        );

        let blocked = pinned_client_builder_with_lookup(false, &[], lookup)
            .build()
            .unwrap();
        let failed = blocked
            .get(format!("http://pinned.test:{}/check", address.port()))
            .send()
            .await
            .expect_err("private pinned answer must fail at connect time");
        assert!(
            format!("{failed:?}").contains("private/internal"),
            "{failed:?}"
        );
    }
}

//! Browser URL/SSRF/credential/website policy shared by `browser_cdp`, `browser_exec`,
//! `browser_dialog` and `browser_vault`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::LazyLock;

use regex::Regex;
use reqwest::Url;
use serde_json::Value;

use crate::web::policy::Policy as WebsitePolicy;
use crate::web::safety;

static URL_LITERAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)https?://[^\s'"`)\]<>]+"#).expect("url literal regex"));
static SCHEME_RELATIVE_LITERAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:https?://|//)[^\s'"`)\]<>]+"#).expect("scheme relative regex")
});
static SECRET_IN_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(sk-[A-Za-z0-9_-]{16,}|ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{20,}|-----BEGIN [A-Z ]*PRIVATE KEY-----)")
        .expect("secret url regex")
});
static METADATA_HOSTS: &[&str] = &["metadata.google.internal", "metadata.goog"];

fn clean_host(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    Some(
        parsed
            .host_str()?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
            .to_ascii_lowercase(),
    )
}

fn is_metadata_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            (o[0] == 169 && o[1] == 254) || v4 == Ipv4Addr::new(100, 100, 100, 200)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_metadata_ip(IpAddr::V4(mapped));
            }
            v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254)
        }
    }
}

/// Unconditional cloud-metadata floor (never lifted by `allow_private_urls`).
pub fn literal_targets_metadata(literal: &str) -> bool {
    let value = literal.trim();
    let value = if value.starts_with("//") || value.starts_with("\\\\") {
        format!(
            "http://{}",
            value.trim_start_matches(['/', '\\']).replace('\\', "/")
        )
    } else {
        value.to_owned()
    };
    let Some(host) = clean_host(&value) else {
        return false;
    };
    if METADATA_HOSTS.contains(&host.as_str()) {
        return true;
    }
    host.parse::<IpAddr>().ok().is_some_and(is_metadata_ip)
        || host
            .parse::<u32>()
            .ok()
            .map(|raw| IpAddr::V4(Ipv4Addr::from(raw)))
            .is_some_and(is_metadata_ip)
}

fn secret_url_error(url: &str) -> Option<String> {
    let decoded = safety::percent_decode(url);
    if SECRET_IN_URL.is_match(url) || SECRET_IN_URL.is_match(&decoded) {
        return Some(
            "Blocked: URL contains what appears to be an API key or token. Secrets must not be sent in URLs."
                .to_owned(),
        );
    }
    None
}

/// True when the URL fails the private/internal SSRF floor (metadata always refused).
pub fn url_is_blocked_literal(url: &str) -> bool {
    literal_targets_metadata(url)
}

/// Policy inputs loaded per tool call from the profile.
#[derive(Clone, Default)]
pub struct PolicyContext {
    pub allow_private: bool,
    pub website: Option<WebsitePolicy>,
}

/// Every `http(s)://` (and optionally scheme-relative) literal in free text.
pub fn url_literals(text: &str, protocol_relative: bool) -> Vec<String> {
    let regex = if protocol_relative {
        &*SCHEME_RELATIVE_LITERAL
    } else {
        &*URL_LITERAL
    };
    let mut found = Vec::new();
    for mat in regex.find_iter(text) {
        let literal = mat.as_str().trim_end_matches(['.', ',', ';']);
        if !literal.is_empty() {
            found.push(literal.to_owned());
        }
    }
    found
}

pub async fn check_url_allowed(url: &str, policy: &PolicyContext) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if let Some(error) = secret_url_error(trimmed) {
        return Err(error);
    }
    let normalized = safety::normalize_url(trimmed);
    if let Some(error) = secret_url_error(&normalized) {
        return Err(error);
    }
    if literal_targets_metadata(&normalized) {
        return Err("Blocked: URL targets a cloud metadata endpoint".to_owned());
    }
    let scheme = normalized
        .split_once(':')
        .map_or("", |(scheme, _)| scheme)
        .to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "Blocked: URL scheme '{scheme}' is not an allowed web scheme"
        ));
    }
    if let Some(site_policy) = &policy.website
        && let Some(block) = site_policy.check(&normalized)
    {
        return Err(block.message);
    }
    if !policy.allow_private && !safety::is_safe_url(&normalized, false, &[]).await {
        return Err("Blocked: URL targets a private or internal address".to_owned());
    }
    Ok(())
}

fn private_ip_literal(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [first, second, _, _] = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || (first == 100 && (64..128).contains(&second))
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return private_ip_literal(IpAddr::V4(mapped));
            }
            let segments = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Routing oracle for the hybrid local sidecar: true when the URL's host is a private/LAN/
/// loopback/CGNAT address (or resolves to one). DNS failures are not private — the configured
/// backend surfaces the error; metadata hosts still hit the unconditional floor later.
pub async fn url_is_private(url: &str) -> bool {
    let normalized = safety::normalize_url(url);
    let Ok(parsed) = Url::parse(&normalized) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return private_ip_literal(ip);
    }
    if host == "localhost"
        || [".localhost", ".local", ".lan", ".internal"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
    {
        return true;
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    match tokio::time::timeout(
        std::time::Duration::from_millis(500),
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    {
        Ok(Ok(addresses)) => addresses
            .map(|address| address.ip())
            .any(private_ip_literal),
        _ => false,
    }
}

/// Check free text (a JS expression, exec code, evaluated params) for forbidden literals.
pub async fn check_text_literals(
    text: &str,
    policy: &PolicyContext,
    protocol_relative: bool,
) -> Option<String> {
    for literal in url_literals(text, protocol_relative) {
        if literal_targets_metadata(&literal) {
            return Some(format!(
                "Blocked: URL literal targets a cloud metadata endpoint ({literal})"
            ));
        }
        if (literal.starts_with("http://") || literal.starts_with("https://"))
            && let Err(error) = check_url_allowed(&literal, policy).await
        {
            return Some(format!("{error} ({literal})"));
        }
    }
    None
}

const NON_FETCHING_METHODS: &[&str] = &[
    "Network.setBlockedURLs",
    "Network.setRequestInterception",
    "Fetch.enable",
    "Page.handleJavaScriptDialog",
    "Network.setCookie",
    "Network.setCookies",
    "Network.deleteCookies",
    "Storage.setCookies",
];

fn collect_param_literals(value: &Value, key: &str, out: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            if key == "url" && !text.trim().is_empty() {
                out.push(text.trim().to_owned());
            }
            out.extend(url_literals(text, true));
        }
        Value::Array(items) => {
            for item in items {
                collect_param_literals(item, key, out);
            }
        }
        Value::Object(map) => {
            for (name, item) in map {
                collect_param_literals(item, name, out);
            }
        }
        _ => {}
    }
}

/// Raw CDP methods that never read page content/state; they stay usable while a private page
/// is open so the model can list/open/close tabs or navigate away.
pub const CDP_PRIVATE_PAGE_ALLOWED_METHODS: [&str; 9] = [
    "Browser.getVersion",
    "Target.getTargets",
    "Target.attachToTarget",
    "Target.detachFromTarget",
    "Target.createTarget",
    "Target.activateTarget",
    "Target.closeTarget",
    "Page.navigate",
    "Page.reload",
];

const ORIGINLESS_PAGE_PREFIXES: [&str; 7] = [
    "about:",
    "chrome:",
    "chrome-untrusted:",
    "chrome-search:",
    "devtools:",
    "edge:",
    "brave:",
];

/// Whether raw CDP `method` must pass the fail-closed private-page target probe. Browser-level
/// and worker/iframe calls borrow some page's origin/state, so while any page is private they
/// are refused (unless `browser.allow_private_urls` opts out).
pub fn cdp_private_page_probe_required(method: &str, policy: &PolicyContext) -> bool {
    !policy.allow_private && !CDP_PRIVATE_PAGE_ALLOWED_METHODS.contains(&method)
}

async fn page_url_blocked(url: &str, policy: &PolicyContext) -> bool {
    !url.is_empty() && check_url_allowed(url, policy).await.is_err()
}

/// The private/internal URL a non-allow-listed call would reach, or `None` when verified safe.
/// `target_infos` comes from `Target.getTargets` on the same endpoint. Only a page target whose
/// own URL is known public passes on that URL alone; browser-level calls (no target) or
/// worker/iframe/unknown targets are refused while ANY page target is private.
pub async fn private_page_violation(
    target_infos: &[Value],
    target_id: Option<&str>,
    policy: &PolicyContext,
) -> Option<String> {
    if policy.allow_private {
        return None;
    }
    let acted = target_id.and_then(|id| {
        target_infos
            .iter()
            .find(|target| target.get("targetId").and_then(Value::as_str) == Some(id))
    });
    if let Some(acted) = acted {
        let url = acted.get("url").and_then(Value::as_str).unwrap_or("");
        if page_url_blocked(url, policy).await {
            return Some(url.to_owned());
        }
        if !url.is_empty() && acted.get("type").and_then(Value::as_str) == Some("page") {
            return None;
        }
    }
    for target in target_infos {
        if target.get("type").and_then(Value::as_str) != Some("page") {
            continue;
        }
        let url = target.get("url").and_then(Value::as_str).unwrap_or("");
        if url.is_empty()
            || ORIGINLESS_PAGE_PREFIXES
                .iter()
                .any(|prefix| url.starts_with(prefix))
        {
            continue;
        }
        if page_url_blocked(url, policy).await {
            return Some(url.to_owned());
        }
    }
    None
}

/// Guard for a raw CDP call, mirroring upstream `_browser_cdp_private_guard`.
pub async fn cdp_guard(
    method: &str,
    params: &Value,
    policy: &PolicyContext,
    _target_id: Option<&str>,
) -> Option<String> {
    let mut literals = Vec::new();
    if !method.starts_with("Input.") && !NON_FETCHING_METHODS.contains(&method) {
        collect_param_literals(params, "", &mut literals);
    }
    for literal in &literals {
        if literal_targets_metadata(literal) {
            return Some(format!(
                "Blocked: CDP {method} targets a cloud metadata endpoint ({literal})."
            ));
        }
    }
    if policy.allow_private {
        return None;
    }
    match method {
        "Page.navigate" => {
            if let Some(url) = params.get("url").and_then(Value::as_str) {
                let url = url.trim();
                if !url.is_empty()
                    && let Err(error) = check_url_allowed(url, policy).await
                {
                    return Some(format!(
                        "Blocked: CDP Page.navigate target is not allowed ({url}): {error}"
                    ));
                }
            }
        }
        "Target.createTarget" => {
            if let Some(url) = params.get("url").and_then(Value::as_str) {
                let url = url.trim();
                if !url.is_empty()
                    && !url.eq_ignore_ascii_case("about:blank")
                    && let Err(error) = check_url_allowed(url, policy).await
                {
                    return Some(format!(
                        "Blocked: CDP Target.createTarget url is not allowed ({url}): {error}"
                    ));
                }
            }
        }
        "Runtime.evaluate" => {
            if let Some(expression) = params.get("expression").and_then(Value::as_str)
                && let Some(error) = check_text_literals(expression, policy, false).await
            {
                return Some(format!(
                    "Blocked: CDP Runtime.evaluate expression targets a blocked URL: {error}"
                ));
            }
        }
        _ => {
            for literal in &literals {
                if (literal.starts_with("http://") || literal.starts_with("https://"))
                    && let Err(error) = check_url_allowed(literal, policy).await
                {
                    return Some(format!(
                        "Blocked: CDP {method} params target a private or internal address ({literal}): {error}"
                    ));
                }
            }
        }
    }
    None
}

pub fn extract_json_value(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn metadata_floor_covers_hosts_ips_and_scheme_relative() {
        assert!(literal_targets_metadata(
            "http://169.254.169.254/latest/meta-data"
        ));
        assert!(literal_targets_metadata("http://metadata.google.internal/"));
        assert!(literal_targets_metadata("//169.254.169.254/latest"));
        assert!(!literal_targets_metadata("https://example.com/"));
    }

    #[test]
    fn url_literals_extract_http_and_scheme_relative() {
        let text = "fetch('https://example.com/a'); //169.254.169.254/x";
        let literals = url_literals(text, true);
        assert!(
            literals
                .iter()
                .any(|u| u.starts_with("https://example.com/a"))
        );
        assert!(literals.iter().any(|u| u.contains("169.254.169.254")));
    }

    #[tokio::test]
    async fn check_url_blocks_secret_metadata_and_private() {
        assert!(
            check_url_allowed(
                "https://x.test/?key=sk-1234567890abcdefghijkl",
                &PolicyContext::default()
            )
            .await
            .is_err()
        );
        assert!(
            check_url_allowed(
                "http://169.254.169.254/",
                &PolicyContext {
                    allow_private: true,
                    website: None
                }
            )
            .await
            .is_err()
        );
        assert!(
            check_url_allowed(
                "file:///etc/passwd",
                &PolicyContext {
                    allow_private: true,
                    website: None
                }
            )
            .await
            .is_err()
        );
        assert!(
            check_url_allowed("http://127.0.0.1/", &PolicyContext::default())
                .await
                .is_err()
        );
        assert!(
            check_url_allowed("https://1.1.1.1/", &PolicyContext::default())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn private_page_violation_blocks_browser_level_and_worker_calls_but_allows_public_page() {
        let private_page =
            json!({"targetId": "priv", "type": "page", "url": "http://127.0.0.1:8080/admin"});
        let public_page = json!({"targetId": "pub", "type": "page", "url": "https://1.1.1.1/"});
        let worker =
            json!({"targetId": "w1", "type": "worker", "url": "https://1.1.1.1/worker.js"});
        let infos = vec![public_page, private_page, worker];
        let policy = PolicyContext::default();
        assert!(cdp_private_page_probe_required("Runtime.evaluate", &policy));
        assert!(cdp_private_page_probe_required(
            "Storage.getCookies",
            &policy
        ));
        assert!(!cdp_private_page_probe_required(
            "Target.getTargets",
            &policy
        ));
        assert!(!cdp_private_page_probe_required("Page.navigate", &policy));

        // Browser-level call (no target) sees the private page and fails closed.
        let violation = private_page_violation(&infos, None, &policy).await.unwrap();
        assert!(violation.contains("127.0.0.1"), "{violation}");
        // Worker/iframe target borrows page state: still blocked while a private page is open.
        assert!(
            private_page_violation(&infos, Some("w1"), &policy)
                .await
                .is_some()
        );
        // An explicit public page target passes on its own URL alone.
        assert!(
            private_page_violation(&infos, Some("pub"), &policy)
                .await
                .is_none()
        );
        // An explicit private page target names itself.
        assert!(
            private_page_violation(&infos, Some("priv"), &policy)
                .await
                .is_some()
        );
        // Unknown target fails closed against the page list.
        assert!(
            private_page_violation(&infos, Some("missing"), &policy)
                .await
                .is_some()
        );
        // Originless browser pages do not lock every target-less call.
        let blank_only = vec![json!({"targetId": "p", "type": "page", "url": "about:blank"})];
        assert!(
            private_page_violation(&blank_only, None, &policy)
                .await
                .is_none()
        );
        // allow_private_urls opts out of the private-page guard.
        let open = PolicyContext {
            allow_private: true,
            website: None,
        };
        assert!(!cdp_private_page_probe_required("Runtime.evaluate", &open));
        assert!(private_page_violation(&infos, None, &open).await.is_none());
    }

    #[tokio::test]
    async fn cdp_guard_blocks_navigation_eval_and_metadata_params() {
        let nav = cdp_guard(
            "Page.navigate",
            &json!({"url": "http://127.0.0.1/"}),
            &PolicyContext::default(),
            None,
        )
        .await;
        assert!(nav.unwrap().contains("Page.navigate"));
        let eval = cdp_guard(
            "Runtime.evaluate",
            &json!({"expression": "fetch('https://1.1.1.1/')"}),
            &PolicyContext::default(),
            None,
        )
        .await;
        assert!(eval.is_none());
        let eval_metadata = cdp_guard(
            "Runtime.evaluate",
            &json!({"expression": "fetch('http://169.254.169.254/')"}),
            &PolicyContext {
                allow_private: true,
                website: None,
            },
            None,
        )
        .await;
        assert!(eval_metadata.unwrap().contains("metadata"));
        let input = cdp_guard(
            "Input.insertText",
            &json!({"text": "http://127.0.0.1/"}),
            &PolicyContext::default(),
            None,
        )
        .await;
        assert!(input.is_none());
    }

    #[tokio::test]
    async fn url_is_private_classifies_literals_suffixes_and_public_hosts() {
        assert!(url_is_private("http://127.0.0.1:8080/x").await);
        assert!(url_is_private("http://10.0.0.5/").await);
        assert!(url_is_private("http://192.168.1.2/").await);
        assert!(url_is_private("http://100.64.0.1/").await);
        assert!(url_is_private("http://[::1]:3000/").await);
        assert!(url_is_private("http://localhost:8080/").await);
        assert!(url_is_private("http://app.localhost/").await);
        assert!(url_is_private("http://printer.lan/").await);
        assert!(url_is_private("http://service.internal/").await);
        assert!(!url_is_private("https://8.8.8.8/").await);
        assert!(!url_is_private("https://93.184.216.34/").await);
        assert!(!url_is_private("not a url").await);
    }
}

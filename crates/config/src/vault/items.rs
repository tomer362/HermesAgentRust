//! Autofill vault item model (upstream `agent/vault_store.py`).
//!
//! Three item kinds mirror upstream: `login` (identifier metadata + password and optional TOTP
//! seed in the encrypted payload), `payment` (card fields) and `address`. Origin normalization,
//! identifier validation, `otpauth://totp` seed normalization, RFC 6238 TOTP minting, the guarded
//! fill script and secret scrubbing are pure deterministic helpers so the encrypted store, CLI,
//! RPC and browser tool share one contract.

use std::collections::BTreeMap;
use std::net::Ipv6Addr;
use std::str::FromStr;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::VaultError;

pub const VAULT_KINDS: [&str; 3] = ["login", "payment", "address"];
pub const LOGIN_IDENTIFIER_TYPES: [&str; 3] = ["email", "phone", "username"];
pub const PAYMENT_FIELDS: [&str; 6] = [
    "card_number",
    "cardholder_name",
    "exp_month",
    "exp_year",
    "cvc",
    "billing_postal_code",
];
pub const ADDRESS_FIELDS: [&str; 6] = [
    "address_line1",
    "address_line2",
    "city",
    "state",
    "postal_code",
    "country",
];

static PASSWORD_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(password['"]?\s*[:=]\s*)\S+"#).expect("password assignment regex")
});

/// Metadata-only view of an autofill vault item. Secret values never appear here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultItemMeta {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub origin: Option<String>,
    pub created_at: String,
    pub identifier_type: Option<String>,
    pub identifier: Option<String>,
    pub has_otp: bool,
    pub allowed_origins: Vec<String>,
}

impl VaultItemMeta {
    /// JSON shape of upstream `VaultItemMeta.to_dict` (plus `backend` when supplied by callers).
    pub fn to_json(&self) -> Value {
        let mut out = serde_json::Map::new();
        out.insert("id".to_owned(), Value::String(self.id.clone()));
        out.insert("kind".to_owned(), Value::String(self.kind.clone()));
        out.insert("label".to_owned(), Value::String(self.label.clone()));
        out.insert(
            "origin".to_owned(),
            self.origin.clone().map_or(Value::Null, Value::String),
        );
        out.insert(
            "created_at".to_owned(),
            Value::String(self.created_at.clone()),
        );
        if let Some(identifier) = &self.identifier {
            out.insert("identifier".to_owned(), Value::String(identifier.clone()));
            out.insert(
                "identifier_type".to_owned(),
                self.identifier_type
                    .clone()
                    .map_or(Value::Null, Value::String),
            );
        }
        if self.has_otp {
            out.insert("has_otp".to_owned(), Value::Bool(true));
        }
        if self.allowed_origins.len() > 1 {
            out.insert(
                "allowed_origins".to_owned(),
                Value::Array(
                    self.allowed_origins
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        Value::Object(out)
    }

    /// Every origin this item may be filled on, primary first, deduped.
    pub fn fill_origins(&self) -> Vec<String> {
        let mut origins = Vec::new();
        if let Some(origin) = &self.origin {
            origins.push(origin.clone());
        }
        for origin in &self.allowed_origins {
            if !origins.contains(origin) {
                origins.push(origin.clone());
            }
        }
        origins
    }
}

/// Encrypted autofill record persisted inside `vault.json.enc`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AutofillItem {
    pub id: String,
    pub kind: String,
    pub label: String,
    #[serde(default)]
    pub origin: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub identifier_type: Option<String>,
    #[serde(default)]
    pub identifier: Option<String>,
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    pub secret: BTreeMap<String, String>,
}

impl AutofillItem {
    pub fn meta(&self) -> VaultItemMeta {
        VaultItemMeta {
            id: self.id.clone(),
            kind: self.kind.clone(),
            label: self.label.clone(),
            origin: self.origin.clone(),
            created_at: self.created_at.clone(),
            identifier_type: self.identifier.as_ref().and(self.identifier_type.clone()),
            identifier: self.identifier.clone(),
            has_otp: self
                .secret
                .get("otp_secret")
                .is_some_and(|seed| !seed.trim().is_empty()),
            allowed_origins: self.allowed_origins.clone(),
        }
    }
}

/// Validated input for adding one autofill item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedItem {
    pub kind: String,
    pub label: String,
    pub origin: Option<String>,
    pub identifier_type: Option<String>,
    pub identifier: Option<String>,
    pub allowed_origins: Vec<String>,
    pub secret: BTreeMap<String, String>,
}

fn invalid(detail: &str) -> VaultError {
    VaultError::InvalidItem(detail.to_owned())
}

fn serialize_ipv6(host: &str) -> Option<String> {
    let address = Ipv6Addr::from_str(host).ok()?;
    let groups = address.segments();
    let mut start = None;
    let mut length = 1usize;
    let mut index = 0usize;
    while index < 8 {
        let mut end = index;
        while end < 8 && groups[end] == 0 {
            end += 1;
        }
        if end - index > length {
            start = Some(index);
            length = end - index;
        }
        index = end.max(index + 1);
    }
    let text: Vec<String> = groups.iter().map(|group| format!("{group:x}")).collect();
    let Some(start) = start else {
        return Some(text.join(":"));
    };
    Some(format!(
        "{}::{}",
        text[..start].join(":"),
        text[start + length..].join(":")
    ))
}

/// Normalize a URL or origin to `scheme://host[:port]` (default ports removed, lowercase host,
/// IPv6 serialized the way browsers report `location.origin`). Mirrors upstream
/// `agent.vault_store.normalize_origin`.
pub fn normalize_origin(url_or_origin: &str) -> Result<String, VaultError> {
    let value = url_or_origin.trim();
    if value.is_empty() {
        return Err(invalid("origin is required"));
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return Err(invalid("origin must include a scheme"));
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    {
        return Err(invalid("origin must include a scheme"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    if authority.is_empty() {
        return Err(invalid("could not parse origin"));
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let Some((host, tail)) = stripped.split_once(']') else {
            return Err(invalid("could not parse origin"));
        };
        let port = if tail.is_empty() {
            None
        } else if let Some(port) = tail.strip_prefix(':') {
            if port.is_empty() || !port.chars().all(|ch| ch.is_ascii_digit()) {
                return Err(invalid("invalid port in origin"));
            }
            Some(
                port.parse::<u16>()
                    .map_err(|_| invalid("invalid port in origin"))?,
            )
        } else {
            return Err(invalid("could not parse origin"));
        };
        let host = serialize_ipv6(host).ok_or_else(|| invalid("could not parse origin"))?;
        (format!("[{host}]"), port)
    } else if authority.matches(':').count() > 1 {
        // Bare IPv6 host (not a serialized origin): bracket it like upstream.
        let host = serialize_ipv6(authority).ok_or_else(|| invalid("could not parse origin"))?;
        (format!("[{host}]"), None)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if port.is_empty() || !port.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(invalid("invalid port in origin"));
        }
        let port = port
            .parse::<u16>()
            .map_err(|_| invalid("invalid port in origin"))?;
        let host = host.to_ascii_lowercase();
        if host.is_empty() {
            return Err(invalid("could not parse origin"));
        }
        (host, Some(port))
    } else {
        let host = authority.to_ascii_lowercase();
        if host.is_empty() {
            return Err(invalid("could not parse origin"));
        }
        (host, None)
    };
    let default_port =
        (scheme == "http" && port == Some(80)) || (scheme == "https" && port == Some(443));
    match port {
        Some(port) if !default_port => Ok(format!("{scheme}://{host}:{port}")),
        _ => Ok(format!("{scheme}://{host}")),
    }
}

fn decode_percent(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(value) = u8::from_str_radix(&text[index + 1..index + 3], 16)
        {
            out.push(value);
            index += 3;
            continue;
        }
        if bytes[index] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[index]);
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn otp_algorithm(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_uppercase().replace('-', "").as_str() {
        "SHA1" => Some("sha1"),
        "SHA256" => Some("sha256"),
        "SHA512" => Some("sha512"),
        _ => None,
    }
}

/// Accept a raw base32 seed or `otpauth://totp/...` URI and return the canonical stored form:
/// bare uppercase base32 seed, plus `|digits|period|algo` only for non-default RFC 6238 params.
pub fn normalize_otp_secret(value: &str) -> Result<String, VaultError> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(String::new());
    }
    let mut digits = 6i32;
    let mut period = 30i32;
    let mut algo = "SHA1";
    let mut seed_source = value.to_owned();
    if value.to_ascii_lowercase().starts_with("otpauth://") {
        let Some((prefix, rest)) = value.split_once("://") else {
            return Err(invalid(
                "authenticator key must be a base32 secret or an otpauth:// URI",
            ));
        };
        if !prefix.eq_ignore_ascii_case("otpauth") {
            return Err(invalid(
                "authenticator key must be a base32 secret or an otpauth:// URI",
            ));
        }
        let (kind, rest) = rest.split_once('/').unwrap_or((rest, ""));
        if !kind.eq_ignore_ascii_case("totp") {
            return Err(invalid(
                "only otpauth://totp links are supported (counter-based HOTP is not)",
            ));
        }
        let query = rest.split_once('?').map(|(_, query)| query).unwrap_or("");
        let mut params: BTreeMap<String, String> = BTreeMap::new();
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            params.insert(key.to_ascii_lowercase(), decode_percent(value));
        }
        seed_source = params.get("secret").cloned().unwrap_or_default();
        if let Some(raw) = params.get("digits") {
            digits = raw
                .trim()
                .parse::<i32>()
                .map_err(|_| invalid("otpauth:// digits/period must be integers"))?;
        }
        if let Some(raw) = params.get("period") {
            period = raw
                .trim()
                .parse::<i32>()
                .map_err(|_| invalid("otpauth:// digits/period must be integers"))?;
        }
        if let Some(raw) = params.get("algorithm") {
            algo = match otp_algorithm(raw) {
                Some("sha1") => "SHA1",
                Some("sha256") => "SHA256",
                Some("sha512") => "SHA512",
                _ => {
                    return Err(invalid(
                        "unsupported otpauth:// parameters (digits 6-8, period > 0, SHA1/SHA256/SHA512)",
                    ));
                }
            };
        }
        if !(6..=8).contains(&digits)
            || period <= 0
            || !matches!(algo, "SHA1" | "SHA256" | "SHA512")
        {
            return Err(invalid(
                "unsupported otpauth:// parameters (digits 6-8, period > 0, SHA1/SHA256/SHA512)",
            ));
        }
    }
    let seed: String = seed_source
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '-')
        .map(|ch| ch.to_ascii_uppercase())
        .collect::<String>()
        .trim_end_matches('=')
        .to_owned();
    if seed.is_empty()
        || !seed
            .chars()
            .all(|ch| ch.is_ascii_uppercase() || matches!(ch, '2'..='7'))
    {
        return Err(invalid(
            "authenticator key must be a base32 secret or an otpauth:// URI",
        ));
    }
    if (digits, period, algo) == (6, 30, "SHA1") {
        Ok(seed)
    } else {
        Ok(format!("{seed}|{digits}|{period}|{algo}"))
    }
}

fn base32_decode(seed: &str) -> Option<Vec<u8>> {
    let mut buffer = 0u32;
    let mut bits = 0u32;
    let mut out = Vec::new();
    for ch in seed.chars() {
        let value = match ch {
            'A'..='Z' => (ch as u8 - b'A') as u32,
            '2'..='7' => (ch as u8 - b'2' + 26) as u32,
            _ => return None,
        };
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

/// RFC 6238 TOTP for a stored seed (bare base32 or `seed|digits|period|algo`). `at` is Unix
/// seconds (None uses the system clock), so tests can be deterministic.
pub fn totp_now(seed: &str, at: Option<f64>) -> Result<String, VaultError> {
    let mut digits = 6i32;
    let mut period = 30i32;
    let mut algo = "sha1";
    let mut seed_text = seed.trim();
    if let Some((bare, d, p, a)) = seed_text.split_once('|').map(|(bare, tail)| {
        let parts: Vec<&str> = tail.splitn(3, '|').collect();
        (
            bare,
            parts.first().copied().unwrap_or(""),
            parts.get(1).copied().unwrap_or(""),
            parts.get(2).copied().unwrap_or(""),
        )
    }) {
        seed_text = bare;
        digits = d.parse::<i32>().unwrap_or(6);
        period = p.parse::<i32>().unwrap_or(30);
        algo = otp_algorithm(a).unwrap_or("sha1");
    }
    if period <= 0 || !(6..=8).contains(&digits) {
        return Err(invalid("unsupported authenticator parameters"));
    }
    let key = base32_decode(seed_text)
        .filter(|key| !key.is_empty())
        .ok_or_else(|| invalid("authenticator key is not valid base32"))?;
    let algorithm = match algo {
        "sha256" => hmac::HMAC_SHA256,
        "sha512" => hmac::HMAC_SHA512,
        _ => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
    };
    let now = at.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0)
    });
    let counter = (now.max(0.0) as u64) / period as u64;
    let signing = hmac::Key::new(algorithm, &key);
    let tag = hmac::sign(&signing, &counter.to_be_bytes());
    let digest = tag.as_ref();
    let offset = (digest[digest.len() - 1] & 0x0f) as usize;
    let binary = ((digest[offset] as u32 & 0x7f) << 24)
        | ((digest[offset + 1] as u32) << 16)
        | ((digest[offset + 2] as u32) << 8)
        | digest[offset + 3] as u32;
    let modulus = 10u32.pow(digits as u32);
    Ok(format!(
        "{:0width$}",
        binary % modulus,
        width = digits as usize
    ))
}

fn string_field(secret: &serde_json::Map<String, Value>, name: &str) -> Option<String> {
    secret.get(name).and_then(Value::as_str).map(str::to_owned)
}

/// Validate and canonicalize one autofill item payload before encryption.
pub fn prepare_item(
    kind: &str,
    label: &str,
    origin: Option<&str>,
    secret: &Value,
) -> Result<PreparedItem, VaultError> {
    let kind = kind.trim().to_ascii_lowercase();
    if !VAULT_KINDS.contains(&kind.as_str()) {
        return Err(invalid(
            "unknown vault kind (expected one of login, payment, address)",
        ));
    }
    let label = label.trim();
    if label.is_empty() {
        return Err(invalid("label is required"));
    }
    if label.chars().count() > 200 {
        return Err(invalid("label is too long"));
    }
    let Some(secret) = secret.as_object() else {
        return Err(invalid("secret must be an object"));
    };
    let mut out = BTreeMap::new();
    if kind == "login" {
        let origin = origin
            .map(str::trim)
            .filter(|origin| !origin.is_empty())
            .ok_or_else(|| invalid("origin is required for login items"))?;
        let normalized = normalize_origin(origin)?;
        let id_type = string_field(secret, "identifier_type").unwrap_or_default();
        let id_type = id_type.trim().to_ascii_lowercase();
        if !LOGIN_IDENTIFIER_TYPES.contains(&id_type.as_str()) {
            return Err(invalid(
                "identifier_type must be one of email, phone, username",
            ));
        }
        let identifier = string_field(secret, "identifier").unwrap_or_default();
        let identifier = identifier.trim().to_owned();
        if identifier.is_empty() {
            return Err(invalid("login items require identifier and password"));
        }
        let password = string_field(secret, "password").unwrap_or_default();
        if password.is_empty() {
            return Err(invalid("login items require identifier and password"));
        }
        out.insert("password".to_owned(), password);
        if let Some(otp) = string_field(secret, "otp_secret") {
            let normalized_otp = normalize_otp_secret(&otp)?;
            if !normalized_otp.is_empty() {
                out.insert("otp_secret".to_owned(), normalized_otp);
            }
        }
        return Ok(PreparedItem {
            kind,
            label: label.to_owned(),
            origin: Some(normalized),
            identifier_type: Some(id_type),
            identifier: Some(identifier),
            allowed_origins: Vec::new(),
            secret: out,
        });
    }
    let allowed = if kind == "payment" {
        &PAYMENT_FIELDS[..]
    } else {
        &ADDRESS_FIELDS[..]
    };
    let required: &[&str] = if kind == "payment" {
        &["card_number", "exp_month", "exp_year", "cvc"]
    } else {
        &["address_line1", "city", "postal_code", "country"]
    };
    for (key, value) in secret {
        if !allowed.contains(&key.as_str()) {
            continue;
        }
        let Some(text) = value.as_str() else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        out.insert(key.clone(), text.to_owned());
    }
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|field| !out.contains_key(*field))
        .collect();
    if !missing.is_empty() {
        return Err(VaultError::InvalidItem(format!(
            "{kind} items require {}",
            missing.join(", ")
        )));
    }
    let normalized_origin = match origin.map(str::trim).filter(|origin| !origin.is_empty()) {
        Some(origin) => Some(normalize_origin(origin)?),
        None => None,
    };
    Ok(PreparedItem {
        kind,
        label: label.to_owned(),
        origin: normalized_origin,
        identifier_type: None,
        identifier: None,
        allowed_origins: Vec::new(),
        secret: out,
    })
}

/// Defensively strip any secret values (and password assignment echoes) from a string before it
/// reaches an error response or log line. Case-sensitive exact substring scrub, like upstream
/// `scrub_secret_from_text`.
pub fn scrub_secret_from_text(text: &str, secret: &Value) -> String {
    let mut scrubbed = text.to_owned();
    match secret {
        Value::Object(map) => {
            for value in map.values() {
                scrub_value(&mut scrubbed, value);
            }
        }
        other => scrub_value(&mut scrubbed, other),
    }
    PASSWORD_ASSIGNMENT
        .replace_all(&scrubbed, "${1}[REDACTED]")
        .into_owned()
}

fn scrub_value(text: &mut String, value: &Value) {
    match value {
        Value::String(value) => {
            if value.chars().count() >= 3 && text.contains(value.as_str()) {
                *text = text.replace(value.as_str(), "[REDACTED]");
            }
        }
        Value::Array(items) => {
            for item in items {
                scrub_value(text, item);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                scrub_value(text, item);
            }
        }
        _ => {}
    }
}

/// Guarded login fill script (same behavior as the bounded browser tool): refuses a mismatched
/// origin synchronously, sets identifier and password through the native value setter, dispatches
/// input/change events and reports only `{origin, filled_fields, identifier_filled}`.
pub fn login_fill_script(identifier: &str, password: &str, expected_origin: &str) -> String {
    let js_string =
        |value: &str| serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        r#"(() => {{
  const expected = {expected};
  const actualOrigin = window.location.origin;
  if (String(actualOrigin).toLowerCase() !== expected) {{
    return JSON.stringify({{error_type: "origin_mismatch", origin: actualOrigin}});
  }}
  const setValue = (el, value) => {{
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set;
    setter.call(el, value);
    el.dispatchEvent(new Event("input", {{bubbles: true}}));
    el.dispatchEvent(new Event("change", {{bubbles: true}}));
  }};
  const passwordInput = document.querySelector('input[type="password"]');
  if (!passwordInput) {{
    return JSON.stringify({{error_type: "no_password_field", origin: actualOrigin}});
  }}
  let identifierInput = document.querySelector('input[autocomplete="username"], input[type="email"], input[name*="user" i], input[name*="email" i], input[id*="user" i], input[id*="email" i], input[type="text"]');
  const filled = [];
  let identifierFilled = false;
  if (identifierInput) {{
    setValue(identifierInput, {identifier});
    filled.push("identifier");
    identifierFilled = true;
  }}
  setValue(passwordInput, {password});
  filled.push("password");
  return JSON.stringify({{origin: actualOrigin, filled_fields: filled, identifier_filled: identifierFilled}});
}})()"#,
        expected = js_string(expected_origin),
        identifier = js_string(identifier),
        password = js_string(password),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_normalization_matches_upstream_cases() {
        assert_eq!(
            normalize_origin("HTTPS://Example.COM:443/login?x=1").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            normalize_origin("http://localhost:3000/a").unwrap(),
            "http://localhost:3000"
        );
        assert_eq!(
            normalize_origin("https://[FD00:0DB8:0:0::1]:443/x").unwrap(),
            "https://[fd00:db8::1]"
        );
        assert!(normalize_origin("").is_err());
        assert!(normalize_origin("example.com").is_err());
        assert!(normalize_origin("https://example.com:bad").is_err());
    }

    #[test]
    fn otp_seed_normalization_and_totp_are_deterministic() {
        assert_eq!(
            normalize_otp_secret("jbsw y3dp ehpk 3pxp").unwrap(),
            "JBSWY3DPEHPK3PXP"
        );
        let uri = normalize_otp_secret(
            "otpauth://totp/Example:me?secret=jbswy3dpehpk3pxp&digits=8&period=60&algorithm=SHA256",
        )
        .unwrap();
        assert_eq!(uri, "JBSWY3DPEHPK3PXP|8|60|SHA256");
        assert!(normalize_otp_secret("otpauth://hotp/x?secret=JBSW").is_err());
        assert!(normalize_otp_secret("not base32!").is_err());
        // RFC 6238 SHA1 test vector (secret "12345678901234567890" base32).
        let seed = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert_eq!(totp_now(seed, Some(59.0)).unwrap(), "287082");
        assert_eq!(
            totp_now("JBSWY3DPEHPK3PXP|8|60|SHA256", Some(0.0))
                .unwrap()
                .len(),
            8
        );
    }

    #[test]
    fn item_validation_and_error_scrubbing_never_echo_secrets() {
        let login = serde_json::json!({
            "identifier_type": "email",
            "identifier": "me@example.com",
            "password": "super-secret-pw",
        });
        let prepared =
            prepare_item("login", "Example", Some("https://example.com"), &login).unwrap();
        assert_eq!(prepared.origin.as_deref(), Some("https://example.com"));
        assert_eq!(prepared.identifier.as_deref(), Some("me@example.com"));
        assert_eq!(prepared.secret["password"], "super-secret-pw");
        assert!(!prepared.secret.contains_key("identifier"));

        let error = prepare_item("login", "Example", None, &login).unwrap_err();
        assert!(!error.to_string().contains("super-secret-pw"));
        let scrubbed = scrub_secret_from_text("failed password=super-secret-pw for x", &login);
        assert!(!scrubbed.contains("super-secret-pw"), "{scrubbed}");
        assert!(scrubbed.contains("[REDACTED]"));

        let payment = serde_json::json!({
            "card_number": "4111111111111111",
            "exp_month": "12",
            "exp_year": "2030",
            "cvc": "123",
            "ignored": "x",
        });
        let prepared = prepare_item("payment", "Card", None, &payment).unwrap();
        assert_eq!(prepared.secret.len(), 4);
        assert!(!prepared.secret.contains_key("ignored"));
        assert!(
            prepare_item(
                "payment",
                "Card",
                None,
                &serde_json::json!({"card_number": "4111"})
            )
            .is_err()
        );
    }
}

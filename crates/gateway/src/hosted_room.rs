//! Bounded RoomLink transport policy for hosted rooms.
//!
//! The pinned gateway advertises direct HTTPS/loopback links only and refuses relay/overlay/pull
//! transport modes for scoped member dispatches. This module owns that fail-closed policy so the
//! grant catalog and endpoint validation cannot drift apart.

/// Link modes the pinned gateway actually implements for hosted-room peer traffic.
pub const SUPPORTED_LINK_MODES: &[&str] = &["direct"];

/// Whether a transport mode may carry a hosted-room member dispatch.
pub fn link_mode_supported(mode: &str) -> bool {
    SUPPORTED_LINK_MODES
        .iter()
        .any(|supported| supported.eq_ignore_ascii_case(mode.trim()))
}

pub fn link_modes_json() -> serde_json::Value {
    serde_json::Value::Array(
        SUPPORTED_LINK_MODES
            .iter()
            .map(|mode| serde_json::Value::String((*mode).to_owned()))
            .collect(),
    )
}

/// Refuse relay/overlay/pull/desktop transports explicitly; unexpected modes fail closed.
pub fn require_dispatch_link_mode(mode: &str) -> Result<(), String> {
    if link_mode_supported(mode) {
        Ok(())
    } else {
        Err(format!(
            "hosted room link mode {mode:?} is not supported; only direct links are accepted"
        ))
    }
}

/// Validate a RoomLink endpoint: HTTPS anywhere, plaintext HTTP only toward loopback. Relay
/// schemes and query/fragment/userinfo forms are refused.
pub fn validate_room_link_url(raw: &str) -> Option<(String, String)> {
    let raw = raw.trim().trim_end_matches('/').to_owned();
    let (scheme, rest) = raw.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if rest.contains('?') || rest.contains('#') {
        return None;
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (host, tail) = stripped.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(port) if !port.is_empty() => Some(port),
            Some(_) => return None,
            None if tail.is_empty() => None,
            None => return None,
        };
        (host, port)
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, (!port.is_empty()).then_some(port)),
            None => (authority, None),
        }
    };
    if let Some(port) = port
        && port.parse::<u16>().is_err()
    {
        return None;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    match scheme.to_ascii_lowercase().as_str() {
        "https" => Some((raw, "tls".to_owned())),
        "http" => {
            let loopback = host == "localhost"
                || host.ends_with(".localhost")
                || host == "::1"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback());
            loopback.then(|| (raw, "loopback".to_owned()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_links_only_and_relay_modes_fail_closed() {
        assert!(link_mode_supported("direct"));
        assert!(!link_mode_supported("relay"));
        assert!(!link_mode_supported("pull"));
        assert!(!link_mode_supported("overlay"));
        assert!(!link_mode_supported("desktop"));
        assert_eq!(link_modes_json(), serde_json::json!(["direct"]));
        assert!(require_dispatch_link_mode("relay").is_err());
        assert!(require_dispatch_link_mode("direct").is_ok());
    }

    #[test]
    fn endpoints_reject_relay_and_plaintext_non_loopback() {
        assert_eq!(
            validate_room_link_url("https://peer.example.test/room"),
            Some(("https://peer.example.test/room".into(), "tls".into()))
        );
        assert_eq!(
            validate_room_link_url("http://127.0.0.1:8080/room"),
            Some(("http://127.0.0.1:8080/room".into(), "loopback".into()))
        );
        assert!(validate_room_link_url("http://peer.example.test:8080").is_none());
        assert!(validate_room_link_url("relay://peer.example.test/room").is_none());
        assert!(validate_room_link_url("https://user@peer.example.test").is_none());
        assert!(validate_room_link_url("https://peer.example.test/?relay=1").is_none());
    }
}

//! Bounded RoomLink transport policy for hosted rooms.
//!
//! The policy lives in `hermes_rpc::roomlink` so the API-server grant routes and the TUI JSON-RPC
//! `groups.peer.*` surface share one fail-closed implementation: only direct links are accepted
//! and plaintext HTTP is limited to loopback endpoints.

pub use hermes_rpc::roomlink::{
    SUPPORTED_LINK_MODES, link_mode_supported, link_modes_json, require_dispatch_link_mode,
    validate_room_link_url,
};

pub mod peer_http;
pub use peer_http::{PeerRunsHttpClient, PeerRunsHttpError};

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

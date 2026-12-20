use crate::registry::ProviderProfile;

/// Ramp Router (router.com), Responses-only with an account-scoped catalog.
pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "router",
    display_name: None,
    aliases: &["ramp-router", "ramp", "router.com"],
    route_as: None,
    base_url: "https://api.router.com/v1",
    key_env: "RAMP_ROUTER_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("RAMP_ROUTER_BASE_URL"),
};

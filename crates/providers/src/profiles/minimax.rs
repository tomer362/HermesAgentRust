use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "minimax",
    display_name: Some("MiniMax"),
    aliases: &["mini-max"],
    route_as: None,
    base_url: "https://api.minimax.io/anthropic",
    key_env: "MINIMAX_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("MINIMAX_BASE_URL"),
};

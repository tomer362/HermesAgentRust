use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "anthropic",
    display_name: Some("Anthropic"),
    aliases: &["claude", "claude-code", "claude-oauth"],
    route_as: None,
    base_url: "https://api.anthropic.com",
    key_env: "ANTHROPIC_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: None,
};

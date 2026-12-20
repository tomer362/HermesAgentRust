use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "openrouter",
    display_name: None,
    aliases: &["or"],
    route_as: None,
    base_url: "https://openrouter.ai/api/v1",
    key_env: "OPENROUTER_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("OPENROUTER_BASE_URL"),
};

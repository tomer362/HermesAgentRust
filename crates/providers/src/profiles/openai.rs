use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "openai",
    display_name: None,
    aliases: &[],
    route_as: Some("openrouter"),
    base_url: "https://api.openai.com/v1",
    key_env: "OPENAI_API_KEY",
    aux_base_url_env: Some("OPENAI_BASE_URL"),
    route_base_url_env: None,
};

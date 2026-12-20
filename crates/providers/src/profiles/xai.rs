use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "xai",
    display_name: Some("xAI"),
    aliases: &["grok", "x-ai", "x.ai"],
    route_as: None,
    base_url: "https://api.x.ai/v1",
    key_env: "XAI_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("XAI_BASE_URL"),
};

use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "fireworks",
    display_name: None,
    aliases: &["fireworks-ai", "fw"],
    route_as: None,
    base_url: "https://api.fireworks.ai/inference/v1",
    key_env: "FIREWORKS_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: None,
};

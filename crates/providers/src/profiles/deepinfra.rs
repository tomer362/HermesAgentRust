use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "deepinfra",
    display_name: None,
    aliases: &["deep-infra", "deepinfra-ai"],
    route_as: None,
    base_url: "https://api.deepinfra.com/v1/openai",
    key_env: "DEEPINFRA_API_KEY",
    aux_base_url_env: Some("DEEPINFRA_BASE_URL"),
    route_base_url_env: Some("DEEPINFRA_BASE_URL"),
};

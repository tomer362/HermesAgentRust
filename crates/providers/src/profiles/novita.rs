use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "novita",
    display_name: None,
    aliases: &["novita-ai", "novitaai"],
    route_as: None,
    base_url: "https://api.novita.ai/openai/v1",
    key_env: "NOVITA_API_KEY",
    aux_base_url_env: Some("NOVITA_BASE_URL"),
    route_base_url_env: Some("NOVITA_BASE_URL"),
};

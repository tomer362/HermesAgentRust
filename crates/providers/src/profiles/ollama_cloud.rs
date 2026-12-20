use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "ollama-cloud",
    display_name: Some("Ollama Cloud"),
    aliases: &["ollama_cloud"],
    route_as: None,
    base_url: "https://ollama.com/v1",
    key_env: "OLLAMA_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("OLLAMA_BASE_URL"),
};

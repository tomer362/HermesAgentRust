use crate::registry::ProviderProfile;

/// Direct OpenAI API route (distinct from the legacy `openai` -> OpenRouter alias).
pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "openai-api",
    display_name: Some("OpenAI API"),
    aliases: &[],
    route_as: None,
    base_url: "https://api.openai.com/v1",
    key_env: "OPENAI_API_KEY",
    aux_base_url_env: Some("OPENAI_BASE_URL"),
    route_base_url_env: Some("OPENAI_BASE_URL"),
};

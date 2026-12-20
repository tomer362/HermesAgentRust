use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "arcee",
    display_name: Some("Arcee AI"),
    aliases: &["arcee-ai", "arceeai"],
    route_as: None,
    base_url: "https://api.arcee.ai/api/v1",
    key_env: "ARCEEAI_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("ARCEE_BASE_URL"),
};

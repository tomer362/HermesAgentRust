use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "kimi-coding",
    display_name: Some("Kimi / Kimi Coding Plan"),
    aliases: &["kimi", "moonshot", "kimi-for-coding"],
    route_as: None,
    base_url: "https://api.moonshot.ai/v1",
    key_env: "KIMI_API_KEY",
    aux_base_url_env: Some("KIMI_BASE_URL"),
    route_base_url_env: Some("KIMI_BASE_URL"),
};

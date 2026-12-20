use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "deepseek",
    display_name: Some("DeepSeek"),
    aliases: &["deepseek-chat", "deep-seek"],
    route_as: None,
    base_url: "https://api.deepseek.com/v1",
    key_env: "DEEPSEEK_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("DEEPSEEK_BASE_URL"),
};

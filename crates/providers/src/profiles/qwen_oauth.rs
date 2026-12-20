use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "qwen-oauth",
    display_name: Some("Qwen OAuth"),
    aliases: &["qwen", "qwen-portal", "qwen-cli"],
    route_as: None,
    base_url: "https://portal.qwen.ai/v1",
    key_env: "QWEN_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("HERMES_QWEN_BASE_URL"),
};

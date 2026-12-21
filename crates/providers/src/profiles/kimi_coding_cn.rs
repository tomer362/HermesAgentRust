use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "kimi-coding-cn",
    display_name: Some("Kimi / Moonshot (China)"),
    aliases: &["kimi-cn", "moonshot-cn"],
    route_as: None,
    base_url: "https://api.moonshot.cn/v1",
    key_env: "KIMI_CN_API_KEY",
    aux_base_url_env: Some("KIMI_CN_BASE_URL"),
    route_base_url_env: Some("KIMI_CN_BASE_URL"),
};

use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "minimax-cn",
    display_name: Some("MiniMax (China)"),
    aliases: &["minimax-china", "minimax_cn"],
    route_as: None,
    base_url: "https://api.minimaxi.com/anthropic",
    key_env: "MINIMAX_CN_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("MINIMAX_CN_BASE_URL"),
};

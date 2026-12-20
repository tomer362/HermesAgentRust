use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "opencode-zen",
    display_name: Some("OpenCode Zen"),
    aliases: &["opencode", "opencode_zen", "zen"],
    route_as: None,
    base_url: "https://opencode.ai/zen/v1",
    key_env: "OPENCODE_ZEN_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("OPENCODE_ZEN_BASE_URL"),
};

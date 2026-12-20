use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "upstage",
    display_name: None,
    aliases: &["solar"],
    route_as: None,
    base_url: "https://api.upstage.ai/v1",
    key_env: "UPSTAGE_API_KEY",
    aux_base_url_env: Some("UPSTAGE_BASE_URL"),
    route_base_url_env: Some("UPSTAGE_BASE_URL"),
};

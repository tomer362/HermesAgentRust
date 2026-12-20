use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "gmi",
    display_name: Some("GMI Cloud"),
    aliases: &["gmi-cloud", "gmicloud"],
    route_as: None,
    base_url: "https://api.gmi-serving.com/v1",
    key_env: "GMI_API_KEY",
    aux_base_url_env: Some("GMI_BASE_URL"),
    route_base_url_env: Some("GMI_BASE_URL"),
};

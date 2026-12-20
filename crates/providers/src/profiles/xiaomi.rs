use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "xiaomi",
    display_name: Some("Xiaomi MiMo"),
    aliases: &["mimo", "xiaomi-mimo"],
    route_as: None,
    base_url: "https://api.xiaomimimo.com/v1",
    key_env: "XIAOMI_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("XIAOMI_BASE_URL"),
};

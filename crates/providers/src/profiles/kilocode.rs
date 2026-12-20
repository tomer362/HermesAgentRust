use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "kilocode",
    display_name: Some("Kilo Code"),
    aliases: &["kilo-code", "kilo", "kilo-gateway"],
    route_as: None,
    base_url: "https://api.kilo.ai/api/gateway",
    key_env: "KILOCODE_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("KILOCODE_BASE_URL"),
};

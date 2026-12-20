use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "nebius-token-factory",
    display_name: None,
    aliases: &[
        "nebius",
        "nebius-tokenfactory",
        "nebius-tf",
        "token-factory",
        "tokenfactory",
    ],
    route_as: None,
    base_url: "https://api.tokenfactory.nebius.com/v1",
    key_env: "NEBIUS_API_KEY",
    aux_base_url_env: Some("NEBIUS_BASE_URL"),
    route_base_url_env: Some("NEBIUS_BASE_URL"),
};

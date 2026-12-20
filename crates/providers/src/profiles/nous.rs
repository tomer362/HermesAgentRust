use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "nous",
    display_name: Some("Nous Portal"),
    aliases: &["nous-portal", "nousresearch"],
    route_as: None,
    base_url: "https://inference-api.nousresearch.com/v1",
    key_env: "NOUS_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: None,
};

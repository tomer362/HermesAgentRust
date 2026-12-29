use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "actual",
    display_name: Some("Actual Computer"),
    aliases: &["actual-computer", "actualcomputer", "aci"],
    route_as: None,
    base_url: "https://api.actual.inc/v1",
    key_env: "ACTUAL_API_KEY",
    aux_base_url_env: Some("ACTUAL_BASE_URL"),
    route_base_url_env: Some("ACTUAL_BASE_URL"),
};

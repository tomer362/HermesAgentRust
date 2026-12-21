use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "tencent-tokenhub",
    display_name: Some("Tencent TokenHub"),
    aliases: &["tokenhub", "tencent", "tencent-cloud", "tencentmaas"],
    route_as: None,
    base_url: "https://tokenhub.tencentmaas.com/v1",
    key_env: "TOKENHUB_API_KEY",
    aux_base_url_env: Some("TOKENHUB_BASE_URL"),
    route_base_url_env: Some("TOKENHUB_BASE_URL"),
};

use crate::registry::ProviderProfile;

/// Meta Model API (Muse Spark), Responses-only.
pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "meta-ai",
    display_name: None,
    aliases: &["meta", "muse", "muse-spark", "model-api", "msl"],
    route_as: None,
    base_url: "https://api.meta.ai/v1",
    key_env: "MODEL_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("META_BASE_URL"),
};

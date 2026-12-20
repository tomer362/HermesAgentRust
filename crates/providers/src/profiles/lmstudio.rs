use crate::registry::ProviderProfile;

/// LM Studio's OpenAI-compatible local server. The upstream profile keeps `base_url` empty so a
/// loopback endpoint does not map every local server to LM Studio; `LM_BASE_URL` supplies it.
pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "lmstudio",
    display_name: Some("LM Studio"),
    aliases: &["lm-studio", "lm_studio"],
    route_as: None,
    base_url: "http://127.0.0.1:1234/v1",
    key_env: "LM_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("LM_BASE_URL"),
};

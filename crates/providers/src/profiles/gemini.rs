use crate::registry::ProviderProfile;

/// Google AI Studio (native Gemini generateContent API).
pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "gemini",
    display_name: Some("Google AI Studio"),
    aliases: &["google", "google-gemini", "google-ai-studio"],
    route_as: None,
    base_url: "https://generativelanguage.googleapis.com/v1beta",
    key_env: "GOOGLE_API_KEY",
    aux_base_url_env: Some("GEMINI_BASE_URL"),
    route_base_url_env: Some("GEMINI_BASE_URL"),
};

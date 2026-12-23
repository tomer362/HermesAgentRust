use crate::registry::ProviderProfile;

/// Google Vertex AI (native Gemini generateContent on aiplatform, OAuth bearer or API key).
pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "vertex",
    display_name: Some("Google Vertex AI"),
    aliases: &["google-vertex", "vertex-ai", "gcp-vertex", "vertexai"],
    route_as: None,
    base_url: "https://aiplatform.googleapis.com",
    key_env: "VERTEX_ACCESS_TOKEN",
    aux_base_url_env: None,
    route_base_url_env: Some("VERTEX_BASE_URL"),
};

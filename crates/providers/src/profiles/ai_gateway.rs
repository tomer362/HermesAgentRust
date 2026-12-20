use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "ai-gateway",
    display_name: Some("Vercel AI Gateway"),
    aliases: &["vercel", "vercel-ai-gateway", "ai_gateway", "aigateway"],
    route_as: None,
    base_url: "https://ai-gateway.vercel.sh/v1",
    key_env: "AI_GATEWAY_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: None,
};

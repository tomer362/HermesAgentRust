use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "zai",
    display_name: Some("Z.AI / GLM"),
    aliases: &["glm", "z-ai", "z.ai", "zhipu"],
    route_as: None,
    base_url: "https://api.z.ai/api/paas/v4",
    key_env: "GLM_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("GLM_BASE_URL"),
};

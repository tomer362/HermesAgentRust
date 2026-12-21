use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "alibaba-token-plan",
    display_name: Some("Alibaba Cloud (Token Plan)"),
    aliases: &["dashscope-token-plan"],
    route_as: None,
    base_url: "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1",
    key_env: "ALIBABA_TOKEN_PLAN_API_KEY",
    aux_base_url_env: Some("ALIBABA_TOKEN_PLAN_BASE_URL"),
    route_base_url_env: Some("ALIBABA_TOKEN_PLAN_BASE_URL"),
};

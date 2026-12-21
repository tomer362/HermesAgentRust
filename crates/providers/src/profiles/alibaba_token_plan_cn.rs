use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "alibaba-token-plan-cn",
    display_name: Some("Alibaba Cloud (Token Plan, China)"),
    aliases: &["dashscope-token-plan-cn"],
    route_as: None,
    base_url: "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
    key_env: "ALIBABA_TOKEN_PLAN_CN_API_KEY",
    aux_base_url_env: Some("ALIBABA_TOKEN_PLAN_CN_BASE_URL"),
    route_base_url_env: Some("ALIBABA_TOKEN_PLAN_CN_BASE_URL"),
};

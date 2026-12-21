use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "alibaba-coding-plan-cn",
    display_name: Some("Alibaba Cloud (Coding Plan, China)"),
    aliases: &["alibaba-coding-cn", "dashscope-coding-cn"],
    route_as: None,
    base_url: "https://coding.dashscope.aliyuncs.com/v1",
    key_env: "ALIBABA_CODING_PLAN_CN_API_KEY",
    aux_base_url_env: Some("ALIBABA_CODING_PLAN_CN_BASE_URL"),
    route_base_url_env: Some("ALIBABA_CODING_PLAN_CN_BASE_URL"),
};

use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "alibaba-coding-plan",
    display_name: Some("Alibaba Cloud (Coding Plan)"),
    aliases: &["alibaba-coding", "dashscope-coding"],
    route_as: None,
    base_url: "https://coding-intl.dashscope.aliyuncs.com/v1",
    key_env: "ALIBABA_CODING_PLAN_API_KEY",
    aux_base_url_env: Some("ALIBABA_CODING_PLAN_BASE_URL"),
    route_base_url_env: Some("ALIBABA_CODING_PLAN_BASE_URL"),
};

use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "alibaba",
    display_name: Some("Qwen Cloud"),
    aliases: &["dashscope", "alibaba-cloud", "qwen-dashscope", "aliyun"],
    route_as: None,
    base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
    key_env: "DASHSCOPE_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("DASHSCOPE_BASE_URL"),
};

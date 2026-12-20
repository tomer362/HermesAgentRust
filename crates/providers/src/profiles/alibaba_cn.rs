use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "alibaba-cn",
    display_name: None,
    aliases: &["dashscope-cn", "alibaba-cloud-cn"],
    route_as: None,
    base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
    key_env: "DASHSCOPE_API_KEY",
    aux_base_url_env: Some("DASHSCOPE_CN_BASE_URL"),
    route_base_url_env: Some("DASHSCOPE_CN_BASE_URL"),
};

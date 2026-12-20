use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "stepfun",
    display_name: Some("StepFun Step Plan"),
    aliases: &["step", "stepfun-coding-plan"],
    route_as: None,
    base_url: "https://api.stepfun.ai/step_plan/v1",
    key_env: "STEPFUN_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("STEPFUN_BASE_URL"),
};

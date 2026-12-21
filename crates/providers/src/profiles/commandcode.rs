use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "commandcode",
    display_name: Some("CommandCode"),
    aliases: &["commandcode-chat"],
    route_as: None,
    base_url: "https://api.commandcode.ai/provider/v1",
    key_env: "COMMANDCODE_API_KEY",
    aux_base_url_env: Some("COMMANDCODE_BASE_URL"),
    route_base_url_env: Some("COMMANDCODE_BASE_URL"),
};

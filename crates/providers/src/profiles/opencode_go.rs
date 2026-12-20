use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "opencode-go",
    display_name: Some("OpenCode Go"),
    aliases: &["opencode_go", "go", "opencode-go-sub"],
    route_as: None,
    base_url: "https://opencode.ai/zen/go/v1",
    key_env: "OPENCODE_GO_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("OPENCODE_GO_BASE_URL"),
};

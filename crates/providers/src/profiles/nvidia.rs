use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "nvidia",
    display_name: Some("NVIDIA NIM"),
    aliases: &["nvidia-nim", "nim", "build-nvidia", "nemotron"],
    route_as: None,
    base_url: "https://integrate.api.nvidia.com/v1",
    key_env: "NVIDIA_API_KEY",
    aux_base_url_env: None,
    route_base_url_env: Some("NVIDIA_BASE_URL"),
};

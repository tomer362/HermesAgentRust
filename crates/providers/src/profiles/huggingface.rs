use crate::registry::ProviderProfile;

pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "huggingface",
    display_name: Some("Hugging Face"),
    aliases: &["hf", "hugging-face", "huggingface-hub"],
    route_as: None,
    base_url: "https://router.huggingface.co/v1",
    key_env: "HF_TOKEN",
    aux_base_url_env: None,
    route_base_url_env: Some("HF_BASE_URL"),
};

use crate::registry::ProviderProfile;

/// Microsoft Foundry / Azure OpenAI (user-supplied per-resource endpoint).
pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "azure-foundry",
    display_name: Some("Azure Foundry"),
    aliases: &["azure", "azure-ai-foundry", "azure-ai"],
    route_as: None,
    base_url: "",
    key_env: "AZURE_FOUNDRY_API_KEY",
    aux_base_url_env: Some("AZURE_FOUNDRY_BASE_URL"),
    route_base_url_env: Some("AZURE_FOUNDRY_BASE_URL"),
};

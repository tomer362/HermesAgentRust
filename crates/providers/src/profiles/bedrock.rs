use crate::registry::ProviderProfile;

/// AWS Bedrock (native Converse API with SigV4 IAM or Bedrock API-key bearer auth).
pub static PROFILE: ProviderProfile = ProviderProfile {
    name: "bedrock",
    display_name: Some("AWS Bedrock"),
    aliases: &["aws", "aws-bedrock", "amazon-bedrock", "amazon"],
    route_as: None,
    base_url: "https://bedrock-runtime.us-east-1.amazonaws.com",
    key_env: "AWS_BEARER_TOKEN_BEDROCK",
    aux_base_url_env: None,
    route_base_url_env: Some("BEDROCK_BASE_URL"),
};

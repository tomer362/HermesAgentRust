use anyhow::Result;

use crate::api_mode::ApiMode;
use crate::model::{Bedrock, ChatModel};
use crate::registry::{Build, Transport};

pub struct BedrockConverse;

impl Transport for BedrockConverse {
    fn mode(&self) -> ApiMode {
        ApiMode::BedrockConverse
    }

    fn build(&self, args: Build<'_>) -> Result<ChatModel> {
        let mut inner = Bedrock::with_system_prompt(
            args.base_url,
            args.model,
            args.stream,
            args.definitions,
            args.system_prompt,
        )?
        .with_reasoning(args.reasoning)
        .with_provider(args.provider.map(str::to_owned));
        let headers = crate::request_policy::default_headers(args.provider, args.base_url);
        if !headers.is_empty() {
            inner = inner.with_extra_headers(&headers)?;
        }
        Ok(ChatModel::Bedrock(inner))
    }

    fn plain(
        &self,
        base_url: &str,
        model: String,
        definitions: Vec<serde_json::Value>,
        system_prompt: Option<String>,
    ) -> Result<ChatModel> {
        Ok(ChatModel::Bedrock(Bedrock::with_system_prompt(
            base_url,
            model,
            false,
            definitions,
            system_prompt,
        )?))
    }

    fn with_key(&self, model: ChatModel, key: String) -> Result<ChatModel> {
        Ok(match model {
            ChatModel::Bedrock(inner) => ChatModel::Bedrock(inner.with_api_key(key)),
            other => other,
        })
    }

    fn with_headers(&self, model: ChatModel, headers: &[(String, String)]) -> Result<ChatModel> {
        Ok(match model {
            ChatModel::Bedrock(inner) => ChatModel::Bedrock(inner.with_extra_headers(headers)?),
            other => other,
        })
    }
}

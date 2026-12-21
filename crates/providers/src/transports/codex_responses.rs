use anyhow::Result;

use crate::api_mode::ApiMode;
use crate::model::{ChatModel, Responses};
use crate::registry::{Build, Transport};

pub struct CodexResponses;

impl Transport for CodexResponses {
    fn mode(&self) -> ApiMode {
        ApiMode::CodexResponses
    }

    fn build(&self, args: Build<'_>) -> Result<ChatModel> {
        let mut inner = Responses::with_system_prompt(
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
        Ok(ChatModel::Responses(inner))
    }

    fn plain(
        &self,
        base_url: &str,
        model: String,
        definitions: Vec<serde_json::Value>,
        system_prompt: Option<String>,
    ) -> Result<ChatModel> {
        Ok(ChatModel::Responses(Responses::with_system_prompt(
            base_url,
            model,
            false,
            definitions,
            system_prompt,
        )?))
    }

    fn with_key(&self, model: ChatModel, key: String) -> Result<ChatModel> {
        Ok(match model {
            ChatModel::Responses(inner) => ChatModel::Responses(inner.with_api_key(key)),
            other => other,
        })
    }

    fn with_headers(&self, model: ChatModel, headers: &[(String, String)]) -> Result<ChatModel> {
        Ok(match model {
            ChatModel::Responses(inner) => ChatModel::Responses(inner.with_extra_headers(headers)?),
            other => other,
        })
    }
}

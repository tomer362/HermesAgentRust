use anyhow::Result;

use crate::api_mode::ApiMode;
use crate::model::{ChatModel, Completions};
use crate::registry::{Build, Transport};

pub struct ChatCompletions;

impl Transport for ChatCompletions {
    fn mode(&self) -> ApiMode {
        ApiMode::ChatCompletions
    }

    fn build(&self, args: Build<'_>) -> Result<ChatModel> {
        Ok(ChatModel::Completions(
            Completions::with_system_prompt(
                args.base_url,
                args.model,
                args.stream,
                args.definitions,
                args.system_prompt,
            )?
            .with_reasoning(args.reasoning),
        ))
    }

    fn plain(
        &self,
        base_url: &str,
        model: String,
        definitions: Vec<serde_json::Value>,
        system_prompt: Option<String>,
    ) -> Result<ChatModel> {
        Ok(ChatModel::Completions(Completions::with_system_prompt(
            base_url,
            model,
            false,
            definitions,
            system_prompt,
        )?))
    }

    fn with_key(&self, model: ChatModel, key: String) -> Result<ChatModel> {
        Ok(match model {
            ChatModel::Completions(inner) => ChatModel::Completions(inner.with_api_key(key)),
            other => other,
        })
    }

    fn with_headers(&self, model: ChatModel, headers: &[(String, String)]) -> Result<ChatModel> {
        Ok(match model {
            ChatModel::Completions(inner) => {
                ChatModel::Completions(inner.with_extra_headers(headers)?)
            }
            other => other,
        })
    }
}

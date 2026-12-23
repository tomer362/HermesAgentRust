//! Wire protocols, one per [`crate::ApiMode`]. To add one, create a module exporting a
//! `Transport` and list it in [`ALL`].

use crate::registry::Transport;

mod anthropic_messages;
mod bedrock_converse;
mod chat_completions;
mod codex_responses;
mod gemini_native;

pub static ALL: [&dyn Transport; 5] = [
    &chat_completions::ChatCompletions,
    &anthropic_messages::AnthropicMessages,
    &codex_responses::CodexResponses,
    &bedrock_converse::BedrockConverse,
    &gemini_native::GeminiNative,
];

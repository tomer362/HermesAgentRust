//! Built-in direct providers. To add one, create a module exporting `PROFILE` and list it in
//! [`ALL`].

use crate::registry::ProviderProfile;

mod actual;
mod ai_gateway;
mod alibaba;
mod alibaba_cn;
mod alibaba_coding_plan;
mod alibaba_coding_plan_cn;
mod alibaba_token_plan;
mod alibaba_token_plan_cn;
mod anthropic;
mod arcee;
mod azure_foundry;
mod bedrock;
mod commandcode;
mod commandcode_anthropic;
mod deepinfra;
mod deepseek;
mod fireworks;
mod gemini;
mod gmi;
mod huggingface;
mod kilocode;
mod kimi_coding;
mod kimi_coding_cn;
mod lmstudio;
mod meta_ai;
mod minimax;
mod minimax_cn;
mod nebius_token_factory;
mod nous;
mod novita;
mod nvidia;
mod ollama_cloud;
mod openai;
mod openai_api;
mod opencode_go;
mod opencode_zen;
mod openrouter;
mod qwen_oauth;
mod router;
mod stepfun;
mod tencent_tokenhub;
mod upstage;
mod vertex;
mod xai;
mod xiaomi;
mod zai;

pub static ALL: &[&ProviderProfile] = &[
    &anthropic::PROFILE,
    &openai::PROFILE,
    &openai_api::PROFILE,
    &openrouter::PROFILE,
    &deepseek::PROFILE,
    &fireworks::PROFILE,
    &nvidia::PROFILE,
    &huggingface::PROFILE,
    &ollama_cloud::PROFILE,
    &alibaba::PROFILE,
    &alibaba_cn::PROFILE,
    &alibaba_coding_plan::PROFILE,
    &alibaba_coding_plan_cn::PROFILE,
    &alibaba_token_plan::PROFILE,
    &alibaba_token_plan_cn::PROFILE,
    &zai::PROFILE,
    &minimax::PROFILE,
    &minimax_cn::PROFILE,
    &xiaomi::PROFILE,
    &novita::PROFILE,
    &deepinfra::PROFILE,
    &gmi::PROFILE,
    &stepfun::PROFILE,
    &upstage::PROFILE,
    &arcee::PROFILE,
    &nebius_token_factory::PROFILE,
    &ai_gateway::PROFILE,
    &nous::PROFILE,
    &qwen_oauth::PROFILE,
    &kilocode::PROFILE,
    &opencode_zen::PROFILE,
    &opencode_go::PROFILE,
    &xai::PROFILE,
    &lmstudio::PROFILE,
    &meta_ai::PROFILE,
    &router::PROFILE,
    &actual::PROFILE,
    &commandcode::PROFILE,
    &commandcode_anthropic::PROFILE,
    &kimi_coding::PROFILE,
    &kimi_coding_cn::PROFILE,
    &tencent_tokenhub::PROFILE,
    &gemini::PROFILE,
    &vertex::PROFILE,
    &bedrock::PROFILE,
    &azure_foundry::PROFILE,
];

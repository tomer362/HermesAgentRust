//! Built-in direct providers. To add one, create a module exporting `PROFILE` and list it in
//! [`ALL`].

use crate::registry::ProviderProfile;

mod ai_gateway;
mod alibaba;
mod alibaba_cn;
mod anthropic;
mod arcee;
mod deepinfra;
mod deepseek;
mod fireworks;
mod gmi;
mod huggingface;
mod kilocode;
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
mod upstage;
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
];

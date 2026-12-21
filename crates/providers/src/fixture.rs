use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::Path;

use anyhow::{Context, Result};
use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply};
use hermes_runtime::{AdapterError, Model};
use serde::Deserialize;

#[derive(Deserialize)]
struct Step {
    expected_messages: Option<Vec<Message>>,
    #[serde(default)]
    reply: Option<ModelReply>,
    /// A compaction step: the summary text returned for one summarizer request.
    #[serde(default)]
    summary: Option<String>,
    /// Exact `[system, typed turns..., user]` request this summary step must receive.
    #[serde(default)]
    expected_request: Option<Vec<serde_json::Value>>,
    /// Optional deterministic transport failure for tests (`--fixture` error steps).
    #[serde(default)]
    error: Option<String>,
}

pub struct FixtureModel(VecDeque<Step>);

impl FixtureModel {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).context("open model fixture")?;
        serde_json::from_reader(BufReader::new(file))
            .map(Self)
            .context("parse model fixture")
    }
}

#[async_trait]
impl Model for FixtureModel {
    async fn reply(
        &mut self,
        messages: &[Message],
        _output: &mut hermes_runtime::TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        if self.0.front().is_some_and(|step| step.summary.is_some()) {
            return Err(io::Error::other("model fixture expected a summary request").into());
        }
        let step = self.0.pop_front().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "model fixture ran out of replies",
            )
        })?;
        if let Some(expected) = step.expected_messages
            && expected != messages
        {
            return Err(io::Error::other("transcript differs from model fixture").into());
        }
        if let Some(error) = step.error {
            return Err(io::Error::other(error).into());
        }
        step.reply
            .ok_or_else(|| io::Error::other("model fixture step has no reply").into())
    }

    async fn summarize(&mut self, messages: &[serde_json::Value]) -> Result<String, AdapterError> {
        let Some(step) = self.0.pop_front().filter(|step| step.summary.is_some()) else {
            return Err(io::Error::other("model fixture has no summary step").into());
        };
        if let Some(expected) = step.expected_request
            && expected != messages
        {
            return Err(io::Error::other("summary request differs from model fixture").into());
        }
        Ok(step.summary.unwrap_or_default())
    }
}

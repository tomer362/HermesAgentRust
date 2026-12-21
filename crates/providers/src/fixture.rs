use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply};
use hermes_runtime::{AdapterError, Model};
use serde::Deserialize;

#[derive(Clone, Deserialize)]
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
    /// Optional delay before replying, letting tests exercise cancellation and timeouts.
    #[serde(default)]
    delay_ms: Option<u64>,
}

/// Scripted replies for delegated child models in a fixture object:
///
/// ```json
/// {
///   "steps": [...parent model steps...],
///   "delegation": {"steps": [...default child steps...], "per_task": [[...], [...]]}
/// }
/// ```
///
/// `per_task[task_index]` selects a dedicated script; otherwise every child receives a
/// clone of `steps`.
#[derive(Clone, Deserialize, Default)]
pub struct FixtureDelegation {
    #[serde(default)]
    steps: Vec<Step>,
    #[serde(default)]
    per_task: Vec<Vec<Step>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FixtureDocument {
    Steps(Vec<Step>),
    Full(FixtureFull),
}

#[derive(Deserialize)]
struct FixtureFull {
    #[serde(default)]
    steps: Vec<Step>,
    #[serde(default)]
    delegation: Option<FixtureDelegation>,
}

pub struct FixtureModel {
    steps: VecDeque<Step>,
    delegation: Option<Arc<FixtureDelegation>>,
}

impl FixtureModel {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).context("open model fixture")?;
        let document: FixtureDocument =
            serde_json::from_reader(BufReader::new(file)).context("parse model fixture")?;
        let (steps, delegation) = match document {
            FixtureDocument::Steps(steps) => (steps, None),
            FixtureDocument::Full(full) => (full.steps, full.delegation.map(Arc::new)),
        };
        Ok(Self {
            steps: steps.into(),
            delegation,
        })
    }

    /// The scripted delegation schedule declared by an object fixture.
    pub fn delegation_schedule(&self) -> Option<FixtureDelegation> {
        self.delegation.as_deref().cloned()
    }

    /// Build the scripted child model for `task_index` from a fixture schedule.
    pub fn child_for_task(
        schedule: &FixtureDelegation,
        task_index: usize,
    ) -> std::result::Result<Self, String> {
        let steps = match schedule.per_task.get(task_index) {
            Some(steps) => steps.clone(),
            None if task_index < schedule.per_task.len() => schedule.per_task[task_index].clone(),
            None => schedule.steps.clone(),
        };
        Ok(Self {
            steps: steps.into(),
            delegation: None,
        })
    }
}

#[async_trait]
impl Model for FixtureModel {
    async fn reply(
        &mut self,
        messages: &[Message],
        _output: &mut hermes_runtime::TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        if self
            .steps
            .front()
            .is_some_and(|step| step.summary.is_some())
        {
            return Err(io::Error::other("model fixture expected a summary request").into());
        }
        let step = self.steps.pop_front().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "model fixture ran out of replies",
            )
        })?;
        if let Some(delay_ms) = step.delay_ms {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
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
        let Some(step) = self.steps.pop_front().filter(|step| step.summary.is_some()) else {
            return Err(io::Error::other("model fixture has no summary step").into());
        };
        if let Some(delay_ms) = step.delay_ms {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        if let Some(expected) = step.expected_request
            && expected != messages
        {
            return Err(io::Error::other("summary request differs from model fixture").into());
        }
        Ok(step.summary.unwrap_or_default())
    }
}

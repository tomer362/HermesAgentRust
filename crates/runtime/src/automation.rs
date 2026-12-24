//! Idle-boundary wakeup selection for goal barriers, `/loop` ticks and heartbeats.
//!
//! Mirrors the shared rules of upstream `hermes_cli/cli_loops_mixin.py`
//! (`_maybe_resume_parked_goal`, `_maybe_fire_loop_tick`, heartbeat watchdog) and
//! `tui_gateway/session_notifications.py`: an active, unparked goal owns the idle boundary and
//! defers loop/heartbeat wakeups; a parked goal resumes as soon as its barrier lifts; otherwise
//! the first due loop or heartbeat fires. The clock, store and process probes are injectable.

use std::sync::Arc;

use crate::clock::Clock;
use crate::goal::{GoalManager, GoalProbes};
use crate::heartbeat::HeartbeatManager;
use crate::loops::{LoopConfig, LoopManager};
use crate::state_meta::StateMetaStore;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdleWakeKind {
    GoalBarrierLifted,
    Loop,
    Heartbeat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdleWake {
    pub kind: IdleWakeKind,
    pub prompt: String,
    /// Fired tick count for loop/heartbeat notices (loop `ticks_fired` / heartbeat `fire_count`).
    pub count: Option<u64>,
}

pub struct AutomationDriver {
    session_id: String,
    store: Arc<dyn StateMetaStore>,
    clock: Arc<dyn Clock>,
    probes: Arc<dyn GoalProbes>,
    loop_config: LoopConfig,
}

impl AutomationDriver {
    pub fn new(
        session_id: impl Into<String>,
        store: Arc<dyn StateMetaStore>,
        clock: Arc<dyn Clock>,
        probes: Arc<dyn GoalProbes>,
        loop_config: LoopConfig,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            store,
            clock,
            probes,
            loop_config,
        }
    }

    /// Claim at most one idle wakeup. The manager that claims (loop tick / heartbeat fire) persists
    /// the claim before the caller starts the turn, so overlapping polls coalesce.
    pub fn poll_idle(&mut self) -> Option<IdleWake> {
        if self.session_id.is_empty() {
            return None;
        }
        let mut goal = GoalManager::new(
            &self.session_id,
            Arc::clone(&self.store),
            Arc::clone(&self.clock),
            Arc::clone(&self.probes),
        );
        if let Some(prompt) = goal.take_parked_resume() {
            return Some(IdleWake {
                kind: IdleWakeKind::GoalBarrierLifted,
                prompt,
                count: None,
            });
        }
        let goal_blocks = goal.is_active() && goal.blocks_idle_wakeup();

        let mut loop_mgr = LoopManager::with_config(
            &self.session_id,
            Arc::clone(&self.store),
            Arc::clone(&self.clock),
            self.loop_config.clone(),
        );
        if !goal_blocks
            && loop_mgr.is_due(None)
            && let Some(prompt) = loop_mgr.fire_tick()
        {
            let count = loop_mgr.state().map(|state| state.ticks_fired as u64);
            return Some(IdleWake {
                kind: IdleWakeKind::Loop,
                prompt,
                count,
            });
        }

        if !goal_blocks {
            let mut heartbeat = HeartbeatManager::new(
                &self.session_id,
                Arc::clone(&self.store),
                Arc::clone(&self.clock),
            );
            if heartbeat.is_active()
                && let Some(prompt) = heartbeat.due_prompt(None)
            {
                let count = heartbeat.state().map(|state| state.fire_count);
                return Some(IdleWake {
                    kind: IdleWakeKind::Heartbeat,
                    prompt,
                    count,
                });
            }
        }
        None
    }
}

/// Convenience constructor + one poll for callers that hold managers transiently.
pub fn poll_idle(
    session_id: &str,
    store: Arc<dyn StateMetaStore>,
    clock: Arc<dyn Clock>,
    probes: Arc<dyn GoalProbes>,
    loop_config: LoopConfig,
) -> Option<IdleWake> {
    AutomationDriver::new(session_id, store, clock, probes, loop_config).poll_idle()
}

/// Upstream `goal_blocks_loop_tick`: active, unparked goals defer loop/heartbeat idle wakeups.
pub fn goal_blocks_idle_wakeup(
    session_id: &str,
    store: Arc<dyn StateMetaStore>,
    clock: Arc<dyn Clock>,
    probes: Arc<dyn GoalProbes>,
) -> bool {
    let mut goal = GoalManager::new(session_id, store, clock, probes);
    goal.is_active() && goal.blocks_idle_wakeup()
}

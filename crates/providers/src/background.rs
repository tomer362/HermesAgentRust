//! Injectable background-worker seam for bounded cache refresh/warming work.
//!
//! Hot paths (model picker reads, dashboard model options, usage summaries) serve cached data
//! and hand slow refreshes to a worker. Production uses [`ThreadWorker`]; tests inject a
//! deterministic worker that queues closures and runs them explicitly (no sleeps).

use std::sync::Mutex;

/// Spawn a named, fire-and-forget task. Returns `false` when the task could not be started so
/// callers can release any in-flight marker they claimed.
pub trait BackgroundWorker: Send + Sync {
    fn spawn(&self, name: &str, task: Box<dyn FnOnce() + Send + 'static>) -> bool;
}

/// Default worker: one detached, named OS thread per refresh.
#[derive(Clone, Copy, Debug, Default)]
pub struct ThreadWorker;

impl BackgroundWorker for ThreadWorker {
    fn spawn(&self, name: &str, task: Box<dyn FnOnce() + Send + 'static>) -> bool {
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(task)
            .is_ok()
    }
}

/// Deterministic worker used by unit/integration tests: tasks are queued and only run when
/// [`ManualWorker::run_pending`] is called. Queue state is shared across clones.
type ManualTask = (String, Box<dyn FnOnce() + Send + 'static>);

#[derive(Clone, Default)]
pub struct ManualWorker {
    tasks: std::sync::Arc<Mutex<Vec<ManualTask>>>,
}

impl ManualWorker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of queued tasks not yet run.
    pub fn pending(&self) -> usize {
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Names of queued tasks in spawn order.
    pub fn pending_names(&self) -> Vec<String> {
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Run every queued task (and any tasks spawned while running) in spawn order.
    pub fn run_pending(&self) -> usize {
        let mut ran = 0usize;
        loop {
            let next = {
                let mut tasks = self
                    .tasks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if tasks.is_empty() {
                    None
                } else {
                    Some(tasks.remove(0))
                }
            };
            let Some((_, task)) = next else {
                break;
            };
            ran += 1;
            task();
        }
        ran
    }
}

impl BackgroundWorker for ManualWorker {
    fn spawn(&self, name: &str, task: Box<dyn FnOnce() + Send + 'static>) -> bool {
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((name.to_owned(), task));
        true
    }
}

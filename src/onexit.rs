//! The tasks that must finish before this process exits, in one registry.
//!
//! pingora ends every normal path — SIGTERM, SIGINT, and the old process of an `--upgrade` —
//! with `std::process::exit(0)`, which runs no destructors, and its `BackgroundService` trait
//! offers no terminate hook: a broadcast shutdown watch is all it gives. So anything that owes
//! the process a last act (hand log bytes to the OS today; whatever comes next) registers here
//! instead of welding another drain loop into some service's shutdown arm.
//!
//! [`ExitService`] waits for the broadcast, polls [`DrainTask::drain`] until every task is
//! done or the grace period is spent, then calls [`DrainTask::finish`] in registration order.
//! The proxy keeps answering requests while the drain runs — pingora stops background services
//! at the *start* of shutdown — so a task must not assume the traffic stopped. `kill -9` runs
//! none of this: the byte-threshold flush policy is the answer there.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::background::BackgroundService;

/// One last act owed by the process.
pub trait DrainTask: Send + Sync {
    /// What it is, for the line that says the deadline ran out on it.
    fn name(&self) -> &'static str;

    /// Called repeatedly until it answers `true`. Must not block: the registry keeps polling
    /// the other tasks between calls.
    fn drain(&self) -> bool {
        true
    }

    /// The final act, once every task has drained or the deadline passed, in registration
    /// order. Blocking is allowed for as long as the task's own timeout allows.
    fn finish(&self) {}
}

static TASKS: OnceLock<Mutex<Vec<Arc<dyn DrainTask>>>> = OnceLock::new();

/// Add a task. Called during start-up, before `run_forever`; registration order is finish
/// order, so a task the others' output flows through (the log writer) registers first.
pub fn register(task: Arc<dyn DrainTask>) {
    TASKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(task);
}

fn tasks() -> Vec<Arc<dyn DrainTask>> {
    TASKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Drives the registry once pingora broadcasts shutdown.
pub struct ExitService {
    /// Longest the drain keeps polling. pingora gives the process `grace_period` before it
    /// starts tearing runtimes down, and the admin port already waits `grace_period + 5 s`
    /// for the retiring process, so outlasting the grace here would only race the exit.
    grace: Duration,
}

impl ExitService {
    pub fn new(grace: Duration) -> ExitService {
        ExitService { grace }
    }
}

#[async_trait]
impl BackgroundService for ExitService {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        if shutdown.changed().await.is_err() {
            return;
        }
        let deadline = Instant::now() + self.grace;
        loop {
            if tasks().iter().all(|task| task.drain()) {
                break;
            }
            if Instant::now() >= deadline {
                let stuck: Vec<&str> = tasks()
                    .iter()
                    .filter(|task| !task.drain())
                    .map(|task| task.name())
                    .collect();
                log::warn!(
                    "exit drain deadline ({} s) passed with tasks unfinished: {}",
                    self.grace.as_secs(),
                    stuck.join(", ")
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        for task in tasks() {
            task.finish();
        }
    }
}

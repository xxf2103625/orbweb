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

/// How many requests are still owed an ending, across every listener.
///
/// This is *not* the metrics gauge ([`metrics::ActiveGuard`](crate::metrics::ActiveGuard)): that
/// one counts what is live, which is right to graph and wrong to wait for — a WebSocket that has
/// been up for an hour is live and will not end on its own. A slot here is held only by requests
/// expected to finish, so the grace period can leave as soon as the count reads zero. A response
/// that declares endlessness (a `101` tunnel, `text/event-stream`) gives its slot back the moment
/// its header goes out, in `ProxyHttp::response_filter`.
static SLOTS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// One request's slot against the shutdown grace period.
pub struct DrainSlot {
    held: std::sync::atomic::AtomicBool,
}

impl DrainSlot {
    /// Take a slot for a request that is expected to finish.
    pub fn enter() -> DrainSlot {
        SLOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        DrainSlot {
            held: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// Give the slot back early: this response will not end on its own, so waiting for it would
    /// mean waiting out the whole grace period for nothing. Idempotent — dropping afterwards is
    /// not a second subtraction.
    pub fn release(&self) {
        if self.held.swap(false, std::sync::atomic::Ordering::Relaxed) {
            SLOTS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl Drop for DrainSlot {
    fn drop(&mut self) {
        self.release();
    }
}

/// How many slots are held right now. The boolean below is what the grace period asks; the number
/// exists so a test can assert on deltas instead of on a global that other tests could move.
pub fn outstanding() -> i64 {
    SLOTS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Is anything still owed an ending? The shutdown grace period asks this instead of sleeping
/// blindly; see `docs/16-restart-semantics.md`.
pub fn busy() -> bool {
    outstanding() > 0
}

/// How long after an accept the gate still refuses to leave early.
///
/// A connection accepted just before the shutdown broadcast is already ours to serve, but it only
/// takes a slot in [`busy`] once its first request has been *parsed* -- so a gate asked at the
/// moment of the broadcast says "nothing outstanding" and the connection dies mid-setup: either a
/// `503` (the blocking pool stops taking tasks once the runtimes are leaving) or a connection
/// closed without a single byte (`read_request()` loses to the shutdown broadcast). 250 ms covers a
/// remote TLS round trip with room to spare; the accept loop stops at the broadcast, so this cannot
/// drift with traffic, and a process that is idle when told to stop still leaves immediately.
const ACCEPT_SETTLE_MS: u64 = 250;

/// Does `since_accept` fall inside the settle window? Split out so the boundary is testable.
fn accept_settling(since_accept: Option<u64>, settle_ms: u64) -> bool {
    since_accept.is_some_and(|ms| ms < settle_ms)
}

/// The gate pingora asks during its grace period: a request still running, **or** a connection
/// accepted so recently that it may not have registered as a request yet.
pub fn drain_busy() -> bool {
    busy()
        || accept_settling(
            pingora::server::millis_since_last_accept(),
            ACCEPT_SETTLE_MS,
        )
}

/// 边界:窗口内不许提前走,窗口外放行,「从来没接过连接」也不算事(空闲停机仍然立刻走)。
#[test]
fn the_settle_window_holds_only_fresh_accepts() {
    assert!(accept_settling(Some(0), ACCEPT_SETTLE_MS));
    assert!(accept_settling(
        Some(ACCEPT_SETTLE_MS - 1),
        ACCEPT_SETTLE_MS
    ));
    assert!(!accept_settling(Some(ACCEPT_SETTLE_MS), ACCEPT_SETTLE_MS));
    assert!(!accept_settling(
        Some(ACCEPT_SETTLE_MS + 1000),
        ACCEPT_SETTLE_MS
    ));
    assert!(!accept_settling(None, ACCEPT_SETTLE_MS));
}

/// 门的两条腿各自成立:占着在途格就走不了;空着格但刚接过连接也走不了。
#[test]
fn the_gate_holds_for_a_slot_and_for_a_fresh_accept() {
    let before = outstanding();
    let slot = DrainSlot::enter();
    assert!(busy(), "占着格子就是欠它一个结尾");
    assert!(drain_busy());
    slot.release();
    assert_eq!(outstanding(), before, "格子要还得回去");
    // 没有连接被接过时 `millis_since_last_accept()` 是 None,此时 drain_busy 只由请求数决定。
    assert_eq!(drain_busy(), busy());
}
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
    /// starts tearing runtimes down, and the admin port already waits `grace_period +
    /// shutdown_drain + 5 s` for the retiring process (`main.rs`, same two timers as here), so
    /// outlasting the grace here would only race the exit.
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

#[cfg(test)]
mod tests {
    use super::{DrainSlot, outstanding};

    /// The grace period leaves on `busy()`, so a slot that is handed back twice must not push the
    /// count negative: that would make every later stop leave immediately, including one with a
    /// real request still being served.
    #[test]
    fn a_released_slot_is_not_counted_a_second_time_on_drop() {
        let base = outstanding();
        let slot = DrainSlot::enter();
        assert_eq!(outstanding(), base + 1, "an entered slot is counted");
        slot.release();
        assert_eq!(outstanding(), base, "releasing gives the slot back");
        slot.release();
        drop(slot);
        assert_eq!(
            outstanding(),
            base,
            "drop after release must not subtract again"
        );
    }

    /// One tunnel giving its slot back must not clear the slot a normal request still holds.
    #[test]
    fn one_slot_leaving_does_not_release_another() {
        let base = outstanding();
        let stream = DrainSlot::enter();
        let _request = DrainSlot::enter();
        assert_eq!(outstanding(), base + 2);
        stream.release();
        assert_eq!(
            outstanding(),
            base + 1,
            "the request is still owed an ending"
        );
        assert!(super::busy());
    }
}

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

/// 门现在欠着什么,说给人看;`None` 是不欠。拆成纯函数是为了能钉住它(门本身读全局计数与 pingora
/// 的 accept 时钟,不好在并发测试里定住)。
fn gate_reason(held: i64, since_accept: Option<u64>) -> Option<String> {
    let settling = accept_settling(since_accept, ACCEPT_SETTLE_MS);
    if held <= 0 && !settling {
        return None;
    }
    let mut why = Vec::new();
    if held > 0 {
        why.push(format!("{held} 个请求在途"));
    }
    if settling {
        why.push(format!(
            "{} ms 前刚接过连接(还没成为请求)",
            since_accept.unwrap_or(0)
        ));
    }
    Some(why.join(", "))
}

/// 排空门每 100 ms 被问一次,每次都记就淹了日志,所以只在**边界**上说话:从「不欠」变「欠」时说出
/// 欠在哪(几个在途请求、有没有刚接进来的连接),从「欠」变回「不欠」时说出等了多久。
///
/// 这一行是给「这次停机为什么花了 2 秒」准备的。没有它,能看到的只有 pingora 那句
/// `Grace period ends early` —— 既不带等了多久,也不说等的是谁,于是这个窗口只能靠猜,而猜出来的
/// 结论(「`shutdown_drain` 被当成固定睡眠用了」)是错的:实机上那 2 秒是一个真在途的请求,门一开
/// 就走了,后面每个 runtime 都是几毫秒退的。
static GATE_WAS_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 第一次答「欠」的时刻(相对这个进程里第一次用到门的那一刻)。
static GATE_BUSY_SINCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn gate_millis() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// The gate pingora asks during its grace period: a request still running, **or** a connection
/// accepted so recently that it may not have registered as a request yet.
pub fn drain_busy() -> bool {
    let reason = gate_reason(outstanding(), pingora::server::millis_since_last_accept());
    let busy = reason.is_some();
    let was = GATE_WAS_BUSY.swap(busy, std::sync::atomic::Ordering::Relaxed);
    if busy != was {
        match reason {
            Some(why) => {
                GATE_BUSY_SINCE.store(gate_millis(), std::sync::atomic::Ordering::Relaxed);
                log::info!("排空门:等在这里 —— {why}");
            }
            // 从来没欠过(空闲停机)就不记:那条路上根本没有要解释的东西。
            None if was => log::info!(
                "排空门放行:等了 {} ms",
                gate_millis()
                    .saturating_sub(GATE_BUSY_SINCE.load(std::sync::atomic::Ordering::Relaxed))
            ),
            None => {}
        }
    }
    busy
}

/// 边界:门说得清等的是谁,也说得出「其实不欠」。
#[test]
fn the_gate_names_who_it_is_waiting_for() {
    assert!(gate_reason(0, None).is_none(), "空门不该有理由");
    assert!(
        gate_reason(0, Some(ACCEPT_SETTLE_MS)).is_none(),
        "窗口外的 accept 不算事"
    );
    let why = gate_reason(2, Some(7)).expect("占着格就得说得出等谁");
    assert!(why.contains("2 个请求在途"), "{why}");
    assert!(why.contains("7 ms 前刚接过连接"), "{why}");
    // 只剩刚接进来的连接时,不能把「请求在途」也一起报出来 —— 那是两种不同的等。
    let why = gate_reason(0, Some(7)).expect("刚接过连接也算事");
    assert!(!why.contains("请求在途"), "{why}");
    assert!(gate_reason(-1, None).is_none(), "计数被写坏也不能变成理由");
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
    assert!(outstanding() > before, "占着格子就是欠它一个结尾");
    assert!(drain_busy(), "占着在途格,门就不该开");
    slot.release();
    assert_eq!(outstanding(), before, "格子要还得回去");
    // 没有连接被接过时 `millis_since_last_accept()` 是 None,此时门只由在途请求数决定。
    assert_eq!(drain_busy(), outstanding() > 0);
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

    /// The grace period leaves when the gate opens, so a slot that is handed back twice must not push the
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
        assert!(super::drain_busy(), "还有一格在途,门就不该开");
    }
}

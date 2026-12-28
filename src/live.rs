//! The last lines this process wrote, kept for `GET /logs` and `GET /logs/stream`.
//!
//! A file alone cannot answer the two questions a log page asks. Where does a line live when the
//! access log has no `file` (it goes to stderr, as does the whole error log of a foreground
//! start)? And how does a browser see the next line without asking for it every second? So every
//! line that goes out also goes into a small ring here, and a broadcast channel tells whoever is
//! watching — push, no polling, and no dependency on a path being configured.
//!
//! What is deliberately *not* here:
//!
//! - Lines written before this process started. The file has those, and `tail -f` is still the
//!   answer for real history; the ring is bounded on purpose so a busy site cannot grow it.
//! - Lines a predecessor wrote during a zero-downtime upgrade. The old process owns its own ring
//!   and is on its way out, so a stream that was open across the handover starts seeing the new
//!   process's lines and says so with a gap (`docs/07-admin-api.md`).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use tokio::sync::broadcast;

/// An access-log line — wherever it is written to.
pub const ACCESS: &str = "access";
/// An error-log line, which includes a `slow` line: that is what the error log holds.
pub const ERROR: &str = "error";

/// Lines kept per kind. A log page shows a few screens; more than this is a file's job.
pub const CAPACITY: usize = 500;
/// Byte ceiling per kind, so `CAPACITY` cannot be reached by 500 very long lines.
const BYTE_LIMIT: usize = 1024 * 1024;
/// A line longer than this is truncated for the stream (the file keeps it whole).
const LINE_LIMIT: usize = 8 * 1024;
/// Broadcast queue. A viewer that stops reading loses its place rather than slowing the log:
/// `send` fails with `Lagged` and the stream reports a gap.
const QUEUE: usize = 1024;

/// One line, with the number the stream hands out as an SSE event id.
#[derive(Debug)]
pub struct Line {
    pub seq: u64,
    pub kind: &'static str,
    pub text: String,
}

/// Every line the process has published, in order, across both kinds: a stream that carries both
/// has to be able to say which lines it skipped.
static SEQ: AtomicU64 = AtomicU64::new(1);
static BUS: LazyLock<broadcast::Sender<Arc<Line>>> = LazyLock::new(|| broadcast::channel(QUEUE).0);
static GENERATION: LazyLock<String> = LazyLock::new(|| {
    let mut bytes = [0u8; 16];
    openssl::rand::rand_bytes(&mut bytes).expect("randomness for log stream generation");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
});

/// Process-unique generation for SSE cursors.
pub(crate) fn generation() -> &'static str {
    GENERATION.as_str()
}

pub(crate) fn current_sequence() -> u64 {
    let _rings = RINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    SEQ.load(Ordering::Relaxed).saturating_sub(1)
}

struct Ring {
    lines: VecDeque<Arc<Line>>,
    bytes: usize,
    /// Highest sequence actually evicted, across both kinds' shared sequence space.
    evicted_through: u64,
}

/// One ring per kind, so a busy access log cannot push the error log out of the tail.
static RINGS: LazyLock<Mutex<HashMap<&'static str, Ring>>> = LazyLock::new(Default::default);

/// Whether the two production rings are filled. `set_enabled(false)` is for a process that cannot
/// answer `GET /logs` at all -- no `server.admin`, so no control API and no log page -- where every
/// line pushed in is a mutex, an allocation and a queue push that no reader can ever reach. The
/// access line is one per request, so on a busy proxy that is a lock every request pays for nothing;
/// the error ring is smaller but sits on the same global mutex.
///
/// Test kinds are deliberately not gated: they are how the tests here exercise the ring itself.
static ENABLED: AtomicBool = AtomicBool::new(true);

/// Fill the rings or drop the lines? Called once at start-up from `cmd_run`.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Is a line of this kind worth buffering?
fn gated(kind: &str) -> bool {
    (kind == ACCESS || kind == ERROR) && !ENABLED.load(Ordering::Relaxed)
}

/// Hand a line to the ring and to whoever is watching. Never fails, never blocks: a log line that
/// cannot be buffered is dropped from the stream, not from the log.
pub fn publish(kind: &'static str, text: &str) {
    // The gate first, the copy second: with nobody watching `/logs` — the default — the
    // ring must cost the publishing thread nothing but an atomic load.
    if gated(kind) {
        return;
    }
    publish_owned(kind, text.to_string());
}

/// [`publish`] for a caller that owns the line and is done with it — the access-log path, which
/// has just written the same `String` to a file and has no further use for it. Handing it over
/// saves a copy of every logged line, which is the one allocation the ring would otherwise add to
/// every request.
pub fn publish_owned(kind: &'static str, text: String) {
    if gated(kind) {
        return;
    }
    let text = if text.len() > LINE_LIMIT {
        // Cut on a character boundary: a log line is UTF-8 and the stream is text.
        let mut end = LINE_LIMIT;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &text[..end])
    } else {
        text
    };
    publish_inner(&RINGS, &SEQ, &BUS, kind, text);
}

fn publish_inner(
    rings: &Mutex<HashMap<&'static str, Ring>>,
    seq: &AtomicU64,
    bus: &broadcast::Sender<Arc<Line>>,
    kind: &'static str,
    text: String,
) {
    let bytes = text.len();
    // Allocation of the sequence, insertion and broadcast form one short synchronous transaction.
    // A broadcast send never waits for a receiver, so slow readers cannot hold this lock.
    let mut rings = rings
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let seq = seq.fetch_add(1, Ordering::Relaxed);
    let line = Arc::new(Line { seq, kind, text });
    let ring = rings.entry(kind).or_insert_with(|| Ring {
        lines: VecDeque::new(),
        bytes: 0,
        evicted_through: 0,
    });
    ring.bytes += bytes;
    ring.lines.push_back(Arc::clone(&line));
    while (ring.bytes > BYTE_LIMIT || ring.lines.len() > CAPACITY) && ring.lines.len() > 1 {
        if let Some(old) = ring.lines.pop_front() {
            ring.bytes -= old.text.len();
            ring.evicted_through = old.seq;
        }
    }
    let _ = bus.send(line);
}

/// The newest `want` lines of one kind, oldest first.
pub fn tail(kind: &str, want: usize) -> Vec<Arc<Line>> {
    let rings = RINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(ring) = rings.get(kind) else {
        return Vec::new();
    };
    let skip = ring.lines.len().saturating_sub(want);
    ring.lines.iter().skip(skip).cloned().collect()
}

/// How many lines of this kind are still held.
pub fn held(kind: &str) -> usize {
    let rings = RINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    rings.get(kind).map_or(0, |ring| ring.lines.len())
}

/// What a viewer sees when it asks to resume from a sequence number: the lines still held, and how
/// many had already been dropped when it asked.
pub struct Replay {
    pub lines: Vec<Arc<Line>>,
    pub dropped: u64,
}

/// Snapshot all selected kinds under one lock, after subscribing to the broadcast channel.
/// Taking per-kind snapshots separately can otherwise skip a line across the replay/live seam.
pub(crate) fn snapshot(kinds: &[&str], after: Option<u64>, want: usize) -> Replay {
    let rings = RINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut lines = Vec::new();
    let mut dropped = 0;
    for kind in kinds {
        let Some(ring) = rings.get(kind) else {
            continue;
        };
        match after {
            Some(seq) => {
                dropped += u64::from(ring.evicted_through > seq);
                lines.extend(ring.lines.iter().filter(|line| line.seq > seq).cloned());
            }
            None => {
                let skip = ring.lines.len().saturating_sub(want);
                lines.extend(ring.lines.iter().skip(skip).cloned());
            }
        }
    }
    lines.sort_by_key(|line| line.seq);
    Replay { lines, dropped }
}

/// New lines from now on. A receiver that falls behind the queue gets `Err(Lagged)`, which the
/// stream turns into a gap event rather than a stall.
pub fn subscribe() -> broadcast::Receiver<Arc<Line>> {
    BUS.subscribe()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every test publishes under a kind of its own: the rings are keyed by kind, so nothing one
    // test overflows can be seen by another. The broadcast queue is not keyed that way — one per
    // process, because a stream that carries both kinds has to be able to say which lines it
    // skipped — so whoever subscribes reads its own kind out of the stream.

    /// The next line of `kind` off the stream, skipping what the tests running beside this one
    /// published. `publish` is synchronous, so a line this test wrote is already queued by the time
    /// it asks: `Empty` means it is not coming.
    fn recv_kind(rx: &mut broadcast::Receiver<Arc<Line>>, kind: &str) -> Arc<Line> {
        loop {
            match rx.try_recv() {
                Ok(line) if line.kind == kind => return line,
                Ok(_) => continue,
                // Losing the place to a neighbour's flood is survivable: what matters is the next
                // line of this kind, and one test's output is far smaller than the queue.
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(broadcast::error::TryRecvError::Empty) => {
                    panic!("no line of kind {kind} reached the stream")
                }
                Err(why) => panic!("stream closed: {why}"),
            }
        }
    }

    #[test]
    fn a_published_line_is_held_and_counted() {
        publish("test-held", "one");
        publish("test-held", "two");
        assert_eq!(held("test-held"), 2);
        let last = tail("test-held", 2);
        assert_eq!(last.len(), 2);
        assert_eq!(last[0].text, "one");
        assert_eq!(last[1].text, "two");
        // Sequence numbers rise, so a stream can name the line it stopped at.
        assert!(last[1].seq > last[0].seq);
    }

    #[test]
    fn tail_asks_for_more_than_there_is() {
        publish("test-tail", "only this much");
        let lines = tail("test-tail", 100);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].kind, "test-tail");
    }

    #[test]
    fn the_ring_keeps_the_newest_when_it_overflows() {
        for index in 0..(CAPACITY + 40) {
            publish("test-overflow", &format!("line {index}"));
        }
        let lines = tail("test-overflow", CAPACITY + 40);
        assert_eq!(lines.len(), CAPACITY, "the ring stops at its capacity");
        assert_eq!(
            lines.last().expect("not empty").text,
            format!("line {}", CAPACITY + 39)
        );
        assert_eq!(lines[0].text, "line 40", "the oldest 40 were dropped");
    }

    #[test]
    fn a_long_line_is_truncated_for_the_stream_only() {
        let long = "x".repeat(LINE_LIMIT + 100);
        publish("test-long", &long);
        let held = tail("test-long", 1).remove(0);
        assert!(held.text.ends_with('…'), "a truncated line says so");
        assert_eq!(held.text.chars().count(), LINE_LIMIT + 1);
    }

    #[test]
    fn resuming_gets_whatever_is_left_and_says_what_is_not() {
        for index in 0..CAPACITY {
            publish("test-resume", &format!("early {index}"));
        }
        let after_early = tail("test-resume", 1)[0].seq;
        publish("test-resume", "just now");
        let replay = snapshot(&["test-resume"], Some(after_early), CAPACITY);
        let texts: Vec<&str> = replay.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["just now"]);
        assert_eq!(
            replay.dropped, 0,
            "the viewer's place is still inside the ring"
        );
        // Now push its place out of the ring: the same resume must say lines are gone rather than
        // hand back a list that quietly starts later.
        let newest = CAPACITY + 4;
        for index in 0..=newest {
            publish("test-resume", &format!("late {index}"));
        }
        let replay = snapshot(&["test-resume"], Some(after_early), CAPACITY);
        assert!(
            replay.dropped > 0,
            "the ring forgot lines after {} and said nothing",
            after_early
        );
        assert_eq!(
            replay.lines.last().expect("not empty").text,
            format!("late {newest}"),
            "the newest line is still offered, so the stream is not stuck in the past"
        );
        assert!(
            replay.lines.first().expect("not empty").text != "early 499",
            "the resume starts where the ring starts, not where the viewer left off"
        );
    }

    #[test]
    fn a_subscriber_sees_lines_published_after_it_listened() {
        publish("test-bus", "before");
        let mut rx = subscribe();
        publish("test-bus", "arrives");
        // A line published before subscribing is not queued: that is what the ring is for. It
        // cannot show up here even read by kind — it predates `subscribe()`, and no other test
        // publishes under this kind.
        assert_eq!(recv_kind(&mut rx, "test-bus").text, "arrives");
        publish("test-bus", "later");
        assert_eq!(recv_kind(&mut rx, "test-bus").text, "later");
    }

    /// A process with no control API has no reader for these rings, so the lines are dropped where
    /// nobody can see the cost. Relative counts, because other tests publish access lines beside
    /// this one: what is asserted is that one more line arrives with the ring on and none does with
    /// it off.
    #[test]
    fn lines_are_dropped_when_nothing_can_read_them() {
        let before = held(ACCESS);
        publish(ACCESS, "with the ring on");
        assert_eq!(held(ACCESS), before + 1);

        set_enabled(false);
        publish(ACCESS, "with the ring off");
        assert_eq!(held(ACCESS), before + 1);

        set_enabled(true);
        publish(ACCESS, "on again");
        assert_eq!(held(ACCESS), before + 2);
    }

    #[test]
    fn concurrent_publishers_deliver_in_sequence_order() {
        let rings = Arc::new(Mutex::new(HashMap::new()));
        let sequence = Arc::new(AtomicU64::new(1));
        let (bus, mut receiver) = broadcast::channel(QUEUE);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let threads: Vec<_> = (0..2)
            .map(|thread| {
                let (rings, sequence, bus, barrier) = (
                    rings.clone(),
                    sequence.clone(),
                    bus.clone(),
                    barrier.clone(),
                );
                std::thread::spawn(move || {
                    barrier.wait();
                    for n in 0..100 {
                        publish_inner(
                            &rings,
                            &sequence,
                            &bus,
                            "test-concurrent-order",
                            format!("{thread}-{n}"),
                        );
                    }
                })
            })
            .collect();
        barrier.wait();
        for thread in threads {
            thread.join().unwrap();
        }
        let mut sequences = Vec::new();
        for _ in 0..200 {
            sequences.push(recv_kind(&mut receiver, "test-concurrent-order").seq);
        }
        assert!(sequences.windows(2).all(|pair| pair[0] < pair[1]));
        let held = rings.lock().unwrap();
        assert_eq!(
            sequences,
            held["test-concurrent-order"]
                .lines
                .iter()
                .map(|line| line.seq)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn slow_subscriber_is_not_silently_contiguous() {
        let rings = Mutex::new(HashMap::new());
        let sequence = AtomicU64::new(1);
        let (bus, mut rx) = broadcast::channel(QUEUE);
        for _ in 0..QUEUE + 1 {
            publish_inner(&rings, &sequence, &bus, "test-lagged", "x".to_string());
        }
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
    }

    #[test]
    fn evictions_before_cursor_do_not_report_a_gap() {
        for _ in 0..CAPACITY + 2 {
            publish("test-eviction-before", "x");
        }
        let last = tail("test-eviction-before", 1)[0].seq;
        publish("test-eviction-before", "new");
        assert_eq!(
            snapshot(&["test-eviction-before"], Some(last), CAPACITY).dropped,
            0
        );
    }

    #[test]
    fn one_kind_overflowing_does_not_empty_the_other() {
        publish("test-isolation-error", "keep me");
        for index in 0..(CAPACITY + 10) {
            publish("test-isolation-access", &format!("noise {index}"));
        }
        assert_eq!(tail("test-isolation-error", 10).len(), 1);
    }
}

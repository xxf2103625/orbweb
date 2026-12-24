//! Per-site request-rate and concurrency limiting.
//!
//! One [`Limiters`] value is shared behind an `Arc` by every listener and worker thread, so a
//! bucket keyed by a client address covers all the sites that address touches. Nothing here
//! blocks or awaits: the request path takes one short shard lock ([`RateTable::check`]) or a
//! handful of atomic adds ([`ConcurrencyTable::try_acquire`]).

use std::array;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use pingora_limits::inflight::{Guard, Inflight};

use crate::config::LimitKey;

/// Rate buckets live in this many independently locked maps so that requests for distinct keys
/// do not serialise on one mutex.
const SHARDS: usize = 64;
const _: () = assert!(SHARDS.is_power_of_two());

/// Elapsed time is clamped to this before refilling a bucket: a bucket untouched for a day is
/// full anyway, and the clamp keeps a huge gap from swamping the fractional part of `tokens`.
const MAX_ELAPSED: Duration = Duration::from_secs(24 * 60 * 60);

/// Pick the identity a limit bucket is keyed by.
///
/// `ns` names the *limit*, not the client: the site name, plus the location's path when the
/// location wrote its own `limits`. It is part of the key because two limits are two counters --
/// without it every `key: client_ip` limit in the process, on every site and every location, would
/// spend one shared budget per address, and a strict prefix would quietly drain the site's.
///
/// With [`LimitKey::ClientIp`] and no client address (a listener that did not resolve one), `ns`
/// alone is used so those requests share one bucket per limit rather than one for the whole
/// process.
pub fn limit_key(key: LimitKey, client_ip: Option<IpAddr>, ns: &str) -> String {
    match key {
        LimitKey::ClientIp => match client_ip {
            Some(ip) => format!("{ns}:{ip}"),
            None => ns.to_owned(),
        },
        LimitKey::ServerName => ns.to_owned(),
    }
}

/// Hash `key` down to a shard index.
fn shard_of(key: &str) -> usize {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish() as usize) & (SHARDS - 1)
}

/// A token bucket refilled lazily: it is only recomputed when a request looks at it.
struct Bucket {
    /// Whole tokens available right now; never negative.
    tokens: f64,
    /// Ceiling for `tokens`, from the caller's `burst`.
    burst: f64,
    /// Tokens added per second, kept so `retry_after` can project the wait.
    rate: f64,
    /// When `tokens` was last brought up to date.
    last: Instant,
}

impl Bucket {
    /// `tokens` brought up to date as of `now`, without storing anything.
    fn tokens_at(&self, now: Instant) -> f64 {
        let elapsed = now
            .checked_duration_since(self.last)
            .unwrap_or(Duration::ZERO)
            .min(MAX_ELAPSED);
        (self.tokens + elapsed.as_secs_f64() * self.rate)
            .min(self.burst)
            .max(0.0)
    }
}

/// Token buckets keyed by the string from [`limit_key`].
pub struct RateTable {
    shards: [Mutex<HashMap<String, Bucket>>; SHARDS],
}

impl RateTable {
    /// An empty table.
    pub fn new() -> Self {
        RateTable {
            shards: array::from_fn(|_| Mutex::new(HashMap::new())),
        }
    }

    /// A poisoned limiter must not take the whole proxy down: the maps are only ever mutated
    /// while consistent, so the guarded value is still usable.
    fn lock(&self, shard: usize) -> MutexGuard<'_, HashMap<String, Bucket>> {
        self.shards[shard]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Refill `key` at `rate` tokens/second up to `burst`, then take one token.
    ///
    /// Returns whether the request may proceed. A key seen for the first time starts with a full
    /// `burst`, so `burst` requests go through back to back before the rate kicks in.
    pub fn check(&self, key: &str, rate: u32, burst: u32) -> bool {
        self.check_at(key, rate, burst, Instant::now())
    }

    /// [`RateTable::check`] with the clock handed in, which keeps the idle/elapsed tests exact.
    fn check_at(&self, key: &str, rate: u32, burst: u32, now: Instant) -> bool {
        // `limits.rate` is validated >= 1, but a zero must not divide later on.
        let rate = f64::from(rate.max(1));
        let burst = f64::from(burst.max(1));
        let mut shard = self.lock(shard_of(key));
        let bucket = match shard.get_mut(key) {
            Some(bucket) => {
                bucket.tokens = bucket.tokens_at(now);
                bucket.burst = burst;
                bucket.rate = rate;
                bucket.last = now;
                bucket
            }
            None => shard.entry(key.to_owned()).or_insert(Bucket {
                tokens: burst,
                burst,
                rate,
                last: now,
            }),
        };
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// How long to wait before `key` has its next token, for `Retry-After`.
    ///
    /// `None` when the key is not tracked or already has a whole token; otherwise rounded up to
    /// whole seconds, since `Retry-After` counts seconds.
    pub fn retry_after(&self, key: &str) -> Option<Duration> {
        let shard = self.lock(shard_of(key));
        let bucket = shard.get(key)?;
        let tokens = bucket.tokens_at(Instant::now());
        if tokens >= 1.0 {
            return None;
        }
        let secs = (1.0 - tokens) / bucket.rate;
        Some(Duration::from_secs(secs.ceil().max(1.0) as u64))
    }

    /// Forget buckets that are both idle for longer than `idle` and already back to full,
    /// returning how many went away.
    ///
    /// A scan of every key that ever showed up is cheap but pointless on the request path, so
    /// this is meant for a periodic background task; it stops a stream of distinct client
    /// addresses from growing the table forever.
    ///
    /// Dropping a bucket hands its owner a full one on the next request, which is only honest
    /// once the bucket had time to refill anyway: at `rate: 1, burst: 3600` a ten-minute gap
    /// refills a third of the bucket, and a client pacing one request per 601 s would be
    /// handed a fresh 3600 every cycle — an enforced ceiling of `burst / idle` instead of the
    /// configured rate. So a bucket that still owes refill time is kept, which bounds how long
    /// any entry can live at `burst / rate` seconds.
    pub fn evict_idle(&self, idle: Duration) -> usize {
        let now = Instant::now();
        self.shards
            .iter()
            .map(|shard| {
                let mut shard = shard
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let before = shard.len();
                shard.retain(|_, bucket| {
                    let quiet = match now.checked_duration_since(bucket.last) {
                        Some(quiet) => quiet,
                        // A bucket from a clock that went backwards is not "idle".
                        None => return true,
                    };
                    quiet <= idle || bucket.tokens_at(now) < bucket.burst
                });
                before - shard.len()
            })
            .sum()
    }

    /// Buckets currently tracked. Nothing on the request path reads it; the maintenance
    /// service reports it next to each sweep so a table that keeps growing is visible.
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| {
                shard
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len()
            })
            .sum()
    }

    /// Whether no bucket is tracked yet. Only here to pair with [`RateTable::len`].
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for RateTable {
    fn default() -> Self {
        RateTable::new()
    }
}

/// In-flight cap per key, on top of a count-min sketch.
///
/// The sketch keeps the table bounded no matter how many keys pass through, at the price of
/// exactness. A hash collision with another key can only ever make a request reject early. A
/// request admitted while other threads are mid-rollback can go a request or two over the cap,
/// because the sketch updates its rows one at a time and can read a rollback as a free slot; the
/// count it answers with never exceeds the cap, so the cap is never systematically off.
pub struct ConcurrencyTable {
    inflight: Inflight,
}

/// One in-flight slot. Dropping it hands the slot back.
pub struct Permit {
    _guard: Guard,
    count: usize,
}

impl Permit {
    /// How many requests held a slot for this key when this one was granted, including itself.
    ///
    /// This is the count the cap decision was made on, so it never exceeds the `max` given to
    /// [`ConcurrencyTable::try_acquire`].
    #[allow(dead_code)] // the count a request was admitted at; used by the tests today
    pub fn count(&self) -> usize {
        self.count
    }
}

impl Default for ConcurrencyTable {
    fn default() -> Self {
        ConcurrencyTable::new()
    }
}

impl ConcurrencyTable {
    /// An empty table.
    pub fn new() -> Self {
        ConcurrencyTable {
            inflight: Inflight::new(),
        }
    }

    /// Take a slot for `key` while the count stays at or below `max`.
    ///
    /// The slot is claimed first and rolled back when it would go over the cap, so two requests
    /// racing on the last slot never both proceed: the loser's guard is dropped here, which
    /// decrements the count again before this returns `None`.
    #[must_use = "the slot is released the moment the Permit is dropped"]
    pub fn try_acquire(&self, key: &str, max: usize) -> Option<Permit> {
        let max = isize::try_from(max).unwrap_or(isize::MAX);
        let (guard, count) = self.inflight.incr(key, 1);
        if count > max {
            None
        } else {
            Some(Permit {
                _guard: guard,
                count: usize::try_from(count).unwrap_or(0),
            })
        }
    }
}

/// Both limiters for one orbweb process, shared by every listener.
#[derive(Default)]
pub struct Limiters {
    /// Requests per second.
    pub rate: RateTable,
    /// Requests in flight at the same time.
    pub concurrent: ConcurrencyTable,
}

impl Limiters {
    /// Empty limiters, ready to be shared behind an `Arc`.
    pub fn new() -> Self {
        Limiters::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn limit_key_picks_the_configured_dimension() {
        let ip: IpAddr = "203.0.113.7".parse().expect("test address");
        assert_eq!(
            limit_key(LimitKey::ClientIp, Some(ip), "example.com"),
            "example.com:203.0.113.7"
        );
        assert_eq!(
            limit_key(LimitKey::ServerName, Some(ip), "example.com"),
            "example.com"
        );
        // No client address to key on: fall back to the limit's own name, not to one global bucket.
        assert_eq!(
            limit_key(LimitKey::ClientIp, None, "example.com"),
            "example.com"
        );
        // The whole point of the namespace: the same address on two limits is two buckets.
        assert_ne!(
            limit_key(LimitKey::ClientIp, Some(ip), "example.com"),
            limit_key(LimitKey::ClientIp, Some(ip), "example.com /strict")
        );
    }

    #[test]
    fn rate_allows_a_burst_then_rejects() {
        let table = RateTable::new();
        for _ in 0..3 {
            assert!(table.check("a", 20, 3), "the burst should go through");
        }
        assert!(
            !table.check("a", 20, 3),
            "the fourth request is over the burst"
        );
    }

    #[test]
    fn rate_refills_over_time() {
        let table = RateTable::new();
        assert!(table.check("a", 20, 1));
        assert!(!table.check("a", 20, 1));
        // 20 tokens/s: 120ms is two tokens' worth of slack, so this cannot miss the refill.
        std::thread::sleep(Duration::from_millis(120));
        assert!(table.check("a", 20, 1), "the token should be back");
    }

    #[test]
    fn rate_buckets_are_independent_per_key() {
        let table = RateTable::new();
        assert!(table.check("a", 10, 1));
        assert!(!table.check("a", 10, 1));
        assert!(table.check("b", 10, 1), "another client has its own bucket");
        assert_eq!(table.len(), 2);
    }

    #[test]
    fn rate_clamps_a_huge_gap() {
        let table = RateTable::new();
        let t0 = Instant::now();
        for _ in 0..5 {
            assert!(table.check_at("a", 10, 5, t0));
        }
        assert!(!table.check_at("a", 10, 5, t0));
        // 100 days at 10/s would be 8.6M tokens unclamped; the bucket tops out at its burst.
        let later = t0 + Duration::from_secs(100 * 24 * 60 * 60);
        for _ in 0..5 {
            assert!(table.check_at("a", 10, 5, later));
        }
        assert!(!table.check_at("a", 10, 5, later));
    }

    #[test]
    fn retry_after_only_when_the_bucket_is_exhausted() {
        let table = RateTable::new();
        assert_eq!(
            table.retry_after("nobody"),
            None,
            "untracked keys have nothing to say"
        );
        assert!(table.check("a", 20, 3));
        assert!(table.check("a", 20, 3));
        assert_eq!(
            table.retry_after("a"),
            None,
            "a bucket with a token left is not waiting"
        );
        assert!(table.check("a", 20, 3), "the last banked token");
        assert!(!table.check("a", 20, 3), "the burst is spent");
        // One token at 20/s is 50ms, rounded up to the second the header counts in.
        assert_eq!(
            table
                .retry_after("a")
                .expect("an exhausted bucket must report a wait"),
            Duration::from_secs(1)
        );
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            table.retry_after("a"),
            None,
            "the token came back, so nothing to wait for"
        );
    }

    #[test]
    fn evict_idle_removes_only_stale_buckets() {
        let table = RateTable::new();
        let now = Instant::now();
        // Both keys were exhausted when last touched; one of them a minute ago.
        assert!(table.check_at("fresh", 5, 1, now));
        assert!(table.check_at("stale", 5, 1, now - Duration::from_secs(60)));
        assert_eq!(table.len(), 2);

        assert_eq!(
            table.evict_idle(Duration::from_secs(3600)),
            0,
            "nothing is old yet"
        );
        assert_eq!(table.evict_idle(Duration::from_secs(30)), 1);
        assert_eq!(table.len(), 1);
        // The survivor is the one that was touched now, and it is still out of tokens.
        assert!(table.retry_after("fresh").is_some());
        assert_eq!(table.evict_idle(Duration::from_secs(3600)), 0);
        assert!(!table.is_empty());
    }

    #[test]
    fn concurrency_caps_then_frees_the_slot_on_drop() {
        let table = ConcurrencyTable::new();
        let first = table.try_acquire("a", 2).expect("first slot");
        assert_eq!(first.count(), 1);
        let second = table.try_acquire("a", 2).expect("second slot");
        assert_eq!(second.count(), 2);
        assert!(table.try_acquire("a", 2).is_none(), "the cap is 2");

        drop(second);
        // A slot only comes back if the rejected request gave its claim straight back.
        let third = table.try_acquire("a", 2).expect("the slot came back");
        assert_eq!(third.count(), 2);
        drop(third);
        drop(first);
        assert_eq!(
            table.try_acquire("a", 1).expect("all slots free").count(),
            1
        );
    }

    #[test]
    fn concurrency_never_exceeds_the_cap_across_threads() {
        const THREADS: usize = 8;
        const PER_THREAD: usize = 200;
        const MAX: usize = 4;

        let table = Arc::new(ConcurrencyTable::new());
        // `high` is the high-water mark of the counts the sketch handed back for requests that
        // were let in: the cap is exactly the bound on those. `held` counts the requests that
        // are actually sitting on a slot at the same time, which can only peek past the cap by
        // the handful of claims being rolled back at that instant.
        let high = Arc::new(AtomicUsize::new(0));
        let held = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let rejected = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(std::sync::Barrier::new(THREADS));

        let workers: Vec<_> = (0..THREADS)
            .map(|_| {
                let table = Arc::clone(&table);
                let high = Arc::clone(&high);
                let held = Arc::clone(&held);
                let peak = Arc::clone(&peak);
                let rejected = Arc::clone(&rejected);
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    for _ in 0..PER_THREAD {
                        let permit = loop {
                            match table.try_acquire("shared", MAX) {
                                Some(permit) => break permit,
                                None => {
                                    rejected.fetch_add(1, Ordering::Relaxed);
                                    std::thread::yield_now();
                                }
                            }
                        };
                        high.fetch_max(permit.count(), Ordering::Relaxed);
                        let holding = held.fetch_add(1, Ordering::Relaxed) + 1;
                        peak.fetch_max(holding, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_micros(100));
                        held.fetch_sub(1, Ordering::Relaxed);
                        drop(permit);
                    }
                })
            })
            .collect();

        for worker in workers {
            worker.join().expect("worker thread panicked");
        }

        assert_eq!(
            high.load(Ordering::Relaxed),
            MAX,
            "the cap is reached but never granted past"
        );
        assert!(
            rejected.load(Ordering::Relaxed) > 0,
            "8 threads against a cap of {MAX} must trip the limit"
        );
        // Measured: one or two over the cap under this hammering, never more.
        assert!(
            peak.load(Ordering::Relaxed) <= MAX + 3,
            "requests piled up past the cap: {} holding at once",
            peak.load(Ordering::Relaxed)
        );
        assert_eq!(held.load(Ordering::Relaxed), 0, "every permit was returned");
        assert!(
            table.try_acquire("shared", 1).is_some(),
            "every slot came back"
        );
    }

    #[test]
    fn limiters_move_between_threads() {
        // The proxy boxes its per-request context into a `Send` future and shares `Limiters`
        // across listeners, so neither may be tied to one thread.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Limiters>();
        assert_send_sync::<Permit>();
    }
}

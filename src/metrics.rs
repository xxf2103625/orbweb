//! Prometheus text exposition.
//!
//! Counters and histograms live on the objects that serve requests -- a [`Site`][crate::router::Site],
//! an [`UpstreamGroup`][crate::pool::UpstreamGroup], one per listener -- so the request path pays an
//! atomic add and a bucket scan and nothing else: no lock, no allocation, no map lookup. The label
//! sets are fixed by the configuration, so the series a scrape will contain are known once the
//! tables are built.
//!
//! The text is rendered at scrape time from those handles plus whatever is read live (cache
//! gauges, backend health, certificate expiry, the configuration version). Nothing is cached
//! between scrapes: a scrape is once every few seconds and the work is proportional to the number
//! of sites, not to traffic.
//!
//! Naming follows the Prometheus conventions: unit in the name, `_total` on counters, present
//! tense on gauges. Status is bucketed into `status_class` (`2xx`…`5xx`, `upgrade`, `err`) rather
//! than the numeric code, because one site that answers 404 to everything would otherwise mint
//! dozens of series on its own.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Bucket edges in seconds, plus the `le` spelling each one is published with. P99 is an
/// acceptance target, and on loopback every request would land in a single bucket if the low end
/// were not split up.
const BUCKETS: [(f64, &str); 13] = [
    (0.002, "0.002"),
    (0.005, "0.005"),
    (0.01, "0.01"),
    (0.025, "0.025"),
    (0.05, "0.05"),
    (0.1, "0.1"),
    (0.25, "0.25"),
    (0.5, "0.5"),
    (1.0, "1"),
    (2.5, "2.5"),
    (5.0, "5"),
    (10.0, "10"),
    (f64::INFINITY, "+Inf"),
];

/// The response classes a request is counted under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusClass {
    S2,
    S3,
    S4,
    S5,
    /// A protocol switch: the `101` was answered and the connection became something else. It has
    /// no response body and no completion in the HTTP sense, and it is not a failure -- a
    /// WebSocket session that runs for an hour and closes cleanly is this one. Counting it as
    /// `err` makes a healthy WebSocket site look broken on the graph.
    Upgrade,
    /// No response reached the client: the connection died, or orbweb gave up on the upstream.
    Err,
}

const CLASSES: [StatusClass; 6] = [
    StatusClass::S2,
    StatusClass::S3,
    StatusClass::S4,
    StatusClass::S5,
    StatusClass::Upgrade,
    StatusClass::Err,
];

impl StatusClass {
    /// `errored` is pingora's verdict that the request failed, which outranks whatever status
    /// header happened to be written: a 200 whose body died halfway is not a success.
    pub fn of(status: u16, errored: bool) -> Self {
        if errored {
            return StatusClass::Err;
        }
        if status == 101 {
            return StatusClass::Upgrade;
        }
        match status / 100 {
            2 => StatusClass::S2,
            3 => StatusClass::S3,
            4 => StatusClass::S4,
            5 => StatusClass::S5,
            // Any other 1xx got here without a final response, which counts as no response. A 101
            // is the exception because it *is* the response: the tunnel that follows has no
            // status of its own.
            _ => StatusClass::Err,
        }
    }

    fn label(self) -> &'static str {
        match self {
            StatusClass::S2 => "2xx",
            StatusClass::S3 => "3xx",
            StatusClass::S4 => "4xx",
            StatusClass::S5 => "5xx",
            StatusClass::Upgrade => "upgrade",
            StatusClass::Err => "err",
        }
    }

    fn index(self) -> usize {
        CLASSES
            .iter()
            .position(|c| *c == self)
            .unwrap_or(CLASSES.len() - 1)
    }
}

/// Why a request was turned away by `limits:`.
#[derive(Debug, Clone, Copy)]
pub enum RejectKind {
    Rate,
    Concurrent,
}

/// The `X-Cache` verdicts, fixed at compile time so the label set cannot grow at runtime.
pub const CACHE_VERDICTS: [&str; 5] = ["HIT", "MISS", "STALE", "REVALIDATED", "BYPASS"];

/// What an `auth_request:` gate came back with. Three values because the operator's question is
/// exactly three questions: did it pass, did it refuse, and did we fail to ask it at all. The third
/// is the one worth an alert — a refused request is the gate working, an unasked one is an outage
/// that answers 502 for every visitor.
#[derive(Debug, Clone, Copy)]
pub enum AuthVerdict {
    Allow,
    Deny,
    Unreachable,
}

impl AuthVerdict {
    fn index(self) -> usize {
        match self {
            AuthVerdict::Allow => 0,
            AuthVerdict::Deny => 1,
            AuthVerdict::Unreachable => 2,
        }
    }
}

/// The `auth_request:` verdicts, same compile-time-fixed label set as the cache verdicts.
pub const AUTH_VERDICTS: [&str; 3] = ["allow", "deny", "unreachable"];

/// A cumulative histogram: every bucket counts the observations at or below its edge, so a bucket
/// is written as it stands and `+Inf` is always the total.
#[derive(Debug, Default)]
pub struct Histogram {
    /// Observations that landed in this bucket and no lower one. Prometheus wants cumulative
    /// counts, so [`Histogram::write`] adds them up on the way out: storing the cumulative form
    /// would mean one atomic add per bucket an observation belongs to -- 13 of them for a request
    /// slower than the last edge -- on every request, to save a 13-iteration loop once per scrape.
    counts: [AtomicU64; 13],
    sum_us: AtomicU64,
    count: AtomicU64,
}

impl Histogram {
    pub fn observe(&self, seconds: f64) {
        // The edges ascend and the last is `+Inf`, so the first one that fits is the only bucket
        // this observation belongs to. A NaN duration (no clock reading) fits none and is counted
        // in `_count` alone, exactly as the per-bucket loop left it.
        if let Some(i) = BUCKETS.iter().position(|(edge, _)| seconds <= *edge) {
            self.counts[i].fetch_add(1, Ordering::Relaxed);
        }
        // Microseconds: the sums are published in seconds, and a float atomic is not worth it.
        self.sum_us
            .fetch_add((seconds * 1_000_000.0).max(0.0) as u64, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    /// `labels` is the caller's own label set (`listener="web",site="one"`); the bucket edge joins
    /// it as one more label, and with no labels of their own the series must still not come out
    /// with a leading comma inside the braces.
    ///
    /// The buckets go under `<name>_bucket`, like the `_sum` and `_count` below them: a Prometheus
    /// parser finds a histogram's buckets by that suffix and reads a sample named `<name>{le=…}` as
    /// an unrelated metric with an unexpected label.
    fn write(&self, out: &mut String, name: &str, labels: &str) {
        let with_edge = |le: &str| {
            if labels.is_empty() {
                format!("le=\"{le}\"")
            } else {
                format!("{labels},le=\"{le}\"")
            }
        };
        // Per-bucket deltas, published as the running total Prometheus expects: `le="0.005"`
        // counts everything at or below 5 ms, which is every delta at or below that bucket.
        let mut cumulative = 0u64;
        for (i, (_, le)) in BUCKETS.iter().enumerate() {
            cumulative += self.counts[i].load(Ordering::Relaxed);
            sample(
                out,
                &format!("{name}_bucket"),
                &with_edge(le),
                cumulative as f64,
            );
        }
        let sum = self.sum_us.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        sample(out, &format!("{name}_sum"), labels, sum);
        sample(
            out,
            &format!("{name}_count"),
            labels,
            self.count.load(Ordering::Relaxed) as f64,
        );
    }
}

/// Per-listener series: what is in flight right now.
#[derive(Debug, Default)]
pub struct ListenerMetrics {
    pub listener: String,
    active: AtomicI64,
}

/// Per-listener, per-site series. A site that listens on two listeners is built twice (one table
/// per listener), so each of those gets its own counters and its own pair of labels.
#[derive(Debug, Default)]
pub struct SiteMetrics {
    pub listener: String,
    pub site: String,
    // One counter per `StatusClass`, indexed by `StatusClass::index`.
    requests: [AtomicU64; CLASSES.len()],
    duration: Histogram,
    rejected: [AtomicU64; 2],
    // One counter per `X-Cache` verdict, indexed by `CACHE_VERDICTS`.
    cache_verdicts: [AtomicU64; CACHE_VERDICTS.len()],
    // One counter per `auth_request:` verdict, indexed by `AUTH_VERDICTS`, plus how long asking
    // took: a gate that answers in 900 ms is a site about to be slow, and a gate at its `timeout`
    // is a site about to be a wall of 502s.
    auth_verdicts: [AtomicU64; AUTH_VERDICTS.len()],
    auth_duration: Histogram,
}

impl SiteMetrics {
    /// One request finished: what the client got, and how long it took.
    pub fn record(&self, class: StatusClass, seconds: f64) {
        self.requests[class.index()].fetch_add(1, Ordering::Relaxed);
        self.duration.observe(seconds);
    }

    /// One response this site served through the cache: the verdict that went out in `X-Cache`.
    /// An unknown verdict (pingora adding one) is dropped rather than becoming a new label value
    /// at runtime.
    pub fn cache_verdict(&self, verdict: &str) {
        let Some(index) = CACHE_VERDICTS.iter().position(|v| *v == verdict) else {
            return;
        };
        self.cache_verdicts[index].fetch_add(1, Ordering::Relaxed);
        CACHE_VERDICT_SEEN.store(true, Ordering::Relaxed);
    }

    pub fn rejected(&self, kind: RejectKind) {
        let index = match kind {
            RejectKind::Rate => 0,
            RejectKind::Concurrent => 1,
        };
        self.rejected[index].fetch_add(1, Ordering::Relaxed);
    }

    /// One `auth_request:` decision, and the time asking cost.
    pub fn auth(&self, verdict: AuthVerdict, seconds: f64) {
        self.auth_verdicts[verdict.index()].fetch_add(1, Ordering::Relaxed);
        self.auth_duration.observe(seconds);
        AUTH_SEEN.store(true, Ordering::Relaxed);
    }
}

/// Why a backend was given up on for one request. Two values because those are the two places the
/// gateway itself decides to stop trusting a backend: the connect/write failed, or its response
/// status matched `next_upstream.statuses`. Everything else (a 500 the client was allowed to see)
/// is the backend answering, not failing.
#[derive(Debug, Clone, Copy)]
pub enum BackendFailure {
    Connect,
    Status,
}

/// The failure reasons, fixed at compile time like every other label set here.
pub const BACKEND_FAILURES: [&str; 2] = ["connect", "status"];

/// Per-`upstreams:` entry, **per backend** series. The group-level numbers answer "is the service
/// slow"; these answer the question an operator actually asks at 3am, which is *which* machine.
///
/// Labels are `upstream` (the configured group name) and `backend` (its address as configured, or
/// as resolved for a name-based group) -- bounded by the config, never by traffic.
#[derive(Debug, Default)]
pub struct BackendMetrics {
    pub upstream: String,
    pub backend: String,
    /// Time from handing the request over to this backend until its response header arrived.
    duration: Histogram,
    failures: [AtomicU64; BACKEND_FAILURES.len()],
    /// [newly opened, taken from the pool]
    connections: [AtomicU64; 2],
}

impl BackendMetrics {
    /// One attempt against this backend finished (successfully or not): how long it took.
    pub fn record(&self, seconds: f64) {
        self.duration.observe(seconds);
    }

    pub fn failure(&self, kind: BackendFailure) {
        let index = match kind {
            BackendFailure::Connect => 0,
            BackendFailure::Status => 1,
        };
        self.failures[index].fetch_add(1, Ordering::Relaxed);
    }

    /// A connection for this request: either freshly opened or reused from the pool. The reuse
    /// ratio is what tells an operator that keepalive to the backend is not actually happening
    /// (a pool sized too small, or a backend that closes idle connections).
    pub fn connection(&self, reused: bool) {
        // 0 = 新建(`reused="false"`),1 = 复用 —— 与下面 render 里那两格的顺序一致。
        self.connections[usize::from(reused)].fetch_add(1, Ordering::Relaxed);
    }
}

/// Per-backend series, keyed `upstream\u{1}backend`. Built once per backend when an upstream view
/// is constructed (see [`crate::pool::UpstreamView::backend_metrics`]), so the request path only
/// does a map lookup; the registry exists to age out addresses that stopped being used (a
/// name-based backend set that lost a host keeps its counters for the retention window only).
pub fn backend(upstream: &str, addr: &str) -> Arc<BackendMetrics> {
    BACKENDS.get(&format!("{upstream}\u{1}{addr}"), |metrics| {
        metrics.upstream = upstream.to_string();
        metrics.backend = addr.to_string();
    })
}

/// Per-`upstreams:` entry series.
#[derive(Debug, Default)]
pub struct UpstreamMetrics {
    pub name: String,
    duration: Histogram,
    attempts: AtomicU64,
    /// 熔断的三格。只有**开过闸**的上游才发样本(见 `breaker_seen`):没配 `circuit:` 的上游发一串
    /// 零,读起来像「配了但一直健康」,而那是两件事。
    breaker_open: AtomicU64,
    /// [开闸, 合闸]
    breaker_transitions: [AtomicU64; 2],
    breaker_shed: AtomicU64,
    breaker_seen: std::sync::atomic::AtomicBool,
    /// 另外两格韧性计数:在途撞上 `max_conns` 被拒的、被重试预算按住的。它们与 `breaker_seen` 不同,
    /// **总是**发样本 —— 键没配的时候它们是 0,而 0 就是「没被拒过」,没有第二种读法。
    conn_rejected: AtomicU64,
    retry_refused: AtomicU64,
}

impl UpstreamMetrics {
    /// One request that went upstream: how long the upstream took, and how many tries it needed.
    pub fn record(&self, seconds: f64, attempts: u64) {
        self.duration.observe(seconds);
        self.attempts.fetch_add(attempts, Ordering::Relaxed);
    }

    /// 闸开了(gauge 抬到 1)。告警要的是这一格:`orbweb_upstream_breaker_open == 1` 就是说
    /// 「现在正有请求被 503 掉」,而 `transitions` 说的是这一小时抖了几次。
    pub fn breaker_open(&self) {
        self.breaker_seen.store(true, Ordering::Relaxed);
        self.breaker_open.store(1, Ordering::Relaxed);
        self.breaker_transitions[0].fetch_add(1, Ordering::Relaxed);
    }

    pub fn breaker_closed(&self) {
        self.breaker_seen.store(true, Ordering::Relaxed);
        self.breaker_open.store(0, Ordering::Relaxed);
        self.breaker_transitions[1].fetch_add(1, Ordering::Relaxed);
    }

    /// 因为闸开着而被拒的一发。它与 `orbweb_responses_total{status_class="5xx"}` 的差是:这一格只数
    /// 「我们根本没去联系后端」的那些。
    pub fn breaker_shed(&self) {
        self.breaker_seen.store(true, Ordering::Relaxed);
        self.breaker_shed.fetch_add(1, Ordering::Relaxed);
    }

    /// 在途数撞上 `max_conns` 而直接被拒的一发(一个字节都没往后端发)。
    pub fn conn_rejected(&self) {
        self.conn_rejected.fetch_add(1, Ordering::Relaxed);
    }

    /// 本来要换一条后端、被 `retry_budget` 按住的一发。这一格涨而 5xx 不涨,说的是「预算在省钱」;
    /// 它和 `attempts` 一起看才知道省掉了多少条注定失败的重试。
    pub fn retry_refused(&self) {
        self.retry_refused.fetch_add(1, Ordering::Relaxed);
    }
}

/// Keep recently removed labels across a short reload or scrape gap, but do not retain every name
/// ever configured. Active handles cannot be evicted; only entries held solely by the registry are
/// eligible. Cleanup runs on scrapes and periodically as new names are inserted.
const RETIRED_RETENTION: Duration = Duration::from_secs(5 * 60);
const MAX_RETIRED: usize = 1024;
const REGISTRY_SWEEP_INTERVAL: usize = 64;

struct RegistryEntry<T> {
    value: Arc<T>,
    retired_since: Option<Instant>,
}

struct RegistryState<T> {
    slots: BTreeMap<String, RegistryEntry<T>>,
    inserted_since_sweep: usize,
}

impl<T> RegistryState<T> {
    const fn new() -> Self {
        Self {
            slots: BTreeMap::new(),
            inserted_since_sweep: 0,
        }
    }

    fn prune(&mut self, now: Instant) {
        self.inserted_since_sweep = 0;
        self.slots.retain(|_, entry| {
            if Arc::strong_count(&entry.value) > 1 {
                entry.retired_since = None;
                return true;
            }
            let retired = *entry.retired_since.get_or_insert(now);
            now.saturating_duration_since(retired) < RETIRED_RETENTION
        });
        let retired = self
            .slots
            .values()
            .filter(|entry| entry.retired_since.is_some())
            .count();
        if retired > MAX_RETIRED {
            let mut oldest: Vec<_> = self
                .slots
                .iter()
                .filter_map(|(key, entry)| entry.retired_since.map(|since| (since, key.clone())))
                .collect();
            oldest.sort_unstable();
            for (_, key) in oldest.into_iter().take(retired - MAX_RETIRED) {
                self.slots.remove(&key);
            }
        }
    }
}

struct Registry<T> {
    state: Mutex<RegistryState<T>>,
}

impl<T: Default> Registry<T> {
    const fn new() -> Self {
        Registry {
            state: Mutex::new(RegistryState::new()),
        }
    }

    /// A table rebuilt during reload takes the existing handle, keeping its counters. Once the
    /// final table or request drops it, the old label remains only for the bounded grace period.
    fn get(&self, key: &str, fill: impl FnOnce(&mut T)) -> Arc<T> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state.slots.get_mut(key) {
            entry.retired_since = None;
            return Arc::clone(&entry.value);
        }
        if state.inserted_since_sweep >= REGISTRY_SWEEP_INTERVAL {
            state.prune(Instant::now());
        }
        let mut value = T::default();
        fill(&mut value);
        let value = Arc::new(value);
        state.slots.insert(
            key.to_string(),
            RegistryEntry {
                value: Arc::clone(&value),
                retired_since: None,
            },
        );
        state.inserted_since_sweep += 1;
        value
    }

    fn visit(&self, mut each: impl FnMut(&Arc<T>)) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.prune(Instant::now());
        for entry in state.slots.values() {
            each(&entry.value);
        }
    }
}

static LISTENERS: Registry<ListenerMetrics> = Registry::new();
static SITES: Registry<SiteMetrics> = Registry::new();
static UPSTREAMS: Registry<UpstreamMetrics> = Registry::new();
static BACKENDS: Registry<BackendMetrics> = Registry::new();

/// Whether any verdict has been counted at all, which is what decides whether the
/// `orbweb_cache_responses_total` family is published: a process with no cache configured would
/// otherwise look like a cache that only ever misses. The counters themselves live on each site
/// ([`SiteMetrics::cache_verdict`]) because the verdict belongs to the site that served it, and a
/// graph filtered to one site has to be able to find it.
static CACHE_VERDICT_SEEN: AtomicBool = AtomicBool::new(false);
/// Whether any site has an `auth_request:` gate that has answered at least once; see
/// `CACHE_VERDICT_SEEN` for why the families are gated rather than published as zeros.
static AUTH_SEEN: AtomicBool = AtomicBool::new(false);

/// Counters for one listener's in-flight requests.
pub fn listener(id: &str) -> Arc<ListenerMetrics> {
    LISTENERS.get(id, |m| m.listener = id.to_string())
}

/// Holds one slot in the listener's in-flight gauge. It lives in the request's
/// [`Ctx`][crate::proxy::Ctx], so the count goes back down wherever the request ends -- including
/// a path that never reaches the logging hook.
pub struct ActiveGuard(Arc<ListenerMetrics>);

impl ListenerMetrics {
    pub fn enter(self: &Arc<Self>) -> ActiveGuard {
        self.active.fetch_add(1, Ordering::Relaxed);
        ActiveGuard(Arc::clone(self))
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Counters for one site on one listener. Called when the table is built, not per request.
pub fn site(listener: &str, name: &str) -> Arc<SiteMetrics> {
    let key = format!("{listener}\u{0}{name}");
    SITES.get(&key, |m| {
        m.listener = listener.to_string();
        m.site = name.to_string();
    })
}

/// Counters for one `upstreams:` entry. Called when the pools are built.
pub fn upstream(name: &str) -> Arc<UpstreamMetrics> {
    UPSTREAMS.get(name, |m| m.name = name.to_string())
}

/// What a scrape reads live, alongside the counters above.
pub struct Snapshot<'a> {
    pub pools: &'a crate::pool::Pools,
    pub certs: &'a crate::tls::CertStore,
    pub config_version: u64,
    pub last_apply_ok: bool,
    /// Keys the rate table is tracking. The concurrency table is a count-min sketch over a fixed
    /// array, so it has no honest "distinct keys right now" to report and gets no series.
    pub rate_keys: usize,
}

/// The whole exposition: `# HELP`/`# TYPE` per metric, then its samples.
pub fn render(snapshot: &Snapshot) -> String {
    let mut out = String::with_capacity(16 * 1024);
    family(&mut out, "orbweb_build_info", "gauge", "What is running.");
    sample(
        &mut out,
        "orbweb_build_info",
        &format!("version=\"{}\"", escape(env!("CARGO_PKG_VERSION"))),
        1.0,
    );
    // The log writer's counters live in `logging`; a scrape is the only place they surface
    // when the disk the logs go to is the thing that failed -- the warnings about it are
    // exactly the lines that disk cannot write.
    if let Some(logs) = crate::logging::stats() {
        family(
            &mut out,
            "orbweb_log_dropped_total",
            "counter",
            "Log lines accepted and then dropped, by reason.",
        );
        for (reason, value) in [
            ("queue_full", logs.dropped_queue),
            ("disk", logs.dropped_disk),
            ("stderr", logs.dropped_stderr),
        ] {
            sample(
                &mut out,
                "orbweb_log_dropped_total",
                &format!("reason=\"{reason}\""),
                value as f64,
            );
        }
        family(
            &mut out,
            "orbweb_log_queue_depth",
            "gauge",
            "Log lines queued for the writer thread right now.",
        );
        sample(
            &mut out,
            "orbweb_log_queue_depth",
            "",
            logs.queue_depth as f64,
        );
        family(
            &mut out,
            "orbweb_log_open_files",
            "gauge",
            "Access-log files the writer thread holds open.",
        );
        sample(
            &mut out,
            "orbweb_log_open_files",
            "",
            logs.open_files as f64,
        );
    }
    // 追踪导出线程的计数,和日志写线程同一形状:旁路坏了的时候,指标是唯一还活着的那只眼。
    // `dropped` 与 `lost` 分开是因为它们是两种事故 —— 前者是队列满了(请求侧交不进去),
    // 后者是 collector 连不上或答非 2xx(导出侧交出去了也没了)。
    if let Some(t) = crate::trace::stats() {
        family(
            &mut out,
            "orbweb_trace_spans_total",
            "counter",
            "Spans the request path handed to the exporter, dropped ones included.",
        );
        sample(&mut out, "orbweb_trace_spans_total", "", t.queued as f64);
        family(
            &mut out,
            "orbweb_trace_exported_total",
            "counter",
            "Spans a collector accepted.",
        );
        sample(
            &mut out,
            "orbweb_trace_exported_total",
            "",
            t.exported as f64,
        );
        family(
            &mut out,
            "orbweb_trace_dropped_total",
            "counter",
            "Spans dropped because the export queue was full: the request never waits for tracing, \
             it loses spans instead.",
        );
        sample(&mut out, "orbweb_trace_dropped_total", "", t.dropped as f64);
        family(
            &mut out,
            "orbweb_trace_lost_total",
            "counter",
            "Spans lost to a failed export (collector unreachable or answered non-2xx).",
        );
        sample(&mut out, "orbweb_trace_lost_total", "", t.lost as f64);
        family(
            &mut out,
            "orbweb_trace_export_failures_total",
            "counter",
            "Export attempts that failed; one per batch, not per span.",
        );
        sample(
            &mut out,
            "orbweb_trace_export_failures_total",
            "",
            t.failures as f64,
        );
        family(
            &mut out,
            "orbweb_trace_queue_depth",
            "gauge",
            "Spans queued for the exporter right now.",
        );
        sample(&mut out, "orbweb_trace_queue_depth", "", t.depth as f64);
    }

    family(
        &mut out,
        "orbweb_requests_active",
        "gauge",
        "Requests being served right now.",
    );
    LISTENERS.visit(|metrics| {
        sample(
            &mut out,
            "orbweb_requests_active",
            &format!("listener=\"{}\"", escape(&metrics.listener)),
            metrics.active.load(Ordering::Relaxed) as f64,
        )
    });

    family(
        &mut out,
        "orbweb_requests_total",
        "counter",
        "Responses sent, by listener, site and status class.",
    );
    family(
        &mut out,
        "orbweb_limit_rejected_total",
        "counter",
        "Requests turned away by `limits:`, by listener, site and kind.",
    );
    family(
        &mut out,
        "orbweb_request_duration_seconds",
        "histogram",
        "Time from the first byte read to the last byte written.",
    );
    if CACHE_VERDICT_SEEN.load(Ordering::Relaxed) {
        family(
            &mut out,
            "orbweb_cache_responses_total",
            "counter",
            "Responses by what the cache did for them, the same verdict as the `X-Cache` header.",
        );
    }
    if AUTH_SEEN.load(Ordering::Relaxed) {
        family(
            &mut out,
            "orbweb_auth_request_total",
            "counter",
            "Requests put to an `auth_request:` service, by listener, site and verdict. `unreachable` is the one to alert on: the gate answered 502 because it could not ask.",
        );
        family(
            &mut out,
            "orbweb_auth_request_duration_seconds",
            "histogram",
            "Time spent asking the `auth_request:` service, per request that asked.",
        );
    }
    // The `-` series belongs to the listener rather than to a site. Recently removed sites keep
    // their counters during the bounded retention period, while active tables keep theirs alive.
    SITES.visit(|metrics| {
        let labels = format!(
            "listener=\"{}\",site=\"{}\"",
            escape(&metrics.listener),
            escape(&metrics.site)
        );
        for class in CLASSES {
            sample(
                &mut out,
                "orbweb_requests_total",
                &format!("{labels},status_class=\"{}\"", class.label()),
                metrics.requests[class.index()].load(Ordering::Relaxed) as f64,
            );
        }
        // A site with no cached response publishes nothing at all: zeros here would read as a
        // cache that only ever misses, which is the same lie the family gate exists to prevent.
        if metrics
            .cache_verdicts
            .iter()
            .any(|count| count.load(Ordering::Relaxed) != 0)
        {
            for (index, verdict) in CACHE_VERDICTS.iter().enumerate() {
                sample(
                    &mut out,
                    "orbweb_cache_responses_total",
                    &format!("{labels},verdict=\"{verdict}\""),
                    metrics.cache_verdicts[index].load(Ordering::Relaxed) as f64,
                );
            }
        }
        sample(
            &mut out,
            "orbweb_limit_rejected_total",
            &format!("{labels},kind=\"rate\""),
            metrics.rejected[0].load(Ordering::Relaxed) as f64,
        );
        sample(
            &mut out,
            "orbweb_limit_rejected_total",
            &format!("{labels},kind=\"concurrent\""),
            metrics.rejected[1].load(Ordering::Relaxed) as f64,
        );
        // Same rule as the cache verdicts above: a site with no gate publishes nothing here, so a
        // zero can never be read as "the gate is there and never refused".
        if metrics
            .auth_verdicts
            .iter()
            .any(|count| count.load(Ordering::Relaxed) != 0)
        {
            for (index, verdict) in AUTH_VERDICTS.iter().enumerate() {
                sample(
                    &mut out,
                    "orbweb_auth_request_total",
                    &format!("{labels},verdict=\"{verdict}\""),
                    metrics.auth_verdicts[index].load(Ordering::Relaxed) as f64,
                );
            }
            metrics
                .auth_duration
                .write(&mut out, "orbweb_auth_request_duration_seconds", &labels);
        }
        metrics
            .duration
            .write(&mut out, "orbweb_request_duration_seconds", &labels);
    });

    family(
        &mut out,
        "orbweb_upstream_duration_seconds",
        "histogram",
        "Time spent with the upstream, from peer selection to the last byte read.",
    );
    family(
        &mut out,
        "orbweb_upstream_attempts_total",
        "counter",
        "Tries made against upstreams; more than the request count means retries.",
    );
    family(
        &mut out,
        "orbweb_backend_healthy",
        "gauge",
        "1 when the backend passes the active check and is not marked down by `passive:`.",
    );
    // 熔断那三族只声明,样本只发给开过闸的上游(理由见 `UpstreamMetrics::breaker_seen`)。
    family(
        &mut out,
        "orbweb_upstream_breaker_open",
        "gauge",
        "1 while the circuit breaker is open for this upstream: requests are refused with 503 without contacting any backend.",
    );
    family(
        &mut out,
        "orbweb_upstream_breaker_transitions_total",
        "counter",
        "Circuit breaker transitions: `to=\"open\"` counts trips, `to=\"close\"` counts the probe that got through.",
    );
    family(
        &mut out,
        "orbweb_upstream_breaker_shed_total",
        "counter",
        "Requests refused because the breaker was open -- these never reached a backend.",
    );
    family(
        &mut out,
        "orbweb_upstream_conn_rejected_total",
        "counter",
        "Requests refused because every backend of the upstream was already at `max_conns`; these never reached a backend either.",
    );
    family(
        &mut out,
        "orbweb_upstream_retry_refusals_total",
        "counter",
        "Retries that `retry_budget` refused: the request got the answer its first backend gave instead of trying another one.",
    );
    // 域名后端专属的三条:纯数字的池一条都不报(没有可解析的东西,报 0 只是给告警添噪)。
    // 地址年龄是真正要看的那一格 —— 解析一直失败时 orbweb 照旧用旧地址,曲线不吭声就等于
    // 没人知道还在用多久以前解出来的机器。
    family(
        &mut out,
        "orbweb_dns_backend_addresses",
        "gauge",
        "Addresses currently in use behind a name-based upstream; one name may yield several.",
    );
    family(
        &mut out,
        "orbweb_dns_address_age_seconds",
        "gauge",
        "Seconds since the name-based upstream last resolved successfully.",
    );
    family(
        &mut out,
        "orbweb_dns_failures_total",
        "counter",
        "Failed DNS refreshes for name-based upstreams; the old addresses stay in use.",
    );
    for dns in snapshot.pools.dns_status() {
        let labels = format!("upstream=\"{}\"", escape(&dns.name));
        sample(
            &mut out,
            "orbweb_dns_backend_addresses",
            &labels,
            dns.addresses as f64,
        );
        sample(
            &mut out,
            "orbweb_dns_address_age_seconds",
            &labels,
            dns.age_secs as f64,
        );
        sample(
            &mut out,
            "orbweb_dns_failures_total",
            &labels,
            dns.failures as f64,
        );
    }
    for upstream in snapshot.pools.status() {
        let labels = format!("upstream=\"{}\"", escape(&upstream.name));
        let metrics = UPSTREAMS.get(&upstream.name, |_| {});
        sample(
            &mut out,
            "orbweb_upstream_attempts_total",
            &labels,
            metrics.attempts.load(Ordering::Relaxed) as f64,
        );
        metrics
            .duration
            .write(&mut out, "orbweb_upstream_duration_seconds", &labels);
        if metrics.breaker_seen.load(Ordering::Relaxed) {
            sample(
                &mut out,
                "orbweb_upstream_breaker_open",
                &labels,
                metrics.breaker_open.load(Ordering::Relaxed) as f64,
            );
            for (index, to) in ["open", "close"].iter().enumerate() {
                sample(
                    &mut out,
                    "orbweb_upstream_breaker_transitions_total",
                    &format!("{labels},to=\"{to}\""),
                    metrics.breaker_transitions[index].load(Ordering::Relaxed) as f64,
                );
            }
            sample(
                &mut out,
                "orbweb_upstream_breaker_shed_total",
                &labels,
                metrics.breaker_shed.load(Ordering::Relaxed) as f64,
            );
        }
        sample(
            &mut out,
            "orbweb_upstream_conn_rejected_total",
            &labels,
            metrics.conn_rejected.load(Ordering::Relaxed) as f64,
        );
        sample(
            &mut out,
            "orbweb_upstream_retry_refusals_total",
            &labels,
            metrics.retry_refused.load(Ordering::Relaxed) as f64,
        );
        for backend in &upstream.backends {
            let healthy = backend.healthy && !backend.marked_down;
            sample(
                &mut out,
                "orbweb_backend_healthy",
                &format!("{labels},backend=\"{}\"", escape(&backend.addr)),
                if healthy { 1.0 } else { 0.0 },
            );
        }
    }
    // 每后端那一族。组的平均数回答不了「组里哪一台在慢」,而 `attempts` 之和回答不了「为什么转移」;
    // 复用那一格回答的是「到后端的 keepalive 到底有没有发生」。
    family(
        &mut out,
        "orbweb_backend_duration_seconds",
        "histogram",
        "Time from handing the request to a backend until its response header arrived, per attempt.",
    );
    family(
        &mut out,
        "orbweb_backend_failures_total",
        "counter",
        "Times a backend was given up on: `connect` (connect or write failed) or `status` (its status matched `next_upstream.statuses`).",
    );
    family(
        &mut out,
        "orbweb_backend_connections_total",
        "counter",
        "Connections used for this backend: `reused=\"true\"` came from the pool, `false` was newly opened.",
    );
    BACKENDS.visit(|metrics| {
        let labels = format!(
            "upstream=\"{}\",backend=\"{}\"",
            escape(&metrics.upstream),
            escape(&metrics.backend)
        );
        metrics
            .duration
            .write(&mut out, "orbweb_backend_duration_seconds", &labels);
        for (index, reason) in BACKEND_FAILURES.iter().enumerate() {
            sample(
                &mut out,
                "orbweb_backend_failures_total",
                &format!("{labels},reason=\"{reason}\""),
                metrics.failures[index].load(Ordering::Relaxed) as f64,
            );
        }
        sample(
            &mut out,
            "orbweb_backend_connections_total",
            &format!("{labels},reused=\"false\""),
            metrics.connections[0].load(Ordering::Relaxed) as f64,
        );
        sample(
            &mut out,
            "orbweb_backend_connections_total",
            &format!("{labels},reused=\"true\""),
            metrics.connections[1].load(Ordering::Relaxed) as f64,
        );
    });

    if let Some(cache) = crate::cache::handle() {
        family(
            &mut out,
            "orbweb_cache_bytes_held",
            "gauge",
            "Bytes the response cache is holding.",
        );
        sample(
            &mut out,
            "orbweb_cache_bytes_held",
            "",
            cache.bytes_held() as f64,
        );
        family(
            &mut out,
            "orbweb_cache_budget_bytes",
            "gauge",
            "The `server.cache.max_bytes` this store was built with.",
        );
        sample(
            &mut out,
            "orbweb_cache_budget_bytes",
            "",
            cache.budget() as f64,
        );
        let (bytes, active, rejected, discarded) = cache.fill_stats();
        for (name, kind, description, value) in [
            (
                "orbweb_cache_fill_bytes",
                "gauge",
                "Bytes held by in-flight cache fills.",
                bytes as f64,
            ),
            (
                "orbweb_cache_fills_active",
                "gauge",
                "In-flight cache fills.",
                active as f64,
            ),
            (
                "orbweb_cache_fill_rejected_total",
                "counter",
                "Cache fill admissions rejected.",
                rejected as f64,
            ),
            (
                "orbweb_cache_fill_discarded_total",
                "counter",
                "Cache fills discarded.",
                discarded as f64,
            ),
        ] {
            family(&mut out, name, kind, description);
            sample(&mut out, name, "", value);
        }
    }

    family(
        &mut out,
        "orbweb_static_io_rejected_total",
        "counter",
        "Static filesystem operations rejected because the worker budget was full.",
    );
    sample(
        &mut out,
        "orbweb_static_io_rejected_total",
        "",
        crate::proxy::static_io_rejected() as f64,
    );

    family(
        &mut out,
        "orbweb_static_io_cancelled_total",
        "counter",
        "Static filesystem operations dropped because the process was already shutting down.",
    );
    sample(
        &mut out,
        "orbweb_static_io_cancelled_total",
        "",
        crate::proxy::static_io_cancelled() as f64,
    );

    family(
        &mut out,
        "orbweb_static_io_mode",
        "gauge",
        "Where static file reads run now: 1 on the worker (recent reads are fast), 0 through the blocking pool.",
    );
    sample(
        &mut out,
        "orbweb_static_io_mode",
        "",
        f64::from(u8::from(crate::proxy::static_io_inline())),
    );

    family(
        &mut out,
        "orbweb_static_io_read_microseconds",
        "gauge",
        "EWMA (alpha 1/8) of recent static file read duration in microseconds; absent until the first read.",
    );
    if let Some(us) = crate::proxy::static_io_average_us() {
        sample(
            &mut out,
            "orbweb_static_io_read_microseconds",
            "",
            us as f64,
        );
    }

    family(
        &mut out,
        "orbweb_rate_limit_keys",
        "gauge",
        "Distinct keys the rate-limit table is tracking.",
    );
    sample(
        &mut out,
        "orbweb_rate_limit_keys",
        "",
        snapshot.rate_keys as f64,
    );

    family(
        &mut out,
        "orbweb_cert_expiry_days",
        "gauge",
        "Whole days until a certificate stops validating; negative means it already has.",
    );
    for (domain, pair) in snapshot.certs.snapshot().iter() {
        sample(
            &mut out,
            "orbweb_cert_expiry_days",
            &format!("domain=\"{}\"", escape(domain)),
            pair.seconds_left() as f64 / 86_400.0,
        );
    }

    family(
        &mut out,
        "orbweb_config_version",
        "gauge",
        "The configuration version now serving; the Admin API's `ETag`.",
    );
    sample(
        &mut out,
        "orbweb_config_version",
        "",
        snapshot.config_version as f64,
    );
    family(
        &mut out,
        "orbweb_config_last_apply_success",
        "gauge",
        "1 when the last attempt to apply a configuration succeeded.",
    );
    sample(
        &mut out,
        "orbweb_config_last_apply_success",
        "",
        if snapshot.last_apply_ok { 1.0 } else { 0.0 },
    );
    out
}

/// One `# HELP`/`# TYPE` pair.
fn family(out: &mut String, name: &str, kind: &str, help: &str) {
    out.push_str("# HELP ");
    out.push_str(name);
    out.push(' ');
    out.push_str(help);
    out.push('\n');
    out.push_str("# TYPE ");
    out.push_str(name);
    out.push(' ');
    out.push_str(kind);
    out.push('\n');
}

fn sample(out: &mut String, name: &str, labels: &str, value: f64) {
    out.push_str(name);
    if !labels.is_empty() {
        out.push('{');
        out.push_str(labels);
        out.push('}');
    }
    out.push(' ');
    // Prometheus wants a plain number; `f64::INFINITY` is not one, and only ever shows up in a
    // sum after an absurd uptime.
    if value.is_finite() {
        out.push_str(&format!("{value}"));
    } else if value > 0.0 {
        out.push_str("1.7976931348623157e308");
    } else {
        out.push('0');
    }
    out.push('\n');
}

/// Escape what a label value cannot carry raw.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_cumulative_and_add_up() {
        let histogram = Histogram::default();
        for seconds in [0.000_5, 0.003, 0.003, 0.4, 30.0] {
            histogram.observe(seconds);
        }
        let mut out = String::new();
        histogram.write(&mut out, "h", "");
        // The buckets carry the `_bucket` suffix a Prometheus parser looks for, and the braces hold
        // labels separated by commas: with no labels of its own a bucket is `h_bucket{le="…"}`,
        // never `h_bucket{,le="…"}`, which a Prometheus parser rejects.
        assert!(out.contains("h_bucket{le=\"0.002\"} 1"), "{out}");
        let mut labelled = String::new();
        histogram.write(&mut labelled, "h", "listener=\"web\",site=\"one\"");
        assert!(
            labelled.contains("h_bucket{listener=\"web\",site=\"one\",le=\"0.002\"} 1"),
            "{labelled}"
        );
        let count = |le: &str| -> u64 {
            out.lines()
                .find(|line| line.starts_with(&format!("h_bucket{{le=\"{le}\"}}")))
                .unwrap_or_else(|| panic!("no bucket for {le} in {out}"))
                .rsplit(' ')
                .next()
                .and_then(|v| v.parse().ok())
                .expect("a number")
        };
        // Cumulative: each edge counts everything at or below it, and `+Inf` is every observation.
        assert_eq!(count("0.002"), 1, "the half-millisecond request");
        assert_eq!(count("0.005"), 3, "plus the two at three milliseconds");
        assert_eq!(count("0.5"), 4, "plus the 400ms one");
        assert_eq!(count("+Inf"), 5, "and the 30s one");
        let sum: f64 = out
            .lines()
            .find(|line| line.starts_with("h_sum"))
            .expect("a sum")
            .rsplit(' ')
            .next()
            .and_then(|v| v.parse().ok())
            .expect("a number");
        // 0.0005 + 0.003 + 0.003 + 0.4 + 30.0
        assert!(
            (sum - 30.4065).abs() < 0.000_1,
            "sum of the observations: {sum}"
        );
        assert!(out.contains("h_count 5"), "{out}");
    }

    #[test]
    fn an_auth_gate_counts_its_three_verdicts_apart() {
        let metrics = site("auth-web", "gated");
        metrics.auth(AuthVerdict::Allow, 0.004);
        metrics.auth(AuthVerdict::Allow, 0.4);
        metrics.auth(AuthVerdict::Deny, 0.02);
        metrics.auth(AuthVerdict::Unreachable, 1.0);
        // 三种裁决各占一格。「没问到」与「它拒了」绝不能记在同一格:前者要告警,后者是门在干活。
        let want = [2u64, 1, 1];
        for index in 0..AUTH_VERDICTS.len() {
            assert_eq!(
                metrics.auth_verdicts[index].load(Ordering::Relaxed),
                want[index],
                "{} 那一格",
                AUTH_VERDICTS[index]
            );
        }
        // 时间进 histogram 而不是计数器:一个慢到 `timeout` 边缘的鉴权服务,要在它变成一整片 502
        // 之前看得见。
        let mut out = String::new();
        metrics.auth_duration.write(
            &mut out,
            "orbweb_auth_request_duration_seconds",
            "listener=\"auth-web\",site=\"gated\"",
        );
        assert!(
            out.contains(
                "orbweb_auth_request_duration_seconds_count{listener=\"auth-web\",site=\"gated\"} 4"
            ),
            "{out}"
        );
        // 桶是累计的:0.005 这一格只有那条 4ms 的,到 0.5 这一格把 20ms 与 400ms 那两条也算进来。
        assert!(
            out.contains("orbweb_auth_request_duration_seconds_bucket{listener=\"auth-web\",site=\"gated\",le=\"0.005\"} 1"),
            "那条 4ms 的该落在 0.005 这一格: {out}"
        );
        assert!(
            out.contains("orbweb_auth_request_duration_seconds_bucket{listener=\"auth-web\",site=\"gated\",le=\"0.5\"} 3"),
            "0.5 这一格把 20ms 与 400ms 那两条也算进来: {out}"
        );
        // 有闸答过话,那两个 family 才会出现在这份输出里(没配闸门的进程不该看到一串 0)。
        assert!(
            AUTH_SEEN.load(Ordering::Relaxed),
            "答过话就该把 family 打开"
        );
    }

    #[test]
    fn a_backend_keeps_its_own_time_failures_and_connections() {
        let metrics = backend("acct-a", "127.0.0.1:18091");
        metrics.record(0.02);
        metrics.failure(BackendFailure::Connect);
        metrics.failure(BackendFailure::Status);
        metrics.failure(BackendFailure::Status);
        metrics.connection(false);
        metrics.connection(true);
        metrics.connection(true);
        // 视图里缓存的那一份与注册表里的是同一个对象:同一 (组, 地址) 再取一次不会另起一账。
        assert!(Arc::ptr_eq(&metrics, &backend("acct-a", "127.0.0.1:18091")));
        // 换一个组就是另一格,哪怕地址相同:同一台机器在两组里的账不能并到一起。
        assert!(!Arc::ptr_eq(
            &metrics,
            &backend("acct-b", "127.0.0.1:18091")
        ));
        assert_eq!(
            metrics.failures[0].load(Ordering::Relaxed),
            1,
            "connect 那一格"
        );
        assert_eq!(
            metrics.failures[1].load(Ordering::Relaxed),
            2,
            "status 那一格"
        );
        assert_eq!(
            metrics.connections[0].load(Ordering::Relaxed),
            1,
            "新建的连接"
        );
        assert_eq!(
            metrics.connections[1].load(Ordering::Relaxed),
            2,
            "复用的连接"
        );
        let mut out = String::new();
        metrics.duration.write(
            &mut out,
            "orbweb_backend_duration_seconds",
            "upstream=\"acct-a\",backend=\"127.0.0.1:18091\"",
        );
        assert!(
            out.contains("orbweb_backend_duration_seconds_count{upstream=\"acct-a\",backend=\"127.0.0.1:18091\"} 1"),
            "{out}"
        );
    }

    #[test]
    fn a_status_becomes_a_class() {
        assert_eq!(StatusClass::of(200, false).label(), "2xx");
        assert_eq!(StatusClass::of(404, false).label(), "4xx");
        assert_eq!(StatusClass::of(502, false).label(), "5xx");
        // A 200 header whose body died is not a success.
        assert_eq!(StatusClass::of(200, true).label(), "err");
        // A protocol switch is its own class: neither a completed response nor a failure.
        assert_eq!(StatusClass::of(101, false).label(), "upgrade");
        // A 100 or 103 that never got a final response behind it is still no response, and an
        // upgrade that pingora says went wrong is still an error.
        assert_eq!(StatusClass::of(100, false).label(), "err");
        assert_eq!(StatusClass::of(103, false).label(), "err");
        assert_eq!(StatusClass::of(101, true).label(), "err");
        // Every class has a slot in the counter array, in the order they are rendered.
        for (want, class) in [
            ("2xx", StatusClass::S2),
            ("3xx", StatusClass::S3),
            ("4xx", StatusClass::S4),
            ("5xx", StatusClass::S5),
            ("upgrade", StatusClass::Upgrade),
            ("err", StatusClass::Err),
        ] {
            assert_eq!(class.label(), want);
            assert!(class.index() < 6, "{want} has no counter slot");
        }
    }

    #[test]
    fn a_name_keeps_its_counters_across_lookups() {
        let first = site("web", "round-trip");
        first.record(StatusClass::S2, 0.01);
        let again = site("web", "round-trip");
        assert!(
            Arc::ptr_eq(&first, &again),
            "the same handle, so a reload does not reset the count"
        );
        assert_eq!(
            again.requests[StatusClass::S2.index()].load(Ordering::Relaxed),
            1
        );
        // The same site on another listener is a different series.
        assert!(!Arc::ptr_eq(&first, &site("web-tls", "round-trip")));
    }

    #[test]
    fn retired_labels_expire_without_evicting_active_counters() {
        let registry = Registry::<SiteMetrics>::new();
        let active = registry.get("active", |m| m.site = "active".into());
        active.record(StatusClass::S2, 0.01);
        drop(registry.get("retired", |m| m.site = "retired".into()));
        let now = Instant::now();
        {
            let mut state = registry.state.lock().unwrap();
            state.prune(now);
            state.prune(now + RETIRED_RETENTION);
            assert!(!state.slots.contains_key("retired"));
            assert!(state.slots.contains_key("active"));
        }
        let again = registry.get("active", |_| {});
        assert!(Arc::ptr_eq(&active, &again));
        assert_eq!(
            again.requests[StatusClass::S2.index()].load(Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn retired_label_count_stays_bounded_under_name_churn() {
        let registry = Registry::<SiteMetrics>::new();
        let active = registry.get("active", |_| {});
        for i in 0..(MAX_RETIRED + 2 * REGISTRY_SWEEP_INTERVAL) {
            drop(registry.get(&format!("retired-{i}"), |_| {}));
        }
        let mut visible = 0;
        registry.visit(|_| visible += 1);
        assert!(visible <= MAX_RETIRED + 1, "{visible} labels remain");
        assert!(Arc::ptr_eq(&active, &registry.get("active", |_| {})));
    }

    #[test]
    fn a_label_value_is_escaped() {
        assert_eq!(escape("one.test"), "one.test");
        assert_eq!(escape("a\"b"), "a\\\"b");
        assert_eq!(escape("a\\b"), "a\\\\b");
        assert_eq!(escape("a\nb"), "a\\nb");
    }

    #[test]
    fn an_unknown_verdict_is_not_a_new_series() {
        let metrics = SiteMetrics::default();
        metrics.cache_verdict("HIT");
        metrics.cache_verdict("SOMETHING NEW");
        assert_eq!(metrics.cache_verdicts[0].load(Ordering::Relaxed), 1);
        assert_eq!(
            metrics
                .cache_verdicts
                .iter()
                .map(|c| c.load(Ordering::Relaxed))
                .sum::<u64>(),
            1,
            "the unknown verdict went nowhere rather than becoming a label value"
        );
    }
}

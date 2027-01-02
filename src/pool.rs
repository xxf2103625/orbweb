//! Backend pools: load balancing, active health checks, passive failure marking.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use pingora::lb::Backend;
use pingora::lb::discovery::ServiceDiscovery;
use pingora::lb::health_check::{HealthCheck, HttpHealthCheck, TcpHealthCheck};
use pingora::lb::selection::{
    BackendIter, BackendSelection, Consistent, Random, RoundRobin, UniqueIterator,
};
use pingora::lb::{Backends, HealthCheckService, HealthRegistry, LoadBalancer};
use pingora::prelude::{Result, background_service};
use pingora::protocols::l4::socket::SocketAddr;
use pingora::protocols::tls::ALPN;
use pingora::server::Server;
use pingora::server::ShutdownWatch;
use pingora::services::background::BackgroundService;
use pingora::upstreams::peer::HttpPeer;

use crate::config::{
    CircuitConfig, Config, HealthCheckKind, LbAlgorithm, NextUpstreamConfig, PassiveConfig,
    UpstreamConfig,
};
use pingora::http::RequestHeader;

static PICK_COUNTER: AtomicU64 = AtomicU64::new(0);
// Pingora's peer reuse hash omits custom CA certificates. Trust changes receive a fresh key;
// unchanged captured trust can continue using connections authenticated with that same trust.
static TRUST_GENERATION: AtomicU64 = AtomicU64::new(1);
/// Requests in flight per backend, the picture `least_conn` ranks on.
///
/// A request takes one count when its backend is chosen ([`InflightTable::track`]) and gives it
/// back when the request ends, which is the guard's `Drop`. The table outlives every selector
/// built over it: a reload rebuilds the balancer, and a load picture that reset to zero at that
/// moment would point a whole burst at whichever backend the new rotation happened to start on.
#[derive(Default)]
pub struct InflightTable {
    /// Keyed by the address itself. `SocketAddr` is `Hash` + `Eq`, so finding a backend's own
    /// counter needs no formatted spelling of it — which every attempt of every request was paying
    /// for, and `least_conn` paid once per backend per request.
    slots: RwLock<HashMap<SocketAddr, Arc<AtomicU64>>>,
}

/// Hands one count back when the request that took it is over.
pub struct InflightGuard {
    slot: Arc<AtomicU64>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.slot.fetch_sub(1, Ordering::Relaxed);
    }
}

impl InflightTable {
    /// Outstanding requests on one backend; zero for a backend nobody is using.
    pub fn count(&self, addr: &SocketAddr) -> u64 {
        self.slots
            .read()
            .ok()
            .and_then(|m| m.get(addr).map(|c| c.load(Ordering::Relaxed)))
            .unwrap_or(0)
    }

    /// Count one request against this backend until the returned guard is dropped.
    pub fn track(&self, addr: &SocketAddr) -> InflightGuard {
        // The common case is a backend that already has a slot, which a read lock answers; only
        // a first sight of an address pays for the write lock.
        {
            let slots = self.slots.read().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = slots.get(addr) {
                slot.fetch_add(1, Ordering::Relaxed);
                return InflightGuard {
                    slot: Arc::clone(slot),
                };
            }
        }
        let mut slots = match self.slots.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let slot = slots
            .entry(addr.clone())
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .clone();
        // Increment before collection while the write lock still protects membership.
        slot.fetch_add(1, Ordering::Relaxed);
        if slots.len() > 64 {
            slots.retain(|_, c| c.load(Ordering::Relaxed) > 0);
        }
        InflightGuard { slot }
    }

    /// 数一个在途,但如果这一数就越过 `cap`,立刻退回去并回答「满了」。
    ///
    /// 先加再看是故意的:先读再加会给每一条并发请求一次越界的机会,那样上限只是个建议而不是上限。
    /// 代价是满了的时候多一次自增自减,而那正是本来就该被拒的请求。
    pub fn try_track(&self, addr: &SocketAddr, cap: u64) -> Option<InflightGuard> {
        let guard = self.track(addr);
        if guard.slot.load(Ordering::Relaxed) > cap {
            drop(guard);
            None
        } else {
            Some(guard)
        }
    }
}

/// 重试预算的账本:最近一窗里发了多少尝试、其中多少是重试。
///
/// 窗口按**尝试数**而不是时间数:低流量的池里「最近 10 秒」可能只有三发,按比例限制等于随机拒绝,
/// 而按尝试数,同样的抖动在高流量下才配得上「风暴」这个名字。窗口滚满就两本账一起清零,与熔断窗口
/// 「滚掉就重新数」同一口径。头 [`RETRY_FREE`] 个尝试免检:一上来就按比例算,第一发失败连试都不试。
#[derive(Default)]
pub struct RetryBudget {
    attempts: AtomicU64,
    retries: AtomicU64,
}

/// 一窗多少个尝试。
const RETRY_WINDOW: u64 = 100;
/// 占比检查生效之前免检的尝试数。
const RETRY_FREE: u64 = 10;

impl RetryBudget {
    /// 记一个尝试。`retry` 表示「这一发是重试」——之前已经至少试过一条后端。
    pub fn note_attempt(&self, retry: bool) {
        let n = self.attempts.fetch_add(1, Ordering::Relaxed) + 1;
        if retry {
            self.retries.fetch_add(1, Ordering::Relaxed);
        }
        if n >= RETRY_WINDOW {
            // 两条线程同时看到窗口滚满也无所谓:清两次和清一次是同一件事。
            self.attempts.store(0, Ordering::Relaxed);
            self.retries.store(0, Ordering::Relaxed);
        }
    }

    /// 预算还够不够再重试一次。`budget` 是 0 就是没设预算,永远允许(现状行为)。
    pub fn allows(&self, budget: u8) -> bool {
        if budget == 0 {
            return true;
        }
        let attempts = self.attempts.load(Ordering::Relaxed);
        if attempts < RETRY_FREE {
            return true;
        }
        self.retries.load(Ordering::Relaxed) * 100 < (budget as u64) * attempts
    }
}

/// `least_conn`: the backend with the fewest requests in flight per unit of weight.
///
/// pingora 0.9 ships round robin, weighted random and ketama hashing and leaves this one as a
/// `// TODO` in its own selection module, so the ranking lives here, over [`InflightTable`] --
/// pingora's `BackendSelection` sees a key and a backend set, never who is busy.
pub struct LeastConn {
    backends: Vec<Backend>,
    table: Arc<InflightTable>,
}

/// The ranked candidates, best first; [`BackendIter`] hands out references into this `Vec`.
pub struct LeastConnIter {
    seq: Vec<Backend>,
    idx: usize,
}

impl BackendIter for LeastConnIter {
    fn next(&mut self) -> Option<&Backend> {
        let idx = self.idx;
        self.idx += 1;
        self.seq.get(idx)
    }
}

impl BackendSelection for LeastConn {
    type Iter = LeastConnIter;
    type Config = Arc<InflightTable>;

    fn build(backends: &BTreeSet<Backend>) -> Self {
        Self::build_with_config(backends, &Arc::default())
    }

    fn build_with_config(backends: &BTreeSet<Backend>, config: &Self::Config) -> Self {
        Self {
            backends: backends.iter().cloned().collect(),
            table: config.clone(),
        }
    }

    fn iter(self: &Arc<Self>, key: &[u8]) -> Self::Iter {
        // Ties are broken by the key, so a pool of idle backends still rotates between them
        // instead of pinning every request to the first one in the set.
        let mut seq = self.backends.clone();
        if !seq.is_empty() {
            // A caller may hand a shorter key than the `[u8; 16]` `select_key` builds; padding
            // beats panicking over a byte count on the request path.
            let mut seed = [0u8; 8];
            for (dst, src) in seed.iter_mut().zip(key) {
                *dst = *src;
            }
            let n = seq.len();
            seq.rotate_left((u64::from_le_bytes(seed) as usize) % n);
            // The `+ 1` is the request being placed, which is what nginx's `least_conn` divides:
            // without it two idle backends of different weight tie, and the heavier one earns
            // nothing for being heavier.
            // One read lock for the whole ranking, and no formatted addresses in it: asking
            // `count` per backend took N acquisitions and N `SocketAddr` renderings to read
            // numbers that are eight bytes wide, which at a thousand backends was the most
            // expensive thing a `least_conn` selection did.
            let counts = self.table.slots.read().ok();
            seq.sort_by_key(|b| {
                let inflight = counts
                    .as_ref()
                    .and_then(|m| m.get(&b.addr))
                    .map(|slot| slot.load(Ordering::Relaxed))
                    .unwrap_or(0)
                    + 1;
                inflight * 1000 / b.weight.max(1) as u64
            });
        }
        LeastConnIter { seq, idx: 0 }
    }
}

/// Discovery membership for the shared health service. Requests use immutable generation views,
/// not this mutable set; live old views keep their own targets registered with the health registry.
#[derive(Debug, Default)]
pub struct BackendSet {
    backends: ArcSwap<BTreeSet<Backend>>,
}

/// The handle the load balancer holds: a second reference to the same [`BackendSet`].
#[derive(Debug)]
struct BackendDiscovery {
    set: Arc<BackendSet>,
}

impl BackendSet {
    /// The pair one pool needs: the set orbweb mutates, and the box pingora reads.
    fn pair(backends: BTreeSet<Backend>) -> (Arc<BackendSet>, Box<BackendDiscovery>) {
        let set = Arc::new(BackendSet {
            backends: ArcSwap::from_pointee(backends),
        });
        let discovery = Box::new(BackendDiscovery { set: set.clone() });
        (set, discovery)
    }

    /// Replace the membership. The load balancer picks it up on its next refresh cycle, or
    /// immediately when a reload calls [`Pools::refresh`].
    fn set(&self, backends: BTreeSet<Backend>) {
        self.backends.store(Arc::new(backends));
    }

    /// The membership as the pool holds it right now, before any selector rebuild.
    fn membership(&self) -> Arc<BTreeSet<Backend>> {
        self.backends.load_full()
    }
}

#[async_trait]
impl ServiceDiscovery for BackendDiscovery {
    async fn discover(&self) -> Result<(BTreeSet<Backend>, HashMap<u64, bool>)> {
        // No readiness of our own: the active health check, if the upstream declares one, is
        // registered on the load balancer and reports readiness as usual.
        Ok((
            self.set.backends.load_full().as_ref().clone(),
            HashMap::new(),
        ))
    }
}

/// What a reload may change under an existing `upstreams:` entry.
///
/// One snapshot is attached to each generation's selector and retained through every request
/// attempt. The active health check itself remains owned by the shared probe service.
#[derive(Debug)]
pub struct UpstreamOptions {
    pub algorithm: LbAlgorithm,
    pub tls: bool,
    pub sni: String,
    pub verify_cert: bool,
    ca: Option<Arc<Box<[openssl::x509::X509]>>>,
    ca_source: Option<Arc<str>>,
    trust_generation: u64,
    pub h2: bool,
    pub connect_timeout: Option<Duration>,
    pub read_timeout: Option<Duration>,
    pub write_timeout: Option<Duration>,
    pub retries: usize,
    /// 每个后端同时在途的请求数上限,`0` 不限。见 [`InflightTable::try_track`]。
    pub max_conns: usize,
    /// 最近 100 个尝试里重试占比的上限,`0` 不限。状态在 [`UpstreamGroup::retry_budget`]。
    pub retry_budget: u8,
    /// Which upstream responses make a request go to another backend.
    pub next_upstream: NextUpstreamConfig,
    pub passive: PassiveConfig,
    /// 熔断的阈值。状态在 [`UpstreamGroup::breaker`] 上,这里只有配置 —— 与 `passive` 同一分工,
    /// 所以改这几个数不需要重建池。
    pub circuit: CircuitConfig,
}

impl UpstreamOptions {
    fn new(u: &UpstreamConfig) -> std::result::Result<Self, String> {
        // Fallback SNI: the backend host without its port. `strip_port` handles the bracketed
        // `[::1]:8443` form that a naive `split(':')` turns into `"["`.
        let sni = u
            .sni
            .clone()
            .unwrap_or_else(|| strip_port(u.servers.first().map(|s| s.addr()).unwrap_or("")));
        if u.tls && u.verify_cert && sni.is_empty() {
            return Err("TLS certificate verification requires a nonempty SNI".into());
        }
        let ca = if let Some(path) = &u.ca_file {
            let pem = u
                .ca_pem
                .as_deref()
                .ok_or_else(|| format!("{}: CA contents were not loaded", path.display()))?;
            let certs = openssl::x509::X509::stack_from_pem(pem.as_bytes())
                .map_err(|e| format!("{}: invalid CA bundle: {e}", path.display()))?;
            if certs.is_empty() {
                return Err(format!(
                    "{}: CA bundle contains no certificates",
                    path.display()
                ));
            }
            // Pingora constructs a store from this list with unwrap(); reject duplicates and other
            // store errors now instead of panicking during a live handshake.
            let mut store = openssl::x509::store::X509StoreBuilder::new()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            for cert in &certs {
                store
                    .add_cert(cert.clone())
                    .map_err(|e| format!("{}: {e}", path.display()))?;
            }
            Some(Arc::new(certs.into_boxed_slice()))
        } else {
            None
        };
        Ok(UpstreamOptions {
            algorithm: u.algorithm,
            tls: u.tls,
            sni,
            verify_cert: u.verify_cert,
            ca,
            ca_source: u.ca_file.as_ref().and(u.ca_pem.clone()),
            trust_generation: TRUST_GENERATION.fetch_add(1, Ordering::Relaxed),
            h2: u.h2,
            connect_timeout: u.connect_timeout,
            read_timeout: u.read_timeout,
            write_timeout: u.write_timeout,
            retries: u.retries,
            max_conns: u.max_conns,
            retry_budget: u.retry_budget,
            next_upstream: u.next_upstream.clone().unwrap_or_default(),
            passive: u.passive.clone().unwrap_or_default(),
            circuit: u.circuit.clone().unwrap_or_default(),
        })
    }
}

/// One `upstreams:` entry, ready to serve requests.
pub struct UpstreamGroup {
    pub name: String,
    /// Membership, swappable by a reload.
    backends: Arc<BackendSet>,
    /// 配置里写的那串地址(带权重),`backends` 是它展开后的数字结果。
    /// DNS 刷新要靠它才知道「这个池当初是从哪些名字来的」,以及该重新解析什么。
    sources: ArcSwap<Vec<ServerSource>>,
    /// 上一次成功解析(对纯数字的池就是建池那一刻)的时间。解析一直失败时这个年龄会涨,
    /// 日志里的告警按它说话。
    dns_ok_at: ArcSwap<std::time::Instant>,
    /// 解析失败的**累计**次数(不是连续次数):`orbweb_dns_failures_total` 的来源。日志说得了「这一轮
    /// 为什么没换地址」,说不了「这一小时失败了几次」—— 后者要一条曲线才看得出来。
    dns_failures: AtomicU64,
    balancer: Balancer,
    registry: Arc<HealthRegistry>,
    views: Mutex<Vec<Weak<UpstreamView>>>,
    passive: Passive,
    /// 整组的熔断状态。与 `passive` 一样只是状态,阈值每次从当前的 options 快照里读,所以
    /// `circuit:` 改完 reload 就生效,而开着的闸不会因为一次 reload 就合上。
    breaker: Breaker,
    opts: ArcSwap<UpstreamOptions>,
    /// Requests in flight per backend: what `least_conn` ranks on, and what `GET /status`
    /// reports for every pool whether or not that algorithm is configured.
    inflight: Arc<InflightTable>,
    /// 重试预算的账本。整组一本,与熔断同一分工:阈值每次从 options 快照读,所以改
    /// `retry_budget` 不需要重建池。
    retry_budget: RetryBudget,
    /// Upstream timing and attempt counts; see [`crate::metrics`].
    pub metrics: Arc<crate::metrics::UpstreamMetrics>,
}

/// The selection backends pingora 0.9 ships: `RoundRobin` and `Random` are both weight aware
/// (`Weighted<…>` under the hood), `Consistent` is ketama hashing over the selection key.
/// `LeastConn` is this crate's own ([`LeastConn`]), ranking on [`InflightTable`].
enum Balancer {
    RoundRobin(Arc<LoadBalancer<RoundRobin>>),
    Random(Arc<LoadBalancer<Random>>),
    IpHash(Arc<LoadBalancer<Consistent>>),
    LeastConn(Arc<LoadBalancer<LeastConn>>),
}

impl Balancer {
    #[cfg(test)]
    fn pick(
        &self,
        key: &[u8],
        max_iterations: usize,
        accept: impl Fn(&Backend, bool) -> bool,
    ) -> Option<Backend> {
        match self {
            Balancer::RoundRobin(lb) => lb.select_with(key, max_iterations, accept),
            Balancer::Random(lb) => lb.select_with(key, max_iterations, accept),
            Balancer::IpHash(lb) => lb.select_with(key, max_iterations, accept),
            Balancer::LeastConn(lb) => lb.select_with(key, max_iterations, accept),
        }
    }

    /// Pool size without cloning the backend set: `get_backend()` already hands back an
    /// `Arc`, and this runs on every selection attempt.
    #[cfg(test)]
    fn pool_size(&self) -> usize {
        match self {
            Balancer::RoundRobin(lb) => lb.backends().get_backend().len(),
            Balancer::Random(lb) => lb.backends().get_backend().len(),
            Balancer::IpHash(lb) => lb.backends().get_backend().len(),
            Balancer::LeastConn(lb) => lb.backends().get_backend().len(),
        }
    }

    /// The backend set as the running selectors see it, for the Admin API's status view.
    fn backends(&self) -> Arc<BTreeSet<Backend>> {
        match self {
            Balancer::RoundRobin(lb) => lb.backends().get_backend(),
            Balancer::Random(lb) => lb.backends().get_backend(),
            Balancer::IpHash(lb) => lb.backends().get_backend(),
            Balancer::LeastConn(lb) => lb.backends().get_backend(),
        }
    }

    /// The active health check's own verdict for one backend: the same answer selection consults,
    /// and `true` when the pool has no active check configured.
    fn ready(&self, backend: &Backend) -> bool {
        match self {
            Balancer::RoundRobin(lb) => lb.backends().ready(backend),
            Balancer::Random(lb) => lb.backends().ready(backend),
            Balancer::IpHash(lb) => lb.backends().ready(backend),
            Balancer::LeastConn(lb) => lb.backends().ready(backend),
        }
    }

    /// Re-read discovery and rebuild the selector now.
    async fn update(&self, name: &str) {
        let result = match self {
            Balancer::RoundRobin(lb) => lb.update().await,
            Balancer::Random(lb) => lb.update().await,
            Balancer::IpHash(lb) => lb.update().await,
            Balancer::LeastConn(lb) => lb.update().await,
        };
        if let Err(e) = result {
            log::warn!("upstream `{name}`: backend refresh failed: {e}");
        }
    }
}

impl UpstreamGroup {
    fn prune_passive(&self) {
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        let mut keep = BTreeSet::new();
        views.retain(|view| {
            if let Some(view) = view.upgrade() {
                keep.extend(view.backends.iter().cloned());
                true
            } else {
                false
            }
        });
        self.passive.forget_except(&keep);
    }

    /// Pick a backend that is both actively healthy and not passively marked down.
    ///
    /// `select_with` dedupes internally (`UniqueIterator`), so one pass over the pool is the
    /// whole search; a retry gets a different candidate from the perturbed key instead.
    #[cfg(test)]
    pub fn select(&self, key: &[u8]) -> Option<Backend> {
        // Enough iterations to walk the whole pool a couple of times even when several
        // backends are excluded.
        let max_iterations = self.balancer.pool_size().saturating_mul(4).max(8);
        let opts = self.opts.load_full();
        self.balancer.pick(key, max_iterations, |b, health| {
            health && self.passive.available(b, &opts.passive)
        })
    }

    /// Count this request against its backend until the returned guard is dropped. Every
    /// algorithm is counted, so the status view can show what each backend is carrying.
    pub fn track(&self, backend: &Backend) -> InflightGuard {
        self.inflight.track(&backend.addr)
    }

    /// Requests in flight on one backend, for the status view.
    pub fn inflight(&self, backend: &Backend) -> u64 {
        self.inflight.count(&backend.addr)
    }

    /// What the passive counters say about one backend, for the status view.
    pub fn passive_snapshot(&self, backend: &Backend) -> PassiveSnapshot {
        self.passive.snapshot(backend)
    }

    pub fn passive_available(&self, backend: &Backend) -> bool {
        let opts = self.opts.load_full();
        self.passive.available(backend, &opts.passive)
    }

    #[cfg(test)]
    pub fn note_failure(&self, backend: &Backend) {
        let opts = self.opts.load_full();
        self.passive.note_failure(backend, &opts.passive);
    }

    pub fn note_success(&self, backend: &Backend) {
        self.passive.note_success(backend);
    }

    /// Selection key: the client address for `ip_hash`, a rotating counter otherwise
    /// (round robin ignores the key, weighted random wants it to differ per request).
    /// `attempt` shifts the key so a retry walks on to the next backend instead of the one
    /// that just failed.
    #[cfg(test)]
    pub fn select_key(&self, client_ip: Option<IpAddr>, attempt: usize) -> [u8; 16] {
        selection_key(self.opts.load().algorithm, client_ip, attempt)
    }

    /// Build the upstream peer for a selected backend.
    #[cfg(test)]
    pub fn peer(&self, backend: &Backend) -> HttpPeer {
        peer_with_options(backend, &self.opts.load())
    }

    /// The per-request options in force right now.
    pub fn options(&self) -> Arc<UpstreamOptions> {
        self.opts.load_full()
    }
}

fn selection_key(algorithm: LbAlgorithm, client_ip: Option<IpAddr>, attempt: usize) -> [u8; 16] {
    let mut key = [0u8; 16];
    match (algorithm, client_ip) {
        (LbAlgorithm::IpHash, Some(IpAddr::V4(ip))) => {
            key[..4].copy_from_slice(&ip.octets());
            key[15] = attempt as u8;
        }
        (LbAlgorithm::IpHash, Some(IpAddr::V6(ip))) => {
            key.copy_from_slice(&ip.octets());
            key[15] ^= attempt as u8;
        }
        _ => {
            let n = PICK_COUNTER.fetch_add(1, Ordering::Relaxed);
            key[..8].copy_from_slice(&n.to_le_bytes());
        }
    }
    key
}

fn peer_with_options(backend: &Backend, opts: &UpstreamOptions) -> HttpPeer {
    let mut peer = HttpPeer::new(backend, opts.tls, opts.sni.clone());
    peer.options.connection_timeout = opts.connect_timeout;
    peer.options.read_timeout = opts.read_timeout;
    peer.options.write_timeout = opts.write_timeout;
    peer.options.verify_cert = opts.verify_cert;
    peer.options.verify_hostname = opts.verify_cert;
    peer.options.ca = opts.ca.clone();
    peer.group_key = opts.trust_generation;
    peer.options.alpn = upstream_alpn(opts.tls, opts.h2);
    peer
}

/// The wire protocol this group asks its backends for.
///
/// TLS keeps the negotiation: `ALPN::H2H1` offers `h2,h1` and the backend may decline into h1.
/// Plaintext has no negotiation to be had, so `h2: true` has to mean **h2c with prior knowledge**,
/// which in pingora is `ALPN::H2` — min http version 2. That is the whole switch: the connector
/// routes a peer whose min version is 2 to the h2 pool and skips the h1 reuse pool
/// (`connectors/http/mod.rs:106-133`), and the h2 connector, seeing plaintext with no ALPN, keeps
/// the h2 handshake anyway — "we trust the caller that the server speaks h2c"
/// (`connectors/http/v2.rs:350-373`). `ALPN::H2H1` would not do: its min version is 1, so a
/// plaintext peer with it lands on h1, which is what `h2: true` used to mean on a plaintext
/// backend, silently.
///
/// There is no fallback in this direction. An h1-only backend gets the h2 preface it cannot parse
/// and the connection fails at the transport; that is the point of the start-up warning
/// `src/config.rs` attaches to `tls: false` + `h2: true`.
fn upstream_alpn(tls: bool, h2: bool) -> ALPN {
    match (tls, h2) {
        (true, true) => ALPN::H2H1,
        (false, true) => ALPN::H2,
        (_, false) => ALPN::H1,
    }
}

#[derive(Clone)]
enum GenerationSelector {
    RoundRobin(Arc<RoundRobin>),
    Random(Arc<Random>),
    IpHash(Arc<Consistent>),
    LeastConn(Arc<LeastConn>),
}

impl GenerationSelector {
    fn new(group: &UpstreamGroup, backends: &BTreeSet<Backend>, algorithm: LbAlgorithm) -> Self {
        match algorithm {
            LbAlgorithm::RoundRobin => Self::RoundRobin(Arc::new(RoundRobin::build(backends))),
            LbAlgorithm::Random => Self::Random(Arc::new(Random::build(backends))),
            LbAlgorithm::IpHash => Self::IpHash(Arc::new(Consistent::build(backends))),
            LbAlgorithm::LeastConn => Self::LeastConn(Arc::new(LeastConn::build_with_config(
                backends,
                &group.inflight,
            ))),
        }
    }

    fn pick(&self, key: &[u8], max: usize, accept: impl Fn(&Backend) -> bool) -> Option<Backend> {
        fn choose<S: BackendSelection>(
            selector: &Arc<S>,
            key: &[u8],
            max: usize,
            accept: &impl Fn(&Backend) -> bool,
        ) -> Option<Backend>
        where
            S::Iter: BackendIter,
        {
            let mut iter = UniqueIterator::new(selector.iter(key), max);
            while let Some(backend) = iter.get_next() {
                if accept(&backend) {
                    return Some(backend);
                }
            }
            None
        }
        match self {
            Self::RoundRobin(selector) => choose(selector, key, max, &accept),
            Self::Random(selector) => choose(selector, key, max, &accept),
            Self::IpHash(selector) => choose(selector, key, max, &accept),
            Self::LeastConn(selector) => choose(selector, key, max, &accept),
        }
    }
}

/// One immutable selector and options snapshot, with health and counters shared across generations.
pub struct UpstreamView {
    pub name: String,
    pub metrics: Arc<crate::metrics::UpstreamMetrics>,
    /// 每个后端一格指标,建视图时按当时的后端集合建好。放在这里而不是每次请求去查全局注册表:
    /// 这一格每个回源请求都要摸一次,而注册表是一把锁。
    backend_metrics: BTreeMap<String, Arc<crate::metrics::BackendMetrics>>,
    group: Arc<UpstreamGroup>,
    backends: Arc<BTreeSet<Backend>>,
    selector: GenerationSelector,
    health: Backends,
    opts: Arc<UpstreamOptions>,
}

impl UpstreamView {
    fn shared(
        group: Arc<UpstreamGroup>,
        backends: BTreeSet<Backend>,
        selector: GenerationSelector,
        opts: Arc<UpstreamOptions>,
    ) -> Arc<Self> {
        let (_, discovery) = BackendSet::pair(backends.clone());
        let health = Backends::new_with_health_registry(discovery, Arc::clone(&group.registry));
        // Static discovery cannot suspend or fail. Only registry enrollment remains after disk
        // persistence; the selector itself was built during fallible candidate preparation.
        {
            let mut future = std::pin::pin!(health.update(|_| {}));
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            match Future::poll(future.as_mut(), &mut context) {
                std::task::Poll::Ready(Ok(())) => {}
                std::task::Poll::Ready(Err(error)) => {
                    panic!("static backend discovery failed: {error}")
                }
                std::task::Poll::Pending => {
                    panic!("static backend discovery unexpectedly suspended")
                }
            }
        }
        // 地址的写法与 `/status`、`orbweb_backend_healthy` 用的是同一个 `Display`,三处对得上。
        let backend_metrics: BTreeMap<String, Arc<crate::metrics::BackendMetrics>> = backends
            .iter()
            .map(|backend| {
                let addr = backend.addr.to_string();
                (addr.clone(), crate::metrics::backend(&group.name, &addr))
            })
            .collect();
        let view = Arc::new(Self {
            name: group.name.clone(),
            metrics: Arc::clone(&group.metrics),
            backend_metrics,
            group: Arc::clone(&group),
            backends: Arc::new(backends),
            selector,
            health,
            opts,
        });
        group
            .views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::downgrade(&view));
        view
    }

    pub fn select(&self, key: &[u8]) -> Option<Backend> {
        let cap = self.opts.max_conns as u64;
        self.selector.pick(
            key,
            self.backends.len().saturating_mul(4).max(8),
            |backend| {
                self.health.ready(backend)
                    && self.group.passive.available(backend, &self.opts.passive)
                    // 满了的后端先绕开。真正的上限在 [`track_capped`] 上收口 —— 这里只是一次便宜的
                    // 读,让「撞上限」只剩竞态那一点,而不是每个请求都要先撞一次再退回来。
                    && (cap == 0 || self.group.inflight(backend) < cap)
            },
        )
    }

    /// 数一个在途,但超过 `max_conns` 就不数,回答「满了」。
    pub fn track_capped(&self, backend: &Backend) -> Option<InflightGuard> {
        let cap = self.opts.max_conns as u64;
        if cap == 0 {
            return Some(self.group.track(backend));
        }
        self.group.inflight.try_track(&backend.addr, cap)
    }

    /// 记一个尝试(第一次选后端 `retry = false`,之后都是 `true`)。
    pub fn note_attempt(&self, retry: bool) {
        self.group.retry_budget.note_attempt(retry);
    }

    /// 重试预算还够不够。
    pub fn budget_allows_retry(&self) -> bool {
        self.group.retry_budget.allows(self.opts.retry_budget)
    }

    /// 这个后端的指标。地址不在表里(名字型后端集合换过地址)才走注册表兜底 —— 那条路上多一次
    /// 加锁,但它本来就不是热路径。
    pub fn backend_metrics(&self, backend: &Backend) -> Arc<crate::metrics::BackendMetrics> {
        let addr = backend.addr.to_string();
        self.backend_metrics
            .get(&addr)
            .map(Arc::clone)
            .unwrap_or_else(|| crate::metrics::backend(&self.name, &addr))
    }

    pub fn select_any(&self, key: &[u8]) -> Option<Backend> {
        self.selector
            .pick(key, self.backends.len().saturating_mul(4).max(8), |_| true)
    }

    pub fn backend_count(&self) -> usize {
        self.backends.len()
    }
    pub fn note_failure(&self, backend: &Backend) {
        self.group.passive.note_failure(backend, &self.opts.passive);
    }
    pub fn note_success(&self, backend: &Backend) {
        self.group.note_success(backend);
    }
    /// 整组的熔断状态(不是后端的)。
    pub fn breaker(&self) -> &Breaker {
        &self.group.breaker
    }
    pub fn options(&self) -> &UpstreamOptions {
        &self.opts
    }
    pub fn select_key(&self, client_ip: Option<IpAddr>, attempt: usize) -> [u8; 16] {
        selection_key(self.opts.algorithm, client_ip, attempt)
    }
    pub fn peer(&self, backend: &Backend) -> HttpPeer {
        peer_with_options(backend, &self.opts)
    }
}

/// The selectors and options belonging to a single published runtime generation.
pub(crate) struct PoolGeneration {
    groups: BTreeMap<String, Arc<UpstreamView>>,
}

impl PoolGeneration {
    pub(crate) fn get(&self, name: &str) -> Option<&Arc<UpstreamView>> {
        self.groups.get(name)
    }

    /// 域名后端的健康度。纯数字的池不出现:它没有可解析的东西,报一条 0 只是给曲线添噪。
    pub(crate) fn dns_status(&self) -> Vec<DnsStatus> {
        self.groups
            .values()
            .filter_map(|view| {
                let sources = view.group.sources.load();
                // 有没有域名后端只是筛子:名字几个不报 —— 它由配置决定,几乎不变,不值得占一条曲线。
                if !sources.iter().any(|(addr, _)| addr.is_name()) {
                    return None;
                }
                Some(DnsStatus {
                    name: view.name.clone(),
                    addresses: view.backends.len(),
                    age_secs: view.group.dns_ok_at.load().elapsed().as_secs(),
                    failures: view.group.dns_failures.load(Ordering::Relaxed),
                })
            })
            .collect()
    }

    pub(crate) fn status(&self) -> Vec<UpstreamStatus> {
        self.groups
            .values()
            .map(|view| UpstreamStatus {
                name: view.name.clone(),
                circuit_open: view.group.breaker.is_open(),
                max_conns: view.opts.max_conns,
                algorithm: algorithm_name(view.opts.algorithm),
                tls: view.opts.tls,
                h2: view.opts.h2,
                backends: view
                    .backends
                    .iter()
                    .map(|backend| {
                        let passive = view.group.passive.snapshot(backend);
                        BackendStatus {
                            addr: backend.addr.to_string(),
                            weight: backend.weight,
                            marked_down: !view.group.passive.available(backend, &view.opts.passive),
                            healthy: view.health.ready(backend),
                            passive_fails: passive.fails,
                            passive_down_secs_left: passive.down_secs_left,
                            inflight: view.group.inflight(backend),
                        }
                    })
                    .collect(),
            })
            .collect()
    }
}

fn algorithm_name(algorithm: LbAlgorithm) -> &'static str {
    match algorithm {
        LbAlgorithm::RoundRobin => "round_robin",
        LbAlgorithm::Random => "random",
        LbAlgorithm::IpHash => "ip_hash",
        LbAlgorithm::LeastConn => "least_conn",
    }
}

/// All pools, shared by every listener service.
pub struct Pools {
    groups: BTreeMap<String, Arc<UpstreamGroup>>,
    runtime: OnceLock<Arc<ArcSwap<crate::reload::RuntimeGeneration>>>,
}

/// One backend, as `GET /status` reports it.
#[derive(serde::Serialize)]
pub struct BackendStatus {
    pub addr: String,
    pub weight: usize,
    /// Passively marked down (connect failures) at the moment of the snapshot.
    pub marked_down: bool,
    /// The active health check's verdict, `true` when the pool has no active check configured.
    /// Kept apart from `marked_down` because the two have different fixes: one is the backend
    /// failing its check, the other is our own bookkeeping after live requests failed.
    pub healthy: bool,
    /// Connect failures counted since this backend last served a request successfully. It resets
    /// on success and on reaching `passive.fall`, so it is the count *towards* the next marking.
    pub passive_fails: usize,
    /// Seconds left before a passively marked backend is tried again; `None` when it is in
    /// rotation. The status page counts this down rather than guessing at `fail_timeout`.
    pub passive_down_secs_left: Option<u64>,
    /// Requests this backend is carrying right now.
    pub inflight: u64,
}

/// One `upstreams:` entry as the Admin API reports it.
#[derive(serde::Serialize)]
pub struct UpstreamStatus {
    pub name: String,
    pub algorithm: &'static str,
    /// Whether this group reaches its backends over TLS (`upstreams.<name>.tls`).
    pub tls: bool,
    /// Whether this group speaks HTTP/2 to its backends (`upstreams.<name>.h2`). With `tls` it is
    /// ALPN `h2,h1` and the backend may decline into h1; on a plaintext backend it is h2c with
    /// prior knowledge, which the backend cannot decline -- see [`upstream_alpn`].
    pub h2: bool,
    /// 熔断现在开着吗。开着就意味着 `/status` 被读到的这一刻,这一组正在把请求 503 掉 —— 这一格要
    /// 在管理页上看得见,因为「后端是健康的但闸开着」是两种都要看的状态,而指标要等到抓取。
    pub circuit_open: bool,
    /// `upstreams.<name>.max_conns`:每台后端同时在途的上限,`0` 不限。状态页要它才说得出
    /// 「这台是 2/2 满了」而不是「这台在途 2」—— 前者才是决定要不要加机器的数。
    pub max_conns: usize,
    pub backends: Vec<BackendStatus>,
}

/// 一个从域名后端建起来的池:配置里写了几个名字、当前解出几个地址、这批地址多久了、
/// 解析失败累计几次。地址年龄是运维真正要看的那一格 —— 解析一直失败时 orbweb 照旧用旧地址
/// (见 `docs/03` 的「域名后端」),曲线不告警就等于没人知道还在用多久以前解出来的机器。
#[derive(Debug)]
pub struct DnsStatus {
    pub name: String,
    /// 当前在用的地址数:一个名字解出几条 A/AAAA 就是几个后端。
    pub addresses: usize,
    /// 距上一次成功解析的秒数。
    pub age_secs: u64,
    /// 解析失败的累计次数。
    pub failures: u64,
}

impl Pools {
    #[cfg(test)]
    pub fn get(&self, name: &str) -> Option<&Arc<UpstreamGroup>> {
        self.groups.get(name)
    }

    /// No pools at all: for a test that only exercises the reload path, where no `upstreams:`
    /// entry is involved.
    #[cfg(test)]
    pub fn empty() -> Self {
        Pools {
            groups: BTreeMap::new(),
            runtime: OnceLock::new(),
        }
    }

    pub(crate) fn bind_runtime(&self, runtime: Arc<ArcSwap<crate::reload::RuntimeGeneration>>) {
        assert!(
            self.runtime.set(runtime).is_ok(),
            "pools already bound to a runtime"
        );
    }

    pub(crate) fn generation(&self) -> Arc<PoolGeneration> {
        Arc::new(PoolGeneration {
            groups: self
                .groups
                .iter()
                .map(|(name, group)| {
                    let backends = (*group.backends.membership()).clone();
                    let opts = group.options();
                    let selector = GenerationSelector::new(group, &backends, opts.algorithm);
                    (
                        name.clone(),
                        UpstreamView::shared(Arc::clone(group), backends, selector, opts),
                    )
                })
                .collect(),
        })
    }

    /// Exercise discovery independently in pool tests; live reloads publish through the runtime.
    #[cfg(test)]
    fn apply(&self, cfg: &Config) -> Result<(), Vec<String>> {
        self.prepare(cfg).map(|prepared| prepared.commit())
    }

    /// Resolve every backend and option without changing live discovery or selectors.
    pub(crate) fn prepare(&self, cfg: &Config) -> Result<PreparedPools<'_>, Vec<String>> {
        let mut updates = Vec::with_capacity(cfg.upstreams.len());
        for (name, u) in &cfg.upstreams {
            let Some(group) = self.groups.get(name) else {
                return Err(vec![format!(
                    "upstream `{name}` is new; restart the process to apply"
                )]);
            };
            // 同一条展开路径:reload 换后端列表时,域名也是在这里解析的(而不是在请求路径上)。
            let (backends, sources) = expand_servers(name, u).map_err(|errors| {
                if errors.is_empty() {
                    vec![format!("upstream `{name}`: no usable backend")]
                } else {
                    errors
                }
            })?;
            let mut opts =
                UpstreamOptions::new(u).map_err(|e| vec![format!("upstream `{name}`: {e}")])?;
            let old = group.options();
            // System roots can change independently of configuration, so a verified TLS reload
            // without a captured custom CA always starts a fresh trust generation.
            if (opts.ca_source.is_some() || !opts.tls || !opts.verify_cert)
                && opts.ca_source == old.ca_source
                && opts.tls == old.tls
                && opts.verify_cert == old.verify_cert
                && opts.sni == old.sni
                && opts.h2 == old.h2
            {
                opts.trust_generation = old.trust_generation;
            }
            let selector = GenerationSelector::new(group, &backends, opts.algorithm);
            updates.push(PoolUpdate {
                group,
                backends,
                sources,
                options: Arc::new(opts),
                selector,
            });
        }
        for name in self.groups.keys() {
            if !cfg.upstreams.contains_key(name) {
                return Err(vec![format!(
                    "upstream `{name}` was removed; restart the process to apply"
                )]);
            }
        }

        Ok(PreparedPools { updates })
    }

    /// Ask every load balancer to re-read its backends now rather than on its next refresh cycle.
    ///
    /// This updates the shared service's discovery view. Request selectors were already prepared
    /// and published atomically, and are not changed by this asynchronous refresh.
    pub async fn refresh(&self) {
        for group in self.groups.values() {
            group.balancer.update(&group.name).await;
        }
    }

    /// 重新解析所有含域名的池;后端集合真的变了才重新发布。
    ///
    /// 解析放在 `spawn_blocking` 里(getaddrinfo 是阻塞调用,不许占 worker),失败时**照旧用上一批
    /// 地址**并记下年龄:摘掉还能用的地址会把一次 DNS 抖动变成整站不可用,所以这里只告警不止损。
    /// 超过 [`DNS_STALE_WARN`] 还在失败就按窗升级成 error。
    pub async fn refresh_dns(&self) {
        let mut changed = false;
        for group in self.groups.values() {
            let sources = group.sources.load_full();
            if !sources.iter().any(|(a, _)| a.is_name()) {
                continue;
            }
            let owned = (*sources).clone();
            let name = group.name.clone();
            let resolved =
                tokio::task::spawn_blocking(move || expand_from_sources(&name, &owned)).await;
            let backends = match resolved {
                Ok(Ok(backends)) => backends,
                Ok(Err(errors)) => {
                    self.report_dns_failure(group, &errors.join("; "));
                    continue;
                }
                Err(e) => {
                    self.report_dns_failure(group, &format!("resolver task: {e}"));
                    continue;
                }
            };
            group.dns_ok_at.store(Arc::new(std::time::Instant::now()));
            if *group.backends.membership() != backends {
                let addrs: Vec<String> = backends.iter().map(|b| b.addr.to_string()).collect();
                log::info!(
                    "upstream `{}`: dns refresh, backends now {}",
                    group.name,
                    addrs.join(", ")
                );
                group.backends.set(backends);
                group.balancer.update(&group.name).await;
                changed = true;
            }
        }
        if changed {
            self.republish_pools();
        }
    }

    fn report_dns_failure(&self, group: &UpstreamGroup, reason: &str) {
        group.dns_failures.fetch_add(1, Ordering::Relaxed);
        let age = group.dns_ok_at.load().elapsed();
        let line = format!("upstream `{}`: dns refresh failed: {reason}", group.name);
        if age >= DNS_STALE_WARN {
            if let Some(note) = pingora::utils::log_window::note(&format!("dns:{}", group.name)) {
                log::error!(
                    "{line}{note}; the addresses in use are {} s old",
                    age.as_secs()
                );
            }
        } else {
            log::warn!(
                "{line}; keeping the addresses in use, {} s old",
                age.as_secs()
            );
        }
    }

    /// 把当前后端集合发布成新的 runtime 快照 —— 只换 `pools`,`sites` 与证书原样带着走。
    /// 请求各自钉在旧快照上跑完,新请求看到新后端,所以这一步不需要等任何连接。
    fn republish_pools(&self) {
        let Some(runtime) = self.runtime.get() else {
            return;
        };
        let current = runtime.load_full();
        runtime.store(Arc::new(crate::reload::RuntimeGeneration {
            tables: current.tables.clone(),
            pools: self.generation(),
            certs: current.certs.clone(),
        }));
    }

    /// 域名后端的指标视图:只报有域名后端的池。
    pub fn dns_status(&self) -> Vec<DnsStatus> {
        if let Some(runtime) = self.runtime.get() {
            return runtime.load().pools.dns_status();
        }
        self.groups
            .values()
            .filter_map(|group| {
                let sources = group.sources.load();
                if !sources.iter().any(|(addr, _)| addr.is_name()) {
                    return None;
                }
                Some(DnsStatus {
                    name: group.name.clone(),
                    addresses: group.balancer.backends().iter().count(),
                    age_secs: group.dns_ok_at.load().elapsed().as_secs(),
                    failures: group.dns_failures.load(Ordering::Relaxed),
                })
            })
            .collect()
    }

    /// Snapshot of every pool: which backends are in it and which are marked down.
    pub fn status(&self) -> Vec<UpstreamStatus> {
        if let Some(runtime) = self.runtime.get() {
            return runtime.load().pools.status();
        }
        self.groups
            .values()
            .map(|group| UpstreamStatus {
                name: group.name.clone(),
                circuit_open: group.breaker.is_open(),
                max_conns: group.options().max_conns,
                algorithm: match group.options().algorithm {
                    // `weighted` is not a separate algorithm: weights are honoured by the
                    // round-robin and random balancers, so this names the balancer.
                    LbAlgorithm::RoundRobin => "round_robin",
                    LbAlgorithm::Random => "random",
                    LbAlgorithm::IpHash => "ip_hash",
                    LbAlgorithm::LeastConn => "least_conn",
                },
                tls: group.options().tls,
                h2: group.options().h2,
                backends: group
                    .balancer
                    .backends()
                    .iter()
                    .map(|backend| BackendStatus {
                        addr: backend.addr.to_string(),
                        weight: backend.weight,
                        marked_down: !group.passive_available(backend),
                        healthy: group.balancer.ready(backend),
                        passive_fails: group.passive_snapshot(backend).fails,
                        passive_down_secs_left: group.passive_snapshot(backend).down_secs_left,
                        inflight: group.inflight(backend),
                    })
                    .collect(),
            })
            .collect()
    }
}

/// Validate pools even when structural changes mean they can only be staged for a restart.
pub(crate) fn validate_candidate(cfg: &Config) -> std::result::Result<(), Vec<String>> {
    let mut errors = Vec::new();
    for (name, upstream) in &cfg.upstreams {
        if upstream.servers.is_empty() {
            errors.push(format!("upstream `{name}`: no usable backend"));
        }
        for server in &upstream.servers {
            // 域名后端不是错误:预检不查 DNS(与 `orbweb check` 同一口径),解析在建池与发布时做
            // (`expand_servers`),那里解不开会拒绝这次 reload 并点名是哪个后端。
            // 把名字交给 `Backend::new_with_weight` 正是 `src/dns.rs` 顶部禁掉的那条 —— 它下面就是
            // `to_socket_addrs().unwrap()`,拿到非法字面量时报的是「invalid socket addr」,和真实原因
            // (这是个域名)毫不相干。6.109 之前后端一律是数字地址,这条没人踩;`ai_proxy` 合成的池
            // 主机永远是域名,于是管理口每一次写入都被判成配置无效。
            // 权重不在这里查:`Config::validate` 已经管 1..=1000。
            let parsed = match crate::dns::parse_server_addr(server.addr()) {
                Ok(parsed) => parsed,
                Err(e) => {
                    errors.push(format!("upstream `{name}`: {e}"));
                    continue;
                }
            };
            let crate::dns::ServerAddr::Numeric(addr) = parsed else {
                continue;
            };
            // `Backend::new_with_weight` 收的是字符串,自己再解析一次 —— 走到这里的只能是数字字面量,
            // 形状由上面那步保证。
            let addr = addr.to_string();
            if let Err(e) = Backend::new_with_weight(&addr, server.weight()) {
                errors.push(format!("upstream `{name}`: {addr}: {e}"));
            }
        }
        if let Err(e) = UpstreamOptions::new(upstream) {
            errors.push(format!("upstream `{name}`: {e}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

struct PoolUpdate<'a> {
    group: &'a Arc<UpstreamGroup>,
    backends: BTreeSet<Backend>,
    /// 配置里写的地址:刷新要用,reload 换了列表也得跟着换。
    sources: Vec<ServerSource>,
    options: Arc<UpstreamOptions>,
    selector: GenerationSelector,
}

/// A validated pool update; publishing it cannot fail.
pub(crate) struct PreparedPools<'a> {
    updates: Vec<PoolUpdate<'a>>,
}

impl PreparedPools<'_> {
    pub(crate) fn generation(&self) -> Arc<PoolGeneration> {
        Arc::new(PoolGeneration {
            groups: self
                .updates
                .iter()
                .map(|update| {
                    (
                        update.group.name.clone(),
                        UpstreamView::shared(
                            Arc::clone(update.group),
                            update.backends.clone(),
                            update.selector.clone(),
                            Arc::clone(&update.options),
                        ),
                    )
                })
                .collect(),
        })
    }

    pub(crate) fn publish(self) {
        self.commit_inner(false);
    }

    #[cfg(test)]
    fn commit(self) {
        self.commit_inner(true);
    }

    fn commit_inner(self, forget_removed: bool) {
        for PoolUpdate {
            group,
            backends,
            sources,
            options,
            ..
        } in self.updates
        {
            if *group.backends.membership() != backends {
                let addrs: Vec<String> = backends.iter().map(|b| b.addr.to_string()).collect();
                log::info!(
                    "upstream `{}`: backends now {}",
                    group.name,
                    addrs.join(", ")
                );
            }
            if forget_removed {
                group.passive.forget_except(&backends);
            }
            group.backends.set(backends);
            // 列表换了就把「配置里写的是什么」一起换掉,否则刷新会照旧解析上一批名字。
            group.sources.store(Arc::new(sources));
            group.dns_ok_at.store(Arc::new(std::time::Instant::now()));
            group.opts.store(options);
            if !forget_removed {
                group.prune_passive();
            }
        }
    }
}

/// 一个配置里写的后端地址和它的权重。
type ServerSource = (crate::dns::ServerAddr, usize);

/// 把配置里的后端列表展开成 pingora 的 `Backend`。
///
/// 数字地址原样用;域名在这里解析成它**当前**的全部地址(排序去重,所以同一份配置每次得到同一个
/// 后端顺序 —— 否则一次重启换了 A 记录的顺序就能让一致性哈希把所有键重新分布一遍)。一个域名解析出
/// N 个地址就是 N 个后端,各自带配置里写的权重。
///
/// 绝不允许把主机名交给 `Backend::new_with_weight`(它下面就是 `HttpPeer::new` 那条
/// `to_socket_addrs().unwrap()`,见 `src/dns.rs` 顶部):解析必须在这里做完并且已经变成数字。
///
/// 配置列表 → (数字后端, 配置里写的地址)。后者要存进池里,刷新时才知道该重新解析什么。
///
/// 解析发生在建池与 reload 发布时,不在请求路径上,也不在 `orbweb check` 里(预检不查外网);
/// 之后由 [`Pools::refresh_dns`] 每 [`DNS_REFRESH_INTERVAL`] 重新解析一次。
fn expand_servers(
    name: &str,
    u: &UpstreamConfig,
) -> Result<(BTreeSet<Backend>, Vec<ServerSource>), Vec<String>> {
    let mut sources: Vec<ServerSource> = Vec::with_capacity(u.servers.len());
    let mut errors: Vec<String> = Vec::new();
    for s in &u.servers {
        match crate::dns::parse_server_addr(s.addr()) {
            Ok(a) => sources.push((a, s.weight())),
            Err(e) => errors.push(format!("upstream `{name}`: {e}")),
        }
    }
    let backends = match expand_from_sources(name, &sources) {
        Ok(b) => b,
        Err(e) => {
            errors.extend(e);
            BTreeSet::new()
        }
    };
    if errors.is_empty() && backends.is_empty() {
        errors.push(format!("upstream `{name}`: no usable backend"));
    }
    if errors.is_empty() {
        Ok((backends, sources))
    } else {
        Err(errors)
    }
}

/// 配置里的地址列表(带权重),丢开解析不了的 —— 报错是 [`expand_servers`] 的事,这里只给
/// 测试与状态展示用的一份视图。
#[cfg(test)]
fn configured_sources(u: &UpstreamConfig) -> Vec<ServerSource> {
    u.servers
        .iter()
        .filter_map(|s| {
            crate::dns::parse_server_addr(s.addr())
                .ok()
                .map(|a| (a, s.weight()))
        })
        .collect()
}

/// 把「配置里写的地址」展开成数字后端。解析失败在这里汇总成错误,由调用方决定是拒绝启动、
/// 拒绝这次 reload,还是照旧用上一批地址(刷新的做法)。
fn expand_from_sources(
    name: &str,
    sources: &[ServerSource],
) -> Result<BTreeSet<Backend>, Vec<String>> {
    let mut backends: BTreeSet<Backend> = BTreeSet::new();
    let mut errors: Vec<String> = Vec::new();
    for (addr, weight) in sources {
        let addrs = match crate::dns::resolve(addr) {
            Ok(a) => a,
            Err(e) => {
                errors.push(format!("upstream `{name}`: {e}"));
                continue;
            }
        };
        for a in addrs {
            let text = a.to_string();
            match Backend::new_with_weight(&text, *weight) {
                Ok(b) => {
                    backends.insert(b);
                }
                Err(e) => errors.push(format!("upstream `{name}`: {a}: {e}")),
            }
        }
    }
    if errors.is_empty() {
        Ok(backends)
    } else {
        Err(errors)
    }
}

/// 域名后端重新解析的节拍,和 `docs/03` 写的一致;只有含域名的池会被碰。
const DNS_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
/// 解析连续失败到多久开始按窗告警(约三次没成功)。地址照旧在用,所以这是告警而不是止损:
/// 把还能用的旧地址摘掉,会把一次 DNS 抖动变成整站不可用。
const DNS_STALE_WARN: Duration = Duration::from_secs(180);

/// Build every pool and register a background health-check service per pool.
pub fn build_pools(cfg: &Config, server: &mut Server) -> Result<Arc<Pools>, Vec<String>> {
    let mut errors = Vec::new();
    let mut groups: BTreeMap<String, Arc<UpstreamGroup>> = BTreeMap::new();

    for (name, u) in &cfg.upstreams {
        let (backends, sources) = match expand_servers(name, u) {
            Ok(pair) => pair,
            Err(e) => {
                errors.extend(e);
                continue;
            }
        };
        let opts = match UpstreamOptions::new(u) {
            Ok(opts) => opts,
            Err(e) => {
                errors.push(format!("upstream `{name}`: {e}"));
                continue;
            }
        };
        let hc = match make_health_check(u, &opts) {
            Ok(hc) => hc,
            Err(e) => {
                errors.push(format!("upstream `{name}`: {e}"));
                continue;
            }
        };
        let interval = u
            .health_check
            .as_ref()
            .map(|h| h.interval)
            .unwrap_or(Duration::from_secs(10));

        let configured = backends.len();
        let registry = health_registry();
        if let Some(hc) = hc {
            registry.set_health_check(hc);
            let mut checks = HealthCheckService::new(Arc::clone(&registry));
            checks.health_check_frequency = Some(interval);
            server.add_service(background_service(&format!("health:{name}"), checks));
        }
        let (backends, discovery) = BackendSet::pair(backends);
        // One table per pool, shared between the balancer that ranks on it and the group that
        // counts onto it: a reload rebuilds the balancer, the load picture carries over.
        let inflight = Arc::new(InflightTable::default());
        let balancer = match u.algorithm {
            LbAlgorithm::RoundRobin => Balancer::RoundRobin(spawn(
                discovery,
                Arc::clone(&registry),
                interval,
                name,
                server,
                None,
            )),
            LbAlgorithm::Random => Balancer::Random(spawn(
                discovery,
                Arc::clone(&registry),
                interval,
                name,
                server,
                None,
            )),
            LbAlgorithm::IpHash => Balancer::IpHash(spawn(
                discovery,
                Arc::clone(&registry),
                interval,
                name,
                server,
                None,
            )),
            LbAlgorithm::LeastConn => Balancer::LeastConn(spawn(
                discovery,
                Arc::clone(&registry),
                interval,
                name,
                server,
                Some(inflight.clone()),
            )),
        };

        let group = Arc::new(UpstreamGroup {
            name: name.clone(),
            backends,
            sources: ArcSwap::from_pointee(sources),
            dns_ok_at: ArcSwap::from_pointee(std::time::Instant::now()),
            dns_failures: AtomicU64::new(0),
            balancer,
            registry,
            views: Mutex::new(Vec::new()),
            inflight,
            metrics: crate::metrics::upstream(name),
            // Counters only: the thresholds are read from the options snapshot on every call, so
            // `passive:` can be changed by a reload too.
            passive: Passive::default(),
            breaker: Breaker::new(name.clone(), crate::metrics::upstream(name)),
            retry_budget: RetryBudget::default(),
            opts: ArcSwap::from_pointee(opts),
        });
        log::info!(
            "upstream `{name}`: {} backend(s), algorithm {:?}, health check {}",
            configured,
            u.algorithm,
            match &u.health_check {
                Some(h) if h.enabled => format!("{:?}", h.kind),
                _ => "passive only".into(),
            }
        );
        groups.insert(name.clone(), group);
    }

    if !errors.is_empty() {
        return Err(errors);
    }
    let named = groups
        .values()
        .any(|group| group.sources.load().iter().any(|(a, _)| a.is_name()));
    let pools = Arc::new(Pools {
        groups,
        runtime: OnceLock::new(),
    });
    if named {
        // 只有真的把后端写成域名的进程才多这一个后台服务。
        server.add_service(background_service(
            "dns-refresh",
            DnsRefresh::new(Arc::clone(&pools)),
        ));
    }
    Ok(pools)
}

/// 后台任务:按固定节拍重新解析含域名的后端(见 [`Pools::refresh_dns`])。
pub(crate) struct DnsRefresh {
    pools: Arc<Pools>,
    interval: Duration,
}

impl DnsRefresh {
    fn new(pools: Arc<Pools>) -> Self {
        DnsRefresh {
            pools,
            interval: DNS_REFRESH_INTERVAL,
        }
    }
}

#[async_trait]
impl BackgroundService for DnsRefresh {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        log::info!(
            "dns: re-resolving name-based backends every {} s",
            self.interval.as_secs()
        );
        let mut tick = tokio::time::interval(self.interval);
        // 建池那一刻已经解析过一次,第一拍(立刻到会)跳过,免得刚启动就重做一遍同样的解析。
        tick.tick().await;
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tick.tick() => self.pools.refresh_dns().await,
            }
        }
    }
}

fn health_registry() -> Arc<HealthRegistry> {
    Arc::new(HealthRegistry::with_equivalence(|backend| {
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        backend.addr.hash(&mut hash);
        hash.finish()
    }))
}

fn make_shared_balancer<S>(
    discovery: Box<BackendDiscovery>,
    registry: Arc<HealthRegistry>,
    config: Option<S::Config>,
) -> LoadBalancer<S>
where
    S: BackendSelection + 'static,
    S::Iter: BackendIter,
{
    LoadBalancer::from_backends_with_config(
        Backends::new_with_health_registry(discovery, registry),
        config,
    )
}

/// Build a `LoadBalancer` and register its discovery service.
fn spawn<S>(
    discovery: Box<BackendDiscovery>,
    registry: Arc<HealthRegistry>,
    interval: Duration,
    name: &str,
    server: &mut Server,
    config: Option<S::Config>,
) -> Arc<LoadBalancer<S>>
where
    S: BackendSelection + Send + Sync + 'static,
    S::Iter: BackendIter,
{
    let mut lb = make_shared_balancer(discovery, registry, config);
    lb.update_frequency = Some(interval);
    // The background service is what populates the pool: its first run performs service
    // discovery, and with a health check installed it then keeps re-checking. Skipping it
    // would leave the pool empty, so it is registered even without a health check.
    let service = background_service(&format!("backends:{name}"), lb);
    let task = service.task();
    server.add_service(service);
    task
}

fn make_health_check(
    u: &UpstreamConfig,
    opts: &UpstreamOptions,
) -> Result<Option<Box<dyn HealthCheck + Send + Sync>>, String> {
    let Some(hc) = u.health_check.as_ref().filter(|h| h.enabled) else {
        return Ok(None);
    };
    let check: Box<dyn HealthCheck + Send + Sync> = match hc.kind {
        HealthCheckKind::Tcp => {
            let mut check = match (&hc.sni, hc.tls) {
                (Some(sni), true) => TcpHealthCheck::new_tls(sni),
                _ => TcpHealthCheck::new(),
            };
            check.consecutive_failure = hc.fall;
            check.consecutive_success = hc.rise;
            // Pingora's peer template verifies by default; a self-signed backend that real
            // traffic accepts (`verify_cert: false`) has to be accepted by the probe too, or
            // every probe fails TLS and the backend is pinned unhealthy forever.
            check.peer_template.options.verify_cert = u.verify_cert;
            check.peer_template.options.verify_hostname = u.verify_cert;
            check.peer_template.options.ca = opts.ca.clone();
            if let Some(timeout) = u.connect_timeout {
                check.peer_template.options.connection_timeout = Some(timeout);
            }
            check
        }
        HealthCheckKind::Http => {
            let host = hc
                .host
                .clone()
                .or_else(|| u.sni.clone())
                .unwrap_or_else(|| strip_port(u.servers.first().map(|s| s.addr()).unwrap_or("")));
            let mut check = HttpHealthCheck::new(&host, hc.tls);
            if hc.tls
                && let Some(sni) = &hc.sni
            {
                // `HttpHealthCheck::new` reuses the Host header value as SNI; keep them apart.
                check.peer_template.sni = sni.clone();
            }
            check.peer_template.options.verify_cert = u.verify_cert;
            check.peer_template.options.verify_hostname = u.verify_cert;
            check.peer_template.options.ca = opts.ca.clone();
            check.peer_template.group_key = opts.trust_generation;
            check.consecutive_failure = hc.fall;
            check.consecutive_success = hc.rise;
            check.reuse_connection = true;
            check.port_override = hc.port;
            let mut req = RequestHeader::build("GET", hc.path.as_bytes(), Some(1))
                .map_err(|e| format!("health check path `{}`: {e}", hc.path))?;
            req.append_header("Host", host.clone())
                .map_err(|e| format!("health check host `{host}`: {e}"))?;
            req.append_header("User-Agent", concat!("orbweb/", env!("CARGO_PKG_VERSION")))
                .ok();
            check.req = req;
            check.peer_template.options.connection_timeout = u.connect_timeout;
            check.peer_template.options.read_timeout =
                u.read_timeout.or(Some(Duration::from_secs(5)));
            Box::new(check)
        }
    };
    Ok(Some(check))
}

fn strip_port(addr: &str) -> String {
    if let Some(rest) = addr.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("").to_string();
    }
    addr.split(':').next().unwrap_or("").to_string()
}

/// Passive failure marking: a backend that fails `fall` connects in a row is skipped for
/// `fail_timeout`, independent of the active checks.
///
/// Only the counters live here. The thresholds are passed in from the pool's current options on
/// every call, so editing `passive:` takes effect on reload, and so a reload does not forget which
/// backend was just failing.
#[derive(Debug, Default)]
struct Passive {
    state: Mutex<BTreeMap<SocketAddr, PassiveState>>,
    /// Whether something may be marked down. A healthy fleet leaves this `false` for the whole
    /// life of the process, and that is worth a flag: [`Passive::note_success`] runs on every
    /// successful response and [`Passive::available`] on every selection candidate, so without it
    /// every request takes this pool's mutex several times to discover there is nothing to clear
    /// and nothing to skip. Over-marking costs a lock; under-marking would serve a backend the
    /// pool thinks is down, so it is set before the entry is written and again after.
    marked: AtomicBool,
}

#[derive(Debug)]
struct PassiveState {
    fails: usize,
    down_until: Option<Instant>,
}

/// What `passive:` currently thinks of one backend, for `GET /status`.
#[derive(Debug, Default)]
pub struct PassiveSnapshot {
    pub fails: usize,
    pub down_secs_left: Option<u64>,
}

impl Passive {
    /// Forget every backend the pool no longer has. Only a successful request clears a counter, so
    /// an address that left the pool keeps its entry for the life of the process, and one that
    /// comes back later would inherit a `down_until` from before it left -- skipped for a while
    /// for a failure nobody remembers making.
    fn forget_except(&self, keep: &BTreeSet<Backend>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let addresses: BTreeSet<_> = keep.iter().map(|backend| &backend.addr).collect();
        state.retain(|address, _| addresses.contains(address));
        self.marked.store(!state.is_empty(), Ordering::Relaxed);
    }

    /// The counters for one backend, with the cooldown already turned into "seconds left".
    fn snapshot(&self, backend: &Backend) -> PassiveSnapshot {
        let state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return PassiveSnapshot::default(),
        };
        let Some(entry) = state.get(&backend.addr) else {
            return PassiveSnapshot::default();
        };
        // An expired cooldown is not a marked-down backend: `available` already let it back in, so
        // reporting `Some(0)` here would show a countdown that has nothing left to count.
        let left = entry
            .down_until
            .map(|until| until.saturating_duration_since(Instant::now()).as_secs())
            .filter(|secs| *secs > 0);
        PassiveSnapshot {
            fails: entry.fails,
            down_secs_left: left,
        }
    }

    fn available(&self, backend: &Backend, cfg: &PassiveConfig) -> bool {
        if !cfg.enabled || !self.marked.load(Ordering::Relaxed) {
            return true;
        }
        let Ok(state) = self.state.lock() else {
            return true; // poisoned lock: fall back to trusting the active checks
        };
        match state.get(&backend.addr).and_then(|s| s.down_until) {
            Some(until) => until <= Instant::now(),
            None => true,
        }
    }

    fn note_failure(&self, backend: &Backend, cfg: &PassiveConfig) {
        if !cfg.enabled {
            return;
        }
        self.marked.store(true, Ordering::Relaxed);
        let fall = cfg.fall.max(1);
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let entry = state.entry(backend.addr.clone()).or_insert(PassiveState {
            fails: 0,
            down_until: None,
        });
        entry.fails += 1;
        // Again with the entry in place: a `note_success` that emptied the table between the
        // store above and this lock would otherwise have cleared the flag behind our back.
        self.marked.store(true, Ordering::Relaxed);
        if entry.fails >= fall {
            entry.fails = 0;
            entry.down_until = Some(Instant::now() + cfg.fail_timeout);
            // 全后端都连不上时,是客户端流量在替我们数失败:每个请求都可能把这条再刷一遍。
            // 按后端开窗,一分钟一条,键的基数就是后端数。
            let line = format!(
                "backend {} marked down for {:?} after {} connect failures",
                backend.addr, cfg.fail_timeout, fall
            );
            if let Some(note) =
                pingora::utils::log_window::note(&format!("pool:down:{}", backend.addr))
            {
                log::warn!("{line}{note}");
            }
        }
    }

    fn note_success(&self, backend: &Backend) {
        if !self.marked.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state
            .get(&backend.addr)
            .is_some_and(|s| s.fails != 0 || s.down_until.is_some())
        {
            state.remove(&backend.addr);
        }
        if state.is_empty() {
            self.marked.store(false, Ordering::Relaxed);
        }
    }
}

/// 熔断:整组一个状态机。
///
/// 与 [`Passive`] 是两层,故意不合并:那一层挪开**一台**后端,这一层在**整组**都在失败时不再联系
/// 任何后端 —— 后端因此有口气,客户端也早点拿到 503 而不是每条都等一次连接超时。
///
/// 状态只有「开着」与「开到什么时候」两格,半开不是第三个状态:它就是「开闸到期了,而探测位还没占满」。
/// 阈值不存进来,每次调用从当前的 options 快照读 —— 与 `Passive` 同一分工,于是 reload 改得动阈值,
/// 而开着的闸不会因为一次 reload 就合上。
#[derive(Debug)]
pub struct Breaker {
    /// 选路每个请求都要问一次门,所以「没开闸」必须能无锁答出来(与 `Passive::marked` 同一手法)。
    open: std::sync::atomic::AtomicBool,
    state: Mutex<BreakerState>,
    /// 半开时占着的探测位。放在原子量里而不是锁里:拿到位子的人要把守卫带回请求上下文,而那条请求
    /// 可能被客户端掐断、被超时切掉、被 panic 掀掉 —— 还位子这件事只有 `Drop` 靠得住。
    probes: Arc<AtomicUsize>,
    name: String,
    metrics: Arc<crate::metrics::UpstreamMetrics>,
}

/// 没有 `Default`:`Instant` 没有默认值,而窗口起点必须在建池那一刻就定下来(否则第一窗从
/// 「进程还没开始数」的时刻起算,`minimum_requests` 会被一整个静默期喂满)。
#[derive(Debug)]
struct BreakerState {
    /// 开闸到什么时候;`None` 是关着。
    until: Option<std::time::Instant>,
    /// 这一窗的起点与两本账。
    window: std::time::Instant,
    requests: u64,
    failures: u64,
}

/// 这一发要不要放过去,见 [`Breaker::shed`]。
pub enum Shed {
    /// 闸是关的,或者这一发就是探测。
    No,
    /// 这一发是探测。守卫要挂在请求上下文上,请求结束才还位子。
    Probe(ProbeGuard),
    /// 开闸期间,直接拒。`retry_after` 是还要开多久,写进答话的 `Retry-After`。
    Open { retry_after: Duration },
}

// 手写而不是 derive:守卫那一格真正要说的是「占着一个探测位」,而不是把一个 Arc 打进日志。
impl std::fmt::Debug for Shed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Shed::No => f.write_str("No"),
            Shed::Probe(_) => f.write_str("Probe(占着一个探测位)"),
            Shed::Open { retry_after } => f
                .debug_struct("Open")
                .field("retry_after", retry_after)
                .finish(),
        }
    }
}

/// 占着一个半开探测位。
pub struct ProbeGuard {
    probes: Arc<AtomicUsize>,
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        self.probes.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Breaker {
    pub(crate) fn new(name: String, metrics: Arc<crate::metrics::UpstreamMetrics>) -> Breaker {
        Breaker {
            open: std::sync::atomic::AtomicBool::new(false),
            state: Mutex::new(BreakerState {
                until: None,
                window: std::time::Instant::now(),
                requests: 0,
                failures: 0,
            }),
            probes: Arc::new(AtomicUsize::new(0)),
            name,
            metrics,
        }
    }

    /// 闸现在开着吗(供 `/status` 与指标看,不代表这一发会不会被拒)。
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }

    /// 这一发要不要放过去。
    pub fn shed(&self, cfg: &CircuitConfig) -> Shed {
        if !cfg.enabled || !self.open.load(Ordering::Relaxed) {
            return Shed::No;
        }
        let Ok(state) = self.state.lock() else {
            return Shed::No; // 锁被掀了:宁可放行也不要卡死在闸门上
        };
        let Some(until) = state.until else {
            return Shed::No; // 有人刚合闸
        };
        let left = until.saturating_duration_since(std::time::Instant::now());
        if !left.is_zero() {
            return Shed::Open { retry_after: left };
        }
        // 到期:抢一个探测位。抢不到照旧拒 —— 半开不是「全放」,一起冲进去正是开闸要挡的事。
        // `fetch_add` 之后退回,比 CAS 循环好读:多算一次加法换来的是不会写错的重试环。
        let taken = self.probes.fetch_add(1, Ordering::Relaxed);
        if taken >= cfg.probes.max(1) {
            self.probes.fetch_sub(1, Ordering::Relaxed);
            // 位子被别的探测占了。给一个短的 `Retry-After`:探测多半马上就回来,而这一发的客户端
            // 不该按整个 `open_for` 去等。
            return Shed::Open {
                retry_after: Duration::from_millis(50),
            };
        }
        Shed::Probe(ProbeGuard {
            probes: Arc::clone(&self.probes),
        })
    }

    /// 一次尝试的结果。`probe` 说「这一发是探测」。
    ///
    /// **开闸期间只有探测的结果算数**:开闸之前就已经发出去的那几条(慢后端、重试到一半)会陆续回来,
    /// 让它们记账的话,一条迟到的成功就能把刚要合的闸拉开,而它证明的是过去而不是现在。
    pub fn record(&self, ok: bool, probe: bool, cfg: &CircuitConfig) {
        if !cfg.enabled {
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let open = state.until.is_some();
        if open && !probe {
            return;
        }
        if state.window.elapsed() >= cfg.window {
            state.window = std::time::Instant::now();
            state.requests = 0;
            state.failures = 0;
        }
        state.requests += 1;
        if !ok {
            state.failures += 1;
        }
        if open {
            // 半开的结论:一条成功就合闸,一条失败就再开 `open_for`。
            if ok {
                self.close(&mut state, "探测成功");
            } else {
                self.trip(&mut state, cfg, "探测仍然失败");
            }
            return;
        }
        if state.requests < cfg.minimum_requests {
            return;
        }
        // 浮点只用来算阈值,比较留给整数:0.3 这种写不出来的二进制小数不该决定开不开闸。
        let threshold = cfg.error_rate * state.requests as f64;
        if state.failures as f64 + 1e-9 >= threshold {
            let why = format!(
                "{} 发里失败 {} 发,到线 {:.0}%",
                state.requests,
                state.failures,
                cfg.error_rate * 100.0
            );
            self.trip(&mut state, cfg, &why);
        }
    }

    /// 开闸与合闸都**不重置探测位计数**:那位可能正被一条还活着的请求占着,清零之后它的 `Drop`
    /// 会把计数减成回绕的巨数,于是探测位永远占满、闸再也出不来。位子只由 `ProbeGuard::drop` 还。
    fn trip(&self, state: &mut BreakerState, cfg: &CircuitConfig, why: &str) {
        state.until = Some(std::time::Instant::now() + cfg.open_for);
        state.window = std::time::Instant::now();
        state.requests = 0;
        state.failures = 0;
        let was_open = self.open.swap(true, Ordering::Relaxed);
        self.metrics.breaker_open();
        if !was_open {
            log::warn!(
                "upstream `{}`: circuit OPEN for {:?} —— {why}",
                self.name,
                cfg.open_for
            );
        } else {
            log::debug!(
                "upstream `{}`: circuit re-opened for {:?} —— {why}",
                self.name,
                cfg.open_for
            );
        }
    }

    fn close(&self, state: &mut BreakerState, why: &str) {
        state.until = None;
        state.window = std::time::Instant::now();
        state.requests = 0;
        state.failures = 0;
        let was_open = self.open.swap(false, Ordering::Relaxed);
        self.metrics.breaker_closed();
        if was_open {
            log::info!("upstream `{}`: circuit CLOSED —— {why}", self.name);
        }
    }
}

#[test]
fn a_breaker_opens_only_on_enough_evidence_and_closes_on_a_probe() {
    let cfg = CircuitConfig {
        enabled: true,
        error_rate: 0.5,
        minimum_requests: 4,
        window: Duration::from_secs(60),
        open_for: Duration::from_millis(60),
        probes: 1,
    };
    let breaker = Breaker::new("t".into(), crate::metrics::upstream("breaker-unit-test"));
    // 低样本不开闸:三发全失败也不动(默认 minimum_requests 挡的就是这种抖动)。
    for _ in 0..3 {
        breaker.record(false, false, &cfg);
    }
    assert!(!breaker.is_open(), "样本不够就不该开闸");
    breaker.record(false, false, &cfg);
    assert!(breaker.is_open(), "4 发全失败、阈值 50%,该开闸");
    // 开闸期间不探测、也不放人过去。
    match breaker.shed(&cfg) {
        Shed::Open { .. } => {}
        other => panic!("开闸期间不该放行: {other:?}"),
    }
    // 开闸期间的旧结果不算数:一条迟到的成功不能把闸拉开。
    breaker.record(true, false, &cfg);
    assert!(breaker.is_open(), "迟到的一般成功不算探测");
    // 到期以后放探测;探测位只有一个,第二条要被拒。
    std::thread::sleep(Duration::from_millis(80));
    let probe = match breaker.shed(&cfg) {
        Shed::Probe(guard) => guard,
        other => panic!("到期就该放探测: {other:?}"),
    };
    match breaker.shed(&cfg) {
        Shed::Open { retry_after } => assert!(retry_after < Duration::from_secs(1)),
        other => panic!("探测位占满了就该拒: {other:?}"),
    }
    // 探测失败 → 再开。注意此时第一条探测的守卫**还活着**:开闸不能把探测位清零,否则那条请求
    // 结束时的 `Drop` 会把计数减成回绕的巨数,探测位从此永远占满、闸再也出不来。
    breaker.record(false, true, &cfg);
    assert!(breaker.is_open(), "探测失败就该再开一阵");
    drop(probe);
    // 位子还回去了,所以下一期照样放得进探测。
    std::thread::sleep(Duration::from_millis(80));
    let second = match breaker.shed(&cfg) {
        Shed::Probe(guard) => guard,
        other => panic!("守卫还回去以后就该再放探测: {other:?}"),
    };
    breaker.record(true, true, &cfg);
    assert!(!breaker.is_open(), "探测成功就该合闸");
    assert!(matches!(breaker.shed(&cfg), Shed::No), "合闸以后照常放行");
    drop(second);
}

#[cfg(test)]
mod tests {
    use super::*;
    use pingora::lb::selection::RoundRobin;
    use pingora::upstreams::peer::Peer as _;
    use std::path::PathBuf;

    #[test]
    fn a_plaintext_h2_backend_is_asked_for_h2c_prior_knowledge() {
        // 断的是两个版本号,不是枚举本身:pingora 的分流就看这两个数
        // (`connectors/http/mod.rs:106-133` 把 min=2 的 peer 交给 h2 池并跳过 h1 复用池,
        // `connectors/http/v2.rs:350-373` 对明文且 min=2 的连接照做 h2 握手)。
        let versions = |tls: bool, h2: bool| {
            let a = upstream_alpn(tls, h2);
            (a.get_min_http_version(), a.get_max_http_version())
        };
        assert_eq!(
            versions(false, true),
            (2, 2),
            "明文 + h2 = h2c 预置知识,没有退路"
        );
        assert_eq!(
            versions(true, true),
            (1, 2),
            "TLS + h2 还是 ALPN h2,h1:后端不接就自己退回 h1"
        );
        assert_eq!(versions(false, false), (1, 1), "没开 h2 就是 h1");
        assert_eq!(versions(true, false), (1, 1), "TLS 没开 h2 也是 h1");
    }

    #[test]
    fn a_named_backend_becomes_its_resolved_numeric_addresses() {
        let u = upstream("servers: [localhost:8080]");
        let (backends, sources) = expand_servers("named", &u).expect("localhost resolves anywhere");
        assert!(sources[0].0.is_name(), "配置里写的还是那个名字");
        // 交给 pingora 的必须是数字地址:主机名一路走到 `HttpPeer::new` 就是拿 panic 赌解析。
        // `Backend::addr` 是 pingora 自己的 SocketAddr 枚举,能 parse 回 std 的就一定是数字形式。
        let numeric: Vec<std::net::SocketAddr> = backends
            .iter()
            .map(|b| {
                b.addr
                    .to_string()
                    .parse()
                    .expect("a numeric address, never a name")
            })
            .collect();
        assert!(!numeric.is_empty());
        for a in &numeric {
            assert_eq!(a.port(), 8080, "the configured port survives");
            assert!(a.ip().is_loopback(), "{a}");
        }
    }

    #[test]
    fn a_name_is_the_fallback_sni_for_peers_that_do_not_set_one() {
        // `UpstreamOptions` 的回退 SNI 取第一个后端去端口;写成域名时它终于是一个名字而不是 IP。
        // (`Config::validate` 另有规矩:`verify_cert` 打开时仍要求显式 `sni:`,那是校验层的事。)
        let u = upstream("servers: [localhost:8080]\ntls: true");
        let opts = UpstreamOptions::new(&u).expect("options");
        assert_eq!(opts.sni, "localhost", "the fallback SNI is the name");
    }

    #[test]
    fn a_named_pool_keeps_its_membership_across_a_refresh() {
        let pools = pools(&[("named", &upstream("servers: [localhost:8080]"))]);
        let group = pools.get("named").expect("the pool exists");
        let before: Vec<String> = group
            .backends
            .membership()
            .iter()
            .map(|b| b.addr.to_string())
            .collect();
        refresh_dns(&pools);
        let after: Vec<String> = group
            .backends
            .membership()
            .iter()
            .map(|b| b.addr.to_string())
            .collect();
        assert_eq!(before, after, "重新解析同一个名字不该换来另一批地址");
    }

    #[test]
    fn the_connection_cap_is_a_cap_not_a_suggestion() {
        let table = InflightTable::default();
        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let first = table.try_track(&addr, 2).expect("第一条在途");
        assert_eq!(table.count(&addr), 1);
        let second = table.try_track(&addr, 2).expect("第二条在途");
        assert!(
            table.try_track(&addr, 2).is_none(),
            "第三条就该被拒:上限是上限,不是建议"
        );
        assert_eq!(
            table.count(&addr),
            2,
            "被拒的那一条要把刚拿到的计数退回去,不然拒一次就漏一格"
        );
        drop(first);
        assert_eq!(table.count(&addr), 1);
        let third = table.try_track(&addr, 2).expect("退了一个就该进一个");
        assert_eq!(table.count(&addr), 2);
        drop((second, third));
        assert_eq!(table.count(&addr), 0);
    }

    #[test]
    fn the_retry_budget_stops_amplifying_after_its_share() {
        // 不设预算就是现状:永远允许。
        let off = RetryBudget::default();
        for _ in 0..50 {
            off.note_attempt(true);
        }
        assert!(off.allows(0), "`retry_budget: 0` 就是不设限");

        // 头 RETRY_FREE 个尝试免检:一上来就按比例算,第一发失败会连试都不试。
        let fresh = RetryBudget::default();
        for _ in 0..RETRY_FREE {
            assert!(fresh.allows(1), "免检额度之内不该拦");
            fresh.note_attempt(true);
        }
        assert!(!fresh.allows(1), "窗口里全是重试,占比 1% 的预算就该按住了");

        // 占比本身。
        let half = RetryBudget::default();
        for i in 0..40 {
            half.note_attempt(i % 2 == 0);
        }
        assert!(!half.allows(20), "重试占一半,20% 的预算该拦住");
        let few = RetryBudget::default();
        for i in 0..40 {
            few.note_attempt(i == 0);
        }
        assert!(few.allows(20), "40 个尝试里只重试过一次,20% 的预算不该拦");

        // 窗口滚满就重新数:风暴过去了别把闸门永久焊死。
        let rolled = RetryBudget::default();
        for i in 0..RETRY_WINDOW {
            rolled.note_attempt(i % 2 == 0);
        }
        assert_eq!(
            rolled.attempts.load(Ordering::Relaxed),
            0,
            "窗口滚满两本账都要清零"
        );
        assert!(rolled.allows(20), "新窗口从头数起");
    }

    #[test]
    fn a_numeric_pool_is_left_alone_by_the_refresh() {
        let u = upstream("servers: [127.0.0.1:8080]");
        let pools = pools(&[("plain", &u)]);
        let group = pools.get("plain").expect("the pool exists");
        // 手工把集合改成和配置不一样:纯数字的池没有名字要解析,刷新不许把它覆盖回去。
        let other = Backend::new("127.0.0.1:9999").expect("numeric backend");
        group.backends.set(BTreeSet::from([other.clone()]));
        refresh_dns(&pools);
        assert!(
            group.backends.membership().contains(&other),
            "数字池不该被重解析动到"
        );
    }

    #[test]
    fn a_reload_moves_the_sources_the_refresh_will_use() {
        let old = upstream("servers: [localhost:8080]");
        let pools = pools(&[("named", &old)]);
        let fresh = upstream("servers: [127.0.0.1:9090]");
        pools
            .apply(&config(&[("named", &fresh)]))
            .expect("the reload applies");
        let sources = pools.get("named").expect("the pool").sources.load();
        assert_eq!(sources.len(), 1);
        assert!(
            !sources[0].0.is_name(),
            "列表换成数字地址之后,刷新不该再去解析老名字"
        );
    }

    #[test]
    fn an_unresolvable_name_refuses_the_pool_instead_of_panicking() {
        let u = upstream("servers: [no-such-host.invalid:443]");
        let errors = expand_servers("gone", &u).expect_err(".invalid must not resolve");
        assert!(
            errors.iter().any(|e| e.contains("no-such-host.invalid")),
            "{errors:?}"
        );
    }

    #[test]
    fn the_weight_of_a_name_carries_onto_every_address_it_resolves_to() {
        let u = upstream("servers:\n  - addr: localhost:8080\n    weight: 7");
        let (backends, _) = expand_servers("weighted", &u).expect("localhost resolves");
        assert!(
            backends.iter().all(|b| b.weight == 7),
            "{:?}",
            backends.iter().map(|b| b.weight).collect::<Vec<_>>()
        );
    }

    #[test]
    fn collection_keeps_new_and_reused_active_slots_visible() {
        let table = Arc::new(InflightTable::default());
        let backends: Vec<_> = (0..70)
            .map(|i| Backend::new(&format!("127.0.0.1:{}", 20000 + i)).unwrap())
            .collect();
        let held: Vec<_> = backends.iter().map(|b| table.track(&b.addr)).collect();
        for b in &backends {
            assert_eq!(table.count(&b.addr), 1);
        }
        let second = table.track(&backends[0].addr);
        assert_eq!(table.count(&backends[0].addr), 2);
        drop(second);
        drop(held);
        let newcomer = Backend::new("127.0.0.1:20100").unwrap();
        let guard = table.track(&newcomer.addr);
        assert_eq!(table.count(&newcomer.addr), 1);
        assert_eq!(table.slots.read().unwrap().len(), 1);
        drop(guard);
    }

    #[test]
    fn concurrent_tracking_and_collection_preserve_counts() {
        let table = Arc::new(InflightTable::default());
        let address = Backend::new("127.0.0.1:21000").unwrap().addr;
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let mut threads = Vec::new();
        for worker in 0..2 {
            let table = Arc::clone(&table);
            let barrier = Arc::clone(&barrier);
            let address = address.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                let held = table.track(&address);
                for i in 0..80 {
                    let other =
                        Backend::new(&format!("127.0.0.1:{}", 22000 + worker * 100 + i)).unwrap();
                    drop(table.track(&other.addr));
                }
                barrier.wait();
                barrier.wait();
                drop(held);
            }));
        }
        barrier.wait();
        barrier.wait();
        assert_eq!(table.count(&address), 2);
        barrier.wait();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(table.count(&address), 0);
    }

    /// `least_conn` ranks on the in-flight table, so the ranking is testable without a listener:
    /// fill the table, ask for an order, read it back.
    #[test]
    fn least_conn_prefers_the_backend_carrying_less() {
        let table = Arc::new(InflightTable::default());
        let busy = Backend::new_with_weight("127.0.0.1:19001", 1).expect("test backend");
        let idle = Backend::new_with_weight("127.0.0.1:19002", 1).expect("test backend");
        let mut set = BTreeSet::new();
        set.insert(busy.clone());
        set.insert(idle.clone());
        let sel = Arc::new(LeastConn::build_with_config(&set, &table));

        let _held: Vec<_> = (0..3).map(|_| table.track(&busy.addr)).collect();
        assert_eq!(table.count(&busy.addr), 3);

        let mut iter = sel.iter(b"any-key");
        assert_eq!(
            iter.next().map(|b| b.addr.to_string()).as_deref(),
            Some("127.0.0.1:19002"),
            "the quiet one is first"
        );
        assert_eq!(
            iter.next().map(|b| b.addr.to_string()).as_deref(),
            Some("127.0.0.1:19001"),
            "and the busy one is the fallback, not dropped"
        );

        // The guard is the whole bookkeeping: handing them back is what empties the counter.
        drop(_held);
        assert_eq!(table.count(&busy.addr), 0);
    }

    /// The empty-table fast path is the one thing here that marking can get wrong: `available`
    /// answers from the flag before it takes the lock, so a mark that failed to raise the flag
    /// would keep serving a backend the pool believes is down. Nothing else covers it — the
    /// end-to-end scripts never take a backend down.
    #[test]
    fn passive_marking_beats_the_empty_table_fast_path() {
        let passive = Passive::default();
        let backend = Backend::new_with_weight("127.0.0.1:19003", 1).expect("test backend");
        let cfg = PassiveConfig {
            enabled: true,
            fall: 2,
            fail_timeout: Duration::from_secs(60),
        };

        assert!(
            passive.available(&backend, &cfg),
            "nothing has failed yet, and the fast path is what answers"
        );
        passive.note_failure(&backend, &cfg);
        assert!(
            passive.available(&backend, &cfg),
            "one failure is below `fall`, the backend stays in"
        );
        passive.note_failure(&backend, &cfg);
        assert!(
            !passive.available(&backend, &cfg),
            "the second failure marks it down, and the flag went up with it"
        );
        assert!(
            passive.snapshot(&backend).down_secs_left.is_some(),
            "and `/status` says how long it stays down"
        );

        passive.note_success(&backend);
        assert!(
            passive.available(&backend, &cfg),
            "a success clears the mark"
        );
        assert_eq!(
            passive.snapshot(&backend).fails,
            0,
            "and the counter with it"
        );

        // The other way the table empties: a reload dropped the backend. Its cooldown must not
        // outlive its membership, and the flag has to go back down with the entry.
        passive.note_failure(&backend, &cfg);
        passive.note_failure(&backend, &cfg);
        assert!(!passive.available(&backend, &cfg), "down again");
        passive.forget_except(&BTreeSet::new());
        assert!(
            passive.available(&backend, &cfg),
            "a backend the pool no longer has is not held down"
        );
    }

    /// Weight is the divisor, not a decoration: an idle backend with three times the weight takes
    /// three times what the light one may take before it stops being the quieter choice.
    #[test]
    fn least_conn_divides_the_count_by_weight() {
        let table = Arc::new(InflightTable::default());
        let light = Backend::new_with_weight("127.0.0.1:19001", 1).expect("test backend");
        let heavy = Backend::new_with_weight("127.0.0.1:19002", 3).expect("test backend");
        let mut set = BTreeSet::new();
        set.insert(light.clone());
        set.insert(heavy.clone());
        let sel = Arc::new(LeastConn::build_with_config(&set, &table));

        let _held: Vec<_> = (0..2).map(|_| table.track(&heavy.addr)).collect();
        let mut iter = sel.iter(b"any-key");
        assert_eq!(
            iter.next().map(|b| b.addr.to_string()).as_deref(),
            Some("127.0.0.1:19002"),
            "2 in flight on weight 3 is quieter than 0 (+this one) on weight 1"
        );
    }

    /// Nothing in flight must not mean everything on one backend: the key breaks ties, so an idle
    /// pool still rotates.
    #[test]
    fn least_conn_rotates_when_everything_is_idle() {
        let table = Arc::new(InflightTable::default());
        let mut set = BTreeSet::new();
        for port in [19001u16, 19002, 19003] {
            set.insert(Backend::new(&format!("127.0.0.1:{port}")).expect("test backend"));
        }
        let sel = Arc::new(LeastConn::build_with_config(&set, &table));
        let picks: std::collections::HashSet<String> = (0..12)
            .map(|i| {
                let key = (i as u64).to_le_bytes();
                sel.iter(&key).next().expect("a backend").addr.to_string()
            })
            .collect();
        assert!(
            picks.len() > 1,
            "an idle pool spread over {picks:?}, not pinned to one backend"
        );
    }

    /// 预检不许把域名后端当成非法地址:6.109 的域名后端与 `ai_proxy` 合成的池都写名字,
    /// 而管理口的每一次写入都过 `validate_candidate`。这条测试不碰 DNS:名字解不解开都不该报错。
    #[test]
    fn validate_candidate_takes_name_based_backends() {
        let named = upstream("servers:\n  - rotating.test:41199\n");
        assert!(validate_candidate(&config(&[("named", &named)])).is_ok());
        let numeric = upstream("servers:\n  - 192.0.2.9:8080\n");
        assert!(validate_candidate(&config(&[("numeric", &numeric)])).is_ok());
        // 真的写坏了还是要说:形状错误在预检就拦下,不必等到建池(`parse_server_addr` 先查 `/`,
        // 所以带 scheme 的写法先撞上「不许带路径」那一条)
        let schemed = upstream("servers:\n  - https://192.0.2.9:8080\n");
        let errors = validate_candidate(&config(&[("schemed", &schemed)])).unwrap_err();
        assert!(
            errors[0].contains("https://192.0.2.9:8080")
                && errors[0].contains("must not contain a path"),
            "{errors:?}"
        );
    }

    /// An `upstreams:` entry written the way an operator writes it, so the tests exercise the
    /// same fields the configuration file does.
    fn upstream(text: &str) -> UpstreamConfig {
        serde_yaml_ng::from_str(text).expect("upstream config parses")
    }

    fn config(entries: &[(&str, &UpstreamConfig)]) -> Config {
        Config {
            path: PathBuf::new(),
            server: crate::config::ServerConfig::default(),
            listen: Vec::new(),
            upstreams: entries
                .iter()
                .map(|(name, u)| (name.to_string(), (*u).clone()))
                .collect(),
            sites: Vec::new(),
            files: Vec::new(),
            includes: Vec::new(),
            mime: crate::mime::MimeTable::builtin_arc(),
        }
    }

    /// 只有域名后端才有 DNS 可报:纯数字的池不进这条曲线(报一条 0 只是给告警添噪)。
    #[test]
    fn dns_status_reports_only_name_based_pools() {
        let named = upstream("servers:\n  - localhost:18080\n");
        let numeric = upstream("servers:\n  - 127.0.0.1:18080\n");
        let pools = pools(&[("named", &named), ("numeric", &numeric)]);
        let rows = pools.dns_status();
        assert_eq!(rows.len(), 1, "纯数字的池没有 DNS 可报: {rows:?}");
        let row = &rows[0];
        assert_eq!(row.name, "named");
        assert!(row.addresses >= 1, "localhost 至少解出一个地址: {row:?}");
        assert_eq!(row.failures, 0);
        // 失败计数要在写告警那一处加一:日志与曲线说的是同一件事,否则「日志刷了一屏而曲线不动」
        // 这种分歧只能靠人对日志。
        pools.report_dns_failure(pools.get("named").unwrap(), "test: no address resolved");
        let rows = pools.dns_status();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].failures, 1,
            "解析失败要计进 orbweb_dns_failures_total: {rows:?}"
        );
        assert!(
            rows[0].age_secs < 5,
            "地址年龄从上一次成功解析算起: {rows:?}"
        );
    }

    /// Pools built the way `build_pools` builds them, minus the `Server` that registering the
    /// background service needs: what a reload changes is the data the pools read, not the
    /// services, and these tests are about the data.
    fn pools(entries: &[(&str, &UpstreamConfig)]) -> Arc<Pools> {
        let cfg = config(entries);
        let mut groups = BTreeMap::new();
        for (name, u) in &cfg.upstreams {
            // 和建池走同一条展开:域名要解析成数字地址,不能直接把名字交给 `Backend`。
            let backends = expand_from_sources(name, &configured_sources(u))
                .expect("the configured addresses expand");
            let (backends, discovery) = BackendSet::pair(backends);
            let registry = health_registry();
            let lb = Arc::new(make_shared_balancer::<RoundRobin>(
                discovery,
                Arc::clone(&registry),
                None,
            ));
            groups.insert(
                name.clone(),
                Arc::new(UpstreamGroup {
                    name: name.clone(),
                    backends,
                    sources: ArcSwap::from_pointee(configured_sources(u)),
                    dns_ok_at: ArcSwap::from_pointee(std::time::Instant::now()),
                    dns_failures: AtomicU64::new(0),
                    balancer: Balancer::RoundRobin(lb),
                    registry,
                    views: Mutex::new(Vec::new()),
                    passive: Passive::default(),
                    breaker: Breaker::new(name.clone(), crate::metrics::upstream(name)),
                    retry_budget: RetryBudget::default(),
                    opts: ArcSwap::from_pointee(UpstreamOptions::new(u).expect("valid options")),
                    inflight: Arc::new(InflightTable::default()),
                    metrics: crate::metrics::upstream(name),
                }),
            );
        }
        let pools = Arc::new(Pools {
            groups,
            runtime: OnceLock::new(),
        });
        // The first discovery, which in production the background service performs when the
        // service starts: until then the selectors are empty.
        refresh(&pools);
        pools
    }

    /// The membership as the running selector sees it, which is what a request is balanced over.
    fn serving(group: &UpstreamGroup) -> Vec<String> {
        let mut addrs: Vec<String> = group
            .balancer
            .backends()
            .iter()
            .map(|b| b.addr.to_string())
            .collect();
        addrs.sort();
        addrs
    }

    /// Run one discovery + selector rebuild, which is what the pool's background service does on
    /// its first run and what `Pools::refresh` does after a reload.
    fn refresh(pools: &Pools) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(pools.refresh());
    }

    /// 同上,跑一次 DNS 刷新。`pools()` 自己已经在一个 runtime 里 `block_on` 过,所以这里也得
    /// 另起一个 —— 在 `#[tokio::test]` 里调 `pools()` 会撞「runtime 里再起 runtime」。
    fn refresh_dns(pools: &Pools) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(pools.refresh_dns());
    }

    #[test]
    fn a_backend_that_leaves_the_pool_leaves_its_counter_behind() {
        let pools = pools(&[("app", &upstream("servers: [\"127.0.0.1:9001\"]"))]);
        let group = pools.get("app").expect("the pool is there").clone();
        let gone = Backend::new_with_weight("127.0.0.1:9001", 1).expect("backend");
        let cfg = PassiveConfig {
            enabled: true,
            fall: 1,
            ..Default::default()
        };
        group.passive.note_failure(&gone, &cfg);
        assert!(
            !group.passive.available(&gone, &cfg),
            "one failure in a row marks it down"
        );

        pools
            .apply(&config(&[(
                "app",
                &upstream("servers: [\"127.0.0.1:9002\"]"),
            )]))
            .expect("the pool moves");
        assert!(
            group.passive.state.lock().expect("unpoisoned").is_empty(),
            "the counter leaves with the backend it was about"
        );
    }

    /// A reload that only changes `servers:` moves the pool in place: same `UpstreamGroup`, same
    /// balancer, new backends. The selector catches up on a refresh rather than at the moment the
    /// file is written, which is exactly why `Applier` nudges `Pools::refresh`.
    #[test]
    fn a_reload_moves_the_pool_to_the_new_backends() {
        let pools = pools(&[("app", &upstream("servers: [\"127.0.0.1:9001\"]"))]);
        let group = pools.get("app").expect("the pool is there").clone();
        assert_eq!(serving(&group), ["127.0.0.1:9001"]);

        pools
            .apply(&config(&[(
                "app",
                &upstream("servers: [\"127.0.0.1:9003\", \"127.0.0.1:9002\"]"),
            )]))
            .expect("a membership change applies");
        assert_eq!(
            serving(&group),
            ["127.0.0.1:9001"],
            "the selector catches up on a refresh, not before"
        );

        refresh(&pools);
        assert_eq!(
            serving(&group),
            ["127.0.0.1:9002", "127.0.0.1:9003"],
            "the same pool now balances over the new backends"
        );
        let picked = group
            .select(&group.select_key(None, 0))
            .expect("a backend to send the request to");
        assert!(
            !picked.addr.to_string().ends_with(":9001"),
            "selection must not return the backend the configuration dropped, got {}",
            picked.addr
        );
    }

    /// Timeouts and TLS to the backend are read from the options snapshot per request, so a reload
    /// changes them for the next request without rebuilding the pool.
    #[test]
    fn a_reload_changes_what_a_request_sends_to_the_backend() {
        let pools = pools(&[("app", &upstream("servers: [\"127.0.0.1:9001\"]"))]);
        let group = pools.get("app").expect("the pool is there").clone();
        let backend = Backend::new("127.0.0.1:9001").expect("backend");
        let before = group.peer(&backend);
        assert!(!before.tls());
        assert_eq!(
            before.options.read_timeout,
            Some(Duration::from_secs(30)),
            "the configured default, not whatever a reload will set"
        );

        pools
            .apply(&config(&[(
                "app",
                &upstream(
                    "servers: [\"127.0.0.1:9001\"]\ntls: true\nsni: app.example\nread_timeout: 7s\nretries: 5",
                ),
            )]))
            .expect("options apply");
        let after = group.peer(&backend);
        assert!(after.tls(), "the next request goes to HTTPS");
        assert_eq!(after.sni, "app.example");
        assert_eq!(
            after.options.read_timeout,
            Some(Duration::from_secs(7)),
            "and with the reloaded timeout instead of the 30s it had"
        );
        assert_eq!(group.options().retries, 5);
    }

    /// Passive marking reads its thresholds from the current options, so editing `passive:` takes
    /// effect on reload; the counters survive, because a reload is not a reason to forget which
    /// backend was just failing.
    #[test]
    fn passive_marking_follows_the_reloaded_thresholds() {
        let pools = pools(&[("app", &upstream("servers: [\"127.0.0.1:9001\"]"))]);
        let group = pools.get("app").expect("the pool is there").clone();
        let backend = Backend::new("127.0.0.1:9001").expect("backend");

        // The default is `fall: 3`, so two failures are not yet a mark.
        group.note_failure(&backend);
        group.note_failure(&backend);
        assert!(group.passive_available(&backend));

        pools
            .apply(&config(&[(
                "app",
                &upstream("servers: [\"127.0.0.1:9001\"]\npassive: {fall: 2, fail_timeout: 30s}"),
            )]))
            .expect("passive options apply");
        group.note_failure(&backend);
        assert!(
            !group.passive_available(&backend),
            "the reloaded `fall: 2` marks the backend down, counting the two failures it already had"
        );

        pools
            .apply(&config(&[(
                "app",
                &upstream("servers: [\"127.0.0.1:9001\"]\npassive: {enabled: false}"),
            )]))
            .expect("disabling passive marking applies");
        assert!(
            group.passive_available(&backend),
            "turning it off releases the mark at once"
        );
    }

    #[test]
    fn successful_reload_pins_routes_selectors_options_and_health() {
        use crate::reload::{Applier, ReloadableTable, Source};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Probe(Arc<Mutex<Vec<String>>>);
        #[async_trait::async_trait]
        impl HealthCheck for Probe {
            async fn check(&self, backend: &Backend) -> Result<()> {
                let address = backend.addr.to_string();
                self.0.lock().unwrap().push(address.clone());
                if address.ends_with(":9001") {
                    Err(pingora::prelude::Error::new_str("test health failure"))
                } else {
                    Ok(())
                }
            }
            fn health_threshold(&self, _: bool) -> usize {
                1
            }
        }

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "orbweb-runtime-generation-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut files = Vec::new();
        for name in ["one.test", "two.test"] {
            let key = rcgen::KeyPair::generate().unwrap();
            let cert = rcgen::CertificateParams::new(vec![name.into()])
                .unwrap()
                .self_signed(&key)
                .unwrap();
            let cert_path = dir.join(format!("{name}.crt"));
            let key_path = dir.join(format!("{name}.key"));
            std::fs::write(&cert_path, cert.pem()).unwrap();
            std::fs::write(&key_path, key.serialize_pem()).unwrap();
            files.push((cert_path, key_path));
        }
        let path = dir.join("config.yaml");
        let before = format!(
            "listen:\n  - id: web\n    addr: 127.0.0.1:18099\n  - id: web2\n    addr: 127.0.0.1:18100\nupstreams:\n  app:\n    verify_cert: false\n    passive: {{fall: 1, fail_timeout: 30s}}\n    servers: ['127.0.0.1:9001', '127.0.0.1:9003']\nsites:\n  - name: one\n    listen: [web, web2]\n    server_names: [one.test]\n    tls: {{cert: '{}', key: '{}'}}\n    locations:\n      - path: /\n        upstream: app\n",
            files[0].0.display(),
            files[0].1.display()
        );
        std::fs::write(&path, &before).unwrap();
        let cfg = Config::load(&path).unwrap();
        let pools = pools(&[("app", cfg.upstreams.get("app").unwrap())]);
        let group = Arc::clone(pools.get("app").unwrap());
        let probes = Arc::new(Mutex::new(Vec::new()));
        group
            .registry
            .set_health_check(Box::new(Probe(Arc::clone(&probes))));
        let tables: Vec<_> = crate::router::SiteTable::build_all(&cfg)
            .unwrap()
            .into_iter()
            .enumerate()
            .map(|(i, table)| {
                Arc::new(ReloadableTable::new(
                    cfg.listen[i].id.clone(),
                    cfg.listen[i].addr.clone(),
                    table,
                    false,
                    false,
                    1,
                ))
            })
            .collect();
        let certs = Arc::new(crate::tls::CertStore::empty());
        crate::tls::install_site_certs(&cfg, &certs).unwrap();
        let applier = Applier::new(
            path.clone(),
            tables.clone(),
            Arc::clone(&pools),
            Arc::clone(&certs),
            crate::logging::LogFiles::new(),
            &cfg,
            None,
        );
        let old = tables[0].generation().unwrap();
        let old_view = Arc::clone(old.pools.get("app").unwrap());
        let old_backend = Backend::new("127.0.0.1:9001").unwrap();
        old_view.note_failure(&old_backend);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(group.registry.run_health_check(false));
        assert!(!old_view.health.ready(&old_backend));

        let candidate = before.replace("one.test", "two.test")
            .replace(&files[0].0.display().to_string(), &files[1].0.display().to_string())
            .replace(&files[0].1.display().to_string(), &files[1].1.display().to_string())
            .replace("    verify_cert: false", "    tls: true\n    sni: upstream.test\n    verify_cert: true\n    read_timeout: 7s\n    retries: 5")
            .replace("['127.0.0.1:9001', '127.0.0.1:9003']", "[{addr: '127.0.0.1:9001', weight: 2}, '127.0.0.1:9002']");
        let start = std::sync::Barrier::new(3);
        let published = std::sync::Barrier::new(2);
        let done = AtomicBool::new(false);
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                let pinned = tables[0].generation().unwrap();
                start.wait();
                published.wait();
                let view = pinned.pools.get("app").unwrap();
                assert!(
                    pinned
                        .tables
                        .iter()
                        .all(|table| table.find_match("one.test").is_some())
                );
                assert!(pinned.certs.contains_key("one.test"));
                assert!(!view.options().verify_cert);
                assert_eq!(
                    view.peer(&old_backend).options.read_timeout,
                    Some(Duration::from_secs(30))
                );
                for attempt in 0..10 {
                    let backend = view.select_any(&view.select_key(None, attempt)).unwrap();
                    assert!(matches!(
                        backend.addr.to_string().as_str(),
                        "127.0.0.1:9001" | "127.0.0.1:9003"
                    ));
                }
            });
            scope.spawn(|| {
                start.wait();
                loop {
                    let generation = tables[1].generation().unwrap();
                    let view = generation.pools.get("app").unwrap();
                    if generation.tables[0].find_match("one.test").is_some() {
                        assert!(generation.tables[1].find_match("one.test").is_some());
                        assert!(generation.certs.contains_key("one.test"));
                        assert!(!view.options().verify_cert);
                        assert!(
                            view.backends
                                .iter()
                                .any(|backend| backend.addr.to_string().ends_with(":9003"))
                        );
                    } else {
                        assert!(
                            generation
                                .tables
                                .iter()
                                .all(|table| table.find_match("two.test").is_some())
                        );
                        assert!(generation.certs.contains_key("two.test"));
                        assert!(view.options().verify_cert);
                        assert!(
                            view.backends
                                .iter()
                                .any(|backend| backend.addr.to_string().ends_with(":9002"))
                        );
                    }
                    if done.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::yield_now();
                }
            });
            start.wait();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                applier.apply(Source::Text(&candidate), "test", None)
            }));
            done.store(true, Ordering::Release);
            published.wait();
            result
        });
        let result = result.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        result.expect("the valid generation applies");
        let next = tables[0].generation().unwrap();
        assert!(Arc::ptr_eq(&next, &tables[1].generation().unwrap()));
        let next_view = next.pools.get("app").unwrap();
        let retained = Backend::new_with_weight("127.0.0.1:9001", 2).unwrap();
        assert!(
            !next_view.health.ready(&retained),
            "active health survives a weight change"
        );
        assert!(
            !next_view
                .group
                .passive
                .available(&retained, &next_view.options().passive),
            "passive health survives a weight change"
        );
        assert_eq!(
            next_view
                .select(&next_view.select_key(None, 0))
                .unwrap()
                .addr
                .to_string(),
            "127.0.0.1:9002"
        );
        assert_eq!(next_view.options().retries, 5);
        refresh(&pools);
        probes.lock().unwrap().clear();
        rt.block_on(group.registry.run_health_check(false));
        let seen = probes.lock().unwrap();
        assert!(
            seen.iter().any(|address| address.ends_with(":9003")),
            "an old in-flight generation is still probed"
        );
        assert!(
            seen.iter().any(|address| address.ends_with(":9002")),
            "the new generation is also probed"
        );
        drop(seen);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejected_certificate_does_not_change_live_pool_or_discovery() {
        use crate::reload::{Applier, ReloadableTable, Source};
        use std::sync::atomic::{AtomicBool, Ordering};

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "orbweb-pool-cert-refusal-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cert_path = dir.join("site.crt");
        let key_path = dir.join("site.key");
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["one.test".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        std::fs::write(&cert_path, cert.pem()).unwrap();
        std::fs::write(&key_path, key.serialize_pem()).unwrap();
        let path = dir.join("config.yaml");
        let before = format!(
            "listen:\n  - id: web\n    addr: 127.0.0.1:18099\n  - id: web2\n    addr: 127.0.0.1:18100\nupstreams:\n  app:\n    verify_cert: false\n    servers: ['127.0.0.1:9001']\nsites:\n  - name: one\n    listen: [web, web2]\n    server_names: [one.test]\n    tls: {{cert: '{}', key: '{}'}}\n    locations:\n      - path: /\n        return: {{status: 200}}\n",
            cert_path.display(),
            key_path.display()
        );
        std::fs::write(&path, &before).unwrap();
        let cfg = Config::load(&path).unwrap();
        let pools = pools(&[("app", cfg.upstreams.get("app").unwrap())]);
        let group = Arc::clone(pools.get("app").unwrap());
        let tables: Vec<_> = crate::router::SiteTable::build_all(&cfg)
            .unwrap()
            .into_iter()
            .enumerate()
            .map(|(i, table)| {
                Arc::new(ReloadableTable::new(
                    cfg.listen[i].id.clone(),
                    cfg.listen[i].addr.clone(),
                    table,
                    false,
                    false,
                    1,
                ))
            })
            .collect();
        let old_sites: Vec<_> = tables
            .iter()
            .map(|table| table.load().find_match("one.test").unwrap().0)
            .collect();
        let certs = Arc::new(crate::tls::CertStore::empty());
        crate::tls::install_site_certs(&cfg, &certs).unwrap();
        let old_cert = certs.lookup("one.test").unwrap();
        let applier = Applier::new(
            path.clone(),
            tables.clone(),
            Arc::clone(&pools),
            Arc::clone(&certs),
            crate::logging::LogFiles::new(),
            &cfg,
            None,
        );
        let candidate = before
            .replace("127.0.0.1:9001", "127.0.0.1:9002")
            .replace(
                "    verify_cert: false",
                "    tls: true\n    sni: one.test\n    verify_cert: true\n    read_timeout: 7s",
            )
            .replace("status: 200", "status: 201")
            .replace(
                &cert_path.display().to_string(),
                &dir.join("missing.crt").display().to_string(),
            );

        let done = AtomicBool::new(false);
        let start = std::sync::Barrier::new(2);
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                // A request can retain its matched site while a rejected reload is in flight.
                let held_site = Arc::clone(&old_sites[0]);
                start.wait();
                loop {
                    assert!(Arc::ptr_eq(
                        &tables[0].load().find_match("one.test").unwrap().0,
                        &held_site
                    ));
                    for (table, site) in tables.iter().zip(&old_sites).skip(1) {
                        assert!(Arc::ptr_eq(
                            &table.load().find_match("one.test").unwrap().0,
                            site
                        ));
                    }
                    assert!(Arc::ptr_eq(&certs.lookup("one.test").unwrap(), &old_cert));
                    let options = group.options();
                    assert!(!options.verify_cert);
                    assert_eq!(options.read_timeout, Some(Duration::from_secs(30)));
                    let backend = group.select(&group.select_key(None, 0)).unwrap();
                    assert_eq!(backend.addr.to_string(), "127.0.0.1:9001");
                    if done.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::yield_now();
                }
            });
            start.wait();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                applier.apply(Source::Text(&candidate), "test", None)
            }));
            done.store(true, Ordering::Release);
            result
        });
        let result = result.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        let error = result.expect_err("the unreadable site certificate must reject the candidate");
        assert!(
            error.message().contains("site `one`: tls"),
            "unexpected rejection: {}",
            error.message()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(applier.version(), 1);
        refresh(&pools);
        assert_eq!(serving(&group), ["127.0.0.1:9001"]);
        assert!(!group.options().verify_cert);
        assert_eq!(group.options().read_timeout, Some(Duration::from_secs(30)));
        assert!(Arc::ptr_eq(&certs.lookup("one.test").unwrap(), &old_cert));
        for (table, site) in tables.iter().zip(&old_sites) {
            assert!(Arc::ptr_eq(
                &table.load().find_match("one.test").unwrap().0,
                site
            ));
        }

        // The candidate is valid, but the file replacement fails after preparation. A symlink to
        // a directory makes the final rename fail without relying on process UID or permissions.
        let valid = before
            .replace("127.0.0.1:9001", "127.0.0.1:9002")
            .replace(
                "    verify_cert: false",
                "    tls: true\n    sni: one.test\n    verify_cert: true\n    read_timeout: 7s",
            )
            .replace("status: 200", "status: 201");
        assert!(applier.check_text(&valid).is_empty());
        let saved = dir.join("original.yaml");
        let blocked = dir.join("blocked");
        std::fs::rename(&path, &saved).unwrap();
        std::fs::create_dir(&blocked).unwrap();
        std::os::unix::fs::symlink(&blocked, &path).unwrap();
        let error = applier
            .apply(Source::Text(&valid), "test", None)
            .expect_err("replacing a directory with a file must fail");
        assert!(
            error.message().contains(&path.display().to_string()),
            "unexpected rejection: {}",
            error.message()
        );
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), before);
        assert_eq!(applier.version(), 1);
        refresh(&pools);
        assert_eq!(serving(&group), ["127.0.0.1:9001"]);
        assert!(!group.options().verify_cert);
        assert_eq!(group.options().read_timeout, Some(Duration::from_secs(30)));
        assert!(Arc::ptr_eq(&certs.lookup("one.test").unwrap(), &old_cert));
        for (table, site) in tables.iter().zip(&old_sites) {
            assert!(Arc::ptr_eq(
                &table.load().find_match("one.test").unwrap().0,
                site
            ));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ca_rotation_isolates_connection_reuse_and_rejects_bad_bundles() {
        let dir = std::env::temp_dir().join(format!("orbweb-pool-ca-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ca.pem");
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["app.test".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        std::fs::write(&path, cert.pem()).unwrap();
        let mut u = upstream(&format!(
            "servers: ['127.0.0.1:9001']\ntls: true\nsni: app.test\nverify_cert: true\nca_file: {}",
            path.display()
        ));
        u.ca_pem = Some(Arc::from(cert.pem()));
        let pools = pools(&[("app", &u)]);
        let group = pools.get("app").unwrap();
        let backend = Backend::new("127.0.0.1:9001").unwrap();
        let old = group.peer(&backend);
        assert!(old.options.ca.is_some());
        pools.apply(&config(&[("app", &u)])).unwrap();
        let same_trust = group.peer(&backend);
        assert_eq!(old.reuse_hash(), same_trust.reuse_hash());
        let rotated_key = rcgen::KeyPair::generate().unwrap();
        let rotated = rcgen::CertificateParams::new(vec!["app.test".into()])
            .unwrap()
            .self_signed(&rotated_key)
            .unwrap();
        u.ca_pem = Some(Arc::from(rotated.pem()));
        pools.apply(&config(&[("app", &u)])).unwrap();
        let new = group.peer(&backend);
        assert_ne!(old.reuse_hash(), new.reuse_hash());
        std::fs::write(&path, "not a certificate").unwrap();
        // Preparation uses the captured bytes, not a later change to the path.
        pools.apply(&config(&[("app", &u)])).unwrap();
        let captured = group.peer(&backend);
        assert!(captured.options.ca.is_some());
        u.ca_pem = Some(Arc::from("not a certificate"));
        assert!(pools.apply(&config(&[("app", &u)])).is_err());
        assert_eq!(captured.reuse_hash(), group.peer(&backend).reuse_hash());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A change the pools cannot apply has to leave every pool on the configuration that is
    /// serving, not half-moved.
    #[test]
    fn a_refused_change_leaves_the_pools_exactly_as_they_were() {
        let pools = pools(&[
            ("app", &upstream("servers: [\"127.0.0.1:9001\"]")),
            ("api", &upstream("servers: [\"127.0.0.1:9101\"]")),
        ]);
        let err = pools
            .apply(&config(&[
                ("app", &upstream("servers: [\"127.0.0.1:9002\"]")),
                ("api", &upstream("servers: [\"127.0.0.1:9101\"]")),
                ("new-one", &upstream("servers: [\"127.0.0.1:9201\"]")),
            ]))
            .expect_err("a new pool is not a reload");
        assert!(
            err[0].contains("new-one"),
            "it has to name the pool: {err:?}"
        );
        assert_eq!(
            serving(pools.get("app").expect("app")),
            ["127.0.0.1:9001"],
            "nothing moved"
        );
    }
}

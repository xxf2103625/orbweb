//! Backend pools: load balancing, active health checks, passive failure marking.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use pingora::lb::Backend;
use pingora::lb::discovery::ServiceDiscovery;
use pingora::lb::health_check::{HealthCheck, HttpHealthCheck, TcpHealthCheck};
use pingora::lb::selection::{BackendIter, BackendSelection, Consistent, Random, RoundRobin};
use pingora::lb::{Backends, LoadBalancer};
use pingora::prelude::{Result, background_service};
use pingora::protocols::l4::socket::SocketAddr;
use pingora::protocols::tls::ALPN;
use pingora::server::Server;
use pingora::upstreams::peer::HttpPeer;

use crate::config::{
    Config, HealthCheckKind, LbAlgorithm, NextUpstreamConfig, PassiveConfig, UpstreamConfig,
};
use pingora::http::RequestHeader;

static PICK_COUNTER: AtomicU64 = AtomicU64::new(0);
// Pingora's peer reuse hash omits custom CA certificates. A fresh key for every prepared
// options snapshot prevents connections authenticated under old trust from crossing generations.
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
                return InflightGuard { slot: Arc::clone(slot) };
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

/// The backend set of one pool, replaceable while the process runs.
///
/// pingora's own `Static` discovery is frozen once built — its `set`/`add`/`remove` are
/// crate-private in 0.9.1 — and building a *new* pool would mean building a new service, which
/// only a new process can do. So orbweb brings its own: the load balancer re-reads this every
/// refresh cycle and [`Pools::apply`] swaps the set on a reload. Membership changes then reach
/// traffic without touching the listener, the pooled connections, or the health state of the
/// backends that stayed in.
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
/// Every field is read per request (or per backend selection), so swapping the snapshot is
/// enough for the next request to act on it; requests already in flight keep the one they started
/// with. What is deliberately *not* here is what a reload cannot apply: the balancer algorithm
/// (a different `BackendSelection` type, so a different service) and the active health check
/// (owned by that service).
#[derive(Debug)]
pub struct UpstreamOptions {
    pub algorithm: LbAlgorithm,
    pub tls: bool,
    pub sni: String,
    pub verify_cert: bool,
    ca: Option<Arc<Box<[openssl::x509::X509]>>>,
    trust_generation: u64,
    pub h2: bool,
    pub connect_timeout: Option<Duration>,
    pub read_timeout: Option<Duration>,
    pub write_timeout: Option<Duration>,
    pub retries: usize,
    /// Which upstream responses make a request go to another backend.
    pub next_upstream: NextUpstreamConfig,
    pub passive: PassiveConfig,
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
            let pem = u.ca_pem.as_deref()
                .ok_or_else(|| format!("{}: CA contents were not loaded", path.display()))?;
            let certs = openssl::x509::X509::stack_from_pem(pem.as_bytes())
                .map_err(|e| format!("{}: invalid CA bundle: {e}", path.display()))?;
            if certs.is_empty() {
                return Err(format!("{}: CA bundle contains no certificates", path.display()));
            }
            // Pingora constructs a store from this list with unwrap(); reject duplicates and other
            // store errors now instead of panicking during a live handshake.
            let mut store = openssl::x509::store::X509StoreBuilder::new()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            for cert in &certs {
                store.add_cert(cert.clone()).map_err(|e| format!("{}: {e}", path.display()))?;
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
            trust_generation: TRUST_GENERATION.fetch_add(1, Ordering::Relaxed),
            h2: u.h2,
            connect_timeout: u.connect_timeout,
            read_timeout: u.read_timeout,
            write_timeout: u.write_timeout,
            retries: u.retries,
            next_upstream: u.next_upstream.clone().unwrap_or_default(),
            passive: u.passive.clone().unwrap_or_default(),
        })
    }
}

/// One `upstreams:` entry, ready to serve requests.
pub struct UpstreamGroup {
    pub name: String,
    /// Membership, swappable by a reload.
    backends: Arc<BackendSet>,
    balancer: Balancer,
    passive: Passive,
    opts: ArcSwap<UpstreamOptions>,
    /// Requests in flight per backend: what `least_conn` ranks on, and what `GET /status`
    /// reports for every pool whether or not that algorithm is configured.
    inflight: Arc<InflightTable>,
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
    /// Pick a backend that is both actively healthy and not passively marked down.
    ///
    /// `select_with` dedupes internally (`UniqueIterator`), so one pass over the pool is the
    /// whole search; a retry gets a different candidate from the perturbed key instead.
    pub fn select(&self, key: &[u8]) -> Option<Backend> {
        // Enough iterations to walk the whole pool a couple of times even when several
        // backends are excluded.
        let max_iterations = self.balancer.pool_size().saturating_mul(4).max(8);
        let opts = self.opts.load_full();
        self.balancer.pick(key, max_iterations, |b, health| {
            health && self.passive.available(b, &opts.passive)
        })
    }

    /// Pool size; a single-backend pool has nobody to fail over to.
    pub fn backend_count(&self) -> usize {
        self.balancer.pool_size()
    }

    /// Last resort when every backend is excluded: take whatever the algorithm offers so the
    /// request gets a real upstream error instead of a synthetic 502.
    pub fn select_any(&self, key: &[u8]) -> Option<Backend> {
        let max_iterations = self.balancer.pool_size().saturating_mul(4).max(8);
        self.balancer.pick(key, max_iterations, |_, _| true)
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
    pub fn select_key(&self, client_ip: Option<IpAddr>, attempt: usize) -> [u8; 16] {
        let mut key = [0u8; 16];
        let algorithm = self.opts.load().algorithm;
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

    /// Build the upstream peer for a selected backend.
    pub fn peer(&self, backend: &Backend) -> HttpPeer {
        let opts = self.opts.load_full();
        let mut peer = HttpPeer::new(backend, opts.tls, opts.sni.clone());
        peer.options.connection_timeout = opts.connect_timeout;
        peer.options.read_timeout = opts.read_timeout;
        peer.options.write_timeout = opts.write_timeout;
        peer.options.verify_cert = opts.verify_cert;
        peer.options.verify_hostname = opts.verify_cert;
        peer.options.ca = opts.ca.clone();
        peer.group_key = opts.trust_generation;
        peer.options.alpn = if opts.h2 { ALPN::H2H1 } else { ALPN::H1 };
        peer
    }

    /// The per-request options in force right now. A reload swaps them; a request that already
    /// read them keeps the snapshot it started with.
    pub fn options(&self) -> Arc<UpstreamOptions> {
        self.opts.load_full()
    }
}

/// All pools, shared by every listener service.
pub struct Pools {
    groups: BTreeMap<String, Arc<UpstreamGroup>>,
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
    /// Whether this group may speak HTTP/2 to its backends (`upstreams.<name>.h2`, ALPN `h2,h1`).
    /// Only meaningful with `tls` -- ALPN is a TLS thing, so a plaintext backend is reached over
    /// HTTP/1.1 whatever this says.
    pub h2: bool,
    pub backends: Vec<BackendStatus>,
}

impl Pools {
    pub fn get(&self, name: &str) -> Option<&Arc<UpstreamGroup>> {
        self.groups.get(name)
    }

    /// No pools at all: for a test that only exercises the reload path, where no `upstreams:`
    /// entry is involved.
    #[cfg(test)]
    pub fn empty() -> Self {
        Pools {
            groups: BTreeMap::new(),
        }
    }

    /// Move the live pools onto a new configuration: membership and per-request options, in
    /// place. Nothing is rebuilt, so listeners, pooled connections and the health state of the
    /// backends that stayed all survive.
    ///
    /// The caller has already established that the pool set, each balancer algorithm and each
    /// active health check are unchanged — that is what makes this sound, because those are the
    /// parts owned by services built at start-up.
    ///
    /// Every upstream is turned into backends before any pool is touched, so a configuration that
    /// cannot be applied cannot leave some pools on the old servers and some on the new.
    pub fn apply(&self, cfg: &Config) -> Result<(), Vec<String>> {
        self.prepare(cfg).map(|prepared| prepared.commit())
    }

    /// Resolve every backend and option without changing live discovery or selectors.
    pub(crate) fn prepare(&self, cfg: &Config) -> Result<PreparedPools<'_>, Vec<String>> {
        let mut updates = Vec::with_capacity(cfg.upstreams.len());
        for (name, u) in &cfg.upstreams {
            let Some(group) = self.groups.get(name) else {
                return Err(vec![format!(
                    "upstream `{name}` is new; apply with `orbweb run --upgrade`"
                )]);
            };
            let mut backends: BTreeSet<Backend> = BTreeSet::new();
            let mut errors = Vec::new();
            for s in &u.servers {
                match Backend::new_with_weight(s.addr(), s.weight()) {
                    Ok(b) => {
                        backends.insert(b);
                    }
                    Err(e) => errors.push(format!("upstream `{name}`: {}: {e}", s.addr())),
                }
            }
            if backends.is_empty() {
                errors.push(format!("upstream `{name}`: no usable backend"));
            }
            if !errors.is_empty() {
                return Err(errors);
            }
            let opts = UpstreamOptions::new(u)
                .map_err(|e| vec![format!("upstream `{name}`: {e}")])?;
            updates.push((group, backends, opts));
        }
        for name in self.groups.keys() {
            if !cfg.upstreams.contains_key(name) {
                return Err(vec![format!(
                    "upstream `{name}` was removed; apply with `orbweb run --upgrade`"
                )]);
            }
        }

        Ok(PreparedPools { updates })
    }

    /// Ask every load balancer to re-read its backends now rather than on its next refresh cycle.
    ///
    /// A reload calls this so a changed `servers:` line moves traffic as soon as the new
    /// configuration is applied. It is a nudge, not a promise: `LoadBalancer::update` rebuilds the
    /// selector from whatever discovery returns, so a call that overlaps the scheduled one simply
    /// builds the same selector twice.
    pub async fn refresh(&self) {
        for group in self.groups.values() {
            group.balancer.update(&group.name).await;
        }
    }

    /// Snapshot of every pool: which backends are in it and which are marked down.
    pub fn status(&self) -> Vec<UpstreamStatus> {
        self.groups
            .values()
            .map(|group| UpstreamStatus {
                name: group.name.clone(),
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
            if let Err(e) = Backend::new_with_weight(server.addr(), server.weight()) {
                errors.push(format!("upstream `{name}`: {}: {e}", server.addr()));
            }
        }
        if let Err(e) = UpstreamOptions::new(upstream) {
            errors.push(format!("upstream `{name}`: {e}"));
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

/// A validated pool update; publishing it cannot fail.
pub(crate) struct PreparedPools<'a> {
    updates: Vec<(&'a Arc<UpstreamGroup>, BTreeSet<Backend>, UpstreamOptions)>,
}

impl PreparedPools<'_> {
    pub(crate) fn commit(self) {
        for (group, backends, opts) in self.updates {
            if *group.backends.membership() != backends {
                let addrs: Vec<String> = backends.iter().map(|b| b.addr.to_string()).collect();
                log::info!("upstream `{}`: backends now {}", group.name, addrs.join(", "));
            }
            group.passive.forget_except(&backends);
            group.backends.set(backends);
            group.opts.store(Arc::new(opts));
        }
    }
}

/// Build every pool and register a background health-check service per pool.
pub fn build_pools(cfg: &Config, server: &mut Server) -> Result<Arc<Pools>, Vec<String>> {
    let mut errors = Vec::new();
    let mut groups: BTreeMap<String, Arc<UpstreamGroup>> = BTreeMap::new();

    for (name, u) in &cfg.upstreams {
        let mut backends: BTreeSet<Backend> = BTreeSet::new();
        for s in &u.servers {
            match Backend::new_with_weight(s.addr(), s.weight()) {
                Ok(b) => {
                    backends.insert(b);
                }
                Err(e) => errors.push(format!("upstream `{name}`: {}: {e}", s.addr())),
            }
        }
        if backends.is_empty() {
            errors.push(format!("upstream `{name}`: no usable backend"));
            continue;
        }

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
        let (backends, discovery) = BackendSet::pair(backends);
        // One table per pool, shared between the balancer that ranks on it and the group that
        // counts onto it: a reload rebuilds the balancer, the load picture carries over.
        let inflight = Arc::new(InflightTable::default());
        let balancer = match u.algorithm {
            LbAlgorithm::RoundRobin => {
                Balancer::RoundRobin(spawn(discovery, hc, interval, name, server, None))
            }
            LbAlgorithm::Random => {
                Balancer::Random(spawn(discovery, hc, interval, name, server, None))
            }
            LbAlgorithm::IpHash => {
                Balancer::IpHash(spawn(discovery, hc, interval, name, server, None))
            }
            LbAlgorithm::LeastConn => Balancer::LeastConn(spawn(
                discovery,
                hc,
                interval,
                name,
                server,
                Some(inflight.clone()),
            )),
        };

        let group = Arc::new(UpstreamGroup {
            name: name.clone(),
            backends,
            balancer,
            inflight,
            metrics: crate::metrics::upstream(name),
            // Counters only: the thresholds are read from the options snapshot on every call, so
            // `passive:` can be changed by a reload too.
            passive: Passive::default(),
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

    if errors.is_empty() {
        Ok(Arc::new(Pools { groups }))
    } else {
        Err(errors)
    }
}

/// Build a typed `LoadBalancer` over `discovery`, with the active health check and the refresh
/// cycle wired up. Split out of [`spawn`] so a test can drive one without a `Server`.
/// `config` is whatever the selection algorithm needs to be built (for [`LeastConn`], the
/// in-flight table); the algorithms pingora ships take `()` and are passed `None`.
fn make_balancer<S>(
    discovery: Box<BackendDiscovery>,
    hc: Option<Box<dyn HealthCheck + Send + Sync>>,
    interval: Duration,
    config: Option<S::Config>,
) -> LoadBalancer<S>
where
    S: BackendSelection + 'static,
    S::Iter: BackendIter,
{
    // The config is kept, so a later rebuild (discovery changed) rebuilds the selector with the
    // same table it started with rather than a fresh empty one.
    let mut lb = LoadBalancer::<S>::from_backends_with_config(Backends::new(discovery), config);
    if let Some(hc) = hc {
        lb.set_health_check(hc);
        lb.health_check_frequency = Some(interval);
    }
    // Discovery re-runs on the same cycle as the probes. That is how a reload that only touched
    // `servers:` reaches traffic without a restart; `Pools::refresh` nudges it so the operator
    // does not have to wait for the cycle to come round.
    lb.update_frequency = Some(interval);
    lb
}

/// Build a `LoadBalancer` and register the background service that runs its discovery and
/// health checks.
fn spawn<S>(
    discovery: Box<BackendDiscovery>,
    hc: Option<Box<dyn HealthCheck + Send + Sync>>,
    interval: Duration,
    name: &str,
    server: &mut Server,
    config: Option<S::Config>,
) -> Arc<LoadBalancer<S>>
where
    S: BackendSelection + Send + Sync + 'static,
    S::Iter: BackendIter,
{
    let lb = make_balancer(discovery, hc, interval, config);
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
    state: Mutex<BTreeMap<Backend, PassiveState>>,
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
        state.retain(|backend, _| keep.contains(backend));
        self.marked.store(!state.is_empty(), Ordering::Relaxed);
    }

    /// The counters for one backend, with the cooldown already turned into "seconds left".
    fn snapshot(&self, backend: &Backend) -> PassiveSnapshot {
        let state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return PassiveSnapshot::default(),
        };
        let Some(entry) = state.get(backend) else {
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
        match state.get(backend).and_then(|s| s.down_until) {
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
        let entry = state.entry(backend.clone()).or_insert(PassiveState {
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
            log::warn!(
                "backend {} marked down for {:?} after {} connect failures",
                backend.addr,
                cfg.fail_timeout,
                fall
            );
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
            .get(backend)
            .is_some_and(|s| s.fails != 0 || s.down_until.is_some())
        {
            state.remove(backend);
        }
        if state.is_empty() {
            self.marked.store(false, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pingora::lb::selection::RoundRobin;
    use pingora::upstreams::peer::Peer as _;
    use std::path::PathBuf;

    #[test]
    fn collection_keeps_new_and_reused_active_slots_visible() {
        let table = Arc::new(InflightTable::default());
        let backends: Vec<_> = (0..70).map(|i| Backend::new(&format!("127.0.0.1:{}", 20000 + i)).unwrap()).collect();
        let held: Vec<_> = backends.iter().map(|b| table.track(&b.addr)).collect();
        for b in &backends { assert_eq!(table.count(&b.addr), 1); }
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
                    let other = Backend::new(&format!("127.0.0.1:{}", 22000 + worker * 100 + i)).unwrap();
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
        for thread in threads { thread.join().unwrap(); }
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

    /// Pools built the way `build_pools` builds them, minus the `Server` that registering the
    /// background service needs: what a reload changes is the data the pools read, not the
    /// services, and these tests are about the data.
    fn pools(entries: &[(&str, &UpstreamConfig)]) -> Arc<Pools> {
        let cfg = config(entries);
        let mut groups = BTreeMap::new();
        for (name, u) in &cfg.upstreams {
            let backends = u
                .servers
                .iter()
                .map(|s| Backend::new_with_weight(s.addr(), s.weight()).expect("backend address"))
                .collect();
            let (backends, discovery) = BackendSet::pair(backends);
            let lb = Arc::new(make_balancer::<RoundRobin>(
                discovery,
                None,
                Duration::from_secs(10),
                None,
            ));
            groups.insert(
                name.clone(),
                Arc::new(UpstreamGroup {
                    name: name.clone(),
                    backends,
                    balancer: Balancer::RoundRobin(lb),
                    passive: Passive::default(),
                    opts: ArcSwap::from_pointee(UpstreamOptions::new(u).expect("valid options")),
                    inflight: Arc::new(InflightTable::default()),
                    metrics: crate::metrics::upstream(name),
                }),
            );
        }
        let pools = Arc::new(Pools { groups });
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
    fn rejected_certificate_does_not_change_live_pool_or_discovery() {
        use crate::reload::{Applier, ReloadableTable, Source};
        let dir = std::env::temp_dir().join(format!("orbweb-pool-cert-refusal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        let before = "listen:\n  - id: web\n    addr: 127.0.0.1:18099\nupstreams:\n  app:\n    servers: ['127.0.0.1:9001']\nsites:\n  - name: one\n    listen: [web]\n    server_names: [one.test]\n    locations:\n      - path: /\n        return: {status: 200}\n";
        std::fs::write(&path, before).unwrap();
        let cfg = Config::load(&path).unwrap();
        let pools = pools(&[("app", cfg.upstreams.get("app").unwrap())]);
        let group = Arc::clone(pools.get("app").unwrap());
        let tables = crate::router::SiteTable::build_all(&cfg).unwrap().into_iter().map(|table| {
            Arc::new(ReloadableTable::new("web".into(), "127.0.0.1:18099".into(), table, false, false, 1))
        }).collect();
        let applier = Applier::new(path.clone(), tables, Arc::clone(&pools), Arc::new(crate::tls::CertStore::empty()), crate::logging::LogFiles::new(), &cfg, None);
        let candidate = before.replace("127.0.0.1:9001", "127.0.0.1:9002")
            .replace("    listen: [web]", "    tls: {cert: missing.crt, key: missing.key}\n    listen: [web]")
            .replace("    servers:", "    read_timeout: 7s\n    servers:");
        assert!(applier.apply(Source::Text(&candidate), "test", None).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(applier.version(), 1);
        assert_eq!(group.options().read_timeout, Some(Duration::from_secs(30)));
        refresh(&pools);
        assert_eq!(serving(&group), ["127.0.0.1:9001"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ca_rotation_isolates_connection_reuse_and_rejects_bad_bundles() {
        let dir = std::env::temp_dir().join(format!("orbweb-pool-ca-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ca.pem");
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["app.test".into()]).unwrap().self_signed(&key).unwrap();
        std::fs::write(&path, cert.pem()).unwrap();
        let mut u = upstream(&format!("servers: ['127.0.0.1:9001']\ntls: true\nsni: app.test\nverify_cert: true\nca_file: {}", path.display()));
        u.ca_pem = Some(Arc::from(cert.pem()));
        let pools = pools(&[("app", &u)]);
        let group = pools.get("app").unwrap();
        let backend = Backend::new("127.0.0.1:9001").unwrap();
        let old = group.peer(&backend);
        assert!(old.options.ca.is_some());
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

//! Backend pools: load balancing, active health checks, passive failure marking.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pingora::lb::Backend;
use pingora::lb::discovery::Static;
use pingora::lb::health_check::{HealthCheck, HttpHealthCheck, TcpHealthCheck};
use pingora::lb::selection::{BackendIter, BackendSelection, Consistent, Random, RoundRobin};
use pingora::lb::{Backends, LoadBalancer};
use pingora::prelude::background_service;
use pingora::protocols::tls::ALPN;
use pingora::server::Server;
use pingora::upstreams::peer::HttpPeer;

use crate::config::{
    Config, HealthCheckKind, LbAlgorithm, NextUpstreamConfig, PassiveConfig, UpstreamConfig,
};
use pingora::http::RequestHeader;

static PICK_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One `upstreams:` entry, ready to serve requests.
pub struct UpstreamGroup {
    pub name: String,
    pub algorithm: LbAlgorithm,
    pub tls: bool,
    pub sni: String,
    pub verify_cert: bool,
    pub h2: bool,
    pub connect_timeout: Option<Duration>,
    pub read_timeout: Option<Duration>,
    pub write_timeout: Option<Duration>,
    pub retries: usize,
    /// Which upstream responses make a request go to another backend.
    pub next_upstream: NextUpstreamConfig,
    balancer: Balancer,
    passive: Option<Passive>,
}

/// pingora 0.9 selection backends: `RoundRobin` and `Random` are both weight aware
/// (`Weighted<…>` under the hood), `Consistent` is ketama hashing over the selection key.
enum Balancer {
    RoundRobin(Arc<LoadBalancer<RoundRobin>>),
    Random(Arc<LoadBalancer<Random>>),
    IpHash(Arc<LoadBalancer<Consistent>>),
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
        }
    }

    /// Pool size without cloning the backend set: `get_backend()` already hands back an
    /// `Arc`, and this runs on every selection attempt.
    fn pool_size(&self) -> usize {
        match self {
            Balancer::RoundRobin(lb) => lb.backends().get_backend().len(),
            Balancer::Random(lb) => lb.backends().get_backend().len(),
            Balancer::IpHash(lb) => lb.backends().get_backend().len(),
        }
    }

    /// The backend set as it is right now, for the Admin API's status view.
    fn backends(&self) -> Arc<BTreeSet<Backend>> {
        match self {
            Balancer::RoundRobin(lb) => lb.backends().get_backend(),
            Balancer::Random(lb) => lb.backends().get_backend(),
            Balancer::IpHash(lb) => lb.backends().get_backend(),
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
        self.balancer.pick(key, max_iterations, |b, health| {
            health && self.passive_available(b)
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

    pub fn passive_available(&self, backend: &Backend) -> bool {
        match &self.passive {
            Some(p) => p.available(backend),
            None => true,
        }
    }

    pub fn note_failure(&self, backend: &Backend) {
        if let Some(p) = &self.passive {
            p.note_failure(backend);
        }
    }

    pub fn note_success(&self, backend: &Backend) {
        if let Some(p) = &self.passive {
            p.note_success(backend);
        }
    }

    /// Selection key: the client address for `ip_hash`, a rotating counter otherwise
    /// (round robin ignores the key, weighted random wants it to differ per request).
    /// `attempt` shifts the key so a retry walks on to the next backend instead of the one
    /// that just failed.
    pub fn select_key(&self, client_ip: Option<IpAddr>, attempt: usize) -> [u8; 16] {
        let mut key = [0u8; 16];
        match (self.algorithm, client_ip) {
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
        let mut peer = HttpPeer::new(backend, self.tls, self.sni.clone());
        peer.options.connection_timeout = self.connect_timeout;
        peer.options.read_timeout = self.read_timeout;
        peer.options.write_timeout = self.write_timeout;
        peer.options.verify_cert = self.verify_cert;
        peer.options.verify_hostname = self.verify_cert;
        peer.options.alpn = if self.h2 { ALPN::H2H1 } else { ALPN::H1 };
        peer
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
}

/// One `upstreams:` entry as the Admin API reports it.
#[derive(serde::Serialize)]
pub struct UpstreamStatus {
    pub name: String,
    pub algorithm: &'static str,
    pub backends: Vec<BackendStatus>,
}

impl Pools {
    pub fn get(&self, name: &str) -> Option<&Arc<UpstreamGroup>> {
        self.groups.get(name)
    }

    /// Snapshot of every pool: which backends are in it and which are marked down.
    pub fn status(&self) -> Vec<UpstreamStatus> {
        self.groups
            .values()
            .map(|group| UpstreamStatus {
                name: group.name.clone(),
                algorithm: match group.algorithm {
                    // `weighted` is not a separate algorithm: weights are honoured by the
                    // round-robin and random balancers, so this names the balancer.
                    LbAlgorithm::RoundRobin => "round_robin",
                    LbAlgorithm::Random => "random",
                    LbAlgorithm::IpHash => "ip_hash",
                },
                backends: group
                    .balancer
                    .backends()
                    .iter()
                    .map(|backend| BackendStatus {
                        addr: backend.addr.to_string(),
                        weight: backend.weight,
                        marked_down: !group.passive_available(backend),
                    })
                    .collect(),
            })
            .collect()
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

        let hc = match make_health_check(u) {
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
        let balancer = match u.algorithm {
            LbAlgorithm::RoundRobin => {
                Balancer::RoundRobin(spawn(backends, hc, interval, name, server))
            }
            LbAlgorithm::Random => Balancer::Random(spawn(backends, hc, interval, name, server)),
            LbAlgorithm::IpHash => Balancer::IpHash(spawn(backends, hc, interval, name, server)),
        };

        // Fallback SNI: the backend host without its port. `strip_port` handles the bracketed
        // `[::1]:8443` form that a naive `split(':')` turns into `"["`.
        let sni = u
            .sni
            .clone()
            .unwrap_or_else(|| strip_port(u.servers.first().map(|s| s.addr()).unwrap_or("")));

        let group = Arc::new(UpstreamGroup {
            name: name.clone(),
            algorithm: u.algorithm,
            tls: u.tls,
            sni,
            verify_cert: u.verify_cert,
            h2: u.h2,
            connect_timeout: u.connect_timeout,
            read_timeout: u.read_timeout,
            write_timeout: u.write_timeout,
            retries: u.retries,
            next_upstream: u.next_upstream.clone().unwrap_or_default(),
            balancer,
            passive: Passive::new(u.passive.as_ref()),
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

/// Build a typed `LoadBalancer`, hook up active health checks and register the background
/// service that runs them.
fn spawn<S>(
    backends: BTreeSet<Backend>,
    hc: Option<Box<dyn HealthCheck + Send + Sync>>,
    interval: Duration,
    name: &str,
    server: &mut Server,
) -> Arc<LoadBalancer<S>>
where
    S: BackendSelection + Send + Sync + 'static,
    S::Iter: BackendIter,
{
    let mut lb = LoadBalancer::<S>::from_backends(Backends::new(Static::new(backends)));
    if let Some(hc) = hc {
        lb.set_health_check(hc);
        lb.health_check_frequency = Some(interval);
    }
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
#[derive(Debug)]
struct Passive {
    fall: usize,
    fail_timeout: Duration,
    state: Mutex<BTreeMap<Backend, PassiveState>>,
}

#[derive(Debug)]
struct PassiveState {
    fails: usize,
    down_until: Option<Instant>,
}

impl Passive {
    fn new(cfg: Option<&PassiveConfig>) -> Option<Passive> {
        let default = PassiveConfig::default();
        let cfg = cfg.unwrap_or(&default);
        if !cfg.enabled {
            return None;
        }
        Some(Passive {
            fall: cfg.fall.max(1),
            fail_timeout: cfg.fail_timeout,
            state: Mutex::new(BTreeMap::new()),
        })
    }

    fn available(&self, backend: &Backend) -> bool {
        let Ok(state) = self.state.lock() else {
            return true; // poisoned lock: fall back to trusting the active checks
        };
        match state.get(backend).and_then(|s| s.down_until) {
            Some(until) => until <= Instant::now(),
            None => true,
        }
    }

    fn note_failure(&self, backend: &Backend) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let entry = state.entry(backend.clone()).or_insert(PassiveState {
            fails: 0,
            down_until: None,
        });
        entry.fails += 1;
        if entry.fails >= self.fall {
            entry.fails = 0;
            entry.down_until = Some(Instant::now() + self.fail_timeout);
            log::warn!(
                "backend {} marked down for {:?} after {} connect failures",
                backend.addr,
                self.fail_timeout,
                self.fall
            );
        }
    }

    fn note_success(&self, backend: &Backend) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state
            .get(backend)
            .is_some_and(|s| s.fails != 0 || s.down_until.is_some())
        {
            state.remove(backend);
        }
    }
}

//! The pingora `ProxyHttp` implementation: the request pipeline.
//!
//! Order inside one request, which is nginx's phase order: site by `Host`, then the limits
//! (preaccess: `limits.rate`/`limits.concurrent`), then basic auth and the `access:` rules
//! (access phase), then location match, `rewrite`, and the location's action
//! (`root`/`alias` file, `return`, or the upstream).

use std::borrow::Cow;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use http::{HeaderValue, Method, StatusCode, header};
use pingora::cache::cache_control::CacheControl;
use pingora::cache::key::CacheKey;
use pingora::cache::{CacheOptionOverrides, NoCacheReason, RespCacheable, filters};
use pingora::connectors::http::Connector;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::lb::Backend;
use pingora::prelude::{Error, ErrorSource, HTTPStatus, HttpPeer, Result};
use pingora::protocols::http::compression::{Algorithm, ResponseCompressionCtx};
use pingora::protocols::http::error_resp::gen_error_response;
use pingora::protocols::l4::socket::SocketAddr;
use pingora::proxy::{FailToProxy, ProxyHttp, Session};
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};

use crate::acme::Challenges;
use crate::cache::{self, Codings, Store};
use crate::config::{AccessLog, ReturnRule, UnknownHostAction};
use crate::limits::{Limiters, Permit, limit_key};
use crate::live;
use crate::logging::{self, AccessFields};
use crate::metrics::{self, ActiveGuard, RejectKind, StatusClass};
use crate::onexit::DrainSlot;
use crate::pool::{InflightGuard, UpstreamView};
use crate::reload::{ReloadableTable, RuntimeGeneration};
use crate::router::{Location, NameMatch, Site, normalize_host};
use crate::staticfile::{self, Decision, FileMeta, Range, RangeOutcome, RequestInfo, StaticSite};
use crate::tls::ClientTls;
use crate::trace;

/// The token in `/.well-known/acme-challenge/<token>`, if this is that path.
///
/// A trailing slash or a second segment is not a validation request: RFC 8555 puts exactly one
/// path segment after the prefix, and treating anything longer as one would let a site's own path
/// space collide with ours.
fn challenge_token(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/.well-known/acme-challenge/")?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(rest)
}

/// A small text response written by hand, for the two places that answer outside the
/// `return`/static machinery.
async fn respond_text(session: &mut Session, status: u16, body: &[u8], rid: u64) -> Result<()> {
    let mut header = ResponseHeader::build(status, Some(4))?;
    header
        .append_header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .ok();
    header
        .append_header(header::CONTENT_LENGTH, body.len().to_string())
        .ok();
    stamp_rid(&mut header, rid);
    // No `Connection` here on purpose: the h1 serializer replaces that header itself with whatever
    // `will_keepalive()` says (pingora-http's `insert_header` overwrites the name), so writing it by
    // hand would only be a claim the transport is free to contradict.
    stamp_server_header(&mut header);
    let end = body.is_empty();
    session.write_response_header(Box::new(header), end).await?;
    if !end {
        session
            .write_response_body(Some(Bytes::copy_from_slice(body)), true)
            .await?;
    }
    Ok(())
}

/// How many internal rewrites one request may chain before orbweb serves what it has.
const MAX_REWRITES: usize = 10;
/// Read size when streaming a file from disk.
const READ_CHUNK: usize = 64 * 1024;

static STATIC_IO_REJECTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The other way [`static_io`] can give up: the blocking pool refuses new work once the runtime is
/// leaving, which is what happens to a connection this process accepted a moment before it was
/// told to stop. Both answers are a `503` downstream, but they are different facts -- overloaded
/// versus shutting down -- so they are counted apart (docs/16 §9).
static STATIC_IO_CANCELLED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static STATIC_IO_SLOTS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(64)));

/// How long recent static-file reads took, in microseconds: an EWMA with alpha = 1/8.
/// [`u64::MAX`] until the first sample lands, which routes cold reads through the blocking pool --
/// the safe side for a filesystem nobody has measured yet.
static STATIC_IO_EWMA_US: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(u64::MAX);
/// Whether the next static read runs on the worker that asked for it.
static STATIC_IO_INLINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The band [`route_static_io`] flips on. The gap between the two edges is the point: a single
/// threshold would flip the answer on every request in the middle of a warm-up burst.
const STATIC_IO_INLINE_BELOW_US: u64 = 25;
const STATIC_IO_POOL_ABOVE_US: u64 = 250;

/// Where the next static read runs, given the running average and this sample.
///
/// Both answers lose something and which one loses depends on the *filesystem*, not on the file,
/// so neither choice can be made once at build time. Measured on one 10-core container, one
/// fixture, `ab -n 20000 -c 50 -k`, 4 KiB file, 200 OK with 0 failed:
///
/// | static root | through the blocking pool | inline on the worker |
/// | --- | --- | --- |
/// | container layer (one open+close ~1.6 us) | 33 615 RPS, ~108 threads | **108 973 RPS**, 15 threads |
/// | host bind mount (one open+close ~112 us) | **11 306 RPS**, ~104 threads | 7 743 RPS, 15 threads |
/// | ~900 us per read (injected, `tmp/static_slow_ab.sh`) | **22 603 RPS**, ~97 threads | 7 085 RPS, 16 threads |
/// | ~6.4 ms per read (same fixture, 2 ms per syscall) | **7 171 RPS**, ~100 threads | 1 012 RPS, 16 threads, p99 91 ms |
///
/// The last two rows are the answer to "what does inline cost on a slow mount" -- and they rule out
/// the alternative of keeping small files inline unconditionally: at 2 ms a read it is not "a worker
/// gets parked", it is a seventh of the throughput (1 012 against 7 171) with every worker asleep in
/// `read` and the thread count pinned at 16. They also say the band is placed right: at both
/// injected latencies the adaptive route *chose* the pool and matched it within 1% (22 603 against
/// 22 825, 7 171 against 7 190), so 25 us and 250 us already straddle the crossover -- 12 us per
/// read goes inline, 900 us goes to the pool.
///
/// (The two injected rows were measured with `tmp/io_delay_shim.c`, an `LD_PRELOAD` shim that sleeps
/// on every `openat`/`fstat`/`read` under the static root -- an NFS costs one round trip per
/// operation, which is the shape being imitated. It is injected latency, not a real mount: read the
/// rows as a function of per-operation latency, not as a number for one particular disk.)
///
/// On a warm local filesystem the pool hop costs a task handoff per request and grows the pool to
/// ~100 threads; on a slow mount the pool is what overlaps slow opens, and running inline parks a
/// worker for the duration of each. Narrowing the gate instead of choosing is not free either: at
/// 16 slots the same fast cell answers 31 715 RPS with 130 `503`s, and at 8 slots 54 113 RPS with
/// 9 292 -- throughput bought with availability, which is not a trade to make silently.
fn route_static_io(prev_us: u64, inline: bool, sample_us: u64) -> (u64, bool) {
    let ewma = if prev_us == u64::MAX {
        sample_us
    } else {
        (prev_us.saturating_mul(7) + sample_us) / 8
    };
    if ewma >= STATIC_IO_POOL_ABOVE_US {
        (ewma, false)
    } else if ewma <= STATIC_IO_INLINE_BELOW_US {
        (ewma, true)
    } else {
        (ewma, inline)
    }
}

/// Fold one measured read into the routing state.
fn note_static_io(took: std::time::Duration) {
    let sample = took.as_micros().min(u64::MAX as u128) as u64;
    let (ewma, inline) = route_static_io(
        STATIC_IO_EWMA_US.load(std::sync::atomic::Ordering::Relaxed),
        STATIC_IO_INLINE.load(std::sync::atomic::Ordering::Relaxed),
        sample,
    );
    STATIC_IO_EWMA_US.store(ewma, std::sync::atomic::Ordering::Relaxed);
    STATIC_IO_INLINE.store(inline, std::sync::atomic::Ordering::Relaxed);
}

pub fn static_io_rejected() -> u64 {
    STATIC_IO_REJECTED.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn static_io_cancelled() -> u64 {
    STATIC_IO_CANCELLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// The EWMA in microseconds, or `None` while nothing has been measured yet.
pub fn static_io_average_us() -> Option<u64> {
    match STATIC_IO_EWMA_US.load(std::sync::atomic::Ordering::Relaxed) {
        u64::MAX => None,
        us => Some(us),
    }
}

/// Whether static reads are currently running on the worker instead of the blocking pool.
pub fn static_io_inline() -> bool {
    STATIC_IO_INLINE.load(std::sync::atomic::Ordering::Relaxed)
}

async fn static_io<T: Send + 'static>(task: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    // The fast filesystem answer, and the one a warm local root wants every time: no handoff.
    if STATIC_IO_INLINE.load(std::sync::atomic::Ordering::Relaxed) {
        let started = Instant::now();
        let value = task();
        note_static_io(started.elapsed());
        return Some(value);
    }
    let Ok(permit) = STATIC_IO_SLOTS.clone().try_acquire_owned() else {
        STATIC_IO_REJECTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return None;
    };
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let started = Instant::now();
        let value = task();
        (value, started.elapsed())
    })
    .await
    {
        Ok((value, took)) => {
            note_static_io(took);
            Some(value)
        }
        Err(_) => {
            STATIC_IO_CANCELLED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            None
        }
    }
}

/// One proxy service per listener; the routing table only holds the sites bound to it.
pub struct Orbweb {
    listen_id: String,
    table: Arc<ReloadableTable>,
    limits: Arc<Limiters>,
    /// Access log for requests that never reached a site (unknown `Host`, no location).
    default_log: AccessLog,
    /// Response store, `None` when `server.cache.max_bytes` is `0`.
    cache: Option<&'static dyn Store>,
    /// Published HTTP-01 answers, `None` when `server.auto_tls` is off -- in which case the path
    /// `/.well-known/acme-challenge/*` belongs to the site and is proxied like any other.
    challenges: Option<Arc<Challenges>>,
    /// In-flight requests on this listener.
    active: Arc<metrics::ListenerMetrics>,
    /// Where requests that matched no site are counted, under the site name `-` that the access
    /// log uses for them too.
    unmatched: Arc<metrics::SiteMetrics>,
    /// The open access-log handles, shared with the reloader (which reopens them for logrotate) and
    /// the maintenance service (which flushes them). Held, not reached through a global: a proxy
    /// service that can be constructed in a test must be able to log somewhere of its own.
    logs: Arc<logging::LogFiles>,
    /// Total age a downstream keepalive connection may reach; see `server.keepalive_time`.
    keepalive_time: Duration,
    /// Largest request header block served; see `server.max_request_header_size`. Over it the
    /// request is answered `431` here, before a site, a limit or an upstream can react.
    max_request_header_size: u64,
    /// Largest number of header fields served; see `server.max_request_headers`. Over it the request
    /// is answered `431` here, for the same reason the byte cap is: the client reads the status, and
    /// the access log gets a line.
    max_request_headers: usize,
    /// The client for `auth_request` subrequests: one keepalive pool, held here rather than reached
    /// through a global for the same reason the log handles are. It is built here and not passed in
    /// because there is nothing in the configuration to key it on -- the pool is this listener's
    /// connections to whoever the auth service turns out to be, and a pool per entrance is what a
    /// worker's upstream pool already is.
    auth_client: Connector,
}

impl Orbweb {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        listen_id: String,
        table: Arc<ReloadableTable>,
        limits: Arc<Limiters>,
        default_log: AccessLog,
        cache: Option<&'static dyn Store>,
        challenges: Option<Arc<Challenges>>,
        logs: Arc<logging::LogFiles>,
        keepalive_time: Duration,
        max_request_header_size: u64,
        max_request_headers: usize,
    ) -> Self {
        let active = metrics::listener(&listen_id);
        let unmatched = metrics::site(&listen_id, "-");
        Orbweb {
            listen_id,
            table,
            max_request_header_size,
            max_request_headers,
            limits,
            default_log,
            cache,
            challenges,
            active,
            unmatched,
            logs,
            keepalive_time,
            auth_client: Connector::new(None),
        }
    }

    fn location<'a>(&self, ctx: &'a Ctx) -> Option<&'a crate::router::Location> {
        let site = ctx.site.as_ref()?;
        site.locations.get(ctx.location?)
    }
}

/// Per-request state, filled in as the request walks the proxy pipeline.
pub struct Ctx {
    /// This request's id: the number in the access line's `rid=` and, on an answer orbweb wrote
    /// itself, in the client's `X-Orbweb-Request-Id`. See [`next_rid`].
    rid: u64,
    site: Option<Arc<Site>>,
    /// How the site was picked: the client's name matched, or this listener's catchall took it.
    /// `None` means the request was answered before the lookup ran (header limits, ACME challenge).
    name_match: Option<NameMatch>,
    location: Option<usize>,
    group: Option<Arc<UpstreamView>>,
    runtime: Option<Arc<RuntimeGeneration>>,
    backend: Option<Backend>,
    attempts: usize,
    /// The selected backend was only handed over because everything was excluded.
    fallback: bool,
    /// 这一发占着一个半开探测位。守卫在请求结束时把位子还回去 —— 客户端掐断、超时、panic 都算结束。
    probe: Option<crate::pool::ProbeGuard>,
    /// 闸开着把这一发拒了(一个后端都没联系)。`Some` 里是还要开多久,要写进 `Retry-After`。
    breaker_shed: Option<Duration>,
    /// 在途数撞上 `max_conns` 把这一发拒了。与熔断那格分开数:「后端在坏」和「后端可能好好的,
    /// 只是不让压这么多」是两件事,告警要能分辨。
    conn_shed: bool,
    start: Instant,
    upstream_start: Option<Instant>,
    upstream_us: Option<u128>,
    status: u16,
    /// Authenticated user, for the access log.
    user: Option<String>,
    /// What `auth_request` did with this request: `ok`, the status the auth service answered with,
    /// or `502` when it could not be reached at all. `None` means this location asks nobody.
    auth: Option<Box<str>>,
    /// The headers the auth service sent that `pass_headers` picked out, waiting to go onto the
    /// request to the backend.
    auth_pass: Vec<(header::HeaderName, HeaderValue)>,
    /// The address this request is judged by: the socket peer, or the one a proxy listed in
    /// `listen.real_ip_from` forwarded. Resolved once per request, because the ACL, the
    /// rate-limit bucket, the `ip_hash` key, the address appended to `X-Forwarded-For` and the
    /// access log all have to agree about who is asking.
    client_ip: Option<IpAddr>,
    /// Concurrency slot for the site; dropped when the request finishes.
    permit: Option<Permit>,
    /// The count this request holds against its backend: what `least_conn` ranks on and what
    /// `GET /status` reports. Replaced on every attempt, so a retry stops counting against the
    /// backend that just failed; dropped when the request finishes.
    inflight: Option<InflightGuard>,
    /// `path?query` as the client sent it, kept only once a `rewrite` has replaced the
    /// request URI: the access log has to report what was asked for, not the internal target
    /// it turned into (nginx logs `$request`, taken before any rewrite).
    orig_target: Option<Box<str>>,
    /// The target exactly as the client sent it, kept only when URI normalisation rewrote it. The
    /// access line reports the normalised spelling -- that is what the gates, the file lookup and
    /// the backend acted on -- so without this the client's own `//admin` is nowhere to be found.
    raw_target: Option<Box<str>>,
    /// The origin failed and the answer going out is a stored body that has expired. pingora's
    /// phase says `Expired` either way -- a refetch that succeeded looks the same -- so this is what
    /// keeps `X-Cache: STALE` true on the path where the store, not the origin, answered.
    stale_on_error: bool,
    /// The listener's in-flight slot. Never read: the guard's `Drop` is the whole point, and it
    /// runs when this request's state is dropped, wherever that happens.
    _active: Option<ActiveGuard>,
    /// This request's slot against the shutdown grace period. Unlike `_active` it can be given
    /// back early: a response that declares endlessness (a `101` tunnel, `text/event-stream`)
    /// releases it when its header goes out, because waiting for that would mean waiting out the
    /// whole grace period for a request that never ends. `docs/16-restart-semantics.md`.
    drain: Option<DrainSlot>,
    /// The compression encoder for this response, present only when the location compresses and the
    /// request could still be answered with a compressed body. It is a phase machine (`request
    /// header` -> `response header` -> `body`), so it lives with the request rather than being
    /// rebuilt per chunk, and pingora's own module for it cannot be used here: a module is built
    /// once for the whole service, while the codings are per location.
    compress: Option<Encoder>,
    /// The body cap that applies to this request, `0` when nothing caps it. A declared
    /// `Content-Length` is rejected in `request_filter`; a chunked body has no length to read, so
    /// the cap travels here and `request_body_filter` measures the bytes as they stream past.
    body_cap: u64,
    /// Request body bytes this request has streamed so far, counted against `body_cap`.
    body_seen: u64,
    /// 这一发的追踪身份。`None` = 追踪没开,或者开了但这一发没采中(采中与否在门口就定了,
    /// 只有「回 5xx 一律导出」要等答话写完)。
    trace: Option<trace::Ids>,
}

impl Default for Ctx {
    fn default() -> Self {
        Ctx {
            rid: 0,
            site: None,
            name_match: None,
            location: None,
            group: None,
            runtime: None,
            backend: None,
            attempts: 0,
            fallback: false,
            probe: None,
            breaker_shed: None,
            conn_shed: false,
            start: Instant::now(),
            upstream_start: None,
            upstream_us: None,
            status: 0,
            user: None,
            auth: None,
            auth_pass: Vec::new(),
            client_ip: None,
            permit: None,
            inflight: None,
            orig_target: None,
            raw_target: None,
            stale_on_error: false,
            _active: None,
            drain: None,
            compress: None,
            body_cap: 0,
            trace: None,
            body_seen: 0,
        }
    }
}

/// One increment per request, for [`next_rid`].
static RID_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The per-process half of every request id, taken once.
///
/// An upgrade hands the listeners to a new process while the old one is still finishing requests,
/// and both write the same access log: two processes running the same counter from 1 would hand out
/// the same id to two different requests, which is the one thing an id may not do. `RandomState`'s
/// seed is random per process and costs no dependency and no syscall per request; the pid rides
/// along so two processes started in the same instant still differ.
static RID_SEED: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    RandomState::new().build_hasher().finish().rotate_left(17)
        ^ (u64::from(std::process::id())).wrapping_mul(0x9E37_79B9_7F4A_7C15)
});

/// The next request's id.
///
/// splitmix64's finalizer over a counter, so consecutive requests do not get consecutive numbers:
/// an id that reads `17` tells a client how busy the process was, and on a public edge that is a
/// fact worth not giving away. It is unique within the process (the counter is monotonic and the
/// finalizer is a bijection) and, with the seed above, across processes.
fn next_rid() -> u64 {
    let mut x = *RID_SEED ^ RID_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Whether the gates let a request through or answered it themselves.
enum GateOutcome {
    Passed,
    Answered,
}

impl Orbweb {
    /// The three gates, in nginx's phase order: `limit_req`/`limit_conn` (preaccess), then
    /// `auth_basic`, then `allow`/`deny` (access). Keeping that order is what makes the rate limit
    /// a limit on credential checking too: a spray of bad passwords is capped before each request
    /// gets a bcrypt verification.
    ///
    /// `location` is the location the request landed in, or `None` when it landed nowhere and is
    /// on its way to a 404; either way the settings that apply come from one place -- the
    /// location's, which `router` already filled in with the site's for every gate the location
    /// did not write.
    async fn run_gates(
        &self,
        session: &mut Session,
        ctx: &mut Ctx,
        site: &Site,
        location: Option<&Location>,
    ) -> Result<GateOutcome> {
        let (limits, auth, acl, ns) = match location {
            Some(l) => (
                l.limits.as_ref(),
                l.basic_auth.as_ref(),
                l.acl.as_ref(),
                &*l.limit_ns,
            ),
            None => (
                site.limits.as_ref(),
                site.basic_auth.as_ref(),
                site.acl.as_ref(),
                &*site.name,
            ),
        };
        if let Some(limits) = limits {
            let key = limit_key(limits.key, ctx.client_ip, ns);
            let status = limits.status.unwrap_or(429);
            // `retry_after` is honoured by both refusals; only the rate path has a refill
            // estimate to offer, the concurrency path falls back to the configured wait.
            let configured = limits
                .retry_after
                .unwrap_or(Duration::from_secs(1))
                .as_secs()
                .max(1);
            if let Some(rate) = limits.rate {
                if !self
                    .limits
                    .rate
                    .check(&key, rate, limits.burst.unwrap_or(rate))
                {
                    let after = limits
                        .retry_after
                        .or_else(|| self.limits.rate.retry_after(&key))
                        .unwrap_or(Duration::from_secs(1))
                        .as_secs()
                        .max(1);
                    ctx.status = status;
                    site.metrics.rejected(RejectKind::Rate);
                    respond_with(
                        session,
                        status,
                        &[("retry-after", after.to_string())],
                        "rate limit exceeded\n",
                        location,
                        ctx,
                    )
                    .await?;
                    return Ok(GateOutcome::Answered);
                }
            }
            if let Some(max) = limits.concurrent {
                match self.limits.concurrent.try_acquire(&key, max) {
                    Some(permit) => ctx.permit = Some(permit),
                    None => {
                        ctx.status = status;
                        site.metrics.rejected(RejectKind::Concurrent);
                        respond_with(
                            session,
                            status,
                            &[("retry-after", configured.to_string())],
                            "too many concurrent requests\n",
                            location,
                            ctx,
                        )
                        .await?;
                        return Ok(GateOutcome::Answered);
                    }
                }
            }
        }
        // 跨源预检在这里答完,不回源,也不过下面三道闸。理由不是省事:`basic_auth`、`ai_proxy` 的
        // 客户端密钥、`auth_request` 都要凭据,而浏览器发预检时**不带** `Authorization`,也不带它打算
        // 发的那些自定义头(只在 `Access-Control-Request-Headers` 里报名字),所以过了那道门只会让
        // 每一次跨源调用先撞一次 401。限速与 ACL 照算:预检是真实请求,花真实算力,而被封的地址也
        // 不该白拿一份答话。
        if let Some(cors) = location.and_then(|l| l.cors.as_deref()) {
            let (asked, agree) = {
                let req = session.req_header();
                let asked = crate::cors::is_preflight(&req.method, &req.headers);
                let agree = asked
                    .then(|| {
                        cors.preflight(
                            req.headers
                                .get(http::header::ORIGIN)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or(""),
                            req.headers
                                .get("access-control-request-method")
                                .and_then(|v| v.to_str().ok()),
                            req.headers
                                .get("access-control-request-headers")
                                .and_then(|v| v.to_str().ok()),
                        )
                    })
                    .flatten();
                (asked, agree)
            };
            if asked {
                let blocked = ctx.client_ip.is_some_and(|ip| !acl.allows(ip));
                let Some(fields) = agree.filter(|_| !blocked) else {
                    // 源、方法或报上来的头名有一样不在表里,或者地址在 ACL 之外:403,不盖任何 CORS
                    // 头。浏览器那边看到的是「预检被拒」,而访问行上是一个能对上的 403 —— 比回一份
                    // 204 再让浏览器自己去猜为什么没有 `Access-Control-Allow-Origin` 好查。
                    ctx.status = 403;
                    respond_error(session, 403, ctx).await?;
                    return Ok(GateOutcome::Answered);
                };
                let mut header = ResponseHeader::build(204, Some(fields.len() + 3))?;
                for (name, value) in &fields {
                    header.append_header(name.clone(), value.clone()).ok();
                }
                // 这份答话随 Origin 与报上来的头名变,下游缓存与浏览器都要知道要按什么分份。
                if cors.echoes_origin() {
                    header.append_header("vary", "Origin").ok();
                }
                if cors.varies_request_headers() {
                    header
                        .append_header("vary", "Access-Control-Request-Headers")
                        .ok();
                }
                stamp_server_header(&mut header);
                stamp_rid(&mut header, ctx.rid);
                ctx.status = 204;
                session
                    .write_response_header(Box::new(header), true)
                    .await?;
                return Ok(GateOutcome::Answered);
            }
        }

        // `ai_proxy` 的客户端密钥:限流之后、basic auth 旁边 —— 同一族相位,先限流再做密钥比较,
        // 免得让人拿慢比较当放大面。这一关排在联系上游之前,所以被拒的请求一个字节都不会打到供应商,
        // 也就不会产生计费。
        if let Some(ai) = location.and_then(|l| l.ai.as_deref()) {
            let given = session
                .req_header()
                .headers
                .get(http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok());
            match crate::aiproxy::AiLocation::verdict(ai, given) {
                crate::aiproxy::AiVerdict::Pass => {}
                crate::aiproxy::AiVerdict::Unauthorized => {
                    ctx.status = 401;
                    respond_json(
                        session,
                        401,
                        &[("www-authenticate", "Bearer error=\"invalid_token\"".into())],
                        &ai.error_body(
                            "Invalid API key provided.",
                            "invalid_api_key",
                            crate::aiproxy::RPC_UNAUTHORIZED,
                        ),
                        location,
                        ctx,
                    )
                    .await?;
                    return Ok(GateOutcome::Answered);
                }
                // 替换模式却没有值:退化成透传等于把「谁都能用」当成配置意图,所以这里宁停不倒。
                crate::aiproxy::AiVerdict::KeyUnavailable => {
                    ctx.status = 503;
                    log::error!(
                        "ai_proxy: its key environment variables have no value ({}); refusing to forward",
                        ai.missing_env
                    );
                    respond_json(
                        session,
                        503,
                        &[],
                        &ai.error_body(
                            "The gateway has no API key configured.",
                            "gateway_not_configured",
                            crate::aiproxy::RPC_UNAVAILABLE,
                        ),
                        location,
                        ctx,
                    )
                    .await?;
                    return Ok(GateOutcome::Answered);
                }
            }
            // MCP 的 Streamable HTTP 把「能说什么」写进了协议:一个端点上只有 POST(发消息)、
            // GET(读服务端主动的 SSE 流)、DELETE(结束会话),而 POST 必须声明两种响应形态都吃得下。
            // 规范让服务器自己拒掉不合的,所以在这里拒:让上游去拒,等于把协议合规外包给每一个后端,
            // 而访问行上也只会留下一个来路不明的 4xx。
            if ai.is_mcp() {
                let req = session.req_header();
                let method = req.method.as_str();
                if !matches!(method, "POST" | "GET" | "DELETE") {
                    ctx.status = 405;
                    respond_json(
                        session,
                        405,
                        &[("allow", "GET, POST, DELETE".into())],
                        &ai.error_body(
                            "An MCP endpoint takes GET, POST and DELETE only.",
                            "invalid_request",
                            crate::aiproxy::RPC_INVALID_REQUEST,
                        ),
                        location,
                        ctx,
                    )
                    .await?;
                    return Ok(GateOutcome::Answered);
                }
                let accept = req
                    .headers
                    .get(http::header::ACCEPT)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                // POST 要两种都能吃(答话可能是单个 JSON,也可能是一条 SSE 流);GET 只要流;
                // DELETE 没有答话,不问。
                let fits = match method {
                    "POST" => {
                        crate::aiproxy::accepts(accept, "application/json")
                            && crate::aiproxy::accepts(accept, "text/event-stream")
                    }
                    "GET" => crate::aiproxy::accepts(accept, "text/event-stream"),
                    _ => true,
                };
                if !fits {
                    ctx.status = 406;
                    respond_json(
                        session,
                        406,
                        &[],
                        &ai.error_body(
                            "An MCP POST must accept both application/json and text/event-stream.",
                            "invalid_request",
                            crate::aiproxy::RPC_INVALID_REQUEST,
                        ),
                        location,
                        ctx,
                    )
                    .await?;
                    return Ok(GateOutcome::Answered);
                }
            }
        }
        if let Some(auth) = auth {
            let header = session
                .req_header()
                .headers
                .get(http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok());
            // Through the blocking pool when the user's hash is bcrypt: 50-100 ms of CPU here is
            // 50-100 ms this worker serves nobody else, and a client spraying at a `basic_auth:`
            // location reaches the compare on every one of them.
            match auth.authenticate_async(header).await {
                Some(user) => ctx.user = Some(user),
                None => {
                    ctx.status = 401;
                    respond_with(
                        session,
                        401,
                        &[("www-authenticate", auth.challenge())],
                        "authentication required\n",
                        location,
                        ctx,
                    )
                    .await?;
                    return Ok(GateOutcome::Answered);
                }
            }
        }
        // Last, as in nginx's access phase. A client orbweb cannot see an address for (a unix
        // socket) matches no rule, which is how nginx treats `allow`/`deny` against `unix:`.
        if ctx.client_ip.is_some_and(|ip| !acl.allows(ip)) {
            ctx.status = 403;
            respond_error_cors(session, 403, location, ctx).await?;
            return Ok(GateOutcome::Answered);
        }
        // 第五道,也是唯一会出网的一道,所以排在四道本地闸之后:限速查的是表,bcrypt 是本地算,
        // ACL 走前缀树,`ai_proxy` 比的是内存里的密钥 —— 本地能答的请求不该为它花一次网络往返,
        // 而被 ACL 挡掉的地址更不该替它去敲鉴权服务的门。
        //
        // 它同样排在响应缓存之前:缓存的读取在 pingora 的回源路径里(`request_filter` 之后),
        // 所以存着的答话绕不过这道门 —— `tmp/auth_check.sh` 里有一条断言钉这件事。
        if let Some(gate) = location.and_then(|l| l.auth.as_deref()) {
            // 计时与计数都在这里,不在 `authorize()` 里:那层不知道这是哪个站点,而「鉴权服务
            // 变慢」必须在它变成一整片 502 之前看得见。
            let asked = std::time::Instant::now();
            let verdict = crate::auth::authorize(
                gate,
                &self.auth_client,
                session.req_header(),
                ctx.client_ip,
                is_tls(session),
            )
            .await;
            site.metrics.auth(
                match &verdict {
                    crate::auth::Verdict::Allow { .. } => crate::metrics::AuthVerdict::Allow,
                    crate::auth::Verdict::Deny { .. } => crate::metrics::AuthVerdict::Deny,
                    crate::auth::Verdict::Unreachable(_) => {
                        crate::metrics::AuthVerdict::Unreachable
                    }
                },
                asked.elapsed().as_secs_f64(),
            );
            match verdict {
                crate::auth::Verdict::Allow { pass } => {
                    ctx.auth = Some("ok".into());
                    ctx.auth_pass = pass;
                }
                crate::auth::Verdict::Deny {
                    status,
                    headers,
                    body,
                } => {
                    ctx.status = status;
                    ctx.auth = Some(status.to_string().into());
                    respond_passthrough(session, status, &headers, &body, location, ctx.rid)
                        .await?;
                    return Ok(GateOutcome::Answered);
                }
                // 连不上、超时、读到一半断了:一律拒。这道门的全部作用是让「没过鉴权」成为拿不到
                // 后端答案的唯一原因,这里放行等于把鉴权服务挂掉变成一次全站开放。
                crate::auth::Verdict::Unreachable(reason) => {
                    ctx.status = 502;
                    ctx.auth = Some("502".into());
                    log::error!("auth_request: {reason}");
                    respond_error_cors(session, 502, location, ctx).await?;
                    return Ok(GateOutcome::Answered);
                }
            }
        }
        Ok(GateOutcome::Passed)
    }
}

#[async_trait]
impl ProxyHttp for Orbweb {
    type CTX = Ctx;

    fn new_ctx(&self) -> Self::CTX {
        Ctx {
            rid: next_rid(),
            _active: Some(self.active.enter()),
            drain: Some(DrainSlot::enter()),
            runtime: self.table.generation(),
            ..Ctx::default()
        }
    }

    /// Retire a downstream connection that has outlived `server.keepalive_time`: the request that
    /// crosses the line is answered normally and the connection closes after it, which is what
    /// nginx's `keepalive_time` does and the only lifetime lever this transport has -- the request
    /// cap (`server.keepalive_requests`) counts work, this one counts time, and neither of them
    /// times an idle connection out.
    ///
    /// `set_keepalive(None)` is the whole mechanism: pingora writes `Connection: close` itself from
    /// `will_keepalive()` when it serialises the response header, so appending that header by hand
    /// here would only be overwritten. That is also why this is the first hook rather than
    /// `logging` -- by then the header is already on the wire. HTTP/2 ignores `set_keepalive` (and
    /// has no GOAWAY entry point), so like the request cap this is HTTP/1 only.
    async fn early_request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut Self::CTX,
    ) -> Result<()> {
        if !self.keepalive_time.is_zero()
            && connection_age(session).is_some_and(|age| age >= self.keepalive_time)
        {
            session.set_keepalive(None);
        }
        Ok(())
    }

    /// Everything that can answer without an upstream: admission checks, rewrites, static
    /// files and `return` rules.
    async fn request_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<bool> {
        ctx.start = Instant::now();
        // 追踪身份在门口定,连「头太大回 431」那一发也算:那一发恰恰是最想看的。
        // 追踪没开时 `begin_request` 直接返回 None,一个头都不读。
        ctx.trace = trace::begin_request(
            session
                .req_header()
                .headers
                .get(trace::TRACEPARENT)
                .and_then(|v| v.to_str().ok()),
        );

        // A header block over the configured cap ends the request here, ahead of the ACME challenge,
        // the site lookup and every gate. Two reasons it is ours to answer and not the upstream's:
        // forwarding it moves the failure somewhere the client cannot read (the upstream's own cap
        // answers `502`, which says nothing about headers), and it lets one client make every
        // backend re-receive the same kilobytes. And it is answered *after* parsing rather than
        // during it on purpose: the parser's own cap is one [`HEADER_PARSE_HEADROOM`] higher, so the
        // request exists here -- a status of `431` instead of a bare `400`, and a line in the access
        // log instead of silence.
        let header_bytes = header_block_size(session.req_header());
        if header_bytes > self.max_request_header_size {
            ctx.status = 431;
            log::debug!(
                "request header of {header_bytes} bytes over the limit of {} on listener `{}`",
                self.max_request_header_size,
                self.listen_id
            );
            respond_error(session, 431, ctx).await?;
            return Ok(true);
        }

        // 字段数的上限,和上面那条同一口径:解析器多留 [`HEADER_COUNT_HEADROOM`] 格,所以这一发在这里
        // 看得见请求,回的是 431 加一行访问日志,而不是框架在解析途中给的 400 与沉默。数的是解析完的
        // `HeaderMap`,所以 `Host:` 算一格、一个名字重复三次算三格 —— 客户端能拿来堆数量的正是格数,
        // 不是名字数。h2 也走这一条:协议层限的是解码后的字节,不限字段个数。
        let header_fields = session.req_header().headers.len();
        if header_fields > self.max_request_headers {
            ctx.status = 431;
            log::debug!(
                "request header of {header_fields} fields over the limit of {} on listener `{}`",
                self.max_request_headers,
                self.listen_id
            );
            respond_error(session, 431, ctx).await?;
            return Ok(true);
        }

        // ACME validation, ahead of the site lookup and therefore ahead of everything a site can
        // configure. A challenge must not be answered with a 429 from `limits`, a 401 from
        // `basic_auth`, a 301 from a redirect, or a 404 because the site's own `locations` do not
        // mention it — and the CA's failure message ("unauthorized") distinguishes none of those.
        // The token is answered from memory or not at all; a token nobody published is a 404 from
        // us, not a proxied request.
        if self.challenges.is_some()
            && let Some(token) = challenge_token(session.req_header().uri.path())
        {
            let answer = self
                .challenges
                .as_ref()
                .and_then(|c| c.answer(token))
                .unwrap_or_default();
            ctx.status = if answer.is_empty() { 404 } else { 200 };
            respond_text(session, ctx.status, answer.as_bytes(), ctx.rid).await?;
            return Ok(true);
        }

        // The URI is normalised before anything reads it, the way nginx does before its
        // find-config phase: repeated slashes merged, `.`/`..` resolved. Everything downstream --
        // the location match, the file the path maps to, a rewrite target, the request line handed
        // upstream, the access log -- then reads one and the same path, which is the only way a
        // guard written on a prefix cannot be stepped around by spelling the slash twice. See
        // [`staticfile::normalize_path`]; it returns `None` for the ordinary request.
        if let Some(path) = staticfile::normalize_path(session.req_header().uri.path()) {
            // The client's spelling is being rewritten away here and nothing downstream ever sees
            // it again, so take it for the access line. An ordinary request never gets here, so
            // the field costs an allocation only on the paths that were not already normal.
            if ctx.raw_target.is_none() {
                ctx.raw_target = Some(request_target(session).into_boxed_str());
            }
            if !replace_path(session, &path) {
                ctx.status = 400;
                respond_error(session, 400, ctx).await?;
                return Ok(true);
            }
        }

        // One generation was pinned in new_ctx and remains in the context through retries.
        let generation = ctx
            .runtime
            .as_ref()
            .expect("runtime initialized before serving");
        let table = self.table.table_in(generation);
        let host = host_of(session);
        let mut matched = table.find_match(&host);
        // Either the listener's catchall took this request or nothing did: the name the client
        // asked for is not configured on this entrance. `default-site` (the default) lets the
        // catchall answer exactly as it always has; the other two actions are for "this name
        // belongs somewhere else, and I know where".
        let catchall = match matched.as_ref() {
            None => true,
            Some((_, NameMatch::Default)) => true,
            Some((_, NameMatch::Named)) => false,
        };
        if catchall {
            match table.unknown_host_action {
                UnknownHostAction::DefaultSite => {}
                // A configured name landing in the catchall is a routing mistake, and the catchall
                // -- whose whole job is "nobody's name" -- should not absorb it: refuse at the edge
                // and say which name was refused.
                UnknownHostAction::Reject => matched = None,
                UnknownHostAction::RedirectHttps => {
                    // Only "this name exists, and it exists over TLS" redirects: a name also
                    // served in plaintext elsewhere would be pushed into a loop, a name nobody
                    // claims has nowhere to go, and a request already on TLS has nothing left to
                    // upgrade to.
                    if !is_tls(session)
                        && table
                            .claimed_elsewhere(&host)
                            .is_some_and(|tls_only| tls_only)
                    {
                        let target = expand_vars("https://$host$request_uri", session);
                        ctx.status = 301;
                        respond_with(
                            session,
                            301,
                            &[("location", target)],
                            "redirecting\n",
                            None,
                            ctx,
                        )
                        .await?;
                        return Ok(true);
                    }
                }
            }
        }
        let Some((site, name_match)) = matched else {
            ctx.status = 404;
            respond_no_site(session, &host, ctx).await?;
            return Ok(true);
        };
        ctx.site = Some(site.clone());
        ctx.name_match = Some(name_match);

        // Who the request is *from*, settled before anything can act on it. Behind a proxy named
        // in `real_ip_from` that is the address the proxy forwarded, not the proxy itself;
        // everywhere else it is the socket peer, so a client cannot promote itself by sending its
        // own `X-Forwarded-For`.
        ctx.client_ip = site
            .real_ip
            .resolve(client_ip(session), &session.req_header().headers);

        // The whole-site `return 301 https://$host$request_uri`, and like nginx's `return` it runs
        // ahead of the gates: a plaintext request to a site that wants TLS has no business
        // authenticating over http. The ACME challenge is answered before site lookup, so this
        // never stands in front of a validation request.
        if site.redirect_https && !is_tls(session) {
            let target = expand_vars("https://$host$request_uri", session);
            ctx.status = 301;
            respond_with(
                session,
                301,
                &[("location", target)],
                "redirecting\n",
                None,
                ctx,
            )
            .await?;
            return Ok(true);
        }

        let mut route = site.match_location(&routing_path(session));

        // An internal `rewrite` re-enters location matching with the new path (nginx's
        // `last`); landing back in the same location stops the chain (nginx's `break`).
        let mut redirect: Option<(u16, String)> = None;
        let mut hops = 0usize;
        if let Some(first) = route {
            let mut current = first;
            loop {
                ctx.location = Some(current.index);
                let rewrite = match &current.location.rewrite {
                    Some(rewrite) => rewrite,
                    None => break,
                };
                let target = expand_vars(&rewrite.target, session);
                match rewrite.status {
                    Some(status) => {
                        redirect = Some((status, target));
                        break;
                    }
                    None => {
                        if ctx.orig_target.is_none() {
                            ctx.orig_target = Some(request_target(session).into_boxed_str());
                        }
                        if !set_path(session, &target) {
                            ctx.status = 400;
                            respond_error(session, 400, ctx).await?;
                            return Ok(true);
                        }
                        match site.match_location(&routing_path(session)) {
                            Some(next) if next.index != current.index => {
                                current = next;
                                hops += 1;
                                // nginx answers 500 for a rewrite cycle. Serving the request with
                                // the previous location and the new path would be a silent
                                // misroute, and the pairing is exactly what the loop just proved
                                // it cannot resolve.
                                if hops >= MAX_REWRITES {
                                    ctx.status = 500;
                                    // 配置里的重写环,运维必须看见;但客户端反复刷同一个路径就能
                                    // 每请求造一条,所以按站点开窗,一分钟一条(计数挂在下一条上)。
                                    let line = format!(
                                        "site `{}`: rewrite chain did not settle after {MAX_REWRITES} hops",
                                        site.name
                                    );
                                    if let Some(note) = pingora::utils::log_window::note(&format!(
                                        "rewrite:{}",
                                        site.name
                                    )) {
                                        log::warn!("{line}{note}");
                                    }
                                    respond_error(session, 500, ctx).await?;
                                    return Ok(true);
                                }
                            }
                            Some(_) => break,
                            None => {
                                route = None;
                                break;
                            }
                        }
                    }
                }
            }
            if route.is_some() {
                route = Some(current);
            }
        }

        // The location's own `redirect_https`, on the location the request ended up in and ahead of
        // that location's gates -- the same order the site-wide rule keeps one level up, and the
        // same reason: a plaintext request has no business authenticating over http. An explicit
        // `rewrite ... 30x` from that location is the more specific instruction, so it wins.
        if redirect.is_none()
            && !is_tls(session)
            && route.is_some_and(|route| route.location.redirect_https)
        {
            let target = expand_vars("https://$host$request_uri", session);
            ctx.status = 301;
            respond_with(
                session,
                301,
                &[("location", target)],
                "redirecting\n",
                None,
                ctx,
            )
            .await?;
            return Ok(true);
        }

        // The gates run on the location the request ended up in, which is why they come after the
        // rewrite loop: `rewrite: /private/x` from an open location must not escape the auth that
        // location was given. A request that matched no location runs the site's own gates before
        // its 404, so a site behind `basic_auth` never hands out which paths exist.
        if let GateOutcome::Answered = self
            .run_gates(session, ctx, &site, route.map(|route| route.location))
            .await?
        {
            return Ok(true);
        }
        let Some(route) = route else {
            ctx.status = 404;
            respond_error(session, 404, ctx).await?;
            return Ok(true);
        };

        let location = route.location;
        // `ai_proxy` 的前缀映射:`base_url` 写了路径前缀才改写(剥掉命中的本地前缀、换上它),
        // 没写就原样转发;接缝处恰好一个 `/`,query 一个字节都不动。放在这里而不是 `upstream_request_filter`:回源的请求行是从交给
        // 上游的那份 `RequestHeader` 建的,到那一步再改 `session` 的 URI 已经不影响发出去的请求行
        // (`rewrite` 同样是在进入上游之前改的)。也放在闸门之后:被拒的请求不该动过任何东西。
        // `rewrite` 的模板里没有「去掉本地前缀」这一档 —— 那张表是 nginx 口径,塞一个非 nginx 变量
        // 会让文档更难解释,所以这一步由 `ai_proxy` 自己做。
        if let Some(ai) = location.ai.as_deref() {
            let path = routing_path(session).into_owned();
            let mapped = ai_mapped_path(&location.path, &ai.path_prefix, &path);
            if mapped != path {
                // 访问日志要留客户端打的那一条路径,不是上游那一条 —— 和 `rewrite` 用的是同一个字段。
                ctx.orig_target = Some(request_target(session).into_boxed_str());
                if !replace_path(session, &mapped) {
                    ctx.status = 400;
                    respond_error(session, 400, ctx).await?;
                    return Ok(true);
                }
            }
        }
        if let Some((status, location_target)) = redirect {
            ctx.status = status;
            respond_with(
                session,
                status,
                &[("location", location_target)],
                "redirecting\n",
                Some(location),
                ctx,
            )
            .await?;
            return Ok(true);
        }

        // `0` is a configured "no cap", which is how a location lifts the cap its site set.
        if let Some(cap) = location.max_body_size.or(site.max_body_size)
            && cap > 0
        {
            match content_length(session) {
                // A declared length is rejected here, before anything else about the request is
                // looked at; framing holds the rest of the promise afterwards.
                Some(len) if len > cap => {
                    ctx.status = 413;
                    respond_error(session, 413, ctx).await?;
                    return Ok(true);
                }
                // No declared length -- `Transfer-Encoding: chunked`, or neither header: the cap
                // can only be enforced by measuring what arrives, so it goes to the body filter.
                None => ctx.body_cap = cap,
                Some(_) => {}
            }
        }

        // nginx `limit_rate` 的口径:限的是**平均投递速率**,不是单次写的时长。黑洞读端能把一条链路
        // (连后端一起)吊到客户端自己放弃,是因为只要响应塞得进内核发送缓冲,每一次写都算「没超时」,
        // `downstream_write_timeout` 于是永不触发 —— 本机实测 12.5s 才切,Linux 上 25s 都没切。按速率
        // 收口才有期限:累计「写不出去」的时间不得超过 `已发字节/速率`。追得上的客户端 stall≈0,不受
        // 影响。h2 那边 pingora 不实现(noop),但 h2 有流控,写立刻停住,`downstream_write_timeout`
        // 本身就构成期限(实测 2.04s),不需要这一条。放在静态文件分支之前,静态响应也归它管。
        session
            .as_downstream_mut()
            .set_min_send_rate(location.min_send_rate.filter(|r| *r > 0));

        if location.static_site.is_some() {
            if !cache::identity_allowed(&session.req_header().headers)
                && coding_for(location, session.req_header()).is_none()
            {
                ctx.status = 406;
                respond_error(session, 406, ctx).await?;
                return Ok(true);
            }
            ctx.status = serve_static(session, &site, route.index, ctx).await?;
            return Ok(true);
        }

        if let Some(rule) = &location.ret {
            ctx.status = rule.status();
            respond_local(session, rule, location, ctx.rid).await?;
            return Ok(true);
        }

        let Some(base) = &location.upstream else {
            // Validation promises one action per location, so this is a `rewrite`-only
            // location whose chain came back to where it started: nothing was ever going to
            // answer it. nginx answers 404 for a location without a content handler.
            ctx.status = 404;
            respond_error(session, 404, ctx).await?;
            return Ok(true);
        };
        // 灰度 / 蓝绿:这一发该去哪个组。切不出来(没配权重、身份缺失)就用 location 自己的
        // `upstream` —— 把无身份的请求哈希成一个空串灌进第一桶,是最容易在上线当天才发现的错。
        let name: &str = match location.split.as_deref() {
            Some(spl) => spl
                .target(&session.req_header().headers, ctx.client_ip)
                .unwrap_or(base.as_ref()),
            None => base.as_ref(),
        };
        match ctx
            .runtime
            .as_ref()
            .expect("runtime initialized before serving")
            .pools
            .get(name)
        {
            Some(group) => ctx.group = Some(group.clone()),
            None => {
                // Only reachable if a pool failed to build, which is a start-up error anyway.
                // 每个这种请求都会走到这里,所以按「监听口 + 上游」开窗:一分钟一条,不是每请求一条。
                let line = format!(
                    "listener {}: upstream `{name}` is not available",
                    self.listen_id
                );
                if let Some(note) =
                    pingora::utils::log_window::note(&format!("pool:{}:{}", self.listen_id, name))
                {
                    log::error!("{line}{note}");
                }
                ctx.status = 500;
                respond_error(session, 500, ctx).await?;
                return Ok(true);
            }
        }

        // The last thing before the request goes out, because it is only about the answer: the
        // encoder is built here so the coding it negotiates is settled before the cache key is
        // built from that same request header.
        // A `HEAD` has no body to feed an encoder, and what comes back from the backend already
        // describes the bytes a `GET` would send there -- so on this path the method is skipped.
        // A static `HEAD` is different: the description is ours to write, and it has to be the one
        // a `GET` gets (`serve_file`).
        ctx.compress = (session.req_header().method != Method::HEAD)
            .then(|| compressor(location.codings, session.req_header()))
            .flatten();
        Ok(false)
    }

    /// A chunked body declares no length, so `max_body_size` can only hold there by measuring
    /// what arrives. The counter runs only where a cap applies (`body_cap` is `0` everywhere
    /// else, and a request with a declared length never gets one), and it is one `u64` add per
    /// chunk: the bytes are already in hand on their way to the upstream, so nothing gets
    /// buffered in order to weigh them.
    ///
    /// Crossing the cap answers 413 and ends the request. Part of the body may already be at the
    /// backend by then, so the error is marked non-retryable -- another backend would only be
    /// handed the same oversized body.
    async fn request_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        _end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        if ctx.body_cap == 0 {
            return Ok(());
        }
        let Some(chunk) = body.as_ref() else {
            return Ok(());
        };
        ctx.body_seen = ctx.body_seen.saturating_add(chunk.len() as u64);
        if ctx.body_seen > ctx.body_cap {
            ctx.status = 413;
            let mut error = Error::new(HTTPStatus(413));
            error.set_retry(false);
            return Err(error);
        }
        Ok(())
    }

    async fn upstream_peer(
        &self,
        // The peer comes out of the pool and the context, never off the client's connection:
        // which backend this request goes to is decided by `ctx.client_ip`, already resolved.
        _session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> Result<Box<HttpPeer>> {
        let group = ctx
            .group
            .clone()
            .ok_or_else(|| Error::new_str("no upstream selected"))?;

        // 熔断开着就不再联系任何后端:这一发直接 503,一次都不试;半开时只有抢到探测位的那几条过去。
        // 排在选后端**之前**:被拒的请求不该占 `least_conn` 的在途计数,也不该在 `attempts` 里留痕,
        // 否则「闸拒了多少」和「后端被试了多少次」就分不开了。
        match group.breaker().shed(&group.options().circuit) {
            crate::pool::Shed::No => {}
            crate::pool::Shed::Probe(guard) => ctx.probe = Some(guard),
            crate::pool::Shed::Open { retry_after } => {
                group.metrics.breaker_shed();
                ctx.breaker_shed = Some(retry_after);
                ctx.status = 503;
                return Err(Error::new_str("circuit breaker open"));
            }
        }

        // 重试预算的账记在这里:「这一发是不是重试」只有选路这一步答得出来,而重试的决定散在三个
        // 钩子里(`next_upstream.statuses`、`fail_to_connect`、`error_while_proxy`)。
        group.note_attempt(ctx.attempts > 0);

        // The attempt counter perturbs the key: `Consistent::iter` restarts at `hash(key)`,
        // so an unchanged key would hand the retry the backend that just failed.
        let key = group.select_key(ctx.client_ip, ctx.attempts);
        let (backend, fallback) = match group.select(&key) {
            Some(backend) => (backend, false),
            // Every backend is excluded (active checks down, or passive cooldown): still hand
            // the request to one of them so the client sees the real upstream error, as nginx
            // does with its "all servers down" fallback.
            None => (
                group
                    .select_any(&key)
                    .ok_or_else(|| Error::new_up(pingora::prelude::ConnectError))?,
                true,
            ),
        };

        ctx.attempts += 1;
        ctx.fallback = fallback;
        // Counted before the connection is even attempted: a backend that takes 500ms to answer
        // is exactly the one `least_conn` is meant to steer around, and counting only after the
        // response would never see it busy.
        match group.track_capped(&backend) {
            Some(guard) => ctx.inflight = Some(guard),
            // 撞上限的是这一发。选路已经把满了的后端绕开过,走到这里要么是全组都满,要么是竞态。
            // 直接 503,不排队:orbweb 这一层没有「把请求排在后端门口」这件事,排队的代价最后由客户端
            // 的超时付,而那条慢连接正是把整组拖垮的那一条。
            None => {
                group.metrics.conn_rejected();
                ctx.conn_shed = true;
                ctx.status = 503;
                return Err(Error::new_str("upstream connection limit reached"));
            }
        }
        ctx.upstream_start = Some(Instant::now());
        ctx.backend = Some(backend.clone());
        let mut peer = group.peer(&backend);
        // One upstream can serve a WebSocket tunnel and an API at once, and those two want
        // different clocks: the tunnel's `read_timeout` has to outlast the application's ping
        // interval while the API should fail fast. The location's own values win over the
        // upstream's, which is what `group.peer` just wrote onto the peer.
        if let Some(location) = self.location(&*ctx) {
            if location.connect_timeout.is_some() {
                peer.options.connection_timeout = location.connect_timeout;
            }
            if location.read_timeout.is_some() {
                peer.options.read_timeout = location.read_timeout;
            }
            if location.write_timeout.is_some() {
                peer.options.write_timeout = location.write_timeout;
            }
        }
        Ok(Box::new(peer))
    }

    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        let Some(location) = self.location(ctx) else {
            return Ok(());
        };

        // 追踪:把这一段的 id 交给后端,它才能把自己挂到同一条追踪上。开了追踪就**覆盖**客户端带来的
        // 那一条 —— 带来的那条已经解析过,parent 是它的 span,原样转发会让后端变成网关这一段的兄弟。
        // `clear_request_headers` 里点名要清它的,清完这里不再补:那是配置明说的「这个头不要出去」。
        if let Some(ids) = ctx.trace
            && !location
                .clear_request_headers
                .iter()
                .any(|n| n.as_str() == trace::TRACEPARENT)
        {
            upstream_request
                .insert_header(trace::TRACEPARENT, ids.traceparent().as_str())
                .ok();
        }

        // HTTP/2 can carry the authority without a separate Host field. Preserve it when the
        // upstream request is translated to HTTP/1, before configured header edits are applied.
        if !upstream_request.headers.contains_key(header::HOST)
            && let Some(authority) = session.req_header().uri.authority()
        {
            upstream_request
                .insert_header(header::HOST, authority.as_str())
                .ok();
        }

        // These three headers are the reason an upstream can name its client, so they go out on
        // every proxied request — which also makes them the most expensive thing in this file that
        // a request pays for. Each value below is built without an allocation that can be avoided:
        // reading a header by its `HeaderName` constant rather than by text (parsing `"X-Forwarded-For"`
        // allocates), a static `HeaderValue` where the value is one of two constants, and the
        // client's own `Host` value copied instead of formatted through a `String`.
        if location.proxy_headers {
            if let Some(ip) = ctx.client_ip {
                append_xff(upstream_request, ip);
            }
            // Text spellings, not `HeaderName`: pingora writes a `HeaderName` on the wire with the
            // spelling from its own titled table and lowercases every name outside it
            // (`pingora-http/src/case_header_name.rs`), and these three are outside. A text name
            // costs one parse per request -- what it cost before -- and an origin that matches the
            // name case-sensitively keeps seeing the bytes it always saw.
            upstream_request
                .insert_header(
                    "X-Forwarded-Proto",
                    HeaderValue::from_static(if is_tls(session) { "https" } else { "http" }),
                )
                .ok();
            if let Some(host) = session.req_header().headers.get(&header::HOST) {
                upstream_request
                    .insert_header("X-Forwarded-Host", host.clone())
                    .ok();
            } else if let Some(authority) = session.req_header().uri.authority() {
                upstream_request
                    .insert_header("X-Forwarded-Host", authority.as_str())
                    .ok();
            }
        }

        // `&HeaderName`, not `name.as_str()`: the case-preserving map parses a text name back into
        // a `HeaderName` on every call, and these names were parsed once when the configuration was
        // compiled.
        for name in &location.clear_request_headers {
            upstream_request.remove_header(name);
        }
        for edit in &location.request_headers {
            upstream_request
                .insert_header(edit.wire.clone(), &edit.value)
                .ok();
        }
        for edit in &location.append_request_headers {
            upstream_request
                .append_header(edit.wire.clone(), &edit.value)
                .ok();
        }
        if let Some(host) = &location.host_rewrite {
            upstream_request.insert_header("Host", host.as_str()).ok();
        }
        // 替换模式:发给上游的是网关自己的凭据。客户端那一份已经在闸门里验过,但它不是上游的钥匙,
        // 发上去既没用也不该 —— 上游日志里会留下网关客户的密钥。透传模式不动它。
        if let Some(key) = location
            .ai
            .as_deref()
            .and_then(|ai| ai.upstream_key.as_deref())
        {
            match HeaderValue::from_str(&format!("Bearer {key}")) {
                Ok(value) => {
                    upstream_request
                        .insert_header(http::header::AUTHORIZATION, value)
                        .ok();
                }
                Err(e) => log::warn!(
                    "ai_proxy: the upstream key has bytes that are not a header value: {e}"
                ),
            }
        }
        // The client certificate is orbweb's to report. Whatever arrived under these two names is
        // dropped first, then ours goes out -- so this is not gated on `proxy_headers` (an operator
        // who turned on `client_auth` asked for the identity, and the IP is a different question),
        // nor on there being a certificate: a client that sent none has to clear the forged copy out
        // of the way too, and gets `X-SSL-Client-Verify: NONE` to say so.
        if let Some(cert) = client_tls(session) {
            // `HeaderName` for the removal (it matches case-insensitively and was parsed once), text
            // for the insert (pingora lowercases a name outside its titled table, and an origin that
            // reads these should keep seeing the spelling nginx uses).
            upstream_request.remove_header(&header::HeaderName::from_static("x-ssl-client-dn"));
            upstream_request.remove_header(&header::HeaderName::from_static("x-ssl-client-verify"));
            match cert.subject() {
                Some(dn) => match HeaderValue::from_str(dn) {
                    Ok(value) => {
                        upstream_request.insert_header(CLIENT_DN_HEADER, value).ok();
                        upstream_request
                            .insert_header(
                                CLIENT_VERIFY_HEADER,
                                HeaderValue::from_static("SUCCESS"),
                            )
                            .ok();
                    }
                    // A subject is only forwarded when it fits a header value. openssl's RFC 2253
                    // bundle escapes control bytes (a `\n` in a commonName included) and anything
                    // above ASCII, so a name printed by [`crate::tls::subject_line`] fits, and this
                    // branch is not expected to run: it is here because the bytes come from a
                    // certificate the client chose, and checking costs one pass. If it ever does
                    // fire, the access line still carries the subject -- the identity is lost to the
                    // backend and not to the operator.
                    Err(e) => log::warn!(
                        "client certificate subject cannot be forwarded as a header value ({e}); \
                         the subject is {dn:?}"
                    ),
                },
                None => {
                    upstream_request
                        .insert_header(CLIENT_VERIFY_HEADER, HeaderValue::from_static("NONE"))
                        .ok();
                }
            }
        }
        // `pass_headers`:鉴权服务说这个请求是谁,后端就该听见这句话。客户端自己送的同名头先删掉,
        // 不然伪造一个 `X-Auth-User` 就是自报身份;删是无条件的 —— 鉴权服务没回这个头的时候,留着
        // 客户端那份比一个都没有更糟。
        //
        // 每一轮回源都重做一遍(先删后加),所以重试不会因为第一轮加过而把同一个头叠成两份。
        if let Some(gate) = location.auth.as_deref() {
            for name in gate.pass_names() {
                upstream_request.remove_header(name);
            }
            for (name, value) in ctx.auth_pass.iter() {
                upstream_request
                    .append_header(name.clone(), value.clone())
                    .ok();
            }
        }
        Ok(())
    }

    /// Compress the backend's answer before anything else looks at it.
    ///
    /// This is the upstream hook rather than [`Self::response_filter`] for one reason: it runs
    /// before pingora writes the response to the store, so what is stored is what the client got.
    /// Compressing later would keep the plain bytes and replay them to the next reader as a body
    /// whose `Content-Encoding` had already been promised, and compressing per reader would pay for
    /// the same bytes once per request.
    async fn upstream_response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        // A retry answers with a second response header, and the encoder of the attempt that just
        // failed has left its header phase already: reusing it would compress this answer's body
        // without ever having marked its headers. The new answer gets a new encoder.
        if ctx
            .compress
            .as_ref()
            .is_some_and(|encoder| !encoder.is_header_phase())
        {
            ctx.compress = self
                .location(ctx)
                .and_then(|location| compressor(location.codings, session.req_header()));
        }
        let status = upstream_response.status.as_u16();
        if let Some(encoder) = ctx.compress.as_mut() {
            encoder.filter_header(upstream_response, matches!(status, 204 | 304));
        }
        if !matches!(status, 100..=199 | 204 | 304)
            && !cache::response_encoding_allowed(
                &session.req_header().headers,
                &upstream_response.headers,
            )
        {
            return Err(Error::new(HTTPStatus(406)));
        }
        Ok(())
    }

    fn upstream_response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> Result<Option<Duration>> {
        // Only a ctx that has seen its response header may be fed bytes: the encoder panics in the
        // header phase, and a `1xx` answer leaves it there on purpose.
        let Some(encoder) = ctx
            .compress
            .as_mut()
            .filter(|encoder| !encoder.is_header_phase())
        else {
            return Ok(None);
        };
        // The encoder answers `None` for a chunk it has swallowed without producing bytes, which is
        // normal mid-stream. The last call -- no data, stream ended -- is where the footer comes
        // from, so a response that ends without it is a truncated gzip stream, not a short one.
        encoder.filter_body(body, end_of_stream);
        Ok(None)
    }

    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        // 1xx headers arrive as their own response header: they say nothing about backend
        // health, they are not the response, and rewrites must not land on them. `101` is the one
        // that is the response -- pingora treats the upgrade as final and the tunnel carries
        // nothing else to the client -- so the backend's name would otherwise survive the whole
        // session on the only header the client ever sees. The location's own rewrites still skip
        // it: they are edits to a response, and this is a handshake.
        if upstream_response.status.is_informational() {
            if upstream_response.status.as_u16() == 101 {
                stamp_server_header(upstream_response);
                // The tunnel *is* the response, and it ends when the client says so: holding its
                // grace slot would make every stop wait the full `grace_period` for a session that
                // is not going to finish on its own.
                if let Some(slot) = ctx.drain.as_ref() {
                    slot.release();
                }
            }
            return Ok(());
        }
        // `text/event-stream` is the same endlessness wearing a 200 — the same judgement the slow
        // request copy makes from the same header (`is_event_stream`), for the same reason: `rt` is
        // the lifetime of the stream, not the time something took.
        if is_event_stream(upstream_response.headers.get(http::header::CONTENT_TYPE)) {
            if let Some(slot) = ctx.drain.as_ref() {
                slot.release();
            }
        }
        if let Some(group) = ctx.group.as_ref() {
            // `next_upstream.statuses`: discard this response and try another backend.
            // Nothing has reached the client yet — `response_filter` runs before the header is
            // flushed — so only the last attempt is ever visible.
            let opts = group.options();
            let status = upstream_response.status.as_u16();
            let switch_backend = !ctx.fallback
                && ctx.attempts <= opts.retries
                && group.backend_count() > 1
                && opts.next_upstream.statuses.contains(&status);
            if switch_backend && !group.budget_allows_retry() {
                // 本来要换一条后端,预算不答应:这一发的答复原样交给客户端 —— 一个后端答 502 时,
                // 「把 502 还给客户端」比「再花一条后端去够它」诚实,而预算就是用来决定什么时候认输的。
                group.metrics.retry_refused();
            } else if switch_backend {
                if let Some(backend) = &ctx.backend {
                    // nginx counts this against `max_fails`: a backend that keeps answering
                    // 502 belongs out of rotation, not marked healthy.
                    group.note_failure(backend);
                    group
                        .backend_metrics(backend)
                        .failure(crate::metrics::BackendFailure::Status);
                }
                let mut e = Error::new_up(HTTPStatus(status));
                e.set_retry(true);
                return Err(e);
            }
            if let Some(backend) = &ctx.backend {
                // A response arrived: the backend is alive regardless of earlier connect failures.
                group.note_success(backend);
            }
            // 熔断只看「这一发后端答话了没有」,与 `passive:` 同一口径。
            group
                .breaker()
                .record(true, ctx.probe.is_some(), &group.options().circuit);
        }
        account_upstream_time(ctx);
        // Before the location's edits, so they can still drop or replace it.
        stamp_server_header(upstream_response);

        if let Some(location) = self.location(ctx) {
            // Written before the location's own header edits so `response_headers` can override or
            // `clear_response_headers` drop it: it exists to make cache behaviour visible in a
            // curl, not to be a contract.
            if location.cache.is_some() {
                let verdict = if !cache_eligible(session.req_header())
                    || ctx
                        .site
                        .as_ref()
                        .and_then(|site| site.cache_epoch.get())
                        .is_none()
                {
                    "BYPASS"
                } else if ctx.stale_on_error {
                    // The origin is failing; the body going out is the one already in the store.
                    "STALE"
                } else {
                    cache::verdict(&session.cache.phase())
                };
                // The site's own counters: a graph filtered to one site asks
                // `orbweb_cache_responses_total{site="…"}`, and a process-wide series answers it
                // with nothing. `location(ctx)` being `Some` is what proves the site is here.
                if let Some(site) = &ctx.site {
                    site.metrics.cache_verdict(verdict);
                }
                upstream_response
                    .insert_header("X-Cache", HeaderValue::from_static(verdict))
                    .ok();
            }
            stamp_cors(session.req_header(), location, upstream_response);
            for name in &location.clear_response_headers {
                upstream_response.remove_header(name.as_str());
            }
            for edit in &location.response_headers {
                upstream_response
                    .insert_header(edit.wire.clone(), &edit.value)
                    .ok();
            }
        }
        Ok(())
    }

    /// Turn the cache on for requests whose location stores responses.
    ///
    /// A request carrying `Authorization` is left out entirely, lookup included: an entry stored
    /// for an anonymous request would otherwise be handed to a client the origin would have
    /// answered differently.
    fn request_cache_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<()> {
        let Some(store) = self.cache else {
            return Ok(());
        };
        if self.location(ctx).and_then(|l| l.cache.as_ref()).is_none() {
            return Ok(());
        }
        if !cache_eligible(session.req_header())
            || ctx
                .site
                .as_ref()
                .and_then(|site| site.cache_epoch.get())
                .is_none()
        {
            return Ok(());
        }
        // The lock is not optional in practice: without it pingora never enters the
        // serve-stale / background-refresh branch, so an expired entry would send every concurrent
        // request to the origin instead of one refetching while the others wait. A waiter gives up
        // after a second and fetches for itself, which is nginx's `proxy_cache_lock_timeout`
        // semantics and a bound on how long one stalled upstream can hold up every request for a
        // key. (`CacheOptionOverrides` is `#[non_exhaustive]`, so it is filled in from its default
        // instead of being built in one expression.)
        let mut options = CacheOptionOverrides::default();
        options.wait_timeout = Some(Duration::from_secs(1));
        session.cache.enable(
            // The pingora half of the store: `Store` is orbweb's own trait, and `enable` wants the
            // `Storage` object it was written against.
            store as &(dyn pingora::cache::Storage + Sync),
            None,
            None,
            Some(crate::cache::lock()),
            Some(options),
        );
        Ok(())
    }

    /// `{scheme}://{host}{path}?{query}`, the same shape nginx uses for `proxy_cache_key`. The
    /// scheme keeps one backend serving both `http` and `https` listeners from mixing their
    /// entries; the query is part of the identity because orbweb does not normalise it.
    ///
    /// A location with `cache.vary` adds the second half of the key: this request's values for the
    /// headers it keys on, so the variants of one URL live side by side instead of overwriting each
    /// other. `POST /cache/purge` matches on the first half, so a purge takes every variant of the
    /// URL with it.
    fn cache_key_callback(&self, session: &Session, ctx: &mut Self::CTX) -> Result<CacheKey> {
        let req = session.req_header();
        let host = req
            .headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .or_else(|| req.uri.authority().map(|a| a.as_str()))
            .unwrap_or("");
        let scheme = if is_tls(session) { "https" } else { "http" };
        let path = req.uri.path();
        let key = match req.uri.query() {
            Some(query) => format!("{scheme}://{host}{path}?{query}"),
            None => format!("{scheme}://{host}{path}"),
        };
        let site = ctx
            .site
            .as_ref()
            .ok_or_else(|| Error::new_str("cache key requested without a site"))?;
        let generation = site
            .cache_epoch
            .get()
            .ok_or_else(|| Error::new_str("cache generation is not initialized"))?;
        let mut tag = cache::namespace_tag(&self.listen_id, &site.name, generation);
        if let Some(policy) = self.location(ctx).and_then(|l| l.cache.as_ref()) {
            tag.push_str(&cache::variant_key(&req.headers, &policy.vary));
        }
        // A compressing location stores one coding's bytes, not the response, and a hit never
        // reaches the compressor -- so what identifies those bytes is what this client can decode.
        // Keyed on the coding orbweb would produce instead, a body whose coding a backend chose for
        // a wider `Accept-Encoding` lands in front of a client that cannot decode it, and the same
        // request on a MISS is fine: see `cache::encoding_class`.
        if let Some(class) = cache::encoding_class(
            &req.headers,
            self.location(ctx).map(|l| l.codings).unwrap_or_default(),
        ) {
            tag.push_str("accept-encoding=");
            tag.push_str(&class);
            tag.push('\u{1}');
        }
        // 灰度桶必须分键:canary 的答话若被存成这个 URL 的唯一一份,稳定版的访客就会拿到它 ——
        // 与下面 CORS 那一格同一条理由,而这里连浏览器都不会替你报错:两个版本长得越像越难查。
        // `ctx.group` 是这一发真正被分到的那个组(在选 location 的同一趟里定下的)。
        if self.location(ctx).is_some_and(|l| l.split.is_some()) {
            if let Some(group) = &ctx.group {
                tag.push_str("bucket=");
                tag.push_str(&group.name);
                tag.push('\u{1}');
            }
        }
        // 回具体 Origin 的答话不能跨源复用:缓存键里本来没有 Origin,存下 A 源的那份就会发给 B 源,
        // 而浏览器只会把 B 拒掉 —— 日志里却一切正常。配 `*` 的 location 所有源同一份答话,不用带。
        if self
            .location(ctx)
            .and_then(|l| l.cors.as_deref())
            .is_some_and(|c| c.echoes_origin())
            && let Some(origin) = req
                .headers
                .get(http::header::ORIGIN)
                .and_then(|v| v.to_str().ok())
        {
            tag.push_str("origin=");
            tag.push_str(origin);
            tag.push('\u{1}');
        }
        let version = self
            .cache
            .map(|store| store.purge_version())
            .unwrap_or_default();
        Ok(CacheKey::new(key, format!("{version}#{tag}")))
    }

    /// Whether an expired body already in the store may answer while it is refreshed.
    ///
    /// pingora's default answers this `false` for the revalidation case (it only ever serves stale
    /// after an upstream error), which would make the `stale-while-revalidate` window computed in
    /// [`crate::cache::decide`] unreachable: every request arriving just after expiry would go to
    /// the origin instead of one refreshing while the rest are served from the store. The window
    /// *is* the permission — the origin asked for it in its `Cache-Control` or the location did —
    /// and pingora has already bounded it before calling this hook. For the stale-*if-error* case,
    /// where the origin is failing rather than slow, keep pingora's reading: only a genuine
    /// upstream failure justifies handing out a body the origin has retired.
    fn should_serve_stale(
        &self,
        _session: &mut Session,
        ctx: &mut Self::CTX,
        error: Option<&Error>,
    ) -> bool {
        let serve = match error {
            None => true,
            Some(e) => e.esource() == &ErrorSource::Upstream,
        };
        if serve && error.is_some() {
            ctx.stale_on_error = true;
        }
        serve
    }

    /// What the origin allows, inside what the location allows.
    fn response_cache_filter(
        &self,
        session: &Session,
        resp: &ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> Result<RespCacheable> {
        let policy = match self.location(ctx).and_then(|l| l.cache.as_ref()) {
            Some(policy) => policy,
            None => {
                return Ok(RespCacheable::Uncacheable(NoCacheReason::Custom(
                    "location does not cache",
                )));
            }
        };
        let authorization = session
            .req_header()
            .headers
            .contains_key(header::AUTHORIZATION);
        Ok(cache::decide_at(
            policy,
            resp,
            authorization,
            std::time::SystemTime::now(),
            ctx.upstream_start
                .map(|start| start.elapsed())
                .unwrap_or_default(),
        ))
    }

    /// 连接是新建的还是从池里拿的。这一格回答的是「到后端的 keepalive 到底有没有发生」:
    /// `reused="false"` 一直在涨,要么池子开小了,要么后端在关空闲连接 —— 两种都表现为回源变慢,
    /// 而在组的指标上看不出来。
    async fn connected_to_upstream(
        &self,
        _session: &mut Session,
        reused: bool,
        _peer: &HttpPeer,
        #[cfg(unix)] _fd: std::os::unix::io::RawFd,
        #[cfg(windows)] _sock: std::os::windows::io::RawSocket,
        _digest: Option<&pingora::protocols::Digest>,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        if let (Some(group), Some(backend)) = (&ctx.group, &ctx.backend) {
            group.backend_metrics(backend).connection(reused);
        }
        Ok(())
    }

    /// Count connect failures and cap retries at the upstream's `retries`.
    fn fail_to_connect(
        &self,
        _session: &mut Session,
        _peer: &HttpPeer,
        ctx: &mut Self::CTX,
        mut e: Box<Error>,
    ) -> Box<Error> {
        account_upstream_time(ctx);
        if let Some(group) = ctx.group.as_ref() {
            let probe = ctx.probe.is_some();
            group
                .breaker()
                .record(false, probe, &group.options().circuit);
        }
        if let (Some(group), Some(backend)) = (&ctx.group, &ctx.backend) {
            group.note_failure(backend);
            group
                .backend_metrics(backend)
                .failure(crate::metrics::BackendFailure::Connect);
        }
        let budget = ctx.group.as_ref().map(|g| g.options().retries).unwrap_or(0);
        // The fallback pick is a backend that was just rejected: retrying it repeats the same
        // connect timeout instead of answering the client, so only the first attempt runs.
        let wants_retry = ctx.attempts <= budget && !ctx.fallback;
        // 预算:一条后端连着拒了几发之后,后面的请求不再挨个去试第二条 —— 一台机器坏了最坏的
        // 样子不是它慢,是每个请求都替它多付一次连接超时。
        let out_of_budget = ctx.group.as_ref().is_some_and(|g| !g.budget_allows_retry());
        if wants_retry && out_of_budget {
            if let Some(group) = ctx.group.as_ref() {
                group.metrics.retry_refused();
            }
        }
        e.set_retry(wants_retry && !out_of_budget);
        e
    }

    async fn fail_to_proxy(
        &self,
        session: &mut Session,
        e: &Error,
        ctx: &mut Self::CTX,
    ) -> FailToProxy {
        // 熔断拒答:一个后端都没联系,所以这不是「回源失败」而是「我们知道后端在失败,先不回源」。
        // 状态码要分清:502 是「我没打通」,503 是「暂时别再来」,而后者只有配上 `Retry-After` 才
        // 真的是「别再来」,否则客户端的下一发就顶在闸上。
        // 后端满了的 503:与熔断同一份答复形状(带 `Retry-After`,给一秒就够 —— 满不长),但原因是
        // 「在途数到顶了」,所以计数与日志各记各的。一个字节都没往后端发,下游连接照旧干净。
        if ctx.conn_shed {
            ctx.status = 503;
            respond_error_retry_after(session, 503, ctx, Duration::from_secs(1))
                .await
                .unwrap_or_else(|e| log::debug!("downstream gone before the 503: {e}"));
            return FailToProxy {
                error_code: 503,
                can_reuse_downstream: true,
            };
        }
        if let Some(after) = ctx.breaker_shed {
            ctx.status = 503;
            respond_error_retry_after(session, 503, ctx, after)
                .await
                .unwrap_or_else(|e| log::debug!("downstream gone before the 503: {e}"));
            // 没碰过后端,下游连接干净得很,可以接着用(其余分支的 `false` 是因为请求可能只发了一半)。
            return FailToProxy {
                error_code: 503,
                can_reuse_downstream: true,
            };
        }
        // 客户端在收的方向上没了:我们已经决定要回的那个状态优先 —— 静态文件未命中的 404 就存在
        // `ctx.status` 里,别让它被记成 500。也不再回第二条错误响应:对着一条已经断掉的流再写一份
        // 响应,只会再失败一次。方向不用猜:出站方向在 `vendor/pingora-core` 里造错误的时候就贴了
        // `as_down()` / `into_down()`,回源方向贴 `into_up()`,到这里的 `esource` 是可信的。
        if let Some(code) = downstream_error_code(e, ctx.status) {
            if code == 408 {
                // 读超时是还能回话的客户端,这条要真发出去
                let _ = respond_error(session, code, ctx).await;
            }
            account_upstream_time(ctx);
            ctx.status = code;
            return FailToProxy {
                error_code: code,
                can_reuse_downstream: false,
            };
        }
        let code = match e.etype() {
            pingora::prelude::HTTPStatus(code) => *code,
            _ => match e.esource() {
                ErrorSource::Upstream => match e.etype() {
                    pingora::prelude::ConnectTimedout
                    | pingora::prelude::TLSHandshakeTimedout
                    | pingora::prelude::ReadTimedout
                    | pingora::prelude::WriteTimedout => 504,
                    _ => 502,
                },
                ErrorSource::Downstream => match e.etype() {
                    pingora::prelude::WriteError
                    | pingora::prelude::ReadError
                    | pingora::prelude::ConnectionClosed
                    // h2 那边「客户端把连接或流撤了」报的是 `H2Error`(pingora 的 catch-all,
                    // 原因在 cause 链上,比如 TLS 的 unexpected eof)。它和上面三个是同一件事:
                    // 对端没了,我们一个字节的响应都没发出去 —— 那就记 0(第 06 条的 h1 撤流就是
                    // 0),不是 400:400 读起来像「我们判定请求不合法并回了响应」,而这里没人听见。
                    // 真的 h2 帧违规在 `err=` 里仍是 `H2Error` + 原因,没被这个 0 抹掉。
                    | pingora::prelude::H2Error => 0,
                    // 读超时与**写**超时是同一档:对端还在,只是慢或者不读了。写超时原先落到
                    // `_ => 400`,而 400 读起来是「我们判定这个请求不合法并回了响应」—— 正是上面
                    // 那段注释拒绝的形状:响应头的写超时(`vendor/pingora-core` 的
                    // `v1/server.rs:759` 把它 `into_down()`)里,请求没有任何不对的地方。
                    pingora::prelude::ReadTimedout | pingora::prelude::WriteTimedout => 408,
                    _ => 400,
                },
                ErrorSource::Internal | ErrorSource::Unset => 500,
            },
        };
        // 「408 要真发出去」的前提是对端还在收 —— 那对读超时成立,对写超时不成立:它刚证明自己不读,
        // 再写一条响应只会对着同一个黑洞把写超时再耗满一遍,连接与任务被占两倍时间。状态照记,字不写。
        let client_not_reading = *e.esource() == ErrorSource::Downstream
            && matches!(e.etype(), pingora::prelude::WriteTimedout);
        if code > 0 && !client_not_reading {
            respond_error(session, code, ctx)
                .await
                .unwrap_or_else(|e| log::debug!("downstream gone before error response: {e}"));
        }
        account_upstream_time(ctx);
        ctx.status = code;
        FailToProxy {
            error_code: code,
            // The request may have been partially forwarded; do not reuse the connection.
            can_reuse_downstream: false,
        }
    }

    /// A status we chose to answer with is not a proxy failure. The body cap is the one today: it
    /// is already in the access log with its status and in the site's counters, and a client being
    /// refused should not get a free ERROR line for every refusal -- that is how a log file
    /// becomes the second thing an attack fills up.
    ///
    /// The other place that raises `HTTPStatus` is `next_upstream.statuses`, a backend that
    /// answered 502 and gets discarded: that one comes from upstream and stays in the log, because
    /// a backend that keeps answering 502 is worth reading about.
    ///
    /// The second half demotes rather than suppresses. pingora logs every final proxy error at
    /// `ERROR`, and a large share of what lands there is a client hanging up: the management page's
    /// `/logs/stream` is a response that never ends, so every switch of its log tab resets the
    /// stream, and a browser that navigates away mid-download does the same to a content request.
    /// Those requests already got their bytes -- the access log holds the `200` -- yet with an admin
    /// page open somewhere the ERROR stream fills up with successes and buries the upstream faults
    /// that need reading. Downstream-sourced errors are re-logged here at `debug` with the same text
    /// and the same request; upstream and internal faults keep their `ERROR`.
    ///
    /// `debug` and not WARN, because nothing is lost by going that far: the access line for the same
    /// request already carries `err=` with this same error and the status it ended on, and the site's
    /// counters have it too. Deployed numbers (WORKLOG 6.82): a quiet five-minute window held five of
    /// these, each one facing a *successful* access line -- the page's own SSE stream, and two
    /// WebSocket joins that ran 135s and 125s with `ut == rt` while the visitor simply left. The
    /// commonest text is `Client closed H2, reason: stream no longer needed`, which is the client's
    /// RST_STREAM(CANCEL) read back off `read_body_or_idle`: the request was over, the peer let go.
    /// `RUST_LOG='info,orbweb::proxy=debug'` or `PUT /log/level` brings the line back when a client
    /// behaviour does need looking at.
    fn suppress_error_log(&self, session: &Session, ctx: &Self::CTX, e: &Error) -> bool {
        // 熔断拒答是我们主动拒的,不是「代理失败」:访问行里 503 与 `err=` 都在,再补一条 ERROR 就
        // 等于让开闸期间的每一发都往日志里写一行 —— 后端正需要喘口气的时候不该被日志再压一遍。
        if ctx.breaker_shed.is_some() {
            return true;
        }
        if matches!(e.etype(), HTTPStatus(code) if (400..500).contains(code))
            && *e.esource() != ErrorSource::Upstream
        {
            return true;
        }
        if !is_client_side(e) {
            return false;
        }
        let request = session.req_header();
        let host = request
            .headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("-");
        // 地址按地址写:`{:?}` 打 `Option<SocketAddr>` 会带出 `Some(Inet(..))` 那个枚举标签,
        // 读的人得先剥一层。`-` 是「这条会话没有地址可写」,与「没写这个字段」是两件事 ——
        // `vendor/pingora-proxy` 里请求头没读完那一句也是这个形状。
        let client = match session.client_addr() {
            Some(addr) => addr.to_string(),
            None => "-".to_string(),
        };
        log::debug!(
            "Fail to proxy (client side): {e}, {} {} Host: {host}, client: {client}",
            request.method.as_str(),
            request.uri,
        );
        true
    }

    /// Retry a `POST`/`PATCH` as well when `non_idempotent: true` says the upstream is
    /// idempotent-safe. A truncated retry buffer is the one case that never retries: the body
    /// would reach the next backend in pieces.
    fn error_while_proxy(
        &self,
        peer: &HttpPeer,
        session: &mut Session,
        e: Box<Error>,
        ctx: &mut Self::CTX,
        client_reused: bool,
    ) -> Box<Error> {
        account_upstream_time(ctx);
        // 「哪个后端」这层上下文只对回源方向的错误有意义。下游方向的错误(客户端撤走、写不出去)
        // 也贴上它,访问行就成了 `err="Downstream … context: Peer: addr: <后端>"` —— 方向写着
        // 客户端,文案里却挂着后端,读日志的人会去找后端的毛病;`backend=` 字段本来就写着它。
        let mut e = if *e.esource() == ErrorSource::Downstream {
            e
        } else {
            e.more_context(format!("Peer: {}", peer))
        };
        // 熔断记账只数回源方向的失败。下游方向(客户端撤走、我们写不出去)也走这个钩子,把它记进去
        // 就等于让「客户端刷新页面」给后端记过。响应头已经发出去的那一条照记:后端把连接掐了就是
        // 它的失败,只是这一发不能再重试了(重试与否由下面那段定,与这里无关)。
        if *e.esource() == ErrorSource::Upstream {
            if let Some(group) = ctx.group.as_ref() {
                let probe = ctx.probe.is_some();
                group
                    .breaker()
                    .record(false, probe, &group.options().circuit);
            }
        }
        let idempotent = session.req_header().method.is_idempotent();
        let allowed = ctx
            .group
            .as_ref()
            .is_some_and(|g| g.options().next_upstream.non_idempotent);
        // 预算也管这一条路:回源方向的错误本来会换一条后端再来一次,下游方向的错误本来就不重试。
        let out_of_budget = ctx
            .group
            .as_ref()
            .is_some_and(|g| *e.esource() == ErrorSource::Upstream && !g.budget_allows_retry());
        if session.retry_buffer_truncated() || (!idempotent && !allowed) {
            e.set_retry(false);
        } else if out_of_budget {
            if let Some(group) = ctx.group.as_ref() {
                group.metrics.retry_refused();
            }
            e.set_retry(false);
        } else {
            e.retry.decide_reuse(client_reused);
        }
        e
    }

    async fn logging(&self, session: &mut Session, error: Option<&Error>, ctx: &mut Self::CTX) {
        // What the client actually got wins: if the upstream died mid-body the error code is
        // 502 while a 200 header block was already written.
        let written = session.as_downstream().response_written();
        let status = match written.filter(|h| !h.status.is_informational()) {
            Some(header) => header.status.as_u16(),
            // A tunnel has no final response: the `101` is the whole HTTP exchange, and what came
            // after it has no status of its own. Without this a WebSocket session logs status 0 --
            // and `StatusClass::of(0)` is `err`, so an hour-long connection that closed cleanly
            // shows up as a failed request.
            None if session.as_downstream().was_upgraded() => 101,
            None => ctx.status,
        };
        // Counted whether or not the access log is on: a site that does not want log lines still
        // wants to be graphable, and a scrape that disagrees with the access log is worse than one
        // that does not exist.
        let seconds = ctx.start.elapsed().as_secs_f64();
        let class = StatusClass::of(status, error.is_some());
        match &ctx.site {
            Some(site) => site.metrics.record(class, seconds),
            None => self.unmatched.record(class, seconds),
        }
        // Tries, not retries: `attempts / requests` is the retry rate. `attempts == 0` means this
        // request never got a backend handed to it -- the breaker refused it, or the pool was empty
        // -- so neither the attempt count nor the duration histogram gets a sample: writing one
        // would put a 0-second "upstream call" on the graph for a request that never left the box.
        if let Some(group) = &ctx.group {
            if ctx.attempts > 0 {
                group.metrics.record(
                    ctx.upstream_us.unwrap_or(0) as f64 / 1_000_000.0,
                    ctx.attempts as u64,
                );
            }
        }
        // 追踪的 span 在访问日志开关**之前**交出去:不想写访问行的站点照样要能看图,和上面
        // 那批指标同一个理由。
        if let Some(ids) = ctx.trace {
            if trace::wanted(&ids, status) {
                emit_spans(session, ctx, &self.listen_id, ids, status, error);
            }
        }
        // Requests rejected before a site matched still get logged, with the server default.
        let settings = ctx
            .site
            .as_ref()
            .map(|s| &s.access_log)
            .unwrap_or(&self.default_log);
        if !settings.enabled {
            return;
        }
        let client = client_addr(session, ctx.client_ip);
        // The name the client asked for, before any of it was matched to a site: a line reading
        // `site=catchall` is only useful if it also says what was being asked for.
        let host = host_for_log(session);
        let req = session.req_header();
        let total_ms = ctx.start.elapsed().as_millis();
        // What the client asked for, not what the last `rewrite` turned it into.
        let target: std::borrow::Cow<str> = match &ctx.orig_target {
            Some(original) => original.as_ref().into(),
            None => request_target(session).into(),
        };
        // Only worth a field when it differs from what is being reported: normalisation is the
        // reason this is kept at all, and a target it did not touch says nothing.
        let raw = ctx
            .raw_target
            .as_deref()
            .filter(|raw| *raw != target.as_ref());
        let header = |name: http::HeaderName| {
            req.headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
        };
        let backend = ctx
            .backend
            .as_ref()
            .map(|b| b.addr.to_string())
            .unwrap_or_else(|| "-".into());
        // `ErrorType::Custom` 那一类错误(`Error::new_str` 造出来的)渲染出来前面带一个空格:
        // `chain_display` 先写方向(`Unset` 是空串)再写 `" " + 类型名`,于是访问行成了
        // `err=" circuit breaker open"` —— 读的人要先猜那不是笔误。行里别的字段都没有这种空白。
        let err = error.map(|e| e.to_string().trim().to_owned());
        let cert = client_tls(session);
        let fields = AccessFields {
            rid: ctx.rid,
            listener: &self.listen_id,
            client: &client,
            host: &host,
            site: ctx.site.as_ref().map(|s| s.name.as_ref()).unwrap_or("-"),
            hostmatch: match ctx.name_match {
                Some(NameMatch::Named) => "name",
                Some(NameMatch::Default) => "catchall",
                None => "-",
            },
            location: ctx
                .location
                .and_then(|i| ctx.site.as_ref().map(|s| s.locations[i].path.as_str()))
                .unwrap_or("-"),
            method: req.method.as_str(),
            path: &target,
            raw_target: raw,
            proto: version_of(req.version),
            status,
            upstream: ctx.group.as_ref().map(|g| g.name.as_str()).unwrap_or("-"),
            backend: &backend,
            upstream_ms: ctx.upstream_us.unwrap_or(0) / 1000,
            total_ms,
            sent: session.as_downstream().body_bytes_sent() as u64,
            recv: session.as_downstream().body_bytes_read() as u64,
            attempts: ctx.attempts,
            user: ctx.user.as_deref(),
            auth: ctx.auth.as_deref(),
            mtls: cert.map(ClientTls::state).unwrap_or("-"),
            client_dn: cert.and_then(ClientTls::subject),
            referer: opt_str(header(http::header::REFERER)),
            user_agent: opt_str(header(http::header::USER_AGENT)),
            err: err.as_deref(),
        };
        let line = logging::line(settings.format, &fields);
        // A 101 is not a request that took long; it is a connection that stayed up. For an upgraded
        // connection `total_ms` is the session's length, so a threshold meant to catch slow requests
        // warns once per WebSocket that outlived it -- measured on a production box, 3 of 3 `slow`
        // lines were 101s and 0 were slow requests, the signal was entirely gone. `metrics` already
        // treats this status as its own class (`StatusClass::Upgrade`); the slow copy follows.
        //
        // `text/event-stream` is the same distortion wearing a 200: `total_ms` is how long the
        // stream stayed open, not how long anything took. Measured on the same production box over
        // 48 hours, 44 of its 50 `slow` lines were the log page's own stream and the 6 left over
        // were real slow transfers -- the threshold's whole value was in the minority. A body with
        // no length stays in: a chunked download that takes 25 s *is* a slow request, and no other
        // content type declares endlessness the way this one does.
        let streaming = is_event_stream(
            written
                .filter(|h| !h.status.is_informational())
                .and_then(|h| h.headers.get(http::header::CONTENT_TYPE)),
        );
        let slow = settings
            .slow
            .is_some_and(|slow| Duration::from_millis(total_ms as u64) >= slow)
            && status != 101
            && !streaming;
        // The slow copy goes out *after* the access line, which is the order the pair has always
        // had in the error log and in `GET /logs/stream` -- `docs/04-features.md` describes it as
        // the same line logged 再打一次, and an operator reading the file top down expects the
        // request first. It is formatted from the fields rather than cloned from `line`: the
        // repeat drops the `[clock] ` the access line leads with, because the logger stamps every
        // line it writes with a clock of its own. Re-formatted, not cloned, and paid only by a
        // request slow enough to be worth a second look.
        let slow_copy = slow.then(|| logging::line_repeat(settings.format, &fields));
        match &settings.file {
            Some(path) => {
                // Offered to `GET /logs/stream` at acceptance: an async writer cannot say by
                // the time the request ends whether the disk took the line, and a line the
                // disk later drops (full, warned, counted on `GET /metrics`) is still worth
                // showing the page. It also keeps the pair's order — the `slow` copy below
                // publishes on this same thread, and the page must see the request before
                // its repeat (`tmp/logs_check.sh` asserts it). With no control API nobody can
                // read the ring, and `live::publish` then costs one atomic load.
                live::publish(live::ACCESS, &line);
                self.logs.write(path, line);
            }
            None => log::info!(target: "access", "{line}"),
        }
        if let Some(copy) = slow_copy {
            log::warn!(target: "slow", "{copy}");
        }
    }

    /// Leave a marker on the connection so pingora's `first_request` means what its name says.
    ///
    /// pingora derives it as `session.take_connection_user_context().is_none()`
    /// (`pingora-proxy/src/lib.rs::process_new_http`), and this hook is the only thing that ever
    /// fills that slot. With the default `None` every connection looks like a first request, so a
    /// connection retired *after* being served still gets held for `FIRST_REQUEST_SETTLE` (250 ms)
    /// at shutdown instead of being dropped the moment the broadcast fires.
    ///
    /// HTTP/2 never calls this hook (a stream is not a connection), so h2 streams keep looking
    /// "first" -- pingora's limitation. The h1 half is where the pool actually sits.
    fn persist_connection_context(
        &self,
        _session: &Session,
        _ctx: &Self::CTX,
    ) -> Option<Box<dyn std::any::Any + Send + Sync>> {
        Some(Box::new(ConnectionServed))
    }
}

/// The marker [`ProxyHttp::persist_connection_context`] leaves; nothing reads its value, only its
/// presence matters (it is what tells pingora this connection has been served).
struct ConnectionServed;

/// Size of a request header block as it sits on the wire: the request line, every header as
/// `Name: value\r\n`, and the blank line that closes it -- what nginx's
/// `client_header_buffer_size` counts, and so what `server.max_request_header_size` means.
///
/// HTTP/2 carries the same fields HPACK-compressed, and the compression is deliberately *not*
/// counted: a limit written for h1 is then slightly generous on h2, which is a smaller surprise
/// than one number meaning two different things depending on how the client arrived.
fn header_block_size(req: &RequestHeader) -> u64 {
    let target = req
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    // `METHOD SP TARGET SP HTTP/1.1 CRLF` -- 8 for `HTTP/1.1`.
    let mut bytes = req.method.as_str().len() + 1 + target.len() + 1 + 8 + 2;
    for (name, value) in req.headers.iter() {
        bytes += name.as_str().len() + 2 + value.len() + 2;
    }
    (bytes + 2) as u64
}

/// Whether a response `Content-Type` is `text/event-stream`: the one content type whose request
/// length is the stream's lifetime rather than a latency. Parameters (`; charset=utf-8`) and case
/// are what the header allows, so both are tolerated; everything else -- a chunked body with no
/// length included -- is an ordinary response whose `rt` means what the threshold thinks it means.
fn is_event_stream(value: Option<&http::HeaderValue>) -> bool {
    value.and_then(|v| v.to_str().ok()).is_some_and(|v| {
        v.split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case("text/event-stream")
    })
}

/// `Some` when the header is present and non-empty, so the log does not carry empty fields.
fn opt_str(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// Whether a final proxy error is the client's doing. `ErrorSource::Downstream` is what the
/// vendored pingora stamps on a stream the client reset, a response write into a dead connection,
/// and a request header that never arrived -- the `H2Error … Client closed H2` a browser leaves
/// behind when it walks away from `/logs/stream` is one of them. The stamp happens where those
/// errors are made (`vendor/pingora-core/src/protocols/http/v1/server.rs`, `v2/server.rs`,
/// `v1/client.rs` for the other direction), so nothing here has to read context wording.
fn is_client_side(error: &Error) -> bool {
    *error.esource() == ErrorSource::Downstream
}

/// The status the access line records when the client is the side that failed; `None` falls
/// through to the ordinary status table.
///
/// A `ReadTimedout` still has a client that can hear an answer, so 408 is both recorded and sent.
/// Otherwise the status orbweb had already decided wins: a static miss's `404` lives in
/// [`Ctx::status`], and a client that hung up before reading it must not turn that into a `500` --
/// or into the `0` the generic table gives a `WriteError`, which loses the fact that the page was
/// a `404`. `None` is for the client errors raised before anything was decided: a malformed
/// request line on a live connection still deserves the `400` the table answers with.
fn downstream_error_code(error: &Error, decided: u16) -> Option<u16> {
    if *error.esource() != ErrorSource::Downstream {
        return None;
    }
    if matches!(error.etype(), pingora::prelude::ReadTimedout) {
        return Some(408);
    }
    (100..600).contains(&decided).then_some(decided)
}

/// The encoder for a compressing location, `None` when nothing here will be compressed.
///
/// The compressor is a phase machine -- request header, then response header, then body -- so it
/// is built once per request and carried in [`Ctx`] rather than reconstructed per chunk. Level 0
/// first and then one level per coding the location switched on: `ResponseCompressionCtx::new`
/// hands its level to every coding it knows, so starting from 0 keeps a coding that was not asked
/// for off the table.
///
/// The coding itself is orbweb's pick, not the client's: pingora compresses with the *first* coding
/// it parses out of `Accept-Encoding`, and a browser writes `gzip` first whatever it would rather
/// have. [`Codings::offer`] puts the preferred one first, and the ctx is fed that instead of the
/// client's order -- the header the backend sees is untouched, so a backend that negotiates codings
/// of its own still answers what it was asked for.
///
/// Whether a `HEAD` gets one is the caller's call, not this function's: on the upstream path it
/// does not (the backend's own `HEAD` headers already describe the bytes a `GET` would send, and
/// there is no body to feed the encoder), on the static path it does (the description is ours to
/// write, and a `HEAD` that describes a different representation than its `GET` is the same bug as
/// the `304` [`staticfile::describe_variant`] exists to avoid).
fn compressor(codings: Codings, req: &RequestHeader) -> Option<Encoder> {
    let coding = codings.produced(&req.headers)?;
    let mut encoder = ResponseCompressionCtx::new(0, false, false);
    if let Some(level) = codings.gzip {
        encoder.adjust_algorithm_level(Algorithm::Gzip, level);
    }
    if let Some(level) = codings.br {
        encoder.adjust_algorithm_level(Algorithm::Brotli, level);
    }
    if let Some(level) = codings.zstd {
        encoder.adjust_algorithm_level(Algorithm::Zstd, level);
    }
    match codings.offer(&req.headers) {
        Some(offer) => {
            // The ctx reads `Accept-Encoding` off the request header and nothing else, so the
            // reordered list rides on a header of our own rather than on the client's.
            let mut offered = RequestHeader::build(http::method::Method::GET, b"/", None).ok()?;
            offered.insert_header(header::ACCEPT_ENCODING, offer).ok()?;
            encoder.request_filter(&offered);
        }
        None => encoder.request_filter(req),
    }
    Some(Encoder {
        coding: Some(coding),
        active: false,
        ctx: encoder,
    })
}

/// The encoder for one response, and the coding it will produce for this client.
///
/// The coding rides along because the last byte of a brotli body is not pingora's to write: see
/// [`Encoder::encode`]. `None` means the encoder exists but has nothing to produce for (the client
/// named no coding this location offers), so its bytes go through unchanged.
struct Encoder {
    ctx: ResponseCompressionCtx,
    coding: Option<&'static str>,
    active: bool,
}

/// The end of a brotli stream: an empty final block. `ISLAST` and `ISLASTEMPTY`, two bits written
/// least-significant-bit first, which lands in one byte.
const BROTLI_END: &[u8] = &[0x03];

impl Encoder {
    fn is_header_phase(&self) -> bool {
        self.ctx.is_header_phase()
    }

    fn filter_header(&mut self, response: &mut ResponseHeader, end: bool) {
        let already_encoded = response.headers.contains_key(header::CONTENT_ENCODING);
        self.ctx.response_header_filter(response, end);
        self.active = !already_encoded && response.headers.contains_key(header::CONTENT_ENCODING);
    }

    fn filter_body(&mut self, body: &mut Option<Bytes>, end: bool) {
        if self.active {
            *body = self.encode(body.as_ref(), end);
        }
    }

    /// One chunk through pingora's encoder, plus the byte pingora forgets.
    ///
    /// Brotli's stream is not finished when pingora says it is: its compressor ends it with
    /// `CompressorWriter::flush()`, which is `BrotliEncoderOperation::Flush` -- every buffered byte
    /// comes out, aligned to a byte boundary, but the final block is never marked last, because only
    /// `finish()` writes that and pingora never calls it. libbrotli stops reading at EOF and hands
    /// over what it decoded, so `curl --compressed` sees a good body; a decoder that insists the
    /// stream be closed (browsers, node, the reference tool) calls the same bytes corrupt. The gzip
    /// and zstd encoders do write their footer, which is why only this coding needs the help.
    fn encode(&mut self, chunk: Option<&Bytes>, end: bool) -> Option<Bytes> {
        let out = self.ctx.response_body_filter(chunk, end);
        if !end || self.coding != Some("br") {
            return out;
        }
        let mut tail =
            BytesMut::with_capacity(out.as_ref().map_or(0, Bytes::len) + BROTLI_END.len());
        if let Some(bytes) = out {
            tail.extend_from_slice(&bytes);
        }
        tail.extend_from_slice(BROTLI_END);
        Some(tail.freeze())
    }
}

fn version_of(version: http::version::Version) -> &'static str {
    use http::version::Version;
    match version {
        Version::HTTP_09 => "HTTP/0.9",
        Version::HTTP_10 => "HTTP/1.0",
        Version::HTTP_11 => "HTTP/1.1",
        Version::HTTP_2 => "HTTP/2.0",
        Version::HTTP_3 => "HTTP/3.0",
        _ => "unknown",
    }
}

/// Host of the request: `Host` header, else the `:authority`/URI host.
fn host_of(session: &Session) -> String {
    host_header(session).unwrap_or_default()
}

/// The longest requested name worth a log line: a DNS FQDN is 253 characters, so anything longer
/// is a probe or an attack, and the access line stays one bounded line per request.
const MAX_LOG_HOST_BYTES: usize = 253;

/// The authority the client asked for, for the access line: as sent (no case folding, no port
/// stripping -- this is what the client typed), cut at [`MAX_LOG_HOST_BYTES`] on a character
/// boundary; `-` when the request carried neither a `Host` nor an absolute URI.
fn host_for_log(session: &Session) -> String {
    let mut host = host_of(session);
    let mut end = host.len().min(MAX_LOG_HOST_BYTES);
    while end > 0 && !host.is_char_boundary(end) {
        end -= 1;
    }
    host.truncate(end);
    let trimmed = host.trim();
    if trimmed.is_empty() {
        "-".to_string()
    } else {
        host
    }
}

fn host_header(session: &Session) -> Option<String> {
    let req = session.req_header();
    // `&HeaderName`, not the text spelling: reading by text parses the name into a `HeaderName`
    // again on every lookup, and this is the first thing every request does.
    if let Some(host) = req.headers.get(&header::HOST).and_then(|v| v.to_str().ok()) {
        return Some(host.to_string());
    }
    req.uri.host().map(|h| h.to_string())
}

/// `X-Forwarded-For` with this client appended, keeping whatever chain the request arrived with.
///
/// The branches follow the traffic, not the spec: a request almost always has no `X-Forwarded-For`
/// or exactly one, and the general case — several lines, which `insert_header` would silently
/// collapse to the first — is the rare one that justifies collecting and joining.
pub(crate) fn append_xff(request: &mut RequestHeader, ip: IpAddr) {
    // Reading goes through the parsed name; writing goes through the text spelling, because the
    // case-preserving map only keeps the titled form for names pingora itself knows, and
    // `X-Forwarded-For` is not one of them -- see the note in `forward_request`.
    let mut existing = request
        .headers
        .get_all(&crate::access::X_FORWARDED_FOR)
        .iter();
    match (existing.next(), existing.next()) {
        (None, _) => {
            request
                .append_header("X-Forwarded-For", ip.to_string())
                .ok();
        }
        (Some(one), None) => match one.to_str() {
            Ok(one) => {
                request
                    .insert_header("X-Forwarded-For", format!("{one}, {ip}"))
                    .ok();
            }
            // A value that is not text cannot be extended as text. Appending keeps the original
            // line on the wire and adds ours, which is what the several-lines case does anyway.
            Err(_) => {
                request
                    .append_header("X-Forwarded-For", ip.to_string())
                    .ok();
            }
        },
        (_, Some(_)) => {
            let chain = request
                .headers
                .get_all(&crate::access::X_FORWARDED_FOR)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .collect::<Vec<_>>()
                .join(", ");
            request
                .insert_header("X-Forwarded-For", format!("{chain}, {ip}"))
                .ok();
        }
    }
}

/// The client's address as one comparable address. A dual-stack listener — what `[::]:80`
/// gives you on Linux by default — hands IPv4 clients to the v6 socket as `::ffff:a.b.c.d`,
/// and nginx unwraps exactly that in `ngx_cidr_match` before comparing anything. Left alone,
/// an IPv4 client would slip past every IPv4 `access:` rule, get its own rate-limit bucket,
/// hash to a different backend, and reach the upstream under a spelling its own IP checks do
/// not recognise.
fn client_ip(session: &Session) -> Option<IpAddr> {
    let Some(SocketAddr::Inet(addr)) = session.client_addr() else {
        return None;
    };
    Some(crate::access::normalize(addr.ip()))
}

/// The client field of the access log: the address the rules were applied to, not necessarily
/// the one the socket came from.
fn client_addr(session: &Session, real: Option<IpAddr>) -> String {
    let Some(addr) = session.client_addr() else {
        return "-".into();
    };
    // The same unwrapping as `client_ip`, so the log names the address the rules matched on.
    match (addr, real) {
        // A forwarded address gets no port: the socket's port belongs to the proxy that reported
        // it, so pairing the two would log an endpoint that never existed -- one that changes with
        // every connection the proxy opens while the address stays put.
        (SocketAddr::Inet(addr), Some(ip)) if crate::access::normalize(addr.ip()) != ip => {
            ip.to_string()
        }
        // `SocketAddr::new` rather than `set_ip`: the family changes, and `set_ip` panics on
        // exactly that. No site matched, so nothing resolved anything, and a client arriving at a
        // dual-stack listener still must not be logged under a spelling nothing else uses.
        (SocketAddr::Inet(addr), _) => {
            std::net::SocketAddr::new(crate::access::normalize(addr.ip()), addr.port()).to_string()
        }
        (addr, _) => addr.to_string(),
    }
}

/// Whether this request may use the response cache at all: a safe method, no credentials, and no
/// instruction from the client not to reuse. `request_cache_filter` acts on this and
/// `response_filter` reports on it, so the `X-Cache` header cannot disagree with what was done.
fn cache_eligible(req: &RequestHeader) -> bool {
    if !filters::request_cacheable(req) || req.headers.contains_key(header::AUTHORIZATION) {
        return false;
    }
    // pingora's own request filter only looks at the method, so without this a browser refresh —
    // which sends `Cache-Control: no-cache` — would still be handed the stored body. RFC 9111
    // §5.2.1.4 says such a request has to be revalidated with the origin; bypassing the cache is
    // the honest reading of that, and it keeps `X-Cache: BYPASS` true rather than a lie.
    if let Some(control) = CacheControl::from_headers_named("cache-control", &req.headers)
        && (control.no_store() || control.no_cache() || matches!(control.max_age(), Ok(Some(0))))
    {
        return false;
    }
    true
}

/// How long the socket under this request has been open, or `None` when the transport recorded no
/// such moment. The first layer of the digest is the L4 stream, whose timestamp is taken at
/// `accept()` and carried into every request that reuses the connection -- so the answer does not
/// restart at request two. It is a `SystemTime`, so an NTP step moves it, and its default value is
/// the epoch, which would read as a connection 56 years old: a year is the guard that separates the
/// two without capping a limit anyone would configure.
fn connection_age(session: &Session) -> Option<Duration> {
    session
        .as_downstream()
        .digest()?
        .timing_digest
        .iter()
        .find_map(|layer| layer.as_ref())?
        .established_ts
        .elapsed()
        .ok()
        .filter(|age| *age < Duration::from_secs(365 * 86_400))
}

fn is_tls(session: &Session) -> bool {
    session
        .as_downstream()
        .digest()
        .and_then(|d| d.ssl_digest.as_ref())
        .is_some()
}

/// The two names orbweb owns when a listener asks for client certificates.
///
/// Owned means inbound copies are dropped before ours go out: a backend that reads
/// `X-SSL-Client-DN` as an identity must not be able to be handed one the client typed.
const CLIENT_DN_HEADER: &str = "X-SSL-Client-DN";
const CLIENT_VERIFY_HEADER: &str = "X-SSL-Client-Verify";

/// What the connection under this request says about a client certificate.
///
/// `None` means the listener never asked ([`crate::config::ClientAuth::Off`]); the report is filed
/// on the connection at the end of the handshake by
/// [`crate::tls::SniSelector::handshake_complete_callback`], so every stream of a multiplexed h2
/// connection reads the same one.
fn client_tls(session: &Session) -> Option<&ClientTls> {
    session
        .as_downstream()
        .digest()?
        .ssl_digest
        .as_ref()?
        .extension
        .get::<ClientTls>()
}

/// Serve a `return` rule without touching an upstream.
async fn respond_local(
    session: &mut Session,
    rule: &ReturnRule,
    location: &Location,
    rid: u64,
) -> Result<()> {
    let body = rule.body().unwrap_or("").as_bytes();
    let mut header = ResponseHeader::build(rule.status(), Some(4))?;
    header
        .append_header(
            "Content-Type",
            rule.content_type().unwrap_or("text/plain; charset=utf-8"),
        )
        .ok();
    header
        .append_header("Content-Length", body.len().to_string())
        .ok();
    stamp_rid(&mut header, rid);
    // No `Connection` here, same as `respond_text`: the h1 serializer writes that header from
    // `will_keepalive()` as it serialises, so the `close` that used to be appended here never
    // reached a client -- a `return` response went out saying `Connection: keep-alive` and the
    // connection stayed open. The lever for ending one is `session.set_keepalive(None)`, and a
    // `return` rule does not ask for that.
    apply_location_headers(&mut header, location, session.req_header());
    let end = body.is_empty();
    session.write_response_header(Box::new(header), end).await?;
    if !end {
        session
            .write_response_body(Some(Bytes::copy_from_slice(body)), true)
            .await?;
    }
    Ok(())
}

/// The auth service said "not this one": its answer becomes the site's answer.
///
/// Status, headers and body all come from it, because a `401` with a `WWW-Authenticate`, or a `302`
/// to a login page, or a body that explains the refusal is the whole point of asking an external
/// service in the first place. What stays ours: the framing (`Content-Length` describes the bytes
/// actually written, not the ones the auth service counted), the request id, the `Server` stamp, and
/// the location's own `response_headers` — the names it will not forward are listed in
/// [`crate::auth`].
async fn respond_passthrough(
    session: &mut Session,
    status: u16,
    headers: &[(header::HeaderName, HeaderValue)],
    body: &[u8],
    location: Option<&Location>,
    rid: u64,
) -> Result<()> {
    let mut header = ResponseHeader::build(status, Some(headers.len() + 3))?;
    for (name, value) in headers {
        header.append_header(name.clone(), value.clone()).ok();
    }
    header
        .append_header(header::CONTENT_LENGTH, body.len().to_string())
        .ok();
    stamp_rid(&mut header, rid);
    stamp_server_header(&mut header);
    if let Some(location) = location {
        apply_location_headers(&mut header, location, session.req_header());
    }
    let end = body.is_empty();
    session.write_response_header(Box::new(header), end).await?;
    if !end {
        session
            .write_response_body(Some(Bytes::copy_from_slice(body)), true)
            .await?;
    }
    Ok(())
}

/// Local response with extra headers: the 401 challenge, the 429 `Retry-After`, the
/// redirect `Location`. `location` is the matched location, whose `response_headers` apply to
/// the response the way they would to an upstream one; `None` for a refusal made before any
/// location was chosen.
async fn respond_with(
    session: &mut Session,
    status: u16,
    // The name is a `&'static str`, not a `String`: `append_header` takes anything that is
    // `AsHeaderName`, so a text name only costs the parse — and every caller here writes a literal.
    headers: &[(&'static str, String)],
    body: &str,
    location: Option<&Location>,
    ctx: &Ctx,
) -> Result<()> {
    respond_typed(
        session,
        status,
        headers,
        body,
        location,
        "text/plain; charset=utf-8",
        ctx,
    )
    .await
}

/// The same with the content type said out loud. The AI gate answers in OpenAI's `error` JSON:
/// an SDK that expected JSON and got `text/plain` reports "expected JSON body", burying the reason
/// (a bad key) under the parse failure.
async fn respond_json(
    session: &mut Session,
    status: u16,
    headers: &[(&'static str, String)],
    body: &str,
    location: Option<&Location>,
    ctx: &Ctx,
) -> Result<()> {
    respond_typed(
        session,
        status,
        headers,
        body,
        location,
        "application/json",
        ctx,
    )
    .await
}

async fn respond_typed(
    session: &mut Session,
    status: u16,
    headers: &[(&'static str, String)],
    body: &str,
    location: Option<&Location>,
    content_type: &str,
    ctx: &Ctx,
) -> Result<()> {
    // 错误页换走的只有正文与 `Content-Type`。`headers` 里是网关必须发的那些(`Retry-After`、
    // `WWW-Authenticate`、限速的 `X-*`),它们照原样发:一份缺了 `WWW-Authenticate` 的 401 不再
    // 是 401,而正文换成什么都无损。
    let page = error_page_for(ctx, status);
    let (body, content_type) = match page {
        Some(page) => (
            Cow::Borrowed(&page.body[..]),
            Cow::Borrowed(page.content_type.as_ref()),
        ),
        None => (Cow::Borrowed(body.as_bytes()), Cow::Borrowed(content_type)),
    };
    // Content-Type, Content-Length, the request id, and whatever the caller brought.
    let mut header = ResponseHeader::build(status, Some(3 + headers.len()))?;
    for (name, value) in headers {
        let value = encode_header_value(value);
        if let Err(e) = header.append_header(*name, value) {
            // The response still goes out; a header the client never sees is the kind of
            // thing an operator needs a line about.
            log::warn!("response header `{name}` rejected: {e}");
        }
    }
    header
        .append_header(header::CONTENT_TYPE, content_type.as_ref())
        .ok();
    header
        .append_header(header::CONTENT_LENGTH, body.len().to_string())
        .ok();
    stamp_rid(&mut header, ctx.rid);
    // A refusal made before any location was chosen has no `clear`/`response_headers` to run, but
    // it is still this proxy answering.
    stamp_server_header(&mut header);
    if let Some(location) = location {
        apply_location_headers(&mut header, location, session.req_header());
    }
    let end = body.is_empty();
    session.write_response_header(Box::new(header), end).await?;
    if !end {
        session
            .write_response_body(Some(Bytes::copy_from_slice(&body)), true)
            .await?;
    }
    Ok(())
}

/// What every response says it came from.
///
/// Two defaults would otherwise leak through: a proxied response carries the backend's `Server`
/// (`gunicorn/21.2`, whatever the origin chose), and pingora's own error pages -- the 404 for a
/// path with no file, the 413 over `max_body_size`, the 502 of a dead backend -- say
/// `Server: Pingora`, a name no configuration in this repository mentions.
///
/// Stamped before a location's `clear_response_headers` / `response_headers` run, on both the
/// upstream path and the self-generated one, so both keep the last word: `clear: [server]` takes
/// it off the response entirely, `response_headers: {server: ...}` replaces it.
fn stamp_server_header(header: &mut ResponseHeader) {
    header
        .insert_header(header::SERVER, HeaderValue::from_static("orbweb"))
        .ok();
}

/// The header an answer orbweb wrote itself carries this request's id in.
const RID_HEADER: &str = "X-Orbweb-Request-Id";

/// Every response orbweb authors says which request it was.
///
/// A name of our own rather than the widely used `X-Request-Id` on purpose: a backend that generates
/// its own id must never be overwritten by ours, and when both are in play an operator wants the two
/// ids in one log, not one hiding the other. So this header only ever appears on a response we wrote
/// -- a refusal, a redirect, a `return`, a challenge -- and never on a proxied response or on the
/// bytes a static file is served from. The access line carries `rid=` either way, which is what
/// makes "the edge answered this one" readable straight off the log.
fn stamp_rid(header: &mut ResponseHeader, rid: u64) {
    header.insert_header(RID_HEADER, format!("{rid:016x}")).ok();
}

/// The answer to "no site on this entrance serves the name you asked for".
///
/// The name goes back out because it is the sender's own string: `no site serves host=www.example`
/// is the difference between a typo in a `server_names` and a backend that is down, and the person
/// on the other end of the connection is the one who typed it -- nothing of ours is being disclosed.
/// The generic error page threw that clue away, which is what makes a fallback 404 impossible to
/// tell apart from any other fallback 404.
async fn respond_no_site(session: &mut Session, host: &str, ctx: &Ctx) -> Result<()> {
    respond_with(
        session,
        404,
        &[],
        &format!("no site serves host={}\n", printable_host(host)),
        None,
        ctx,
    )
    .await
}

/// The requested name as it may be shown back to whoever sent it: trimmed, cut at
/// [`MAX_LOG_HOST_BYTES`] on a character boundary, control characters replaced with `?` so one
/// request cannot write a second line wherever this lands, and `-` when there was no name at all.
fn printable_host(host: &str) -> String {
    let mut end = host.len().min(MAX_LOG_HOST_BYTES);
    while end > 0 && !host.is_char_boundary(end) {
        end -= 1;
    }
    let cut = &host[..end];
    let trimmed = cut.trim();
    if trimmed.is_empty() {
        return "-".to_string();
    }
    trimmed
        .chars()
        .map(|c| if c.is_ascii_control() { '?' } else { c })
        .collect()
}

/// pingora's error page for this status, with this proxy's identity on it.
///
/// [`Session::respond_error`] writes `gen_error_response` verbatim, and that header is built with
/// pingora's name in it. Everything else about it is kept, including the connection close that
/// `write_error_response` asks for and the skip when a response already went out.
/// 熔断拒答的那一份:同一份错误答话,外加 `Retry-After`。
///
/// 503 不带 `Retry-After` 等于叫客户端立刻再来一遍,而开闸要挡的正是这个。秒数向上取整且至少 1:
/// 写 `Retry-After: 0` 与不写没有区别,而那一发多半就是抢不到探测位的。
async fn respond_error_retry_after(
    session: &mut Session,
    status: u16,
    ctx: &Ctx,
    after: Duration,
) -> Result<()> {
    let mut header = gen_error_response(status);
    stamp_rid(&mut header, ctx.rid);
    stamp_server_header(&mut header);
    let secs = after.as_secs().max(1).to_string();
    if let Ok(value) = HeaderValue::from_str(&secs) {
        header.insert_header(header::RETRY_AFTER, value).ok();
    }
    // `Retry-After` 是网关必须发的,错误页换不掉它:一份没有 `Retry-After` 的 429 让客户端无从
    // 判断该等多久,而正文换成什么都可以。
    write_page_body(session, header, error_page_for(ctx, status)).await
}

async fn respond_error(session: &mut Session, status: u16, ctx: &Ctx) -> Result<()> {
    let mut header = gen_error_response(status);
    stamp_rid(&mut header, ctx.rid);
    stamp_server_header(&mut header);
    write_page_body(session, header, error_page_for(ctx, status)).await
}

/// 这一发适用的错误页:location 写了就用它那份(整块替换,与 nginx 的 location 覆盖 server 同侧),
/// 否则用站点那份,两处都没写就没有。取的是 `ctx` 里这一次请求实际走到的那条 location —— 闸在
/// 选定 location 之前拒掉的请求只有站点级那份可用,这是对的:那时还不知道会是哪一条。
fn error_page_for(ctx: &Ctx, status: u16) -> Option<&crate::router::ErrorPage> {
    let site = ctx.site.as_ref()?;
    let own = ctx
        .location
        .and_then(|i| site.locations.get(i))
        .map(|loc| loc.error_pages.as_slice())
        .unwrap_or(&[]);
    let rules = if own.is_empty() {
        site.error_pages.as_slice()
    } else {
        own
    };
    rules.iter().find(|page| page.covers(status))
}

/// 错误答话的落笔处:有错误页就把正文与 `Content-Type` 换成那份,没有就发一份空正文。
/// `Content-Length` 是 `gen_error_response` 按 0 写好的,所以换正文必须连它一起换。
async fn write_page_body(
    session: &mut Session,
    mut header: ResponseHeader,
    page: Option<&crate::router::ErrorPage>,
) -> Result<()> {
    let body = match page {
        Some(page) => {
            header
                .insert_header(header::CONTENT_TYPE, page.content_type.as_ref())
                .ok();
            header
                .insert_header(header::CONTENT_LENGTH, page.body.len().to_string())
                .ok();
            page.body.clone()
        }
        None => Bytes::new(),
    };
    session
        .as_downstream_mut()
        .write_error_response(header, body)
        .await
}

/// 同一份错误答话,但盖上这个 location 的 CORS 头。闸的拒答走这一条。
///
/// 只盖 CORS,不跑 `apply_location_headers` 的其余部分:那套状态码筛选本来就会把 `response_headers`
/// 滤掉,而站点的装饰头也不该出现在闸的拒答上。跨源头不一样 —— 少了它,浏览器只报「CORS 错」而把
/// 401 / 403 / 502 藏在后面,前端永远读不到真实答案。
async fn respond_error_cors(
    session: &mut Session,
    status: u16,
    location: Option<&Location>,
    ctx: &Ctx,
) -> Result<()> {
    let mut header = gen_error_response(status);
    stamp_rid(&mut header, ctx.rid);
    stamp_server_header(&mut header);
    if let Some(location) = location {
        stamp_cors(session.req_header(), location, &mut header);
    }
    write_page_body(session, header, error_page_for(ctx, status)).await
}

/// A location's `response_headers` and `clear_response_headers`, applied to a response orbweb
/// generated itself. `response_filter` only ever sees an upstream response, so without this the
/// same setting would silently do nothing on a `root`/`alias` or `return` location. The status
/// filter is nginx's: `add_header` applies to these codes and to nothing else.
fn apply_location_headers(header: &mut ResponseHeader, location: &Location, req: &RequestHeader) {
    // Above the status filter, not inside it: nginx's `add_header` is for the successful codes,
    // but the identity header belongs on the 403 and the 429 too.
    stamp_server_header(header);
    // 同样在状态码筛选之前,理由和 `Server` 不一样:一个 401 少了 CORS 头,浏览器只会报「CORS 错」
    // 而把真实状态码藏在后面,前端永远看不见「要登录」这个答案。
    stamp_cors(req, location, header);
    if !matches!(
        header.status.as_u16(),
        200 | 201 | 204 | 206 | 301 | 302 | 303 | 304 | 307 | 308
    ) {
        return;
    }
    for name in &location.clear_response_headers {
        header.remove_header(name);
    }
    for edit in &location.response_headers {
        header.insert_header(edit.wire.clone(), &edit.value).ok();
    }
}

/// 实际请求(不是预检)要盖的跨源头。预检的答话在 [`run_gates`] 里直接写,不走这里。
///
/// 没有 `Origin` 就不是跨源请求,一个头都不盖:同源响应上挂 `Access-Control-Allow-Origin` 只会让
/// 缓存里多出一份没用的副本。Origin 不在配置表里也不盖 —— 让浏览器去拒,拒的理由写在它的控制台里,
/// 比 orbweb 猜一个错误码准。
fn stamp_cors(req: &RequestHeader, location: &Location, header: &mut ResponseHeader) {
    let Some(cors) = location.cors.as_deref() else {
        return;
    };
    let Some(origin) = req
        .headers
        .get(http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return;
    };
    let Some(fields) = cors.actual(origin) else {
        return;
    };
    for (name, value) in fields {
        header.insert_header(name, value).ok();
    }
    // 回具体源时这份答话随 Origin 变,下游缓存必须按 Origin 分份(`Vary` 是给它们的,缓存键里那一
    // 份见 `cache_key_callback`)。用 append:后端可能已经发了 `Vary: Accept-Encoding`,两条字段行
    // 本就允许并存。
    if cors.echoes_origin() {
        header.append_header("vary", "Origin").ok();
    }
}

/// Percent-encode what a header value cannot carry. A `Location` built from a request target may
/// hold a raw non-ASCII byte (`GET /café`), which `HeaderValue` refuses outright; encoded, it is
/// the URL the client can actually follow.
fn encode_header_value(value: &str) -> String {
    if value
        .bytes()
        .all(|b| (0x20..=0x7e).contains(&b) || b == b'\t')
    {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if (0x20..0x7f).contains(&byte) || byte == b'\t' {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The path location matching runs on: percent-decoded, the way nginx parses a URI before its
/// find-config phase. `staticfile::decide` decodes the same way, so a guard location and the
/// file behind it cannot disagree about which path was asked for: `/%61dmin/secret` matches the
/// `/admin/` rule, not the catch-all. A target that does not decode to UTF-8 keeps the spelling
/// the client sent; the file lookup refuses those, and a proxy location has nothing to be fooled
/// by.
fn routing_path(session: &Session) -> Cow<'_, str> {
    routing_path_of(session.req_header().uri.path())
}

/// [`routing_path`] without the session, so the borrowing rule is testable.
///
/// The same decoding the static lookup runs, so a location guard cannot be slipped past with
/// `/%61dmin/`. A path that does not decode to text keeps the escaped spelling the client sent:
/// that is what it was on the wire, and what the upstream would have to be given anyway.
///
/// Borrowed whenever the path carries no `%`: `decode_path` returns the input bytes untouched in
/// exactly that case, and `uri.path()` is already UTF-8, so the two answers are the same bytes --
/// and this runs once per request plus once per `rewrite` hop, where an owned `String` was one
/// allocation each time.
fn routing_path_of(raw: &str) -> Cow<'_, str> {
    if !raw.contains('%') {
        return Cow::Borrowed(raw);
    }
    String::from_utf8(staticfile::decode_path(raw)).map_or(Cow::Borrowed(raw), Cow::Owned)
}

fn content_length(session: &Session) -> Option<u64> {
    session
        .req_header()
        .headers
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// `ai_proxy` 的路径映射:只有 `base_url` 写了路径前缀时才改写 —— 把本地命中的 `location_path`
/// 前缀换成那个前缀,剩下的一段接在它后面。
///
/// **`base_url` 不带前缀就一个字节都不改。** 挂在 `/v1/` 上、上游就是 OpenAI 的 `/v1` 是最常见的
/// 形状(OpenAI SDK 的 basePath 就是 `/v1`),把命中的本地前缀剥掉等于把上游要的那段前缀弄丢,
/// 上游只会回 404。要换前缀就得在 `base_url` 里把目标前缀写出来 —— 改写永远是显式的。
///
/// 改写时接缝处恰好一个 `/`,两头都不许多出一个:客户端打 `/openai/chat/completions` 打到的是
/// `base_url` 的 `/v1` 时,要的是 `/v1/chat/completions`,不是 `/v1/v1/…`,也不是 `/v1chat/…`。
/// query 不在这里出现 —— `replace_path` 原样带着它。
fn ai_mapped_path(location_path: &str, prefix: &str, request_path: &str) -> String {
    if prefix.is_empty() {
        return request_path.to_string();
    }
    let rest = request_path
        .strip_prefix(location_path)
        .unwrap_or(request_path);
    let mut mapped = String::with_capacity(prefix.len() + rest.len() + 1);
    mapped.push_str(prefix);
    if !rest.is_empty() && !rest.starts_with('/') {
        mapped.push('/');
    }
    mapped.push_str(rest);
    if mapped.is_empty() {
        mapped.push('/');
    }
    mapped
}

/// Replace the request path with a `rewrite` target. The client's query string comes along
/// unless the target carries a `?` of its own; a target ending in `?` drops it, which is nginx's
/// spelling for "rewrite the path, throw the arguments away". A target that still names a host
/// is a redirect, rejected by `check`, so only a path reaches here.
fn set_path(session: &mut Session, target: &str) -> bool {
    match rewrite_uri(&session.req_header().uri, target) {
        Some(uri) => {
            session.req_header_mut().set_uri(uri);
            true
        }
        None => false,
    }
}

fn rewrite_uri(current: &http::Uri, target: &str) -> Option<http::Uri> {
    let (path, query) = match target.split_once('?') {
        Some((path, "")) => (path, None),
        Some((path, query)) => (path, Some(query)),
        None => (target, current.query()),
    };
    if !path.starts_with('/') || path.contains('#') {
        return None;
    }
    let normalized = staticfile::normalize_path(path);
    let path = normalized.as_deref().unwrap_or(path);
    let target = match query {
        Some(query) => format!("{path}?{query}"),
        None => path.to_owned(),
    };
    rebuilt_uri(current, &target).ok()
}

/// Replace the request path with a normalised spelling of itself, query string untouched.
/// [`set_path`] is for a `rewrite` target and reads `?` and `://` out of the string it is handed;
/// this has a path that has already been decoded, resolved and re-escaped, and `/a://b` must not be
/// mistaken for a target that names a host.
///
/// A request line in absolute form (`GET http://host/a//b`) comes back out in origin-form, which is
/// what a reverse proxy forwards to a backend anyway -- nginx builds the upstream request from the
/// normalised URI and never from the original line either.
fn replace_path(session: &mut Session, path: &str) -> bool {
    let current = session.req_header().uri.clone();
    let target = match current.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    };
    match rebuilt_uri(&current, &target) {
        Ok(uri) => {
            session.req_header_mut().set_uri(uri);
            true
        }
        Err(e) => {
            // 路径是客户端给的:一个精心构造的 URI 就能每请求造一条,所以 `debug`;请求本身照常
            // 处理(这一支只是放弃这次改写),真出问题时用 `RUST_LOG=info,orbweb::proxy=debug` 看得见。
            log::debug!("normalised path `{path}` is not a usable URI path: {e}");
            false
        }
    }
}

/// The request URI after a normalisation: the new `path?query`, and otherwise the parts that were
/// never ours to change.
///
/// Scheme and authority have to be carried over rather than dropped. HTTP/2 sends no `Host` header
/// -- [`host_header`] reads the authority out of the URI for those requests -- so a URI rebuilt from
/// the path alone takes away the site lookup's only input, and the request lands on the listener's
/// default site: the wrong guards, the wrong content, and the wrong `site=` in the access log.
/// HTTP/1.1 keeps working either way because it sends `Host`, which is why this needs a test of its
/// own rather than riding along with the `//admin` cases.
fn rebuilt_uri(current: &http::Uri, target: &str) -> Result<http::Uri, http::Error> {
    let mut builder = http::uri::Builder::new();
    if let Some(scheme) = current.scheme() {
        builder = builder.scheme(scheme.clone());
    }
    if let Some(authority) = current.authority() {
        builder = builder.authority(authority.clone());
    }
    builder.path_and_query(target).build()
}

/// The request target as it stands: `path` and `query` are stored apart in `http::Uri` and
/// the access log and `$request_uri` both want them joined the way the client sent them.
fn request_target(session: &Session) -> String {
    let uri = &session.req_header().uri;
    match uri.query() {
        Some(query) => format!("{}?{}", uri.path(), query),
        None => uri.path().to_string(),
    }
}

/// 一条请求 → 一到两条 span:网关这一段(`SERVER`)+ 真的回了源的那一段(`CLIENT`)。
///
/// 属性里没有 query,也没有任何 `Authorization`/`Cookie` 的值:`url.path` 是**剥掉 query** 的那半。
/// 这是 docs/15 那句「敏感信息脱敏」在这一层的落点 —— 凭据最常待的地方就是 query 和这两个头,
/// 而追踪的去处(collector)通常比访问日志的去处好客得多。
///
/// span 名用命中的 location,不用 URL:否则 `/u/1`…`/u/99999` 各占一个名字,collector 的服务地图
/// 会被客户端写满。没命中 location 的统一叫 `-`。
fn emit_spans(
    session: &Session,
    ctx: &Ctx,
    listen_id: &str,
    ids: trace::Ids,
    status: u16,
    error: Option<&Error>,
) {
    let req = session.req_header();
    let method = req.method.as_str();
    let route = ctx
        .location
        .and_then(|i| ctx.site.as_ref().map(|s| s.locations[i].path.as_str()));
    let now = SystemTime::now();
    let start = trace::wallclock(now, ctx.start.elapsed());
    // 与访问行同一口径:报客户端问的那半,不报 rewrite 之后的内部目标。
    let asked = match &ctx.orig_target {
        Some(original) => original.clone(),
        None => request_target(session).into_boxed_str(),
    };
    let path = asked.split_once('?').map(|(p, _)| p).unwrap_or(&asked);
    let failed = status >= 500 || error.is_some();
    let ua = req
        .headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-");
    let mut attrs = vec![
        trace::Attr::s("http.request.method", method),
        trace::Attr::s("url.path", path),
        trace::Attr::s("http.protocol.version", version_of(req.version)),
        trace::Attr::s("url.scheme", if is_tls(session) { "https" } else { "http" }),
        trace::Attr::i("http.response.status_code", status as u64),
        trace::Attr::s("client.address", client_addr(session, ctx.client_ip)),
        trace::Attr::s("user_agent.original", ua),
        // 这一格是把 span 与访问行对上的钥匙:`rid=` 是同一串十六进制。
        trace::Attr::s("orbweb.request.id", format!("{:016x}", ctx.rid)),
        trace::Attr::s("orbweb.listener", listen_id),
        trace::Attr::i(
            "orbweb.bytes_sent",
            session.as_downstream().body_bytes_sent() as u64,
        ),
        trace::Attr::i(
            "orbweb.bytes_received",
            session.as_downstream().body_bytes_read() as u64,
        ),
    ];
    if let Some(r) = route {
        attrs.push(trace::Attr::s("http.route", r));
    }
    if let Some(site) = ctx.site.as_ref() {
        attrs.push(trace::Attr::s("orbweb.site", site.name.as_ref()));
    }
    if let Some(m) = ctx.name_match {
        attrs.push(trace::Attr::s(
            "orbweb.hostmatch",
            match m {
                NameMatch::Named => "name",
                NameMatch::Default => "catchall",
            },
        ));
    }
    // 用户名进属性:它本来就在访问行里,而「谁把这发打成 500 的」正是看图的人会问的。
    if let Some(user) = &ctx.user {
        attrs.push(trace::Attr::s("orbweb.user", user.as_str()));
    }
    if let Some(auth) = &ctx.auth {
        attrs.push(trace::Attr::s("orbweb.auth", auth.as_ref()));
    }
    if let Some(e) = error {
        // 与访问行同一处理:`ErrorType::Custom` 渲染出来前面带一个空格。
        attrs.push(trace::Attr::s("orbweb.error", e.to_string().trim()));
    }
    let mut spans = vec![trace::Span {
        trace: ids.trace,
        span: ids.span,
        parent: ids.parent,
        name: format!("{method} {}", route.unwrap_or("-")),
        kind: 2,
        start,
        end: now,
        attrs,
        error: failed,
    }];
    // 回源那一段单独一条:瀑布图上「网关自己花了多久」和「后端花了多久」分得开,
    // 才谈得上「这发慢在后端」。`attempts == 0` 是没联系过后端(闸拒了、池空了),
    // 那时写一段假的回源 span 比不写更糟。
    if ctx.attempts > 0
        && let Some(group) = ctx.group.as_ref()
    {
        let ust = ctx
            .upstream_start
            .map(|at| trace::wallclock(now, at.elapsed()))
            .unwrap_or(start);
        let uend = ctx
            .upstream_us
            .and_then(|us| ust.checked_add(Duration::from_micros(us as u64)))
            .unwrap_or(now);
        let backend = ctx
            .backend
            .as_ref()
            .map(|b| b.addr.to_string())
            .unwrap_or_else(|| "-".into());
        let mut ua = vec![
            trace::Attr::s("orbweb.upstream", group.name.as_str()),
            trace::Attr::s("orbweb.backend", backend),
            trace::Attr::i("orbweb.attempts", ctx.attempts as u64),
        ];
        if ctx.fallback {
            ua.push(trace::Attr::b("orbweb.backend_fallback", true));
        }
        if let Some(shed) = ctx.breaker_shed {
            ua.push(trace::Attr::i(
                "orbweb.breaker_retry_after_ms",
                shed.as_millis() as u64,
            ));
        }
        spans.push(trace::Span {
            trace: ids.trace,
            // 子 span 的 id 由父 id 派生就够了:它只在这条追踪内部出现,不需要全局唯一,
            // 也就不值得为它摇一次随机数。
            span: trace::child_id(ids.span),
            parent: Some(ids.span),
            name: format!("upstream {}", group.name.as_str()),
            kind: 3,
            start: ust,
            end: uend,
            attrs: ua,
            error: failed,
        });
    }
    trace::emit(spans);
}

/// Add the time the attempt that just ended spent with the backend. Every attempt counts,
/// including the ones that never produced a response header: a log line that says `ut=0`
/// while two backends timed out sends the operator to the wrong layer.
fn account_upstream_time(ctx: &mut Ctx) {
    if let Some(start) = ctx.upstream_start.take() {
        let elapsed = start.elapsed();
        let micros = elapsed.as_micros();
        match &mut ctx.upstream_us {
            Some(total) => *total += micros,
            None => ctx.upstream_us = Some(micros),
        }
        // 每后端那一格:组的平均数回答不了「组里哪一台在慢」。记的是**这一次尝试**的用时,不是
        // 整条请求的 —— 转移过一次的请求会在两台后端上各留一笔。
        if let (Some(group), Some(backend)) = (&ctx.group, &ctx.backend) {
            group.backend_metrics(backend).record(elapsed.as_secs_f64());
        }
    }
}

/// Expand the variables a `rewrite` target may use: `$host`, `$scheme`, `$uri` (`$path`),
/// `$query`, `$request_uri`. An unknown `$name` is copied through so a typo shows up in the
/// response instead of vanishing.
fn expand_vars(template: &str, session: &Session) -> String {
    if !template.contains('$') {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let name_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(after.len());
        let name = &after[..name_len];
        match name {
            // nginx's `$host` is the normalised one: lowercased, port gone, exactly what routing
            // used. `https://$host/` on a listener at `:18080` must not send the client to a
            // port the TLS listener is not on.
            "host" => out.push_str(&normalize_host(&host_of(session))),
            "scheme" => out.push_str(if is_tls(session) { "https" } else { "http" }),
            // `$uri` is the decoded path nginx matches locations on, put back into the escaped
            // form a URI accepts, exactly as nginx re-escapes it when building the target -- and
            // with `%` escaped, so a path that names a percent sign still names it after the trip.
            "uri" | "path" => {
                out.push_str(&staticfile::encode_uri_path(
                    routing_path(session).as_bytes(),
                ));
            }
            "query" => out.push_str(session.req_header().uri.query().unwrap_or_default()),
            "request_uri" => out.push_str(&request_target(session)),
            // Nothing after `$`: a literal dollar sign.
            "" => out.push('$'),
            other => {
                out.push('$');
                out.push_str(other);
            }
        }
        rest = &after[name_len..];
    }
    out.push_str(rest);
    out
}

/// Serve a `root`/`alias` location; returns the status written downstream, for the log.
///
/// `ctx` is borrowed for one thing only -- the request id every refusal written below carries --
/// which is why it comes in by reference while the response goes out through `session`.
async fn serve_static(
    session: &mut Session,
    site: &Arc<Site>,
    index: usize,
    ctx: &Ctx,
) -> Result<u16> {
    let location = &site.locations[index];
    let request_path = session.req_header().uri.path().to_owned();
    let method = session.req_header().method.as_str().to_owned();
    let decision_site = Arc::clone(site);
    let decision = match static_io(move || {
        let location = &decision_site.locations[index];
        let headers = http::HeaderMap::new();
        let info = RequestInfo {
            path: &request_path,
            method: &method,
            headers: &headers,
        };
        location
            .static_site
            .as_ref()
            .expect("static location")
            .decide(&location.path, &info)
    })
    .await
    {
        Some(decision) => decision,
        None => {
            respond_error(session, 503, ctx).await?;
            return Ok(503);
        }
    };
    match decision {
        Decision::Redirect {
            location: mut target,
        } => {
            // `decide` gives the path only; the client's query belongs in the new URL.
            if let Some(query) = session.req_header().uri.query() {
                target.push('?');
                target.push_str(query);
            }
            respond_with(
                session,
                301,
                &[("location", target)],
                "redirecting\n",
                Some(location),
                ctx,
            )
            .await?;
            Ok(301)
        }
        Decision::MethodNotAllowed => {
            respond_error(session, 405, ctx).await?;
            Ok(405)
        }
        Decision::NotFound => {
            respond_error(session, 404, ctx).await?;
            Ok(404)
        }
        Decision::Autoindex { dir } => {
            let path = session.req_header().uri.path().to_string();
            let listing_site = Arc::clone(site);
            let listing_dir = dir.clone();
            let result = static_io(move || {
                let files = listing_site.locations[index]
                    .static_site
                    .as_ref()
                    .expect("static location");
                let directory = files.open_beneath(&listing_dir)?;
                if !directory.metadata()?.is_dir() {
                    return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
                }
                staticfile::render_autoindex(directory, &path)
            })
            .await;
            let Some(result) = result else {
                respond_error(session, 503, ctx).await?;
                return Ok(503);
            };
            let body = match result {
                Ok(body) => body,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    respond_error(session, 404, ctx).await?;
                    return Ok(404);
                }
                // A directory the worker may stat but not read is forbidden, not broken.
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    respond_error(session, 403, ctx).await?;
                    return Ok(403);
                }
                Err(e) => {
                    return Err(Error::new_str("autoindex render failed")
                        .more_context(format!("{}: {e}", dir.display())));
                }
            };
            let mut header = ResponseHeader::build(200, Some(2))?;
            header
                .append_header("Content-Type", "text/html; charset=utf-8")
                .ok();
            header
                .append_header("Content-Length", body.len().to_string())
                .ok();
            // A listing is generated here, so there is no sidecar to serve instead of it: this one
            // is compressed on the way out or not at all.
            let varies = !location.codings.none()
                && staticfile::compressible("text/html; charset=utf-8", body.len() as u64);
            if varies {
                header.append_header(header::VARY, "accept-encoding").ok();
            }
            let mut compress = if varies && coding_for(location, session.req_header()).is_some() {
                compressor(location.codings, session.req_header())
            } else {
                None
            };
            let end = body.is_empty() || session.req_header().method == http::method::Method::HEAD;
            if let Some(encoder) = compress.as_mut() {
                // `end` here would mean "no body follows", and the encoder takes that to mean there
                // is nothing to describe: it moves past its header phase and stamps nothing. A
                // `HEAD` has no body to feed it but still has to describe what a `GET` would send.
                encoder
                    .ctx
                    .response_header_filter(&mut header, body.is_empty());
                if !header.headers.contains_key(header::CONTENT_ENCODING) {
                    compress = None;
                }
            }
            if compress.is_none() && !cache::identity_allowed(&session.req_header().headers) {
                respond_error(session, 406, ctx).await?;
                return Ok(406);
            }
            apply_location_headers(&mut header, location, session.req_header());
            session.write_response_header(Box::new(header), end).await?;
            if !end {
                write_body(session, Some(Bytes::from(body)), true, &mut compress).await?;
            }
            Ok(200)
        }
        Decision::Serve { path } => serve_file(session, &path, site, index, ctx).await,
    }
}

/// Several ranges from one file, out as `multipart/byteranges`: each part carries its own
/// `Content-Type` and `Content-Range`, and they go out in the order the client listed them.
async fn serve_multipart(
    session: &mut Session,
    mut header: ResponseHeader,
    path: &Path,
    meta: &FileMeta,
    ranges: Vec<Range>,
    location: &Location,
    opened: Opened,
) -> Result<u16> {
    // The file's own type, before the envelope replaces it: inside the multipart each part is a
    // piece of *that* representation, which is what a client stitching them together expects.
    let content_type = header
        .headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    let boundary = staticfile::MULTIPART_BOUNDARY;
    let part_prefix = |range: &Range| {
        format!(
            "--{boundary}\r\nContent-Type: {content_type}\r\nContent-Range: bytes {}-{}/{}\r\n\r\n",
            range.start, range.end, meta.len
        )
    };
    let closing = format!("--{boundary}--\r\n");
    let total: u64 = ranges
        .iter()
        .map(|range| {
            part_prefix(range).len() as u64 + (range.end - range.start + 1) + b"\r\n".len() as u64
        })
        .sum::<u64>()
        + closing.len() as u64;

    header.set_status(StatusCode::PARTIAL_CONTENT).ok();
    header
        .insert_header(
            http::header::CONTENT_TYPE,
            format!("multipart/byteranges; boundary={boundary}"),
        )
        .ok();
    header
        .insert_header(http::header::CONTENT_LENGTH, total.to_string())
        .ok();
    let head = session.req_header().method == http::method::Method::HEAD;
    apply_location_headers(&mut header, location, session.req_header());
    session
        .write_response_header(Box::new(header), head || total == 0)
        .await?;
    if head {
        return Ok(206);
    }

    // The bytes read along with the descriptor cover the front of the file: a part inside them
    // never goes back to the pool for a second read.
    let head_bytes = opened.head;
    // A cached entry has no descriptor behind it: every part is a slice of the bytes that came with
    // it, which is also why the handle is only taken up when a part runs past `head`.
    let mut file = opened.file.map(tokio::fs::File::from_std);
    for range in &ranges {
        session
            .write_response_body(Some(Bytes::from(part_prefix(range))), false)
            .await?;
        let want = (range.end - range.start + 1) as usize;
        let from = range.start as usize;
        let mut left = want;
        if from < head_bytes.len() {
            let take = (head_bytes.len() - from).min(want);
            session
                .write_response_body(Some(head_bytes.slice(from..from + take)), false)
                .await?;
            left -= take;
        }
        if left > 0 {
            let file = file
                .as_mut()
                .expect("bytes past `head` come from a descriptor, and a cache entry only covers a whole read");
            let resume = (range.start as usize) + (want - left);
            file.seek(SeekFrom::Start(resume as u64))
                .await
                .map_err(|e| {
                    Error::new_str("static file seek failed")
                        .more_context(format!("{}: {e}", path.display()))
                })?;
            while left > 0 {
                let want_now = left.min(READ_CHUNK);
                let mut buf = vec![0u8; want_now];
                let read = file.read(&mut buf).await.map_err(|e| {
                    Error::new_str("static file read failed")
                        .more_context(format!("{}: {e}", path.display()))
                })?;
                if read == 0 {
                    // Truncated while the parts were being cut: send what there is rather than
                    // invent bytes, which is what the single-range path does too.
                    break;
                }
                buf.truncate(read);
                left -= read;
                session
                    .write_response_body(Some(Bytes::from(buf)), false)
                    .await?;
            }
        }
        session
            .write_response_body(Some(Bytes::from_static(b"\r\n")), false)
            .await?;
    }
    session
        .write_response_body(Some(Bytes::from(closing)), true)
        .await?;
    Ok(206)
}

/// The coding this request's body carries because this location produces it -- orbweb's preference
/// among the codings the location switched on and this client can decode. `None` when there is no
/// such coding, which is what the cache key's dimension is built from too, so the variant a client
/// gets is the one its key says it gets.
fn coding_for(location: &Location, req: &RequestHeader) -> Option<&'static str> {
    location.codings.produced(&req.headers)
}

/// One body chunk out, through the encoder when this response is being compressed.
///
/// The encoder answers `None` for a chunk it swallowed without producing bytes -- normal in the
/// middle of a stream -- and on the last call for whatever the footer needs. The stream still has
/// to be ended, so a final call that produced nothing writes an empty last chunk rather than
/// nothing at all.
async fn write_body(
    session: &mut Session,
    chunk: Option<Bytes>,
    end: bool,
    compress: &mut Option<Encoder>,
) -> Result<()> {
    let Some(encoder) = compress.as_mut() else {
        return session.write_response_body(chunk, end).await;
    };
    match encoder.encode(chunk.as_ref(), end) {
        Some(bytes) => session.write_response_body(Some(bytes), end).await,
        None if end => session.write_response_body(None, true).await,
        None => Ok(()),
    }
}

/// A file's metadata, the descriptor it came from, and the bytes that came with opening it.
struct Opened {
    meta: FileMeta,
    /// `None` exactly when `head` holds the whole file: a cached entry has no descriptor behind it,
    /// and a file that fits in one read is served without ever going back to the pool.
    file: Option<std::fs::File>,
    /// The whole file when it is no bigger than one `READ_CHUNK`; empty for anything larger, which
    /// is streamed instead. A `Bytes` because a cache hit hands over a reference count instead of
    /// the buffer a read filled.
    head: Bytes,
}

/// Open a file, take its metadata off the descriptor, and read it when it is small.
///
/// Called in the bounded blocking pool; rejects special files before reading their contents.
fn open_static(files: &StaticSite, path: &Path) -> std::io::Result<Opened> {
    use std::os::unix::fs::MetadataExt;
    let file = files.open_beneath(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "not a regular file",
        ));
    }
    let file_meta = FileMeta {
        len: meta.len(),
        mtime: meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
        is_dir: false,
    };
    // The descriptor has already been opened beneath the root. Cache identity comes from that
    // descriptor, never from a sidecar name that might have failed to open or from a path raced
    // after authorization. ctime changes on replacement and in-place writes.
    let key = std::path::PathBuf::from(format!(
        "/{}/{}/{}/{}/{}/{}/{}",
        meta.dev(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.len()
    ));
    if let Some((head, cached_meta)) = crate::filecache::handle().and_then(|cache| cache.get(&key))
        && cached_meta == file_meta
    {
        return Ok(Opened {
            meta: file_meta,
            file: None,
            head,
        });
    }
    let head = if meta.len() <= READ_CHUNK as u64 {
        let mut head = vec![0u8; meta.len() as usize];
        std::io::Read::read_exact(&mut &file, &mut head)?;
        let bytes = Bytes::from(head);
        if let Ok(after) = file.metadata()
            && after.dev() == meta.dev()
            && after.ino() == meta.ino()
            && after.ctime() == meta.ctime()
            && after.ctime_nsec() == meta.ctime_nsec()
            && after.mtime() == meta.mtime()
            && after.mtime_nsec() == meta.mtime_nsec()
            && after.len() == meta.len()
            && let Some(cache) = crate::filecache::handle()
        {
            cache.put(&key, bytes.clone(), file_meta);
        }
        bytes
    } else {
        Bytes::new()
    };
    Ok(Opened {
        meta: file_meta,
        file: Some(file),
        head,
    })
}

/// Stream one file, honouring `If-None-Match`/`If-Modified-Since` (304) and a single `Range`
/// (206). The body is copied in 64 KiB pieces, so a large download does not have to fit in
/// memory.
async fn serve_file(
    session: &mut Session,
    path: &Path,
    site: &Arc<Site>,
    index: usize,
    ctx: &Ctx,
) -> Result<u16> {
    let location = &site.locations[index];
    let files = location.static_site.as_ref().expect("static location");
    // Which bytes answer this request: the file, or the precompressed one the operator shipped
    // beside it. The sidecar is opened first, so a file that has one costs one open rather than
    // two. Any failure on it -- missing, unreadable, not even a regular file -- falls through to
    // the file the configuration actually names, and that one's errors are the ones worth
    // reporting.
    // The coding this client's body would carry, and whether the sidecar is the one that answers:
    // a sidecar stands for one coding's bytes, so the coding this client would get decides which
    // name to look for: a client this location would serve brotli does not get the `.gz`.
    let coding = coding_for(location, session.req_header());
    // A sidecar is a convenience, so anything unusual about it means the configured file answers
    // instead. The check is an `lstat`, which costs less than the failed `open` it replaces when
    // there is no sidecar, and it settles two things at once: only a regular file's bytes can be
    // handed over (a directory opens fine and then refuses to read, which after the header is on
    // the wire means a promised length and no body), and it may not be a symlink -- the
    // containment `decide` proved was about the file the configuration names, and nothing here has
    // proven where this link points.
    let candidate = coding.and_then(|coding| staticfile::sidecar(path, coding));
    // The coding the bytes on the wire carry because a sidecar stood in for the configured file --
    // `Content-Encoding` says this, not a hard-coded `gzip`, which is how the second and third
    // coding got left out the first time this was written.
    let original = path.to_path_buf();
    let open_site = Arc::clone(site);
    let result = static_io(move || {
        let files = open_site.locations[index]
            .static_site
            .as_ref()
            .expect("static location");
        if let Some(candidate) = candidate
            && std::fs::symlink_metadata(&candidate).is_ok_and(|meta| meta.is_file())
            && let Ok(opened) = open_static(files, &candidate)
        {
            return Ok((opened, candidate, true));
        }
        open_static(files, &original).map(|opened| (opened, original, false))
    })
    .await;
    let Some(result) = result else {
        respond_error(session, 503, ctx).await?;
        return Ok(503);
    };
    let (opened, served, is_sidecar) = match result {
        Ok(result) => result,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            respond_error(session, 404, ctx).await?;
            return Ok(404);
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            respond_error(session, 403, ctx).await?;
            return Ok(403);
        }
        Err(e) => {
            return Err(Error::new_str("static file open failed")
                .more_context(format!("{}: {e}", path.display())));
        }
    };
    let precompressed = if is_sidecar { coding } else { None };
    let meta = opened.meta;
    // The answer depends on `Accept-Encoding` whenever this location compresses and these are the
    // kind of bytes it would compress. The header goes on the plain variant too: a cache that never
    // saw it has no way to know the other one exists, and would happily hand compressed bytes to a
    // client that never asked for them.
    let varies = !location.codings.none()
        && (precompressed.is_some()
            || staticfile::compressible(files.mime.content_type(path), meta.len));
    let (mut header, outcome) = {
        let req = session.req_header();
        let info = RequestInfo {
            path: req.uri.path(),
            method: req.method.as_str(),
            headers: &req.headers,
        };
        // 排版从缓存里拿。校验符按真正发出去的那份字节算(可能是 sidecar 的 fstat),类型按被它
        // 代表的那个名字说:客户端解开的是它要的那个文件。
        let template = files.header_template_as(&served, path, &meta);
        let mut header =
            staticfile::response_header(path, &meta, &info, Some(&template), &files.mime);
        if let Some(coding) = precompressed {
            header.insert_header(header::CONTENT_ENCODING, coding).ok();
        }
        if varies {
            header.append_header(header::VARY, "accept-encoding").ok();
        }
        // A 304 carries no body, so the range does not matter.
        let outcome = if header.status == StatusCode::NOT_MODIFIED {
            RangeOutcome::Full
        } else {
            staticfile::range_for(&meta, &info)
        };
        (header, outcome)
    };
    if header.status == StatusCode::NOT_MODIFIED {
        // The variant this request would have got, described the way its `200` describes it: the
        // encoder never sees a response with no body to feed it.
        if varies && precompressed.is_none() {
            if let Some(coding) = coding {
                staticfile::describe_variant(&mut header, coding);
            }
        }
        apply_location_headers(&mut header, location, session.req_header());
        session
            .write_response_header(Box::new(header), true)
            .await?;
        return Ok(304);
    }
    // A failed precondition has no body and no validators left to argue about.
    if header.status == StatusCode::PRECONDITION_FAILED {
        apply_location_headers(&mut header, location, session.req_header());
        session
            .write_response_header(Box::new(header), true)
            .await?;
        return Ok(412);
    }
    // `response_header` describes the whole file; turning it into a partial response is ours.
    let (start, end) = match outcome {
        RangeOutcome::Unsatisfiable => {
            let mut header = ResponseHeader::build(StatusCode::RANGE_NOT_SATISFIABLE, Some(2))?;
            header
                .insert_header("Content-Range", format!("bytes */{}", meta.len))
                .ok();
            header.insert_header("Content-Length", "0").ok();
            stamp_server_header(&mut header);
            session
                .write_response_header(Box::new(header), true)
                .await?;
            return Ok(416);
        }
        // Several ranges at once are one multipart body, not one range: the envelope replaces the
        // header this one was built with.
        RangeOutcome::Multiple(ranges) if precompressed.is_none() => {
            if !cache::identity_allowed(&session.req_header().headers) {
                respond_error(session, 406, ctx).await?;
                return Ok(406);
            }
            return serve_multipart(session, header, path, &meta, ranges, location, opened).await;
        }
        // Whole bytes, which is also the answer to a multi-range request for a precompressed file:
        // the envelope's framing is plain text around slices of a gzip stream that only decodes
        // whole, so the coding the header carries would not describe the body. RFC 9110 lets a
        // server answer a range set it will not serve with the whole representation.
        RangeOutcome::Multiple(_) | RangeOutcome::Full => (0, meta.len.saturating_sub(1)),
        RangeOutcome::Partial(range) => {
            header.set_status(StatusCode::PARTIAL_CONTENT).ok();
            header
                .insert_header("Content-Length", (range.end - range.start + 1).to_string())
                .ok();
            header
                .insert_header(
                    "Content-Range",
                    format!("bytes {}-{}/{}", range.start, range.end, meta.len),
                )
                .ok();
            (range.start, range.end)
        }
    };
    // An empty file has no byte to send: `end` came out of `len - 1`, so the span has to be
    // clamped to the file rather than trusted to end below `start`.
    let length = meta.len.min(end.saturating_sub(start).saturating_add(1));
    let status = header.status.as_u16();
    let head = session.req_header().method == http::method::Method::HEAD;
    // No sidecar to hand over, so compress on the way out with the encoder the proxy path already
    // runs: the header changes are then the same ones (chunked, weakened `ETag`, `Vary`), and the
    // bytes a client gets are the same bytes either way. It declines a `HEAD` (nothing to
    // compress) and a client this location has no coding for. A range stays a range over the plain
    // bytes -- what the client decodes is the range it asked for.
    let mut compress = if precompressed.is_some() || !varies || coding.is_none() {
        None
    } else {
        compressor(location.codings, session.req_header())
    };
    if let Some(encoder) = compress.as_mut() {
        encoder.ctx.response_header_filter(&mut header, length == 0);
        // Marking the header is how the encoder says it took the job. When it did not -- a slice too
        // short for its own floor, a type it will not touch -- the bytes go out as they are, rather
        // than being fed to something that swallows them and answers nothing.
        if !header.headers.contains_key(header::CONTENT_ENCODING) {
            compress = None;
        }
    }
    if precompressed.is_none()
        && compress.is_none()
        && !cache::identity_allowed(&session.req_header().headers)
    {
        respond_error(session, 406, ctx).await?;
        return Ok(406);
    }
    apply_location_headers(&mut header, location, session.req_header());
    session
        .write_response_header(Box::new(header), head || length == 0)
        .await?;
    if head || length == 0 {
        return Ok(status);
    }

    // The head came with the descriptor, so bytes it already covers never go back to the pool.
    // `Bytes::from` takes the buffer that read filled instead of copying it again, and the slice
    // below shares that buffer rather than handing the body out of a fresh one.
    let head = opened.head;
    let from = start as usize;
    let mut from_head = 0usize;
    if from < head.len() {
        let take = (head.len() - from).min(length as usize);
        write_body(
            session,
            Some(head.slice(from..from + take)),
            length == take as u64,
            &mut compress,
        )
        .await?;
        from_head = take;
    }
    let mut left = length - from_head as u64;
    if left == 0 {
        return Ok(status);
    }
    // 整份文件都在 head 里的那些请求上面就返回了:剩下的字节才需要描述符,而把它交给 tokio 是
    // 一次注册,不该为用不上它的请求付。走到这里却没有描述符,只能是缓存交出的字节比它自己
    // 报的大小少。
    let mut file = tokio::fs::File::from_std(opened.file.expect(
        "bytes past `head` come from a descriptor, and a cache entry only covers a whole read",
    ));
    let resume = start + from_head as u64;
    if resume > 0 {
        file.seek(SeekFrom::Start(resume)).await.map_err(|e| {
            Error::new_str("static file seek failed")
                .more_context(format!("{}: {e}", path.display()))
        })?;
    }
    loop {
        let want = left.min(READ_CHUNK as u64) as usize;
        let mut buf = vec![0u8; want];
        let read = file.read(&mut buf).await.map_err(|e| {
            Error::new_str("static file read failed")
                .more_context(format!("{}: {e}", path.display()))
        })?;
        buf.truncate(read);
        left = left.saturating_sub(read as u64);
        // `read < want` means the file was truncated while it was being sent: end the
        // response now rather than waiting for bytes that will not come.
        let done = left == 0 || read < want;
        write_body(session, Some(Bytes::from(buf)), done, &mut compress).await?;
        if done {
            break;
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    /// The limit counts the header block as it arrives on the wire -- request line, one
    /// `Name: value\r\n` per header, the closing line -- so a fixture can predict exactly which
    /// request trips it. Counting something else (the buffer, the HPACK form) would make the
    /// configured number mean one thing in the docs and another at the boundary.
    #[test]
    fn the_header_size_counts_the_block_as_it_arrives() {
        let mut req = RequestHeader::build(http::method::Method::GET, b"/a", None).unwrap();
        req.insert_header("host", "one.test").unwrap();
        req.insert_header("cookie", "a=1").unwrap();
        // `GET /a HTTP/1.1` 17 + `host: one.test` 16 + `cookie: a=1` 13 + the blank line 2.
        assert_eq!(super::header_block_size(&req), 17 + 16 + 13 + 2);

        // One long value is what the limit is actually about: it has to count at its own length,
        // not per header.
        let mut big = RequestHeader::build(http::method::Method::GET, b"/", None).unwrap();
        big.insert_header("x-blob", "a".repeat(4096)).unwrap();
        assert!(
            super::header_block_size(&big) > 4096,
            "一个 4 KiB 的头值本身就该贡献 4 KiB"
        );
    }

    /// 兜底正文里回显的是客户端自己送的那个名字:控制字符不能跟着出去(一发请求不能凭空写出第二
    /// 行),超长截到 253,没有名字要写成 `-`。
    #[test]
    fn an_echoed_host_stays_one_line_and_bounded() {
        assert_eq!(
            super::printable_host("www.Example.COM:8443"),
            "www.Example.COM:8443",
            "原样回显:不折叠大小写、不去端口"
        );
        assert_eq!(super::printable_host("  a\r\nb  "), "a??b");
        assert_eq!(super::printable_host("   "), "-");
        assert_eq!(super::printable_host(""), "-");

        let long = "a".repeat(400);
        assert_eq!(
            super::printable_host(&long).len(),
            super::MAX_LOG_HOST_BYTES
        );
        // 多字节的名字要截在字符边界上,不能把字符切成半个。
        let multi = "名字".repeat(200);
        let cut = super::printable_host(&multi);
        assert!(cut.len() <= super::MAX_LOG_HOST_BYTES);
        assert!(cut.is_char_boundary(cut.len()));
    }

    /// 一发请求一个号。升级期间新老进程写同一份访问日志,所以号里带上进程自己的一半;写成定宽
    /// 16 位十六进制,对方念一个 `7` 过来才搜得到 `0000000000000007`。
    #[test]
    fn request_ids_do_not_repeat_and_read_as_fixed_width_hex() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..20_000 {
            assert!(seen.insert(super::next_rid()), "每发请求一个不同的号");
        }
        assert_eq!(format!("{:016x}", super::next_rid()).len(), 16);
    }

    #[test]
    fn static_io_routing_walks_to_the_worker_and_back_without_chattering() {
        // Cold: the first sample decides, and a slow first read keeps the blocking pool.
        assert_eq!(super::route_static_io(u64::MAX, false, 900), (900, false));
        assert_eq!(super::route_static_io(u64::MAX, false, 3), (3, true));
        // Inside the band the previous answer stands: that is what stops a warm-up burst from
        // flipping the routing on every request.
        assert_eq!(
            super::route_static_io(100, true, 100),
            (100, true),
            "a middling sample keeps an inline decision"
        );
        assert_eq!(
            super::route_static_io(100, false, 100),
            (100, false),
            "and a pooled one"
        );
        // A warm local root walks down to the worker and stays there.
        let mut state = (u64::MAX, false);
        for _ in 0..64 {
            state = super::route_static_io(state.0, state.1, 4);
        }
        assert!(state.1, "a warm local root runs inline: {} us", state.0);
        // One genuinely slow read flips to the pool at once -- the mount got slower, or this file
        // lives somewhere else than the last one did.
        let state = super::route_static_io(state.0, state.1, 40_000);
        assert!(!state.1, "a 40ms read routes away from the worker");
        // And the decay brings it back once the reads are quick again.
        let mut state = (state.0, state.1);
        for _ in 0..200 {
            state = super::route_static_io(state.0, state.1, 4);
        }
        assert!(state.1, "the pool is not a one-way door: {} us", state.0);
    }

    #[test]
    fn only_an_event_stream_is_a_lifetime_rather_than_a_latency() {
        let ct = |v: &str| http::HeaderValue::from_str(v).ok();
        assert!(is_event_stream(ct("text/event-stream").as_ref()));
        assert!(is_event_stream(
            ct("Text/Event-Stream; charset=utf-8").as_ref()
        ));
        assert!(is_event_stream(ct("  text/event-stream ").as_ref()));
        // 一个没有 Content-Length 的普通响应不是流:它的 rt 就是传输时间,阈值要看得见。
        assert!(!is_event_stream(ct("application/json").as_ref()));
        assert!(!is_event_stream(ct("text/plain").as_ref()));
        assert!(!is_event_stream(ct("text/event-streaming").as_ref()));
        assert!(!is_event_stream(None));
    }

    #[test]
    fn a_client_hanging_up_is_not_reported_as_our_failure() {
        use pingora::prelude::{H2Error, InternalError};
        // What points at the client is what the hook drops to `debug`: the reset stream a browser
        // leaves when it walks away from `/logs/stream`, the write into a connection that already
        // closed, the request header that never arrived.
        let mut reset = Error::new(H2Error);
        reset.as_down();
        assert!(
            is_client_side(&reset),
            "a downstream reset is the client's doing"
        );
        assert!(
            !is_client_side(&Error::new(InternalError)),
            "an internal fault keeps its ERROR"
        );
        let mut upstream = Error::new(InternalError);
        upstream.as_up();
        assert!(
            !is_client_side(&upstream),
            "an upstream fault keeps its ERROR too"
        );
    }

    /// 出站方向的错误在 `vendor/pingora-core` 里造出来时就贴了 `Downstream`
    /// (`.../protocols/http/v1/server.rs`、`.../v2/server.rs`),所以「给客户端写响应写坏了」不再
    /// 需要按 context 用词猜方向。这条钉住状态选择:客户端没读到的那个状态,必须就是访问行里的状态
    /// —— 认不出方向的话,一个静态文件未命中的 404 会被记成 500 并刷一行 ERROR(部署机上实测到的
    /// 形状)。
    #[test]
    fn a_client_that_hung_up_keeps_the_status_we_decided() {
        use pingora::prelude::{InternalError, WriteError, WriteTimedout};
        let mut gone = Error::because(
            WriteError,
            "while writing body",
            std::io::Error::other("Broken pipe (os error 32)"),
        );
        gone.as_down();
        assert_eq!(
            downstream_error_code(&gone, 404),
            Some(404),
            "客户端没读到的 404 既不能记 500 也不能记 0"
        );
        assert_eq!(
            downstream_error_code(&gone, 0),
            None,
            "还没决定状态时交给状态表:活连接上的坏请求行还得真回 400"
        );

        let mut stalled = Error::explain(WriteTimedout, "writing response body timed out");
        stalled.as_down();
        assert_eq!(
            downstream_error_code(&stalled, 200),
            Some(200),
            "黑洞客户端读到超时,记的是已经发出去的那个 200"
        );

        let mut slow_read = Error::new(pingora::prelude::ReadTimedout);
        slow_read.as_down();
        assert_eq!(
            downstream_error_code(&slow_read, 200),
            Some(408),
            "读超时是还能回话的客户端"
        );

        // 回源方向的写失败是真故障:502,并且照旧刷 ERROR。
        let mut upstream = Error::because(
            WriteError,
            "flushing body",
            std::io::Error::other("Broken pipe (os error 32)"),
        );
        upstream.as_up();
        assert_eq!(downstream_error_code(&upstream, 200), None);
        assert!(!is_client_side(&upstream));
        assert_eq!(downstream_error_code(&Error::new(InternalError), 200), None);
    }

    /// 两侧共用的写机器(`v1/body.rs` 的 `"while writing body"`、`v1/server.rs` 与 `v1/client.rs`
    /// 同词的 `"flushing body"`)靠方向标签分家:出站侧在 `ServerSession` 的出口贴 `Downstream`,
    /// 回源侧贴 `Upstream`,所以同一个词在两个方向上不会互相顶掉。
    #[test]
    fn the_shared_body_writer_tells_its_direction() {
        use pingora::prelude::WriteError;
        let mut to_client = Error::because(
            WriteError,
            "while writing body",
            std::io::Error::other("Connection reset by peer (os error 54)"),
        );
        to_client.as_down();
        assert!(is_client_side(&to_client));

        let mut to_backend = Error::because(
            WriteError,
            "flushing body",
            std::io::Error::other("Broken pipe (os error 32)"),
        );
        to_backend.as_up();
        assert!(!is_client_side(&to_backend));
    }

    /// Matching runs on the decoded path, once per request plus once per `rewrite` hop. A path with
    /// no `%` in it *is* its own decoded form -- `decode_path` hands back the input bytes untouched
    /// -- so copying it was one allocation per hop for bytes the caller already held.
    #[test]
    fn routing_path_borrows_unless_the_path_carries_an_escape() {
        assert!(matches!(
            routing_path_of("/api/user/create"),
            Cow::Borrowed(_)
        ));
        assert_eq!(routing_path_of("/%61dmin/x"), "/admin/x");
        assert!(matches!(routing_path_of("/%61dmin/x"), Cow::Owned(_)));
        // Decoding alone turns an escaped separator into a doubled slash -- merging those is
        // `normalize_path`'s pass, which already ran on the request before the site lookup, so the
        // client that sent `/%2fadmin/x` is matched on `/admin/x`. This function only decodes.
        assert_eq!(routing_path_of("/%2fadmin/x"), "//admin/x");
        // A bare `%` is not an escape, so the decode is a no-op there -- but the copy already
        // happened inside `decode_path` before anything could notice, which is the price of a path
        // written like this rather than of an escaped one.
        assert_eq!(routing_path_of("/100%"), "/100%");
    }

    #[test]
    fn request_no_store_bypasses_cache() {
        let mut req = RequestHeader::build(Method::GET, b"/", None).unwrap();
        assert!(cache_eligible(&req));
        req.insert_header(header::CACHE_CONTROL, "no-store")
            .unwrap();
        assert!(!cache_eligible(&req));
    }

    #[test]
    fn rewrite_normalizes_and_preserves_authority_and_query() {
        let current: http::Uri = "https://example.test/open?old=1".parse().unwrap();
        let rewritten = rewrite_uri(&current, "/%2fprivate/a/../secret").unwrap();
        assert_eq!(rewritten.authority().unwrap().as_str(), "example.test");
        assert_eq!(rewritten.path(), "/private/secret");
        assert_eq!(rewritten.query(), Some("old=1"));
        assert_eq!(
            rewrite_uri(&rewritten, "/other?new=2").unwrap().query(),
            Some("new=2")
        );
        assert_eq!(rewrite_uri(&rewritten, "/other?").unwrap().query(), None);
        assert!(rewrite_uri(&current, "https://other.test/x").is_none());
        assert!(rewrite_uri(&current, "relative").is_none());
    }

    #[test]
    fn normalising_the_path_keeps_the_authority_that_carries_the_h2_host() {
        // An h2 request carries its host in the URI's authority (`:authority`) and sends no `Host`
        // header, so dropping the authority during a path rewrite sends the request to the default
        // site of the listener instead of the one the client named.
        let absolute: http::Uri = "https://www.example.com//deep/x".parse().unwrap();
        let rebuilt = rebuilt_uri(&absolute, "/deep/x").unwrap();
        assert_eq!(
            rebuilt.authority().map(|a| a.as_str()),
            Some("www.example.com")
        );
        assert_eq!(rebuilt.host(), Some("www.example.com"));
        assert_eq!(rebuilt.path(), "/deep/x");
        assert_eq!(rebuilt.scheme_str(), Some("https"));

        // The query rides along, and an origin-form request (h1) stays origin-form: its host is in
        // the `Host` header, and inventing an authority here would be a lie to everything upstream.
        let origin: http::Uri = "/x?a=1".parse().unwrap();
        let rebuilt = rebuilt_uri(&origin, "/?a=1").unwrap();
        assert!(rebuilt.authority().is_none());
        assert_eq!(rebuilt.path(), "/");
        assert_eq!(rebuilt.query(), Some("a=1"));
    }

    use super::*;
    use std::borrow::Cow;
    use std::io::Read;

    fn request(accept_encoding: &str) -> RequestHeader {
        let mut req = RequestHeader::build(Method::GET, b"/", None).unwrap();
        req.insert_header(header::ACCEPT_ENCODING, accept_encoding)
            .unwrap();
        req
    }

    /// One response through the encoder the way the proxy drives it: headers, then chunks, then the
    /// end. Returns the bytes as they went out.
    fn compress(codings: Codings, accept_encoding: &str, chunks: &[&str]) -> Vec<u8> {
        let req = request(accept_encoding);
        let mut encoder = compressor(codings, &req).expect("a coding is on");
        // A header the encoder will accept the job on: its own floor is a type it knows and a body
        // long enough to be worth a stream, both of which the real paths carry from the start.
        let plain: usize = chunks.iter().map(|c| c.len()).sum();
        let mut headers = ResponseHeader::build(200, Some(2)).unwrap();
        headers
            .append_header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .unwrap();
        headers
            .append_header(header::CONTENT_LENGTH, plain.to_string())
            .unwrap();
        encoder.filter_header(&mut headers, false);
        assert!(
            headers.headers.contains_key(header::CONTENT_ENCODING),
            "the encoder took the job"
        );
        let last = chunks.len() - 1;
        let mut out = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let mut body = Some(Bytes::from(chunk.to_string()));
            encoder.filter_body(&mut body, i == last);
            if let Some(bytes) = body {
                out.extend_from_slice(&bytes);
            }
        }
        out
    }

    /// A body over the encoder's own floor and over one brotli block.
    fn body() -> String {
        "orbweb compresses on the way out ".repeat(24)
    }

    #[test]
    fn an_empty_terminal_chunk_closes_each_encoded_stream() {
        let plain = "small chunk ".repeat(12);
        for (coding, codings) in [
            (
                "gzip",
                Codings {
                    gzip: Some(6),
                    ..Default::default()
                },
            ),
            (
                "br",
                Codings {
                    br: Some(4),
                    ..Default::default()
                },
            ),
            (
                "zstd",
                Codings {
                    zstd: Some(3),
                    ..Default::default()
                },
            ),
        ] {
            let mut encoder = compressor(codings, &request(coding)).unwrap();
            let mut headers = ResponseHeader::build(200, Some(2)).unwrap();
            headers
                .insert_header(header::CONTENT_TYPE, "text/plain")
                .unwrap();
            headers
                .insert_header(header::CONTENT_LENGTH, plain.len().to_string())
                .unwrap();
            encoder.filter_header(&mut headers, false);
            let mut data = Some(Bytes::copy_from_slice(plain.as_bytes()));
            encoder.filter_body(&mut data, false);
            let mut encoded = data.map(|bytes| bytes.to_vec()).unwrap_or_default();
            let mut end = None;
            encoder.filter_body(&mut end, true);
            if let Some(bytes) = end {
                encoded.extend_from_slice(&bytes);
            }
            let mut decoded = Vec::new();
            match coding {
                "gzip" => {
                    flate2::read::GzDecoder::new(&encoded[..])
                        .read_to_end(&mut decoded)
                        .unwrap();
                }
                "br" => {
                    brotli::Decompressor::new(&encoded[..], 4096)
                        .read_to_end(&mut decoded)
                        .unwrap();
                }
                "zstd" => {
                    decoded = zstd::stream::decode_all(&encoded[..]).unwrap();
                }
                _ => unreachable!(),
            }
            assert_eq!(decoded, plain.as_bytes(), "{coding}");
        }
    }

    #[test]
    fn existing_encoding_is_not_modified_or_given_a_brotli_footer() {
        let mut encoder = compressor(
            Codings {
                br: Some(4),
                ..Default::default()
            },
            &request("br"),
        )
        .unwrap();
        let mut response = ResponseHeader::build(200, Some(3)).unwrap();
        response
            .insert_header(header::CONTENT_TYPE, "text/plain")
            .unwrap();
        response
            .insert_header(header::CONTENT_LENGTH, "100")
            .unwrap();
        response
            .insert_header(header::CONTENT_ENCODING, "gzip")
            .unwrap();
        encoder.filter_header(&mut response, false);
        let mut body = Some(Bytes::from_static(b"already encoded"));
        encoder.filter_body(&mut body, true);
        assert_eq!(body, Some(Bytes::from_static(b"already encoded")));
    }

    #[test]
    fn small_chunks_decode_without_raw_bytes_for_every_coding() {
        let chunks = vec!["tiny chunk "; 128];
        let expected = chunks.concat();
        for (coding, codings) in [
            (
                "gzip",
                Codings {
                    gzip: Some(6),
                    ..Default::default()
                },
            ),
            (
                "br",
                Codings {
                    br: Some(4),
                    ..Default::default()
                },
            ),
            (
                "zstd",
                Codings {
                    zstd: Some(3),
                    ..Default::default()
                },
            ),
        ] {
            let encoded = compress(codings, coding, &chunks);
            let mut plain = Vec::new();
            match coding {
                "gzip" => {
                    flate2::read::GzDecoder::new(&encoded[..])
                        .read_to_end(&mut plain)
                        .unwrap();
                }
                "br" => {
                    brotli::Decompressor::new(&encoded[..], 4096)
                        .read_to_end(&mut plain)
                        .unwrap();
                }
                "zstd" => {
                    plain = zstd::stream::decode_all(&encoded[..]).unwrap();
                }
                _ => unreachable!(),
            }
            assert_eq!(plain, expected.as_bytes(), "{coding}");
        }
    }

    #[test]
    fn a_brotli_body_is_a_closed_stream() {
        let body = body();
        let out = compress(
            Codings {
                br: Some(4),
                ..Default::default()
            },
            "br",
            &[&body],
        );
        assert_eq!(
            out.last(),
            Some(&0x03),
            "the empty final block pingora's flush never writes"
        );
        let mut plain = Vec::new();
        brotli::Decompressor::new(&out[..], 4096)
            .read_to_end(&mut plain)
            .expect("a decoder that insists the stream be closed must accept it");
        assert_eq!(plain, body.as_bytes());

        // That byte is the whole difference: these are the bytes pingora used to hand over, and a
        // browser calls them `ERR_CONTENT_DECODING_FAILED` while curl shrugs and moves on.
        let mut lenient = Vec::new();
        assert!(
            brotli::Decompressor::new(&out[..out.len() - 1], 4096)
                .read_to_end(&mut lenient)
                .is_err(),
            "the same body without the final block is a truncated stream"
        );
    }

    #[test]
    fn a_brotli_body_split_across_chunks_is_still_one_stream() {
        // The terminator belongs to the stream, not to the chunk that happened to carry the end of
        // the body: a file served in pieces ends with one final block, not one per write.
        let first = "a".repeat(4096);
        let second = "b".repeat(4096);
        let out = compress(
            Codings {
                br: Some(4),
                ..Default::default()
            },
            // The client's order puts gzip first; orbweb still answers with brotli.
            "gzip, deflate, br",
            &[&first, &second],
        );
        assert_eq!(out.last(), Some(&0x03));
        let mut plain = Vec::new();
        brotli::Decompressor::new(&out[..], 4096)
            .read_to_end(&mut plain)
            .unwrap();
        assert_eq!(plain, format!("{first}{second}").into_bytes());
    }

    #[test]
    fn a_coding_with_its_own_footer_gets_no_extra_byte() {
        // Gzip and zstd close their streams themselves; appending brotli's terminator to those would
        // corrupt a body no one had broken.
        let body = body();
        let gzip = compress(
            Codings {
                gzip: Some(6),
                ..Default::default()
            },
            "gzip",
            &[&body],
        );
        let mut plain = Vec::new();
        flate2::read::GzDecoder::new(&gzip[..])
            .read_to_end(&mut plain)
            .expect("a complete gzip stream");
        assert_eq!(plain, body.as_bytes());

        let zstd = compress(
            Codings {
                zstd: Some(3),
                ..Default::default()
            },
            "zstd",
            &[&body],
        );
        assert_eq!(
            zstd::stream::decode_all(&zstd[..]).expect("a complete zstd frame"),
            body.as_bytes()
        );
    }

    #[test]
    fn the_ai_prefix_swaps_once_and_never_twice() {
        // 客户端把 Base URL 指在 `/openai/`,上游前缀是 `/v1`:接缝处恰好一个 `/`。
        assert_eq!(
            ai_mapped_path("/openai/", "/v1", "/openai/chat/completions"),
            "/v1/chat/completions"
        );
        // 正好打在本地前缀上:剩下的那一段是空,不该多出一个 `/`,也不该把前缀本身吃掉。
        assert_eq!(ai_mapped_path("/openai/", "/v1", "/openai/"), "/v1");
        // 本地前缀没写尾斜杠,请求也没尾斜杠:同一个端点。
        assert_eq!(ai_mapped_path("/openai", "/v1", "/openai"), "/v1");
        // `base_url` 不带路径前缀:一个字都不改。挂在 `/v1/` 上而上游就是 OpenAI 的 `/v1` 是最常见的
        // 形状,剥掉命中的本地前缀只会让上游 404。
        assert_eq!(
            ai_mapped_path("/openai/", "", "/openai/models"),
            "/openai/models"
        );
        assert_eq!(
            ai_mapped_path("/v1/", "", "/v1/chat/completions"),
            "/v1/chat/completions",
            "SDK 的默认 basePath 要原样到上游"
        );
        // 本地前缀与上游前缀同名(客户端直接打 `/v1/`):不能变成 `/v1/v1/…`。
        assert_eq!(
            ai_mapped_path("/v1", "/v1", "/v1/responses"),
            "/v1/responses"
        );
        // 站点根上的 ai location。
        assert_eq!(ai_mapped_path("/", "/v1", "/embeddings"), "/v1/embeddings");
        // 接缝上本来没有 `/` 就补一个:宁可补也不要粘成一个新词。
        assert_eq!(ai_mapped_path("/openai", "/v1", "/openaix"), "/v1/x");
        // 两头都空(根 location、无前缀、根请求):空路径不是合法的请求行。
        assert_eq!(ai_mapped_path("/", "", "/"), "/");
    }
}

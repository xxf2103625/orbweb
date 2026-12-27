//! Response cache: pingora's [`Storage`] over a bounded byte budget, in memory or on disk.
//!
//! Two backends, one shape. [`MemoryCache`] keeps whole bodies in the process; [`DiskCache`] keeps
//! the same index (keys, meta, the URL text a purge searches) in memory and the bodies in files
//! under `server.cache.dir`, so a restart comes back with a warm cache. The rest of orbweb talks
//! to either through [`Store`], which is what [`handle`] hands out.
//!
//! pingora ships [`pingora_cache::MemCache`] but documents it as a testing backend: it is an
//! unbounded `HashMap` that never evicts. A proxy that caches without a ceiling eventually trades
//! a slow upstream for a dead process, so orbweb keeps its own store: entries are counted, and the
//! least recently used ones are dropped until the total is back under `server.cache.max_bytes`.
//!
//! Whole bodies are admitted before they become visible (no partial-fill streaming): a response
//! enters the cache when its last byte has arrived, which is also when readers can see it. That
//! costs one round trip of latency for the first reader and buys simple, race-free reads.

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use http::StatusCode;
use pingora::cache::cache_control::CacheControl;
use pingora::cache::filters::calculate_expires_header_time;
use pingora::cache::key::{CacheHashKey, CacheKey};
use pingora::cache::lock::{CacheKeyLockImpl, CacheLock};
use pingora::cache::storage::{
    HandleHit, HandleMiss, HitHandler, MissFinishType, MissHandler, PurgeOutcome, PurgeTarget,
    PurgeType,
};
use pingora::cache::trace::SpanHandle;
use pingora::cache::{CacheMeta, CachePhase, NoCacheReason, RespCacheable, Storage};
use pingora::http::ResponseHeader;
use pingora::prelude::Result;

/// Body slice handed to the downstream per read when serving from cache.
const READ_CHUNK: usize = 64 * 1024;

/// Status codes orbweb will store. RFC 9111's heuristically cacheable set, minus the ones whose
/// body a proxy must not reuse (204, 206) and plus the redirects operators actually want to cache.
const CACHEABLE_STATUS: &[StatusCode] = &[
    StatusCode::OK,
    StatusCode::NON_AUTHORITATIVE_INFORMATION,
    StatusCode::MOVED_PERMANENTLY,
    StatusCode::FOUND,
    StatusCode::NOT_MODIFIED,
    StatusCode::TEMPORARY_REDIRECT,
    StatusCode::PERMANENT_REDIRECT,
    StatusCode::NOT_FOUND,
    StatusCode::GONE,
];

/// What one `cache:` location allows. Built by `router::build_location`, read per request.
#[derive(Debug, Clone)]
pub struct CachePolicy {
    /// Freshness to assume when the origin sends no `Cache-Control`/`Expires`. `None` means
    /// "the origin must say": a response without freshness information is not stored.
    pub default_ttl: Option<Duration>,
    /// Ceiling on stored freshness, so one `max-age=31536000` cannot pin an entry for a year.
    pub max_ttl: Duration,
    /// Freshness to serve stale while revalidating, when the origin does not say.
    pub stale_while_revalidate: Duration,
    /// Request headers this location's responses are keyed by, so a response that says `Vary:
    /// origin` can be stored at all. Lower-cased, in the order the configuration listed them.
    pub vary: Vec<http::HeaderName>,
    /// How old a stored body may be and still answer when the origin is failing, for responses
    /// that do not say their own `stale-if-error`.
    pub stale_if_error: Duration,
    /// The location compresses, so which coding the client gets is already a dimension of the
    /// stored key ([`encoding_class`]). That is what makes a `Vary: Accept-Encoding` covered --
    /// and the compressor writes that header itself onto every compressible answer, whether or not
    /// this particular client could take it, so without it a compressing location could store
    /// nothing at all.
    pub varies_by_encoding: bool,
}

impl Default for CachePolicy {
    fn default() -> Self {
        CachePolicy {
            default_ttl: None,
            max_ttl: Duration::from_secs(86_400),
            stale_while_revalidate: Duration::ZERO,
            vary: Vec::new(),
            varies_by_encoding: false,
            stale_if_error: Duration::ZERO,
        }
    }
}

impl CachePolicy {
    /// Whether every field the origin says the response varies by is a dimension this location
    /// keys on. An empty `Vary` (a header with nothing in it) is refused rather than trusted: it
    /// is a malformed answer, not a promise of invariance.
    fn covers_vary(&self, named: &[&str]) -> bool {
        !named.is_empty()
            && named.iter().all(|name| {
                (self.varies_by_encoding && name.eq_ignore_ascii_case("accept-encoding"))
                    || self
                        .vary
                        .iter()
                        .any(|key| key.as_str().eq_ignore_ascii_case(name))
            })
    }
}

/// The second half of the stored key: this request's values for the headers the location says its
/// responses vary by. A header the client did not send is a dimension too -- `-` keeps a request
/// without `Origin` from landing on the entry stored for one with it -- and the separator is a
/// control character so a header value cannot spell out the next dimension's name.
pub fn variant_key(headers: &http::HeaderMap, vary: &[http::HeaderName]) -> String {
    let mut tag = String::new();
    for name in vary {
        tag.push_str(name.as_str());
        tag.push('=');
        match headers.get(name) {
            // Bytes, lossily: an opaque value still tells two requests apart, which is all the
            // key needs it to do.
            Some(value) => tag.push_str(&String::from_utf8_lossy(value.as_bytes())),
            None => tag.push('-'),
        }
        tag.push('\u{1}');
    }
    tag
}

/// The codings a location is willing to produce, and at what level. The order the fields are
/// declared in is the order orbweb prefers them in: `br` gets the smallest body for text, `zstd`
/// comes close for a fraction of the CPU, `gzip` is the one every client can decode.
///
/// The client's own order is deliberately not the rule. Browsers list `gzip` first in
/// `Accept-Encoding` whatever they would rather have (`gzip, deflate, br, zstd` is what Chrome
/// actually sends), so a proxy that obeys the client's order serves nothing but gzip forever. The
/// compressor pingora hands us works the same way -- it compresses with the *first* coding it
/// parses -- so the preference is put on the wire before that parser sees it ([`Codings::offer`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Codings {
    pub br: Option<u32>,
    pub zstd: Option<u32>,
    pub gzip: Option<u32>,
}

/// The codings `Accept-Encoding` names that a compressor has a concept of, in the client's order.
/// `*` counts as one (`"anything"`, which is a coding nobody specifically asked for) and q-values are
/// ignored, both of which are the compressor's own rules, copied rather than asked about.
fn offered_codings(headers: &http::HeaderMap) -> Vec<&'static str> {
    let Some(raw) = headers.get(http::header::ACCEPT_ENCODING) else {
        return Vec::new();
    };
    let Some(raw) = raw.to_str().ok() else {
        return Vec::new();
    };
    // The fast path the compressor takes, and the header an old client actually sends, spelled so.
    if raw == "gzip" {
        return vec!["gzip"];
    }
    raw.split(',')
        .filter_map(|item| {
            let token = item.split(';').next().unwrap_or("").trim();
            ["gzip", "br", "zstd", "dcb", "dcz", "*"]
                .into_iter()
                .find(|known| token.eq_ignore_ascii_case(known))
        })
        .collect()
}

impl Codings {
    pub fn none(&self) -> bool {
        self.br.is_none() && self.zstd.is_none() && self.gzip.is_none()
    }

    /// The coding this client's body carries because *orbweb* produced it, `None` when this
    /// location produces none for it (nothing enabled, or nothing the client can decode is
    /// enabled). `dcb`/`dcz` never come back: they are names orbweb can recognise in a backend's
    /// answer but has no encoder for.
    pub fn produced(&self, headers: &http::HeaderMap) -> Option<&'static str> {
        if self.none() {
            return None;
        }
        let offered = offered_codings(headers);
        [("br", self.br), ("zstd", self.zstd), ("gzip", self.gzip)]
            .into_iter()
            .find(|(name, level)| level.is_some() && offered.iter().any(|o| o == name))
            .map(|(name, _)| name)
    }

    /// The `Accept-Encoding` to hand the compressor so it picks what [`Codings::produced`] says:
    /// the chosen coding first, then the rest in the client's order. `None` when the client's own
    /// order already picks the same thing, which is the common case and needs no new header.
    pub fn offer(&self, headers: &http::HeaderMap) -> Option<String> {
        let chosen = self.produced(headers)?;
        let offered = offered_codings(headers);
        if offered.first().copied() == Some(chosen) {
            return None;
        }
        let mut out = String::from(chosen);
        for other in offered.iter().filter(|o| **o != chosen) {
            out.push_str(", ");
            out.push_str(other);
        }
        Some(out)
    }
}

/// The codings this client will accept, spelled for a cache key: every token `Accept-Encoding`
/// names, lowercased with its `q=` suffix dropped, deduplicated and sorted, joined with `+`. So
/// `gzip, br` and `br, gzip` are one shelf while `gzip` and `gzip, br` are two. A header that names
/// nothing, no header at all, and anything containing `*` all mean "this client will take whatever
/// comes back" and are `"any"`; a header whose bytes are not text is `"unknown"`, which shares a
/// shelf with nothing.
fn accepted_codings(headers: &http::HeaderMap) -> String {
    let Some(raw) = headers.get(http::header::ACCEPT_ENCODING) else {
        return "any".to_string();
    };
    let Some(raw) = raw.to_str().ok() else {
        return "unknown".to_string();
    };
    let mut named: Vec<String> = raw
        .split(',')
        .map(|item| {
            item.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|token| !token.is_empty())
        .collect();
    if named.iter().any(|token| token == "*") {
        return "any".to_string();
    }
    named.sort();
    named.dedup();
    match named.is_empty() {
        true => "any".to_string(),
        false => named.join("+"),
    }
}

/// The `Accept-Encoding` dimension of a compressing location's key: which codings this client can
/// decode, spelled the way [`variant_key`] spells its dimensions ([`accepted_codings`]). `None` when
/// the location does not compress and the key needs no new dimension.
///
/// The dimension is the set the client accepts, not the coding orbweb would produce for it, because
/// a hit never reaches the compressor: what comes back is whatever coding the entry holds, and that
/// coding is not always orbweb's choice. A backend that negotiates codings itself answers
/// `br, gzip` with whichever of the two it prefers, and those bytes are filed under the key of the
/// client that happened to ask first. Keying on the produced coding filed that body under a shelf
/// the client that named only `br` also lands on, and handed it gzip bytes it cannot decode -- while
/// the same request on a MISS was fine. The accepted set is what makes the replay safe: everyone on
/// the shelf can decode everything on it, as long as the backend does not send a coding nobody
/// named, which RFC 9110 §12.5.3 forbids.
///
/// Which body the shelf actually holds on a MISS is still [`Codings::produced`]'s answer, copied
/// from the compressor rather than asked of it, because the key is built before the response exists.
/// Codings orbweb has no encoder for (`deflate`, `compress`) stay in the set: they are the backend's
/// to answer, and a client that named one must not share a shelf with a client that did not.
pub fn encoding_class(headers: &http::HeaderMap, codings: Codings) -> Option<String> {
    match codings.none() {
        true => None,
        false => Some(accepted_codings(headers)),
    }
}

/// The host a stored key was built from: the text between `//` and the next `/`, `?` or `#`, with
/// userinfo and port removed. `None` when the text is not a key at all, which is a stored entry
/// nobody asked for — never a host match.
pub fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .filter(|authority| !authority.is_empty())?;
    // `user:pass@` belongs to the credential, not to the name.
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    Some(match authority.find(']') {
        // `[::1]:80` — the bracket closes the address, so the separator after it is the port. The
        // brackets stay: they are how a literal is spelled in a key.
        Some(end) => &authority[..=end],
        None => authority.split(':').next().unwrap_or(authority),
    })
}

/// Decide whether this response goes into the cache, and for how long.
///
/// The origin's `Cache-Control` wins inside the limits the location sets: `no-store`/`private`
/// are refused, `s-maxage` beats `max-age`, `no-cache`/`must-revalidate` store the entry but make
/// it expire immediately (so every reuse revalidates). A response carrying `Vary` is stored only
/// when the location keys on every field the origin names (`cache.vary`); otherwise the entry
/// would be handed to a client whose answer was supposed to differ. A request carrying
/// `Authorization` is never stored: the entry would be served to clients that never sent those
/// credentials. The two stale windows (`stale-while-revalidate`, `stale-if-error`) are stored with
/// the entry: the origin's number, or the location's when the origin gave none, and nothing at all
/// when an override in the response forbids serving it stale.
pub fn decide(
    policy: &CachePolicy,
    resp: &ResponseHeader,
    authorization_present: bool,
) -> RespCacheable {
    let uncacheable =
        |reason: &'static str| RespCacheable::Uncacheable(NoCacheReason::Custom(reason));

    if authorization_present {
        return uncacheable("authorization");
    }
    if !CACHEABLE_STATUS.contains(&resp.status) {
        return uncacheable("status");
    }
    if resp.headers.contains_key(http::header::VARY) {
        // The field names come from the response, in whatever spelling and however many lines the
        // origin chose; `*` means "something you cannot name", which no key can cover.
        let mut named: Vec<&str> = Vec::new();
        let mut unnamed = false;
        for value in resp.headers.get_all(http::header::VARY) {
            match value.to_str() {
                Ok(text) => {
                    for field in text.split(',') {
                        let field = field.trim();
                        if field == "*" {
                            unnamed = true;
                        } else if !field.is_empty() {
                            named.push(field);
                        }
                    }
                }
                // A `Vary` that is not even ASCII names no field this cache can match on.
                Err(_) => unnamed = true,
            }
        }
        if unnamed || !policy.covers_vary(&named) {
            return uncacheable("vary");
        }
    }

    let control = CacheControl::from_headers_named("cache-control", &resp.headers);
    if let Some(control) = &control {
        if control.no_store() {
            return uncacheable("no-store");
        }
        if control.private() {
            return uncacheable("private");
        }
    }

    // s-maxage is the shared-cache's own lifetime and outranks max-age for a proxy.
    let origin_ttl = control
        .as_ref()
        .and_then(|c| c.s_maxage().ok().flatten())
        .or_else(|| control.as_ref().and_then(|c| c.max_age().ok().flatten()))
        .map(|secs| Duration::from_secs(secs as u64));
    let must_revalidate = control
        .as_ref()
        .is_some_and(|c| c.no_cache() || c.must_revalidate());
    // RFC 9111 gives `Cache-Control` precedence, so `Expires` is only consulted when the origin
    // said nothing with `max-age`/`s-maxage`. It is not a bonus on top of `default_ttl`: a
    // response that carries only `Expires: <future>` has stated its own freshness and should be
    // stored that long even where the location set no default, and one whose `Expires` has passed
    // (or does not parse, which the RFC says to treat as already expired) has said it is stale —
    // honouring that beats assuming the location's default and serving it for an hour.
    let mut ttl = origin_ttl;
    if ttl.is_none() {
        if let Some(expires) = calculate_expires_header_time(resp) {
            let until = expires
                .duration_since(SystemTime::now())
                .unwrap_or(Duration::ZERO);
            if until.is_zero() && !must_revalidate {
                return uncacheable("expired");
            }
            ttl = Some(until);
        }
    }
    let ttl = match ttl.or(policy.default_ttl) {
        Some(ttl) => ttl,
        // `no-cache`/`must-revalidate` is the origin speaking *to* a cache: the response is
        // storable, it just has to be revalidated before it is reused. Storing it is what makes
        // that revalidation a 304 instead of a full fetch.
        None if must_revalidate && control.is_some() => Duration::ZERO,
        None => return RespCacheable::Uncacheable(NoCacheReason::OriginNotCache),
    };
    let fresh_for = if must_revalidate {
        Duration::ZERO
    } else {
        ttl.min(policy.max_ttl)
    };
    // RFC 9111 §4.2.4 lets an override in the stored response forbid serving it stale at all.
    // `must-revalidate` and `proxy-revalidate` demand a check with the origin, and serving a body
    // while refetching it -- or instead of refetching it, because the origin is failing -- is
    // exactly a reuse without that check. §5.2.2.9 adds `s-maxage`: a shared cache that was given
    // its own lifetime for this response is told not to use either extension.
    let stale_forbidden = control.as_ref().is_some_and(|c| {
        must_revalidate || c.proxy_revalidate() || c.s_maxage().ok().flatten().is_some()
    });
    // The two windows mean different things: `stale-while-revalidate` answers now and refetches in
    // the background because the origin is merely slow, `stale-if-error` answers only when the
    // origin is failing outright. Each takes the origin's number when it gave one and the
    // location's when it did not.
    let window = |named: fn(&CacheControl) -> Result<Option<u32>>, fallback: Duration| {
        if stale_forbidden {
            Duration::ZERO
        } else {
            control
                .as_ref()
                .and_then(|c| named(c).ok().flatten())
                .map(|secs| Duration::from_secs(secs as u64))
                .unwrap_or(fallback)
                .min(policy.max_ttl)
        }
    };
    let stale_while_revalidate = window(
        CacheControl::stale_while_revalidate,
        policy.stale_while_revalidate,
    );
    let stale_if_error = window(CacheControl::stale_if_error, policy.stale_if_error);

    let now = SystemTime::now();
    RespCacheable::Cacheable(CacheMeta::new(
        now + fresh_for,
        now,
        stale_while_revalidate.as_secs() as u32,
        stale_if_error.as_secs() as u32,
        strip_listed_headers(resp, control.as_ref()),
    ))
}

/// Take the headers `private="Set-Cookie"` / `no-cache="Set-Cookie"` name off the copy that goes
/// into the store, and off every client that is served from it afterwards.
///
/// Those two directives do not refuse the response, they name the fields that are only for this
/// one client — a `Set-Cookie` from a login flow, say. `private()` and `no_cache()` above only
/// answer for the valueless form, so without this the first client's cookie is replayed to every
/// other client for the whole TTL. pingora's own filter does the same stripping
/// (`CacheControl::strip_private_headers`), which is crate-private.
fn strip_listed_headers(resp: &ResponseHeader, control: Option<&CacheControl>) -> ResponseHeader {
    let mut stored = resp.clone();
    let Some(control) = control else {
        return stored;
    };
    for names in [
        control.private_field_names(),
        control.no_cache_field_names(),
    ]
    .into_iter()
    .flatten()
    {
        for name in names {
            if let Ok(name) = http::HeaderName::from_bytes(name) {
                stored.remove_header(&name);
            }
        }
    }
    stored
}

mod disk;

pub use disk::DiskCache;

/// What either backend answers for the rest of orbweb: the numbers the status view, the metrics and
/// a purge ask for, on top of pingora's own [`Storage`]. Separate from `Storage` because these are
/// orbweb's questions rather than pingora's, and because [`handle`] has to hand out one type for
/// whichever backend `server.cache.dir` asked for.
pub trait Store: Storage + Send + Sync {
    /// Bytes the store is holding: body bytes for the memory backend, file sizes for the disk one.
    fn bytes_held(&self) -> usize;
    /// The budget the store was created with.
    fn budget(&self) -> usize;
    /// How many responses are stored.
    fn entry_count(&self) -> usize;
    /// Drop every stored response whose key text `matches` accepts, reporting how many went and how
    /// many bytes came back.
    fn purge_matching(&self, matches: &(dyn Fn(&str) -> bool + Sync)) -> (usize, usize);
}

impl Store for MemoryCache {
    fn bytes_held(&self) -> usize {
        MemoryCache::bytes_held(self)
    }

    fn budget(&self) -> usize {
        MemoryCache::budget(self)
    }

    fn entry_count(&self) -> usize {
        MemoryCache::entry_count(self)
    }

    fn purge_matching(&self, matches: &(dyn Fn(&str) -> bool + Sync)) -> (usize, usize) {
        MemoryCache::purge_matching(self, matches)
    }
}

/// Map key: the hashed primary key plus the user tag, both derivable from a [`CacheKey`] and from
/// a [`pingora::cache::CacheEntryKey`], which is what `purge` is handed.
pub(crate) type MapKey = ([u8; 16], Box<str>);

pub(crate) fn map_key(key: &impl CacheHashKey) -> MapKey {
    (key.primary_bin(), key.user_tag().into())
}

/// One stored response. `pub(crate)` because the disk backend reads the same entries the index
/// holds; `body` is empty there, and the bytes live in the file the key names.
pub(crate) struct Entry {
    /// [`CacheMeta::serialize`]'s two halves, decoded again on every hit. `CacheMeta` is not
    /// `Clone`, so a store that hands the value to each reader has to keep the bytes and rebuild
    /// it — which is also what pingora's own disk backends keep.
    meta: (Vec<u8>, Vec<u8>),
    /// The unhashed cache key — `scheme://host/path?query`, as
    /// [`crate::proxy::Orbweb::cache_key_callback`] builds it. The map key is its hash, which
    /// cannot be turned back into a URL, and `POST /cache/purge` is asked for a URL.
    primary: Box<str>,
    body: Bytes,
    /// Both halves of the meta plus the body: what this entry actually costs the process.
    bytes: usize,
    /// Logical clock of the last access, for LRU eviction.
    used: AtomicU64,
}

/// The entry map plus the LRU index eviction reads.
///
/// Every mutation of `map` goes through one of `MemoryCache`'s methods, which is what keeps the
/// two in step: eviction pops the front of `lru`, so an entry whose last access never made it
/// into the index would be evicted while a fresher one stays.
struct Table {
    map: HashMap<MapKey, Arc<Entry>>,
    /// Last-access clock -> key. The clock comes from a counter that only increases, so each key
    /// holds one slot and the ordering is the LRU ordering.
    lru: BTreeMap<u64, MapKey>,
}

/// Bounded in-memory cache storage.
pub struct MemoryCache {
    entries: Mutex<Table>,
    held: AtomicUsize,
    budget: usize,
    /// Bodies larger than this are streamed to the client and not stored. It is process-wide
    /// because the size is only known once the body has been collected, by which time the
    /// decision is the store's, not the location's.
    max_object: usize,
    clock: AtomicU64,
}

impl MemoryCache {
    pub fn new(budget: usize, max_object: usize) -> Self {
        MemoryCache {
            entries: Mutex::new(Table {
                map: HashMap::new(),
                lru: BTreeMap::new(),
            }),
            held: AtomicUsize::new(0),
            budget: budget.max(1),
            max_object: max_object.max(1),
            clock: AtomicU64::new(0),
        }
    }

    /// Bytes currently held by stored responses.
    pub fn bytes_held(&self) -> usize {
        self.held.load(Ordering::Relaxed)
    }

    /// The byte budget this store was created with.
    pub fn budget(&self) -> usize {
        self.budget
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Store one response, dropping least-recently-used entries to make room. Returns the bytes
    /// the entry takes, or `0` when it was refused because it cannot fit the budget at all.
    fn put(&self, key: MapKey, primary: String, meta: (Vec<u8>, Vec<u8>), body: Bytes) -> usize {
        self.put_with(key, primary, meta, body, 0, &mut |_| {})
    }

    /// [`Self::put`] with the two things the disk backend needs: `extra`, the bytes this entry costs
    /// that are not in `meta`, `body` or `primary` (the frame around a stored file, and the body
    /// that lives in that file instead of in `body`), and `on_victim`, called for every key that
    /// eviction drops so the disk backend can delete the file behind it.
    pub(crate) fn put_with(
        &self,
        key: MapKey,
        primary: String,
        meta: (Vec<u8>, Vec<u8>),
        body: Bytes,
        extra: usize,
        on_victim: &mut dyn FnMut(&MapKey),
    ) -> usize {
        let bytes = meta.0.len() + meta.1.len() + body.len() + primary.len() + extra;
        if bytes > self.budget {
            // It could not live alongside anything else, and would be the first thing evicted.
            return 0;
        }
        let used = self.tick();
        let entry = Arc::new(Entry {
            meta,
            primary: primary.into_boxed_str(),
            body,
            bytes,
            used: AtomicU64::new(used),
        });
        let Ok(mut table) = self.entries.lock() else {
            return 0;
        };
        if let Some(previous) = table.map.remove(&key) {
            table.lru.remove(&previous.used.load(Ordering::Relaxed));
            self.held.fetch_sub(previous.bytes, Ordering::Relaxed);
        }
        // Evicting *before* the insert, rather than after, keeps the entry just written from being
        // the one dropped: a burst of misses cannot evict each other before any of them is
        // readable. The index makes that O(log n) per victim; rescanning the map for the coldest
        // entry was O(n) per victim, which at a full 256 MiB budget of kilobyte objects meant
        // millions of comparisons under this lock — and every reader queues behind it — for one
        // admission of a large object.
        while self.held.load(Ordering::Relaxed) + bytes > self.budget {
            let Some((_clock, coldest)) = table.lru.pop_first() else {
                break;
            };
            if let Some(entry) = table.map.remove(&coldest) {
                self.held.fetch_sub(entry.bytes, Ordering::Relaxed);
                on_victim(&coldest);
            }
        }
        table.map.insert(key.clone(), entry);
        table.lru.insert(used, key);
        self.held.fetch_add(bytes, Ordering::Relaxed);
        bytes
    }

    fn get(&self, key: &MapKey) -> Option<Arc<Entry>> {
        let mut table = self.entries.lock().ok()?;
        let entry = table.map.get(key).cloned()?;
        // A hit is what keeps an object out of eviction, so it has to move in the index too.
        let used = self.tick();
        let previous = entry.used.swap(used, Ordering::Relaxed);
        table.lru.remove(&previous);
        table.lru.insert(used, key.clone());
        Some(entry)
    }

    fn remove(&self, key: &MapKey) -> bool {
        let mut guard = match self.entries.lock() {
            Ok(guard) => guard,
            Err(_) => return false,
        };
        match guard.map.remove(key) {
            Some(entry) => {
                guard.lru.remove(&entry.used.load(Ordering::Relaxed));
                self.held.fetch_sub(entry.bytes, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    /// Drop every stored response whose key text `matches` accepts, reporting how many went and how
    /// many bytes came back.
    ///
    /// A scan, not a hash lookup: the map is keyed by the hash of that text, so asking "what did
    /// you store under `/img/logo.png`?" has to look at the strings. An admin purge runs once per
    /// deploy, not per request, and it holds the same lock every mutation does.
    ///
    /// The question has to be one the text can answer — this URL, this URL as a prefix, this host.
    /// Who is asking (a site, a tenant, a deploy) is decided by the caller, which is the only place
    /// that knows what a name means.
    pub fn purge_matching(&self, matches: impl Fn(&str) -> bool + Sync) -> (usize, usize) {
        self.purge_matching_with(&matches, &mut |_| {})
    }

    /// [`Self::purge_matching`] with a word for each key that went, so the disk backend can delete
    /// the file behind it.
    pub(crate) fn purge_matching_with(
        &self,
        matches: &(dyn Fn(&str) -> bool + Sync),
        on_victim: &mut dyn FnMut(&MapKey),
    ) -> (usize, usize) {
        let Ok(mut table) = self.entries.lock() else {
            return (0, 0);
        };
        let victims: Vec<MapKey> = table
            .map
            .iter()
            .filter(|(_, entry)| matches(&entry.primary))
            .map(|(key, _)| key.clone())
            .collect();
        let mut freed = 0;
        for key in &victims {
            if let Some(entry) = table.map.remove(key) {
                table.lru.remove(&entry.used.load(Ordering::Relaxed));
                freed += entry.bytes;
                self.held.fetch_sub(entry.bytes, Ordering::Relaxed);
                on_victim(key);
            }
        }
        (victims.len(), freed)
    }

    /// The entry for `key` without touching its LRU position: what a disk hit needs (its meta says
    /// where the body starts inside the file) and what `update_meta` needs, because a revalidation
    /// refreshes freshness rather than reading the body.
    pub(crate) fn peek(&self, key: &MapKey) -> Option<Arc<Entry>> {
        self.entries.lock().ok()?.map.get(key).cloned()
    }

    /// How many responses are stored, for the status view and for a purge that says what it did.
    pub fn entry_count(&self) -> usize {
        self.entries
            .lock()
            .map(|table| table.map.len())
            .unwrap_or(0)
    }

    /// Swap an entry's meta, keeping its body: how a revalidation records new freshness.
    fn replace_meta(&self, key: &MapKey, meta: &CacheMeta) -> bool {
        let meta = match meta.serialize() {
            Ok(meta) => meta,
            Err(e) => {
                log::error!("cannot store cache meta: {e}");
                return false;
            }
        };
        let mut guard = match self.entries.lock() {
            Ok(guard) => guard,
            Err(_) => return false,
        };
        match guard.map.get_mut(key) {
            Some(slot) => {
                // Readers may still hold the old entry, so this replaces it rather than mutating
                // in place; the body is shared, so the copy is a refcount bump.
                let previous = Arc::clone(slot);
                // Only the meta changed, so the new price is the old one with the meta swapped:
                // recounting from the parts would forget whatever the disk backend prices in
                // (`extra`), and the budget check in `put_with` would then evict late by exactly
                // the bytes the accounting lost.
                let old_meta = previous.meta.0.len() + previous.meta.1.len();
                let new_meta = meta.0.len() + meta.1.len();
                let bytes = previous.bytes - old_meta + new_meta;
                // Every writer of `held` holds the entries lock, so this read-modify-write cannot
                // race despite being three steps.
                let held = self.held.load(Ordering::Relaxed);
                self.held.store(
                    held.saturating_sub(previous.bytes) + bytes,
                    Ordering::Relaxed,
                );
                // The clock is carried over on purpose, so the LRU index keeps pointing at the
                // same slot: a revalidation refreshes freshness, it is not a read.
                *slot = Arc::new(Entry {
                    meta,
                    primary: previous.primary.clone(),
                    body: previous.body.clone(),
                    bytes,
                    used: AtomicU64::new(previous.used.load(Ordering::Relaxed)),
                });
                true
            }
            None => false,
        }
    }
}

/// The process-wide cache. pingora's [`Storage`] takes `&'static self`, and there is exactly one
/// budget to share, so the store is a static rather than something threaded through every service.
static GLOBAL: OnceLock<Box<dyn Store>> = OnceLock::new();

/// Create (or fetch) the process-wide cache. `max_bytes == 0` means caching is off, which is what
/// `server.cache` unset or `0` asks for; the response cache then stays disabled everywhere.
///
/// `dir` picks the backend: empty keeps bodies in memory, anything else is the directory they are
/// written under, created when missing. A directory that cannot be opened is an error rather than a
/// quiet fallback to memory: an operator who asked for a cache that survives a restart should not
/// silently get one that does not.
pub fn global(
    max_bytes: usize,
    max_object_bytes: usize,
    dir: &str,
) -> Result<Option<&'static dyn Store>, String> {
    if max_bytes == 0 {
        return Ok(None);
    }
    // The fallible part runs before the `OnceLock` is filled, so a call after a failure can still
    // try, and a filled one can never fail.
    let disk = if dir.trim().is_empty() {
        None
    } else {
        Some(DiskCache::open(
            Path::new(dir),
            max_bytes,
            max_object_bytes,
        )?)
    };
    Ok(Some(&**GLOBAL.get_or_init(|| {
        let store: Box<dyn Store> = match disk {
            Some(disk) => Box::new(disk),
            None => Box::new(MemoryCache::new(max_bytes, max_object_bytes)),
        };
        store
    })))
}

/// The cache-key lock, created once per process like the store.
///
/// Without it pingora never enters the serve-stale / background-refresh branch at all: both
/// `is_cache_lock_writer()` and `is_cache_lock_reader()` read a handle out of the lock context,
/// and `HttpCache::enable` leaves that context empty when no lock is passed. So the
/// `stale-while-revalidate` window computed in [`decide`] would be dead weight, and every request
/// that arrives the moment an entry expires would go to the origin instead of one refetching
/// while the rest wait for it.
pub fn lock() -> &'static CacheKeyLockImpl {
    static LOCK: OnceLock<&'static CacheKeyLockImpl> = OnceLock::new();
    *LOCK.get_or_init(|| {
        // The age timeout bounds how long one stalled writer can keep every other request for the
        // same key from filling it: longer than any upstream we expect to answer, short enough
        // that a wedged fetch does not pin the key for a minute.
        Box::leak(CacheLock::new_boxed(Duration::from_secs(30)))
    })
}

/// The live store, if one was created -- whichever backend `server.cache.dir` asked for.
pub fn handle() -> Option<&'static dyn Store> {
    GLOBAL.get().map(|store| &**store)
}

/// `X-Cache` for a proxied response: what the cache did for this request, in the vocabulary
/// operators already know from nginx's `X-Cache-Status`.
pub fn verdict(phase: &CachePhase) -> &'static str {
    match phase {
        CachePhase::Hit => "HIT",
        // The client got a body that had expired; a revalidation is running or was skipped.
        CachePhase::Stale | CachePhase::StaleUpdating => "STALE",
        // The entry was stale and the origin confirmed it with a 304.
        CachePhase::Revalidated => "REVALIDATED",
        // Everything else says the same thing in pingora's own words: the cache looked and served
        // nothing, so the origin's answer went out. That includes a response the origin made
        // uncacheable on the way back (`Disabled`), which nginx reports as MISS too.
        _ => "MISS",
    }
}

#[async_trait]
impl Storage for MemoryCache {
    async fn lookup(
        &'static self,
        key: &CacheKey,
        _trace: &SpanHandle,
    ) -> Result<Option<(CacheMeta, HitHandler)>> {
        let entry = match self.get(&map_key(key)) {
            Some(entry) => entry,
            None => return Ok(None),
        };
        let meta = match CacheMeta::deserialize(&entry.meta.0, &entry.meta.1) {
            Ok(meta) => meta,
            // We wrote these bytes ourselves, so this can only be an orbweb bug. A miss is the
            // survivable answer: the origin answers and the next response overwrites the entry.
            Err(e) => {
                log::error!("cannot read stored cache meta: {e}");
                return Ok(None);
            }
        };
        let weight = entry.bytes;
        let hit = Hit {
            body: entry.body.clone(),
            start: 0,
            end: entry.body.len(),
            weight,
        };
        Ok(Some((meta, Box::new(hit))))
    }

    async fn get_miss_handler(
        &'static self,
        key: &CacheKey,
        meta: &CacheMeta,
        _trace: &SpanHandle,
    ) -> Result<MissHandler> {
        // Serialised now, while the caller still holds the meta: `finish` only gets `self`.
        let meta = meta.serialize()?;
        Ok(Box::new(Miss {
            key: map_key(key),
            primary: String::from_utf8_lossy(key.primary_key()).into_owned(),
            meta,
            body: Vec::new(),
            too_big: false,
            store: self,
        }))
    }

    async fn purge(
        &'static self,
        target: PurgeTarget<'_>,
        _purge_type: PurgeType,
        _trace: &SpanHandle,
    ) -> Result<PurgeOutcome> {
        let key = match target {
            PurgeTarget::Active(key) => map_key(key),
            PurgeTarget::Exact(entry) => map_key(entry.key()),
        };
        if self.remove(&key) {
            Ok(PurgeOutcome::Purged(None))
        } else {
            Ok(PurgeOutcome::NotFound)
        }
    }

    async fn update_meta(
        &'static self,
        key: &CacheKey,
        meta: &CacheMeta,
        _trace: &SpanHandle,
    ) -> Result<bool> {
        Ok(self.replace_meta(&map_key(key), meta))
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

/// Reads one stored body, with the range seeking pingora needs to answer `Range` from cache.
struct Hit {
    body: Bytes,
    start: usize,
    end: usize,
    weight: usize,
}

#[async_trait]
impl HandleHit for Hit {
    async fn read_body(&mut self) -> Result<Option<Bytes>> {
        if self.start >= self.end {
            return Ok(None);
        }
        let stop = (self.start + READ_CHUNK).min(self.end);
        let chunk = self.body.slice(self.start..stop);
        self.start = stop;
        Ok(Some(chunk))
    }

    async fn finish(
        self: Box<Self>,
        _storage: &'static (dyn Storage + Sync),
        _key: &CacheKey,
        _trace: &SpanHandle,
    ) -> Result<()> {
        Ok(())
    }

    fn can_seek(&self) -> bool {
        true
    }

    fn seek(&mut self, start: usize, end: Option<usize>) -> Result<()> {
        self.start = start.min(self.body.len());
        self.end = end
            .map(|end| end.min(self.body.len()))
            .unwrap_or(self.body.len());
        if self.end < self.start {
            self.end = self.start;
        }
        Ok(())
    }

    fn get_eviction_weight(&self) -> usize {
        self.weight
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }

    fn as_any_mut(&mut self) -> &mut (dyn Any + Send + Sync) {
        self
    }
}

/// Collects one response body; nothing is visible to readers until `finish` runs.
struct Miss {
    key: MapKey,
    /// The key before hashing, kept so `POST /cache/purge` can find this entry by URL.
    primary: String,
    meta: (Vec<u8>, Vec<u8>),
    body: Vec<u8>,
    /// Set once the body has passed `max_object`: the rest is dropped instead of copied.
    too_big: bool,
    store: &'static MemoryCache,
}

#[async_trait]
impl HandleMiss for Miss {
    async fn write_body(&mut self, data: Bytes, _eof: bool) -> Result<()> {
        // The size cap is checked here as well as in `finish`, because the body arrives chunk by
        // chunk: a 200 MB response would otherwise be copied into this `Vec` in full — and the
        // growth alone can double that — before anything notices it cannot be stored. The client
        // is being streamed to from upstream at the same time, so past the cap this buffer is
        // pure overhead; drop it and stop collecting.
        if self.too_big {
            return Ok(());
        }
        if self.body.len() + data.len() > self.store.max_object {
            self.body = Vec::new();
            self.too_big = true;
            return Ok(());
        }
        self.body.extend_from_slice(&data);
        Ok(())
    }

    async fn finish(self: Box<Self>) -> Result<MissFinishType> {
        if self.too_big {
            // Too big to hold for later readers; the client already has every byte. `Created(0)`
            // is how this trait says "nothing was admitted": there is no `Discarded` variant, and
            // a zero size keeps the cache layer's own accounting honest.
            return Ok(MissFinishType::Created(0));
        }
        // `From<Vec<u8>>` keeps the `Vec`'s capacity, and doubling growth can leave up to twice
        // the body's length allocated. `held` is the number the byte budget is enforced against,
        // so it has to describe what the process actually keeps.
        let mut body = self.body;
        body.shrink_to_fit();
        // `0` is the store's own refusal (over the byte budget): nothing was admitted, which is
        // also what `Created(0)` tells the cache layer.
        let stored = self
            .store
            .put(self.key, self.primary, self.meta, Bytes::from(body));
        Ok(MissFinishType::Created(stored))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pingora::cache::key::CacheKey;

    fn response(status: u16, headers: &[(&str, &str)]) -> ResponseHeader {
        let mut header = ResponseHeader::build(status, Some(headers.len())).expect("valid status");
        for (name, value) in headers {
            header
                .append_header(name.to_string(), value.to_string())
                .expect("valid header");
        }
        header
    }

    fn decide_with(policy: &CachePolicy, resp: &ResponseHeader) -> RespCacheable {
        decide(policy, resp, false)
    }

    fn named(names: &[&str]) -> Vec<http::HeaderName> {
        names
            .iter()
            .map(|n| http::HeaderName::from_lowercase(n.as_bytes()).expect("a header name"))
            .collect()
    }

    fn request_headers(pairs: &[(&str, &str)]) -> http::HeaderMap {
        let mut map = http::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                http::HeaderName::from_lowercase(name.as_bytes()).expect("a header name"),
                http::HeaderValue::from_str(value).expect("a header value"),
            );
        }
        map
    }

    #[test]
    fn a_varying_response_is_stored_only_when_the_key_covers_every_field() {
        let fresh = &[("cache-control", "max-age=60")];
        let by_origin = CachePolicy {
            vary: named(&["origin"]),
            ..CachePolicy::default()
        };
        let mut with_vary = vec![("vary", "Origin")];
        with_vary.extend_from_slice(fresh);
        assert!(
            decide_with(&by_origin, &response(200, &with_vary)).is_cacheable(),
            "the origin varies by `Origin` and the key carries `Origin`"
        );

        let mut lower = vec![("vary", "origin")];
        lower.extend_from_slice(fresh);
        assert!(
            decide_with(&by_origin, &response(200, &lower)).is_cacheable(),
            "the field name is matched case-insensitively"
        );

        let mut two_lines = vec![("vary", "origin"), ("vary", "Origin")];
        two_lines.extend_from_slice(fresh);
        assert!(
            decide_with(&by_origin, &response(200, &two_lines)).is_cacheable(),
            "`Vary` may be split over lines"
        );

        let mut one_more = vec![("vary", "Origin, Accept-Encoding")];
        one_more.extend_from_slice(fresh);
        assert!(
            !decide_with(&by_origin, &response(200, &one_more)).is_cacheable(),
            "one field the key does not carry is enough to make the entry someone else's answer"
        );

        for spelling in ["*", "Origin, *"] {
            let mut star = vec![("vary", spelling)];
            star.extend_from_slice(fresh);
            assert!(
                !decide_with(&by_origin, &response(200, &star)).is_cacheable(),
                "`Vary: {spelling}` names a field no key can hold"
            );
        }

        let mut empty = vec![("vary", "")];
        empty.extend_from_slice(fresh);
        assert!(
            !decide_with(&by_origin, &response(200, &empty)).is_cacheable(),
            "an empty `Vary` is a malformed answer, not a promise of invariance"
        );

        let unconfigured = CachePolicy::default();
        assert!(
            !decide_with(&unconfigured, &response(200, &with_vary)).is_cacheable(),
            "a location that keys on nothing still refuses a varying response"
        );
    }

    #[test]
    fn the_variant_key_tells_apart_the_requests_the_origin_varies_by() {
        let vary = named(&["origin", "accept-language"]);
        let a = request_headers(&[("origin", "https://a.test"), ("accept-language", "en")]);
        let b = request_headers(&[("origin", "https://b.test"), ("accept-language", "en")]);
        let no_language = request_headers(&[("origin", "https://a.test")]);
        let empty_language =
            request_headers(&[("origin", "https://a.test"), ("accept-language", "")]);
        assert_ne!(
            variant_key(&a, &vary),
            variant_key(&b, &vary),
            "two origins are two entries"
        );
        assert_eq!(
            variant_key(&a, &vary),
            variant_key(
                &request_headers(&[("origin", "https://a.test"), ("accept-language", "en")]),
                &vary
            ),
            "the same request shape lands on the same entry every time"
        );
        assert_ne!(
            variant_key(&no_language, &vary),
            variant_key(&empty_language, &vary),
            "an absent header is its own dimension value, not the empty string"
        );
        // Each dimension writes its own name, and the separator is a control character a valid
        // header value cannot contain, so no value can impersonate the dimension after it.
        let folded = request_headers(&[
            ("origin", "https://a.test;accept-language=en"),
            ("accept-language", ""),
        ]);
        assert_ne!(
            variant_key(&folded, &vary),
            variant_key(&a, &vary),
            "a header value cannot impersonate the dimension after it"
        );
        assert!(
            variant_key(&a, &[]).is_empty(),
            "a location that keys on nothing keeps the plain key it always had"
        );
    }

    /// An HTTP date `offset_secs` from now, negative for the past. The `GMT` spelling is not
    /// cosmetic: `httpdate` only parses the three formats RFC 7231 allows, so the `+0000` that
    /// `to_rfc2822` emits would read as an invalid — that is, already expired — header.
    fn http_date(offset_secs: i64) -> String {
        let now = SystemTime::now();
        let when = if offset_secs < 0 {
            now - Duration::from_secs((-offset_secs) as u64)
        } else {
            now + Duration::from_secs(offset_secs as u64)
        };
        chrono::DateTime::<chrono::Utc>::from(when)
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string()
    }

    fn meta_of(cached: RespCacheable) -> CacheMeta {
        match cached {
            RespCacheable::Cacheable(meta) => meta,
            RespCacheable::Uncacheable(reason) => {
                panic!("expected a cacheable response, got {reason:?}")
            }
        }
    }

    fn fresh_seconds(cached: &RespCacheable) -> u64 {
        match cached {
            RespCacheable::Cacheable(meta) => meta
                .fresh_until()
                .duration_since(SystemTime::now())
                .map(|d| d.as_secs())
                .unwrap_or(0),
            RespCacheable::Uncacheable(_) => panic!("expected a cacheable response"),
        }
    }

    #[test]
    fn origin_freshness_is_respected_within_the_ceiling() {
        let policy = CachePolicy {
            max_ttl: Duration::from_secs(60),
            ..Default::default()
        };
        let max_age = decide_with(&policy, &response(200, &[("cache-control", "max-age=30")]));
        assert!(max_age.is_cacheable());

        let clamped = fresh_seconds(&decide_with(
            &policy,
            &response(200, &[("cache-control", "max-age=86400")]),
        ));
        assert!(
            clamped <= 60,
            "max-age must be clamped to max_ttl, got {clamped}"
        );

        // s-maxage is the shared cache's own lifetime and wins over max-age.
        let shared = fresh_seconds(&decide_with(
            &policy,
            &response(200, &[("cache-control", "max-age=5, s-maxage=42")]),
        ));
        assert!(
            (35..=42).contains(&shared),
            "s-maxage should win, got {shared}"
        );
    }

    /// `private="Set-Cookie"` and `no-cache="Set-Cookie"` do not refuse the response, they name
    /// the fields that belong to one client only. Storing them would hand the first client's
    /// session cookie to everyone else for the whole TTL.
    #[test]
    fn a_field_listed_by_private_or_no_cache_is_not_stored() {
        let policy = CachePolicy::default();
        let listed = meta_of(decide_with(
            &policy,
            &response(
                200,
                &[
                    (
                        "cache-control",
                        "public, s-maxage=60, no-cache=\"Set-Cookie\"",
                    ),
                    ("set-cookie", "session=first-client"),
                    ("x-keep", "shared"),
                ],
            ),
        ));
        assert!(
            !listed.response_header().headers.contains_key("set-cookie"),
            "the listed header must not reach the store: {:?}",
            listed.response_header().headers
        );
        assert!(
            listed.response_header().headers.contains_key("x-keep"),
            "and only that header goes"
        );

        let private = meta_of(decide_with(
            &policy,
            &response(
                200,
                &[
                    ("cache-control", "max-age=60, private=\"Set-Cookie\""),
                    ("set-cookie", "session=first-client"),
                ],
            ),
        ));
        assert!(!private.response_header().headers.contains_key("set-cookie"));

        // The valueless forms still refuse the whole response, as before.
        assert!(
            !decide_with(&policy, &response(200, &[("cache-control", "private")])).is_cacheable()
        );
    }

    #[test]
    fn origin_refusals_are_honoured() {
        let policy = CachePolicy {
            default_ttl: Some(Duration::from_secs(10)),
            ..Default::default()
        };
        for directive in ["no-store", "private", "no-store, max-age=60"] {
            let verdict = decide_with(&policy, &response(200, &[("cache-control", directive)]));
            assert!(!verdict.is_cacheable(), "`{directive}` must not be stored");
        }
        // A `Vary` cannot be honoured without variance keys, so the entry could be served to a
        // client that would have got a different body.
        assert!(
            !decide_with(&policy, &response(200, &[("vary", "Accept-Encoding")])).is_cacheable()
        );
        // Nothing says the response is fresh, and the location set no default.
        let strict = CachePolicy::default();
        assert!(!decide_with(&strict, &response(200, &[])).is_cacheable());
        assert!(decide_with(&policy, &response(200, &[])).is_cacheable());
    }

    /// `no-cache` keeps the entry but makes every reuse revalidate; the body still saves a
    /// transfer when the origin answers 304.
    #[test]
    fn must_revalidate_is_stored_but_not_fresh() {
        let policy = CachePolicy::default();
        for directive in ["no-cache", "max-age=600, must-revalidate"] {
            let verdict = decide_with(&policy, &response(200, &[("cache-control", directive)]));
            assert!(
                verdict.is_cacheable(),
                "`{directive}` should still be stored"
            );
            assert_eq!(
                fresh_seconds(&verdict),
                0,
                "`{directive}` must expire at once"
            );
        }
    }

    #[test]
    fn statuses_and_credentials_are_excluded() {
        let policy = CachePolicy {
            default_ttl: Some(Duration::from_secs(10)),
            ..Default::default()
        };
        assert!(!decide_with(&policy, &response(500, &[])).is_cacheable());
        assert!(!decide_with(&policy, &response(206, &[])).is_cacheable());
        assert!(!decide(&policy, &response(200, &[]), true).is_cacheable());
    }

    /// The store itself: put, read back, range-seek, swap meta, and let the byte budget evict the
    /// least recently used entry. `Storage`'s own methods need a `SpanHandle`, which the no-trace
    /// build does not let out of its crate, so these are the same code paths through the inherent
    /// API; the pingora-facing path is covered by the end-to-end test.
    #[test]
    fn store_round_trip_and_eviction() {
        let store = MemoryCache::new(2_048, 1_024);
        let key = map_key(&CacheKey::new(b"https://a.test/one".to_vec(), ""));
        let meta = CacheMeta::new(
            SystemTime::now() + Duration::from_secs(60),
            SystemTime::now(),
            0,
            0,
            response(200, &[("cache-control", "max-age=60")]),
        );

        let stored = store.put(
            key.clone(),
            "https://a.test/round-trip".to_string(),
            meta.serialize().expect("serialisable meta"),
            Bytes::from_static(b"hello world"),
        );
        assert!(stored > 11, "the meta must be counted too, got {stored}");
        assert!(store.bytes_held() >= stored);

        let entry = store.get(&key).expect("the entry reads back");
        assert_eq!(entry.body, Bytes::from_static(b"hello world"));
        let meta = CacheMeta::deserialize(&entry.meta.0, &entry.meta.1).expect("meta reads back");
        assert_eq!(meta.response_header().status, StatusCode::OK);
        assert!(
            store
                .get(&map_key(&CacheKey::new(
                    b"https://a.test/missing".to_vec(),
                    ""
                )))
                .is_none()
        );

        // A range read is what `HandleHit::seek` does to this same body.
        let mut hit = Hit {
            body: entry.body.clone(),
            start: 0,
            end: entry.body.len(),
            weight: entry.bytes,
        };
        hit.seek(6, None).expect("seek");
        assert_eq!(hit.end, 11);
        assert_eq!(
            hit.body.slice(hit.start..hit.end),
            Bytes::from_static(b"world")
        );
        hit.seek(4, Some(3)).expect("clamped seek");
        assert_eq!(hit.start, hit.end);

        // A revalidation replaces the meta of an entry that is already there; the key and the body
        // are carried over into the replacement, so it costs exactly what it cost before. Pricing
        // it without the key would report the store as smaller than it is, and the budget check in
        // `put` would evict late by every byte the accounting lost.
        let held_before = store.bytes_held();
        assert!(store.replace_meta(&key, &meta));
        assert_eq!(
            store.bytes_held(),
            held_before,
            "a revalidation re-prices the same bytes, it does not shrink them"
        );
        assert!(!store.replace_meta(
            &map_key(&CacheKey::new(b"https://a.test/other".to_vec(), "")),
            &meta
        ));

        // Over the budget: the entry not touched most recently goes, the read one stays.
        let cold = map_key(&CacheKey::new(b"https://a.test/cold".to_vec(), ""));
        let meta_bytes = || meta.serialize().expect("serialisable meta");
        store.put(
            cold.clone(),
            "https://a.test/cold".to_string(),
            meta_bytes(),
            Bytes::from(vec![b'x'; 400]),
        );
        assert!(store.get(&cold).is_some());
        store.get(&key); // touch, so `cold` is now the least recently used
        store.put(
            map_key(&CacheKey::new(b"https://a.test/hot".to_vec(), "")),
            "https://a.test/hot".to_string(),
            meta_bytes(),
            Bytes::from(vec![b'y'; 1_500]),
        );
        assert!(
            store.bytes_held() <= 2_048,
            "the budget must be honoured, got {}",
            store.bytes_held()
        );
        assert!(store.get(&key).is_some(), "the touched entry must survive");
        assert!(store.get(&cold).is_none(), "the cold entry must be evicted");

        assert!(store.remove(&key));
        assert!(!store.remove(&key));
        assert!(
            store.bytes_held() > 0,
            "the entries still held must be counted"
        );
    }

    /// An object that cannot fit the whole budget is refused rather than stored and immediately
    /// evicted, which would leave the cache holding nothing but that one entry.
    #[test]
    fn an_oversized_object_is_refused_and_the_store_survives() {
        let store = MemoryCache::new(64, 4_096);
        let meta = CacheMeta::new(
            SystemTime::now() + Duration::from_secs(60),
            SystemTime::now(),
            0,
            0,
            response(200, &[("cache-control", "max-age=60")]),
        );
        let refused = store.put(
            map_key(&CacheKey::new(b"https://a.test/big".to_vec(), "")),
            "https://a.test/big".to_string(),
            meta.serialize().expect("serialisable meta"),
            Bytes::from(vec![b'z'; 5_000]),
        );
        assert_eq!(refused, 0, "an entry over the budget is not admitted");
        assert_eq!(store.bytes_held(), 0, "a refused entry must not be counted");
    }

    /// `Expires` on its own is freshness information. RFC 9111 lets it decide when the origin sent
    /// no `Cache-Control`, so a location with no `default_ttl` must still store the response —
    /// otherwise `Expires: <future>` from the origin would mean "never cacheable here".
    #[test]
    fn expires_alone_decides_freshness() {
        let policy = CachePolicy::default(); // no `default_ttl`: the origin has to say something
        let future = http_date(120);
        let cached = decide_with(&policy, &response(200, &[("expires", &future)]));
        assert!(cached.is_cacheable(), "a future `Expires` is freshness");
        let secs = fresh_seconds(&cached);
        assert!(
            (60..=120).contains(&secs),
            "should live about two minutes, got {secs}"
        );
    }

    /// A past or unparseable `Expires` says "already stale" — RFC 9111 §4.2.1 says to treat an
    /// invalid one as expired — and that must not be papered over by the location's
    /// `default_ttl`, which would serve a response the origin already retired for an hour.
    #[test]
    fn a_past_or_unparseable_expires_is_not_stored() {
        let policy = CachePolicy {
            default_ttl: Some(Duration::from_secs(3_600)),
            ..Default::default()
        };
        let past = http_date(-30);
        assert!(
            !decide_with(&policy, &response(200, &[("expires", &past)])).is_cacheable(),
            "an `Expires` in the past is not freshness"
        );
        assert!(
            !decide_with(&policy, &response(200, &[("expires", "not a date")])).is_cacheable(),
            "an unparseable `Expires` counts as expired"
        );
        // `Cache-Control` still wins when both are present.
        assert!(
            decide_with(
                &policy,
                &response(200, &[("cache-control", "max-age=60"), ("expires", &past)])
            )
            .is_cacheable(),
            "max-age outranks a past Expires"
        );
    }

    /// Serving an entry stale-while-revalidating *is* reusing it without checking with the origin,
    /// which is exactly what `must-revalidate` forbids (RFC 9111 §4.2.4).
    #[test]
    fn must_revalidate_closes_the_stale_window() {
        let policy = CachePolicy::default();
        let meta = meta_of(decide_with(
            &policy,
            &response(
                200,
                &[(
                    "cache-control",
                    "max-age=60, must-revalidate, stale-while-revalidate=30",
                )],
            ),
        ));
        assert_eq!(
            meta.stale_while_revalidate_sec(),
            0,
            "must-revalidate has to win over stale-while-revalidate"
        );
        assert!(
            meta.fresh_until() <= SystemTime::now(),
            "and the entry is stored already expired"
        );

        let meta = meta_of(decide_with(
            &policy,
            &response(
                200,
                &[("cache-control", "max-age=60, stale-while-revalidate=30")],
            ),
        ));
        assert_eq!(
            meta.stale_while_revalidate_sec(),
            30,
            "without must-revalidate the origin's window is kept"
        );
    }

    /// `stale-if-error` is the other half of RFC 5861: the origin is failing rather than slow, and
    /// the number stored in the meta is what decides whether the client gets the old body or the
    /// error.
    #[test]
    fn stale_if_error_comes_from_the_origin_or_from_the_location() {
        let meta = meta_of(decide_with(
            &CachePolicy::default(),
            &response(200, &[("cache-control", "max-age=60, stale-if-error=120")]),
        ));
        assert_eq!(
            meta.stale_if_error_sec(),
            120,
            "the origin's number is kept"
        );
        assert_eq!(
            meta.stale_while_revalidate_sec(),
            0,
            "and it does not open the other window on its own"
        );

        let by_location = CachePolicy {
            stale_if_error: Duration::from_secs(300),
            ..CachePolicy::default()
        };
        let meta = meta_of(decide_with(
            &by_location,
            &response(200, &[("cache-control", "max-age=60")]),
        ));
        assert_eq!(
            meta.stale_if_error_sec(),
            300,
            "the location fills in when the origin says nothing"
        );
        let meta = meta_of(decide_with(
            &by_location,
            &response(200, &[("cache-control", "max-age=60, stale-if-error=30")]),
        ));
        assert_eq!(
            meta.stale_if_error_sec(),
            30,
            "the origin's smaller number wins over the location's"
        );

        let bounded = CachePolicy {
            stale_if_error: Duration::from_secs(7200),
            max_ttl: Duration::from_secs(600),
            ..CachePolicy::default()
        };
        let meta = meta_of(decide_with(
            &bounded,
            &response(200, &[("cache-control", "max-age=60, stale-if-error=3600")]),
        ));
        assert_eq!(
            meta.stale_if_error_sec(),
            600,
            "an entry is never older than `max_ttl`, so neither number outranks it"
        );
    }

    /// RFC 9111 §4.2.4 lets an override in the stored response forbid serving it stale at all, and
    /// §5.2.2.9 tells a shared cache given `s-maxage` not to use either extension.
    #[test]
    fn an_override_closes_both_stale_windows() {
        let by_location = CachePolicy {
            stale_while_revalidate: Duration::from_secs(60),
            stale_if_error: Duration::from_secs(60),
            ..CachePolicy::default()
        };
        for control in [
            "max-age=60, must-revalidate",
            "max-age=60, proxy-revalidate",
            "s-maxage=60",
        ] {
            let meta = meta_of(decide_with(
                &by_location,
                &response(200, &[("cache-control", control)]),
            ));
            assert_eq!(
                meta.stale_while_revalidate_sec(),
                0,
                "`{control}` closes the revalidation window"
            );
            assert_eq!(
                meta.stale_if_error_sec(),
                0,
                "`{control}` closes the error window"
            );
        }
        // The origin's own numbers do not survive the override either.
        let meta = meta_of(decide_with(
            &CachePolicy::default(),
            &response(
                200,
                &[(
                    "cache-control",
                    "max-age=60, s-maxage=120, stale-if-error=300",
                )],
            ),
        ));
        assert_eq!(
            meta.stale_if_error_sec(),
            0,
            "`s-maxage` forbids the extension for a shared cache"
        );
    }

    /// One admission can need several victims, and they have to go in LRU order: the index is the
    /// only thing that says which entry is coldest, so an entry whose last read never reached the
    /// index would be evicted while a stale one stays.
    #[test]
    fn one_admission_evicts_in_lru_order() {
        // Empty meta, so an entry's `bytes` is exactly its body and the arithmetic below is exact.
        let meta = || (Vec::new(), Vec::new());
        let key = |name: &str| map_key(&CacheKey::new(name.as_bytes().to_vec(), ""));
        let store = MemoryCache::new(500, 400);
        for name in ["a", "b", "c", "d"] {
            assert!(
                store.put(
                    key(name),
                    String::new(),
                    meta(),
                    Bytes::from(vec![b'x'; 100])
                ) > 0
            );
        }
        assert_eq!(store.bytes_held(), 400);
        store.get(&key("a")); // `b` is now the least recently used
        store.put(
            key("big"),
            String::new(),
            meta(),
            Bytes::from(vec![b'z'; 300]),
        );
        assert!(store.bytes_held() <= 500, "the budget must be honoured");
        assert!(
            store.get(&key("b")).is_none(),
            "the coldest entry goes first"
        );
        assert!(store.get(&key("c")).is_none(), "and the next one after it");
        assert!(
            store.get(&key("a")).is_some(),
            "a read entry outlives an unread one"
        );
        assert!(store.get(&key("d")).is_some(), "the newest stays");
        assert!(
            store.get(&key("big")).is_some(),
            "the new entry is readable"
        );
    }

    /// A purge finds entries by the URL they were stored under, not by the hash they are keyed
    /// by: an operator says "this deploy changed everything under `/img/`", not a 128-bit digest.
    #[test]
    fn purge_takes_entries_by_url_or_prefix() {
        let store = MemoryCache::new(4_096, 1_024);
        let meta = || (Vec::new(), Vec::new());
        let key = |url: &str| map_key(&CacheKey::new(url.as_bytes().to_vec(), ""));
        for url in [
            "https://a.test/img/logo.png",
            "https://a.test/img/logo@2x.png",
            "https://a.test/index.html",
            "https://b.test/img/logo.png",
        ] {
            assert!(
                store.put(
                    key(url),
                    url.to_string(),
                    meta(),
                    Bytes::from(vec![b'x'; 100])
                ) > 0
            );
        }
        assert_eq!(store.entry_count(), 4);

        let (count, freed) = store.purge_matching(|u| u == "https://a.test/img/logo.png");
        assert_eq!(
            count, 1,
            "the exact key only: not the sibling under the same directory, not the other host"
        );
        assert!(freed >= 100 + "https://a.test/img/logo.png".len());
        assert!(store.get(&key("https://a.test/img/logo@2x.png")).is_some());
        assert!(store.get(&key("https://b.test/img/logo.png")).is_some());

        let (count, _) = store.purge_matching(|u| u.starts_with("https://a.test/img/"));
        assert_eq!(count, 1, "the prefix takes what is left under it");
        assert_eq!(store.entry_count(), 2);

        let (count, freed) = store.purge_matching(|u| u.starts_with("https://a.test/"));
        assert_eq!(count, 1, "and reaches the entry that was not under /img/");
        assert_eq!(freed, 100 + "https://a.test/index.html".len());
        assert_eq!(
            store.bytes_held(),
            100 + "https://b.test/img/logo.png".len(),
            "the budget accounting follows the purge"
        );

        assert_eq!(
            store.purge_matching(|u| u == "https://a.test/never-stored"),
            (0, 0),
            "purging something that is not there says so"
        );
    }

    #[test]
    fn a_stored_key_says_which_host_it_was_asked_for() {
        for (url, host) in [
            ("https://a.test/img/logo.png", Some("a.test")),
            ("http://a.test", Some("a.test")),
            ("https://a.test:8443/", Some("a.test")),
            ("https://a.test/x?h=other.test", Some("a.test")),
            ("https://a.test/x#h=other.test", Some("a.test")),
            ("https://user:pass@a.test/x", Some("a.test")),
            ("https://[::1]:18080/x", Some("[::1]")),
            ("https://A.test/x", Some("A.test")),
            ("a.test/x", None),
            ("https:///no-host", None),
            ("", None),
        ] {
            assert_eq!(url_host(url), host, "{url}");
        }
    }

    /// A purge by site is a host question the store can answer and a name question only the
    /// routing table can: the two halves have to line up on the same spelling.
    #[test]
    fn a_purge_can_be_asked_for_one_host_of_many() {
        let store = MemoryCache::new(4_096, 1_024);
        let meta = || (Vec::new(), Vec::new());
        let key = |url: &str| map_key(&CacheKey::new(url.as_bytes().to_vec(), ""));
        for url in [
            "https://a.test/index.html",
            "https://a.test:8443/img/logo.png",
            "https://www.a.test/index.html",
            "https://b.test/index.html",
            "https://[::1]:18080/index.html",
        ] {
            store.put(
                key(url),
                url.to_string(),
                meta(),
                Bytes::from(vec![b'x'; 10]),
            );
        }
        let (count, _) = store.purge_matching(|u| url_host(u) == Some("a.test"));
        assert_eq!(
            count, 2,
            "the same host with and without the port is one host; `www.a.test` is another"
        );
        assert_eq!(
            store.purge_matching(|u| url_host(u) == Some("::1")).0,
            0,
            "the brackets are part of the spelling a key carries"
        );
        assert_eq!(store.entry_count(), 3);
    }

    /// The miss path stops buffering as soon as a body passes `max_object_size`.
    /// The miss path stops buffering as soon as a body passes `max_object_size`. The client is
    /// being streamed to from upstream either way, so a body collected past the cap is memory
    /// spent only to be thrown away at `finish` — the one way the object cap could still cost the
    /// process its whole RSS headroom.
    #[tokio::test]
    async fn an_oversized_body_stops_being_buffered() {
        let store: &'static MemoryCache = Box::leak(Box::new(MemoryCache::new(4_096, 64)));
        let mut miss = Box::new(Miss {
            key: map_key(&CacheKey::new(b"https://a.test/big".to_vec(), "")),
            primary: "https://a.test/big".to_string(),
            meta: (Vec::new(), Vec::new()),
            body: Vec::new(),
            too_big: false,
            store,
        });
        miss.write_body(Bytes::from(vec![b'a'; 40]), false)
            .await
            .expect("under the cap");
        assert_eq!(miss.body.len(), 40, "under the cap the body is collected");
        miss.write_body(Bytes::from(vec![b'a'; 40]), false)
            .await
            .expect("crossing the cap");
        assert!(
            miss.too_big,
            "the chunk that crosses the cap is where it is noticed"
        );
        assert!(miss.body.is_empty(), "the buffer is dropped, not kept");
        miss.write_body(Bytes::from(vec![b'a'; 4_000]), true)
            .await
            .expect("the rest of the body");
        assert!(miss.body.is_empty(), "nothing is collected after the cap");
        let admitted = miss.finish().await.expect("finish");
        assert!(
            matches!(admitted, MissFinishType::Created(0)),
            "an oversized body must report that nothing was admitted"
        );
        assert_eq!(store.bytes_held(), 0, "and it must not be counted");
    }

    #[test]
    fn the_compressed_variant_is_a_dimension_of_its_own() {
        let gzip_only = Codings {
            gzip: Some(6),
            ..Default::default()
        };
        let every = Codings {
            br: Some(4),
            zstd: Some(3),
            gzip: Some(6),
        };
        let headers = |ae: &str| request_headers(&[("accept-encoding", ae)]);
        let class = |ae: &str, codings: Codings| encoding_class(&headers(ae), codings);
        // A location that does not compress adds nothing to the key: its stored bytes are the
        // response, whoever asked for it, and the `Vary` gate then refuses anything that says it
        // varies by encoding at all.
        assert_eq!(class("gzip", Codings::default()), None);
        assert_eq!(class("zstd, br, gzip", Codings::default()), None);
        assert_eq!(class("gzip", gzip_only), Some("gzip".to_string()));
        // The client's order is a capability list, not a preference -- every browser writes `gzip`
        // first whatever it would rather have -- so it does not split the shelf. Which of the
        // accepted codings the body uses is `Codings::produced`'s business, not the key's.
        assert_eq!(
            class("gzip, br", every),
            class("br, gzip", every),
            "one set of codings is one shelf"
        );
        // What does split it is a coding one of two clients cannot decode. The entry a backend
        // filled for `br, gzip` holds whichever of the two the backend preferred; the client that
        // named only `br` must not be handed the gzip one on a hit.
        assert_ne!(
            class("br", every),
            class("br, gzip", every),
            "a body chosen for a wider set is not this client's answer"
        );
        assert_eq!(
            class("gzip, deflate, br, zstd", every),
            Some("br+deflate+gzip+zstd".to_string()),
            "what a browser actually sends -- one shelf for the whole population"
        );
        assert_eq!(
            class("br, gzip", gzip_only),
            Some("br+gzip".to_string()),
            "the coding this location cannot produce still belongs to the client's set: the \
             backend answers it with bytes of its own"
        );
        // Codings orbweb has no encoder for are the backend's to answer, and they keep the shelf
        // apart all the same. q-values are ignored exactly as the compressor ignores them.
        assert_eq!(class("dcb", every), Some("dcb".to_string()));
        assert_eq!(class("dcz;q=0.9", every), Some("dcz".to_string()));
        assert_eq!(
            class("deflate, gzip;q=1.0", gzip_only),
            Some("deflate+gzip".to_string())
        );
        assert_ne!(
            class("zstd, br, gzip", gzip_only),
            class("identity", gzip_only),
            "a zstd answer must not be the answer for a client that named only `identity`"
        );
        // "anything" is one shelf: no header, an empty one, and anything with `*` in it all mean a
        // client that will take whatever comes back.
        for ae in ["*", "", "gzip, *"] {
            assert_eq!(
                class(ae, every),
                Some("any".to_string()),
                "`{ae}` accepts anything"
            );
        }
        assert_eq!(
            class("compress", every),
            Some("compress".to_string()),
            "`compress` is a coding the backend may answer with, not a blank cheque"
        );
        assert_eq!(
            encoding_class(&request_headers(&[]), every),
            Some("any".to_string()),
            "no `Accept-Encoding` at all is also \"anything\""
        );
        assert_ne!(
            class("identity", every),
            class("*", every),
            "a client that named `identity` cannot take what an `*` client can"
        );
        // A header whose bytes are not text cannot be read, so it shares a shelf with nothing.
        let mut unreadable = http::HeaderMap::new();
        unreadable.insert(
            http::header::ACCEPT_ENCODING,
            http::HeaderValue::from_bytes(&[b'g', b'z', 0xff]).expect("header bytes"),
        );
        assert_eq!(
            encoding_class(&unreadable, every),
            Some("unknown".to_string())
        );
    }

    #[test]
    fn the_preference_is_put_on_the_wire_before_the_compressor_sees_it() {
        let headers = |ae: &str| request_headers(&[("accept-encoding", ae)]);
        let gzip_only = Codings {
            gzip: Some(6),
            ..Default::default()
        };
        let every = Codings {
            br: Some(4),
            zstd: Some(3),
            gzip: Some(6),
        };
        // The compressor compresses with the first coding it parses, so that is the one that has to
        // come first -- and only when reordering actually changes the answer.
        assert_eq!(
            every.offer(&headers("gzip, br")),
            Some("br, gzip".to_owned())
        );
        assert_eq!(every.offer(&headers("br, gzip")), None, "already first");
        assert_eq!(
            every.offer(&headers("gzip, deflate, br, zstd")),
            Some("br, gzip, zstd".to_owned()),
            "the names it does not produce stay on the list, in the client's order"
        );
        assert_eq!(
            gzip_only.offer(&headers("br, gzip")),
            Some("gzip, br".to_owned()),
            "a gzip-only proxy asks for gzip first even of a client that prefers brotli"
        );
        assert_eq!(
            gzip_only.offer(&headers("br")),
            None,
            "nothing to produce for: the header goes to the compressor as it came"
        );
        assert_eq!(
            Codings::default().offer(&headers("gzip")),
            None,
            "a location that compresses nothing rewrites nothing"
        );
    }
}

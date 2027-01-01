//! Host → site and path → location resolution.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderName, HeaderValue};
use regex::{Regex, RegexBuilder};

use crate::access::{Acl, BasicAuth, RealIp};
use crate::cache::{CachePolicy, Codings};
use crate::config::{
    AccessLog, Config, DEFAULT_BROTLI_LEVEL, DEFAULT_ZSTD_LEVEL, LimitsConfig, LocationConfig,
    MatchKind, ReturnRule, RewriteRule, SiteConfig, UnknownHostAction, byte_size,
};
use crate::mime::MimeTable;
use crate::staticfile::{ResolveCache, StaticSite};

/// One `server_name` entry.
pub enum NamePattern {
    Exact(String),
    /// `*.example.com` stored as the lowercase suffix `.example.com`.
    Wildcard(String),
    Regex(Regex),
}

/// A compiled `rewrite:` entry. `target` may still hold `$host`-style variables, expanded
/// per request.
pub struct Rewrite {
    pub target: String,
    /// `Some` sends a redirect with this status instead of rewriting the path.
    pub status: Option<u16>,
}

/// A compiled `locations` entry.
pub struct Location {
    pub path: String,
    pub upstream: Option<Arc<str>>,
    pub ret: Option<ReturnRule>,
    /// `root`/`alias` file serving, `None` for proxying and `return` locations.
    pub static_site: Option<StaticSite>,
    pub rewrite: Option<Rewrite>,
    /// Plaintext requests that end up in this location get `301 https://$host$request_uri`, before
    /// this location's gates. The site-wide flag is checked earlier, before any location is looked
    /// up, so a site with both is decided by the site.
    pub redirect_https: bool,
    /// Parsed `max_body_size`; `None` falls back to the site value, `Some(0)` means no cap.
    pub max_body_size: Option<u64>,
    /// Parsed `min_send_rate` in bytes/s; `None` or `Some(0)` means no cap. Copied onto the
    /// downstream session per request -- HTTP/1 only, see [`LocationConfig::min_send_rate`].
    pub min_send_rate: Option<usize>,
    /// Per-location overrides of the upstream's timeouts; `None` each means "use the upstream's".
    /// They are copied onto the peer for every request that reaches this location.
    pub connect_timeout: Option<Duration>,
    pub read_timeout: Option<Duration>,
    pub write_timeout: Option<Duration>,
    /// Response cache limits; `None` for locations that store nothing (`return`, static files).
    pub cache: Option<CachePolicy>,
    /// The codings this location produces on the way out, at what level; none at all sends bodies
    /// out as they came.
    pub codings: Codings,
    /// The gates as they apply *here*: the location's own `access:`/`basic_auth:`/`limits:` if it
    /// wrote them, the site's if it did not. Resolved at compile time so the request path reads
    /// one place and cannot disagree with itself about which of the two applied.
    pub acl: Arc<Acl>,
    pub basic_auth: Option<Arc<BasicAuth>>,
    pub limits: Option<Arc<LimitsConfig>>,
    /// Namespace for this location's limiter buckets: the site name, plus the location's path when
    /// the location wrote its own `limits` -- a strict prefix must not drain the site's budget, and
    /// the site's must not drain the prefix's.
    pub limit_ns: Box<str>,
    /// Parsed once so a bad header name or value is a configuration error, not a runtime one.
    /// `wire` keeps the spelling from the file so responses look the way they were written.
    pub request_headers: Vec<HeaderEdit>,
    pub append_request_headers: Vec<HeaderEdit>,
    pub clear_request_headers: Vec<HeaderName>,
    pub response_headers: Vec<HeaderEdit>,
    pub clear_response_headers: Vec<HeaderName>,
    pub proxy_headers: bool,
    pub host_rewrite: Option<String>,
    /// 编译后的 `ai_proxy`:回源前缀与两把密钥的值。`None` 是普通 location。
    /// 值只在这里,`Config` 里只有环境变量名。
    pub ai: Option<std::sync::Arc<crate::aiproxy::AiLocation>>,
    /// 编译后的 `auth_request` 闸门。`None` 是这个 location 不问外部服务 —— 它是四道本地闸之后的
    /// 第五道,只有它会为一次请求出网。
    pub auth: Option<Arc<crate::auth::Gate>>,
    /// 编译后的 `cors` 规则。`None` 是这个 location 不管跨源:不盖任何 CORS 头,预检也不在这里答。
    pub cors: Option<Arc<crate::cors::Cors>>,
    /// 灰度 / 蓝绿的切分:编译好的钉桶规则与累计权重线段。`None` = 这一条 location 不切。
    pub split: Option<Arc<crate::split::Split>>,
    /// 这一条写好的 `error_page`。空 = 用站点那份(整块替换,不叠加)。
    pub error_pages: Vec<ErrorPage>,
}

/// 一条编译好的错误页:接走的码(升序去重)与那份正文。
///
/// 正文在加载时就读进内存:每次错误都去开一次盘的代价不该由请求付,而代价是「改文案要 reload」,
/// 这一条写在文档里。
pub struct ErrorPage {
    pub statuses: Vec<u16>,
    pub body: Bytes,
    pub content_type: Box<str>,
}

impl ErrorPage {
    pub fn covers(&self, code: u16) -> bool {
        self.statuses.binary_search(&code).is_ok()
    }
}

/// 编译 `error_page`(站点级与 location 级共用)。`Config::validate` 已经查过文件读得到,这里
/// 再读一次是把正文放进路由表。
pub fn compile_error_pages(
    where_id: &str,
    rules: &[crate::config::ErrorPageConfig],
) -> Result<Vec<ErrorPage>, String> {
    let mut out = Vec::with_capacity(rules.len());
    for (n, rule) in rules.iter().enumerate() {
        let at = format!("{where_id} error_page #{n}");
        let mut codes: Vec<u16> = Vec::new();
        for status in rule.statuses.patterns() {
            codes.extend(status.expand().map_err(|e| format!("{at}: {e}"))?);
        }
        codes.sort_unstable();
        codes.dedup();
        if codes.is_empty() {
            return Err(format!("{at}: needs at least one status"));
        }
        let body = match (&rule.file, &rule.body) {
            (Some(file), None) => Bytes::from(
                std::fs::read(file).map_err(|e| format!("{at}: cannot read `{file}`: {e}"))?,
            ),
            (None, Some(body)) => Bytes::copy_from_slice(body.as_bytes()),
            (Some(_), Some(_)) => {
                return Err(format!("{at}: `file` and `body` are mutually exclusive"));
            }
            (None, None) => return Err(format!("{at}: needs `file` or `body`")),
        };
        let content_type = rule
            .content_type
            .clone()
            .unwrap_or_else(|| "text/html; charset=utf-8".to_string());
        HeaderValue::from_str(&content_type).map_err(|e| {
            format!("{at}: content_type `{content_type}` is not a valid header value: {e}")
        })?;
        out.push(ErrorPage {
            statuses: codes,
            body,
            content_type: content_type.into(),
        });
    }
    Ok(out)
}

/// One configured header override.
pub struct HeaderEdit {
    pub wire: Bytes,
    pub value: HeaderValue,
}

/// Fingerprint the configuration that can affect cached responses. Management credentials are
/// deliberately excluded; request-header values may still be sensitive, so the resulting cache
/// metadata must remain protected along with the cache contents.
pub fn cache_fingerprint(cfg: &Config) -> String {
    let material = format!(
        "{:?}",
        (
            &cfg.server.cache,
            cfg.server.max_retries,
            &cfg.listen,
            &cfg.upstreams,
            &cfg.sites
        )
    );
    let digest = openssl::sha::sha256(material.as_bytes());
    let mut fingerprint = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut fingerprint, "{byte:02x}").expect("writing to a String cannot fail");
    }
    fingerprint
}

pub struct Site {
    /// 站点级 `error_page`。location 自己写了那份就不看这里。
    pub error_pages: Vec<ErrorPage>,
    pub name: Arc<str>,
    /// A durable publication generation, assigned before this table can serve cached responses.
    pub cache_epoch: OnceLock<String>,
    pub patterns: Vec<NamePattern>,
    pub locations: Vec<Location>,
    /// `locations` as a matcher: one trie walk resolves the prefix half and decides which regexes
    /// can still apply, so a request no longer scans the whole list twice.
    pub routes: RouteTree,
    /// Site setting already merged with the `server.access_log` default.
    pub access_log: AccessLog,
    /// Compiled `access:` list; empty allows everything. Shared with every location that did not
    /// write its own list.
    pub acl: Arc<Acl>,
    /// The listener's `real_ip_from`, merged in like `server.access_log` is: the trust decision
    /// is about the socket, but every rule that consumes it is a site rule.
    pub real_ip: Arc<RealIp>,
    pub basic_auth: Option<Arc<BasicAuth>>,
    pub limits: Option<Arc<LimitsConfig>>,
    /// Parsed site-wide request body cap; `Some(0)` means no cap.
    pub max_body_size: Option<u64>,
    /// Plaintext requests to this site get `301 https://$host$request_uri` before anything else
    /// of the site runs; TLS requests are served normally.
    pub redirect_https: bool,
    /// Counters for this site on this listener. Taken from a process-wide registry, so a reload
    /// that rebuilds the table carries on counting instead of starting from zero -- a counter that
    /// resets on every `SIGHUP` is useless to `rate()`.
    pub metrics: Arc<crate::metrics::SiteMetrics>,
}

/// Routing table for a single listener.
#[derive(Default)]
pub struct SiteTable {
    exact: HashMap<String, Arc<Site>>,
    /// (suffix, site) sorted by descending suffix length so the most specific wins.
    wildcard: Vec<(String, Arc<Site>)>,
    regex: Vec<(Regex, Arc<Site>)>,
    default: Option<Arc<Site>>,
    sites: Vec<Arc<Site>>,
    /// `server.unknown_host_action`, carried here so a reload changes it with the rest of routing.
    pub unknown_host_action: UnknownHostAction,
    /// Which names this service claims on its **other** listeners, and whether all of those are TLS.
    claims: HostClaims,
}

/// How a name reached a site: by its own name, or by the listener's catchall.
///
/// The difference is the whole content of `server.unknown_host_action` -- a request that landed on
/// the catchall is a name nobody configured, and `reject` / `redirect_https` exist to answer that
/// differently from a name that was configured and simply picked a site that 404s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameMatch {
    /// An exact, wildcard or regex `server_names` entry matched.
    Named,
    /// Nothing matched and this listener's `default_site` took the request.
    Default,
}

/// Names claimed on the listeners other than the one a [`SiteTable`] belongs to.
///
/// Built per table because the question is always "this entrance did not know the name -- does any
/// other entrance of this service?", and the answer depends on which entrance is asking: a name
/// served on both `:80` and `:443` is *not* a TLS-only name when `:443` is the one asking.
///
/// Each entry says whether **every** other listener carrying that name is a TLS one, which is what
/// `redirect_https` needs: a name also served in plaintext must not be redirected upwards (the
/// plaintext answer would come back at it), and a name nobody claims has nowhere to redirect to.
#[derive(Default)]
struct HostClaims {
    exact: HashMap<String, bool>,
    /// (suffix, tls-only) with the same matching rule as [`SiteTable::find_match`].
    wildcard: Vec<(String, bool)>,
    regex: Vec<(Regex, bool)>,
}

impl HostClaims {
    /// `Some(true)` -- claimed elsewhere, and only over TLS; `Some(false)` -- claimed elsewhere, but
    /// one of those entrances is plaintext; `None` -- not claimed outside this listener at all.
    fn of(&self, host: &str) -> Option<bool> {
        if let Some(tls_only) = self.exact.get(host) {
            return Some(*tls_only);
        }
        for (suffix, tls_only) in &self.wildcard {
            if host.ends_with(suffix.as_str()) && host.len() > suffix.len() {
                return Some(*tls_only);
            }
        }
        self.regex
            .iter()
            .find(|(re, _)| re.is_match(host))
            .map(|(_, tls_only)| *tls_only)
    }

    /// Record one name claimed by a site that also sits on other listeners. `*` is a catchall
    /// spelling, not a name a client asked for, so it never counts as a claim.
    fn insert(&mut self, pattern: &NamePattern, tls_only: bool) {
        match pattern {
            NamePattern::Exact(name) => {
                if name != "*" {
                    let entry = self.exact.entry(name.clone()).or_insert(tls_only);
                    *entry &= tls_only;
                }
            }
            NamePattern::Wildcard(suffix) => {
                match self.wildcard.iter_mut().find(|(s, _)| s == suffix) {
                    Some((_, entry)) => *entry &= tls_only,
                    None => self.wildcard.push((suffix.clone(), tls_only)),
                }
            }
            // `Regex` has no `PartialEq`; the pattern text is the identity here, so two entries
            // written the same way are the same claim.
            NamePattern::Regex(re) => {
                match self
                    .regex
                    .iter_mut()
                    .find(|(r, _)| r.as_str() == re.as_str())
                {
                    Some((_, entry)) => *entry &= tls_only,
                    None => self.regex.push((re.clone(), tls_only)),
                }
            }
        }
    }
}

impl SiteTable {
    /// Build one table per listener, in `cfg.listen` order.
    ///
    /// The order is load-bearing: [`crate::reload::Applier`] zips the result against the tables
    /// it already owns. A listener cannot be added, removed or renamed by a reload —
    /// `structural_parts` fingerprints every `listen` entry, so the ids still line up.
    pub fn build_all(cfg: &Config) -> Result<Vec<SiteTable>, Vec<String>> {
        let mut built = Vec::with_capacity(cfg.listen.len());
        let mut errors = Vec::new();
        for listen in &cfg.listen {
            match SiteTable::build(cfg, &listen.id) {
                Ok(table) => built.push(table),
                Err(mut errors_for_it) => errors.append(&mut errors_for_it),
            }
        }
        if errors.is_empty() {
            Ok(built)
        } else {
            Err(errors)
        }
    }

    /// Collect the sites bound to `listen_id`. Config errors are assumed already reported
    /// by [`Config::validate`]; only regex compilation can still fail here.
    pub fn build(cfg: &Config, listen_id: &str) -> Result<SiteTable, Vec<String>> {
        let mut table = SiteTable::default();
        let mut errors = Vec::new();
        // The listener's trust list, compiled once for the whole table rather than per site.
        let entries: &[String] = cfg
            .listen
            .iter()
            .find(|l| l.id == listen_id)
            .map(|l| l.real_ip_from.as_slice())
            .unwrap_or(&[]);
        let real_ip = match RealIp::compile(entries) {
            Ok(real_ip) => Arc::new(real_ip),
            Err(list) => {
                errors.extend(
                    list.into_iter()
                        .map(|e| format!("listen `{listen_id}`: {e}")),
                );
                return Err(errors);
            }
        };
        // Pattern key -> site, so two sites claiming the same name on this listener are
        // reported instead of the later definition silently winning (nginx's
        // "conflicting server name" equivalent).
        let mut claimed: HashMap<String, Arc<Site>> = HashMap::new();
        for sc in cfg.sites.iter().filter(|s| {
            // `enabled: false` is not in the table at all: no name claimed, no fallback slot, so a
            // switched-off site cannot conflict with the site that replaced it.
            s.enabled && s.listen.iter().any(|l| l == listen_id)
        }) {
            match build_site(
                sc,
                &cfg.server.access_log,
                listen_id,
                real_ip.clone(),
                &cfg.mime,
            ) {
                Ok(site) => {
                    let site = Arc::new(site);
                    table.sites.push(Arc::clone(&site));
                    for p in &site.patterns {
                        let key = match p {
                            NamePattern::Exact(n) => n.clone(),
                            NamePattern::Wildcard(sfx) => format!("*{sfx}"),
                            NamePattern::Regex(re) => format!("~{}", re.as_str()),
                        };
                        match claimed.get(&key) {
                            Some(prev) if prev.name != site.name => errors.push(format!(
                                "listener `{listen_id}`: server name `{key}` is claimed by both `{}` and `{}`",
                                prev.name, site.name
                            )),
                            _ => {
                                claimed.insert(key, site.clone());
                            }
                        }
                        match p {
                            NamePattern::Exact(n) => {
                                table.exact.insert(n.clone(), site.clone());
                            }
                            NamePattern::Wildcard(sfx) => {
                                table.wildcard.push((sfx.clone(), site.clone()));
                            }
                            NamePattern::Regex(re) => table.regex.push((re.clone(), site.clone())),
                        }
                    }
                    if site.name.is_empty() {
                        errors.push(format!("site on listener `{listen_id}` has an empty name"));
                    }
                    if sc.default_site && table.default.is_some() {
                        // (only enabled sites get this far, so a switched-off default is not a rival)
                        // validate() reports this too; keep the first one and move on
                    } else if sc.default_site {
                        table.default = Some(site);
                    }
                }
                Err(e) => errors.push(e),
            }
        }
        table.wildcard.sort_by_key(|entry| Reverse(entry.0.len()));
        table.sites.sort_by(|a, b| a.name.cmp(&b.name));
        table.unknown_host_action = cfg.server.unknown_host_action;
        table.claims = build_claims(cfg, listen_id);
        if errors.is_empty() {
            Ok(table)
        } else {
            Err(errors)
        }
    }

    /// Resolve a `Host` to a site, and say whether the name itself matched or the listener's
    /// catchall caught the request.
    pub fn find_match(&self, host: &str) -> Option<(Arc<Site>, NameMatch)> {
        let host = normalize_host(host);
        if let Some(site) = self.exact.get(host.as_ref()) {
            return Some((site.clone(), NameMatch::Named));
        }
        for (suffix, site) in &self.wildcard {
            if host.ends_with(suffix.as_str()) && host.len() > suffix.len() {
                return Some((site.clone(), NameMatch::Named));
            }
        }
        for (re, site) in &self.regex {
            if re.is_match(&host) {
                return Some((site.clone(), NameMatch::Named));
            }
        }
        if let Some(site) = self.exact.get("*") {
            // A site literally named `*` is a catchall spelled as a name, so the request is still
            // unmatched by name.
            return Some((site.clone(), NameMatch::Default));
        }
        self.default.clone().map(|site| (site, NameMatch::Default))
    }

    /// Where this name is served among this service's **other** listeners; see [`HostClaims`].
    pub fn claimed_elsewhere(&self, host: &str) -> Option<bool> {
        self.claims.of(&normalize_host(host))
    }

    /// Install the cache publication generation on a freshly built table before it is served.
    pub fn set_cache_epoch(&self, epoch: &str) -> Result<(), &'static str> {
        if self
            .sites
            .iter()
            .any(|site| site.cache_epoch.get().is_some())
        {
            return Err("cache generation has already been installed");
        }
        for site in &self.sites {
            site.cache_epoch
                .set(epoch.to_owned())
                .map_err(|_| "cache generation has already been installed")?;
        }
        Ok(())
    }

    /// Every enabled site on this listener, once each, including regex-only names.
    pub fn sites(&self) -> Vec<Arc<Site>> {
        self.sites.clone()
    }

    pub fn site_count(&self) -> usize {
        self.sites.len()
    }
}

/// Which names the **other** listeners of this service serve, and whether all of them are TLS.
///
/// Recomputed per table rather than shared, because the question each table asks excludes itself:
/// the same name is "TLS-only" to `:80` and "not claimed elsewhere" to the TLS listener that serves
/// it. Regex names are carried as regexes and evaluated only on the unmatched-host path, which is
/// rare enough not to need an index.
fn build_claims(cfg: &Config, listen_id: &str) -> HostClaims {
    let is_tls = |id: &str| cfg.listen.iter().any(|l| l.id == id && l.tls.is_some());
    let mut claims = HostClaims::default();
    for sc in cfg.sites.iter().filter(|s| s.enabled) {
        let others: Vec<&str> = sc
            .listen
            .iter()
            .map(String::as_str)
            .filter(|l| *l != listen_id)
            .collect();
        if others.is_empty() {
            continue;
        }
        let tls_only = others.iter().all(|l| is_tls(l));
        // A name that will not compile is reported where the table itself is built; here it is
        // simply not a claim anyone can redirect to.
        let Ok(patterns) = name_patterns(sc) else {
            continue;
        };
        for pattern in &patterns {
            claims.insert(pattern, tls_only);
        }
    }
    // Same rule as the routing table: the most specific suffix answers first.
    claims
        .wildcard
        .sort_by_key(|entry| std::cmp::Reverse(entry.0.len()));
    claims
}

/// One site's `server_names` as matchers: `~pat` a case-insensitive regex (the host is lowercased
/// before matching, so a pattern written with capitals has to match case-insensitively or it never
/// fires), `*.x` a suffix, `*` the catchall, anything else an exact name.
fn name_patterns(sc: &SiteConfig) -> Result<Vec<NamePattern>, String> {
    let mut patterns = Vec::with_capacity(sc.server_names.len());
    for name in &sc.server_names {
        if let Some(pat) = name.strip_prefix('~') {
            patterns.push(NamePattern::Regex(
                RegexBuilder::new(pat)
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| format!("site `{}`: bad server name `{name}`: {e}", sc.name))?,
            ));
        } else if let Some(suffix) = name.strip_prefix("*.") {
            patterns.push(NamePattern::Wildcard(format!(
                ".{}",
                suffix.to_ascii_lowercase()
            )));
        } else if name == "*" {
            patterns.push(NamePattern::Exact("*".into()));
        } else {
            patterns.push(NamePattern::Exact(normalize_host(name).into_owned()));
        }
    }
    Ok(patterns)
}

fn build_site(
    sc: &SiteConfig,
    defaults: &AccessLog,
    listen_id: &str,
    real_ip: Arc<RealIp>,
    mime: &Arc<MimeTable>,
) -> Result<Site, String> {
    let patterns = name_patterns(sc)?;
    let acl = Acl::compile(&sc.access)
        .map_err(|errs| format!("site `{}`: {}", sc.name, errs.join("; ")))
        .map(Arc::new)?;
    // The htpasswd file is read here, so `orbweb reload` also picks up password changes.
    let basic_auth = sc
        .basic_auth
        .as_ref()
        .map(BasicAuth::load)
        .transpose()
        .map_err(|e| format!("site `{}`: {e}", sc.name))?
        .map(Arc::new);
    let limits = sc.limits.clone().map(Arc::new);
    // A location inherits the gates its site did not have to spell out per prefix, so the site's
    // have to exist before the locations are built.
    let inherited = Inherited {
        acl: &acl,
        basic_auth: &basic_auth,
        limits: &limits,
        name: &sc.name,
    };
    let mut locations = Vec::with_capacity(sc.locations.len());
    let mut entries: Vec<RouteEntry<'_>> = Vec::with_capacity(sc.locations.len());
    for lc in &sc.locations {
        let (location, regex) =
            build_location(lc, &inherited, mime).map_err(|e| format!("site `{}`: {e}", sc.name))?;
        entries.push(RouteEntry {
            matching: lc.matching,
            path: &lc.path,
            regex,
        });
        locations.push(location);
    }
    let max_body_size = sc
        .max_body_size
        .as_deref()
        .map(|raw| byte_size(&format!("site `{}`", sc.name), "max_body_size", raw))
        .transpose()?;
    Ok(Site {
        error_pages: compile_error_pages(&format!("site `{}`", sc.name), &sc.error_page)?,
        name: sc.name.as_str().into(),
        cache_epoch: OnceLock::new(),
        patterns,
        locations,
        routes: RouteTree::build(entries),
        access_log: sc.effective_access_log(defaults),
        acl,
        real_ip,
        basic_auth,
        limits,
        max_body_size,
        redirect_https: sc.redirect_https,
        metrics: crate::metrics::site(listen_id, &sc.name),
    })
}

/// The gates a location falls back to when it wrote none of its own.
struct Inherited<'a> {
    acl: &'a Arc<Acl>,
    basic_auth: &'a Option<Arc<BasicAuth>>,
    limits: &'a Option<Arc<LimitsConfig>>,
    name: &'a str,
}

/// Compile one `locations` entry. The second half of the answer is the compiled pattern of a
/// `match: regex` location: it belongs to the [`RouteTree`], which is what matches, not to the
/// location, which is only what happens once a match is found.
fn build_location(
    lc: &LocationConfig,
    inherited: &Inherited<'_>,
    mime: &Arc<MimeTable>,
) -> Result<(Location, Option<Regex>), String> {
    let regex = if lc.matching == MatchKind::Regex {
        Some(Regex::new(&lc.path).map_err(|e| format!("location `{}`: bad regex: {e}", lc.path))?)
    } else {
        None
    };
    // An `access:` list on the location replaces the site's whole list, as nginx's `allow`/`deny`
    // inheritance does: merging the two would leave the site's `deny all` standing under a
    // location that clearly meant to open the door.
    let acl = if lc.access.is_empty() {
        inherited.acl.clone()
    } else {
        Arc::new(
            Acl::compile(&lc.access)
                .map_err(|errs| format!("location `{}`: {}", lc.path, errs.join("; ")))?,
        )
    };
    let basic_auth = match &lc.basic_auth {
        Some(cfg) => Some(Arc::new(
            BasicAuth::load(cfg).map_err(|e| format!("location `{}`: {e}", lc.path))?,
        )),
        None => inherited.basic_auth.clone(),
    };
    let limits = match &lc.limits {
        Some(l) => Some(Arc::new(l.clone())),
        None => inherited.limits.clone(),
    };
    let limit_ns: Box<str> = if lc.limits.is_some() {
        format!("{} {}", inherited.name, lc.path).into()
    } else {
        inherited.name.to_string().into_boxed_str()
    };
    // Compression happens on the bytes going out: what came back from a backend, or what came out
    // of a file (see `serve_file` -- a sidecar when the operator shipped one, the file itself
    // otherwise). A `return` location has neither: its body is a string written in the
    // configuration, so a level on it has nothing to compress -- the same rule the cache policy
    // below follows.
    let compresses = lc.upstream.is_some() || lc.root.is_some() || lc.alias.is_some();
    let codings = Codings {
        br: lc
            .brotli
            .as_ref()
            .and_then(|c| c.level(DEFAULT_BROTLI_LEVEL))
            .filter(|_| compresses),
        zstd: lc
            .zstd
            .as_ref()
            .and_then(|c| c.level(DEFAULT_ZSTD_LEVEL))
            .filter(|_| compresses),
        gzip: lc
            .gzip
            .as_ref()
            .and_then(|g| g.level())
            .filter(|_| compresses),
    };
    // A compressing location keys on the coding the client will get, which is what makes the
    // `Vary: Accept-Encoding` the compressor writes onto every compressible answer -- to itself,
    // whether or not this client could take it -- a field the key covers rather than a reason to
    // store nothing at all.
    let cache = lc
        .cache
        .as_ref()
        .and_then(|c| c.policy())
        .filter(|_| lc.upstream.is_some())
        .map(|mut policy| {
            policy.varies_by_encoding = !codings.none();
            policy
        });
    let location = Location {
        path: lc.path.clone(),
        ai: lc
            .ai_proxy
            .as_ref()
            .and_then(crate::aiproxy::AiLocation::compile)
            .map(std::sync::Arc::new),
        acl,
        basic_auth,
        limits,
        limit_ns,
        upstream: lc.upstream.as_deref().map(Arc::from),
        ret: lc.r#return.clone(),
        request_headers: header_pairs(&lc.request_headers, "request_headers")?,
        append_request_headers: header_pairs(&lc.append_request_headers, "append_request_headers")?,
        clear_request_headers: header_names(&lc.clear_request_headers, "clear_request_headers")?,
        response_headers: header_pairs(&lc.response_headers, "response_headers")?,
        clear_response_headers: header_names(&lc.clear_response_headers, "clear_response_headers")?,
        proxy_headers: lc.proxy_headers,
        host_rewrite: lc.host_rewrite.clone(),
        static_site: build_static(lc, mime),
        rewrite: build_rewrite(lc)?,
        redirect_https: lc.redirect_https,
        max_body_size: lc
            .max_body_size
            .as_deref()
            .map(|raw| byte_size(&format!("location `{}`", lc.path), "max_body_size", raw))
            .transpose()?,
        min_send_rate: lc
            .min_send_rate
            .as_deref()
            .map(|raw| {
                byte_size(&format!("location `{}`", lc.path), "min_send_rate", raw)
                    .map(|v| usize::try_from(v).unwrap_or(usize::MAX))
            })
            .transpose()?,
        connect_timeout: lc.connect_timeout,
        read_timeout: lc.read_timeout,
        write_timeout: lc.write_timeout,
        cache,
        codings,
        auth: lc
            .auth_request
            .as_ref()
            .map(|gate| {
                crate::auth::compile(&format!("location `{}` `auth_request`", lc.path), gate)
                    .map(Arc::new)
            })
            .transpose()?,
        cors: lc
            .cors
            .as_ref()
            .map(|rules| {
                crate::cors::Cors::compile(&format!("location `{}` `cors`", lc.path), rules)
                    .map(Arc::new)
            })
            .transpose()?,
        split: lc
            .split
            .as_ref()
            .map(|rules| {
                crate::split::Split::compile(&format!("location `{}` `split`", lc.path), rules)
                    .map(Arc::new)
            })
            .transpose()?,
        error_pages: compile_error_pages(&format!("location `{}`", lc.path), &lc.error_page)?,
    };
    Ok((location, regex))
}

fn build_static(lc: &LocationConfig, mime: &Arc<MimeTable>) -> Option<StaticSite> {
    if lc.root.is_none() && lc.alias.is_none() {
        return None;
    }
    Some(StaticSite {
        root: lc.root.clone(),
        alias: lc.alias.clone(),
        autoindex: lc.autoindex,
        index: lc.index.clone(),
        // 配置里写的是 `/index.html`,这一层要的是相对 base 的名字;一条链就按写的顺序试。
        fallback: lc
            .fallback
            .iter()
            .flat_map(|chain| chain.candidates())
            .map(|rel| PathBuf::from(rel.trim_start_matches('/')))
            .collect(),
        // 没写 `fallback_scope` 就是默认那一档:资源缺了 404,深链才吃外壳。
        fallback_routes_only: lc.fallback_scope.unwrap_or_default().routes_only(),
        resolve_cache: ResolveCache::default(),
        header_cache: Default::default(),
        mime: Arc::clone(mime),
    })
}

fn build_rewrite(lc: &LocationConfig) -> Result<Option<Rewrite>, String> {
    let rule = match &lc.rewrite {
        Some(rule) => rule,
        None => return Ok(None),
    };
    // `validate` already checked the shape; this only resolves the redirect default.
    let status = match rule {
        RewriteRule::Internal(_) => None,
        RewriteRule::External(_) => Some(rule.status().unwrap_or(302)),
    };
    Ok(Some(Rewrite {
        target: rule.to().to_string(),
        status,
    }))
}

fn header_pairs(map: &BTreeMap<String, String>, what: &str) -> Result<Vec<HeaderEdit>, String> {
    map.iter()
        .map(|(name, value)| {
            HeaderName::from_bytes(name.as_bytes())
                .map_err(|e| format!("{what}: header name `{name}`: {e}"))?;
            let value = HeaderValue::from_str(value)
                .map_err(|e| format!("{what}: header `{name}` has an invalid value: {e}"))?;
            Ok(HeaderEdit {
                wire: Bytes::copy_from_slice(name.as_bytes()),
                value,
            })
        })
        .collect()
}

fn header_names(names: &[String], what: &str) -> Result<Vec<HeaderName>, String> {
    names
        .iter()
        .map(|name| {
            HeaderName::from_bytes(name.as_bytes())
                .map_err(|e| format!("{what}: header name `{name}`: {e}"))
        })
        .collect()
}

/// What [`RouteTree::build`] needs from one `locations` entry.
pub(crate) struct RouteEntry<'a> {
    pub matching: MatchKind,
    pub path: &'a str,
    /// The compiled pattern of a `match: regex` location; `build_location` produced it so a bad
    /// pattern is reported with the location's name, here or not at all.
    pub regex: Option<Regex>,
}

/// One node of the prefix trie.
#[derive(Default)]
struct TrieNode {
    /// Child edges sorted by byte, so the walk binary-searches instead of scanning siblings.
    kids: Vec<(u8, u32)>,
    /// The prefix / `prefix_stop` location ending here. The first declaration wins a tie, which is
    /// what the old scan's strictly-greater length comparison did.
    loc: Option<u32>,
    stop: bool,
    /// The `match: exact` location whose path *is* this node's whole key: it answers only a path
    /// that ends here, which is the walk finishing on this node with nothing left over.
    exact: Option<u32>,
    /// Ordinals into [`RouteTree::regexes`] whose mandatory literal prefix ends here, so the walk
    /// that finds the longest prefix also finds which patterns can still apply.
    regex_cands: Vec<u32>,
}

/// `locations` as a matcher, compiled once per site at load and reload.
///
/// Precedence is nginx's and unchanged: `exact` outright, then `prefix_stop` (`^~`) when it is the
/// *longest* matching prefix, then `regex` in declaration order, then the longest plain prefix.
/// What changed is what a request pays: one walk of a byte trie over the path -- `O(path length)`,
/// flat in the number of locations -- instead of two passes over a `Vec<Location>` of 816-byte
/// entries that matching reads 40 bytes of. `exact` costs nothing extra: it is the same walk
/// finishing on the node whose key is the whole path, so no request hashes its path against a table
/// of names it mostly does not have.
///
/// The regex half is not indexed away (nginx scans it too), but every pattern is gated by the
/// literal its matches must start with ([`regex_literal_prefix`]), and those literals hang off the
/// same trie: a pattern whose prefix the path does not start with is never tested. A pattern with
/// no committed prefix sits at the root and is tested for every request, exactly as before.
pub struct RouteTree {
    nodes: Vec<TrieNode>,
    /// `(locations index, pattern)` in declaration order, so the position in this list *is* the
    /// precedence between patterns.
    regexes: Vec<(u32, Regex)>,
}

impl Default for RouteTree {
    fn default() -> Self {
        // The root is there even for a site with no locations at all: every walk starts at it, and
        // the patterns that committed to no literal prefix hang off it.
        RouteTree {
            nodes: vec![TrieNode::default()],
            regexes: Vec::new(),
        }
    }
}

impl RouteTree {
    fn build(entries: Vec<RouteEntry<'_>>) -> Self {
        let mut tree = RouteTree::default();
        // A literal prefix is a path in its own right, and a node's candidate list has to be in
        // declaration order, so the prefixed patterns are grafted on after every location is placed.
        let mut pending: Vec<(&str, u32)> = Vec::new();
        for (index, entry) in entries.into_iter().enumerate() {
            let index = index as u32;
            match entry.matching {
                MatchKind::Exact => {
                    let node = tree.walk_create(entry.path.as_bytes());
                    let node = &mut tree.nodes[node];
                    if node.exact.is_none() {
                        node.exact = Some(index);
                    }
                }
                MatchKind::Prefix | MatchKind::PrefixStop => {
                    let node = tree.walk_create(entry.path.as_bytes());
                    let node = &mut tree.nodes[node];
                    if node.loc.is_none() {
                        node.loc = Some(index);
                        node.stop = entry.matching == MatchKind::PrefixStop;
                    }
                }
                MatchKind::Regex => {
                    let ordinal = tree.regexes.len() as u32;
                    tree.regexes
                        .push((index, entry.regex.expect("a regex location compiles")));
                    match regex_literal_prefix(entry.path) {
                        Some(literal) => pending.push((literal, ordinal)),
                        // Nothing committed: this one is tested for every request, as it was when
                        // the whole list was scanned per request.
                        None => tree.nodes[0].regex_cands.push(ordinal),
                    }
                }
            }
        }
        for (literal, ordinal) in pending {
            let node = tree.walk_create(literal.as_bytes());
            tree.nodes[node].regex_cands.push(ordinal);
        }
        for node in &mut tree.nodes {
            node.regex_cands.sort_unstable();
        }
        tree
    }

    /// Insert `key`, returning the node it ends at.
    fn walk_create(&mut self, key: &[u8]) -> usize {
        let mut cur = 0usize;
        for &byte in key {
            let next = match self.nodes[cur]
                .kids
                .binary_search_by_key(&byte, |(k, _)| *k)
            {
                Ok(at) => self.nodes[cur].kids[at].1 as usize,
                Err(at) => {
                    let id = self.nodes.len() as u32;
                    self.nodes.push(TrieNode::default());
                    self.nodes[cur].kids.insert(at, (byte, id));
                    id as usize
                }
            };
            cur = next;
        }
        cur
    }

    /// The `locations` index that answers `path`; `None` is a 404.
    fn find(&self, path: &str) -> Option<usize> {
        let mut cur = 0usize;
        let mut longest: Option<(u32, bool)> = None;
        let mut cands = CandidateList::default();
        // Whether the walk consumed every byte of `path`, which is what turns the node it lands on
        // into an `exact` answer: `/api/ping` ends at the node `/api` passes through, and `/api` is
        // not that location.
        let mut consumed = true;
        // The root's candidates are in play for every path. A prefix location ending *at* the root
        // (`path: ""`) is not, because a zero-length prefix could never win the old scan's
        // strictly-greater length comparison either.
        for &ordinal in &self.nodes[0].regex_cands {
            cands.push(ordinal);
        }
        for &byte in path.as_bytes() {
            match self.nodes[cur]
                .kids
                .binary_search_by_key(&byte, |(k, _)| *k)
            {
                Ok(at) => cur = self.nodes[cur].kids[at].1 as usize,
                Err(_) => {
                    consumed = false;
                    break;
                }
            }
            let node = &self.nodes[cur];
            if let Some(index) = node.loc {
                longest = Some((index, node.stop));
            }
            for &ordinal in &node.regex_cands {
                cands.push(ordinal);
            }
        }
        if consumed {
            if let Some(index) = self.nodes[cur].exact {
                return Some(index as usize);
            }
        }
        // `^~` stops the search before the patterns only when it is the *longest* matching prefix;
        // a `^~` some longer plain prefix outranks does not stop anything.
        if let Some((index, true)) = longest {
            return Some(index as usize);
        }
        for &ordinal in cands.sorted() {
            let (index, re) = &self.regexes[ordinal as usize];
            if re.is_match(path) {
                return Some(*index as usize);
            }
        }
        longest.map(|(index, _)| index as usize)
    }
}

/// Regex candidates gathered along one walk. One or two is the overwhelmingly common case, so they
/// live on the stack; a deeper nest of literals spills to a `Vec` instead of dropping candidates.
#[derive(Default)]
struct CandidateList {
    stack: [u32; 16],
    len: usize,
    spill: Vec<u32>,
}

impl CandidateList {
    fn push(&mut self, ordinal: u32) {
        if self.len == self.stack.len() && self.spill.is_empty() {
            self.spill.extend_from_slice(&self.stack);
        }
        if self.spill.is_empty() {
            self.stack[self.len] = ordinal;
        } else {
            self.spill.push(ordinal);
        }
        self.len += 1;
    }

    /// Declaration order, which is the precedence order. An ordinal lives at exactly one node and
    /// the walk visits each node once, so there are no duplicates to drop.
    fn sorted(&mut self) -> &[u32] {
        let list = if self.spill.is_empty() {
            &mut self.stack[..self.len]
        } else {
            &mut self.spill[..]
        };
        list.sort_unstable();
        list
    }
}

/// The literal every match of a `^`-anchored pattern must start with, or `None` when the pattern
/// does not commit to one.
///
/// Deliberately conservative in both directions it could be wrong: a literal that is too long
/// would skip a pattern that should have matched, which is a silent misroute, so an alternation or
/// a flag group *anywhere* in the pattern, an unanchored pattern, and a leading metacharacter all
/// give up. A quantifier that allows zero repetitions makes the character before it optional too,
/// so `^/ab?c` commits to `/a` and not to `/ab` -- the trap a naive "cut at the first metacharacter"
/// walk falls straight into.
fn regex_literal_prefix(pattern: &str) -> Option<&str> {
    let body = pattern.strip_prefix('^')?;
    if body.contains('|') || body.contains("(?") {
        return None;
    }
    let meta = body.find(|c: char| {
        matches!(
            c,
            '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '\\'
        )
    });
    let mut end = meta.unwrap_or(body.len());
    loop {
        // Never cut inside a multi-byte character: a pattern may well name a UTF-8 path.
        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }
        let rest = &body[end..];
        let zero_reps = rest.starts_with('?') || rest.starts_with('*') || rest.starts_with("{0");
        if !zero_reps {
            break;
        }
        if end == 0 {
            return None;
        }
        end -= 1;
    }
    (!body[..end].is_empty()).then(|| &body[..end])
}

/// Locations in one `locations` list that no request can ever reach, phrased as
/// `location #{i}: ...` for `check` and the start-up log.
///
/// Only what is *provable* from the list is reported: a wrong "this can never match" trains people
/// to ignore warnings, and whether one pattern subsumes another is not decidable cheaply here. What
/// the trie's own arithmetic does settle is one path claimed by two prefix locations (the earlier
/// declaration wins every request the later one could have taken) and a `^~` that every path of a
/// pattern must start with. A repeated `match`/`path` pair is not here because `validate` already
/// refuses it as an error.
pub(crate) fn unreachable_locations(locations: &[LocationConfig]) -> Vec<String> {
    let mut out = Vec::new();
    // One path, two prefix locations: the earlier wins on length ties -- the comparison is
    // strictly greater -- so the later never answers, and a `prefix_stop` that never answers stops
    // nothing either. Only the winner is kept, which is what keeps a shadowed `^~` from being
    // believed below when it has no effect.
    let mut prefixes: Vec<(usize, &str)> = Vec::new();
    for (index, loc) in locations.iter().enumerate() {
        if loc.matching != MatchKind::Prefix && loc.matching != MatchKind::PrefixStop {
            continue;
        }
        let taken = prefixes.iter().position(|(_, path)| *path == loc.path);
        match taken {
            Some(at) => {
                let prev = prefixes[at].0;
                let stop = loc.matching == MatchKind::PrefixStop
                    && locations[prev].matching != MatchKind::PrefixStop;
                out.push(format!(
                    "location #{index}: `{}` is declared after location #{prev} on the same path, \
                     which wins every request this one could have taken, so it never answers{}",
                    loc.path,
                    if stop {
                        " -- and its `prefix_stop` therefore stops nothing"
                    } else {
                        ""
                    }
                ));
            }
            None => prefixes.push((index, loc.path.as_str())),
        }
    }

    // A pattern is never consulted when some `^~` prefix is the longest match for *every* path it
    // could answer. That needs the pattern to commit to a literal prefix (`None` says nothing is
    // known, so nothing is provable), the `^~` to be a prefix of that literal, and no prefix
    // location to be able to outrank the `^~` inside the literal -- only a path that is
    // prefix-of-or-prefixed-by the literal can be the longest match for a path the pattern answers.
    let stops: Vec<(usize, &str)> = prefixes
        .iter()
        .filter(|(index, _)| locations[*index].matching == MatchKind::PrefixStop)
        .copied()
        .collect();
    for (index, loc) in locations.iter().enumerate() {
        if loc.matching != MatchKind::Regex {
            continue;
        }
        let Some(literal) = regex_literal_prefix(&loc.path) else {
            continue;
        };
        for &(stop_index, stop) in &stops {
            if !literal.starts_with(stop) {
                continue;
            }
            let outranked = prefixes.iter().any(|(_, path)| {
                path.len() > stop.len() && (path.starts_with(literal) || literal.starts_with(*path))
            });
            if !outranked {
                out.push(format!(
                    "location #{index}: pattern `{}` can only match paths starting with `{literal}`, \
                     and location #{stop_index} (`prefix_stop` `{stop}`) is the longest prefix for \
                     every one of them, so this pattern is never reached",
                    loc.path
                ));
                break;
            }
        }
    }
    out
}

/// A resolved location: the entry itself, plus its index -- `Ctx` keeps the index for the access
/// log, everything else reads the entry.
#[derive(Clone, Copy)]
pub struct Route<'a> {
    pub index: usize,
    pub location: &'a Location,
}

impl Site {
    /// nginx-style location precedence: `exact` wins, then `prefix_stop` (`^~`) on the longest
    /// matching prefix, then `regex` in declaration order, then the longest plain prefix. Matching
    /// runs on [`RouteTree`]; the returned index is into [`Site::locations`].
    pub fn match_location(&self, path: &str) -> Option<Route<'_>> {
        let index = self.routes.find(path)?;
        Some(Route {
            index,
            location: &self.locations[index],
        })
    }
}

/// Lowercase, drop the port, drop the root dot: `API.Example.com:8443` → `api.example.com`.
///
/// Borrows unless something actually has to change. Every request routes by this (`SiteTable::find_match`)
/// and every handshake looks a certificate up by it, and the overwhelmingly common input -- already
/// lowercase, no port, no root dot -- needs no work at all, so handing back an owned `String` there
/// was one allocation per request for a copy of bytes the caller already had.
pub fn normalize_host(host: &str) -> Cow<'_, str> {
    let host = host.trim();
    let without_port = if let Some(rest) = host.strip_prefix('[') {
        // IPv6 literal: [::1] or [::1]:8443
        match rest.find(']') {
            Some(end) => &rest[..end],
            None => rest,
        }
    } else {
        match host.rfind(':') {
            Some(pos) if host[pos + 1..].bytes().all(|b| b.is_ascii_digit()) => &host[..pos],
            _ => host,
        }
    };
    // The trailing dot is not a letter, so dropping it before or after the case fold is the same
    // answer; dropping it first keeps the borrowed path a single pass over the bytes.
    let bare = without_port.strip_suffix('.').unwrap_or(without_port);
    if bare.bytes().all(|b| !b.is_ascii_uppercase()) {
        Cow::Borrowed(bare)
    } else {
        Cow::Owned(bare.to_ascii_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The routing key is built from the `Host` header on every request, so the shape of the answer
    /// is part of the contract: an ordinary host comes back borrowed (no copy of bytes the caller
    /// already holds, once per request), and the three things this function exists to remove still
    /// go -- case, the port, the root dot.
    #[test]
    fn normalizing_a_host_borrows_when_there_is_nothing_to_do() {
        assert!(matches!(
            normalize_host("api.example.com"),
            Cow::Borrowed(_)
        ));
        assert_eq!(normalize_host("API.Example.com:8443"), "api.example.com");
        assert_eq!(normalize_host("  api.example.com.  "), "api.example.com");
        assert_eq!(normalize_host("[::1]:8443"), "::1");
        assert!(matches!(normalize_host("API.example.com"), Cow::Owned(_)));
        // A colon that does not precede digits is not a port: `foo:bar` is an odd host, not a
        // host:port, and cutting it to `foo` would route it to a site nobody named.
        assert_eq!(normalize_host("foo:bar"), "foo:bar");
    }

    /// Routing compares the lowercased host, so a pattern written with capitals has to match the
    /// lowercase spelling or it can never fire.
    #[test]
    fn server_name_regex_ignores_case() {
        let sc = SiteConfig {
            name: "api".into(),
            server_names: vec!["~^API\\.Example\\.".into()],
            listen: vec!["web".into()],
            ..Default::default()
        };
        let site = build_site(
            &sc,
            &AccessLog::default(),
            "web",
            Arc::new(RealIp::default()),
            &MimeTable::builtin_arc(),
        )
        .expect("the site builds");
        let NamePattern::Regex(pattern) = &site.patterns[0] else {
            panic!("a `~` server name compiles to a regex pattern");
        };
        assert!(pattern.is_match("api.example.com"));
        assert!(pattern.is_match("API.EXAMPLE.COM"));
    }

    /// `min_send_rate` is nginx `limit_rate` in bytes/s: the same size grammar as every other
    /// byte-size key, and a rejected value has to name both the location and the key.
    #[test]
    fn a_locations_send_rate_is_parsed_as_bytes_per_second() {
        let loc = |raw: Option<&str>| LocationConfig {
            path: "/dl/".into(),
            upstream: Some("x".into()),
            min_send_rate: raw.map(str::to_owned),
            ..Default::default()
        };
        assert_eq!(
            build(&gated_site(vec![loc(Some("256k"))])).locations[0].min_send_rate,
            Some(256 * 1024)
        );
        // 不写 = 不限;写 `0` 也是不限(下游那边只有 `> 0` 才生效),两者都留给运营方写得通。
        assert_eq!(
            build(&gated_site(vec![loc(None)])).locations[0].min_send_rate,
            None
        );
        assert_eq!(
            build(&gated_site(vec![loc(Some("0"))])).locations[0].min_send_rate,
            Some(0)
        );
        let err = build_site(
            &gated_site(vec![loc(Some("256x"))]),
            &AccessLog::default(),
            "web",
            Arc::new(RealIp::default()),
            &MimeTable::builtin_arc(),
        )
        .err()
        .expect("`256x` is not a size");
        assert!(
            err.contains("min_send_rate")
                && err.contains("unknown size unit")
                && err.contains("/dl/"),
            "{err}"
        );
    }

    fn rule(kind: &str, value: &str) -> crate::config::AccessRule {
        crate::config::AccessRule {
            allow: (kind == "allow").then(|| value.to_owned()),
            deny: (kind == "deny").then(|| value.to_owned()),
        }
    }

    fn gated_site(locations: Vec<LocationConfig>) -> SiteConfig {
        SiteConfig {
            name: "shop".into(),
            server_names: vec!["shop.test".into()],
            listen: vec!["web".into()],
            access: vec![rule("deny", "127.0.0.0/8"), rule("allow", "all")],
            limits: Some(LimitsConfig {
                rate: Some(10),
                ..Default::default()
            }),
            locations,
            ..Default::default()
        }
    }

    fn build(sc: &SiteConfig) -> Site {
        build_site(
            sc,
            &AccessLog::default(),
            "web",
            Arc::new(RealIp::default()),
            &MimeTable::builtin_arc(),
        )
        .expect("the site builds")
    }

    #[test]
    fn regex_only_sites_are_enumerated_once_and_cache_generation_tracks_configuration() {
        let regex = SiteConfig {
            name: "regex".into(),
            server_names: vec!["~^regex\\.example$".into()],
            listen: vec!["web".into()],
            ..Default::default()
        };
        let mixed = SiteConfig {
            name: "mixed".into(),
            server_names: vec!["mixed.example".into(), "~^mixed\\.example$".into()],
            listen: vec!["web".into()],
            default_site: true,
            ..Default::default()
        };
        let mut cfg = Config {
            path: PathBuf::new(),
            server: Default::default(),
            listen: vec![crate::config::ListenConfig {
                id: "web".into(),
                ..Default::default()
            }],
            upstreams: Default::default(),
            sites: vec![regex, mixed],
            files: Vec::new(),
            includes: Vec::new(),
            mime: MimeTable::builtin_arc(),
        };
        let first = SiteTable::build(&cfg, "web").expect("the table builds");
        assert_eq!(first.site_count(), 2);
        assert_eq!(
            first.find_match("regex.example").unwrap().0.name.as_ref(),
            "regex"
        );
        assert_eq!(
            first
                .sites()
                .iter()
                .map(|s| s.name.as_ref())
                .collect::<Vec<_>>(),
            ["mixed", "regex"]
        );
        let fingerprint = cache_fingerprint(&cfg);
        first.set_cache_epoch("epoch-one").unwrap();
        assert_eq!(
            first
                .find_match("regex.example")
                .unwrap()
                .0
                .cache_epoch
                .get()
                .map(String::as_str),
            Some("epoch-one")
        );
        assert!(first.set_cache_epoch("epoch-two").is_err());
        assert_eq!(cache_fingerprint(&cfg), fingerprint);
        cfg.sites[0].redirect_https = true;
        assert_ne!(cache_fingerprint(&cfg), fingerprint);
    }

    /// `server.unknown_host_action` answers one question -- is this name served on another entrance
    /// of this service, and only over TLS? The answer belongs to the listener asking: the same name
    /// is "TLS-only" to the plaintext port and "not claimed elsewhere" to the TLS port that owns it.
    #[test]
    fn a_name_claimed_elsewhere_is_reported_per_asking_listener() {
        let listener = |id: &str, tls: bool| crate::config::ListenConfig {
            id: id.into(),
            addr: "127.0.0.1:18400".into(),
            tls: tls.then(|| crate::config::TlsConfig {
                cert: "c.crt".into(),
                key: "c.key".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let site = |name: &str, host: &str, listeners: &[&str], default: bool| SiteConfig {
            name: name.into(),
            server_names: vec![host.into()],
            listen: listeners.iter().map(|l| (*l).to_string()).collect(),
            default_site: default,
            ..Default::default()
        };
        let cfg = Config {
            path: PathBuf::new(),
            server: Default::default(),
            listen: vec![
                listener("plain", false),
                listener("secure", true),
                listener("spare", true),
            ],
            upstreams: Default::default(),
            sites: vec![
                // Only `secure` serves it: to a plaintext port that is a redirect.
                site("secure-only", "tls-only.test", &["secure"], false),
                // `plain` serves it too: from a third port it is answered in plaintext already, so
                // there is nothing to upgrade.
                site("both", "both.test", &["plain", "secure"], false),
                // The catchall is spelled `*`, so it is never a name a client asked for.
                site("catch", "*", &["plain"], false),
            ],
            files: Vec::new(),
            includes: Vec::new(),
            mime: MimeTable::builtin_arc(),
        };
        let tables = SiteTable::build_all(&cfg).expect("the tables build");
        let (plain, secure, spare) = (&tables[0], &tables[1], &tables[2]);

        assert_eq!(plain.claimed_elsewhere("tls-only.test"), Some(true));
        assert_eq!(plain.claimed_elsewhere("nowhere.test"), None);
        // The port that owns the name does not claim it from itself.
        assert_eq!(secure.claimed_elsewhere("tls-only.test"), None);
        // Asked from a port that serves neither: the name is answered in plaintext on `plain`, so
        // it is claimed but not TLS-only -- the merge is over every other listener, not the first.
        assert_eq!(spare.claimed_elsewhere("both.test"), Some(false));
        assert_eq!(spare.claimed_elsewhere("tls-only.test"), Some(true));
        // A catchall spelled `*` is not a name anybody asked for.
        assert_eq!(plain.claimed_elsewhere("*"), None);

        // What the action keys on: a name matched by name is never the catchall's business, a name
        // the catchall caught is, and a listener without a catchall has nothing to fall back to.
        assert!(matches!(
            plain.find_match("both.test"),
            Some((_, NameMatch::Named))
        ));
        assert!(matches!(
            plain.find_match("nowhere.test"),
            Some((_, NameMatch::Default))
        ));
        assert!(secure.find_match("nowhere.test").is_none());
        // The action travels with the table, so `orbweb reload` changes it with the rest of routing.
        assert_eq!(plain.unknown_host_action, UnknownHostAction::DefaultSite);
    }

    /// A `*` catchall and a `default_site` are the same answer to the question the action asks, so
    /// both have to read as unmatched-by-name, not as a name that was configured.
    #[test]
    fn both_catchall_spellings_read_as_the_catchall() {
        let cfg = Config {
            path: PathBuf::new(),
            server: Default::default(),
            listen: vec![crate::config::ListenConfig {
                id: "web".into(),
                ..Default::default()
            }],
            upstreams: Default::default(),
            sites: vec![SiteConfig {
                name: "star".into(),
                server_names: vec!["*".into()],
                listen: vec!["web".into()],
                ..Default::default()
            }],
            files: Vec::new(),
            includes: Vec::new(),
            mime: MimeTable::builtin_arc(),
        };
        let table = SiteTable::build(&cfg, "web").expect("the table builds");
        assert!(matches!(
            table.find_match("anything.test"),
            Some((_, NameMatch::Default))
        ));
    }

    /// A location that writes none of the gates is guarded by its site's -- the same compiled list
    /// and the same limiter buckets, not copies that could drift from the site on a reload.
    #[test]
    fn a_location_without_gates_is_guarded_by_its_site() {
        let site = build(&gated_site(vec![LocationConfig {
            path: "/".into(),
            upstream: Some("x".into()),
            ..Default::default()
        }]));
        let loc = &site.locations[0];
        assert!(
            Arc::ptr_eq(&loc.acl, &site.acl),
            "the site's list, not a copy"
        );
        assert!(
            Arc::ptr_eq(loc.limits.as_ref().unwrap(), site.limits.as_ref().unwrap()),
            "the site's limits, not a copy"
        );
        assert_eq!(&*loc.limit_ns, "shop", "and spent from the site's buckets");
        assert!(
            !loc.acl.allows("127.0.0.1".parse().unwrap()),
            "so the site's `deny` is what answers here"
        );
    }

    /// `access:` on a location replaces the site's *whole* list -- merging would leave the site's
    /// `deny 127.0.0.0/8` standing under a location that plainly meant to open the door -- and its
    /// own `limits` spend their own buckets, so a strict prefix cannot drain the site's budget.
    #[test]
    fn a_location_with_its_own_gates_replaces_the_sites() {
        let site = build(&gated_site(vec![
            LocationConfig {
                path: "/open".into(),
                upstream: Some("x".into()),
                access: vec![rule("allow", "all")],
                limits: Some(LimitsConfig {
                    rate: Some(1),
                    ..Default::default()
                }),
                ..Default::default()
            },
            LocationConfig {
                path: "/".into(),
                upstream: Some("x".into()),
                ..Default::default()
            },
        ]));
        let open = &site.locations[0];
        let rest = &site.locations[1];
        assert!(
            open.acl.allows("127.0.0.1".parse().unwrap()),
            "the location's list answers for it"
        );
        assert!(
            !rest.acl.allows("127.0.0.1".parse().unwrap()),
            "and only for it"
        );
        assert_eq!(&*open.limit_ns, "shop /open");
        assert_eq!(&*rest.limit_ns, "shop");
    }

    /// The bypass the prefix guards depend on: `//admin/x` does not start with `/admin/`, so the
    /// location that answers is the open catch-all, while the file lookup drops the empty component
    /// and serves the guarded file anyway. [`crate::staticfile::normalize_path`] is what closes it,
    /// so both halves are pinned here rather than in either one alone.
    #[test]
    fn a_doubled_slash_reaches_the_guarded_prefix_only_once_normalised() {
        let site = build(&gated_site(vec![
            // No gates of its own, so the site's `deny 127.0.0.0/8` is what watches this prefix.
            LocationConfig {
                path: "/admin/".into(),
                upstream: Some("x".into()),
                ..Default::default()
            },
            LocationConfig {
                path: "/".into(),
                upstream: Some("x".into()),
                access: vec![rule("allow", "all")],
                ..Default::default()
            },
        ]));
        let loopback: std::net::IpAddr = "127.0.0.1".parse().expect("loopback");
        let raw = "//admin/secret.txt";
        assert_eq!(
            site.match_location(raw).map(|route| route.index),
            Some(1),
            "the raw spelling picks the catch-all -- that is the bypass"
        );
        assert!(
            site.locations[1].acl.allows(loopback),
            "and that catch-all lets it through"
        );
        let normalized =
            crate::staticfile::normalize_path(raw).expect("a doubled slash is worth normalising");
        assert_eq!(normalized, "/admin/secret.txt");
        assert_eq!(
            site.match_location(&normalized).map(|route| route.index),
            Some(0)
        );
        assert!(
            !site.locations[0].acl.allows(loopback),
            "so the guard the site wrote is the one that answers"
        );
    }

    /// The tier people get wrong: a regex outranks a *longer* plain prefix, so a `\.css$` pattern
    /// answers for `/assets/app.css` even though `/assets/` matches more of the path.
    #[test]
    fn a_regex_outranks_a_longer_plain_prefix() {
        let site = build(&gated_site(vec![
            LocationConfig {
                matching: MatchKind::Regex,
                path: "^/.*\\.css$".into(),
                upstream: Some("x".into()),
                ..Default::default()
            },
            LocationConfig {
                path: "/assets/".into(),
                upstream: Some("x".into()),
                ..Default::default()
            },
        ]));
        assert_eq!(
            site.match_location("/assets/app.css")
                .map(|route| route.index),
            Some(0)
        );
    }

    /// `^~` does not mean "stop whenever this prefix matches": it stops the patterns only when it
    /// is the *longest* matching prefix. `/api` is `^~` here, `/api/v2/` is longer, so inside the
    /// longer prefix the pattern still answers; outside it the `^~` wins and the pattern is skipped.
    #[test]
    fn a_stop_prefix_that_is_not_the_longest_does_not_stop_the_patterns() {
        let site = build(&gated_site(vec![
            LocationConfig {
                matching: MatchKind::PrefixStop,
                path: "/api".into(),
                upstream: Some("x".into()),
                ..Default::default()
            },
            LocationConfig {
                path: "/api/v2/".into(),
                upstream: Some("x".into()),
                ..Default::default()
            },
            LocationConfig {
                matching: MatchKind::Regex,
                path: "^/api/v2/.*\\.json$".into(),
                upstream: Some("x".into()),
                ..Default::default()
            },
        ]));
        assert_eq!(
            site.match_location("/api/v2/x.json")
                .map(|route| route.index),
            Some(2),
            "the `^~` is not the longest prefix here, so the pattern runs"
        );
        assert_eq!(
            site.match_location("/api/x.json").map(|route| route.index),
            Some(0),
            "and there the `^~` is the longest, so it does not"
        );
    }

    /// One `locations` entry as the reference matcher below sees it.
    struct Spec {
        matching: MatchKind,
        path: String,
        regex: Option<Regex>,
    }

    /// A table with every trap in it: a repeated `exact` and a repeated prefix (first declaration
    /// wins both), a `^~` shorter than a plain prefix, patterns with and without a committed
    /// literal prefix, nested literals, and a zero-length prefix that must keep matching nothing.
    fn precedence_table() -> Vec<(MatchKind, &'static str)> {
        vec![
            (MatchKind::Exact, "/api/ping"),
            (MatchKind::Exact, "/api/ping"),
            (MatchKind::PrefixStop, "/api"),
            (MatchKind::Regex, "^/v[0-9]+/"),
            (MatchKind::Regex, "^/legacy/(.*)$"),
            (MatchKind::Regex, "^/old-site$"),
            (MatchKind::Regex, "(?i)^/LEGACY"),
            (MatchKind::Regex, "unanchored"),
            (MatchKind::Regex, "^~?/opt/x"),
            (MatchKind::Regex, "^/ab?c"),
            (MatchKind::Prefix, "/api/v2/"),
            (MatchKind::Prefix, "/assets/"),
            (MatchKind::Prefix, "/assets/v2"),
            (MatchKind::Prefix, "/app/"),
            (MatchKind::Prefix, "/upload"),
            (MatchKind::Prefix, "/"),
            (MatchKind::Prefix, ""),
            (MatchKind::Exact, ""),
            (MatchKind::PrefixStop, "/assets/"),
        ]
    }

    /// The documented precedence, transcribed the way the matcher used to work -- two passes over
    /// the list, ties to the earlier declaration, `^~` only when longest, patterns in declaration
    /// order -- so the trie is checked against the rule it replaced rather than against itself.
    fn documented_precedence(spec: &[Spec], path: &str) -> Option<usize> {
        let mut best: Option<usize> = None;
        let mut best_len = 0usize;
        for (i, entry) in spec.iter().enumerate() {
            match entry.matching {
                MatchKind::Exact => {
                    if entry.path == path {
                        return Some(i);
                    }
                }
                MatchKind::Prefix | MatchKind::PrefixStop => {
                    if entry.path.len() > best_len
                        && path.len() >= entry.path.len()
                        && path.as_bytes()[..entry.path.len()] == *entry.path.as_bytes()
                    {
                        best = Some(i);
                        best_len = entry.path.len();
                    }
                }
                MatchKind::Regex => {}
            }
        }
        if let Some(i) = best
            && spec[i].matching == MatchKind::PrefixStop
        {
            return Some(i);
        }
        for (i, entry) in spec.iter().enumerate() {
            if entry.matching == MatchKind::Regex
                && entry.regex.as_ref().is_some_and(|re| re.is_match(path))
            {
                return Some(i);
            }
        }
        best
    }

    fn loc_at(matching: MatchKind, path: &str) -> LocationConfig {
        LocationConfig {
            matching,
            path: path.into(),
            upstream: Some("x".into()),
            ..Default::default()
        }
    }

    /// Each of these is a *pair*: what makes a location unreachable is another location, which no
    /// per-location check can see. A repeated `match`/`path` pair is not among them -- `validate`
    /// refuses that as an error, so it is not a warning a working configuration can carry.
    #[test]
    fn one_path_claimed_by_two_prefix_locations_is_reported() {
        let warnings = unreachable_locations(&[
            loc_at(MatchKind::Exact, "/api/ping"),
            loc_at(MatchKind::Prefix, "/assets/"),
            loc_at(MatchKind::PrefixStop, "/api"),
            loc_at(MatchKind::Exact, "/api/ping"),
            loc_at(MatchKind::PrefixStop, "/assets/"),
        ]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("location #4:")
                && warnings[0].contains("location #1")
                && warnings[0].contains("stops nothing"),
            "{}",
            warnings[0]
        );
        // The other order: the `prefix_stop` wins the path, and the plain prefix that lost it has
        // no stop of its own to lose as well.
        let warnings = unreachable_locations(&[
            loc_at(MatchKind::PrefixStop, "/admin/"),
            loc_at(MatchKind::Prefix, "/admin/"),
        ]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("location #1:") && !warnings[0].contains("stops nothing"),
            "{}",
            warnings[0]
        );
    }

    #[test]
    fn a_stop_prefix_that_covers_every_path_of_a_pattern_is_reported() {
        let warnings = unreachable_locations(&[
            loc_at(MatchKind::PrefixStop, "/"),
            loc_at(MatchKind::Regex, "^/v[0-9]+/"),
        ]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("location #1:") && warnings[0].contains("`/v`"),
            "{}",
            warnings[0]
        );
    }

    /// The other side of that rule. A false "can never match" is worse than no warning -- it is one
    /// more line nobody reads -- so anything the list does not settle stays quiet.
    #[test]
    fn what_the_list_does_not_settle_stays_quiet() {
        // `/api/v2/` outranks `^~ /api` inside the pattern's own `/api/v2/...` paths, so the
        // pattern does get its turn there.
        assert!(
            unreachable_locations(&[
                loc_at(MatchKind::PrefixStop, "/api"),
                loc_at(MatchKind::Regex, "^/api/v2/.*\\.json$"),
                loc_at(MatchKind::Prefix, "/api/v2/"),
            ])
            .is_empty()
        );
        // `^~ /api` says nothing about paths starting with `/v`.
        assert!(
            unreachable_locations(&[
                loc_at(MatchKind::PrefixStop, "/api"),
                loc_at(MatchKind::Regex, "^/v[0-9]+/"),
            ])
            .is_empty()
        );
        // A pattern that commits to no literal prefix cannot be ruled out from its text.
        assert!(
            unreachable_locations(&[
                loc_at(MatchKind::PrefixStop, "/"),
                loc_at(MatchKind::Regex, "(?i)^/LEGACY"),
            ])
            .is_empty()
        );
        // A `^~` that lost its own path to an earlier plain prefix stops nothing, so it kills no
        // pattern -- it is only unreachable itself, which the duplicate rule above reports.
        let warnings = unreachable_locations(&[
            loc_at(MatchKind::Prefix, "/"),
            loc_at(MatchKind::PrefixStop, "/"),
            loc_at(MatchKind::Regex, "^/v[0-9]+/"),
        ]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].starts_with("location #1:"), "{}", warnings[0]);
    }

    /// The shape `conf/conf.d/example.yaml` ships: a working configuration has to be quiet, or the
    /// warning is noise by the second `check`.
    #[test]
    fn the_shipped_shape_has_no_unreachable_locations() {
        assert!(
            unreachable_locations(&[
                loc_at(MatchKind::Exact, "/api/ping"),
                loc_at(MatchKind::PrefixStop, "/api"),
                loc_at(MatchKind::Regex, "^/v[0-9]+/"),
                loc_at(MatchKind::Regex, "^/legacy/(.*)$"),
                loc_at(MatchKind::Regex, "^/old-site$"),
                loc_at(MatchKind::Prefix, "/assets/"),
                loc_at(MatchKind::Prefix, "/files/"),
                loc_at(MatchKind::Prefix, "/app/"),
                loc_at(MatchKind::Prefix, "/upload"),
                loc_at(MatchKind::Prefix, "/"),
            ])
            .is_empty()
        );
    }

    #[test]
    fn a_pattern_commits_only_to_what_it_cannot_match_without() {
        assert_eq!(regex_literal_prefix("^/v[0-9]+/"), Some("/v"));
        assert_eq!(regex_literal_prefix("^/legacy/(.*)$"), Some("/legacy/"));
        assert_eq!(regex_literal_prefix("^/old-site$"), Some("/old-site"));
        assert_eq!(
            regex_literal_prefix("^/assets/app\\.css"),
            Some("/assets/app")
        );
        // The naive "cut at the first metacharacter" answer for these three is a literal the
        // pattern does not require, and skipping a pattern that should have matched is a misroute.
        assert_eq!(regex_literal_prefix("^~?/opt/x"), None);
        assert_eq!(regex_literal_prefix("^/ab?c"), Some("/a"));
        assert_eq!(regex_literal_prefix("^/a{0,2}b"), Some("/"));
        assert_eq!(regex_literal_prefix("^(ab)?c"), None);
        // Unanchored, alternation and flag groups give up entirely.
        assert_eq!(regex_literal_prefix("unanchored"), None);
        assert_eq!(regex_literal_prefix("^/a|b"), None);
        assert_eq!(regex_literal_prefix("(?i)^/LEGACY"), None);
        // A literal that would be cut inside a multi-byte character is cut before it instead.
        assert_eq!(regex_literal_prefix("^/café?"), Some("/caf"));
    }

    /// Every path a request could plausibly carry, matched by both the compiled tree and the
    /// transcription above, over the table with every trap in it.
    #[test]
    fn the_route_tree_agrees_with_the_precedence_it_replaced() {
        let table = precedence_table();
        let spec: Vec<Spec> = table
            .iter()
            .map(|(matching, path)| Spec {
                matching: *matching,
                path: (*path).into(),
                regex: (*matching == MatchKind::Regex).then(|| Regex::new(path).expect("compiles")),
            })
            .collect();
        let site = build(&gated_site(
            table
                .iter()
                .map(|(matching, path)| LocationConfig {
                    matching: *matching,
                    path: (*path).into(),
                    upstream: Some("x".into()),
                    ..Default::default()
                })
                .collect(),
        ));

        let atoms = [
            "",
            "/",
            "//",
            "/a",
            "/ab",
            "/abc",
            "/api",
            "/api/",
            "/api/ping",
            "/api/ping/",
            "/api/v2/",
            "/api/v2/x",
            "/app/",
            "/assets/",
            "/assets/v2",
            "/assets/v2/app.css",
            "/deep/nested/path.css",
            "/legacy",
            "/legacy/anything",
            "/LEGACY/x",
            "/old-site",
            "/opt/x",
            "/~?/opt/x",
            "/unanchored",
            "/upload",
            "/upload/x",
            "/v1/",
            "/v1/licenses/status",
            "x unanchored y",
        ];
        for first in atoms {
            for second in atoms {
                let path = format!("{first}{second}");
                assert_eq!(
                    site.match_location(&path).map(|route| route.index),
                    documented_precedence(&spec, &path),
                    "`{path}`"
                );
            }
        }
    }
}

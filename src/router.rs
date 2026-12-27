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
    MatchKind, ReturnRule, RewriteRule, SiteConfig, byte_size,
};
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
    pub matching: MatchKind,
    pub path: String,
    pub regex: Option<Regex>,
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
}

/// One configured header override.
pub struct HeaderEdit {
    pub wire: Bytes,
    pub value: HeaderValue,
}

pub struct Site {
    pub name: Arc<str>,
    pub patterns: Vec<NamePattern>,
    pub locations: Vec<Location>,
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
            match build_site(sc, &cfg.server.access_log, listen_id, real_ip.clone()) {
                Ok(site) => {
                    let site = Arc::new(site);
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
        if errors.is_empty() {
            Ok(table)
        } else {
            Err(errors)
        }
    }

    pub fn find(&self, host: &str) -> Option<Arc<Site>> {
        let host = normalize_host(host);
        if let Some(site) = self.exact.get(host.as_ref()) {
            return Some(site.clone());
        }
        for (suffix, site) in &self.wildcard {
            if host.ends_with(suffix.as_str()) && host.len() > suffix.len() {
                return Some(site.clone());
            }
        }
        for (re, site) in &self.regex {
            if re.is_match(&host) {
                return Some(site.clone());
            }
        }
        if self.exact.contains_key("*") {
            return self.exact.get("*").cloned();
        }
        self.default.clone()
    }

    /// Every site this listener serves, for the metrics scrape. The same site can be reachable
    /// both by name and as the listener's default, so each distinct one is reported once.
    pub fn sites(&self) -> Vec<Arc<Site>> {
        let mut seen: Vec<*const Site> = Vec::new();
        let mut out: Vec<Arc<Site>> = Vec::new();
        for site in self
            .exact
            .values()
            .chain(self.wildcard.iter().map(|(_, site)| site))
            .chain(self.default.iter())
        {
            let key = Arc::as_ptr(site);
            if !seen.contains(&key) {
                seen.push(key);
                out.push(Arc::clone(site));
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn site_count(&self) -> usize {
        let mut names: Vec<&str> = Vec::new();
        for site in self.exact.values() {
            names.push(site.name.as_ref());
        }
        for (_, site) in &self.wildcard {
            names.push(site.name.as_ref());
        }
        for (_, site) in &self.regex {
            names.push(site.name.as_ref());
        }
        if let Some(site) = &self.default {
            names.push(site.name.as_ref());
        }
        names.sort_unstable();
        names.dedup();
        names.len()
    }
}

fn build_site(
    sc: &SiteConfig,
    defaults: &AccessLog,
    listen_id: &str,
    real_ip: Arc<RealIp>,
) -> Result<Site, String> {
    let mut patterns = Vec::with_capacity(sc.server_names.len());
    for name in &sc.server_names {
        if let Some(pat) = name.strip_prefix('~') {
            // Hostnames are case-insensitive and the host is lowercased before matching, so a
            // pattern written with capitals has to match case-insensitively or it never fires.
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
    for lc in &sc.locations {
        locations
            .push(build_location(lc, &inherited).map_err(|e| format!("site `{}`: {e}", sc.name))?);
    }
    let max_body_size = sc
        .max_body_size
        .as_deref()
        .map(|raw| byte_size(&format!("site `{}`", sc.name), "max_body_size", raw))
        .transpose()?;
    Ok(Site {
        name: sc.name.as_str().into(),
        patterns,
        locations,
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

fn build_location(lc: &LocationConfig, inherited: &Inherited<'_>) -> Result<Location, String> {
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
    Ok(Location {
        matching: lc.matching,
        path: lc.path.clone(),
        regex,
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
        static_site: build_static(lc),
        rewrite: build_rewrite(lc)?,
        redirect_https: lc.redirect_https,
        max_body_size: lc
            .max_body_size
            .as_deref()
            .map(|raw| byte_size(&format!("location `{}`", lc.path), "max_body_size", raw))
            .transpose()?,
        connect_timeout: lc.connect_timeout,
        read_timeout: lc.read_timeout,
        write_timeout: lc.write_timeout,
        cache,
        codings,
    })
}

fn build_static(lc: &LocationConfig) -> Option<StaticSite> {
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
        base_canon: OnceLock::new(),
        resolve_cache: ResolveCache::default(),
        header_cache: Default::default(),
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

/// nginx-style location precedence: `exact` wins, then `prefix_stop` (`^~`) on the longest
/// matching prefix, then `regex` in declaration order, then the longest plain prefix.
///
/// Returns the index into [`Site::locations`].
pub fn match_location(site: &Site, path: &str) -> Option<usize> {
    let mut best: Option<usize> = None;
    let mut best_len = 0usize;

    for (i, loc) in site.locations.iter().enumerate() {
        match loc.matching {
            MatchKind::Exact => {
                if loc.path == path {
                    return Some(i);
                }
            }
            MatchKind::Prefix | MatchKind::PrefixStop => {
                if loc.path.len() > best_len
                    && path.len() >= loc.path.len()
                    && path.as_bytes()[..loc.path.len()] == *loc.path.as_bytes()
                {
                    best = Some(i);
                    best_len = loc.path.len();
                }
            }
            MatchKind::Regex => {}
        }
    }

    if let Some(i) = best
        && site.locations[i].matching == MatchKind::PrefixStop
    {
        return Some(i);
    }

    for (i, loc) in site.locations.iter().enumerate() {
        if loc.matching == MatchKind::Regex
            && let Some(re) = &loc.regex
            && re.is_match(path)
        {
            return Some(i);
        }
    }

    best
}

/// Lowercase, drop the port, drop the root dot: `API.Example.com:8443` → `api.example.com`.
///
/// Borrows unless something actually has to change. Every request routes by this (`SiteTable::find`)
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
        )
        .expect("the site builds");
        let NamePattern::Regex(pattern) = &site.patterns[0] else {
            panic!("a `~` server name compiles to a regex pattern");
        };
        assert!(pattern.is_match("api.example.com"));
        assert!(pattern.is_match("API.EXAMPLE.COM"));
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
        )
        .expect("the site builds")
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
            match_location(&site, raw),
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
        assert_eq!(match_location(&site, &normalized), Some(0));
        assert!(
            !site.locations[0].acl.allows(loopback),
            "so the guard the site wrote is the one that answers"
        );
    }
}

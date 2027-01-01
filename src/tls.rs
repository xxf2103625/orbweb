//! Certificate store and per-connection SNI selection.
//!
//! One listener used to mean one certificate: `main.rs` handed `TlsSettings::intermediate()` a
//! path pair and pingora baked them into the acceptor at start-up. Serving several domains on one
//! address needs a certificate chosen per connection, and an ACME renewal has to become live
//! without rebuilding the listener. Both are the same mechanism: a callback that runs inside the
//! handshake and picks from a table that can be swapped at any time.
//!
//! pingora 0.9.1 gives that callback through [`TlsAccept`]. Note what the two constructors do:
//! `TlsSettings::intermediate(cert, key)` sets the certificate and `callbacks: None`;
//! `TlsSettings::with_callbacks(cb)` sets the callback and installs *no* certificate. orbweb uses
//! `with_callbacks` and **leaves the acceptor empty**: the callback installs exactly one pair on
//! every handshake, including the no-SNI case, where it installs the listener's own pair.
//!
//! Nothing may sit on the acceptor beside the pair the callback picks. openssl keeps a certificate
//! per key type and chooses among all of them by the client's `signature_algorithms`, so a default
//! RSA certificate on the acceptor competes with the EC certificate the store picked -- and wins
//! whenever the client's ranking prefers it. That is how a browser asking for one site got another
//! site's certificate while `openssl s_client` with its own defaults saw the right one: the wrong
//! answer depended on the client's signature algorithms, not on the name it asked for.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use openssl::asn1::{Asn1Time, Asn1TimeRef};
use openssl::error::ErrorStack;
use openssl::pkey::{PKey, Private};
use openssl::ssl::{NameType, Ssl};
use openssl::x509::{X509, X509Ref};
// The three handshake mutations come from pingora's own compatibility layer rather than from
// `openssl` directly: that is how pingora sets a certificate in `TlsAccept`, and the same calls
// are what a `boringssl` build of pingora would run. The types around them are `openssl`'s, which
// is what the `openssl` feature of pingora is built on.
use openssl::ssl::{AlpnError, select_next_proto};
use pingora::listeners::TlsAccept;
use pingora::listeners::tls::TlsSettings;
use pingora::protocols::tls::TlsRef;
use pingora::tls::ext::{ssl_add_chain_cert, ssl_use_certificate, ssl_use_private_key};
use pingora::tls::ssl::SslVerifyMode;

use crate::config::{ClientAuth, Config, SiteConfig};
use crate::router::normalize_host;
use crate::tlsalpn::{self, Answers};

/// Who put a certificate in the store, which is the only thing that says who may take it away
/// again. A reload replaces the sites it read `tls:` for and must not touch what ACME issued; the
/// renewal sweep renews what it issued and must not touch what a configuration file points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    /// `listen[].tls` -- the listener's default, filed under the names printed on it.
    Listener,
    /// Issued by the ACME CA (`server.auto_tls`), renewed by the sweep.
    Acme,
    /// `sites[].tls` -- a certificate someone else issued, pointed at from the configuration.
    Config,
}

impl Origin {
    pub fn as_str(&self) -> &'static str {
        match self {
            Origin::Listener => "listener",
            Origin::Acme => "acme",
            Origin::Config => "config",
        }
    }
}

/// One certificate and the key it was issued with, parsed once so a handshake does no file I/O
/// and no PEM decoding.
pub struct CertPair {
    /// The leaf, kept separate because `ssl_use_certificate` takes exactly one certificate and
    /// the rest go in through `add_chain_cert` below.
    leaf: X509,
    /// The intermediates from the bundle, in the order they were stored. A Let's Encrypt leaf is
    /// useless on its own: browsers that have not cached ISRG Root X1's intermediate fail the
    /// handshake, which looks like a broken certificate rather than a missing link.
    chain: Vec<X509>,
    key: PKey<Private>,
    /// Absolute Unix seconds. openssl only exposes `Asn1Time` differences, never an absolute
    /// timestamp, so the difference against "now" is converted once at load: keeping the
    /// difference instead would freeze the countdown at the moment the certificate was read.
    not_after: i64,
    not_before: i64,
    /// `CN=`/`OU=` form of the issuer, for `/certs`: "who issued this" is the first question when
    /// a handshake serves the wrong certificate.
    issuer: String,
    serial: String,
    /// Subject alternative names, as stored on the certificate — the ground truth that the
    /// configured `server_names` should agree with.
    pub names: Vec<String>,
    /// Who owns this entry; see [`Origin`].
    pub origin: Origin,
}

impl CertPair {
    /// Seconds until `not_after`, negative once expired.
    pub fn seconds_left(&self) -> i64 {
        self.not_after - unix_now()
    }

    pub fn not_after_unix(&self) -> i64 {
        self.not_after
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }

    pub fn origin(&self) -> Origin {
        self.origin
    }
}

/// Names, issuer, serial and expiry — never the key or the DER, so a certificate that ends up in
/// a log line or a test failure says something an operator can act on.
impl std::fmt::Debug for CertPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CertPair")
            .field("names", &self.names)
            .field("issuer", &self.issuer)
            .field("serial", &self.serial)
            .field("not_after", &self.not_after)
            .field("intermediates", &self.chain.len())
            .field("origin", &self.origin)
            .finish()
    }
}

/// `Asn1Time` has no absolute accessor, so every timestamp in this module is taken relative to
/// this instant and converted at load.
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Absolute Unix seconds for a certificate timestamp.
///
/// The argument order of the wrapper matters: `a.diff(b)` hands `a` to openssl as `from` and `b`
/// as `to`, so it is **`b - a`** — the opposite of what reading `self.diff(other)` suggests.
/// Asking `now.diff(not_after)` is therefore "how far from now to expiry", which is the sign a
/// countdown needs. (Verified against a certificate 30 days out: the other order reports
/// −2592000.)
fn to_unix(when: &Asn1TimeRef) -> Result<i64, String> {
    let now = Asn1Time::days_from_now(0).map_err(|e| format!("clock: {e}"))?;
    let diff = now
        .diff(when)
        .map_err(|e| format!("certificate time: {e}"))?;
    // `secs` is always the sub-day remainder and carries the sign of `days`, so an already expired
    // certificate counts down past zero instead of wrapping.
    Ok(unix_now() + i64::from(diff.days) * 86_400 + i64::from(diff.secs))
}

impl CertPair {
    /// Parse a PEM bundle (leaf first, then intermediates) and its key.
    ///
    /// `origin` says who is handing these bytes over: nothing in a PEM bundle says whether the CA
    /// wrote the file or a human pointed at it, and that is exactly what decides who may replace it.
    pub fn from_pem(chain_pem: &[u8], key_pem: &[u8], origin: Origin) -> Result<CertPair, String> {
        let certs = X509::stack_from_pem(chain_pem).map_err(|e| format!("certificate: {e}"))?;
        let mut certs = certs.into_iter();
        let leaf = certs
            .next()
            .ok_or("certificate file holds no certificate")?;
        let chain = certs.collect();
        let key = PKey::private_key_from_pem(key_pem).map_err(|e| format!("private key: {e}"))?;
        let pair = CertPair::assemble(leaf, chain, key, origin)?;
        // Checked here rather than only in [`CertPair::from_files`], because both paths lead into
        // the store: a certificate the ACME CA handed back that is already expired — a clock that
        // drifted, a CA configured wrong — must not replace the one that still works.
        pair.sanity()?;
        Ok(pair)
    }

    /// Read the pair from disk. Files are read in full, so a renewal that writes a temporary file
    /// and renames it is always read whole.
    pub fn from_files(
        cert_path: &Path,
        key_path: &Path,
        origin: Origin,
    ) -> Result<CertPair, String> {
        let chain = fs::read(cert_path).map_err(|e| format!("{}: {e}", cert_path.display()))?;
        let key = fs::read(key_path).map_err(|e| format!("{}: {e}", key_path.display()))?;
        // `from_pem` already refuses a key that is not this certificate's, so the only thing left
        // to say here is which two files were mismatched.
        let pair = CertPair::from_pem(&chain, &key, origin).map_err(|e| {
            if e.contains("not a pair") {
                format!(
                    "{} does not match {}",
                    key_path.display(),
                    cert_path.display()
                )
            } else {
                e
            }
        })?;
        Ok(pair)
    }

    fn assemble(
        leaf: X509,
        chain: Vec<X509>,
        key: PKey<Private>,
        origin: Origin,
    ) -> Result<CertPair, String> {
        if !key_matches(&leaf, &key) {
            return Err("the certificate and the private key are not a pair".to_string());
        }
        let not_after = to_unix(leaf.not_after())?;
        let not_before = to_unix(leaf.not_before())?;
        let issuer = format!("{:?}", leaf.issuer_name());
        let serial = leaf
            .serial_number()
            .to_bn()
            .and_then(|bn| bn.to_hex_str())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let names = leaf
            .subject_alt_names()
            .map(|names| {
                names
                    .iter()
                    .filter_map(|n| n.dnsname().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok(CertPair {
            leaf,
            chain,
            key,
            not_after,
            not_before,
            issuer,
            serial,
            names,
            origin,
        })
    }

    /// Reject what a handshake would reject later, at the moment we load it.
    fn sanity(&self) -> Result<(), String> {
        if self.not_after <= unix_now() {
            return Err(format!(
                "certificate expired {}s ago",
                unix_now() - self.not_after
            ));
        }
        if self.not_before > unix_now() + 86_400 {
            return Err("certificate is not valid yet".to_string());
        }
        Ok(())
    }
}

/// Whether a key belongs to a certificate, by comparing the public keys rather than trusting
/// that the two paths in the configuration were meant to be a pair. openssl's own
/// `X509_check_private_key` is only exposed on an `SslContext` here, and building a context to ask
/// one question is more machinery than the answer is worth.
fn key_matches(cert: &X509Ref, key: &PKey<Private>) -> bool {
    match (cert.public_key(), key.public_key_to_der()) {
        (Ok(cert_key), Ok(key_der)) => cert_key
            .public_key_to_der()
            .map(|der| der == key_der)
            .unwrap_or(false),
        _ => false,
    }
}

/// Certificates by the name they were issued for, swappable while the process serves.
///
/// Keys are normalized the same way `SiteTable` normalizes `Host`, so `WWW.Example.COM.` and
/// `www.example.com` reach the same entry. Wildcards keep the `*.` label they were issued with
/// (`*.example.com`), because that is what an ACME order names them as.
pub(crate) type CertMap = BTreeMap<String, Arc<CertPair>>;

pub struct CertStore {
    by_name: ArcSwap<CertMap>,
    runtime: OnceLock<Arc<ArcSwap<crate::reload::RuntimeGeneration>>>,
    write_lock: Mutex<()>,
    /// Handshakes that asked for a name the store has nothing for, which is to say handshakes that
    /// failed. Usually a site was added and its name never got a certificate -- the counter is how
    /// that shows up in `/certs` instead of in a support ticket.
    unmatched: AtomicU64,
}

impl CertStore {
    pub fn empty() -> CertStore {
        CertStore {
            by_name: ArcSwap::from_pointee(BTreeMap::new()),
            runtime: OnceLock::new(),
            write_lock: Mutex::new(()),
            unmatched: AtomicU64::new(0),
        }
    }

    /// Replace the entry for `name`, keeping every other entry. Copy-on-write: the map holds a
    /// handful of entries, so cloning it is cheaper than a lock a handshake would have to wait on.
    pub fn insert(&self, name: &str, pair: Arc<CertPair>) {
        let name = normalize_host(name);
        self.insert_normalized(&name, pair);
    }

    /// As [`CertStore::insert`], for a name that is already normalized (an ACME order's
    /// identifiers come back from the CA in the form they were sent in).
    pub fn insert_normalized(&self, name: &str, pair: Arc<CertPair>) {
        self.insert_many(std::iter::once(name), pair);
    }

    /// Publish all names of one certificate together. Explicit site certificates take precedence
    /// over ACME, which takes precedence over listener defaults; same-origin writes are last-wins.
    pub(crate) fn insert_many<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
        pair: Arc<CertPair>,
    ) {
        let _lock = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = (*self.snapshot()).clone();
        for name in names {
            let name = normalize_host(name).into_owned();
            if map.get(&name).is_none_or(|old| old.origin <= pair.origin) {
                map.insert(name, Arc::clone(&pair));
            }
        }
        self.publish_certs(Arc::new(map));
    }

    /// Make `entries` exactly what `owner` files, in one swap, and say which names it held before
    /// and this set drops.
    ///
    /// A reload replaces what the configuration file points at: a site that lost its `tls:`, or a
    /// name that left `server_names`, must stop answering with the certificate it no longer claims.
    /// Filtering the sweep by `owner` is what keeps that from also deleting the certificate ACME
    /// issued for the same name on another site.
    ///
    /// One clone of the map for the whole set, and one store: [`Self::insert`] is the per-name form
    /// for the handshake-time install -- an ACME order finishing with one certificate -- and a
    /// configuration install is not per-name work. Inserting name by name is quadratic in the number
    /// of names, and it lets a handshake land between two inserts and resolve a name against a
    /// half-installed configuration: the site whose pair has not been filed yet gets whatever the
    /// store held a moment ago, which after a withdrawal can be nothing.
    pub fn replace_owned(
        &self,
        owner: Origin,
        entries: Vec<(String, Arc<CertPair>)>,
    ) -> Vec<String> {
        let _lock = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = (*self.snapshot()).clone();
        let gone = replace_owned_map(&mut map, owner, entries);
        self.publish_certs(Arc::new(map));
        gone
    }

    /// Exact name, then the wildcard that covers it — the same precedence as `server_names`.
    pub fn lookup(&self, host: &str) -> Option<Arc<CertPair>> {
        lookup_map(&self.snapshot(), host)
    }

    pub fn len(&self) -> usize {
        self.snapshot().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn unmatched_count(&self) -> u64 {
        self.unmatched.load(Ordering::Relaxed)
    }

    /// Snapshot for `/certs` and for the renewal sweep, which must not hold anything while it
    /// talks to the CA.
    pub fn snapshot(&self) -> Arc<BTreeMap<String, Arc<CertPair>>> {
        match self.runtime.get() {
            Some(runtime) => Arc::clone(&runtime.load().certs),
            None => self.by_name.load_full(),
        }
    }

    pub(crate) fn bind_runtime(&self, runtime: Arc<ArcSwap<crate::reload::RuntimeGeneration>>) {
        let _lock = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            self.runtime.set(runtime).is_ok(),
            "certificate store already bound to a runtime"
        );
    }

    /// Caller holds `write_lock`, shared with ACME and configuration publication.
    fn publish_certs(&self, certs: Arc<CertMap>) {
        if let Some(runtime) = self.runtime.get() {
            let previous = runtime.load_full();
            runtime.store(Arc::new(crate::reload::RuntimeGeneration {
                tables: previous.tables.clone(),
                pools: Arc::clone(&previous.pools),
                certs,
            }));
        } else {
            self.by_name.store(certs);
        }
    }

    pub(crate) fn publish_runtime(
        &self,
        tables: Vec<Arc<crate::router::SiteTable>>,
        pools: Arc<crate::pool::PoolGeneration>,
        entries: Vec<(String, Arc<CertPair>)>,
    ) {
        let _lock = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = (*self.snapshot()).clone();
        let gone = replace_owned_map(&mut map, Origin::Config, entries);
        let runtime = self
            .runtime
            .get()
            .expect("runtime initialized before reload");
        runtime.store(Arc::new(crate::reload::RuntimeGeneration {
            tables,
            pools,
            certs: Arc::new(map),
        }));
        for name in gone {
            log::info!("certificate for {name} withdrawn: no enabled site points at it any more");
        }
    }
}

fn replace_owned_map(
    map: &mut CertMap,
    owner: Origin,
    entries: Vec<(String, Arc<CertPair>)>,
) -> Vec<String> {
    let mut keep = BTreeSet::new();
    for (name, pair) in entries {
        let name = normalize_host(&name).into_owned();
        keep.insert(name.clone());
        if map.get(&name).is_none_or(|old| old.origin <= pair.origin) {
            map.insert(name, pair);
        }
    }
    let gone: Vec<String> = map
        .iter()
        .filter(|(name, pair)| pair.origin == owner && !keep.contains(name.as_str()))
        .map(|(name, _)| name.clone())
        .collect();
    for name in &gone {
        map.remove(name);
    }
    gone
}

fn lookup_map(map: &CertMap, host: &str) -> Option<Arc<CertPair>> {
    let host = normalize_host(host);
    map.get(host.as_ref()).cloned().or_else(|| {
        host.split_once('.')
            .and_then(|(_, suffix)| map.get(&format!("*.{suffix}")).cloned())
    })
}

// TLS 1.2 and TLS 1.3 call the certificate and ALPN hooks in opposite orders. Pin once in
// whichever hook runs first so one handshake never combines two certificate snapshots.
static HANDSHAKE_CERTS: LazyLock<openssl::ex_data::Index<Ssl, Arc<CertMap>>> =
    LazyLock::new(|| Ssl::new_ex_index().expect("allocate TLS certificate snapshot index"));

fn handshake_certs(ssl: &mut TlsRef, store: &CertStore) -> Arc<CertMap> {
    if let Some(certs) = ssl.ex_data(*HANDSHAKE_CERTS) {
        return Arc::clone(certs);
    }
    let certs = store.snapshot();
    ssl.set_ex_data(*HANDSHAKE_CERTS, Arc::clone(&certs));
    certs
}

/// Whether `pair` carries `name`, the way a handshake would use it: the name itself, or the
/// wildcard that covers it.
///
/// [`crate::acme::covers`] compares names exactly, because an ACME order is filed with exactly the
/// identifiers it asks for. Here the question is different: a site listing `a.example.com` with a
/// `*.example.com` certificate is served correctly, and saying "not on the certificate" about it
/// would be a warning nobody should have to read.
fn covers_name(pair: &CertPair, name: &str) -> bool {
    if pair.names.iter().any(|san| san.eq_ignore_ascii_case(name)) {
        return true;
    }
    match name.split_once('.') {
        Some((_, suffix)) => pair
            .names
            .iter()
            .any(|san| san.eq_ignore_ascii_case(&format!("*.{suffix}"))),
        None => false,
    }
}

/// File every `sites[].tls` certificate in `store` under its site's names, and report which names
/// that covers now.
///
/// Run at start-up, before the listeners are built so the first handshake already has the pair, and
/// on every reload. That second call is what makes these certificates reloadable while
/// `listen[].tls` is structural: the store is a table a handshake reads, not material baked into an
/// acceptor.
///
/// Enabled sites with an explicit name not covered by the certificate are rejected before the
/// store changes. Disabled sites are skipped; listener defaults and pending ACME sites do not
/// supply a `sites[].tls` pair and are not subject to this check.
pub fn install_site_certs(cfg: &Config, store: &CertStore) -> Result<(), Vec<String>> {
    let entries = prepare_site_certs(cfg)?;
    commit_site_certs(store, entries);
    Ok(())
}

pub(crate) fn prepare_site_certs(
    cfg: &Config,
) -> Result<Vec<(String, Arc<CertPair>)>, Vec<String>> {
    // Read every pair before touching the store: a configuration with one unreadable certificate
    // should leave the store as it was, not half-swapped, because the caller rejects the whole
    // change and keeps serving the old one.
    let mut loaded: Vec<(&SiteConfig, Arc<CertPair>)> = Vec::new();
    let mut errors = Vec::new();
    for site in &cfg.sites {
        let Some(tls) = site.tls.as_ref().filter(|_| site.enabled) else {
            continue;
        };
        match CertPair::from_files(&tls.cert, &tls.key, Origin::Config) {
            Ok(pair) => loaded.push((site, Arc::new(pair))),
            Err(e) => errors.push(format!("site `{}`: tls: {e}", site.name)),
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    // Filed, then withdrawn, in one swap: see [`CertStore::replace_owned`].
    let mut entries: Vec<(String, Arc<CertPair>)> = Vec::new();
    for (site, pair) in loaded {
        let cert_path = site
            .tls
            .as_ref()
            .map(|t| t.cert.clone())
            .unwrap_or_default();
        for name in &site.server_names {
            // `validate` refuses regex names outright and warns about the catch-all; skipping both
            // here keeps a half-written site from filing a certificate under a name no Host can be.
            if name.starts_with('~') || name == "*" {
                continue;
            }
            if !covers_name(&pair, &normalize_host(name)) {
                errors.push(format!(
                    "site `{}`: `{name}` is not covered by the certificate at {}",
                    site.name,
                    cert_path.display()
                ));
                continue;
            }
            entries.push((normalize_host(name).into_owned(), Arc::clone(&pair)));
        }
        log::debug!(
            "site {}: tls {} filed for {} ({} name(s) on the certificate)",
            site.name,
            cert_path.display(),
            site.server_names.join(", "),
            pair.names.len()
        );
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(entries)
}

pub(crate) fn commit_site_certs(store: &CertStore, entries: Vec<(String, Arc<CertPair>)>) {
    for name in store.replace_owned(Origin::Config, entries) {
        log::info!("certificate for {name} withdrawn: no enabled site points at it any more");
    }
}

/// What a handshake's SNI resolves to. Separate from the callback so the rule can be tested without
/// a handshake.
pub enum Pick {
    /// The client named nothing: there is no name to match, so the listener's own pair answers.
    NoSni,
    /// The name this handshake asked for, and the pair that covers it.
    For(Arc<CertPair>),
    /// The client named something this listener has nothing for.
    Unmatched,
}

/// The rule: a name is answered only by a certificate that covers it.
///
/// `Unmatched` installs nothing, so the handshake fails with openssl's "no certificate set" and the
/// client sees a handshake failure that points at this name. Serving the listener's own certificate
/// there was worse than failing: the browser reported that the server could not prove it was
/// `www.backrun.cn` because its certificate came from `www.rust-doc.com`, which reads like a
/// misissued certificate or an interception and sends the operator looking at the wrong thing.
#[cfg(test)]
pub fn pick(store: &CertStore, sni: Option<&str>) -> Pick {
    let Some(host) = sni.map(str::to_ascii_lowercase) else {
        return Pick::NoSni;
    };
    pick_from(&store.snapshot(), &host)
}

fn pick_from(map: &CertMap, host: &str) -> Pick {
    match lookup_map(map, host) {
        Some(pair) => Pick::For(pair),
        None => Pick::Unmatched,
    }
}

/// What a finished handshake says about the client's own certificate.
///
/// Filed on the connection by [`SniSelector::handshake_complete_callback`] -- pingora keeps whatever
/// that callback returns in `SslDigest::extension` -- and read back per request, which is the right
/// shape: the certificate belongs to the connection, so every request on a multiplexed h2 connection
/// answers with the same one.
pub enum ClientTls {
    /// The endpoint asked and this client sent nothing.
    NoCertificate,
    /// A certificate that chains to the listener's `client_ca`, carrying its subject in RFC 2253
    /// form (`CN=bot,O=lab`) -- the form nginx prints as `$ssl_client_s_dn`.
    Accepted(String),
}

impl ClientTls {
    /// The word for the access line's `mtls=` column.
    pub fn state(&self) -> &'static str {
        match self {
            ClientTls::NoCertificate => "none",
            ClientTls::Accepted(_) => "ok",
        }
    }

    pub fn subject(&self) -> Option<&str> {
        match self {
            ClientTls::NoCertificate => None,
            ClientTls::Accepted(subject) => Some(subject.as_str()),
        }
    }
}

/// Put a listener's client-certificate policy on its acceptor.
///
/// Four separate openssl knobs: the trust store the chain is built against (`set_ca_file`), the CA
/// names sent in the `CertificateRequest` (`add_client_ca`), the verify mode, and the signature
/// algorithms the request offers ([`CLIENT_SIGALGS`]). Only the third differs between `optional` and
/// `required`, which is why a client that sends a certificate this listener cannot verify dies in
/// both modes while a client that sends none survives one of them.
pub fn apply_client_auth(
    listen: &str,
    settings: &mut TlsSettings,
    bundle: &Path,
    auth: ClientAuth,
) -> Result<(), String> {
    let at = |what: &str, e: &ErrorStack| {
        format!(
            "listen {listen}: tls.client_ca {} {what}: {}",
            bundle.display(),
            summarize(e)
        )
    };
    let pem = fs::read(bundle)
        .map_err(|e| format!("listen {listen}: tls.client_ca {}: {e}", bundle.display()))?;
    let certs = X509::stack_from_pem(&pem).map_err(|e| at("is not a PEM bundle", &e))?;
    if certs.is_empty() {
        return Err(format!(
            "listen {listen}: tls.client_ca {} holds no certificate",
            bundle.display()
        ));
    }
    // The store openssl verifies *peers* against. Nothing here touches the listener's own chain:
    // this acceptor never verifies a server certificate, it presents one.
    settings
        .set_ca_file(bundle)
        .map_err(|e| at("cannot be loaded", &e))?;
    // Without these names a client holding several client certificates -- a browser with a smart
    // card, an SDK with a per-service bundle -- has nothing to choose against and may answer with
    // one this listener cannot verify. nginx sends the list for the same reason.
    for cert in &certs {
        settings
            .add_client_ca(cert)
            .map_err(|e| at("cannot be added", &e))?;
    }
    let mut mode = SslVerifyMode::PEER;
    if matches!(auth, ClientAuth::Required) {
        mode |= SslVerifyMode::FAIL_IF_NO_PEER_CERT;
    }
    settings.set_verify(mode);
    set_client_sigalgs(listen, settings)?;
    Ok(())
}

/// The signatures a listener that asks for certificates will accept, and therefore the list it
/// writes into its `CertificateRequest`.
const CLIENT_SIGALGS: &str = "RSA+SHA256:RSA+SHA384:RSA+SHA512:RSA-PSS+SHA256:RSA-PSS+SHA384:\
                              RSA-PSS+SHA512:ECDSA+SHA256:ECDSA+SHA384:ECDSA+SHA512:ED25519";

fn set_client_sigalgs(listen: &str, settings: &mut TlsSettings) -> Result<(), String> {
    // A default openssl 4.x request carries its whole table -- measured 33 entries, the last twelve
    // SLH-DSA -- and LibreSSL caps a signature-algorithm list at 32 entries: a longer one is answered
    // with `decode_error`, so the connection dies inside the handshake and no HTTP is ever spoken. The
    // client that hits this is the `curl` macOS ships, whose TLS stack is LibreSSL
    // (libressl/portable#1446; the same failure seen from the client side in
    // egao1980/http-server-protocol#91). `openssl s_server` sends 21 entries of the same table, which
    // is why the reference server and this listener did not behave alike until this function existed.
    //
    // The list above is what every client of the last decade offers. Post-quantum client certificates
    // are deliberately out: nothing issues them, and putting them back would break the clients named
    // above. Only a listener that asks has one -- an `off` listener sends no request at all, so its
    // own handshake keeps openssl's table.
    settings.set_sigalgs_list(CLIENT_SIGALGS).map_err(|e| {
        format!(
            "listen {listen}: the client signature list `{CLIENT_SIGALGS}` was refused: {}",
            summarize(&e)
        )
    })?;
    Ok(())
}

/// The handshake callback: give this connection the one certificate it asked for.
///
/// Registered on every TLS listener, whether or not anything has been issued yet: with an empty
/// store the listener's own pair is what its names resolve to anyway, because `tls_listener` files
/// that pair in the store under the names printed on it.
pub struct SniSelector {
    store: Arc<CertStore>,
    listen: String,
    /// `tls.cert`/`tls.key` for this listener, for the handshakes that name nothing.
    own: Arc<CertPair>,
    /// Names a TLS-ALPN-01 validation is waiting on, which outrank the store for this handshake.
    alpn: Arc<Answers>,
    /// Whether this listener asks for a client certificate at all; the verify mode itself is on the
    /// acceptor ([`apply_client_auth`]), and this only decides whether a report is worth filing.
    client_auth: ClientAuth,
}

impl SniSelector {
    pub fn new(
        listen: String,
        store: Arc<CertStore>,
        own: Arc<CertPair>,
        alpn: Arc<Answers>,
        client_auth: ClientAuth,
    ) -> SniSelector {
        SniSelector {
            store,
            listen,
            own,
            alpn,
            client_auth,
        }
    }
}

#[async_trait]
impl TlsAccept for SniSelector {
    async fn certificate_callback(&self, ssl: &mut TlsRef) {
        let certs = handshake_certs(ssl, &self.store);
        // Copied out because `servername` borrows `ssl` and installing a certificate mutates it:
        // one small allocation per handshake, next to the several a handshake already makes.
        let sni = ssl
            .servername(NameType::HOST_NAME)
            .map(str::to_ascii_lowercase);
        // A name under TLS-ALPN-01 validation answers with its challenge certificate, whatever the
        // store holds for it: the CA dialled this name right now to read that certificate, and a
        // renewal has a perfectly good real certificate to be mistaken for it.
        //
        // Whether this callback can tell the CA from a browser is a protocol-version question,
        // because openssl orders the two hooks the other way round in TLS 1.3. It processes the
        // ClientHello extensions in one go and negotiates ALPN there (`statem_srvr.c` skips its own
        // `tls_handle_alpn` with "In TLSv1.3 we already did this"), and reaches the certificate
        // callback afterwards, while choosing its parameters; on TLS 1.2 and below the certificate
        // callback comes first and `alpn_select_cb` runs after it. So on TLS 1.3 an ALPN that is
        // already settled and is not the token is a browser, and the challenge certificate would be
        // the wrong thing to send it -- the store's answer for the name is right. On TLS 1.2 and
        // below nothing is negotiated yet, which is the case this branch was written for: install
        // the answer by name and let [`AlpnPicker`], which runs next, put the real certificate back
        // for whoever did not offer the token.
        if let Some(name) = sni.as_deref()
            && let Some(answer) = self.alpn.lookup(name)
            && !alpn_says_not_the_ca(ssl)
        {
            if let Err(e) = answer.install(ssl) {
                log::error!(
                    "listen {}: cannot install the TLS-ALPN-01 answer for {}: {}",
                    self.listen,
                    name,
                    summarize(&e)
                );
            }
            return;
        }
        let pair = match sni
            .as_deref()
            .map(|name| pick_from(&certs, name))
            .unwrap_or(Pick::NoSni)
        {
            Pick::NoSni => Arc::clone(&self.own),
            Pick::For(pair) => pair,
            Pick::Unmatched => {
                // Counted rather than logged once per handshake: a scanner probes one unknown name
                // after another, and `GET /certs` is where the count belongs.
                self.store.unmatched.fetch_add(1, Ordering::Relaxed);
                log::debug!(
                    "listen {}: no certificate for SNI {}; the handshake will fail",
                    self.listen,
                    sni.as_deref().unwrap_or_default()
                );
                return;
            }
        };
        if let Err(e) = install(ssl, &pair) {
            // Better to fail loudly here than to let the handshake go out with the wrong
            // certificate: the client will report a name mismatch, which points at the client's
            // expectation and not at our selection.
            log::error!(
                "listen {}: cannot install the certificate for {}: {}",
                self.listen,
                sni.as_deref().unwrap_or("<no SNI>"),
                summarize(&e)
            );
        }
    }

    /// File the client-certificate answer on the connection so the request layer can read it.
    ///
    /// Returning `None` for a listener that never asks keeps the common path allocation-free: this
    /// runs once per handshake on every TLS listener.
    async fn handshake_complete_callback(
        &self,
        ssl: &TlsRef,
    ) -> Option<Arc<dyn Any + Send + Sync>> {
        if self.client_auth.is_off() {
            return None;
        }
        let Some(cert) = ssl.peer_certificate() else {
            return Some(Arc::new(ClientTls::NoCertificate));
        };
        // `SSL_VERIFY_PEER` is on the acceptor whenever `client_auth` is not `off`, so openssl has
        // already refused a chain it did not like: arriving here with a certificate means it
        // verified. The result is read anyway -- a mode that ever stopped aborting would otherwise
        // start logging unverified subjects as `ok` with nothing to show for it. `X509_V_OK` is 0.
        let verified = ssl.verify_result();
        if verified.as_raw() != 0 {
            log::error!(
                "listen {}: a client certificate reached the request layer unverified ({}); it is \
                 not reported as an identity",
                self.listen,
                verified.error_string()
            );
            return Some(Arc::new(ClientTls::NoCertificate));
        }
        let Some(subject) = subject_line(cert.subject_name()) else {
            log::error!(
                "listen {}: a client certificate's subject could not be printed as RFC 2253; the \
                 request goes on with no identity rather than a made-up one",
                self.listen
            );
            return Some(Arc::new(ClientTls::NoCertificate));
        };
        Some(Arc::new(ClientTls::Accepted(subject)))
    }
}

/// The subject as one line, `CN=bot,O=lab` -- RFC 2253 order (most specific first), which is what
/// nginx's `$ssl_client_s_dn` prints and what a backend splits on.
///
/// Printed by openssl itself (`X509_NAME_print_ex` with `XN_FLAG_RFC2253`, into a memory BIO) rather
/// than assembled from the entries: the flag bundle is what decides the escaping of `,+"\<>;`, the
/// `\XX` form for control and non-ASCII bytes, and the DER dump for an unknown OID, and a hand-rolled
/// version of that would differ from nginx in the cases nobody thinks about. One consequence worth
/// knowing: `ASN1_STRFLGS_ESC_MSB` is part of the bundle, so a name in a non-Latin script comes out
/// as `\E4\B8\AD...` -- pure ASCII, and therefore always a legal header value.
///
/// `None` only when openssl refuses to print the name at all, which is a broken certificate rather
/// than a broken client.
fn subject_line(name: &openssl::x509::X509NameRef) -> Option<String> {
    use foreign_types::ForeignTypeRef;
    use std::ffi::{c_int, c_uint, c_ulong, c_void};
    // `openssl-sys` binds the BIO calls and the name type but not this printer, and it carries no
    // `XN_FLAG_*` macros either; the `openssl` wrapper keeps its BIO module private. So the two
    // missing pieces are declared here, the same move as `SSL_set_cert_cb` in the hook-order test.
    // The wrapper's own printing (`Display` on an owned `X509Name`) uses openssl's one-line flags,
    // which print long field names: `commonName=bot`.
    unsafe extern "C" {
        fn X509_NAME_print_ex(
            out: *mut openssl_sys::BIO,
            nm: *const openssl_sys::X509_NAME,
            indent: c_uint,
            flags: c_ulong,
        ) -> c_int;
    }
    // openssl's own composition, spelled out because bindgen drops the macro. The binary statically
    // links the openssl `openssl-src` builds (4.1.0 here); the values below are from that family's
    // headers -- `asn1.h` 413-488, `x509.h` 327-360, read off a 4.0.3 install -- and have been the
    // layout since 1.1.0 (the pre-1.1 low-bit layout returns -1, which the unit test catches):
    //   ASN1_STRFLGS_RFC2253 = ESC_2253 1 | ESC_CTRL 2 | ESC_MSB 4 | UTF8_CONVERT 0x10
    //                          | DUMP_UNKNOWN 0x100 | DUMP_DER 0x200
    //   XN_FLAG_SEP_COMMA_PLUS (1 << 16) | XN_FLAG_DN_REV (1 << 20) | XN_FLAG_FN_SN 0
    //   XN_FLAG_DUMP_UNKNOWN_FIELDS (1 << 24)
    // Getting this wrong is not a crash: openssl prints a different line or refuses with -1, so the
    // unit test on this function is what checks the arithmetic.
    const XN_FLAG_RFC2253: c_ulong =
        (1 | 2 | 4 | 0x10 | 0x100 | 0x200) | (1 << 16) | (1 << 20) | (1 << 24);

    let bio = unsafe { openssl_sys::BIO_new(openssl_sys::BIO_s_mem()) };
    if bio.is_null() {
        return None;
    }
    let written = unsafe { X509_NAME_print_ex(bio, name.as_ptr(), 0, XN_FLAG_RFC2253) };
    let mut bytes = Vec::new();
    if written >= 0 {
        let mut chunk = [0u8; 256];
        loop {
            let read = unsafe {
                openssl_sys::BIO_read(
                    bio,
                    chunk.as_mut_ptr().cast::<c_void>(),
                    chunk.len() as c_int,
                )
            };
            if read <= 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..read as usize]);
        }
    }
    unsafe { openssl_sys::BIO_free_all(bio) };
    if written < 0 || (bytes.is_empty() && name.entries().next().is_some()) {
        return None;
    }
    // Lossy in theory only: RFC 2253 printing is ASCII by construction, because `ESC_MSB` in the
    // bundle turns every byte above 0x7F into `\XX`.
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Whether ALPN has already settled on something other than the TLS-ALPN-01 token. See
/// [`SniSelector::certificate_callback`]: it is the CA-vs-browser question on TLS 1.3, and always
/// `false` on TLS 1.2 and below, where nothing is negotiated at this point.
fn alpn_says_not_the_ca(ssl: &TlsRef) -> bool {
    ssl.selected_alpn_protocol()
        .is_some_and(|protocol| protocol != tlsalpn::ACME_TLS_ALPN_NAME)
}

/// pingora's preference lists, in the wire form ALPN uses. `ALPN::to_wire_preference` is crate
/// private, and these are the two pingora itself would negotiate.
const H2H1: &[u8] = b"\x02h2\x08http/1.1";
const H1: &[u8] = b"\x08http/1.1";

/// The ALPN answer for a listener that may be mid-validation.
///
/// pingora's own selection offers `h2` and `http/1.1` and nothing else, which is right until a CA
/// arrives offering only `acme-tls/1`: it would be refused, and TLS-ALPN-01 is defined by that
/// token being negotiated. So orbweb sets this in its place -- the same choice for everyone else,
/// plus the token for a name with a pending answer.
///
/// It also undoes what [`SniSelector`] did on TLS 1.2 and below: there that callback runs first,
/// sees only the name, and so hands the challenge certificate to anything that asks for a name under
/// validation. By the time this runs the client's ALPN list is in hand, and a browser is put back on
/// the name's real certificate instead of being shown a self-signed one for the seconds an order is
/// open. TLS 1.3 negotiates ALPN before the certificate is chosen, so the selector never makes that
/// mistake to undo -- it takes the same branch on the already-negotiated protocol instead.
pub struct AlpnPicker {
    answers: Arc<Answers>,
    store: Arc<CertStore>,
    own: Arc<CertPair>,
}

impl AlpnPicker {
    pub fn new(answers: Arc<Answers>, store: Arc<CertStore>, own: Arc<CertPair>) -> AlpnPicker {
        AlpnPicker {
            answers,
            store,
            own,
        }
    }

    /// `h2` is the listener's `tls.h2`: with it off, pingora negotiates `http/1.1` only, and this
    /// has to agree with what the HTTP stack on the other side of the socket will try to speak.
    pub fn select<'a>(
        &self,
        ssl: &mut TlsRef,
        offered: &'a [u8],
        h2: bool,
    ) -> Result<&'a [u8], AlpnError> {
        let certs = handshake_certs(ssl, &self.store);
        // What pingora does with an empty list: no opinion, and the handshake goes on without
        // ALPN. Anything else openssl has already parsed into a length-prefixed list.
        if offered.is_empty() {
            return Err(AlpnError::NOACK);
        }
        let name = ssl
            .servername(NameType::HOST_NAME)
            .map(str::to_ascii_lowercase);
        let pending = name.as_deref().and_then(|n| self.answers.lookup(n));
        if pending.is_some()
            && let Some(token) = select_next_proto(tlsalpn::ACME_TLS_ALPN, offered)
        {
            // The answer is on the connection already: the SNI callback installed it above on
            // TLS 1.2 and below, and installs it right after this on TLS 1.3 -- either way the
            // token and the challenge certificate are chosen by the same pending answer, so they
            // cannot disagree about who this client is.
            return Ok(token);
        }
        let preference = if h2 { H2H1 } else { H1 };
        // No overlap is `NOACK` rather than a fatal alert, which is pingora's choice too: a client
        // that offered something exotic still gets HTTP/1.1.
        let chosen = select_next_proto(preference, offered).ok_or(AlpnError::NOACK)?;
        if pending.is_some() {
            // Not the CA, after all. Back to the certificate this name is supposed to have -- and
            // when the store has none yet (the first issuance is still in progress) there is nothing
            // to go back to, and the client sees the challenge certificate for a second or two.
            // Before that name had any certificate at all it got a failed handshake instead, which
            // is not a worse thing to have given up.
            let Some(name) = name.as_deref() else {
                return Ok(chosen);
            };
            let pair = lookup_map(&certs, name).unwrap_or_else(|| Arc::clone(&self.own));
            if let Err(e) = install(ssl, &pair) {
                log::error!(
                    "cannot put the certificate back for {name}: {}",
                    summarize(&e)
                );
            }
        }
        Ok(chosen)
    }
}

/// Put `pair` on this connection. Only the leaf goes through `ssl_use_certificate`; the rest of
/// the bundle has to be appended, or the client gets a leaf it cannot chain to a root.
fn install(ssl: &mut TlsRef, pair: &CertPair) -> Result<(), ErrorStack> {
    ssl_use_certificate(ssl, &pair.leaf)?;
    ssl_use_private_key(ssl, &pair.key)?;
    for cert in &pair.chain {
        ssl_add_chain_cert(ssl, cert)?;
    }
    Ok(())
}

/// openssl stacks are one line per frame and mostly noise; the first frame is the one that says
/// what actually failed.
fn summarize(e: &ErrorStack) -> String {
    e.errors()
        .first()
        .map(|e| e.to_string())
        .unwrap_or_else(|| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::ssl::SslVersion;
    use std::path::PathBuf;

    /// The subject string is a wire value three times over: the `X-SSL-Client-DN` header, the
    /// `mdn=`/`client_dn` log field, and whatever a backend splits on. openssl's RFC 2253 flags are
    /// the contract, because that bundle is what nginx's `$ssl_client_s_dn` prints -- and assembling
    /// the line out of the entries instead of printing it gave `commonName=bot`: the same name, wrong
    /// text, and nothing in a unit test would have noticed.
    #[test]
    fn a_subject_prints_the_way_nginx_prints_it() {
        use openssl::x509::X509NameBuilder;
        let dn = |fields: &[(&str, &str)]| {
            let mut name = X509NameBuilder::new().expect("name");
            for (key, value) in fields {
                name.append_entry_by_text(key, value).expect("entry");
            }
            let built = name.build();
            subject_line(&built).expect("the name prints")
        };
        // Most specific first with short field names, whatever order the certificate lists them in.
        assert_eq!(dn(&[("O", "lab"), ("CN", "bot")]), "CN=bot,O=lab");
        // A comma inside a value is escaped rather than left to break the next reader's split.
        assert_eq!(dn(&[("CN", "a,b")]), r"CN=a\,b");
        // And a value outside ASCII arrives as `\XX` escapes, which is why the header guard in
        // `proxy` can insist on header bytes without ever dropping an identity.
        assert_eq!(dn(&[("CN", "中")]), r"CN=\E4\B8\AD");
    }

    /// A throwaway self-signed pair, as ACME would have filed it.
    fn pair(cn: &str, days: u32) -> CertPair {
        owned(cn, days, Origin::Acme)
    }

    /// A throwaway self-signed pair filed by a particular owner.
    fn owned(cn: &str, days: u32, origin: Origin) -> CertPair {
        let mut params = rcgen::CertificateParams::new(vec![cn.to_string()]).expect("params");
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, cn);
        params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(days as i64);
        let key = rcgen::KeyPair::generate().expect("key");
        let cert = params.self_signed(&key).expect("self-signed");
        CertPair::from_pem(
            cert.pem().as_bytes(),
            key.serialize_pem().as_bytes(),
            origin,
        )
        .expect("a self-signed pair parses")
    }

    #[test]
    fn a_loaded_pair_carries_its_names_and_a_countdown() {
        let pair = pair("one.test", 30);
        assert_eq!(pair.names, vec!["one.test".to_string()]);
        let left = pair.seconds_left();
        assert!(
            (29 * 86_400..=30 * 86_400).contains(&left),
            "30 days out should count down, got {left}"
        );
        assert!(!pair.issuer().is_empty());
        assert!(!pair.serial().is_empty());
    }

    /// An expired certificate is refused at load: the handshake would fail with a client-side
    /// error that never mentions which file was loaded.
    #[test]
    fn an_expired_pair_is_refused() {
        let mut params = rcgen::CertificateParams::new(vec!["old.test".to_string()]).unwrap();
        params.not_after = time::OffsetDateTime::now_utc() - time::Duration::days(1);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let err = CertPair::from_pem(
            cert.pem().as_bytes(),
            key.serialize_pem().as_bytes(),
            Origin::Acme,
        )
        .expect_err("expired is refused");
        assert!(err.contains("expired"), "{err}");
    }

    /// A key from a different certificate is the classic misdeployed pair; it has to be caught
    /// while loading, not in the middle of a handshake.
    #[test]
    fn a_mismatched_key_is_refused() {
        let cert = rcgen::CertificateParams::new(vec!["a.test".to_string()]).unwrap();
        let other = rcgen::KeyPair::generate().unwrap();
        let cert = cert
            .self_signed(&rcgen::KeyPair::generate().unwrap())
            .unwrap();
        let err = CertPair::from_pem(
            cert.pem().as_bytes(),
            other.serialize_pem().as_bytes(),
            Origin::Config,
        )
        .expect_err("a foreign key is refused");
        assert!(err.contains("not a pair"), "{err}");
    }

    /// A reload replaces the certificates a configuration file points at and nothing else: the
    /// certificate ACME issued for another name must survive the sweep of `sites[].tls`, and what the
    /// new configuration files has to be there in the same swap that withdrew what it dropped.
    #[test]
    fn a_reload_replaces_only_what_the_configuration_owns() {
        let store = CertStore::empty();
        store.insert(
            "kept.test",
            Arc::new(owned("kept.test", 30, Origin::Config)),
        );
        store.insert(
            "dropped.test",
            Arc::new(owned("dropped.test", 30, Origin::Config)),
        );
        store.insert(
            "issued.test",
            Arc::new(owned("issued.test", 30, Origin::Acme)),
        );
        store.insert(
            "default.test",
            Arc::new(owned("default.test", 30, Origin::Listener)),
        );

        let gone = store.replace_owned(
            Origin::Config,
            vec![
                (
                    "kept.test".to_string(),
                    Arc::new(owned("kept.test", 20, Origin::Config)),
                ),
                (
                    "fresh.test".to_string(),
                    Arc::new(owned("fresh.test", 20, Origin::Config)),
                ),
            ],
        );

        assert_eq!(gone, vec!["dropped.test".to_string()]);
        assert!(store.lookup("kept.test").is_some());
        assert!(
            store.lookup("fresh.test").is_some(),
            "filed by this install"
        );
        assert!(store.lookup("issued.test").is_some(), "ACME's own");
        assert!(store.lookup("default.test").is_some(), "the listener's own");
        assert!(
            store.lookup("dropped.test").is_none(),
            "a name whose site dropped its `tls:` stops answering with that certificate"
        );
    }

    #[test]
    fn handshake_pins_certificates_and_acme_merges_with_runtime_reload() {
        let store = Arc::new(CertStore::empty());
        let old = Arc::new(owned("old.test", 30, Origin::Config));
        let next = Arc::new(owned("new.test", 30, Origin::Config));
        let issued = Arc::new(owned("issued.test", 30, Origin::Acme));
        store.insert("old.test", Arc::clone(&old));
        let initial_table = Arc::new(crate::router::SiteTable::default());
        let next_table = Arc::new(crate::router::SiteTable::default());
        let pools = crate::pool::Pools::empty().generation();
        let runtime = Arc::new(ArcSwap::from_pointee(crate::reload::RuntimeGeneration {
            tables: vec![Arc::clone(&initial_table)],
            pools: Arc::clone(&pools),
            certs: store.snapshot(),
        }));
        store.bind_runtime(Arc::clone(&runtime));
        let context = openssl::ssl::SslContextBuilder::new(openssl::ssl::SslMethod::tls())
            .unwrap()
            .build();
        let mut old_handshake = Ssl::new(&context).unwrap();
        let pinned = handshake_certs(&mut old_handshake, &store);
        assert!(Arc::ptr_eq(pinned.get("old.test").unwrap(), &old));

        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                store.publish_runtime(
                    vec![Arc::clone(&next_table)],
                    Arc::clone(&pools),
                    vec![("new.test".into(), Arc::clone(&next))],
                );
            });
            scope.spawn(|| {
                barrier.wait();
                store.insert_many(["issued.test", "also-issued.test"], Arc::clone(&issued));
            });
            barrier.wait();
        });
        let current = runtime.load_full();
        assert!(Arc::ptr_eq(&current.tables[0], &next_table));
        assert!(Arc::ptr_eq(&current.pools, &pools));
        assert!(current.certs.get("old.test").is_none());
        assert!(Arc::ptr_eq(current.certs.get("new.test").unwrap(), &next));
        assert!(Arc::ptr_eq(
            current.certs.get("issued.test").unwrap(),
            &issued
        ));
        assert!(Arc::ptr_eq(
            current.certs.get("also-issued.test").unwrap(),
            &issued
        ));
        let still_pinned = handshake_certs(&mut old_handshake, &store);
        assert!(Arc::ptr_eq(&pinned, &still_pinned));
        assert!(!still_pinned.contains_key("new.test"));
        let mut new_handshake = Ssl::new(&context).unwrap();
        let fresh = handshake_certs(&mut new_handshake, &store);
        assert!(Arc::ptr_eq(fresh.get("new.test").unwrap(), &next));
        assert!(Arc::ptr_eq(fresh.get("issued.test").unwrap(), &issued));
    }

    #[test]
    fn concurrent_issuance_and_reload_preserve_ownership_and_atomic_names() {
        let store = Arc::new(CertStore::empty());
        let old = Arc::new(owned("old.test", 30, Origin::Config));
        let configured = Arc::new(owned("same.test", 30, Origin::Config));
        let issued = Arc::new(owned("issued.test", 30, Origin::Acme));
        store.insert("old.test", old);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let writer = {
            let store = Arc::clone(&store);
            let pair = Arc::clone(&issued);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..100 {
                    store.insert_many(
                        ["issued.test", "alias.test", "same.test"],
                        Arc::clone(&pair),
                    );
                }
            })
        };
        let reloader = {
            let store = Arc::clone(&store);
            let pair = Arc::clone(&configured);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..100 {
                    store.replace_owned(
                        Origin::Config,
                        vec![("same.test".into(), Arc::clone(&pair))],
                    );
                }
            })
        };
        barrier.wait();
        for _ in 0..500 {
            let snapshot = store.snapshot();
            assert_eq!(
                snapshot.contains_key("issued.test"),
                snapshot.contains_key("alias.test")
            );
        }
        writer.join().unwrap();
        reloader.join().unwrap();
        assert!(store.lookup("old.test").is_none());
        assert!(store.lookup("issued.test").is_some());
        assert!(store.lookup("alias.test").is_some());
        assert_eq!(store.lookup("same.test").unwrap().origin(), Origin::Config);
    }

    /// A configuration file and self-signed pairs in a temporary directory: these tests start from
    /// YAML, because the point of the feature is that two paths in a site entry decide which
    /// certificate a name resolves to.
    struct Tree {
        dir: PathBuf,
        /// A `server:` block to write above `listen:`, for the configurations that name an
        /// `auto_tls` site and so have to say which CA issued it.
        server: String,
    }

    impl Tree {
        fn new(tag: &str) -> Tree {
            let dir =
                std::env::temp_dir().join(format!("orbweb-sitetls-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("temp dir");
            Tree {
                server: String::new(),
                dir,
            }
        }

        /// Turn on `server.auto_tls`, so an `auto_tls: true` site is a legal thing to write.
        fn with_auto_tls(&mut self) {
            self.server = format!(
                "server:\n  auto_tls:\n    dir: {}/acme\n",
                self.dir.display()
            );
        }

        /// Write a self-signed pair for `cn`; returns the two paths to point `tls:` at.
        fn cert(&self, cn: &str) -> (PathBuf, PathBuf) {
            let mut params = rcgen::CertificateParams::new(vec![cn.to_string()]).expect("params");
            params.distinguished_name = rcgen::DistinguishedName::new();
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, cn);
            params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(30);
            let key = rcgen::KeyPair::generate().expect("key");
            let cert = params.self_signed(&key).expect("self-signed");
            let cert_path = self.dir.join(format!("{cn}-fullchain.pem"));
            let key_path = self.dir.join(format!("{cn}-privkey.pem"));
            fs::write(&cert_path, cert.pem()).expect("write certificate");
            fs::write(&key_path, key.serialize_pem()).expect("write key");
            (cert_path, key_path)
        }

        /// Write `body` as the `sites:` block of an entry file, and return the file's path.
        fn config(&self, body: &str) -> PathBuf {
            let path = self.dir.join("orbweb.yaml");
            fs::write(
                &path,
                format!(
                    "{}listen:\n  - id: web\n    addr: 127.0.0.1:0\n\nsites:\n{body}\n",
                    self.server
                ),
            )
            .expect("write configuration");
            path
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// Every site needs a location to be valid; the tests are about certificates.
    const LOCATIONS: &str =
        "    locations:\n      - path: /\n        return:\n          status: 200";

    /// YAML lines, joined with a newline and closed with one. Written as a list because a string
    /// continuation eats the indentation that YAML is made of.
    fn lines(items: &[&str]) -> String {
        format!("{}\n", items.join("\n"))
    }

    /// One site entry: its names, the two files that hold its certificate, and anything else the
    /// test wants on it (`extra`, one `    key: value` line).
    fn site_yaml(name: &str, names: &[&str], cert: &Path, key: &Path, extra: &str) -> String {
        // Single quotes: a regex name carries a backslash, and a double-quoted YAML scalar would
        // read it as an escape.
        let listed = names
            .iter()
            .map(|n| format!("'{n}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut entry = format!(
            "  - name: {name}\n    listen: [web]\n    server_names: [{listed}]\n    tls:\n      \
             cert: {}\n      key: {}\n",
            cert.display(),
            key.display()
        );
        if !extra.is_empty() {
            entry.push_str(extra);
            entry.push('\n');
        }
        entry.push_str(LOCATIONS);
        entry.push('\n');
        entry
    }

    /// Two sites on one address, each with its own certificate: this is the whole reason the field
    /// exists, because `listen[].tls` could only ever give the address one pair.
    #[test]
    fn a_site_certificate_answers_for_its_own_names() {
        let tree = Tree::new("install");
        let (a_cert, a_key) = tree.cert("a.test");
        let (b_cert, b_key) = tree.cert("b.test");
        let path = tree.config(&format!(
            "{}\n{}",
            site_yaml("a", &["a.test"], &a_cert, &a_key, ""),
            site_yaml("b", &["b.test"], &b_cert, &b_key, "")
        ));
        let cfg = Config::load(&path).expect("two sites with certificates");
        let store = CertStore::empty();
        install_site_certs(&cfg, &store).expect("both pairs load");

        let a = store.lookup("a.test").expect("a.test is answered");
        let b = store.lookup("b.test").expect("b.test is answered");
        assert_eq!(a.names, vec!["a.test".to_string()]);
        assert_eq!(b.names, vec!["b.test".to_string()]);
        assert_ne!(a.serial, b.serial, "two different certificates");
        assert_eq!(a.origin(), Origin::Config);
    }

    #[test]
    fn uncovered_names_refuse_the_whole_certificate_update() {
        let tree = Tree::new("san-refusal");
        let (cert, key) = tree.cert("*.wild.test");
        let store = CertStore::empty();
        let good = tree.config(&site_yaml(
            "wild",
            &["a.wild.test", "*.wild.test"],
            &cert,
            &key,
            "",
        ));
        install_site_certs(&Config::load(&good).unwrap(), &store).unwrap();
        let previous = store.lookup("a.wild.test").unwrap();
        let bad = tree.config(&site_yaml("wild", &["deep.a.wild.test"], &cert, &key, ""));
        let error = install_site_certs(&Config::load(&bad).unwrap(), &store).unwrap_err();
        assert!(error.iter().any(|e| e.contains("deep.a.wild.test")));
        assert!(Arc::ptr_eq(
            &previous,
            &store.lookup("a.wild.test").unwrap()
        ));
        assert!(store.lookup("deep.a.wild.test").is_none());
    }

    /// A reload replaces what the configuration points at: drop a site's `tls:` and its name stops
    /// answering with that certificate, while the other site keeps its own.
    #[test]
    fn a_reloaded_configuration_withdraws_the_certificates_it_dropped() {
        let tree = Tree::new("withdraw");
        let (a_cert, a_key) = tree.cert("keep.test");
        let (b_cert, b_key) = tree.cert("gone.test");
        let both = tree.config(&format!(
            "{}\n{}",
            site_yaml("a", &["keep.test"], &a_cert, &a_key, ""),
            site_yaml("b", &["gone.test"], &b_cert, &b_key, "")
        ));
        let store = CertStore::empty();
        install_site_certs(&Config::load(&both).expect("both sites"), &store).expect("installed");
        // Something ACME issued for a different name must survive the sweep.
        store.insert(
            "issued.test",
            Arc::new(owned("issued.test", 30, Origin::Acme)),
        );

        let body = format!(
            "{}\n{}",
            site_yaml("a", &["keep.test"], &a_cert, &a_key, ""),
            // The second site is still routed, it just no longer owns a certificate.
            lines(&[
                "  - name: b",
                "    listen: [web]",
                "    server_names: [\"gone.test\"]",
                LOCATIONS,
            ])
        );
        let path = tree.config(&body);
        install_site_certs(&Config::load(&path).expect("one certificate"), &store)
            .expect("reinstalled");

        assert!(store.lookup("keep.test").is_some());
        assert!(
            store.lookup("gone.test").is_none(),
            "the certificate the dropped `tls:` pointed at is withdrawn"
        );
        assert!(
            store.lookup("issued.test").is_some(),
            "and the sweep leaves ACME's own alone"
        );
    }

    /// The refusals: two owners for one name, one owner written twice on the same site, and a
    /// pattern where a certificate needs a name.
    #[test]
    fn a_site_certificate_refuses_a_name_someone_else_already_owns() {
        let mut tree = Tree::new("refuse");
        tree.with_auto_tls();
        let (cert, key) = tree.cert("shared.test");
        let mine = site_yaml("mine", &["shared.test"], &cert, &key, "");
        let theirs = lines(&[
            "  - name: theirs",
            "    listen: [web]",
            "    server_names: [\"shared.test\"]",
            "    auto_tls: true",
            LOCATIONS,
        ]);
        let path = tree.config(&format!("{mine}\n{theirs}"));
        let errors = Config::load(&path).expect_err("two owners for one name");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("mine") && e.contains("theirs") && e.contains("shared.test")),
            "the error names both sites and the name: {errors:?}"
        );

        let path = tree.config(&site_yaml(
            "both",
            &["shared.test"],
            &cert,
            &key,
            "    auto_tls: true",
        ));
        let errors = Config::load(&path).expect_err("one site cannot have two owners");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("both") && e.contains("mutually exclusive")),
            "{errors:?}"
        );

        let path = tree.config(&site_yaml("regex", &["~^api\\."], &cert, &key, ""));
        let errors = Config::load(&path).expect_err("a regex name carries no certificate");
        assert!(
            errors.iter().any(|e| e.contains("regex name")),
            "{errors:?}"
        );

        // A switched-off site loads nothing, so it owns nothing: its name is free for an
        // `auto_tls` site to take over.
        let path = tree.config(&format!(
            "{}\n{theirs}",
            site_yaml("off", &["shared.test"], &cert, &key, "    enabled: false")
        ));
        Config::load(&path).expect("a switched-off site does not hold the name hostage");
    }

    #[test]
    fn lookup_is_exact_then_wildcard_and_case_insensitive() {
        let store = CertStore::empty();
        store.insert("one.test", Arc::new(pair("one.test", 30)));
        store.insert("*.wild.test", Arc::new(pair("*.wild.test", 30)));

        assert!(store.lookup("one.test").is_some());
        assert!(
            store.lookup("ONE.test.").is_some(),
            "normalized like a Host"
        );
        assert!(
            store.lookup("a.wild.test").is_some(),
            "wildcard covers one label"
        );
        assert!(
            store.lookup("deep.a.wild.test").is_none(),
            "a wildcard does not cover several labels"
        );
        assert!(store.lookup("other.test").is_none());
        assert_eq!(store.len(), 2);
    }

    /// The handshake rule without a handshake: a name the store has nothing for gets no certificate
    /// at all, which is a failed handshake rather than some other site's certificate.
    #[test]
    fn only_a_name_the_store_covers_gets_a_certificate() {
        let store = CertStore::empty();
        let one = Arc::new(pair("one.test", 30));
        store.insert("one.test", Arc::clone(&one));
        store.insert("*.wild.test", Arc::new(pair("*.wild.test", 30)));

        assert!(matches!(pick(&store, None), Pick::NoSni));
        let Pick::For(chosen) = pick(&store, Some("ONE.test.")) else {
            panic!("an exact name resolves to its own certificate");
        };
        assert!(Arc::ptr_eq(&chosen, &one), "the stored pair, not a copy");
        assert!(
            matches!(pick(&store, Some("a.wild.test")), Pick::For(_)),
            "a wildcard covers one label"
        );
        assert!(
            matches!(pick(&store, Some("other.test")), Pick::Unmatched),
            "a name nothing covers gets no certificate"
        );
    }

    /// Renewal replaces one name while the rest keep serving: the store is swapped as a whole, so
    /// a handshake either sees the old map or the new one, never a half-written update.
    #[test]
    fn replacing_one_name_leaves_the_others_readable() {
        let store = CertStore::empty();
        store.insert("one.test", Arc::new(pair("one.test", 30)));
        store.insert("two.test", Arc::new(pair("two.test", 30)));
        let before = store.lookup("one.test").expect("first load");

        store.insert("one.test", Arc::new(pair("one.test", 80)));
        let after = store.lookup("one.test").expect("renewed");
        assert!(
            after.seconds_left() > before.seconds_left(),
            "the renewed entry must be the one readers see"
        );
        assert!(
            store.lookup("two.test").is_some(),
            "the other name is untouched"
        );
        // The old entry stays readable while something still holds it, which is what lets a
        // handshake in flight finish with the certificate it started with.
        assert!(before.seconds_left() < after.seconds_left());
    }

    /// The premise TLS-ALPN-01 selection rests on, measured against the openssl this binary links
    /// instead of assumed: openssl negotiates ALPN while it works through the ClientHello and reaches
    /// the certificate callback afterwards on TLS 1.3, and runs the callback first on TLS 1.2.
    /// [`SniSelector::certificate_callback`] reads the already-negotiated protocol to tell the CA from
    /// a browser, which holds only in the first order; the second is why [`AlpnPicker::select`] has
    /// to keep putting the real certificate back. An openssl that changes this order changes the gate
    /// with it -- which is the whole reason this is a test and not just a comment.
    #[test]
    fn alpn_is_settled_before_the_certificate_on_tls_1_3_and_after_it_on_tls_1_2() {
        assert_eq!(
            hook_order(SslVersion::TLS1_3),
            ["alpn", "certificate"],
            "TLS 1.3: the selector has to decide by the negotiated protocol"
        );
        assert_eq!(
            hook_order(SslVersion::TLS1_2),
            ["certificate", "alpn"],
            "TLS 1.2: nothing is negotiated yet, so the picker has to undo it"
        );
    }

    /// One handshake, both hooks recording into one list, in the order openssl fired them. The ALPN
    /// hook goes on the context through the safe setter and the certificate hook on the connection
    /// through `SSL_set_cert_cb` -- which is exactly how pingora runs [`SniSelector`] in production.
    fn hook_order(version: SslVersion) -> Vec<&'static str> {
        use foreign_types::ForeignType;
        use openssl::ssl::{Ssl, SslContext, SslMethod, SslVerifyMode};
        use std::ffi::c_void;
        use std::net::TcpStream;
        use std::os::raw::c_int;

        // One list for the process: an `extern "C"` callback carries no capture, and the two
        // handshakes above run one after the other from one test.
        static FIRED: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
        // Declared here because `openssl-sys` does not bind it and the `openssl` wrapper has no safe
        // setter for it -- pingora declares the same symbol itself to run [`SniSelector`].
        unsafe extern "C" {
            fn SSL_set_cert_cb(
                ssl: *mut openssl_sys::SSL,
                cb: Option<unsafe extern "C" fn(*mut openssl_sys::SSL, *mut c_void) -> c_int>,
                arg: *mut c_void,
            );
        }

        unsafe extern "C" fn note_certificate(
            _ssl: *mut openssl_sys::SSL,
            _arg: *mut c_void,
        ) -> c_int {
            FIRED.lock().unwrap().push("certificate");
            // 1 = the certificate on the connection is good enough to go on with.
            1
        }
        fn note_alpn<'a>(_ssl: &mut TlsRef, offered: &'a [u8]) -> Result<&'a [u8], AlpnError> {
            FIRED.lock().unwrap().push("alpn");
            select_next_proto(H1, offered).ok_or(AlpnError::NOACK)
        }

        FIRED.lock().unwrap().clear();
        let pair = pair("hook-order.test", 30);
        let mut builder = SslContext::builder(SslMethod::tls()).expect("a server context");
        builder.set_certificate(&pair.leaf).expect("the leaf");
        builder.set_private_key(&pair.key).expect("its key");
        builder.set_alpn_select_callback(note_alpn);
        builder
            .set_min_proto_version(Some(version))
            .expect("one version");
        builder
            .set_max_proto_version(Some(version))
            .expect("and only that one");
        let ctx = builder.build();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let addr = listener.local_addr().expect("its address");
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().expect("one connection");
            let ssl = Ssl::new(&ctx).expect("a server connection");
            unsafe {
                SSL_set_cert_cb(ssl.as_ptr(), Some(note_certificate), std::ptr::null_mut());
            }
            // The two hooks are the measurement; whether the client ends up trusting this
            // self-signed certificate is not, so the answer is dropped.
            let _ = ssl.accept(socket);
        });
        let mut client = SslContext::builder(SslMethod::tls()).expect("a client context");
        client.set_verify(SslVerifyMode::NONE);
        client.set_alpn_protos(H1).expect("an offer");
        client
            .set_min_proto_version(Some(version))
            .expect("one version");
        client
            .set_max_proto_version(Some(version))
            .expect("and only that one");
        let client = Ssl::new(&client.build()).expect("a client connection");
        let _ = client.connect(TcpStream::connect(addr).expect("the server"));
        server.join().expect("the handshake thread");
        FIRED.lock().unwrap().clone()
    }

    // ---- What a peer that never finishes the handshake leaves in the log -------------------
    //
    // `WARN pingora_core::services::listening] Downstream handshake error on <listen addr> from <addr>:
    // TLSHandshakeFailure context: TLS accept() failed before|after the certificate callback:
    // error:0A000126:SSL routines::unexpected eof while reading:ssl/record/rec_layer_s3.c:697:` is
    // the loudest line a public TLS listener writes. The probes below measure, against the acceptor
    // orbweb really runs, what the two halves of that line mean -- and they check the phase the line
    // claims against whether the certificate callback actually ran, rather than trusting it.

    use openssl::ssl::{SslAcceptor, SslContext, SslMethod, SslVerifyMode};
    use std::io::Read as _;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The two lines as they stand in the log, minus the `ssl/record/rec_layer_s3.c:<line>` tail:
    /// that line number belongs to the openssl build, and the deploy host's is not this machine's.
    /// `before` = openssl never reached the certificate callback, so no ClientHello was acted on;
    /// `after` = the callback ran, a name was looked up, and the peer walked away from the answer.
    const EOF_BEFORE: &str = "TLSHandshakeFailure context: TLS accept() failed before the certificate \
                              callback (no sni): error:0A000126:SSL routines::unexpected eof while \
                              reading";
    const EOF_AFTER: &str = "TLSHandshakeFailure context: TLS accept() failed after the certificate \
                             callback (sni eof.test): error:0A000126:SSL routines::unexpected eof \
                             while reading";

    /// The two things `main.rs` hands pingora for a TLS listener: a mozilla-intermediate acceptor
    /// with **no certificate baked in**, and [`SniSelector`] to install one per handshake. Same
    /// shape, so the errors here are the errors in the log.
    fn production_acceptor() -> (SslAcceptor, Arc<SniSelector>) {
        let store = Arc::new(CertStore::empty());
        let own = Arc::new(pair("eof.test", 30));
        store.insert("eof.test", Arc::clone(&own));
        let selector = Arc::new(SniSelector::new(
            "probe-tls".to_string(),
            store,
            own,
            Arc::new(Answers::default()),
            ClientAuth::Off,
        ));
        let acceptor = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls())
            .expect("mozilla intermediate")
            .build();
        (acceptor, selector)
    }

    /// Ground truth for the phase the log line claims: the certificate callback only runs once a
    /// ClientHello has been parsed, so an empty list here means the peer closed without ever handing
    /// over one. The tests below read it against the `before`/`after` in the message, so the phase
    /// the line states is checked rather than assumed.
    struct PhaseProbe {
        inner: Arc<SniSelector>,
        hello: Mutex<Vec<Option<String>>>,
    }

    #[async_trait]
    impl TlsAccept for PhaseProbe {
        async fn certificate_callback(&self, ssl: &mut TlsRef) {
            self.hello
                .lock()
                .expect("the probe")
                .push(ssl.servername(NameType::HOST_NAME).map(str::to_string));
            self.inner.certificate_callback(ssl).await;
        }
    }

    /// One peer behavior, as it would come off a wire.
    #[derive(Clone, Copy)]
    enum Peer {
        /// Open the connection and close the write half: not one TLS byte sent.
        SilentFin,
        /// Open it and close hard (`SO_LINGER` 0), which is an RST rather than a FIN.
        Reset,
        /// Send a real ClientHello, then close without waiting for the answer.
        HelloThenFin,
        /// Send a real ClientHello, read the server's answer back, then close.
        HelloReadThenFin,
        /// Send the first half of a ClientHello, then close.
        HalfHello,
        /// Send one bare `close_notify` alert, then close.
        CloseNotify,
        /// Speak plaintext at the TLS port.
        Plaintext,
        /// A client that finishes the handshake.
        Finished,
    }

    /// A genuine ClientHello, recorded from the openssl this binary links rather than hand-assembled,
    /// so the probes below cannot be accused of testing a made-up record.
    static CLIENT_HELLO: LazyLock<Vec<u8>> = LazyLock::new(record_client_hello);

    fn record_client_hello() -> Vec<u8> {
        let sink = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let addr = sink.local_addr().expect("its address");
        let recorded = std::thread::spawn(move || {
            let (mut socket, _) = sink.accept().expect("one connection");
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .expect("a read deadline");
            // Stop at the end of the first record: that is the ClientHello, whatever the
            // segmentation looks like on loopback.
            let mut kept = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match socket.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        kept.extend_from_slice(&chunk[..n]);
                        let want = if kept.len() >= 5 {
                            5 + ((kept[3] as usize) << 8 | kept[4] as usize)
                        } else {
                            5
                        };
                        if kept.len() >= want {
                            break;
                        }
                    }
                }
            }
            kept
        });
        let mut ctx = SslContext::builder(SslMethod::tls()).expect("a client context");
        ctx.set_verify(SslVerifyMode::NONE);
        let mut ssl = Ssl::new(&ctx.build()).expect("a client connection");
        ssl.set_hostname("eof.test").expect("an SNI");
        // The sink never answers, so this call ends in an error: the bytes the client wrote are
        // the whole point of the exercise.
        let _ = ssl.connect(std::net::TcpStream::connect(addr).expect("the sink"));
        let hello = recorded.join().expect("the sink thread");
        assert!(
            hello.len() > 100 && hello[0] == 0x16 && hello[5] == 0x01,
            "expected a handshake record carrying a ClientHello, got {hello:?}"
        );
        hello
    }

    /// The peer side of one probe; returns how many bytes the peer read back from the server.
    async fn run_peer(peer: Peer, addr: SocketAddr) -> usize {
        match peer {
            Peer::SilentFin => {
                let mut socket = tokio::net::TcpStream::connect(addr).await.expect("connect");
                let _ = socket.shutdown().await;
                // Hold the read half open until the server has seen the FIN.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                drop(socket);
                0
            }
            Peer::Reset => {
                use std::os::unix::io::AsRawFd;
                let socket = tokio::net::TcpStream::connect(addr).await.expect("connect");
                let linger = libc::linger {
                    l_onoff: 1,
                    l_linger: 0,
                };
                unsafe {
                    libc::setsockopt(
                        socket.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_LINGER,
                        &linger as *const _ as *const libc::c_void,
                        std::mem::size_of::<libc::linger>() as libc::socklen_t,
                    )
                };
                drop(socket);
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                0
            }
            Peer::HelloThenFin => {
                let mut socket = tokio::net::TcpStream::connect(addr).await.expect("connect");
                let hello = CLIENT_HELLO.clone();
                socket.write_all(&hello).await.expect("the ClientHello");
                let _ = socket.shutdown().await;
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                0
            }
            Peer::HelloReadThenFin => {
                let mut socket = tokio::net::TcpStream::connect(addr).await.expect("connect");
                let hello = CLIENT_HELLO.clone();
                socket.write_all(&hello).await.expect("the ClientHello");
                // Take the server's flight before closing: this peer has seen the certificate.
                let mut answer = vec![0u8; 16 * 1024];
                let got = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    socket.read(&mut answer),
                )
                .await
                .ok()
                .and_then(|read| read.ok())
                .unwrap_or(0);
                let _ = socket.shutdown().await;
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                got
            }
            Peer::HalfHello => {
                let mut socket = tokio::net::TcpStream::connect(addr).await.expect("connect");
                let half = &CLIENT_HELLO[..CLIENT_HELLO.len() / 2];
                socket.write_all(half).await.expect("half a hello");
                let _ = socket.shutdown().await;
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                0
            }
            Peer::CloseNotify => {
                let mut socket = tokio::net::TcpStream::connect(addr).await.expect("connect");
                socket
                    .write_all(&[0x15, 0x03, 0x03, 0x00, 0x02, 0x01, 0x00])
                    .await
                    .expect("the alert");
                let _ = socket.shutdown().await;
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                0
            }
            Peer::Plaintext => {
                let mut socket = tokio::net::TcpStream::connect(addr).await.expect("connect");
                socket
                    .write_all(b"GET / HTTP/1.1\r\nHost: eof.test\r\n\r\n")
                    .await
                    .expect("the request");
                let _ = socket.shutdown().await;
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                0
            }
            Peer::Finished => {
                tokio::task::spawn_blocking(move || {
                    let mut ctx = SslContext::builder(SslMethod::tls()).expect("a client context");
                    ctx.set_verify(SslVerifyMode::NONE);
                    let mut ssl = Ssl::new(&ctx.build()).expect("a client connection");
                    ssl.set_hostname("eof.test").expect("an SNI");
                    let stream = ssl
                        .connect(std::net::TcpStream::connect(addr).expect("the server"))
                        .expect("a finished handshake");
                    // Let the server's accept() return before the connection goes away.
                    drop(stream);
                })
                .await
                .expect("the client thread");
                0
            }
        }
    }

    /// What one probe measured.
    struct Outcome {
        /// What the handshake said, or `ok`.
        said: String,
        /// The names the certificate callback was asked about -- empty means the ClientHello never
        /// got parsed, because that callback is the first thing that ever looks at a name.
        hello: Vec<Option<String>>,
        /// Bytes the peer read back from the server: non-zero means the server really did answer.
        peer_read: usize,
    }

    /// One accept attempt against the production acceptor, driven by one [`Peer`].
    async fn accept_once(peer: Peer) -> Outcome {
        let (acceptor, selector) = production_acceptor();
        let probe = Arc::new(PhaseProbe {
            inner: selector,
            hello: Mutex::new(Vec::new()),
        });
        let seen = Arc::clone(&probe);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free port");
        let addr = listener.local_addr().expect("its address");
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("one connection");
            let io = pingora::protocols::l4::stream::Stream::from(socket);
            let attempt = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                pingora::protocols::tls::server::handshake_with_callback(
                    &acceptor,
                    io,
                    probe.as_ref(),
                ),
            )
            .await;
            match attempt {
                Err(_) => "timed out".to_string(),
                Ok(Ok(_stream)) => "ok".to_string(),
                Ok(Err(e)) => format!("{e}"),
            }
        });
        let peer_read = run_peer(peer, addr).await;
        let said = server.await.expect("the accept task");
        Outcome {
            said,
            hello: seen.hello.lock().expect("the probe").clone(),
            peer_read,
        }
    }

    /// The reproduction: four peers at four stages of a handshake, sorted into the two lines.
    ///
    /// `unexpected eof while reading` is openssl's words for "this TCP connection ended before the
    /// handshake was done"; on its own it says nothing about *how far* the handshake got. The peers
    /// below get further and further in -- nothing at all, half a ClientHello, a whole ClientHello, a
    /// whole ClientHello plus the server's own flight read back -- and the two that never handed over
    /// a hello are reported `before the certificate callback`, the two that did `after` it. Each
    /// pair is byte-identical inside, so the phase is the whole of the difference the line carries.
    ///
    /// The phase is asserted against the certificate callback itself, not against the message: the
    /// callback is the first thing in the handshake that sees a name, so an empty `hello` list is
    /// independent evidence that no ClientHello was acted on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn early_closes_split_at_the_certificate_callback() {
        let mut lines: Vec<(&str, String)> = Vec::new();
        for (peer, name, after) in [
            (Peer::SilentFin, "connect, close, no byte at all", false),
            (Peer::HalfHello, "half a ClientHello, then close", false),
            (Peer::HelloThenFin, "ClientHello, then close", true),
            (
                Peer::HelloReadThenFin,
                "ClientHello, the answer read back, then close",
                true,
            ),
        ] {
            let out = accept_once(peer).await;
            let want = if after { EOF_AFTER } else { EOF_BEFORE };
            assert!(
                out.said.trim_start().starts_with(want),
                "{name} should read as {want:?}, got {:?}",
                out.said
            );
            if after {
                assert_eq!(
                    out.hello,
                    vec![Some("eof.test".to_string())],
                    "{name}: the line says after, so the callback must really have run"
                );
            } else {
                assert!(
                    out.hello.is_empty(),
                    "{name}: the line says before, but the callback ran: {:?}",
                    out.hello
                );
            }
            if matches!(peer, Peer::HelloReadThenFin) {
                // The server did answer this one: the certificate was chosen and written out, and
                // the peer read it and still closed. Nothing on our side is missing here.
                assert!(
                    out.peer_read > 0,
                    "the server's flight should reach the peer"
                );
            }
            lines.push((name, out.said));
        }

        // Inside each half there is nothing left to tell apart: the port probe that never spoke and
        // the half-sent hello are one sentence, as are the two peers that did send one.
        assert_eq!(lines[0].1, lines[1].1, "the two `before` peers: {lines:?}");
        assert_eq!(lines[2].1, lines[3].1, "the two `after` peers: {lines:?}");
        assert_ne!(lines[0].1, lines[2].1, "the halves must differ: {lines:?}");
    }

    /// The four peers that do *not* read as the eof line: they say what the line is not.
    ///
    /// An RST is a bare OS error with no openssl code in it, and a `close_notify` is an
    /// `unexpected message` -- so the eof line means an orderly FIN: the peer closed a socket it
    /// still owned, rather than dying (RST) or saying goodbye inside TLS (`close_notify`). Plaintext
    /// at a TLS port is the other big family (the
    /// `http request` line). And the finished handshake is the control: the acceptor is empty and
    /// the callback fills it, exactly as on a listener, so every failure above is the peer's doing
    /// and not the certificate setup's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_an_early_close_is_not() {
        let out = accept_once(Peer::Reset).await;
        assert!(
            out.said.contains("Connection reset by peer")
                && !out.said.contains("unexpected eof while reading"),
            "an RST is its own line, got {:?}",
            out.said
        );
        assert!(out.hello.is_empty(), "an RST carries no ClientHello");

        let out = accept_once(Peer::CloseNotify).await;
        assert!(
            out.said.contains("unexpected message")
                && !out.said.contains("unexpected eof while reading"),
            "a close_notify is not an eof, got {:?}",
            out.said
        );

        let out = accept_once(Peer::Plaintext).await;
        assert!(
            out.said.contains("http request"),
            "plaintext at a TLS port is the other family, got {:?}",
            out.said
        );

        let out = accept_once(Peer::Finished).await;
        assert_eq!(out.said, "ok", "the acceptor and the selector do work");
        assert_eq!(out.hello, vec![Some("eof.test".to_string())]);
    }

    // ---- Why the listener issues no session tickets ------------------------------------------
    //
    // `main.rs::tls_listener` calls `set_num_tickets(0)`. openssl encrypts a ticket with a key it
    // invents when the `SSL_CTX` is built and nothing carries that key to the next process, so a
    // ticket issued before an upgrade is unreadable afterwards -- and the answer to an unreadable
    // PSK is not a full handshake but a dropped connection
    // (`error:0A00006E:SSL routines:tls_parse_ctos_psk:bad extension`), which is what a visitor
    // feels as "the first two tries after a deploy do nothing": the request never exists, so the
    // access log stays clean. A client that was never handed a ticket has nothing stale to bring.

    /// Handshake twice through an acceptor built the way `tls_listener` builds one, offering the
    /// session the first connection left behind, and report whether the second one resumed.
    fn second_connection_resumed(tickets: usize) -> bool {
        use openssl::ssl::SslSessionCacheMode;
        use std::io::Write as _;
        use std::net::{TcpListener, TcpStream};
        use std::thread;

        let pair = pair("tickets.test", 30);
        let mut accept = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).expect("acceptor");
        accept.set_certificate(&pair.leaf).expect("the leaf");
        for cert in &pair.chain {
            accept
                .add_extra_chain_cert(cert.clone())
                .expect("the chain");
        }
        accept.set_private_key(&pair.key).expect("the key");
        accept
            .check_private_key()
            .expect("the pair belongs together");
        accept.set_num_tickets(tickets).expect("the ticket count");
        let acceptor = accept.build();

        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let addr = listener.local_addr().expect("the address");
        let server = thread::spawn(move || {
            let mut reused = Vec::new();
            for (index, stream) in listener.incoming().take(2).enumerate() {
                let mut ssl = acceptor
                    .accept(stream.expect("a connection"))
                    .expect("the handshake");
                if index == 0 {
                    // Two rounds, so a post-handshake NewSessionTicket has arrived and been cached
                    // before the client hangs up. The second connection is only there to be asked
                    // for a resume, so nothing is read from it.
                    for _ in 0..2 {
                        let mut line = [0u8; 5];
                        ssl.read_exact(&mut line).expect("the line");
                        ssl.write_all(b"ok\n").expect("the answer");
                    }
                }
                reused.push(ssl.ssl().session_reused());
            }
            reused
        });

        let mut client = SslContext::builder(SslMethod::tls()).expect("client context");
        client.set_verify(SslVerifyMode::NONE);
        client.set_session_cache_mode(SslSessionCacheMode::CLIENT);
        let client = client.build();

        let mut first = Ssl::new(&client).expect("a client");
        first.set_hostname("tickets.test").expect("an SNI");
        let mut first = first
            .connect(TcpStream::connect(addr).expect("the server"))
            .expect("the first handshake");
        for _ in 0..2 {
            first.write_all(b"ping\n").expect("the line");
            let mut answer = [0u8; 3];
            first.read_exact(&mut answer).expect("the answer");
        }
        let held = first
            .ssl()
            .session()
            .expect("the client keeps a session after a TLS 1.3 handshake");

        let mut again = Ssl::new(&client).expect("a second client");
        again.set_hostname("tickets.test").expect("an SNI");
        unsafe { again.set_session(held) }.expect("to offer the session");
        let again = again
            .connect(TcpStream::connect(addr).expect("the server"))
            .expect("the second handshake");
        let client_says = again.ssl().session_reused();
        drop(again);

        let server_says = server.join().expect("the server thread");
        assert_eq!(server_says.len(), 2, "both connections should complete");
        assert_eq!(
            client_says, server_says[1],
            "both ends should agree on whether the second connection resumed"
        );
        client_says
    }

    #[test]
    fn no_tickets_leaves_nothing_stale_for_the_next_process_to_refuse() {
        assert!(
            second_connection_resumed(2),
            "control: while tickets are issued the second connection resumes, so the count is what \
             decides it"
        );
        assert!(
            !second_connection_resumed(0),
            "with no ticket issued there is nothing to bring back"
        );
    }
}

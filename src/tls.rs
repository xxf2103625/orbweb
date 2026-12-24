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

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use openssl::asn1::{Asn1Time, Asn1TimeRef};
use openssl::error::ErrorStack;
use openssl::pkey::{PKey, Private};
use openssl::ssl::NameType;
use openssl::x509::{X509, X509Ref};
// The three handshake mutations come from pingora's own compatibility layer rather than from
// `openssl` directly: that is how pingora sets a certificate in `TlsAccept`, and the same calls
// are what a `boringssl` build of pingora would run. The types around them are `openssl`'s, which
// is what the `openssl` feature of pingora is built on.
use pingora::listeners::TlsAccept;
use pingora::protocols::tls::TlsRef;
use pingora::tls::ext::{ssl_add_chain_cert, ssl_use_certificate, ssl_use_private_key};

use crate::router::normalize_host;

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
    pub fn from_pem(chain_pem: &[u8], key_pem: &[u8]) -> Result<CertPair, String> {
        let certs = X509::stack_from_pem(chain_pem).map_err(|e| format!("certificate: {e}"))?;
        let mut certs = certs.into_iter();
        let leaf = certs
            .next()
            .ok_or("certificate file holds no certificate")?;
        let chain = certs.collect();
        let key = PKey::private_key_from_pem(key_pem).map_err(|e| format!("private key: {e}"))?;
        let pair = CertPair::assemble(leaf, chain, key)?;
        // Checked here rather than only in [`CertPair::from_files`], because both paths lead into
        // the store: a certificate the ACME CA handed back that is already expired — a clock that
        // drifted, a CA configured wrong — must not replace the one that still works.
        pair.sanity()?;
        Ok(pair)
    }

    /// Read the pair from disk. Files are read in full, so a renewal that writes a temporary file
    /// and renames it is always read whole.
    pub fn from_files(cert_path: &Path, key_path: &Path) -> Result<CertPair, String> {
        let chain = fs::read(cert_path).map_err(|e| format!("{}: {e}", cert_path.display()))?;
        let key = fs::read(key_path).map_err(|e| format!("{}: {e}", key_path.display()))?;
        // `from_pem` already refuses a key that is not this certificate's, so the only thing left
        // to say here is which two files were mismatched.
        let pair = CertPair::from_pem(&chain, &key).map_err(|e| {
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

    fn assemble(leaf: X509, chain: Vec<X509>, key: PKey<Private>) -> Result<CertPair, String> {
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
pub struct CertStore {
    by_name: ArcSwap<BTreeMap<String, Arc<CertPair>>>,
    /// Handshakes that asked for a name the store has nothing for, which is to say handshakes that
    /// failed. Usually a site was added and its name never got a certificate -- the counter is how
    /// that shows up in `/certs` instead of in a support ticket.
    unmatched: AtomicU64,
}

impl CertStore {
    pub fn empty() -> CertStore {
        CertStore {
            by_name: ArcSwap::from_pointee(BTreeMap::new()),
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
        let mut map = (**self.by_name.load()).clone();
        map.insert(name.to_ascii_lowercase(), pair);
        self.by_name.store(Arc::new(map));
    }

    /// Exact name, then the wildcard that covers it — the same precedence as `server_names`.
    pub fn lookup(&self, host: &str) -> Option<Arc<CertPair>> {
        let map = self.by_name.load();
        let host = normalize_host(host);
        if let Some(pair) = map.get(&host) {
            return Some(pair.clone());
        }
        // Only `*.example.com` covers `a.example.com`; it does not cover `a.b.example.com`, and
        // an entry stored as `*.*.example.com` would be a misfiled wildcard, not a match.
        if let Some((_, suffix)) = host.split_once('.') {
            if let Some(pair) = map.get(&format!("*.{suffix}")) {
                return Some(pair.clone());
            }
        }
        None
    }

    pub fn len(&self) -> usize {
        self.by_name.load().len()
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
        self.by_name.load_full()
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
pub fn pick(store: &CertStore, sni: Option<&str>) -> Pick {
    let Some(host) = sni.map(str::to_ascii_lowercase) else {
        return Pick::NoSni;
    };
    match store.lookup(&host) {
        Some(pair) => Pick::For(pair),
        None => Pick::Unmatched,
    }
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
}

impl SniSelector {
    pub fn new(listen: String, store: Arc<CertStore>, own: Arc<CertPair>) -> SniSelector {
        SniSelector { store, listen, own }
    }
}

#[async_trait]
impl TlsAccept for SniSelector {
    async fn certificate_callback(&self, ssl: &mut TlsRef) {
        // Copied out because `servername` borrows `ssl` and installing a certificate mutates it:
        // one small allocation per handshake, next to the several a handshake already makes.
        let sni = ssl
            .servername(NameType::HOST_NAME)
            .map(str::to_ascii_lowercase);
        let pair = match pick(&self.store, sni.as_deref()) {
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

    /// A throwaway self-signed pair, generated once per test process.
    fn pair(cn: &str, days: u32) -> CertPair {
        let mut params = rcgen::CertificateParams::new(vec![cn.to_string()]).expect("params");
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, cn);
        params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(days as i64);
        let key = rcgen::KeyPair::generate().expect("key");
        let cert = params.self_signed(&key).expect("self-signed");
        CertPair::from_pem(cert.pem().as_bytes(), key.serialize_pem().as_bytes())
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
        let err = CertPair::from_pem(cert.pem().as_bytes(), key.serialize_pem().as_bytes())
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
        let err = CertPair::from_pem(cert.pem().as_bytes(), other.serialize_pem().as_bytes())
            .expect_err("a foreign key is refused");
        assert!(err.contains("not a pair"), "{err}");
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
}

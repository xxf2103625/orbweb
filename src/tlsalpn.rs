//! TLS-ALPN-01 (RFC 8737): the CA reads its answer out of a TLS handshake.
//!
//! HTTP-01 needs a port 80 something can reach; DNS-01 needs a program that can write your zone.
//! This is the third way: the CA connects to port 443 of the name itself, offers the ALPN token
//! `acme-tls/1`, and reads a self-signed certificate for that name out of the handshake. The
//! certificate's `acmeIdentifier` extension holds the SHA-256 of the key authorization, and that
//! is the proof -- the CA never asks the site anything.
//!
//! The answer belongs to an order, not to the certificate store: it is self-signed, it carries one
//! name, and it is worthless the moment the order ends, which is why none of it is ever written to
//! disk. [`Answers`] holds the ones a live order is waiting on; [`crate::tls::SniSelector`]
//! installs one and [`crate::tls::AlpnPicker`] negotiates the token that tells the CA it may read
//! it. A browser -- which offers `h2` and `http/1.1`, never `acme-tls/1` -- must end up with the
//! name's real certificate instead, and which hook has to arrange that depends on the protocol
//! version: openssl runs the certificate callback before ALPN is negotiated on TLS 1.2 and below
//! (so the picker undoes the mistake there), and after it on TLS 1.3 (so the selector never makes
//! it there). Both hooks therefore ask the same question of the same pending answer.
//!
//! The key is generated per order and used twice, for the challenge certificate *and* for the CSR:
//! RFC 8737 §3 requires the certificate presented to the CA to be signed with the key the
//! certificate will be issued to. That is why this path cannot use `Order::finalize` (which mints a
//! key of its own after validation) and builds the CSR here instead.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use openssl::hash::MessageDigest;
use openssl::pkey::{PKey, Private};
use openssl::x509::X509;
use rcgen::{
    CertificateParams, CustomExtension, DistinguishedName, KeyPair, PKCS_ECDSA_P384_SHA384,
};

use crate::router::normalize_host;

/// `acme-tls/1` in the wire form ALPN uses: one length-prefixed name, which is also a legal
/// preference list of one.
pub const ACME_TLS_ALPN: &[u8] = b"\x0aacme-tls/1";

/// The same token without its length prefix -- the spelling `SslRef::selected_alpn_protocol()`
/// reports once it has been negotiated, which is what [`crate::tls::SniSelector`] compares against
/// to tell the CA's handshake from a browser's.
pub const ACME_TLS_ALPN_NAME: &[u8] = b"acme-tls/1";

/// One name's answer: the certificate to present and the key to sign the handshake with.
pub struct Answer {
    leaf: X509,
    key: PKey<Private>,
}

impl Answer {
    /// Put this answer on a connection. There is no chain to add: the certificate is self-signed,
    /// and the CA is checking this certificate's extension, not building a path from it.
    pub fn install(
        &self,
        ssl: &mut openssl::ssl::SslRef,
    ) -> Result<(), openssl::error::ErrorStack> {
        pingora::tls::ext::ssl_use_certificate(ssl, &self.leaf)?;
        pingora::tls::ext::ssl_use_private_key(ssl, &self.key)?;
        Ok(())
    }
}

/// The answers a live validation is waiting on, keyed by identifier.
#[derive(Default)]
pub struct Answers {
    inner: Arc<ArcSwap<BTreeMap<String, Arc<Answer>>>>,
    /// `ArcSwap` makes a read cheap, not a read-modify-write atomic. Several names can be under
    /// validation at once, and the loser of an unlocked publish stops answering `acme-tls/1` for its
    /// name — the CA's handshake then reads a certificate that is not the answer, and the order is
    /// voided. Same shape as `levels::write_lock` in `logger.rs`.
    write_lock: Mutex<()>,
}

impl Answers {
    /// Make `name` answerable until it is retracted. An order that reuses a name replaces the
    /// answer, which is the right thing: the newer order is the one the CA is about to validate.
    pub fn publish(&self, name: &str, answer: Arc<Answer>) {
        let _writing = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut map: BTreeMap<String, Arc<Answer>> = (**self.inner.load()).clone();
        map.insert(normalize_host(name).into_owned(), answer);
        self.inner.store(Arc::new(map));
    }

    pub fn retract(&self, name: &str) {
        let key = normalize_host(name);
        let _writing = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut map: BTreeMap<String, Arc<Answer>> = (**self.inner.load()).clone();
        if map.remove(key.as_ref()).is_some() {
            self.inner.store(Arc::new(map));
        }
    }

    pub fn lookup(&self, name: &str) -> Option<Arc<Answer>> {
        self.inner
            .load()
            .get(normalize_host(name).as_ref())
            .cloned()
    }

    /// How many names are under validation right now, which is what the debug log says when an
    /// answer goes in.
    pub fn len(&self) -> usize {
        self.inner.load().len()
    }
}

/// Retract the answers one order published, however that order ends. A leftover answer is not
/// dangerous -- it is a self-signed certificate nobody trusts -- but it does mean a name keeps
/// answering `acme-tls/1` with a stale digest after its order failed, and the next attempt would
/// then have to beat a guard that is already there.
pub struct Published<'a> {
    answers: &'a Answers,
    names: Vec<String>,
}

impl<'a> Published<'a> {
    pub fn new(answers: &'a Answers) -> Self {
        Published {
            answers,
            names: Vec::new(),
        }
    }

    pub fn publish(&mut self, name: &str, answer: Arc<Answer>) {
        self.answers.publish(name, answer);
        self.names.push(name.to_string());
    }
}

impl Drop for Published<'_> {
    fn drop(&mut self) {
        for name in &self.names {
            self.answers.retract(name);
        }
    }
}

/// The key an order is issued against. P-384/SHA-384, the same pair `Order::finalize` would have
/// generated, so the two challenge paths do not disagree about what a key looks like.
pub struct OrderKey(KeyPair);

impl OrderKey {
    pub fn generate() -> Result<OrderKey, String> {
        KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384)
            .map(OrderKey)
            .map_err(|e| format!("generate the order key: {e}"))
    }

    /// The PEM the certificate store wants alongside the chain.
    pub fn private_key_pem(&self) -> String {
        self.0.serialize_pem()
    }

    /// The CSR to finalize the order with: every name in one certificate, an empty subject (the
    /// names are in the extension, and a CN of the first one would only invite a client to read
    /// the certificate as being *about* that name).
    pub fn csr(&self, names: &[String]) -> Result<Vec<u8>, String> {
        let mut params =
            CertificateParams::new(names.to_vec()).map_err(|e| format!("csr parameters: {e}"))?;
        params.distinguished_name = DistinguishedName::new();
        let csr = params
            .serialize_request(&self.0)
            .map_err(|e| format!("csr: {e}"))?;
        Ok(csr.der().to_vec())
    }

    /// The self-signed certificate the CA will read for `name`: SAN `name`, and the
    /// `acmeIdentifier` extension holding the SHA-256 of the key authorization, critical because a
    /// verifier that cannot see it must not accept the certificate.
    pub fn answer(&self, name: &str, key_authorization: &str) -> Result<Arc<Answer>, String> {
        let digest = openssl::hash::hash(MessageDigest::sha256(), key_authorization.as_bytes())
            .map_err(|e| format!("digest the key authorization: {e}"))?;
        let mut params =
            CertificateParams::new(vec![name.to_string()]).map_err(|e| format!("{e}"))?;
        params.distinguished_name = DistinguishedName::new();
        params.custom_extensions = vec![CustomExtension::new_acme_identifier(&digest)];
        let issued = rcgen::CertifiedIssuer::self_signed(params, &self.0)
            .map_err(|e| format!("challenge certificate: {e}"))?;
        let leaf = X509::from_der(issued.der().as_ref())
            .map_err(|e| format!("challenge certificate is not DER: {e}"))?;
        let key = PKey::private_key_from_pem(self.0.serialize_pem().as_bytes())
            .map_err(|e| format!("order key: {e}"))?;
        Ok(Arc::new(Answer { leaf, key }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two names validating at once must both stay answerable, which is the same read-modify-write
    /// as the HTTP-01 table and fails the same way when it is not guarded.
    #[test]
    fn publishing_names_at_once_loses_none() {
        let key = OrderKey::generate().expect("a key");
        let answer = key
            .answer("first.test", "token-value.account-thumbprint")
            .expect("the answer");
        let answers = Answers::default();
        let names: Vec<String> = (0..32).map(|i| format!("alpn-{i}.test")).collect();
        std::thread::scope(|scope| {
            for name in &names {
                let answers = &answers;
                let answer = Arc::clone(&answer);
                let name = name.clone();
                scope.spawn(move || answers.publish(&name, answer));
            }
        });
        assert_eq!(answers.len(), names.len(), "every publish survived");
        for name in &names {
            assert!(
                answers.lookup(name).is_some(),
                "{name} was lost by a concurrent publish"
            );
        }
    }

    /// The extension the whole challenge rests on: OID 1.3.6.1.5.2.3.4, critical, holding the
    /// digest of the key authorization -- and of *that* key authorization, not of the token alone.
    #[test]
    fn the_answer_carries_the_digest_the_ca_reads() {
        let key = OrderKey::generate().expect("a key");
        let key_auth = "token-value.account-thumbprint";
        let answer = key.answer("www.example.com", key_auth).expect("the answer");

        let names: Vec<String> = answer
            .leaf
            .subject_alt_names()
            .into_iter()
            .flatten()
            .filter_map(|n| n.dnsname().map(str::to_string))
            .collect();
        assert_eq!(
            names,
            vec!["www.example.com".to_string()],
            "SAN is the name the CA dialled"
        );
        assert_eq!(
            answer.leaf.issuer_name().to_der().unwrap(),
            answer.leaf.subject_name().to_der().unwrap(),
            "the certificate signs itself: the CA has nothing to chain it to"
        );

        // The extension as the CA reads it, out of the DER it will actually receive: OID
        // `id-pe-acmeIdentifier` (1.3.6.1.5.5.7.1.31, RFC 8737 §1.3 -- the draft number
        // 1.3.6.1.5.2.3.4 is what old servers sent), critical, and an OCTET STRING wrapping the
        // 32-byte digest of the key authorization. openssl has no accessor for an extension it has
        // no type for, so this checks the bytes.
        let want = openssl::hash::hash(MessageDigest::sha256(), key_auth.as_bytes()).unwrap();
        let mut needle: Vec<u8> = vec![
            0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x01, 0x1f, // OID
            0x01, 0x01, 0xff, // critical
            0x04, 0x22, 0x04, 0x20, // OCTET STRING (34) wrapping OCTET STRING (32)
        ];
        needle.extend_from_slice(&want);
        let der = answer.leaf.to_der().unwrap();
        assert!(
            der.windows(needle.len()).any(|w| w == needle),
            "the acmeIdentifier extension is there, critical, with that digest"
        );

        // RFC 8737 §3: the certificate the CA reads must be signed with the key the certificate
        // will be issued to, so the handshake's key and the CSR's key are one and the same.
        let order_key = PKey::private_key_from_pem(key.private_key_pem().as_bytes()).unwrap();
        assert_eq!(
            answer
                .leaf
                .public_key()
                .unwrap()
                .public_key_to_der()
                .unwrap(),
            order_key.public_key_to_der().unwrap(),
            "the certificate's key is the order's key"
        );
    }

    /// The CSR is what the issued certificate is made of: a name missing here is a name missing
    /// from the certificate, and nothing else in the order would notice.
    #[test]
    fn the_csr_asks_for_every_name_and_proves_the_key() {
        let key = OrderKey::generate().expect("a key");
        let names = vec![
            "www.example.com".to_string(),
            "example.com".to_string(),
            "api.example.com".to_string(),
        ];
        let der = key.csr(&names).expect("a csr");
        let text = String::from_utf8_lossy(&der);
        for name in &names {
            assert!(text.contains(name), "{name} is not in the CSR");
        }
        let req = openssl::x509::X509Req::from_der(&der).expect("a parseable CSR");
        let order_key = PKey::private_key_from_pem(key.private_key_pem().as_bytes()).unwrap();
        assert!(
            req.verify(&order_key).unwrap(),
            "the CSR is signed by its key"
        );
    }

    /// Publishing is per name: one order's answer must not answer for another, and retracting one
    /// leaves the rest.
    #[test]
    fn answers_are_per_name_and_retracted_by_name() {
        let answers = Answers::default();
        let key = OrderKey::generate().unwrap();
        let a = key.answer("a.example.com", "k1").unwrap();
        let b = key.answer("b.example.com", "k2").unwrap();
        {
            let mut published = Published::new(&answers);
            published.publish("a.example.com", Arc::clone(&a));
            published.publish("B.example.com", Arc::clone(&b));
            assert_eq!(answers.len(), 2);
            assert!(Arc::ptr_eq(&answers.lookup("a.example.com").unwrap(), &a));
            // The store keys the same way the certificate store does, so a CA that sends the name
            // in another case still gets its answer.
            assert!(Arc::ptr_eq(&answers.lookup("A.EXAMPLE.COM").unwrap(), &a));
            answers.retract("a.example.com");
            assert!(answers.lookup("a.example.com").is_none());
            assert!(answers.lookup("b.example.com").is_some());
        }
        assert_eq!(
            answers.len(),
            0,
            "leaving the scope retracts what is left: b was retracted by the guard"
        );
    }

    /// A key authorization is a token and a thumbprint joined by a dot; changing either changes the
    /// digest, which is the whole defence against replaying an old answer.
    #[test]
    fn a_different_key_authorization_is_a_different_answer() {
        let key = OrderKey::generate().unwrap();
        let one = key.answer("x.example.com", "t.a").unwrap();
        let two = key.answer("x.example.com", "t.b").unwrap();
        assert_ne!(one.leaf.to_der().unwrap(), two.leaf.to_der().unwrap());
    }
}

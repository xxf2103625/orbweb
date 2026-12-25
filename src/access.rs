//! Request admission control: an IP/CIDR allow-deny list and HTTP Basic auth.

use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::{HeaderMap, HeaderName};
use ipnet::{IpNet, Ipv4Net, Ipv6Net};

use crate::config::{AccessRule, BasicAuthConfig};

/// `all`/`any`: both address families, kept as two rules so declaration order still decides
/// which family a later, more specific rule can override.
const ANY: [IpNet; 2] = [
    IpNet::V4(Ipv4Net::new_assert(Ipv4Addr::UNSPECIFIED, 0)),
    IpNet::V6(Ipv6Net::new_assert(Ipv6Addr::UNSPECIFIED, 0)),
];

/// One compiled `allow`/`deny` entry.
#[derive(Debug)]
struct Rule {
    net: IpNet,
    allow: bool,
}

/// A site's compiled `access:` list.
#[derive(Debug, Default)]
pub struct Acl {
    rules: Vec<Rule>,
}

impl Acl {
    /// Compile in declaration order, first match wins (nginx semantics). `all`/`any` means
    /// 0.0.0.0/0 plus ::/0. A bare IP becomes a /32 or /128 host route.
    /// Returns every unparseable entry, prefixed with its 1-based position.
    pub fn compile(rules: &[AccessRule]) -> Result<Acl, Vec<String>> {
        let mut compiled = Vec::with_capacity(rules.len());
        let mut errors: Vec<String> = Vec::new();
        for (index, rule) in rules.iter().enumerate() {
            let position = index + 1;
            let (value, allow) = match (rule.allow.as_deref(), rule.deny.as_deref()) {
                (Some(value), None) => (value, true),
                (None, Some(value)) => (value, false),
                (Some(_), Some(_)) => {
                    errors.push(format!(
                        "{position}: `access` entry sets both `allow` and `deny`"
                    ));
                    continue;
                }
                (None, None) => {
                    errors.push(format!(
                        "{position}: `access` entry needs exactly one of `allow` or `deny`"
                    ));
                    continue;
                }
            };
            match parse_networks(value) {
                Some(nets) => compiled.extend(nets.into_iter().map(|net| Rule { net, allow })),
                None => errors.push(format!(
                    "{position}: `access` value `{value}` is not an IP, a CIDR like 10.0.0.0/8, \
                     or `all`"
                )),
            }
        }
        if errors.is_empty() {
            Ok(Acl { rules: compiled })
        } else {
            Err(errors)
        }
    }

    /// No rules -> allow everything (this is what an unset `access:` means). An address that
    /// matches no rule is allowed too; that is why nginx needs an explicit `deny all`.
    pub fn allows(&self, ip: IpAddr) -> bool {
        self.rules
            .iter()
            .find(|rule| rule.net.contains(&ip))
            .is_none_or(|rule| rule.allow)
    }
}

/// Turn one config value into the networks it stands for.
pub(crate) fn parse_networks(value: &str) -> Option<Vec<IpNet>> {
    if matches!(value, "all" | "any") {
        return Some(ANY.to_vec());
    }
    if let Ok(net) = value.parse::<IpNet>() {
        return Some(vec![net]);
    }
    let ip = value.parse::<IpAddr>().ok()?;
    Some(vec![
        IpNet::new(ip, if ip.is_ipv4() { 32 } else { 128 }).ok()?,
    ])
}

/// A password verifier parsed out of one htpasswd line.
///
/// `Clone` is cheap on purpose: a request that names a user hands its credential to whoever does
/// the comparing, and for bcrypt that is another thread ([`BasicAuth::authenticate_async`]).
#[derive(Debug, Clone)]
enum Credential {
    /// bcrypt `$2a$`/`$2b$`/`$2y$` hash, kept verbatim for `bcrypt::verify`. Shared rather than
    /// copied: the hash is 60 bytes the blocking pool has to own.
    Bcrypt(Arc<str>),
    /// Apache `{SHA}`: base64 of the SHA-1 of the password.
    Sha1([u8; 20]),
    /// Everything else that is not a hash marker.
    Plain(Arc<[u8]>),
}

/// A named user and the password offered for them, with the comparison not yet done.
struct Attempt {
    name: String,
    password: Vec<u8>,
    credential: Credential,
}

impl Attempt {
    /// The comparison itself, on whatever thread the caller is on.
    fn verify(self) -> Option<String> {
        let ok = match &self.credential {
            Credential::Bcrypt(hash) => bcrypt::verify(&self.password, hash).unwrap_or(false),
            Credential::Sha1(digest) => ct_eq(&sha1(&self.password), digest),
            Credential::Plain(expected) => ct_eq(&self.password, expected),
        };
        ok.then_some(self.name)
    }
}

/// A site's `basic_auth:` realm and its users.
#[derive(Debug)]
pub struct BasicAuth {
    realm: String,
    users: HashMap<String, Credential>,
}

impl BasicAuth {
    /// Read and parse an htpasswd file: `name:hash` per line, `#` comments and blank lines
    /// skipped. Supported hashes: bcrypt (`$2a$`/`$2b$`/`$2y$`), Apache `{SHA}` (base64 of
    /// SHA-1), and plain text. Anything else (e.g. apr1 `$apr1$`) is a load error naming the
    /// line. Duplicate user names: last entry wins.
    pub fn load(cfg: &BasicAuthConfig) -> Result<BasicAuth, String> {
        let text =
            fs::read_to_string(&cfg.file).map_err(|e| format!("{}: {e}", cfg.file.display()))?;
        let mut users = HashMap::new();
        for (index, raw) in text.lines().enumerate() {
            // `lines()` already took the line ending; nothing else is stripped. Everything after
            // the first `:` is the stored password, spaces included — including trailing ones,
            // which `htpasswd` keeps and a password may legitimately end with.
            let line = raw.trim_start();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let position = index + 1;
            let (name, hash) = match line.split_once(':') {
                Some(half) => half,
                None => {
                    return Err(format!(
                        "{}:{position}: expected `name:hash`",
                        cfg.file.display()
                    ));
                }
            };
            if name.is_empty() {
                return Err(format!(
                    "{}:{position}: empty user name",
                    cfg.file.display()
                ));
            }
            let credential = parse_credential(hash).ok_or_else(|| {
                format!(
                    "{}:{position}: unsupported password hash `{hash}` \
                     (want bcrypt, {{SHA}} or plain)",
                    cfg.file.display()
                )
            })?;
            if let Credential::Bcrypt(hash) = &credential
                // A well-formed hash verifies the empty string to `Ok(false)`; a clipped or
                // out-of-range one errors, and `authenticate` would fold that into "wrong
                // password" forever: the user could never log in and nothing would say why.
                && bcrypt::verify("", hash).is_err()
            {
                return Err(format!(
                    "{}:{position}: malformed bcrypt hash for `{name}`",
                    cfg.file.display()
                ));
            }
            users.insert(name.to_string(), credential);
        }
        Ok(BasicAuth {
            realm: cfg.realm.clone(),
            users,
        })
    }

    /// The comparison done on the caller's own thread. The request path has only
    /// [`BasicAuth::authenticate_async`]; this twin exists so the tests below can talk about the
    /// verifier — which hash accepts which password — without each of them building a runtime.
    ///
    /// bcrypt compares the first 72 bytes of the password only, exactly like Apache's
    /// `mod_auth_basic`: bytes past 72 are ignored, so two passwords sharing a 72-byte prefix
    /// authenticate as the same user.
    #[cfg(test)]
    fn authenticate(&self, header_value: Option<&str>) -> Option<String> {
        self.attempt(header_value)?.verify()
    }

    /// The user a valid `Authorization` header names, `None` when it is missing or wrong — the
    /// entry point the request path uses.
    ///
    /// bcrypt is the reason this exists: it costs 50-100 ms of pure CPU, and a worker thread that
    /// spends it serves nobody else for the duration. A client spraying requests at a
    /// `basic_auth:` location with bcrypt hashes therefore freezes the listener one request per
    /// worker — the rate limit in front of it does not help, because each of those requests is
    /// admitted and then blocks. `{SHA}` and plain comparisons are microseconds and stay inline;
    /// only a bcrypt credential is handed to the blocking pool, so the common case pays no hop.
    pub async fn authenticate_async(
        self: &Arc<Self>,
        header_value: Option<&str>,
    ) -> Option<String> {
        let attempt = self.attempt(header_value)?;
        if !matches!(attempt.credential, Credential::Bcrypt(_)) {
            return attempt.verify();
        }
        // A blocking-pool task that panicked or was cancelled verified nothing: deny.
        tokio::task::spawn_blocking(move || attempt.verify())
            .await
            .ok()
            .flatten()
    }

    /// Who the header names and what was offered, without comparing anything: the lookup is a
    /// hash of the user name and a base64 decode, and it belongs on the calling thread.
    fn attempt(&self, header_value: Option<&str>) -> Option<Attempt> {
        let decoded = encoded_credentials(header_value)?;
        let colon = decoded.iter().position(|byte| *byte == b':')?;
        // `split_at` leaves the `:` at the head of the second half; skip it.
        let (user, rest) = decoded.split_at(colon);
        let name = std::str::from_utf8(user).ok()?;
        let credential = self.users.get(name)?.clone();
        Some(Attempt {
            name: name.to_string(),
            password: rest[1..].to_vec(),
            credential,
        })
    }

    /// Value for the `WWW-Authenticate` response header.
    pub fn challenge(&self) -> String {
        let mut realm = String::with_capacity(self.realm.len() + 2);
        for ch in self.realm.chars() {
            if ch == '"' || ch == '\\' {
                realm.push('\\');
            }
            realm.push(ch);
        }
        format!("Basic realm=\"{realm}\"")
    }
}

/// Parse one htpasswd hash field.
fn parse_credential(hash: &str) -> Option<Credential> {
    if ["$2a$", "$2b$", "$2y$"]
        .iter()
        .copied()
        .any(|prefix| hash.starts_with(prefix))
    {
        return Some(Credential::Bcrypt(Arc::from(hash)));
    }
    if let Some(digest) = hash.strip_prefix("{SHA}") {
        let digest = STANDARD.decode(digest).ok()?;
        let digest: [u8; 20] = digest.try_into().ok()?;
        return Some(Credential::Sha1(digest));
    }
    // `$apr1$`, `$6$`, `{MD5}`, `{CRYPT}`: hashes we cannot verify rather than passwords
    // that happen to start with punctuation.
    if hash.starts_with('$') || hash.starts_with('{') {
        return None;
    }
    Some(Credential::Plain(Arc::from(hash.as_bytes())))
}

/// Decode the `user:password` bytes of a `Basic` `Authorization` value.
fn encoded_credentials(header_value: Option<&str>) -> Option<Vec<u8>> {
    let (scheme, encoded) = header_value?.trim().split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    STANDARD.decode(encoded.trim()).ok()
}

/// Compare two byte strings without returning early on the first difference. The lengths
/// differ at most for a truncated digest, whose size is public anyway.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let mut diff = long.len() - short.len();
    for (byte, other) in short.iter().zip(long) {
        diff |= usize::from(byte ^ other);
    }
    diff == 0
}

/// FIPS 180-1 SHA-1, only needed to verify Apache `{SHA}` hashes; a dependency for 40 lines
/// of arithmetic is not worth it.
fn sha1(input: &[u8]) -> [u8; 20] {
    let mut state = [
        0x6745_2301u32,
        0xEFCD_AB89,
        0x98BADCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(input.len() + 72);
    msg.extend_from_slice(input);
    msg.push(0x80);
    let zeros = (56 + 64 - msg.len() % 64) % 64;
    msg.resize(msg.len() + zeros, 0);
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for block in msg.chunks_exact(64) {
        for (word, source) in w[..16].iter_mut().zip(block.chunks_exact(4)) {
            *word = u32::from_be_bytes([source[0], source[1], source[2], source[3]]);
        }
        for index in 16..80 {
            w[index] = (w[index - 3] ^ w[index - 8] ^ w[index - 14] ^ w[index - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (index, word) in w.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = next;
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(value);
        }
    }

    let mut out = [0u8; 20];
    for (index, value) in state.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&value.to_be_bytes());
    }
    out
}

/// Which peers are allowed to name the client for us (`listen.real_ip_from`).
///
/// Behind a proxy the socket peer is the proxy: every visitor arrives from one address, so an
/// IP-based `access:` rule admits or refuses the whole fleet at once and `key: client_ip` puts
/// every visitor in one rate-limit bucket. The address the proxy forwarded is the only way
/// back — and a client can put anything in `X-Forwarded-For`, so it is believed only when the
/// socket peer is one we asked to be told.
#[derive(Debug, Default)]
pub struct RealIp {
    trust: Vec<IpNet>,
}

impl RealIp {
    /// Compile `real_ip_from` entries. Same spellings as `access:`: `all`/`any`, a bare IP
    /// (a /32 or /128 host route), or a CIDR block. Returns every unparseable entry, prefixed
    /// with its 1-based position.
    pub fn compile(entries: &[String]) -> Result<RealIp, Vec<String>> {
        let mut trust = Vec::with_capacity(entries.len());
        let mut errors: Vec<String> = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            match parse_networks(entry) {
                Some(nets) => trust.extend(nets),
                None => errors.push(format!(
                    "{}: `real_ip_from` entry `{entry}` is not an IP, a CIDR like 10.0.0.0/8, \
                     or `all`",
                    index + 1
                )),
            }
        }
        if errors.is_empty() {
            Ok(RealIp { trust })
        } else {
            Err(errors)
        }
    }

    /// Nothing configured: no peer is told anything, so every request is judged by its socket
    /// peer, which is what a directly-exposed listener wants.
    pub fn is_empty(&self) -> bool {
        self.trust.is_empty()
    }

    pub fn trusted(&self, ip: IpAddr) -> bool {
        self.trust.iter().any(|net| net.contains(&normalize(ip)))
    }

    /// The address to judge this request by.
    ///
    /// The socket peer, unless it is one we trust — in which case the **rightmost** address in
    /// `X-Forwarded-For` that we do not trust: that is the last hop our proxy could not have
    /// written itself, and anything to its left was chosen by a client or by an intermediate we
    /// know nothing about. When every hop is trusted the leftmost one is the client (a chain
    /// written entirely by our own proxies); with no header at all, the peer itself.
    pub fn resolve(&self, peer: Option<IpAddr>, headers: &HeaderMap) -> Option<IpAddr> {
        let peer = peer?;
        if self.is_empty() || !self.trusted(peer) {
            return Some(peer);
        }
        let chain = forwarded_for(headers);
        Some(
            chain
                .iter()
                .rev()
                .find(|ip| !self.trusted(**ip))
                .or_else(|| chain.first())
                .copied()
                .unwrap_or(peer),
        )
    }
}

/// `http` has no constant for it, and the name has to be lowercase to be one. Read by the access
/// rules and by the proxy's own `X-Forwarded-For`, so it is one constant rather than two parses
/// per request.
pub(crate) const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");

/// Every address in the request's `X-Forwarded-For` lines, left to right, in the order the
/// proxies wrote them. An entry that is not an address is dropped rather than poisoning the
/// chain: a browser sending `X-Forwarded-For: me, 1.2.3.4` must not hide the real hop.
fn forwarded_for(headers: &HeaderMap) -> Vec<IpAddr> {
    headers
        .get_all(&X_FORWARDED_FOR)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|value| value.trim().parse::<IpAddr>().ok())
        .map(normalize)
        .collect()
}

/// A dual-stack listener — `[::]:80` on Linux — hands IPv4 clients to the v6 socket as
/// `::ffff:a.b.c.d`, and a proxy behind such a listener spells the address it forwards the
/// same way. Both have to compare as one address, as nginx does in `ngx_cidr_match`.
pub fn normalize(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn allow(value: &str) -> AccessRule {
        AccessRule {
            allow: Some(value.to_string()),
            deny: None,
        }
    }

    fn deny(value: &str) -> AccessRule {
        AccessRule {
            allow: None,
            deny: Some(value.to_string()),
        }
    }

    fn ip(value: &str) -> IpAddr {
        value.parse().expect("test address parses")
    }

    /// An htpasswd file that deletes itself when the test ends.
    struct Htpasswd(PathBuf);

    impl Htpasswd {
        fn new(content: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "orbweb-access-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::write(&path, content).expect("temp dir writable");
            Htpasswd(path)
        }

        fn config(&self) -> BasicAuthConfig {
            BasicAuthConfig {
                realm: "orbweb".to_string(),
                file: self.0.clone(),
            }
        }

        fn load(&self) -> Result<BasicAuth, String> {
            BasicAuth::load(&self.config())
        }
    }

    impl Drop for Htpasswd {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn header(user: &str, password: &str) -> String {
        format!("Basic {}", STANDARD.encode(format!("{user}:{password}")))
    }

    fn hex(digest: &[u8; 20]) -> String {
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn acl_first_match_wins() {
        // The broad `allow` comes first, so the narrower `deny` below it never gets a turn.
        let acl = Acl::compile(&[allow("10.0.0.0/8"), deny("10.1.2.0/24")]).expect("compiles");
        assert!(acl.allows(ip("10.1.2.5")));
        assert!(acl.allows(ip("10.9.9.9")));

        // Reversed order flips the verdict for the same address.
        let acl = Acl::compile(&[deny("10.1.2.0/24"), allow("10.0.0.0/8")]).expect("compiles");
        assert!(!acl.allows(ip("10.1.2.5")));
        assert!(acl.allows(ip("10.9.9.9")));
        // An address no rule mentions is allowed: nginx needs an explicit `deny all`.
        assert!(acl.allows(ip("192.168.1.1")));
    }

    #[test]
    fn acl_bare_ip_is_a_host_route() {
        let acl = Acl::compile(&[deny("10.0.0.7"), deny("::1")]).expect("compiles");
        assert!(!acl.allows(ip("10.0.0.7")));
        assert!(acl.allows(ip("10.0.0.8")));
        assert!(!acl.allows(ip("::1")));
        assert!(acl.allows(ip("::2")));
    }

    #[test]
    fn acl_ipv6_containment() {
        let acl = Acl::compile(&[allow("2001:db8::/32"), deny("all")]).expect("compiles");
        assert!(acl.allows(ip("2001:db8:0:1::5")));
        assert!(acl.allows(ip("2001:db8:ffff::")));
        assert!(!acl.allows(ip("2001:db9::1")));
        assert!(!acl.allows(ip("fe80::1")));
        assert!(!acl.allows(ip("203.0.113.9")));
    }

    #[test]
    fn acl_all_denies_everything() {
        let acl = Acl::compile(&[deny("all")]).expect("compiles");
        assert!(!acl.allows(ip("127.0.0.1")));
        assert!(!acl.allows(ip("::1")));
        assert!(!acl.allows(ip("203.0.113.7")));

        // `all` covers both families but does not outrank an earlier rule.
        let acl = Acl::compile(&[allow("127.0.0.1"), deny("all")]).expect("compiles");
        assert!(acl.allows(ip("127.0.0.1")));
        assert!(!acl.allows(ip("::1")));
    }

    #[test]
    fn empty_acl_allows_everything() {
        let acl = Acl::compile(&[]).expect("compiles");
        assert!(acl.allows(ip("203.0.113.7")));
        assert!(acl.allows(ip("::1")));
    }

    #[test]
    fn compile_reports_bad_entries() {
        let errors = Acl::compile(&[
            deny("localhost"),
            allow("10.0.0.0/33"),
            AccessRule {
                allow: Some("all".to_string()),
                deny: Some("all".to_string()),
            },
            AccessRule {
                allow: None,
                deny: None,
            },
        ])
        .expect_err("bad entries are errors");
        assert_eq!(errors.len(), 4, "every bad entry is reported: {errors:?}");
        assert!(errors[0].starts_with("1: "), "{}", errors[0]);
        assert!(errors[0].contains("`localhost`"));
        assert!(errors[1].starts_with("2: "), "{}", errors[1]);
        assert!(errors[2].contains("both `allow` and `deny`"));
        assert!(errors[3].contains("exactly one of `allow` or `deny`"));

        // A good list still compiles, and `any` is accepted as a synonym of `all`.
        Acl::compile(&[allow("any")]).expect("compiles");
    }

    #[test]
    fn sha1_vectors() {
        let vectors: &[(&[u8], &str)] = &[
            (b"", "da39a3ee5e6b4b0d3255bfef95601890afd80709"),
            (b"abc", "a9993e364706816aba3e25717850c26c9cd0d89d"),
            (
                b"The quick brown fox jumps over the lazy dog",
                "2fd4e1c67a2d28fced849ee1bb76e7391b93eb12",
            ),
        ];
        for (input, want) in vectors {
            assert_eq!(&hex(&sha1(input)), want, "sha1 of {input:?}");
        }
        // Padding boundaries: 55 bytes fit the block the 0x80 byte opens, 56 needs another.
        let boundaries: &[(usize, &str)] = &[
            (55, "c1c8bbdc22796e28c0e15163d20899b65621d65a"),
            (56, "c2db330f6083854c99d4b5bfb6e8f29f201be699"),
            (63, "03f09f5b158a7a8cdad920bddc29b81c18a551f5"),
            (64, "0098ba824b5c16427bd7a1122a5a442a25ec644d"),
            (65, "11655326c708d70319be2610e8a57d9a5b959d3b"),
        ];
        for (len, want) in boundaries {
            let input = vec![b'a'; *len];
            assert_eq!(hex(&sha1(&input)), *want, "sha1 of {len} bytes");
        }
    }

    #[test]
    fn bcrypt_round_trip() {
        let hash = bcrypt::hash("hunter2", 4).expect("hashes");
        let file = Htpasswd::new(&format!("# orbweb users\nalice:{hash}\n\n"));
        let auth = file.load().expect("loads");
        assert!(
            auth.authenticate(Some(&header("alice", "hunter2")))
                .is_some()
        );
        assert!(
            auth.authenticate(Some(&header("alice", "hunter3")))
                .is_none()
        );
        assert!(auth.authenticate(Some(&header("bob", "hunter2"))).is_none());
        assert_eq!(
            auth.authenticate(Some(&header("alice", "hunter2"))),
            Some("alice".to_string())
        );
    }

    /// The async entry point answers exactly like the blocking one, including the case that
    /// motivated it: a bcrypt credential, whose comparison runs on another thread.
    #[test]
    fn async_authentication_answers_like_the_blocking_one() {
        let hash = bcrypt::hash("hunter2", 4).expect("hashes");
        let auth = Arc::new(
            Htpasswd::new(&format!(
                "alice:{hash}\ncarol:{{SHA}}5en6G6MezRroT3XKqkdPOmY/BfQ=\n"
            ))
            .load()
            .expect("loads"),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime to await on");
        runtime.block_on(async {
            assert_eq!(
                auth.authenticate_async(Some(&header("alice", "hunter2")))
                    .await,
                Some("alice".to_string()),
                "bcrypt through the blocking pool"
            );
            assert_eq!(
                auth.authenticate_async(Some(&header("carol", "secret")))
                    .await,
                Some("carol".to_string()),
                "{{SHA}} stays inline and still answers"
            );
            assert!(
                auth.authenticate_async(Some(&header("alice", "hunter3")))
                    .await
                    .is_none(),
                "a wrong password is still no user"
            );
            assert!(
                auth.authenticate_async(Some(&header("mallory", "hunter2")))
                    .await
                    .is_none(),
                "an unknown user is still no user"
            );
        });
    }

    #[test]
    fn bcrypt_truncates_at_72_bytes() {
        let password = "a".repeat(72);
        let hash = bcrypt::hash(&password, 4).expect("hashes");
        let file = Htpasswd::new(&format!("trunc:{hash}"));
        let auth = file.load().expect("loads");
        assert!(
            auth.authenticate(Some(&header("trunc", &password)))
                .is_some()
        );
        // Like Apache, bcrypt never looks past byte 72, so the suffix is ignored...
        assert!(
            auth.authenticate(Some(&header("trunc", &format!("{password}and-more"))))
                .is_some()
        );

        // ...but a difference inside the first 72 bytes still matters.
        assert!(
            auth.authenticate(Some(&header("trunc", &"a".repeat(71))))
                .is_none()
        );
    }

    #[test]
    fn sha_hash_accepts_and_rejects() {
        let file = Htpasswd::new("carol:{SHA}5en6G6MezRroT3XKqkdPOmY/BfQ=\n");
        let auth = file.load().expect("loads");
        assert!(
            auth.authenticate(Some(&header("carol", "secret")))
                .is_some()
        );
        assert!(
            auth.authenticate(Some(&header("carol", "secreu")))
                .is_none()
        );
        assert!(
            auth.authenticate(Some(&header("carol", "secret!")))
                .is_none()
        );
        assert!(auth.authenticate(Some(&header("carol", ""))).is_none());

        let file = Htpasswd::new("carol:{SHA}not-base64!!\n");
        let err = file.load().expect_err("bad base64 is an error");
        assert!(err.contains(":1:"), "{err}");
    }

    #[test]
    fn plain_text_accepts_and_rejects() {
        let file = Htpasswd::new("dave:hunter2\neve:\n");
        let auth = file.load().expect("loads");
        assert!(
            auth.authenticate(Some(&header("dave", "hunter2")))
                .is_some()
        );
        assert!(auth.authenticate(Some(&header("dave", "hunter"))).is_none());
        assert!(
            auth.authenticate(Some(&header("dave", "hunter22")))
                .is_none()
        );
        assert!(
            auth.authenticate(Some(&header("dave", "HUNTER2")))
                .is_none()
        );
        // An empty stored password only matches an empty one.
        assert!(auth.authenticate(Some(&header("eve", ""))).is_some());
        assert!(auth.authenticate(Some(&header("eve", "x"))).is_none());
    }

    #[test]
    fn unsupported_hash_names_the_line() {
        let file = Htpasswd::new("# comment\n\nfrank:$apr1$abc$0123456789abcdef\n");
        let err = file.load().expect_err("apr1 is unsupported");
        assert!(err.contains(":3:"), "{err}");
        assert!(err.contains("$apr1$"), "{err}");

        let file = Htpasswd::new("grace no colon here\n");
        let err = file.load().expect_err("missing colon is an error");
        assert!(err.contains(":1: expected `name:hash`"), "{err}");

        let file = Htpasswd::new(":hunter2\n");
        let err = file.load().expect_err("empty name is an error");
        assert!(err.contains(":1: empty user name"), "{err}");

        let missing = BasicAuthConfig {
            realm: "orbweb".to_string(),
            file: std::env::temp_dir().join("orbweb-access-does-not-exist"),
        };
        let err = BasicAuth::load(&missing).expect_err("missing file is an error");
        assert!(err.contains("orbweb-access-does-not-exist"), "{err}");
    }

    #[test]
    fn malformed_authorization_headers() {
        let file = Htpasswd::new("alice:{SHA}5en6G6MezRroT3XKqkdPOmY/BfQ=\noscar:pas:sword\n");
        let auth = file.load().expect("loads");
        let good = header("alice", "secret");
        assert!(auth.authenticate(Some(&good)).is_some());

        let bad = [
            None,
            Some(""),
            Some("Basic"),
            Some("Basic "),
            Some("Basic not base64 !!"),
            Some("Bearer YWxpY2U6c2VjcmV0"),
            // Decodes to `alice` with no `:` separator.
            Some("Basic YWxpY2U"),
            // Scheme without credentials, and an unknown scheme.
            Some("Basic  "),
            Some("YWxpY2U6c2VjcmV0"),
        ];
        for value in bad {
            assert_eq!(auth.authenticate(value), None, "accepted {value:?}");
        }

        // The scheme is case-insensitive and extra whitespace is tolerated.
        assert!(
            auth.authenticate(Some(&format!("basic {}", STANDARD.encode("alice:secret"))))
                .is_some()
        );
        assert!(
            auth.authenticate(Some(&format!(
                "  BASIC {}",
                STANDARD.encode("alice:secret")
            )))
            .is_some()
        );
        // A password may contain the separator, and so may a plain-text hash field.
        assert!(
            auth.authenticate(Some(&header("oscar", "pas:sword")))
                .is_some()
        );
        assert!(auth.authenticate(Some(&header("oscar", "pas"))).is_none());
        // Non-ASCII credentials are not valid header text; `to_str` rejects them upstream.
        assert!(auth.authenticate(Some("Basic 34Ttha3ipDo=")).is_none());
    }

    #[test]
    fn duplicate_user_last_wins() {
        let file = Htpasswd::new("heidi:first\nheidi:second\n");
        let auth = file.load().expect("loads");
        assert!(auth.authenticate(Some(&header("heidi", "first"))).is_none());
        assert!(
            auth.authenticate(Some(&header("heidi", "second")))
                .is_some()
        );
    }

    #[test]
    fn challenge_escapes_quotes() {
        let file = Htpasswd::new("alice:plain\n");
        let auth = file.load().expect("loads");
        assert_eq!(auth.challenge(), "Basic realm=\"orbweb\"");

        let quoted = BasicAuth {
            realm: "the \"inner\" circle".to_string(),
            users: HashMap::new(),
        };
        assert_eq!(
            quoted.challenge(),
            "Basic realm=\"the \\\"inner\\\" circle\""
        );

        let backslash = BasicAuth {
            realm: "C:\\temp".to_string(),
            users: HashMap::new(),
        };
        assert_eq!(backslash.challenge(), "Basic realm=\"C:\\\\temp\"");
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq(b"", b""));
        assert!(ct_eq(b"digest", b"digest"));
        assert!(!ct_eq(b"digest", b"digests"));
        assert!(!ct_eq(b"digests", b"digest"));
        assert!(!ct_eq(b"digest", b"digesu"));
        assert!(!ct_eq(b"", b"\0"));
    }

    fn trust(entries: &[&str]) -> RealIp {
        RealIp::compile(&entries.iter().map(|s| s.to_string()).collect::<Vec<_>>())
            .expect("compiles")
    }

    fn xff(lines: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for line in lines {
            headers.append(
                X_FORWARDED_FOR,
                HeaderValue::from_str(line).expect("header value"),
            );
        }
        headers
    }

    /// The default is the whole point of the field being opt-in: nothing a client sends about
    /// its own address is believed, so a directly-exposed listener keeps judging requests by
    /// the socket peer even with a forged header in front of it.
    #[test]
    fn no_trust_means_the_socket_peer() {
        let real = RealIp::default();
        assert!(real.is_empty());
        assert_eq!(
            real.resolve(ip("203.0.113.7").into(), &xff(&["198.51.100.9"])),
            Some(ip("203.0.113.7"))
        );
    }

    /// The attack the trust list exists for: a client behind no proxy at all claims to be
    /// someone the `access:` list admits.
    #[test]
    fn an_untrusted_peer_cannot_name_anyone() {
        let real = trust(&["10.0.0.0/8"]);
        assert_eq!(
            real.resolve(ip("203.0.113.7").into(), &xff(&["10.9.9.9"])),
            Some(ip("203.0.113.7"))
        );
    }

    /// Right to left, not left to right: the leftmost entry is the one the client wrote itself.
    #[test]
    fn the_rightmost_untrusted_hop_wins() {
        let real = trust(&["127.0.0.1", "10.0.0.0/8"]);
        assert_eq!(
            real.resolve(
                ip("127.0.0.1").into(),
                &xff(&["198.51.100.9, 203.0.113.7, 10.2.2.2"])
            ),
            Some(ip("203.0.113.7"))
        );
    }

    /// A chain written entirely by trusted proxies ends at the real client on the left.
    #[test]
    fn an_all_trusted_chain_ends_at_the_leftmost() {
        let real = trust(&["127.0.0.1", "10.0.0.0/8"]);
        assert_eq!(
            real.resolve(ip("127.0.0.1").into(), &xff(&["203.0.113.7, 10.2.2.2"])),
            Some(ip("203.0.113.7"))
        );
    }

    #[test]
    fn a_trusted_peer_with_no_header_is_its_own_client() {
        let real = trust(&["127.0.0.1"]);
        assert_eq!(
            real.resolve(ip("127.0.0.1").into(), &HeaderMap::new()),
            Some(ip("127.0.0.1"))
        );
        // An empty or junk value must not become "the client is 0.0.0.0" either.
        assert_eq!(
            real.resolve(ip("127.0.0.1").into(), &xff(&[""])),
            Some(ip("127.0.0.1"))
        );
        assert_eq!(
            real.resolve(ip("127.0.0.1").into(), &xff(&["me, myself"])),
            Some(ip("127.0.0.1"))
        );
    }

    /// Several header lines are one chain in the order they arrived (nginx appends to the last,
    /// but a client can send its own line first), and a junk entry in the middle is skipped
    /// rather than hiding the hop behind it.
    #[test]
    fn header_lines_are_one_chain_and_junk_is_skipped() {
        let real = trust(&["127.0.0.1"]);
        assert_eq!(
            real.resolve(
                ip("127.0.0.1").into(),
                &xff(&["198.51.100.9", "junk, 203.0.113.7"])
            ),
            Some(ip("203.0.113.7"))
        );
    }

    #[test]
    fn all_trusts_any_peer() {
        let real = trust(&["all"]);
        assert!(!real.is_empty());
        assert_eq!(
            real.resolve(ip("198.51.100.9").into(), &xff(&["203.0.113.7"])),
            Some(ip("203.0.113.7"))
        );
        // ...including one that is not a proxy, which is why `check` warns about this.
        assert!(real.trusted(ip("203.0.113.7")));
    }

    /// A proxy behind a dual-stack listener forwards IPv4 clients as `::ffff:a.b.c.d`; that has
    /// to be the same address as the dotted-quad spelling in the trust list.
    #[test]
    fn mapped_v6_is_the_same_address() {
        // The peer: a dual-stack listener hands it over as `::ffff:10.2.2.2`, and the trust list
        // says `10.0.0.0/8`.
        let real = trust(&["10.0.0.0/8"]);
        assert!(real.trusted(ip("::ffff:10.2.2.2")));
        assert_eq!(
            real.resolve(ip("::ffff:10.2.2.2").into(), &xff(&["203.0.113.7"])),
            Some(ip("203.0.113.7"))
        );
        // The forwarded address: the address handed back is the dotted spelling, so an IPv4
        // `access:` rule matches it and the access log prints one form, not two.
        let real = trust(&["127.0.0.1"]);
        assert_eq!(
            real.resolve(ip("127.0.0.1").into(), &xff(&["::ffff:203.0.113.7"])),
            Some(ip("203.0.113.7"))
        );
    }

    #[test]
    fn unparseable_entries_are_named_with_their_position() {
        let errors = RealIp::compile(&[
            "10.0.0.0/8".to_string(),
            "nope".to_string(),
            "10/8".to_string(),
        ])
        .expect_err("two of three are junk");
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].starts_with("2:"), "{errors:?}");
        assert!(errors[0].contains("`nope`"), "{errors:?}");
        assert!(errors[1].starts_with("3:"), "{errors:?}");
    }

    /// No peer, no address: unix listeners. Nothing downstream has to special-case it, and a
    /// trust list cannot turn "unknown" into an address out of a header.
    #[test]
    fn no_peer_at_all() {
        let real = trust(&["all"]);
        assert_eq!(real.resolve(None, &xff(&["203.0.113.7"])), None);
    }
}

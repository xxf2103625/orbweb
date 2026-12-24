//! Request admission control: an IP/CIDR allow-deny list and HTTP Basic auth.

use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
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
#[derive(Debug)]
enum Credential {
    /// bcrypt `$2a$`/`$2b$`/`$2y$` hash, kept verbatim for `bcrypt::verify`.
    Bcrypt(String),
    /// Apache `{SHA}`: base64 of the SHA-1 of the password.
    Sha1([u8; 20]),
    /// Everything else that is not a hash marker.
    Plain(Vec<u8>),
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

    /// The user a valid `Authorization` header names, `None` when it is missing or wrong.
    ///
    /// bcrypt compares the first 72 bytes of the password only, exactly like Apache's
    /// `mod_auth_basic`: bytes past 72 are ignored, so two passwords sharing a 72-byte prefix
    /// authenticate as the same user.
    pub fn authenticate(&self, header_value: Option<&str>) -> Option<&str> {
        let decoded = encoded_credentials(header_value)?;
        let colon = decoded.iter().position(|byte| *byte == b':')?;
        // `split_at` leaves the `:` at the head of the second half; skip it.
        let (user, rest) = decoded.split_at(colon);
        let password = &rest[1..];
        let name = std::str::from_utf8(user).ok()?;
        let (name, credential) = self.users.get_key_value(name)?;
        let ok = match credential {
            Credential::Bcrypt(hash) => bcrypt::verify(password, hash).unwrap_or(false),
            Credential::Sha1(digest) => ct_eq(&sha1(password), digest),
            Credential::Plain(expected) => ct_eq(password, expected),
        };
        ok.then_some(name.as_str())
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
        return Some(Credential::Bcrypt(hash.to_string()));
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
    Some(Credential::Plain(hash.as_bytes().to_vec()))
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

#[cfg(test)]
mod tests {
    use super::*;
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
            Some("alice")
        );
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
}

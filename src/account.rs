//! The one admin account: its name and its password, both read from the configuration and nothing
//! else.
//!
//! The design in one line: `server.admin.account` names the account (`orbweb` when nobody writes
//! it) and `server.admin.password` is the credential. Left out, the password is generated at
//! start-up, printed in the console, and lives for that process only -- there is no credential file
//! next to the configuration, so nothing here is remembered that the configuration does not say.
//!
//! That is the whole trade, and it is the reason [`crate::config`] refuses a public bind with no
//! password written: a password that changes every restart is workable on a loopback port you read
//! off the console, and a coin flip in front of the internet, where anyone may send guesses to
//! `POST /login` for as long as the port is up. It is also why `--upgrade` needs the password
//! written: the new process would otherwise generate a different one and log every browser out
//! mid-handover.

/// The account name a box gets when nobody chooses one: `server.admin.account`'s default.
pub const ACCOUNT: &str = "orbweb";

/// Whether `name` can be an account name: 1..=64 characters of the shapes a login is typed from, so
/// a hand-edited configuration fails in `check` instead of producing a name that survives into a
/// start-up line, a `/whoami` string, and an audit row with spaces in it.
pub(crate) fn valid_account(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@'))
}

/// 32 characters with the shapes people confuse for each other left out (no `0`/`o`, `1`/`l`/`i`),
/// so a password read aloud or copied off a console is the password that gets typed. 24 of them is
/// 120 bits, well past what a login endpoint with a per-address throttle can be probed for.
const ALPHABET: [char; 32] = [
    '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'j', 'k', 'm',
    'n', 'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'A', 'B',
];

const PASSWORD_LEN: usize = 24;

/// Where the effective password came from, which is what the console line has to say.
#[derive(Debug, PartialEq, Eq)]
pub enum Origin {
    /// `server.admin.password`.
    Config,
    /// Generated here, for this process only: nothing remembers it, so the next start makes another.
    Generated,
    /// Asked to generate and the machine had no randomness, so there is no password at all. `reason`
    /// is what the console says; every request is refused until the configuration supplies one.
    Ephemeral { reason: String },
}

/// The password plus the Chinese sentences for the console, in the order they should be printed.
/// Sentences come out unprefixed; the caller puts `orbweb: ` in front of each, which is how every
/// other plain line this binary prints is introduced.
pub struct Resolved {
    pub password: String,
    pub origin: Origin,
    pub lines: Vec<String>,
}

/// Decide the password for this process. Never fails: a machine without randomness leaves the
/// management port with no credential to check, and says which half failed rather than answering
/// unauthenticated.
pub fn resolve(account: &str, pinned: Option<&str>) -> Resolved {
    if let Some(password) = pinned.filter(|value| !value.is_empty()) {
        return Resolved {
            lines: vec![format!(
                "管理员账号 {account},密码来自配置 server.admin.password"
            )],
            password: password.to_string(),
            origin: Origin::Config,
        };
    }
    match generate() {
        Some(password) => Resolved {
            lines: vec![format!(
                "管理员账号 {account},密码 {password}(随机的 {} 位,只活到这个进程重启;要固定就写 \
                 server.admin.password)",
                PASSWORD_LEN
            )],
            password,
            origin: Origin::Generated,
        },
        // No system randomness is a broken machine, not a configuration problem; a password nobody
        // can generate is a management port nobody can use, so say which half failed.
        None => Resolved {
            lines: vec![format!(
                "管理员账号 {account} 起不出来:系统随机数不可用,这个进程的管理接口没有密码可用;\
                 写 server.admin.password 就能用"
            )],
            password: String::new(),
            origin: Origin::Ephemeral {
                reason: "系统随机数不可用".to_string(),
            },
        },
    }
}

/// 24 characters out of [`ALPHABET`], one random byte per character with the low 5 bits taken (32
/// symbols divide 256 exactly, so this is unbiased without any rejection loop).
fn generate() -> Option<String> {
    let mut buf = [0u8; PASSWORD_LEN];
    openssl::rand::rand_bytes(&mut buf).ok()?;
    Some(
        buf.iter()
            .map(|byte| ALPHABET[usize::from(byte & 0x1f)])
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_password_is_24_characters_of_the_unambiguous_alphabet() {
        let resolved = resolve(ACCOUNT, None);
        assert_eq!(resolved.origin, Origin::Generated);
        assert_eq!(
            resolved.password.len(),
            PASSWORD_LEN,
            "{:?}",
            resolved.password
        );
        assert!(
            resolved.password.chars().all(|c| ALPHABET.contains(&c)),
            "the password should only use the unambiguous alphabet: {}",
            resolved.password
        );
        // The console is the only place it appears now, so the line has to carry it whole.
        assert!(
            resolved
                .lines
                .iter()
                .any(|line| line.contains(&resolved.password) && line.contains("随机的")),
            "{:?}",
            resolved.lines
        );
    }

    #[test]
    fn a_restart_generates_another_one_because_nothing_remembers_it() {
        // The contract the file used to provide and no longer does: two starts, two passwords. This
        // is why a public bind has to write one (`crate::config`) and why `--upgrade` reads the
        // configuration rather than the previous process.
        let first = resolve(ACCOUNT, None);
        let second = resolve(ACCOUNT, None);
        assert_ne!(first.password, second.password);
        assert!(
            !second
                .lines
                .iter()
                .any(|line| line.contains(&first.password)),
            "the old password should not be printed again: {:?}",
            second.lines
        );
    }

    #[test]
    fn a_password_in_the_configuration_is_the_one_used() {
        let resolved = resolve(ACCOUNT, Some("typed-by-hand-1234"));
        assert_eq!(resolved.password, "typed-by-hand-1234");
        assert_eq!(resolved.origin, Origin::Config);
        assert!(
            resolved
                .lines
                .iter()
                .any(|line| line.contains("server.admin.password")),
            "{:?}",
            resolved.lines
        );
        // `password: ""` is a `check` error, but `resolve` is also reached by configurations that
        // arrived by another route, and an empty credential must not mean "no password".
        assert_eq!(resolve(ACCOUNT, Some("")).origin, Origin::Generated);
    }

    #[test]
    fn the_console_names_the_account_the_configuration_names() {
        let resolved = resolve("deploy-bot", Some("typed-by-hand-1234"));
        assert!(
            resolved
                .lines
                .iter()
                .any(|line| line.starts_with("管理员账号 deploy-bot,")),
            "{:?}",
            resolved.lines
        );
    }

    #[test]
    fn an_account_name_has_to_be_shaped_like_one() {
        for name in [
            "orbweb",
            "deploy-bot",
            "ops.admin",
            "ci+build",
            "bot@example.com",
        ] {
            assert!(valid_account(name), "{name} should be a name");
        }
        for name in ["", " ", "two words", "账号", &"x".repeat(65), "tab\there"] {
            assert!(!valid_account(name), "{name} should not be a name");
        }
    }

    #[test]
    fn passwords_do_not_repeat_and_no_ambiguous_character_appears_in_1000() {
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..1000 {
            let password = generate().expect("randomness");
            assert_eq!(password.len(), PASSWORD_LEN);
            for c in "0o1lI".chars() {
                assert!(!password.contains(c), "{password} carries {c}");
            }
            assert!(seen.insert(password), "a password came out twice");
        }
    }
}

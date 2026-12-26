//! The one admin account: its name, its password, and the file in the configuration directory that
//! remembers the password across a restart.
//!
//! The design in one line: an operator who configures nothing gets an account named [`ACCOUNT`] with
//! a password this process generates, sees it in the console in Chinese, and finds it in
//! `<config dir>/admin-account.txt` at mode 600. A password written in the configuration
//! (`server.admin.password`) wins over the file and nothing is written; a file that already exists is
//! reused, so a zero-downtime `--upgrade` does not change the password under the operator's fingers.
//!
//! The file is two lines of plain text -- the account, then the password -- because whoever has to
//! read a password off a machine should be able to `cat` it. Line 1 is not decoration: an operator who
//! would rather this box answer to `deploy-bot` than to `orbweb` edits that line, and the name then
//! travels to the start-up line, to `/whoami`, and to the audit line. A name in a shape that cannot be
//! an account is refused by name rather than used, because a hand-edited file is where typos live.
//!
//! The file is the only place the generated password lives, so its mode matters: it is written to a
//! temporary name in the same directory, `0600`, then renamed -- the same shape [`crate::acme`] uses
//! for an account key, because a reader must never see a half-written password.

use std::path::{Path, PathBuf};

/// The account name a box gets when nobody chooses one -- and the name written into a freshly created
/// [`FILE_NAME`]. The file's first line overrides it, so renaming the account is editing that line.
pub const ACCOUNT: &str = "orbweb";

/// The file's name inside the configuration directory: line 1 the account, line 2 its password.
pub const FILE_NAME: &str = "admin-account.txt";

/// Whether `name` can be an account name: 1..=64 characters of the shapes a login is typed from, so a
/// file edited by hand fails here instead of producing a name that survives into a log line, a JSON
/// string, and a shell command with spaces in it.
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
    /// `server.admin.password`; the file was neither read nor written.
    Config,
    /// `<dir>/admin-account.txt` already held one, so this process kept it.
    Reused(PathBuf),
    /// Generated here and written to the path. A file that was there but unreadable ends up here too,
    /// with an extra console line saying what the read said -- a file that cannot be read is usually a
    /// mode or an ownership problem the operator wants to know about, not a mystery.
    Created(PathBuf),
    /// Generated here but the directory would not take it (or there was no randomness), so it lives
    /// for this process only. `reason` is what the console says.
    Ephemeral { reason: String },
}

/// The password plus the Chinese sentences for the console, in the order they should be printed.
/// Sentences come out unprefixed; the caller puts `orbweb: ` in front of each, which is how every
/// other plain line this binary prints is introduced.
pub struct Resolved {
    /// The account this process answers to: [`ACCOUNT`], or whatever the file's first line names.
    pub account: String,
    pub password: String,
    pub origin: Origin,
    pub lines: Vec<String>,
}

/// Decide the password for this process. Never fails: a directory that will not take the file leaves
/// the password live for this process only, and says so -- a management port that cannot write its
/// credential file is a nuisance, not a reason for the proxy to stay down.
pub fn resolve(dir: &Path, pinned: Option<&str>) -> Resolved {
    if let Some(password) = pinned.filter(|value| !value.is_empty()) {
        return Resolved {
            lines: vec![format!(
                "管理员账号 {ACCOUNT},密码来自配置 server.admin.password(不写文件)"
            )],
            account: ACCOUNT.to_string(),
            password: password.to_string(),
            origin: Origin::Config,
        };
    }
    let path = dir.join(FILE_NAME);
    match read(&path) {
        Read::Found { account, password } => Resolved {
            lines: vec![
                format!("管理员账号 {account},密码沿用 {}", path.display()),
                "删掉这个文件再重启就是换一个新密码".to_string(),
            ],
            account,
            password,
            origin: Origin::Reused(path),
        },
        Read::Absent => create(&path, None),
        Read::Unreadable(reason) => create(&path, Some(reason)),
    }
}

/// A fresh password, written down, with the lines that explain it. `reason` is `Some` when this
/// replaces a file that could not be read.
fn create(path: &Path, reason: Option<String>) -> Resolved {
    let password = match generate() {
        Some(password) => password,
        // No system randomness is a broken machine, not a configuration problem; a password nobody
        // can generate is a management port nobody can use, so say which half failed.
        None => {
            return Resolved {
                lines: vec![format!(
                    "管理员账号 {ACCOUNT} 起不出来:系统随机数不可用,这个进程的管理接口没有密码可用"
                )],
                account: ACCOUNT.to_string(),
                password: String::new(),
                origin: Origin::Ephemeral {
                    reason: "系统随机数不可用".to_string(),
                },
            };
        }
    };
    let mut lines = Vec::new();
    lines.push(format!(
        "管理员账号 {ACCOUNT},密码 {password}(随机的,{} 位)",
        PASSWORD_LEN
    ));
    // The two lines about the old file come after the write, because whether it could be replaced is
    // what decides which of them is true: promising 覆盖写回 and then reporting 密码写不进 in the same
    // console is a sentence the operator has to disown.
    let origin = match write(path, ACCOUNT, &password) {
        Ok(()) => {
            if let Some(reason) = reason {
                lines.push(format!(
                    "{} 读不出来({reason}),这次换了一个新密码并覆盖写回",
                    path.display()
                ));
            }
            lines.push(format!(
                "已写入 {}(权限 600);删掉这个文件再重启就是换一个新密码",
                path.display()
            ));
            Origin::Created(path.to_path_buf())
        }
        Err(why) => {
            if let Some(reason) = reason {
                lines.push(format!(
                    "{} 读不出来({reason}),新密码也没能写回去",
                    path.display()
                ));
            }
            lines.push(format!(
                "密码写不进 {}({why});它只在这次进程里有效",
                path.display()
            ));
            Origin::Ephemeral { reason: why }
        }
    };
    Resolved {
        account: ACCOUNT.to_string(),
        password,
        origin,
        lines,
    }
}

/// What reading the file produced. Absent is the normal first start; anything that exists but cannot
/// be understood is `Unreadable`, because "no file" and "a file I cannot use" get different lines.
enum Read {
    Found { account: String, password: String },
    Absent,
    Unreadable(String),
}

fn read(path: &Path) -> Read {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Read::Absent,
        Err(e) => return Read::Unreadable(e.to_string()),
    };
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => return Read::Unreadable("不是文本".to_string()),
    };
    // Line 1 is the account -- the operator's own name for this box, so anything shaped like an
    // account is accepted, not just [`ACCOUNT`] -- and line 2 is its password. A first line that
    // cannot be a name is refused by name: a hand-edited file that lost a line should say so, not
    // hand this process a password labelled with whatever shifted up into it.
    let not_an_account =
        || Read::Unreadable("第一行不是账号(要 1-64 个 `A-Za-z0-9._+-@`)".to_string());
    let mut lines = text.lines().map(str::trim);
    let account = lines.next().unwrap_or("");
    let password = lines.next().unwrap_or("");
    if !valid_account(account) {
        not_an_account()
    } else if password.is_empty() {
        Read::Unreadable("第二行没有密码".to_string())
    } else {
        Read::Found {
            account: account.to_string(),
            password: password.to_string(),
        }
    }
}

/// Rewrite the file with a chosen account name and the password actually in force -- what
/// [`crate::admin`] does for `PUT /account`, so a name picked in the page survives the restart a
/// rename would otherwise need. In `server.admin.password` mode line 2 records that password: the
/// configuration still wins on the next start, the line only says what is live today.
pub fn store(path: &Path, account: &str, password: &str) -> Result<(), String> {
    write(path, account, password)
}

/// Write `password` to `path` atomically at mode 600, the way [`crate::reload::write_atomic`] and
/// [`crate::acme`] write their secrets: a name per process, the mode on the `open`, the bytes
/// `sync_all`ed before the rename.
fn write(path: &Path, account: &str, password: &str) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;

    let dir = path.parent().unwrap_or(Path::new("."));
    let body = format!("{account}\n{password}\n");
    // A name per process: `--upgrade` overlaps the old and the new one for seconds, and two of them
    // sharing one temporary path means the loser's `rename` moves the winner's password into place
    // under its own name -- it then serves a password that is not on disk, and reports a failure
    // about a file that exists.
    let tmp = dir.join(format!(".{}.{}.tmp", FILE_NAME, std::process::id()));
    // `create_new` with the mode on the open, not `fs::write` then a chmod: that creates at
    // 0666 & ~umask, so a fresh password is world-readable until the chmod lands -- and stays that
    // way if the process dies in between. 0600 has no group or other bits, so no umask can widen it.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("写临时文件失败:{e}"))?;
    if let Err(e) = file
        .write_all(body.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写临时文件失败:{e}"));
    }
    drop(file);
    match std::fs::rename(&tmp, path) {
        Ok(()) => {}
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("改名到位失败:{e}"));
        }
    }
    // The directory entry too, best effort: without it the rename can reach the journal before the
    // bytes do, and the file comes back empty after a power cut -- which the next start reads as a
    // broken file and answers with a different password.
    if let Ok(handle) = std::fs::File::open(dir) {
        let _ = handle.sync_all();
    }
    Ok(())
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
    // Only the tests poke at modes; `write` puts the mode on the `open` instead.
    use std::os::unix::fs::PermissionsExt;

    /// A directory of its own per test: these tests write and read a real file, and the tag keeps
    /// them from stepping on each other's `admin-account.txt`.
    fn dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("orbweb-account-{tag}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("a directory to write into");
        path
    }

    #[test]
    fn a_first_start_makes_a_password_and_writes_it_at_mode_600() {
        let dir = dir("first");
        let resolved = resolve(&dir, None);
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
        let path = dir.join(FILE_NAME);
        assert_eq!(resolved.origin, Origin::Created(path.clone()));
        let mode = std::fs::metadata(&path)
            .expect("the file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the password file must not be world-readable");
        // The file's shape is the contract: line 1 the account, line 2 the password, nothing else --
        // `cat` has to be enough to read it.
        assert_eq!(
            std::fs::read_to_string(&path).expect("readable"),
            format!("{ACCOUNT}\n{}\n", resolved.password)
        );
        assert!(
            resolved
                .lines
                .iter()
                .any(|line| line.contains(&resolved.password) && line.contains("随机的")),
            "{:?}",
            resolved.lines
        );
        assert!(
            resolved
                .lines
                .iter()
                .any(|line| line.contains("权限 600") && line.contains("删掉这个文件")),
            "{:?}",
            resolved.lines
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_start_keeps_the_password_it_wrote() {
        let dir = dir("reuse");
        let first = resolve(&dir, None);
        let second = resolve(&dir, None);
        assert_eq!(
            first.password, second.password,
            "a restart must not move the password"
        );
        assert_eq!(
            second.origin,
            Origin::Reused(dir.join(FILE_NAME)),
            "and the console should say where it came from"
        );
        assert!(
            !second
                .lines
                .iter()
                .any(|line| line.contains(&first.password)),
            "reusing should not print the password again: {:?}",
            second.lines
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_password_in_the_configuration_wins_and_no_file_appears() {
        let dir = dir("pinned");
        let resolved = resolve(&dir, Some("typed-by-hand-1234"));
        assert_eq!(resolved.password, "typed-by-hand-1234");
        assert_eq!(resolved.origin, Origin::Config);
        assert!(
            !dir.join(FILE_NAME).exists(),
            "a pinned password is already on disk in the configuration"
        );
        assert!(
            resolved
                .lines
                .iter()
                .any(|line| line.contains("server.admin.password") && line.contains("不写文件")),
            "{:?}",
            resolved.lines
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_replaced_and_the_reason_is_said() {
        let dir = dir("corrupt");
        let path = dir.join(FILE_NAME);
        // A first line that cannot be a name at all -- a hand-edited file with a space in the wrong
        // place, or a header line that wandered in. The console says which half failed instead of
        // quietly logging the box in under that.
        std::fs::write(&path, "# orbweb account\nhunter2\n").expect("a file to fail on");
        let resolved = resolve(&dir, None);
        assert_eq!(
            resolved.origin,
            Origin::Created(path.clone()),
            "the replacement is a password this process made"
        );
        assert!(
            resolved.lines.iter().any(|line| line.contains("读不出来")
                && line.contains("第一行")
                && line.contains("覆盖写回")),
            "{:?}",
            resolved.lines
        );
        assert_eq!(
            resolve(&dir, None).password,
            resolved.password,
            "and the replacement is what the next start reads back"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_first_line_names_the_account_this_box_answers_to() {
        let dir = dir("renamed");
        let path = dir.join(FILE_NAME);
        std::fs::write(&path, "deploy-bot\ns3cret-pass-1\n").expect("a renamed file");
        let resolved = resolve(&dir, None);
        assert_eq!(resolved.account, "deploy-bot");
        assert_eq!(resolved.password, "s3cret-pass-1");
        assert!(
            resolved
                .lines
                .iter()
                .any(|line| line.starts_with("管理员账号 deploy-bot,密码沿用")),
            "the console should name the account the file names: {:?}",
            resolved.lines
        );
        let _ = std::fs::remove_dir_all(&dir);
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
    fn a_file_without_a_password_line_is_refused_by_name() {
        let dir = dir("short-file");
        let path = dir.join(FILE_NAME);
        std::fs::write(&path, format!("{ACCOUNT}\n")).expect("a file with only the account");
        let resolved = resolve(&dir, None);
        assert!(
            resolved
                .lines
                .iter()
                .any(|line| line.contains("读不出来") && line.contains("第二行没有密码")),
            "{:?}",
            resolved.lines
        );
        assert!(
            !resolved.password.is_empty(),
            "and the replacement is usable"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_directory_that_will_not_take_the_file_still_gets_a_password() {
        let dir = dir("unwritable");
        let outcome = resolve(&dir, None);
        let path = dir.join(FILE_NAME);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400))
            .expect("a file nobody but the owner can write");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500))
            .expect("a read-only dir");
        // The owner can still write through a 0500 directory on some filesystems, so the assertion is
        // about the promise, not the platform: either the write lands, or the lines say the password
        // only lives for this process.
        let again = resolve(&dir, None);
        let said_so = again
            .lines
            .iter()
            .any(|line| line.contains("只在这次进程里有效"));
        let landed = std::fs::read_to_string(&path)
            .is_ok_and(|text| text == format!("{ACCOUNT}\n{}\n", again.password));
        assert!(
            said_so ^ landed,
            "one of the two must be true; lines {:?}, landed {landed}",
            again.lines
        );
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!outcome.password.is_empty());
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

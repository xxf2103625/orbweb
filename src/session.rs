//! Browser sessions for the admin API.
//!
//! A bearer password is what a script uses; a browser cannot be told to keep one out of its own
//! storage, so `POST /login` trades the password for a cookie instead. What that cookie is worth,
//! which requests have to prove they came from the page that got it, and how many wrong passwords one
//! address may try all live here — the HTTP shape stays in `admin.rs`.
//!
//! Sessions live in this process and nowhere else. A restart logs every browser out, which is the
//! honest price of not storing a secret key that itself needs a place to live and a rotation plan.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A session goes idle this long after the last request that used it. Long enough to survive a
/// lunch break and a restart-free deploy, short enough that a left-open tab on a shared machine is
/// not a permanent door.
pub const IDLE: Duration = Duration::from_secs(8 * 3600);
/// ...and it dies at this age whatever it has been doing, so sliding use cannot make a cookie
/// immortal.
pub const MAX_AGE: Duration = Duration::from_secs(24 * 3600);
/// One address may fail this many logins per [`WINDOW`] before it is told to wait.
pub const MAX_FAILURES: u32 = 10;
pub const WINDOW: Duration = Duration::from_secs(60);
/// Roughly one entry per open tab: past this the session that expires soonest makes room, so a
/// script that logs in a thousand times cannot grow the table without bound.
const CAP: usize = 1024;
/// Bound memory even when a distributed attack uses more than 4096 source addresses per window.
const ATTEMPT_CAP: usize = 4096;

/// What `POST /login` hands back: the cookie value, the value its companion (readable) cookie has
/// to carry back in a header, and the `Max-Age` for both. The idle window is not a cookie attribute
/// -- every request that uses the session pushes it out again -- so it is not offered here.
pub struct Issued {
    pub id: String,
    pub csrf: String,
    pub max_age_in: Duration,
}

/// What a presented cookie carries. There is one account per process and its name is process state
/// (`crate::admin::AdminState::account`), not session state: renaming the account must not leave the
/// sessions already handed out calling it the old name.
pub struct Resolved {
    pub csrf: String,
}

struct Entry {
    csrf: String,
    idle: Instant,
    expires: Instant,
}

#[derive(Clone, Copy)]
struct Attempts {
    window: Instant,
    failures: u32,
}

/// The table plus the login-attempt counters. Both are keyed by what the request itself carries, so
/// neither needs a background task: entries are dropped when they are looked at, or when the table
/// is next written to.
#[derive(Default)]
pub struct Sessions {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    by_id: HashMap<String, Entry>,
    attempts: HashMap<IpAddr, Attempts>,
    last_attempt_sweep: Option<Instant>,
}

impl Sessions {
    /// Mint a session. `None` only if the system's randomness failed, which the caller turns into a
    /// 500 rather than a silent 401.
    pub fn issue(&self) -> Option<Issued> {
        self.issue_at(Instant::now())
    }

    fn issue_at(&self, now: Instant) -> Option<Issued> {
        let id = random_hex(32)?;
        let csrf = random_hex(16)?;
        let mut inner = self.inner.lock().ok()?;
        inner.by_id.retain(|_, entry| entry.expires > now);
        while inner.by_id.len() >= CAP {
            // Deterministic eviction so the test can rely on it: the one that would go idle first.
            let soonest = inner
                .by_id
                .iter()
                .min_by_key(|(_, entry)| entry.expires)
                .map(|(id, _)| id.clone());
            match soonest {
                Some(id) => {
                    inner.by_id.remove(&id);
                }
                None => break,
            }
        }
        inner.by_id.insert(
            id.clone(),
            Entry {
                csrf: csrf.clone(),
                idle: now + IDLE,
                expires: now + MAX_AGE,
            },
        );
        Some(Issued {
            id,
            csrf,
            max_age_in: MAX_AGE,
        })
    }

    /// Accept a presented cookie: expired or unknown is `None`, a live one has its idle timer moved
    /// forward, which is what keeps an open page from timing out under itself.
    pub fn resolve(&self, id: &str) -> Option<Resolved> {
        self.resolve_at(id, Instant::now())
    }

    fn resolve_at(&self, id: &str, now: Instant) -> Option<Resolved> {
        let mut inner = self.inner.lock().ok()?;
        let entry = inner.by_id.get_mut(id)?;
        if entry.expires <= now || entry.idle <= now {
            inner.by_id.remove(id);
            return None;
        }
        entry.idle = now + IDLE;
        Some(Resolved {
            csrf: entry.csrf.clone(),
        })
    }

    /// `POST /logout`: forget the session. `false` when it was already gone, which is not an error
    /// worth arguing about with a browser that is closing anyway.
    pub fn revoke(&self, id: &str) -> bool {
        self.inner
            .lock()
            .map(|mut inner| inner.by_id.remove(id).is_some())
            .unwrap_or(false)
    }

    /// Reserve one credential attempt atomically. Successful authentication releases only its own
    /// reservation, never other callers' failures. Sessions remain usable during an attack.
    pub fn attempt(&self, addr: IpAddr) -> Result<Instant, Duration> {
        self.attempt_at(addr, Instant::now())
    }

    fn attempt_at(&self, addr: IpAddr, now: Instant) -> Result<Instant, Duration> {
        let Ok(mut inner) = self.inner.lock() else {
            return Err(WINDOW);
        };
        if !inner.attempts.contains_key(&addr) && inner.attempts.len() >= ATTEMPT_CAP {
            // A distributed attack must not force an O(capacity) sweep for every new address.
            if inner
                .last_attempt_sweep
                .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1))
            {
                inner
                    .attempts
                    .retain(|_, entry| now.saturating_duration_since(entry.window) < WINDOW);
                inner.last_attempt_sweep = Some(now);
            }
            if inner.attempts.len() >= ATTEMPT_CAP {
                return Err(WINDOW);
            }
        }
        let entry = inner.attempts.entry(addr).or_insert(Attempts {
            window: now,
            failures: 0,
        });
        let elapsed = now.saturating_duration_since(entry.window);
        if elapsed >= WINDOW {
            entry.window = now;
            entry.failures = 0;
        } else if entry.failures >= MAX_FAILURES {
            return Err(WINDOW - elapsed);
        }
        entry.failures += 1;
        Ok(entry.window)
    }

    /// Release a successful reservation only if its original window is still active.
    pub fn authenticated(&self, addr: IpAddr, window: Instant) {
        if let Ok(mut inner) = self.inner.lock()
            && let Some(entry) = inner.attempts.get_mut(&addr)
            && entry.window == window
        {
            entry.failures = entry.failures.saturating_sub(1);
            if entry.failures == 0 {
                inner.attempts.remove(&addr);
            }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner
            .lock()
            .map(|inner| inner.by_id.len())
            .unwrap_or(0)
    }
}

/// System randomness, hex-encoded -- two characters per byte, so a session id (32 bytes) is 64
/// characters and a CSRF value (16 bytes) is 32. Either one guessable is a session you can hand to
/// someone else.
fn random_hex(bytes: usize) -> Option<String> {
    let mut buf = vec![0u8; bytes];
    openssl::rand::rand_bytes(&mut buf).ok()?;
    let mut out = String::with_capacity(bytes * 2);
    for byte in buf {
        out.push(char::from_digit((byte >> 4) as u32, 16).expect("nibble"));
        out.push(char::from_digit((byte & 0xf) as u32, 16).expect("nibble"));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(sessions: &Sessions, now: Instant) -> Issued {
        sessions.issue_at(now).expect("randomness")
    }

    #[test]
    fn successful_attempt_only_releases_its_own_reservation() {
        let sessions = Sessions::default();
        let address: IpAddr = "192.0.2.1".parse().unwrap();
        let success = sessions.attempt(address).unwrap();
        for _ in 1..MAX_FAILURES {
            assert!(sessions.attempt(address).is_ok());
        }
        assert!(sessions.attempt(address).is_err());
        sessions.authenticated(address, success);
        assert!(sessions.attempt(address).is_ok());
        assert!(sessions.attempt(address).is_err());
        let other: IpAddr = "192.0.2.2".parse().unwrap();
        assert!(sessions.attempt(other).is_ok());
    }

    #[test]
    fn distributed_sources_cannot_grow_the_attempt_table_without_bound() {
        let sessions = Sessions::default();
        let now = Instant::now();
        for n in 0..ATTEMPT_CAP {
            let addr = IpAddr::V6(std::net::Ipv6Addr::from(n as u128 + 1));
            assert!(sessions.attempt_at(addr, now).is_ok());
        }
        let extra = IpAddr::V6(std::net::Ipv6Addr::from(ATTEMPT_CAP as u128 + 1));
        assert_eq!(sessions.attempt_at(extra, now), Err(WINDOW));
        assert!(sessions.attempt_at(extra, now + WINDOW).is_ok());
    }

    #[test]
    fn a_session_resolves_to_its_csrf_value() {
        let sessions = Sessions::default();
        let issued = issue(&sessions, Instant::now());
        let resolved = sessions.resolve(&issued.id).expect("just issued");
        assert_eq!(resolved.csrf, issued.csrf);
        // The id is what the cookie carries; the CSRF value is a separate secret.
        assert_ne!(resolved.csrf, issued.id);
        assert!(sessions.resolve("not-a-session").is_none());
    }

    #[test]
    fn an_idle_session_is_dropped_and_cannot_be_revived() {
        let now = Instant::now();
        let sessions = Sessions::default();
        let issued = issue(&sessions, now);
        // One request short of the idle window still works...
        assert!(
            sessions
                .resolve_at(&issued.id, now + IDLE - Duration::from_secs(1))
                .is_some()
        );
        // ...and that request bought another full window, so the same id is still alive an hour
        // later than the original deadline would have allowed.
        assert!(
            sessions
                .resolve_at(&issued.id, now + IDLE + Duration::from_secs(1))
                .is_some()
        );
        // A session that is never used dies at its own deadline and does not come back.
        let idle = issue(&sessions, now);
        assert!(
            sessions
                .resolve_at(&idle.id, now + IDLE + Duration::from_secs(1))
                .is_none()
        );
        assert!(sessions.resolve(&idle.id).is_none(), "gone is gone");
    }

    #[test]
    fn use_moves_the_idle_timer_but_not_the_absolute_deadline() {
        let now = Instant::now();
        let sessions = Sessions::default();
        let issued = issue(&sessions, now);
        // Halfway through the idle window: using it pushes idle out another full IDLE...
        assert!(sessions.resolve_at(&issued.id, now + IDLE / 2).is_some());
        assert!(
            sessions
                .resolve_at(&issued.id, now + IDLE + Duration::from_secs(1))
                .is_some(),
            "the request above should have extended the idle timer"
        );
        // ...but `MAX_AGE` from the moment it was issued still kills it.
        assert!(
            sessions
                .resolve_at(&issued.id, now + MAX_AGE + Duration::from_secs(1))
                .is_none()
        );
    }

    #[test]
    fn logout_revokes_once() {
        let sessions = Sessions::default();
        let issued = issue(&sessions, Instant::now());
        assert!(sessions.revoke(&issued.id));
        assert!(!sessions.revoke(&issued.id));
        assert!(sessions.resolve(&issued.id).is_none());
    }

    #[test]
    fn ten_wrong_passwords_in_a_minute_lock_the_address_and_the_window_runs_out() {
        let now = Instant::now();
        let sessions = Sessions::default();
        let addr = "10.0.0.7".parse::<IpAddr>().expect("addr");
        for _ in 0..MAX_FAILURES {
            assert!(sessions.attempt_at(addr, now).is_ok());
        }
        assert_eq!(sessions.attempt_at(addr, now), Err(WINDOW));
        assert!(
            sessions
                .attempt_at("10.0.0.8".parse().expect("addr"), now)
                .is_ok()
        );
        assert!(sessions.attempt_at(addr, now + WINDOW).is_ok());
    }

    #[test]
    fn late_success_does_not_clear_a_new_window() {
        let now = Instant::now();
        let sessions = Sessions::default();
        let addr = "10.0.0.7".parse::<IpAddr>().expect("addr");
        let old = sessions.attempt_at(addr, now).unwrap();
        let next = now + WINDOW;
        for _ in 0..MAX_FAILURES {
            assert!(sessions.attempt_at(addr, next).is_ok());
        }
        sessions.authenticated(addr, old);
        assert_eq!(sessions.attempt_at(addr, next), Err(WINDOW));
    }

    #[test]
    fn the_table_makes_room_instead_of_growing() {
        let now = Instant::now();
        let sessions = Sessions::default();
        let first = issue(&sessions, now);
        for _ in 0..CAP {
            // Every one of these expires after `first`, so `first` is always the one to evict.
            issue(&sessions, now + Duration::from_secs(1));
        }
        assert_eq!(sessions.len(), CAP);
        assert!(
            sessions.resolve(&first.id).is_none(),
            "the oldest went first"
        );
    }

    #[test]
    fn ids_are_long_and_not_repeated() {
        let sessions = Sessions::default();
        let a = issue(&sessions, Instant::now());
        let b = issue(&sessions, Instant::now());
        assert_eq!(a.id.len(), 64);
        assert_eq!(a.csrf.len(), 32);
        assert_ne!(a.id, b.id);
    }
}

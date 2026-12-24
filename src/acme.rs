//! Automatic certificates: ACME (RFC 8555) issuance over HTTP-01, and the renewal that has to
//! follow or every certificate here becomes an outage on a Sunday.
//!
//! The library does the protocol (JWS, nonces, order state machine); everything with a policy
//! choice in it lives here: which names go in one order, where the challenge answer is kept, where
//! the key and chain live on disk, when to renew, and what to do when the CA says no.
//!
//! Two shapes matter:
//!
//! - [`Challenges`] is read on the request path. A validation request has to be answered before
//!   any site's `limits`, `basic_auth`, `access` or `rewrite` can get in its way, so the proxy
//!   consults this map first and it must never block. `ArcSwap<BTreeMap>`: the write happens a
//!   handful of times per order, the read happens on a request the CA is timing out on.
//! - [`Acme`] holds what a renewal needs to survive a restart — the account, the issued
//!   certificates on disk, and the backoff state so a CA that is down is not retried every minute.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, NewAccount,
    NewOrder, OrderStatus, RetryPolicy,
};
use pingora::server::ShutdownWatch;
use pingora::services::background::BackgroundService;

use crate::config::{AutoTlsConfig, Config};
use crate::tls::{CertPair, CertStore};

/// One site's request: the names a single certificate should cover, sorted and deduplicated so two
/// reloads of the same configuration produce the same order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SitePlan {
    pub site: String,
    pub names: Vec<String>,
}

/// The plan the renewal sweep works from, published by the same reload path that swaps the route
/// tables. A process-global like the cache store, because `Applier` builds it from a `Config` it
/// owns and the service outlives every reload.
static PLAN: OnceLock<Arc<ArcSwap<Vec<SitePlan>>>> = OnceLock::new();

/// The handle the service and the Admin API share. Created once, at start-up, when
/// `server.auto_tls` is configured.
pub fn plan() -> Arc<ArcSwap<Vec<SitePlan>>> {
    Arc::clone(PLAN.get_or_init(|| Arc::new(ArcSwap::from_pointee(Vec::new()))))
}

/// Recompute the plan from a configuration. Called at start-up and after every accepted reload, so
/// adding `auto_tls: true` to a site starts issuing without a restart.
pub fn publish_plan(cfg: &Config) {
    if cfg.server.auto_tls.is_none() {
        return;
    }
    let next = build_plan(cfg);
    let previous = plan().load();
    if **previous != next {
        log::info!(
            "auto_tls: {} site(s) requesting certificates ({} before)",
            next.len(),
            previous.len()
        );
    }
    plan().store(Arc::new(next));
}

/// The sites that asked for certificates, with the names they can actually be issued for.
fn build_plan(cfg: &Config) -> Vec<SitePlan> {
    let mut out = Vec::new();
    for site in &cfg.sites {
        if !site.auto_tls {
            continue;
        }
        let mut names: Vec<String> = site
            .server_names
            .iter()
            .map(|n| crate::router::normalize_host(n))
            .filter(|n| !n.starts_with("*.") && !n.starts_with('~'))
            .collect();
        names.sort();
        names.dedup();
        if names.is_empty() {
            // `validate` refuses this configuration outright; it is reachable here only through a
            // reload that was accepted before the rule existed.
            continue;
        }
        out.push(SitePlan {
            site: site.name.clone(),
            names,
        });
    }
    out
}

/// The token/key-authorization pairs a validation is waiting on.
#[derive(Default)]
pub struct Challenges {
    answers: ArcSwap<BTreeMap<String, String>>,
}

impl Challenges {
    /// Make `token` answerable for the rest of this order.
    pub fn publish(&self, token: &str, key_authorization: &str) {
        let mut map = (**self.answers.load()).clone();
        map.insert(token.to_string(), key_authorization.to_string());
        self.answers.store(Arc::new(map));
    }

    pub fn retract(&self, token: &str) {
        let mut map = (**self.answers.load()).clone();
        if map.remove(token).is_some() {
            self.answers.store(Arc::new(map));
        }
    }

    /// What to answer `GET /.well-known/acme-challenge/<token>` with.
    pub fn answer(&self, token: &str) -> Option<String> {
        self.answers.load().get(token).cloned()
    }
}

/// Retract the tokens an order published, however it ends. A leftover answer is not dangerous, but
/// it is a token that keeps answering for a challenge that is over, and after a few hundred failed
/// orders the map is the size of the failures rather than the size of the work in flight.
struct Published<'a> {
    challenges: &'a Challenges,
    tokens: Vec<String>,
}

impl Drop for Published<'_> {
    fn drop(&mut self) {
        for token in &self.tokens {
            self.challenges.retract(token);
        }
    }
}

/// Why the last attempt failed and when the next one may run.
struct Attempt {
    /// Consecutive failures. Three is when the log level changes, so an operator sees a pattern
    /// rather than one line per minute.
    failures: u32,
    last_error: String,
    next: Instant,
    /// The last failure that was logged at error level, so the same problem is not repeated every
    /// hour forever.
    reported: bool,
}

/// Issuance and renewal for every site that asked for it.
pub struct Acme {
    cfg: AutoTlsConfig,
    store: Arc<CertStore>,
    challenges: Arc<Challenges>,
    plan: Arc<ArcSwap<Vec<SitePlan>>>,
    attempts: Mutex<BTreeMap<String, Attempt>>,
    /// How long a certificate may be short of before it is renewed.
    renew_before: Duration,
}

/// The CA endpoint names the configuration may use instead of a URL.
const RETRY_FLOOR: Duration = Duration::from_secs(60);
const RETRY_CEILING: Duration = Duration::from_secs(6 * 3600);

impl Acme {
    /// Prepare the state directory. Called at start-up, so a `dir` that cannot be written fails
    /// then, with the path in the message, rather than at the first renewal two months later.
    pub fn open(
        cfg: AutoTlsConfig,
        store: Arc<CertStore>,
        challenges: Arc<Challenges>,
        plan: Arc<ArcSwap<Vec<SitePlan>>>,
    ) -> Result<Acme, String> {
        let certs = cfg.dir.join("certs");
        for dir in [&cfg.dir, &certs] {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        Ok(Acme {
            renew_before: cfg.renew_before,
            cfg,
            store,
            challenges,
            plan,
            attempts: Mutex::new(BTreeMap::new()),
        })
    }

    fn credentials_path(&self) -> PathBuf {
        self.cfg.dir.join("account.json")
    }

    /// The ACME account: restored from disk when we have one, registered once otherwise.
    ///
    /// The credentials are written before anything else can fail, because an account that exists
    /// on the CA's side but not on ours means a fresh registration on every restart, and Let's
    /// Encrypt counts registrations per IP.
    async fn account(&self) -> Result<Account, String> {
        let url = self.cfg.directory_url()?;
        let path = self.credentials_path();
        let contacts = self.cfg.contacts();
        match fs::read_to_string(&path) {
            Ok(text) => {
                let credentials: AccountCredentials = serde_json::from_str(&text)
                    .map_err(|e| format!("{}: not a stored account ({e})", path.display()))?;
                let builder = self.builder()?;
                builder
                    .from_credentials(credentials)
                    .await
                    .map_err(|e| format!("ACME account: {e}"))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let contact: Vec<&str> = contacts.iter().map(String::as_str).collect();
                let builder = self.builder()?;
                let (account, credentials) = builder
                    .create(
                        &NewAccount {
                            contact: &contact,
                            terms_of_service_agreed: true,
                            only_return_existing: false,
                        },
                        url,
                        None,
                    )
                    .await
                    .map_err(|e| format!("ACME registration: {e}"))?;
                self.write_private(
                    &path,
                    &serde_json::to_string(&credentials).unwrap_or_default(),
                )
                .map_err(|e| format!("{}: {e}", path.display()))?;
                log::info!("ACME account registered, stored in {}", path.display());
                Ok(account)
            }
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// The builder, with pebble's or a private CA's root trusted when `ca_root` names one.
    fn builder(&self) -> Result<instant_acme::AccountBuilder, String> {
        match &self.cfg.ca_root {
            Some(root) => Account::builder_with_root(root).map_err(|e| format!("CA root: {e}")),
            None => Account::builder().map_err(|e| format!("HTTP client: {e}")),
        }
    }

    /// One order, start to finish: authorize every name, finalize, install.
    ///
    /// Sequential by construction — the caller runs one order at a time — because two concurrent
    /// orders for overlapping names would publish challenges for the same host and the CA would
    /// validate whichever answer it liked.
    pub async fn issue(&self, names: &[String]) -> Result<(), String> {
        let account = self.account().await?;
        let identifiers: Vec<Identifier> =
            names.iter().map(|n| Identifier::Dns(n.clone())).collect();
        let mut order = account
            .new_order(&NewOrder::new(&identifiers))
            .await
            .map_err(|e| format!("new order for {}: {e}", names.join(", ")))?;

        let mut published = Published {
            challenges: &self.challenges,
            tokens: Vec::new(),
        };
        {
            let mut authorizations = order.authorizations();
            while let Some(result) = authorizations.next().await {
                let mut authz = result.map_err(|e| format!("authorization: {e}"))?;
                // Kept for the error message below: `challenge` borrows the authorization
                // mutably for the rest of the block.
                let url = authz.url().to_string();
                if !matches!(authz.status, AuthorizationStatus::Pending) {
                    // Already valid: the CA remembers a recent validation for this name and will
                    // reuse it, which is why a renewal is usually faster than the first order.
                    continue;
                }
                let Some(mut challenge) = authz.challenge(ChallengeType::Http01) else {
                    return Err(format!(
                        "the CA offered no HTTP-01 challenge for {} ({} offered)",
                        names.join(", "),
                        url
                    ));
                };
                let key_authorization = challenge.key_authorization();
                // The token is the part the CA asks for in the URL path; the thumbprint after the
                // dot is what the response body must contain.
                let token = key_authorization
                    .as_str()
                    .split_once('.')
                    .map(|(t, _)| t.to_string())
                    .ok_or_else(|| "malformed key authorization from the CA".to_string())?;
                published.tokens.push(token.clone());
                // Published before `set_ready`: the CA starts validating as soon as it is told, and
                // a request that arrives before the answer is in the map is a 404 and a failed
                // order.
                self.challenges.publish(&token, key_authorization.as_str());
                challenge
                    .set_ready()
                    .await
                    .map_err(|e| format!("challenge ready: {e}"))?;
            }
        }

        let retry = RetryPolicy::default().timeout(Duration::from_secs(180));
        match order
            .poll_ready(&retry)
            .await
            .map_err(|e| format!("authorizations: {e}"))?
        {
            OrderStatus::Ready => {}
            other => return Err(format!("order never became ready (status {other:?})")),
        }
        let key_pem = order
            .finalize()
            .await
            .map_err(|e| format!("finalize: {e}"))?;
        let chain_pem = order
            .poll_certificate(&retry)
            .await
            .map_err(|e| format!("certificate: {e}"))?;
        drop(published);
        self.install(names, &chain_pem, &key_pem)
    }

    /// Write the pair under `dir/certs/<primary>/` and put it in the store.
    ///
    /// The files exist so an operator can look at what was issued, copy it, or point something else
    /// at it; the store is what actually serves. Both are written before the store is told, so a
    /// process that dies between the two reloads the same certificate from disk on the way back up.
    fn install(&self, names: &[String], chain_pem: &str, key_pem: &str) -> Result<(), String> {
        let primary = names
            .first()
            .ok_or_else(|| "an order needs at least one name".to_string())?;
        let dir = self.cfg.dir.join("certs").join(primary);
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let chain_path = dir.join("fullchain.pem");
        let key_path = dir.join("privkey.pem");
        self.write_private(&chain_path, chain_pem)?;
        self.write_private(&key_path, key_pem)?;

        let pair = CertPair::from_pem(chain_pem.as_bytes(), key_pem.as_bytes())?;
        let not_after = pair.not_after_unix();
        let pair = Arc::new(pair);
        for name in names {
            self.store.insert(name, Arc::clone(&pair));
        }
        log::info!(
            "issued {} for {} (expires {}), stored in {}",
            primary,
            names.join(", "),
            format_unix(not_after),
            dir.display()
        );
        Ok(())
    }

    /// Write with 0600 through a temporary name, then rename: a reader — this process on reload,
    /// or `certbot`-style tooling — never sees half a private key.
    fn write_private(&self, path: &Path, text: &str) -> Result<(), String> {
        let tmp = path.with_extension("pem.tmp");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("{}: {e}", tmp.display()))?;
        }
        file.write_all(text.as_bytes())
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        file.sync_all()
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        drop(file);
        fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Whether this name is allowed to try again yet.
    fn ready(&self, primary: &str) -> bool {
        self.attempts
            .lock()
            .map(|state| match state.get(primary) {
                None => true,
                Some(attempt) => attempt.next <= Instant::now(),
            })
            .unwrap_or(true)
    }

    /// Record a failure; returns the consecutive count and whether this one should be logged at
    /// error level.
    fn failed(&self, primary: &str, error: &str) -> (u32, bool) {
        let Ok(mut state) = self.attempts.lock() else {
            return (1, true);
        };
        let attempt = state.entry(primary.to_string()).or_insert(Attempt {
            failures: 0,
            last_error: String::new(),
            next: Instant::now(),
            reported: false,
        });
        attempt.failures += 1;
        attempt.last_error = error.to_string();
        // 60s, 2m, 4m … capped at 6h: enough to recover from a CA hiccup in minutes, slow enough
        // that a domain pointing at the wrong IP for a week does not become a log flood.
        let shift = (attempt.failures - 1).min(12);
        attempt.next = Instant::now() + (RETRY_FLOOR * (1u32 << shift)).min(RETRY_CEILING);
        let report = attempt.failures >= 3 && !attempt.reported;
        if report {
            attempt.reported = true;
        }
        (attempt.failures, report)
    }

    fn succeeded(&self, primary: &str) {
        if let Ok(mut state) = self.attempts.lock() {
            state.remove(primary);
        }
    }

    /// Per-name issuance state for `GET /certs`: what failed, and when the next attempt runs.
    pub fn status(&self) -> serde_json::Value {
        let Ok(state) = self.attempts.lock() else {
            return serde_json::json!({});
        };
        let now = Instant::now();
        serde_json::Value::Object(
            state
                .iter()
                .map(|(name, attempt)| {
                    let left = attempt.next.saturating_duration_since(now).as_secs();
                    (
                        name.clone(),
                        serde_json::json!({
                            "failures": attempt.failures,
                            "error": attempt.last_error,
                            "retry_in_secs": left,
                        }),
                    )
                })
                .collect(),
        )
    }

    /// Names this process has been asked to keep certificates for, for `/certs` to show what is
    /// missing rather than only what is present.
    pub fn planned(&self) -> Vec<SitePlan> {
        (*self.plan.load_full()).clone()
    }

    pub fn renew_before_secs(&self) -> u64 {
        self.renew_before.as_secs()
    }

    /// Load every certificate already on disk, so a restart does not wait for the first sweep and
    /// a CA that is unreachable still serves the certificate it issued last month.
    pub fn restore(&self) {
        let Ok(entries) = fs::read_dir(self.cfg.dir.join("certs")) else {
            return;
        };
        let mut loaded = 0;
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let chain = dir.join("fullchain.pem");
            let key = dir.join("privkey.pem");
            match CertPair::from_files(&chain, &key) {
                Ok(pair) => {
                    // The directory is named after one of the names on the certificate; the SAN
                    // list is authoritative for everything else it covers.
                    let mut names: Vec<String> = pair.names.clone();
                    if !names.iter().any(|n| n == &name) {
                        names.push(name.clone());
                    }
                    let pair = Arc::new(pair);
                    for n in names {
                        self.store.insert(&n, Arc::clone(&pair));
                    }
                    loaded += 1;
                }
                Err(e) => log::warn!("{}: not loaded: {e}", dir.display()),
            }
        }
        if loaded > 0 {
            log::info!(
                "auto_tls: {loaded} issued certificate(s) restored from {}",
                self.cfg.dir.display()
            );
        }
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ`, from a Unix second count. Only used for log lines and `/certs`, so the
/// arithmetic is the cheap kind: no leap-second table, no locale.
pub fn format_unix(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// A duration the way an operator wrote it, for log lines: `30d`, `36h`, `110s`. Only ever used
/// for `renew_before`, so the rounding is the coarse kind.
fn human_duration(d: Duration) -> String {
    let secs = d.as_secs();
    for (unit, size) in [("d", 86_400), ("h", 3600), ("m", 60)] {
        if secs >= size && secs % size == 0 {
            return format!("{}{}", secs / size, unit);
        }
    }
    format!("{secs}s")
}

/// Days since the Unix epoch to a proleptic Gregorian date (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The renewal loop.
pub struct AcmeService {
    acme: Arc<Acme>,
    /// How often to look. Renewal is decided in days, so this is really the latency of noticing a
    /// new site and the granularity of the backoff clock.
    interval: Duration,
}

impl AcmeService {
    pub fn new(acme: Arc<Acme>) -> AcmeService {
        AcmeService {
            acme,
            interval: Duration::from_secs(60),
        }
    }

    async fn sweep(&self) {
        let plan = self.acme.plan.load_full();
        let renew_before = self.acme.renew_before_secs() as i64;
        for site in plan.iter() {
            let Some(primary) = site.names.first() else {
                continue;
            };
            let reason = match self.acme.store.lookup(primary) {
                None => "no certificate yet",
                Some(pair) if pair.seconds_left() < renew_before => "inside the renewal window",
                // Healthy. The next sweep looks again in a minute; the arithmetic is cheap and the
                // alternative is a timer per site.
                Some(_) => continue,
            };
            if !self.acme.ready(primary) {
                continue;
            }
            log::info!(
                "auto_tls: ordering {} for site `{}` ({reason})",
                site.names.join(", "),
                site.site
            );
            match self.acme.issue(&site.names).await {
                Ok(()) => self.acme.succeeded(primary),
                Err(e) => {
                    let (failures, report) = self.acme.failed(primary, &e);
                    if report {
                        log::error!(
                            "auto_tls: {} consecutive failures for {primary}: {e}; retrying less \
                             often, the certificate in service is unchanged",
                            failures
                        );
                    } else {
                        log::warn!("auto_tls: order for {primary} failed ({failures}): {e}");
                    }
                }
            }
        }
    }
}

#[async_trait]
impl BackgroundService for AcmeService {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        self.acme.restore();
        log::info!(
            "auto_tls: CA {}, renewing {} before expiry, state in {}",
            self.acme.cfg.ca,
            human_duration(self.acme.renew_before),
            self.acme.cfg.dir.display()
        );
        let mut tick = tokio::time::interval(self.interval);
        // The first tick fires immediately: a site added before the process was restarted should
        // not wait a minute for its first order.
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tick.tick() => self.sweep().await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_calendar_matches_the_dates_the_ca_prints() {
        // 2024-01-01T00:00:00Z, and the leap day that follows it.
        assert_eq!(format_unix(1_704_067_200), "2024-01-01T00:00:00Z");
        assert_eq!(
            format_unix(1_704_067_200 + 31 * 86_400),
            "2024-02-01T00:00:00Z"
        );
        assert_eq!(
            format_unix(1_704_067_200 + 59 * 86_400),
            "2024-02-29T00:00:00Z",
            "2024 is a leap year"
        );
        assert_eq!(format_unix(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_unix(-1),
            "1969-12-31T23:59:59Z",
            "before the epoch too"
        );
    }

    #[test]
    fn a_challenge_answer_is_visible_immediately_and_gone_after_retract() {
        let challenges = Challenges::default();
        assert!(challenges.answer("t1").is_none());
        challenges.publish("t1", "t1.thumbprint");
        assert_eq!(challenges.answer("t1").as_deref(), Some("t1.thumbprint"));
        assert_eq!(challenges.answers.load().len(), 1);
        challenges.retract("t1");
        assert!(challenges.answer("t1").is_none());
        assert!(challenges.answers.load().is_empty());
    }

    /// Dropping the guard is what retracts the tokens when an order fails halfway, which is the
    /// only reason a failed order does not leave answers behind.
    #[test]
    fn a_failed_order_retracts_what_it_published() {
        let challenges = Arc::new(Challenges::default());
        {
            let mut guard = Published {
                challenges: &challenges,
                tokens: Vec::new(),
            };
            guard.tokens.push("t1".to_string());
            guard.tokens.push("t2".to_string());
            challenges.publish("t1", "a");
            challenges.publish("t2", "b");
            assert_eq!(challenges.answers.load().len(), 2);
        }
        assert!(
            challenges.answers.load().is_empty(),
            "the guard's Drop cleaned up"
        );
    }

    /// Backoff has to grow, cap, and stop repeating the same error line forever.
    #[test]
    fn failures_back_off_and_report_once() {
        let acme = test_acme();
        let primary = "one.test";
        assert!(acme.ready(primary), "a name nobody has tried is due");
        let (n, report) = acme.failed(primary, "connection refused");
        assert_eq!((n, report), (1, false), "the first failure is a warning");
        assert!(
            !acme.ready(primary),
            "and it puts the next attempt in the future"
        );
        let (n, _) = acme.failed(primary, "connection refused");
        assert_eq!(n, 2);
        let (n, report) = acme.failed(primary, "connection refused");
        assert_eq!((n, report), (3, true), "three in a row is worth an error");
        let (n, report) = acme.failed(primary, "connection refused");
        assert_eq!(
            (n, report),
            (4, false),
            "and the same problem is not repeated every hour"
        );
        acme.succeeded(primary);
        assert!(acme.ready(primary), "a success clears the streak");
    }

    /// The cap is what keeps a week-long DNS problem from becoming 10 000 log lines.
    #[test]
    fn the_backoff_never_exceeds_six_hours() {
        let acme = test_acme();
        for _ in 0..20 {
            acme.failed("far.test", "still down");
        }
        let wait = acme
            .attempts
            .lock()
            .unwrap()
            .get("far.test")
            .map(|a| a.next.saturating_duration_since(Instant::now()))
            .expect("tracked");
        assert!(
            wait <= RETRY_CEILING + Duration::from_secs(1),
            "capped at 6h, got {wait:?}"
        );
    }

    #[test]
    fn status_reports_what_failed_and_when_it_retries() {
        let acme = test_acme();
        acme.failed("bad.test", "dns problem");
        let value = acme.status();
        assert_eq!(value["bad.test"]["failures"], 1);
        assert_eq!(value["bad.test"]["error"], "dns problem");
        assert!(value["bad.test"]["retry_in_secs"].as_u64().unwrap() >= 1);
    }

    /// A private key must not be world-readable, and the file must never be seen half-written.
    #[test]
    #[cfg(unix)]
    fn written_material_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let acme = test_acme();
        let dir = std::env::temp_dir().join(format!("orbweb-acme-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("privkey.pem");
        acme.write_private(&path, "secret").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the key is readable only by the owner");
        assert_eq!(fs::read_to_string(&path).unwrap(), "secret");
        assert!(
            !path.with_extension("pem.tmp").exists(),
            "the temp file is renamed"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    fn test_acme() -> Arc<Acme> {
        Arc::new(Acme {
            cfg: AutoTlsConfig::default(),
            store: Arc::new(CertStore::empty()),
            challenges: Arc::new(Challenges::default()),
            plan: Arc::new(ArcSwap::from_pointee(Vec::new())),
            attempts: Mutex::new(BTreeMap::new()),
            renew_before: Duration::from_secs(30 * 86_400),
        })
    }
}

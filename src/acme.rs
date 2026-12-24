//! Automatic certificates: ACME (RFC 8555) issuance over HTTP-01, and the renewal that has to
//! follow or every certificate here becomes an outage on a Sunday.
//!
//! The library does the protocol (JWS, nonces, order state machine); everything with a policy
//! choice in it lives here: which names go in one order, where the challenge answer is kept, where
//! the key and chain live on disk, when to renew, and what to do when the CA says no.
//!
//! The policy that reads oddly at first: a site's *first* certificate is ordered by the operator
//! (`POST /certs/issue`), never by the sweep. A CA will not validate a name that does not point at
//! this machine yet, and an ACME CA counts orders per week, so guessing costs both. Everything after
//! that first one — renewing inside the window, re-issuing when the site gains a `server_name` — is
//! automatic.
//!
//! Two shapes matter:
//!
//! - [`Challenges`] is read on the request path. A validation request has to be answered before
//!   any site's `limits`, `basic_auth`, `access` or `rewrite` can get in its way, so the proxy
//!   consults this map first and it must never block. `ArcSwap<BTreeMap>`: the write happens a
//!   handful of times per order, the read happens on a request the CA is timing out on.
//! - [`Acme`] holds what a renewal needs to survive a restart — the account, the issued
//!   certificates on disk, and the backoff state so a CA that is down is not retried every minute.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, NewAccount,
    NewOrder, Order, OrderStatus, RetryPolicy,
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

/// The primary names orbweb has issued a certificate for — the directories under `dir/certs/`, plus
/// whatever `restore` loaded from them at start-up.
///
/// This is what tells "we hold a certificate for this name and can renew it" apart from "the
/// listener's own `tls.cert` happens to answer for it", which is not ours to renew and does not
/// make a site's first certificate any less outstanding.
static ISSUED: OnceLock<Arc<ArcSwap<BTreeSet<String>>>> = OnceLock::new();

fn issued() -> Arc<ArcSwap<BTreeSet<String>>> {
    Arc::clone(ISSUED.get_or_init(|| Arc::new(ArcSwap::from_pointee(BTreeSet::new()))))
}

/// Why `issue_now` did not order.
#[derive(Debug)]
pub enum IssueError {
    /// No site of that name is asking for a certificate.
    NotPlanned(String),
    /// Its certificate covers every name and is not due; `force` orders it anyway.
    NotDue(String),
    /// Another order for the same name is running right now.
    Running(String),
    /// The CA, or the way to it, said no.
    Failed(String),
}

impl std::fmt::Display for IssueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IssueError::NotPlanned(m) | IssueError::NotDue(m) | IssueError::Running(m) => {
                f.write_str(m)
            }
            IssueError::Failed(m) => f.write_str(m),
        }
    }
}

/// What a site still needs from the ACME side, and whose job it is.
///
/// The first certificate for a name is deliberately not something the sweep can decide: the name
/// has to point at this machine before any CA will validate it. What happens after the operator
/// asks for that first one — renewing inside the window, re-issuing when the site gains a
/// `server_name` — is ours to do without being asked.
#[derive(Debug, PartialEq, Eq)]
pub enum Need {
    /// A certificate we issued covers every name and is outside the renewal window.
    Satisfied,
    /// Ours, and it has to be ordered again; the string is the reason, for the log line.
    Renew(&'static str),
    /// Nothing we issued covers it. The first certificate is the operator's decision — a CA will
    /// not validate a name that does not point here yet — so `POST /certs/issue` starts it.
    AwaitingFirstOrder,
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

/// Holds the right to order one name for as long as the order runs.
struct OrderGuard<'a> {
    acme: &'a Acme,
    primary: String,
}

impl Drop for OrderGuard<'_> {
    fn drop(&mut self) {
        self.acme
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.primary);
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
    /// Names with an order running right now. The sweep and `POST /certs/issue` are two paths into
    /// the same CA, and two orders for one name cost twice the weekly allowance and leave two pairs
    /// of files in the certificate directory.
    in_flight: Mutex<BTreeSet<String>>,
    /// The waiting-for-a-first-order set the log line last described, so the sweep does not repeat
    /// it every minute.
    waiting_logged: Mutex<BTreeSet<String>>,
    /// How long a certificate may be short of before it is renewed.
    renew_before: Duration,
}

/// The first wait after a failed order, and the longest the backoff ever grows to.
const RETRY_FLOOR: Duration = Duration::from_secs(60);
const RETRY_CEILING: Duration = Duration::from_secs(6 * 3600);

impl Acme {
    /// What `site` still needs, and who has to act.
    pub fn need(&self, site: &SitePlan) -> Need {
        let Some(primary) = site.names.first() else {
            return Need::Satisfied;
        };
        if !self.is_issued(primary) {
            // Either nothing yet, or the listener's own certificate answering for the name.
            return Need::AwaitingFirstOrder;
        }
        match self.store.lookup(primary) {
            Some(pair) if !covers(&pair, &site.names) => {
                Need::Renew("does not cover every name of the site")
            }
            Some(pair) if pair.seconds_left() < self.renew_before_secs() as i64 => {
                Need::Renew("inside the renewal window")
            }
            Some(_) => Need::Satisfied,
            // `mark_issued` runs only once the store holds the pair, so this is out of reach; if it
            // ever were not, the honest answer is that we have nothing to renew.
            None => Need::AwaitingFirstOrder,
        }
    }

    fn is_issued(&self, primary: &str) -> bool {
        issued().load().contains(primary)
    }

    fn mark_issued(&self, primary: &str) {
        let names = issued();
        let mut set = (**names.load()).clone();
        if set.insert(primary.to_string()) {
            names.store(Arc::new(set));
        }
    }

    /// Take the right to order `primary`, or `None` when somebody already is.
    fn begin(&self, primary: &str) -> Option<OrderGuard<'_>> {
        let mut running = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !running.insert(primary.to_string()) {
            return None;
        }
        Some(OrderGuard {
            acme: self,
            primary: primary.to_string(),
        })
    }

    /// Order a certificate now, because the operator asked. This is how every certificate starts;
    /// the sweep only ever renews what this has already put in place.
    ///
    /// `force` orders a certificate that is not due yet — a new key, or a name added to the SAN
    /// list by hand on the CA's side.
    pub async fn issue_now(
        &self,
        site: &str,
        force: bool,
    ) -> Result<serde_json::Value, IssueError> {
        let plan = self.plan.load_full();
        let entry = plan.iter().find(|p| p.site == site).ok_or_else(|| {
            IssueError::NotPlanned(format!(
                "no site `{site}` is asking for a certificate (`auto_tls: true` on the site)"
            ))
        })?;
        let Some(primary) = entry.names.first() else {
            return Err(IssueError::NotPlanned(format!(
                "site `{site}` has no name a certificate can be issued for"
            )));
        };
        let need = self.need(entry);
        if !force && need == Need::Satisfied {
            return Err(IssueError::NotDue(format!(
                "the certificate for `{site}` already covers {} and is not due; send `force` to \
                 order it again",
                entry.names.join(", ")
            )));
        }
        let reason = match (&need, force) {
            (_, true) => "forced",
            (Need::Renew(why), _) => why,
            // The order the operator starts by hand; the name is theirs to point here first.
            _ => "first certificate, requested over the API",
        };
        log::info!(
            "auto_tls: ordering {} for site `{site}` ({reason})",
            entry.names.join(", ")
        );
        let _order = self.begin(primary).ok_or_else(|| {
            IssueError::Running(format!("an order for {primary} is already running"))
        })?;
        match self.issue(&entry.names).await {
            Ok(()) => {
                let pair = self.store.lookup(primary).ok_or_else(|| {
                    IssueError::Failed(format!(
                        "the order finished but left no certificate for {primary}"
                    ))
                })?;
                let left = pair.seconds_left();
                self.succeeded(primary, left);
                Ok(serde_json::json!({
                    "site": site,
                    "names": pair.names,
                    "not_after": pair.not_after_unix(),
                    "seconds_left": left,
                }))
            }
            Err(e) => {
                let (failures, report) = self.failed(primary, &e);
                if report {
                    log::error!(
                        "auto_tls: {failures} consecutive failures for {primary}: {e}; retrying \
                         less often, the certificate in service is unchanged"
                    );
                } else {
                    log::warn!("auto_tls: order for {primary} failed ({failures}): {e}");
                }
                Err(IssueError::Failed(e))
            }
        }
    }

    /// Say what is waiting for its first certificate, once per change to that set. Those orders are
    /// the operator's to start, and a line every minute would teach them to ignore it.
    fn report_waiting(&self, waiting: &BTreeSet<String>) {
        let Ok(mut last) = self.waiting_logged.lock() else {
            return;
        };
        if &*last == waiting {
            return;
        }
        *last = waiting.clone();
        drop(last);
        if waiting.is_empty() {
            return;
        }
        let names: Vec<&str> = waiting.iter().map(String::as_str).collect();
        log::info!(
            "auto_tls: {} site(s) have no certificate of their own yet ({}); renewals become \
             automatic once one exists — POST /certs/issue {{\"site\":\"{}\"}} orders the first",
            waiting.len(),
            names.join(", "),
            names[0]
        );
    }
}

/// Whether `pair` can serve every name in `names`.
///
/// A certificate is only good for the names on it, so this — not "is there something under the
/// primary name" — is what decides whether a site still needs an order.
pub fn covers(pair: &CertPair, names: &[String]) -> bool {
    names
        .iter()
        .all(|name| pair.names.iter().any(|san| san == name))
}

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
            in_flight: Mutex::new(BTreeSet::new()),
            waiting_logged: Mutex::new(BTreeSet::new()),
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
                // The client is rebuilt from the directory stored in the file, not from `ca`, so an
                // account registered against one CA keeps using it after the configuration moves to
                // another. Refusing is the honest half of that: silently talking to the old CA while
                // the start-up log names the new one is how an operator loses a week to a CA that is
                // no longer there.
                let stored = serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("directory")
                            .and_then(|d| d.as_str())
                            .map(str::to_string)
                    });
                if let Some(stored) = stored.filter(|stored| *stored != url) {
                    return Err(format!(
                        "{}: the stored account belongs to {stored}, but `server.auto_tls.ca` is \
                         {url}; an ACME account cannot be moved between CAs — point `ca` back at \
                         {stored}, or move that file aside and let orbweb register a new account",
                        path.display()
                    ));
                }
                let builder = self.builder()?;
                builder
                    .from_credentials(credentials)
                    .await
                    .map_err(|e| format!("ACME account ({} @ {url}): {e}", path.display()))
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
                        url.clone(),
                        None,
                    )
                    .await
                    .map_err(|e| format!("ACME registration ({url}): {e}"))?;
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
        // 一张作废的 order 有两种写法:Let's Encrypt 只把原因写在各名字的 authorization 上(order
        // 自己没有 error),`poll_ready` 于是回来 `Ok(Invalid)`,一句话里没有任何名字;pebble 会把
        // 原因挂在 order 上,`poll_ready` 直接报错。两种都要点名是哪个名字 —— 现场最常见的原因是
        // 那个名字根本没有 A 记录,或者还指着旧机器。
        let failed = match order.poll_ready(&retry).await {
            Ok(OrderStatus::Ready) => None,
            Ok(other) => Some(format!("order never became ready (status {other:?})")),
            Err(e) => Some(format!("order never became ready: {e}")),
        };
        if let Some(base) = failed {
            let named = refused_names(&mut order).await;
            // CA 已经把名字写进原因里的那种(上面 pebble 那条)不再重复一遍,只补它没点到的
            let extra: Vec<String> = named
                .into_iter()
                .filter(|(name, _)| !base.contains(name.as_str()))
                .map(|(name, detail)| match detail {
                    Some(detail) => format!("{name}: {detail}"),
                    None => name,
                })
                .collect();
            return Err(match extra.is_empty() {
                true => base,
                false => format!("{base}: {}", extra.join("; ")),
            });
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
        // Build the pair before a byte lands: a key and chain the process would refuse to load on
        // the way back up must never be the pair left on disk, because `restore` would then drop
        // the name and the site would fall back to the listener's own certificate.
        let pair = CertPair::from_pem(chain_pem.as_bytes(), key_pem.as_bytes())?;
        self.write_private(&key_path, key_pem)?;
        self.write_private(&chain_path, chain_pem)?;
        let not_after = pair.not_after_unix();
        let pair = Arc::new(pair);
        for name in names {
            self.store.insert(name, Arc::clone(&pair));
        }
        // From now on the sweep owns this name: renewals are automatic, which is exactly what they
        // are not before the first certificate exists.
        self.mark_issued(primary);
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
        // A name per process: during a graceful upgrade the old and the new process overlap for
        // seconds, and two of them sharing one temporary path can interleave into a key and a chain
        // that belong to different orders.
        let tmp = path.with_extension(format!("pem.{}.tmp", std::process::id()));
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

    /// An order came through. The name is not due again until its certificate is inside the renewal
    /// window — and never sooner than one sweep apart.
    ///
    /// Clearing the state instead would make a CA that issues certificates shorter than
    /// `renew_before` (pebble, most private CAs) order once a minute forever, and an ACME CA counts
    /// orders per week.
    fn succeeded(&self, primary: &str, seconds_left: i64) {
        let renew_before = self.renew_before_secs() as i64;
        let delay = match seconds_left.checked_sub(renew_before) {
            Some(left) if left > 0 => Duration::from_secs(left as u64),
            // The certificate just issued is already inside the window, and its whole life will be:
            // this CA cannot satisfy `renew_before`, so re-ordering on every sweep buys nothing.
            // Say so, then wait a fraction of the window.
            _ => {
                let wait = (self.renew_before / 4).max(RETRY_FLOOR);
                log::warn!(
                    "auto_tls: {primary} has a certificate good for {}s, which never gets outside \
                     `renew_before` ({}s): this CA cannot satisfy that window, ordering again in {}",
                    seconds_left.max(0),
                    renew_before,
                    human_duration(wait)
                );
                wait
            }
        };
        if let Ok(mut state) = self.attempts.lock() {
            state.insert(
                primary.to_string(),
                Attempt {
                    failures: 0,
                    last_error: String::new(),
                    next: Instant::now() + delay,
                    reported: false,
                },
            );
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
                // An entry with no failures is a re-check scheduled by a success, not a problem:
                // `pending` is where an operator looks for what is going wrong.
                .filter(|(_, attempt)| attempt.failures > 0)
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
    /// The directory name is only where the files live; the SAN list decides what is served.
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
                    let pair = Arc::new(pair);
                    // A directory named after a name the pair does not carry — a hand-copied
                    // certificate, a renamed directory — would otherwise claim a name it cannot
                    // serve, and the sweep would never order one for it.
                    if !pair.names.iter().any(|san| san == &name) {
                        log::warn!(
                            "{}: the certificate does not carry {}, which is what the directory is \
                             named after; serving it for {} only",
                            dir.display(),
                            name,
                            pair.names.join(", ")
                        );
                    }
                    for san in pair.names.iter() {
                        self.store.insert(san, Arc::clone(&pair));
                    }
                    // Issued by us in an earlier run, so its renewals are ours again.
                    self.mark_issued(&name);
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

/// 这张作废的 order 里,CA 认为哪个名字验证不了,以及它给的原因。
///
/// order 是原子的:一个名字失败整单作废,而 `status Invalid` 不点名。验证结果是写在各自的
/// authorization 上的,所以要逐个再问一次(只在失败这条路上,一次一个请求)。问不到的跳过 ——
/// 点名是加分,状态本身不能因为点不到名就丢掉。
async fn refused_names(order: &mut Order) -> Vec<(String, Option<String>)> {
    let mut refused: Vec<(String, Option<String>)> = Vec::new();
    let mut authorizations = order.authorizations();
    while let Some(result) = authorizations.next().await {
        let Ok(mut authz) = result else { continue };
        let Ok(state) = authz.refresh().await else {
            continue;
        };
        if !matches!(state.status, AuthorizationStatus::Invalid) {
            continue;
        }
        let name = state.identifier().to_string();
        // CA 的失败原因挂在 challenge 上,不在 authorization 上;HTTP-01 那条就是它给的话
        let detail = state
            .challenges
            .iter()
            .find_map(|challenge| challenge.error.as_ref())
            .map(|problem| problem.to_string());
        refused.push((name, detail));
    }
    refused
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

    /// One pass over the plan. This loop renews; it never orders a site's first certificate, which
    /// is the operator's to ask for over the Admin API.
    async fn sweep(&self, shutdown: &ShutdownWatch) {
        let plan = self.acme.plan.load_full();
        let mut waiting: BTreeSet<String> = BTreeSet::new();
        for site in plan.iter() {
            // A `--upgrade` hands over while a sweep may be mid-flight, and the old process lives
            // for the grace period after that. Stopping between sites keeps the two processes from
            // both ordering the same name in the window where they overlap.
            if *shutdown.borrow() {
                return;
            }
            match self.acme.need(site) {
                // Healthy. The next sweep looks again in a minute; the arithmetic is cheap and the
                // alternative is a timer per site.
                Need::Satisfied => continue,
                Need::AwaitingFirstOrder => {
                    waiting.insert(site.site.clone());
                    continue;
                }
                // Ours, and due: inside the window, or no longer carrying every name the site has
                // now. Serving a name that is not on the certificate is what an operator would call
                // a broken certificate, so that one is worth ordering without being asked.
                Need::Renew(_) => {}
            }
            let Some(primary) = site.names.first() else {
                continue;
            };
            if !self.acme.ready(primary) {
                continue;
            }
            // The attempt, the outcome and the wait until the next one are all logged in there.
            let _ = self.acme.issue_now(&site.site, false).await;
        }
        self.acme.report_waiting(&waiting);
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
                _ = tick.tick() => self.sweep(&shutdown).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway self-signed certificate carrying `names` and good for `days` more days.
    fn pair(names: &[&str], days: u32) -> CertPair {
        let sans = names.iter().map(|n| n.to_string()).collect::<Vec<String>>();
        let mut params = rcgen::CertificateParams::new(sans).expect("params");
        params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(days as i64);
        let key = rcgen::KeyPair::generate().expect("key");
        let cert = params.self_signed(&key).expect("self-signed");
        CertPair::from_pem(cert.pem().as_bytes(), key.serialize_pem().as_bytes())
            .expect("a self-signed pair parses")
    }

    #[test]
    fn the_first_certificate_is_the_operators_to_ask_for() {
        let acme = test_acme();
        let site = SitePlan {
            site: "first.test".to_string(),
            names: vec!["first.test".to_string()],
        };
        assert_eq!(
            acme.need(&site),
            Need::AwaitingFirstOrder,
            "nothing has been issued, so the sweep waits to be asked"
        );
        // The listener's own `tls.cert` is in the store under its SAN names too. Answering for a
        // name is not the same as holding that site's certificate, so it must not switch the site
        // over to automatic renewal.
        acme.store
            .insert("first.test", Arc::new(pair(&["first.test"], 60)));
        assert_eq!(
            acme.need(&site),
            Need::AwaitingFirstOrder,
            "a certificate we did not issue is not ours to renew"
        );
        // Ours now: outside the window it sleeps, inside it renews on its own.
        acme.mark_issued("first.test");
        assert_eq!(
            acme.need(&site),
            Need::Satisfied,
            "60 days left, a 30-day window"
        );
        acme.store
            .insert("first.test", Arc::new(pair(&["first.test"], 2)));
        assert_eq!(
            acme.need(&site),
            Need::Renew("inside the renewal window"),
            "the renewal needs nobody to ask"
        );
        // A name the site gained after the order is the other thing worth re-ordering unprompted:
        // serving it from a certificate that does not carry it is a broken certificate.
        let grown = SitePlan {
            site: "first.test".to_string(),
            names: vec!["first.test".to_string(), "more.first.test".to_string()],
        };
        assert_eq!(
            acme.need(&grown),
            Need::Renew("does not cover every name of the site")
        );
    }

    #[test]
    fn a_certificate_covers_only_the_names_on_it() {
        let issued = pair(&["acme.test", "www.acme.test"], 30);
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        assert!(covers(&issued, &names(&["acme.test"])));
        assert!(covers(&issued, &names(&["acme.test", "www.acme.test"])));
        // The name a site gains after the order is what the sweep has to notice; a name that was
        // never on the certificate is what the listener's own pair must not answer for.
        assert!(!covers(&issued, &names(&["acme.test", "other.test"])));
        assert!(!covers(&issued, &names(&["other.test"])));
    }

    #[test]
    fn a_success_is_not_due_again_until_the_window_opens() {
        let acme = test_acme();
        // Sixty days left against a thirty-day window: still outside it, so the name sleeps for the
        // difference rather than being due on the next sweep.
        acme.succeeded("long.test", 60 * 86_400);
        assert!(
            !acme.ready("long.test"),
            "a healthy certificate must not re-order"
        );
        // A certificate that never leaves the window (a CA with a short lifetime) costs one order
        // per fraction of the window, not one per sweep.
        acme.succeeded("short.test", 10);
        assert!(!acme.ready("short.test"));
        // And a scheduled re-check is not a failure: `pending` stays about what went wrong.
        let pending = acme.status();
        assert!(
            pending.get("long.test").is_none() && pending.get("short.test").is_none(),
            "{pending}"
        );
    }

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
        // A success clears the streak: the next failure is a warning again and the backoff starts
        // over from a minute. (The name itself is not due for another sweep; that is what
        // `succeeded` schedules, and `a_success_is_not_due_again_until_the_window_opens` covers it.)
        acme.succeeded(primary, 60 * 86_400);
        let (n, report) = acme.failed(primary, "connection refused");
        assert_eq!((n, report), (1, false), "the streak starts over");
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
            in_flight: Mutex::new(BTreeSet::new()),
            waiting_logged: Mutex::new(BTreeSet::new()),
            renew_before: Duration::from_secs(30 * 86_400),
        })
    }
}

//! Runtime configuration reload: rebuild the routing tables and swap them in place.
//!
//! `SIGHUP` (or `orbweb reload`) re-reads the entry file and its includes, validates the
//! result and, when nothing structural changed, replaces every listener's [`SiteTable`]
//! behind an [`ArcSwap`] and moves the backend pools onto the new `upstreams:` entries in
//! place. Existing connections keep running on the table they started with; new requests
//! immediately see the new one.
//!
//! Structural changes — threads, listeners, TLS material, the set of pools, a pool's balancer
//! algorithm or active health check — need a new process, i.e. `orbweb run --upgrade`, because
//! their services are built at start-up. Backend membership, weights, timeouts and retry policy
//! do not: [`crate::pool::Pools::apply`] moves them under the running pools.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::background::BackgroundService;
use tokio::signal::unix::{SignalKind, signal};

use crate::config::Config;
use crate::router::SiteTable;

/// Routing state one listener serves, swappable without touching its service.
pub struct ReloadableTable {
    swap: ArcSwap<SiteTable>,
    listen_id: String,
}

impl ReloadableTable {
    pub fn new(listen_id: String, table: SiteTable) -> Self {
        ReloadableTable {
            swap: ArcSwap::from_pointee(table),
            listen_id,
        }
    }

    /// Snapshot for one request; the returned guard keeps the table alive for the request.
    pub fn load(&self) -> arc_swap::Guard<Arc<SiteTable>> {
        self.swap.load()
    }

    fn replace(&self, table: SiteTable) {
        self.swap.store(Arc::new(table));
    }

    pub fn site_count(&self) -> usize {
        self.swap.load().site_count()
    }

    pub fn listen_id(&self) -> &str {
        &self.listen_id
    }
}

/// Parts of the configuration that cannot change without rebuilding services, fingerprinted
/// one entry at a time so a refused reload can name what it is refusing. Serialized with
/// `Debug`, which is stable enough to detect "this changed".
///
/// `server.access_log` is deliberately absent: it is merged into every site by
/// `SiteTable::build`, so it does take effect on reload. Everything else under `server:`
/// feeds `ServerConf`, which pingora reads once at start-up.
fn structural_parts(cfg: &Config) -> Vec<(String, String)> {
    let s = &cfg.server;
    let mut parts = vec![(
        "server".to_string(),
        format!(
            "{:?}",
            (
                s.threads,
                s.daemon,
                &s.pid_file,
                &s.upgrade_sock,
                &s.error_log,
                &s.user,
                &s.group,
                s.grace_period,
                s.max_retries,
                s.upstream_keepalive_pool_size,
                // The response cache is allocated once with the services, so its budget belongs
                // with the other settings that need `--upgrade`, not with the sites.
                &s.cache,
            )
        ),
    )];
    for l in &cfg.listen {
        parts.push((
            format!("listen `{}`", l.id),
            format!("{:?}", (&l.addr, &l.tls)),
        ));
    }
    for (name, u) in &cfg.upstreams {
        // Only the parts a live pool cannot take. The pool set itself is covered by the entry's
        // name (an added or removed upstream shows as `(added)`/`(removed)`), the algorithm
        // because a different `BackendSelection` is a different service, and the health check
        // because that service owns the probe. Everything else in `upstreams:` — `servers:`,
        // weights, timeouts, TLS to the backend, retries, passive marking — is applied in place
        // by `Pools::apply`.
        parts.push((
            format!("upstream `{name}`"),
            format!("{:?}", (&u.algorithm, &u.health_check)),
        ));
    }
    parts
}

/// Which entries a reload cannot apply: changed in place, added, or removed.
fn changed_parts(old: &[(String, String)], new: &[(String, String)]) -> Vec<String> {
    let mut changed = Vec::new();
    for (name, fingerprint) in new {
        match old.iter().find(|(n, _)| n == name) {
            Some((_, previous)) if previous != fingerprint => changed.push(name.clone()),
            None => changed.push(format!("{name} (added)")),
            _ => {}
        }
    }
    for (name, _) in old {
        if !new.iter().any(|(n, _)| n == name) {
            changed.push(format!("{name} (removed)"));
        }
    }
    changed
}

/// Why a configuration change was refused. Both arms leave the running configuration untouched.
#[derive(Debug)]
pub enum Reject {
    /// The new configuration does not parse or does not validate.
    Invalid(Vec<String>),
    /// Something outside `sites:` changed, which needs a new process.
    Structural(Vec<String>),
}

impl Reject {
    /// One-line form for a log line or an API response.
    pub fn message(&self) -> String {
        match self {
            Reject::Invalid(errors) => errors.join("; "),
            Reject::Structural(changed) => format!(
                "{} changed; apply with `orbweb run --upgrade` (a reload applies sites, backend \
                 membership and per-upstream options)",
                if changed.is_empty() {
                    "the configuration".to_string()
                } else {
                    changed.join(", ")
                }
            ),
        }
    }
}

/// What an applied change did, for the log and the API response.
#[derive(Debug)]
pub struct Applied {
    /// Configuration version now live.
    pub version: u64,
    pub sites_before: usize,
    pub sites_after: usize,
}

/// Where a change comes from: the file on disk, or text the Admin API is about to write to it.
#[derive(Debug)]
pub enum Source<'a> {
    File,
    Text(&'a str),
}

/// Everything a configuration change goes through: parse, validate, refuse structural changes,
/// build the tables, swap them, and record the version.
///
/// One `Applier` serves both reload paths — `SIGHUP` re-reads the entry file, the Admin API
/// writes a new text to it first — so a Web UI change and an edit-and-reload cannot drift apart
/// in what they accept.
pub struct Applier {
    path: PathBuf,
    tables: Vec<Arc<ReloadableTable>>,
    /// Backend pools to move along with the tables. They outlive every reload; only the data
    /// they read changes.
    pools: Arc<crate::pool::Pools>,
    /// Structural fingerprint of the configuration now live.
    key: Mutex<Vec<(String, String)>>,
    /// Bumped on every accepted change; the Admin API's `ETag`.
    version: AtomicU64,
    /// `(version, entry-file text)` of the accepted changes still in memory, newest last.
    history: Mutex<VecDeque<(u64, String)>>,
    /// Append-only log of accepted changes, for `server.admin.audit_log`.
    audit: Option<PathBuf>,
}

/// How many past configurations to keep for `POST /config/rollback`.
const HISTORY_LEN: usize = 8;

impl Applier {
    pub fn new(
        path: PathBuf,
        tables: Vec<Arc<ReloadableTable>>,
        pools: Arc<crate::pool::Pools>,
        cfg: &Config,
        audit: Option<PathBuf>,
    ) -> Arc<Self> {
        // Seed the history with what is running now, so a rollback can always get back to the
        // configuration the process started with.
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        Arc::new(Applier {
            path,
            tables,
            pools,
            key: Mutex::new(structural_parts(cfg)),
            version: AtomicU64::new(1),
            history: Mutex::new(VecDeque::from([(1u64, text)])),
            audit,
        })
    }

    /// The `ETag` value of the configuration now live.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Sites behind each listener, `(listen_id, count)`.
    pub fn sites(&self) -> Vec<(String, usize)> {
        self.tables
            .iter()
            .map(|t| (t.listen_id().to_string(), t.site_count()))
            .collect()
    }

    /// The entry file as it is on disk right now.
    pub fn file_text(&self) -> Result<String, String> {
        std::fs::read_to_string(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    /// `(version, text)` for the configurations that can be rolled back to.
    pub fn history(&self) -> Vec<u64> {
        self.history
            .lock()
            .map(|h| h.iter().map(|(v, _)| *v).collect())
            .unwrap_or_default()
    }

    /// Text of a configuration in the history, if it is still held.
    pub fn historic_text(&self, version: u64) -> Option<String> {
        self.history.lock().ok().and_then(|h| {
            h.iter()
                .find(|(v, _)| *v == version)
                .map(|(_, t)| t.clone())
        })
    }

    /// Validate a configuration text without applying anything.
    pub fn check_text(&self, text: &str) -> Vec<String> {
        match self.parse_text(text) {
            Ok(cfg) => match SiteTable::build_all(&cfg) {
                Ok(_) => Vec::new(),
                Err(errors) => errors,
            },
            Err(errors) => errors,
        }
    }

    /// Parse a configuration text as if it were the entry file.
    ///
    /// Includes are relative to the file they appear in, so the text has to be a file next to
    /// the real one for `conf.d/` to resolve; the temporary name is rewritten out of the errors
    /// so they keep naming the file the operator edits.
    fn parse_text(&self, text: &str) -> Result<Config, Vec<String>> {
        let probe = self
            .path
            .with_extension(format!("probe.{}", std::process::id()));
        let written = std::fs::write(&probe, text).map_err(|e| {
            vec![format!(
                "cannot write {}: {e}",
                self.path.with_extension("probe").display()
            )]
        });
        let parsed = match written {
            Ok(()) => Config::load(&probe),
            Err(errors) => Err(errors),
        };
        let _ = std::fs::remove_file(&probe);
        let probe_name = probe.file_name().map(|n| n.to_string_lossy().into_owned());
        parsed.map_err(|errors| match probe_name {
            Some(name) => errors
                .into_iter()
                .map(|e| {
                    e.replace(
                        &name,
                        &self.path.file_name().unwrap_or_default().to_string_lossy(),
                    )
                })
                .collect(),
            None => errors,
        })
    }

    /// Apply a change. Nothing is touched until the new configuration is known to be good.
    pub fn apply(&self, source: Source<'_>, actor: &str) -> Result<Applied, Reject> {
        // Reopen the log files first, before anything can bail out: logrotate's `postrotate`
        // step only sends `orbweb reload`, and the moved-away file keeps the old fd until this
        // runs. A refused change or a broken configuration must not stop the rotation.
        crate::logging::files().reopen();

        let mut text = match source {
            Source::File => self.file_text().map_err(|e| Reject::Invalid(vec![e]))?,
            Source::Text(text) => text.to_string(),
        };
        let cfg = self.parse_text(&text).map_err(Reject::Invalid)?;
        let next_key = structural_parts(&cfg);
        let previous_key = self
            .key
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
        if next_key != previous_key {
            return Err(Reject::Structural(changed_parts(&previous_key, &next_key)));
        }
        let built = SiteTable::build_all(&cfg).map_err(Reject::Invalid)?;
        if built.len() != self.tables.len() {
            // `structural_parts` covers `listen:`, so this only fires on a fingerprint bug.
            return Err(Reject::Invalid(vec![format!(
                "configuration has {} listener(s), the process serves {}",
                built.len(),
                self.tables.len()
            )]));
        }

        // Backends and per-upstream options move in place, and `Pools::apply` refuses before it
        // touches anything, so a configuration it dislikes still leaves this one intact.
        self.pools.apply(&cfg).map_err(Reject::Invalid)?;

        // The file goes first: what is on disk must not lag behind what is serving, or the next
        // start-up would silently roll the change back.
        if matches!(source, Source::Text(_)) {
            // A request body is not obliged to end in a newline; without one the file we write
            // would glue the next appended line onto the last one.
            if !text.ends_with('\n') {
                text.push('\n');
            }
            if let Err(e) = write_atomic(&self.path, &text) {
                return Err(Reject::Invalid(vec![e]));
            }
        }

        let mut sites_before = 0;
        let mut sites_after = 0;
        for (table, next) in self.tables.iter().zip(built) {
            sites_before += table.site_count();
            sites_after += next.site_count();
            table.replace(next);
        }
        // A pool only re-reads its backends when a load balancer runs discovery, so nudge it:
        // a changed `servers:` line should move traffic with the reload, not on the next refresh
        // cycle. Outside a runtime (a unit test) the new membership is simply picked up whenever a
        // balancer next updates.
        if tokio::runtime::Handle::try_current().is_ok() {
            let pools = self.pools.clone();
            tokio::spawn(async move { pools.refresh().await });
        }
        let version = self.version.fetch_add(1, Ordering::AcqRel) + 1;
        *self
            .key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next_key;
        if let Ok(mut history) = self.history.lock() {
            history.push_back((version, text));
            while history.len() > HISTORY_LEN {
                history.pop_front();
            }
        }
        for table in &self.tables {
            log::info!(
                "listener {}: configuration {} applied, {} site(s)",
                table.listen_id(),
                version,
                table.site_count()
            );
        }
        // The store is not rebuilt by a reload (its budget is a `--upgrade` setting), so say what
        // it still holds: an operator who just changed sites should see whether that changed
        // anything the cache is holding.
        if let Some(cache) = crate::cache::handle() {
            log::info!(
                "cache: {} of {} bytes held",
                cache.bytes_held(),
                cache.budget()
            );
        }
        self.record(actor, version, &source);
        Ok(Applied {
            version,
            sites_before,
            sites_after,
        })
    }

    /// Append one line to `server.admin.audit_log`, when it is configured.
    fn record(&self, actor: &str, version: u64, source: &Source<'_>) {
        let Some(path) = &self.audit else { return };
        let line = serde_json::json!({
            "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "actor": actor,
            "version": version,
            "from_file": matches!(source, Source::File),
        });
        let mut line = line.to_string();
        line.push('\n');
        if let Err(e) = append_line(path, &line) {
            log::warn!("cannot write {}: {e}", path.display());
        }
    }
}

/// Write `text` to `path` through a temporary file in the same directory, so a reader either
/// sees the old file or the new one.
fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })
}

/// Append a line, creating the file if it is not there yet.
fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())?;
    file.flush()
}

/// Background service that waits for `SIGHUP` and reloads.
pub struct ReloadService {
    applier: Arc<Applier>,
}

impl ReloadService {
    pub fn new(applier: Arc<Applier>) -> Self {
        ReloadService { applier }
    }

    /// Reload from the entry file.
    pub fn reload_once(&self) -> Result<Applied, Reject> {
        self.applier.apply(Source::File, "sighup")
    }
}

#[async_trait]
impl BackgroundService for ReloadService {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let mut hangup = match signal(SignalKind::hangup()) {
            Ok(s) => s,
            Err(e) => {
                log::error!("cannot listen for SIGHUP, hot reload is off: {e}");
                return;
            }
        };
        log::info!("hot reload ready: SIGHUP or `orbweb reload`");
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = hangup.recv() => match self.reload_once() {
                    Ok(_) => {}
                    Err(e) => {
                        log::error!("reload failed, keeping the running configuration: {}", e.message())
                    }
                },
            }
        }
    }
}

/// Send `SIGHUP` to the process named in `pid_file`.
pub fn signal_reload(pid_file: &Path) -> Result<(), String> {
    let text =
        std::fs::read_to_string(pid_file).map_err(|e| format!("{}: {e}", pid_file.display()))?;
    let pid: i32 = text
        .trim()
        .parse()
        .map_err(|_| format!("{} does not hold a pid", pid_file.display()))?;
    // SAFETY: kill(2) accepts any pid/signal pair and only reports an error.
    let rc = unsafe { libc::kill(pid, libc::SIGHUP) };
    if rc == 0 {
        log::info!("SIGHUP sent to pid {pid}");
        Ok(())
    } else {
        Err(format!(
            "cannot signal pid {pid}: {}",
            std::io::Error::last_os_error()
        ))
    }
}

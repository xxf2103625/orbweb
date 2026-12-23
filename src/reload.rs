//! Runtime configuration reload: rebuild the routing tables and swap them in place.
//!
//! `SIGHUP` (or `orbweb reload`) re-reads the entry file and its includes, validates the
//! result and, when nothing structural changed, replaces every listener's [`SiteTable`]
//! behind an [`ArcSwap`]. Existing connections keep running on the table they started with;
//! new requests immediately see the new one.
//!
//! Structural changes — threads, listeners, TLS material, upstream topology — need a new
//! process, i.e. `orbweb run --upgrade`, because their services are built at start-up.

use std::path::{Path, PathBuf};
use std::sync::Arc;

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
        parts.push((format!("upstream `{name}`"), format!("{u:?}")));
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

/// Background service that waits for `SIGHUP` and reloads.
pub struct ReloadService {
    path: PathBuf,
    tables: Vec<Arc<ReloadableTable>>,
    key: Vec<(String, String)>,
}

impl ReloadService {
    pub fn new(path: PathBuf, tables: Vec<Arc<ReloadableTable>>, cfg: &Config) -> Self {
        ReloadService {
            path,
            tables,
            key: structural_parts(cfg),
        }
    }

    /// Reload once. Returns `Ok(true)` when the routing tables were replaced.
    pub fn reload_once(&self) -> Result<bool, String> {
        // Reopen the log files first, before anything can bail out: logrotate's `postrotate` step
        // only sends `orbweb reload`, and the moved-away file keeps the old fd until this runs. A
        // rejected structural change or a broken configuration must not stop the rotation.
        crate::logging::files().reopen();
        let cfg = match Config::load(&self.path) {
            Ok(cfg) => cfg,
            Err(errors) => return Err(errors.join("; ")),
        };
        let next = structural_parts(&cfg);
        if next != self.key {
            let changed = changed_parts(&self.key, &next);
            return Err(format!(
                "{} changed; apply with `orbweb run --upgrade` (only sites can be hot-reloaded)",
                if changed.is_empty() {
                    "the configuration".to_string()
                } else {
                    changed.join(", ")
                }
            ));
        }
        let mut built = Vec::with_capacity(self.tables.len());
        for table in &self.tables {
            match SiteTable::build(&cfg, table.listen_id()) {
                Ok(table) => built.push(table),
                Err(errors) => return Err(errors.join("; ")),
            }
        }
        // Build everything first: a bad site must not leave half the listeners swapped.
        for (table, next) in self.tables.iter().zip(built) {
            let before = table.site_count();
            let after = next.site_count();
            table.replace(next);
            log::info!(
                "listener {}: reloaded, {} site(s) -> {} site(s)",
                table.listen_id(),
                before,
                after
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
        Ok(true)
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
                    Err(e) => log::error!("reload failed, keeping the running configuration: {e}"),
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
